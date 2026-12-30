#!/usr/bin/env python3
"""把图里的引用与平台自己的编译器认出的引用逐条比较，列出平台有而图里没有的。

两边互不相干：一边是本工具的扫描器，另一边是平台的页面编译器和表数据流构建器
（见同目录 platform.cjs）。更新与重建比较、随机编辑测试都看不出「两次都读错」，这里可以。

平台有而图里没有，不一定是图错：日期列的 `.date` 之类的部分、已经关掉的设置，图里本来就不记。
--save 保存逐项差异，--known 按包含项目、源文件、实例、设置和目标的多重集比较。
平台没有提供完整身份或写入预期时，单列为无法验证，不计入通过或已证实的缺失。

用法（平台的编译产物要自己准备，不在本仓库里）：
  python3 -I tools/platform-compare/compare.py --binary target/release/metadata-checker \
      --dist <平台 dist 目录> 项目名=目录 [项目名=目录...] [--save 文件] [--known 文件]
"""

import argparse
import collections
import json
import pathlib
import posixpath
import re
import subprocess
import tempfile

HERE = pathlib.Path(__file__).resolve().parent
Link = collections.namedtuple("Link", "kind file owner target written")


def without_occurrence(name):
    """同一页面里重复的 id 在图中以 `@序号` 区分，平台没有这个后缀。"""
    return re.sub(r"@\d+$", "", name)


class Graph:
    """一个项目的图，按「哪个文件里的哪个对象」取它引用的东西。名字一律小写比较。"""

    def __init__(self, binary, project, folder, database):
        self.command = [binary, "--graph-db-path", str(database), "--project-ref", f"compare/{project}"]
        self.run("--project-dir", folder, "--build-graph")
        self.links = collections.defaultdict(set)
        self.children = collections.defaultdict(dict)
        self.parameters = {}
        for node, meta in self.rows("MATCH (n:Node) WHERE n.id STARTS WITH 'param:' RETURN n.id, n.meta"):
            file, _, name = node.removeprefix("param:").partition("|")
            written = json.loads(meta or "{}").get("param_id")
            if written:
                self.parameters[file, written.lower()] = name.lower()
        edges = "MATCH (a:Node)-[r]->(b:Node) RETURN type(r), a.id, b.id, r.meta"
        for kind, source, target, meta in self.rows(edges):
            details = json.loads(meta or "{}")
            if details.get("operation") != "Conditions":
                self.add(kind, source, target, details.get("source_field"))

    def run(self, *arguments):
        result = subprocess.run([*self.command, *arguments], capture_output=True, text=True, check=False)
        if result.returncode != 0:
            raise SystemExit(f"运行失败：{result.stderr[-1500:]}")
        return json.loads(result.stdout)

    def rows(self, query):
        answer = self.run("--gql-max-rows", "10000000", "--gql", query)
        assert not answer.get("truncated"), query
        return answer["rows"]

    def add(self, kind, source, target, setting=None):
        source_kind, _, rest = source.partition(":")
        file, _, name = rest.partition("|")
        target_kind, _, target_rest = target.partition(":")
        target_file, _, target_name = target_rest.partition("|")
        if kind == "Contains":
            if source_kind == target_kind == "comp":
                inside = self.children[file, name.lower()]
                inside[target_name.lower()] = target_name.lower()
                # 仅在父组件内还原部件名，不能跨实例匹配动作。
                alias = without_occurrence(target_name).lower()
                if alias != target_name.lower():
                    inside.setdefault(alias, target_name.lower())
            return
        if kind in ("Triggers", "FieldAlias", "DataflowInternal"):
            return
        owner = (name,)
        if source_kind == "action":
            component, _, action = name.partition("|")
            owner = (component, action)
        elif source_kind == "cond":
            parts = name.split("#")
            in_action = len(parts) >= 3 and parts[2] in ("conditionExp", "condition")
            owner = (parts[0], parts[1]) if in_action else (parts[0],)
        elif source_kind == "field":
            if kind == "DerivesFrom":
                self.links[file, "column", name.lower()].add(target)
            owner = (name.split(".")[0],)
        if source_kind == "cond" and kind == "DependsOn":
            self.links[file, "formula", name.rpartition("#")[0].lower()].add(target)
        if source_kind == "action" and kind in ("FieldWrite", "ActionWrites"):
            if target_file == file and target_kind == "field":
                self.links[file, None, "writes"].add((name, target_name))
            return
        if source_kind == "action" and kind != "ActionReads":
            return
        if kind not in ("ActionReads", "DependsOn", "Reads", "UsesParam"):
            return
        same_file = target_file == file and target_name
        found = (target_kind, (target_name if same_file else target_rest).lower())
        key = (file, *(part.lower() for part in owner))
        self.links[key].add(found)
        if setting:
            self.links[(*key, None, found)].add(setting)

    def component(self, file, name):
        """平台用 `列表1.列2` 称呼的部分，在图里的组件名。"""
        if (file, name.lower()) in self.links:
            return name.lower()
        current, *parts = name.lower().split(".")
        for part in parts:
            child = self.children.get((file, current), {}).get(part)
            if child is None:
                return name.lower()
            current = child
        return current


# ---- 页面 ----


# 弹出面板和字段筛选器的 value 是它自己存的值，不是引用。
OWN_VALUE = re.compile("floatpanel|sliderpanel|fieldsfilter")


def owner_in_graph(graph, file, owners):
    """一条设置在图里记在谁名下：动作、数据源，或离它最近的组件。"""
    actions = [owner for owner in owners if owner["type"] == "action"]
    if actions:
        component, _, action = (actions[-1]["id"] or "").rpartition(".")
        return graph.component(file, component), action.lower()
    for owner in owners:
        if owner["kind"] == "model":
            return (owner["id"].lower(),)
    first = owners[0]["id"] or ""
    if owners[0]["kind"] in ("field", "modelparam") or ".filter" in first:
        return (first.split(".")[0].lower(),)
    style = re.search(r"\.conditionstyle", first, re.IGNORECASE)
    return (graph.component(file, first[: style.start()] if style else first),)


def switched_off_actions(content):
    """`enabled: false` 的动作：平台照样编译，运行时不执行，图里不记。"""
    found = set()

    def walk(value, component):
        if isinstance(value, dict):
            if "actionType" in value:
                if str(value.get("enabled", "")).lower() == "false":
                    found.add((component, str(value.get("id", "")).lower()))
            elif value.get("id") and "type" in value:
                component = str(value["id"]).lower()
            for item in value.values():
                walk(item, component)
        elif isinstance(value, list):
            for item in value:
                walk(item, component)

    walk(content, "")
    return found


def page_target(graph, file, owner, reference):
    """平台认出的一个引用，对应图里的哪个目标；`None` 表示图里不单独记这种引用。"""
    kind, name = reference["kind"], (reference.get("id") or "").lower()
    used = reference["property"] or ""
    if (
        used in ("filter", "displayFormat", "format", "$float", "$filter")
        or reference.get("type") == "action"
    ):
        return None
    if kind == "field":
        return "field", name
    if kind == "param":
        return "param", graph.parameters.get((file, name), name)
    if kind == "model":
        return None if (name,) == owner else ("model", name)
    if kind != "node" or reference.get("type") in ("filter", "filterClause"):
        return None
    if reference.get("type") == "$user":
        return "user", "user." + used.lower()
    if used == "value" and OWN_VALUE.match(name):
        return None
    name = graph.component(file, name)
    return None if name == owner[0] else ("comp", name)


def compare_page(graph, file, content, page):
    disabled = switched_off_actions(content)
    for item in page["properties"]:
        if not item["owners"]:
            continue
        owner = owner_in_graph(graph, file, item["owners"])
        if len(owner) == 2 and owner in disabled:
            continue
        if item["name"] in ("value", "defaultValue") and OWN_VALUE.match(owner[0]):
            continue
        setting = (item.get("parent") or item["name"]).split("_")[0]
        for reference in item["references"]:
            target = page_target(graph, file, owner, reference)
            if target is None:
                continue
            found = graph.links.get((file, *owner), set())
            ok = target in found
            sites = graph.links.get((file, *owner, None, target))
            if sites and setting not in sites and item["name"] not in sites:
                # 同一目标可能出现在多个设置上。已知位置不同的读取不能代替本条。
                ok = False
            if not ok and target[0] == "field" and target[1].count(".") > 1:
                # 平台未给维表路径。不能用任意表的同名末列证明一致。
                ok = None
            if reference["property"] == "filterStr" and not ok:
                # 图里连到筛选栏里的各个筛选项，而不是筛选栏本身。
                inside = graph.children.get((file, target[1]), {}).values()
                ok = any(("comp", name) in found for name in inside)
            if target == ("user", "user.id"):
                ok = ok or ("system", "$user") in found
            where = "action" if len(owner) == 2 else item["owners"][0]["class"]
            kind = f"页面 {target[0]} {where}.{setting}"
            yield (
                ok,
                Link(
                    kind,
                    file,
                    "|".join(owner),
                    target[1],
                    [item.get("parent"), item["name"], item.get("expression"), reference.get("property")],
                ),
            )
    # 编译器的 refs 是读引用，不能由此断言多写或少写。
    for actor, target in sorted(graph.links.get((file, None, "writes"), ())):
        yield None, Link("页面 FieldWrite", file, actor, target, None)


# ---- 表的数据流 ----


def table_path(file, raw):
    """只还原能确定的项目内路径，保留目录和大小写。"""
    if not isinstance(raw, str) or not raw:
        return None
    if raw.startswith("$DATA:/"):
        raw = "data/tables/" + raw[7:]
    elif raw.startswith(("./", "../")):
        raw = posixpath.join(posixpath.dirname(file), raw)
    elif raw.startswith(("/", "$")) or ":" in raw:
        return None
    path = posixpath.normpath(raw)
    return None if path.startswith("../") else path


def compare_table(graph, file, content, table):
    """核对平台实际给出的来源。未给出身份的公式、合并分支不能凭数量通过。"""
    nodes = {node["id"]: node for node in table["nodes"]}
    columns = {(node["id"], item["name"]): item for node in nodes.values() for item in node["columns"]}
    written = content["dataFlow"]["nodes"]
    written = written if isinstance(written, dict) else {node["id"]: node for node in written}

    def origin(node, item):
        stored = item.get("stored")
        if not stored:
            return None
        if item.get("expression"):
            return f"cond:{file}|{node['id']}#column.{stored}#0"
        if node["type"] == "ModelTable":
            settings = written.get(node["id"], {})
            path = table_path(file, settings.get("moduleTablePath") or settings.get("path"))
            if path:
                return f"field:{path}|{stored}"
        return None

    for node in nodes.values():
        for item in node["columns"]:
            refs = item.get("references") or []
            if item.get("expression") and refs:
                step = f"{node['id']}#column.{item.get('stored')}"
                found = graph.links.get((file, "formula", step.lower()), set())
                for ref in refs:
                    # 仅在上游步骤和列都明确时才能核实。引用数相等不代表目标相同。
                    inputs = node.get("inputs", [])
                    parent = inputs[0] if len(inputs) == 1 else None
                    column = columns.get((parent, ref)) if isinstance(ref, str) else None
                    target = origin(nodes[parent], column) if column else None
                    ok = target in found if target else None
                    yield (
                        ok,
                        Link(f"表 公式 {node['type']}", file, step, target or str(ref), item["expression"]),
                    )
            if node["type"] != "Output" or not node.get("inputs"):
                continue
            current, source, visited = item, node, set()
            owner = f"{node['id']}|{item.get('stored')}"
            while current.get("from") and not current.get("expression"):
                key = tuple(current["from"])
                if key in visited or key not in columns:
                    break
                visited.add(key)
                if source["type"] == "Union":
                    # getInputField 只返回一支。未提供的分支另列，不以任意非空来源替代。
                    yield None, Link("表 Union 其余分支", file, owner, source["id"], key)
                source, current = nodes[key[0]], columns[key]
            target = origin(source, current)
            found = graph.links.get((file, "column", str(item.get("stored")).lower()), set())
            ok = target in found if target and item.get("stored") else None
            yield (
                ok,
                Link(
                    f"表 列 {source['type']}",
                    file,
                    owner,
                    target or str(current.get("stored")),
                    current.get("from"),
                ),
            )


def difference(issues, known):
    """同类的新增和消失互不抵消，重复项也保留次数。"""
    if not isinstance(known, list):
        raise SystemExit("旧版计数基线缺少引用身份，请用 --save 重新生成")
    return collections.Counter(issues) - collections.Counter(known)


def read_platform(dist, projects, out):
    script = [
        "node",
        str(HERE / "platform.cjs"),
        "--dist",
        dist,
        "--out",
        str(out),
        *(f"{name}={folder}" for name, folder in projects.items()),
    ]
    subprocess.run(script, check=True)
    with open(out, encoding="utf-8") as lines:
        yield from map(json.loads, lines)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawTextHelpFormatter)
    parser.add_argument("projects", nargs="+", metavar="项目名=目录")
    parser.add_argument("--binary", required=True)
    parser.add_argument("--dist", required=True)
    parser.add_argument("--save", help="保存逐项差异")
    parser.add_argument("--known", help="以前保存的逐项差异，只报告新增项")
    parser.add_argument("--examples", type=int, default=2)
    options = parser.parse_args()
    projects = dict(item.split("=", 1) for item in options.projects)

    checked, unknown = collections.Counter(), collections.Counter()
    issues = []

    def record(project, link):
        issues.append(json.dumps([project, *link], ensure_ascii=False, sort_keys=True))

    with tempfile.TemporaryDirectory(prefix="platform-compare-") as work:
        work = pathlib.Path(work)
        graphs = {
            name: Graph(options.binary, name, folder, work / f"{name}.grafeo")
            for name, folder in projects.items()
        }
        for found in read_platform(options.dist, projects, work / "platform.jsonl"):
            _, project, file = found["file"].split("/", 2)
            if found["kind"] == "failed":
                record(project, Link("平台读不了的文件", file, "", "", found["reason"]))
                continue
            source = pathlib.Path(projects[project], file).read_text(encoding="utf-8-sig")
            compare = compare_page if found["kind"] == "page" else compare_table
            for ok, link in compare(graphs[project], file, json.loads(source), found):
                if ok is None:
                    unknown[link.kind] += 1
                    continue
                checked[link.kind.split(" ")[0]] += 1
                if not ok:
                    record(project, link)

    known = json.loads(pathlib.Path(options.known).read_text("utf-8")) if options.known else []
    if isinstance(known, list):
        known = [json.dumps(row, ensure_ascii=False, sort_keys=True) for row in known]
    more = difference(issues, known)
    if options.save:
        pathlib.Path(options.save).write_text(
            json.dumps([json.loads(row) for row in sorted(issues)], ensure_ascii=False, indent=1), "utf-8"
        )
    print(f"核对 {dict(checked)}，缺失 {len(issues)} 处，新增 {sum(more.values())} 处")
    print(f"无法验证 {dict(unknown)}")
    shown = collections.Counter()
    for item, count in sorted(more.items()):
        project, kind, file, owner, target, written = json.loads(item)
        if shown[kind] < options.examples:
            print(f"    {count} × {kind} {project}/{file} {owner} -> {target}  {str(written)[:120]}")
        shown[kind] += 1
    raise SystemExit(1 if options.known and more else 0)


if __name__ == "__main__":
    main()
