#!/usr/bin/env python3
"""把图里的引用与平台自己的编译器认出的引用逐条比较，列出平台有而图里没有的。

两边互不相干：一边是本工具的扫描器，另一边是平台的页面编译器和表数据流构建器
（见同目录 platform.cjs）。更新与重建比较、随机编辑测试都看不出「两次都读错」，这里可以。

平台有而图里没有，不一定是图错：日期列的 `.date` 之类的部分、已经关掉的设置，图里本来就不记。
所以结果按种类计数，`--save` 记下这次的数，改动扫描器以后用 `--known` 只看变多的种类；
有变多的就以 1 退出。

用法（平台的编译产物要自己准备，不在本仓库里）：
  python3 -I tools/platform-compare/compare.py --binary target/release/metadata-checker \
      --dist <平台 dist 目录> 项目名=目录 [项目名=目录...] [--save 文件] [--known 文件]
"""

import argparse
import collections
import json
import pathlib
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
        self.uses = collections.Counter()
        self.parameters = {}
        for node, meta in self.rows("MATCH (n:Node) WHERE n.id STARTS WITH 'param:' RETURN n.id, n.meta"):
            file, _, name = node.removeprefix("param:").partition("|")
            written = json.loads(meta or "{}").get("param_id")
            if written:
                self.parameters[file, written.lower()] = name.lower()
        edges = "MATCH (a:Node)-[r]->(b:Node) RETURN type(r), a.id, b.id, r.meta"
        for kind, source, target, meta in self.rows(edges):
            self.add(kind, source, target)
            # 两列可以指向同一个步骤，所以按条数计，不按目标去重；公式连到自己所在步骤的
            # 那条边（Conditions）只说明归属，不是引用。
            if source.startswith("cond:") and json.loads(meta or "{}").get("operation") != "Conditions":
                file, _, name = source.removeprefix("cond:").partition("|")
                self.uses[file, name.lower().rpartition("#")[0]] += 1

    def run(self, *arguments):
        result = subprocess.run([*self.command, *arguments], capture_output=True, text=True, check=False)
        if result.returncode != 0:
            raise SystemExit(f"运行失败：{result.stderr[-1500:]}")
        return json.loads(result.stdout)

    def rows(self, query):
        answer = self.run("--gql-max-rows", "10000000", "--gql", query)
        assert not answer.get("truncated"), query
        return answer["rows"]

    def add(self, kind, source, target):
        source_kind, _, rest = source.partition(":")
        file, _, name = rest.partition("|")
        target_kind, _, target_rest = target.partition(":")
        target_file, _, target_name = target_rest.partition("|")
        if kind == "Contains":
            if source_kind == target_kind == "comp":
                inside = self.children[file, name.lower()]
                inside[without_occurrence(target_name).lower()] = target_name.lower()
            return
        if kind in ("Triggers", "FieldAlias", "DataflowInternal"):
            return
        owner = (name,)
        if source_kind == "action":
            component, _, action = name.partition("|")
            owner = (component, without_occurrence(action))
        elif source_kind == "cond":
            parts = name.split("#")
            in_action = len(parts) >= 3 and parts[2] in ("conditionExp", "condition")
            owner = (parts[0], without_occurrence(parts[1])) if in_action else (parts[0],)
        elif source_kind == "field":
            self.links[file, "column", name.lower()].add(target.lower())
            owner = (name.split(".")[0],)
        same_file = target_file == file and target_name
        found = (target_kind, (target_name if same_file else target_rest).lower())
        self.links[(file, *(part.lower() for part in owner))].add(found)

    def component(self, file, name):
        """平台用 `列表1.列2` 称呼的部分，在图里的组件名。"""
        current, *parts = name.lower().split(".")
        for part in parts:
            current = self.children.get((file, current), {}).get(part) or part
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
    if used in ("filter", "displayFormat", "format", "$float", "$filter") or reference.get("type") == "action":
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


def in_graph(found, target):
    if target in found:
        return True
    kind, name = target
    if kind != "field":
        return False
    # 沿维表取的列（`数据源.列.维表列`）在图里指向维表自己的列。
    source, *path = name.split(".")
    if (kind, ".".join([source, *path[:1]])) not in found:
        return False
    last = "|" + path[-1]
    return len(path) == 1 or any(k == kind and n.endswith(last) for k, n in found)


def compare_page(graph, file, content, page):
    disabled = switched_off_actions(content)
    for item in page["properties"]:
        if not item["owners"]:
            continue
        owner = owner_in_graph(graph, file, item["owners"])
        if len(owner) == 2 and (without_occurrence(owner[0]), owner[1]) in disabled:
            continue
        if item["name"] in ("value", "defaultValue") and OWN_VALUE.match(owner[0]):
            continue
        setting = (item.get("parent") or item["name"]).split("_")[0]
        for reference in item["references"]:
            target = page_target(graph, file, owner, reference)
            if target is None:
                continue
            found = graph.links.get((file, *owner), set())
            ok = in_graph(found, target)
            if reference["property"] == "filterStr" and not ok:
                # 图里连到筛选栏里的各个筛选项，而不是筛选栏本身。
                inside = graph.children.get((file, target[1]), {}).values()
                ok = any(("comp", name) in found for name in inside)
            if target == ("user", "user.id"):
                ok = ok or ("system", "$user") in found
            where = "action" if len(owner) == 2 else item["owners"][0]["class"]
            kind = f"页面 {target[0]} {where}.{setting}"
            yield ok, Link(kind, file, ".".join(owner), target[1], item.get("expression"))


# ---- 表的数据流 ----


def stored_names(column):
    """列在库里的名字。同一步里重名时平台在后面加数字，图里保留文件写的名字。"""
    name = str(column["stored"]).lower()
    return name, re.sub(r"\d+$", "", name)


def compare_table(graph, file, content, table):
    """每个输出列沿平台给出的输入列走到源头，图里要有同一条来历；每条公式要有同样多的引用。"""
    nodes = {node["id"]: node for node in table["nodes"]}
    columns = {(node["id"], item["name"].lower()): item for node in table["nodes"] for item in node["columns"]}
    written = content["dataFlow"]["nodes"]
    written = written if isinstance(written, dict) else {node["id"]: node for node in written}
    for node in table["nodes"]:
        for item in node["columns"]:
            needed = len(item.get("references") or [])
            if item.get("expression") and needed:
                step = f"{node['id']}#column.".lower()
                ok = max(graph.uses[file, step + name] for name in stored_names(item)) >= needed
                yield ok, Link(f"表 公式 {node['type']}", file, step + stored_names(item)[0], str(needed), item["expression"])
    outputs = [node for node in table["nodes"] if node["type"] == "Output" and node["inputs"]]
    named = [node for node in outputs if node["id"] != "default"]
    for item in (named or outputs or [{"columns": []}])[0]["columns"]:
        node_id = (named or outputs)[0]["id"]
        current, passed, merged = item, [(node_id, item)], False
        while current.get("from") and not current.get("expression") and len(passed) < 200:
            merged = merged or nodes[node_id]["type"] == "Union"
            node_id = current["from"][0]
            following = columns.get((node_id, current["from"][1].lower()))
            if following is None:
                break
            current = following
            passed.append((node_id, current))
        if len(passed) == 1 and not item.get("expression"):
            continue  # 平台也没有给出来历：直接对应一张数据库表。
        found = graph.links.get((file, "column", str(item["stored"]).lower()), set())
        local = file.lower()
        ok = any(
            target == f"step:{local}|{step.lower()}"
            or target.startswith(tuple(f"cond:{local}|{step.lower()}#column.{name}#" for name in stored_names(column)))
            for target in found
            for step, column in passed
        )
        if nodes[node_id]["type"] == "ModelTable":
            source = (written.get(node_id, {}).get("path") or "").rsplit("/", 1)[-1].lower()
            ok = ok or any(t.startswith("field:") and t.split("|")[0].endswith(source) for t in found)
        # 合并节点的列有多个来历，平台只给出第一个。
        ok = ok or (merged and bool(found))
        yield ok, Link(f"表 列 {nodes[node_id]['type']}", file, str(item["stored"]), str(current["stored"]), None)


def read_platform(dist, projects, out):
    script = [
        "node", str(HERE / "platform.cjs"), "--dist", dist, "--out", str(out),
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
    parser.add_argument("--save", help="把各种类的数量写到这个文件")
    parser.add_argument("--known", help="以前保存的数量；只报告变多的种类")
    parser.add_argument("--examples", type=int, default=2)
    options = parser.parse_args()
    projects = dict(item.split("=", 1) for item in options.projects)

    checked, missing = collections.Counter(), collections.defaultdict(list)
    with tempfile.TemporaryDirectory(prefix="platform-compare-") as work:
        work = pathlib.Path(work)
        graphs = {
            name: Graph(options.binary, name, folder, work / f"{name}.grafeo")
            for name, folder in projects.items()
        }
        for found in read_platform(options.dist, projects, work / "platform.jsonl"):
            _, project, file = found["file"].split("/", 2)
            if found["kind"] == "failed":
                missing["平台读不了的文件"].append(Link("", file, "", "", found["reason"]))
                continue
            source = pathlib.Path(projects[project], file).read_text(encoding="utf-8-sig")
            compare = compare_page if found["kind"] == "page" else compare_table
            for ok, link in compare(graphs[project], file, json.loads(source), found):
                checked[link.kind.split(" ")[0]] += 1
                if not ok:
                    missing[link.kind].append(link)

    counts = {kind: len(links) for kind, links in sorted(missing.items())}
    if options.save:
        pathlib.Path(options.save).write_text(json.dumps(counts, ensure_ascii=False, indent=1), "utf-8")
    known = json.loads(pathlib.Path(options.known).read_text("utf-8")) if options.known else {}
    more = {kind: number for kind, number in counts.items() if number > known.get(kind, 0)}
    print(f"核对 {dict(checked)}，图里没有的 {sum(counts.values())} 处")
    for kind, number in sorted(more.items(), key=lambda item: -item[1]):
        print(f"{number}（原来 {known.get(kind, 0)}） {kind}")
        for link in missing[kind][: options.examples]:
            print(f"    {link.file} {link.owner} -> {link.target}  {str(link.written)[:120]}")
    raise SystemExit(1 if options.known and more else 0)


if __name__ == "__main__":
    main()
