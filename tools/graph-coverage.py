#!/usr/bin/env python3
"""图的正确性实测：原始文件里的引用，有多少真的进了图；图里的边，有多少在原始文件里找得到依据。

为什么需要它：扫描器的用例只能证明「写了规则的引用会成边」，证明不了「没有规则的引用
存在」。本脚本不调用、也不参考扫描器的任何解析代码，自己从 JSON 里数引用，再到图里
逐条核对，所以能发现扫描器从来没处理过的写法。

两个方向：
- 漏报（coverage）：原始文件里的每条引用按「引用种类 + JSON 键名」归类，每条落在一档：
    linked     归属节点有边直达目标
    partial    归属节点只连到了模型，没有连到字段
    elsewhere  目标在这一页有边，但不是从写着这条引用的组件/动作出发
    diagnosed  没有边，但扫描诊断的位置正好落在这条引用上
    text_only  没有边也没有诊断，引用原文只留在归属节点的 meta 文本里
    missing    图里完全没有痕迹
- 误报（unsupported）：组件/动作/条件指向字段、模型、组件、参数的每条边，目标名必须出现在
  归属者自己的原始 JSON 里；另列出没有任何文件、数据源或输出表对应的 Model 节点。

结果只含计数和少量样例。样例带有项目里的真实名称，不要提交到公开仓库；需要对外时用
`--no-samples`。

用法：
    python3 tools/graph-coverage.py --bin <metadata-checker> --project-dir <项目目录> \
        --project-ref <项目标识> --graph-db <已构建的 x.grafeo> [--json out.json] [--no-samples]

图必须是对同一份项目文件刚构建的。只读，不改项目文件；查询本身会改动图库文件的 mtime。
任何文件读不出来、查询失败或结果被截断都直接报错退出，不会当成 0 处理。
"""

import argparse
import collections
import json
import posixpath
import re
import subprocess
import sys
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from urllib.parse import unquote

MAX_ROWS = 50_000_000
STATUSES = ("linked", "partial", "elsewhere", "diagnosed", "text_only", "missing")
IDENT = r"[\w$\u4e00-\u9fff]+"
# 值为整串引用的键之外，这些键装的是名称、样式或平台内部信息，不是引用。
NOT_REFERENCE_KEYS = {
    "id", "type", "name", "caption", "desc", "errCode", "errorMsg", "compStyle", "triggerType",
    "actionType", "waitPrev", "mobileSize", "refComponentTypes", "modifiedInfo", "icon", "image",
    "fill", "theme",
}

# 组件里的样式规则也带 id 和 type，但它们不是组件；其中的引用算在所属组件上。
STYLE_RULE_TYPES = {"hover", "active", "focus", "disabled", "selected", "cellIs"}


def is_component(value):
    return (isinstance(value.get("id"), str) and isinstance(value.get("type"), str)
            and value["type"] not in STYLE_RULE_TYPES and "effectRange" not in value)


def fail(message):
    print("graph-coverage: " + message, file=sys.stderr)
    sys.exit(1)


# ---------------------------------------------------------------- 图侧


def run_gql(args, query):
    cmd = [args.bin, "--graph-db-path", args.graph_db, "--project-ref", args.project_ref,
           "--gql-max-rows", str(MAX_ROWS), "--gql", query]
    done = subprocess.run(cmd, capture_output=True, timeout=args.timeout_secs)
    if done.returncode != 0:
        fail("query failed: %s\n%s" % (query, done.stderr.decode("utf-8", "replace")[-800:]))
    result = json.loads(done.stdout)
    if result.get("truncated"):
        fail("query result was truncated: " + query)
    return result["rows"]


def page_owner(node_id):
    """comp:<页>|<组件>、action:<页>|<组件>|<动作>、cond:<页>|<组件或数据源>#… -> (页, 归属 id)。"""
    kind, _, rest = node_id.partition(":")
    if kind not in ("comp", "action", "cond") or "|" not in rest:
        return None
    page, _, local = rest.partition("|")
    return page, re.split(r"[|#]", local, maxsplit=1)[0]


class Graph:
    def __init__(self, args):
        queries = (
            "MATCH (n:Node) RETURN n.id, n.node_type, n.path, n.meta",
            "MATCH (a:Node)-[r]->(b:Node) RETURN a.id, type(r), b.id",
            "MATCH (s:IndexState) WHERE s.key STARTS WITH 'scanner_entry:' RETURN s.key, s.value",
        )
        # 图库文件同一时刻只能由一个进程打开，所以逐条执行。
        nodes, edges, diagnostics = (run_gql(args, q) for q in queries)
        self.nodes = {row[0]: row for row in nodes}
        self.edges = edges
        self.files = {row[2] for row in nodes if row[2]}
        self.targets = collections.defaultdict(set)      # (页, 归属) -> 目标 id
        self.page_targets = collections.defaultdict(set)  # 页 -> 目标 id
        self.model_links = collections.defaultdict(set)   # model -> model（不分方向）
        self.out = collections.defaultdict(set)
        for source, kind, target in edges:
            self.out[source].add(target)
            owner = page_owner(source)
            # 组件的层级包含关系不算引用，否则页内每个组件都会显得「在别处有边」。
            if owner and kind != "Contains":
                self.targets[owner].add(target)
                self.page_targets[owner[0]].add(target)
            if source.startswith("model:") and target.startswith("model:"):
                self.model_links[source].add(target.lower())
        self.owner_text = collections.defaultdict(str)
        for node_id, _, _, meta in nodes:
            owner = page_owner(node_id)
            if owner and meta:
                self.owner_text[owner] += meta.replace('\\"', '"') + "\n"
        self.diagnosed = collections.defaultdict(set)     # 文件 -> 诊断所在的 json 路径
        for key, value in diagnostics:
            for item in json.loads(value)["occurrences"]:
                location = item["location"]
                self.diagnosed[location["source_file"]].add(
                    (item["code"], location.get("json_path") or "", location.get("node_id") or ""))


# ---------------------------------------------------------------- 原始文件侧


class Tally:
    def __init__(self):
        self.rows = collections.defaultdict(collections.Counter)
        self.samples = collections.defaultdict(list)

    def add(self, kind, key, status, sample):
        self.rows[(kind, key)][status] += 1
        if status not in ("linked", "diagnosed"):
            bucket = self.samples[(kind, key, status)]
            if len(bucket) < 3:
                bucket.append(sample)


def strip_quoted(text):
    """去掉表达式里的字符串字面量；模板串 ${…} 里的内容仍是表达式，要保留。"""
    if "${" in text:
        return " ".join(re.findall(r"\$\{([^}]*)\}", text))
    return re.sub(r"'[^']*'|\"[^\"]*\"", " ", text)


def expressions(value, whole):
    """整串就是 <数据源>.<字段> 时原样返回（字段名可以含空格和括号），否则按表达式处理。"""
    if whole and whole.match(value):
        return value
    return strip_quoted(value)


class Page:
    def __init__(self, path, data, project):
        self.path, self.data, self.project = path, data, project
        self.sources = {s["id"]: s for s in data.get("sources") or [] if isinstance(s.get("id"), str)}
        self.params = {p.get("name") for p in data.get("params") or []} | \
                      {p.get("id") for p in data.get("params") or []}
        self.params -= {None, ""}
        # 页面内按 id 写参数，图里按 name 建节点；没有 name 的只能按 id。
        self.param_names = {p.get("id"): p.get("name") or p.get("id") for p in data.get("params") or []}
        self.param_ids = {name: ident for ident, name in self.param_names.items()}
        self.components, self.actions = collections.defaultdict(list), []
        self._collect(data.get("canvas"))
        names = sorted(self.sources, key=len, reverse=True)
        self.model_ref = self.whole_ref = None
        if names:
            alt = "|".join(map(re.escape, names))
            self.model_ref = re.compile(r"(?<![\w.$\u4e00-\u9fff])(%s)\.(%s)" % (alt, IDENT))
            self.whole_ref = re.compile(r"^(%s)\.[^=<>!'\"{}&|+*,]+$" % alt)
        comps = sorted(set(self.components) - set(self.sources), key=len, reverse=True)
        self.comp_ref = re.compile(r"(?<![\w.$\u4e00-\u9fff])(%s)(?![\w(\u4e00-\u9fff])" %
                                   "|".join(map(re.escape, comps))) if comps else None
        params = sorted(self.params - set(comps) - set(self.sources), key=len, reverse=True)
        self.param_ref = re.compile(r"(?<![\w.$\u4e00-\u9fff])(%s)(?![\w(.\u4e00-\u9fff])" %
                                    "|".join(map(re.escape, params))) if params else None

    def _collect(self, value, owner="canvas"):
        if isinstance(value, dict):
            if isinstance(value.get("actionType"), str):
                self.actions.append((owner, value))
            elif is_component(value):
                owner = value["id"]
                self.components[owner].append(value)
            for child in value.values():
                self._collect(child, owner)
        elif isinstance(value, list):
            for child in value:
                self._collect(child, owner)

    def strings(self):
        """逐个给出 (归属, 键名, 是否在动作里, 字符串, json 路径)。"""
        def walk(value, key, owner, in_action, where):
            if isinstance(value, dict):
                if isinstance(value.get("actionType"), str):
                    in_action = value["actionType"]
                elif is_component(value):
                    owner, in_action = value["id"], None
                for name, child in value.items():
                    yield from walk(child, name, owner, in_action, where + "." + name)
            elif isinstance(value, list):
                for index, child in enumerate(value):
                    yield from walk(child, key, owner, in_action, "%s[%d]" % (where, index))
            elif isinstance(value, str) and value:
                yield owner, key, in_action, value, where
        yield from walk(self.data.get("canvas"), "", "canvas", None, "canvas")
        for index, source in enumerate(self.data.get("sources") or []):
            # 内嵌数据流的内部结构和 .tbl 相同，由 check_dataflow 处理。
            outer = {k: v for k, v in source.items() if k != "content"}
            for _, key, _, value, where in walk(outer, "", "", None, "sources[%d]" % index):
                yield source.get("id") or "", "source." + key, None, value, where


def resolve(reference, base_file, project):
    """把引用写法解析成项目内路径；解析不了返回 None。"""
    text = reference.strip().split("?", 1)[0]
    app = re.match(r"(app/[^/]+\.app)/", base_file)
    prefixes = {"$DATA:": "data/tables", "$APP:": "app", "$ANA:": "ana",
                "$TAPP:": app.group(1) if app else ""}
    for prefix, folder in prefixes.items():
        if text.startswith(prefix):
            return posixpath.normpath(posixpath.join(folder, text[len(prefix):].lstrip("/")))
    if text.startswith("$") or "://" in text:
        return None
    if text.startswith("/"):
        inner = text[1:].partition("/")[2]
        return inner if inner in project.files else None
    candidates = [posixpath.normpath(posixpath.join(posixpath.dirname(base_file), text)),
                  posixpath.normpath(posixpath.join("data/tables", text))]
    return next((c for c in candidates if c in project.files), candidates[0])


class Project:
    def __init__(self, root):
        self.root = root
        self.files = {p.relative_to(root).as_posix() for p in root.rglob("*") if p.is_file()}
        self.tables = {}
        self.pages = {}
        for path in sorted(self.files):
            if path.endswith(".tbl"):
                self.tables[path] = self.load(path)

    def load(self, path):
        try:
            return json.loads((self.root / path).read_text("utf-8-sig"))
        except (OSError, ValueError) as error:
            fail("cannot read %s: %s" % (path, error))

    def page(self, path):
        if path not in self.pages:
            self.pages[path] = self.load(path)
        return self.pages[path]

    def table_ids(self, path):
        """一张表在图里可能用的两个节点 id：文件名和物理表名。"""
        ids = {"model:" + posixpath.basename(path)[:-4].lower()}
        name = (self.tables[path].get("properties") or {}).get("dbTableName")
        if name:
            ids.add("model:" + name.lower())
        return ids


# ---------------------------------------------------------------- 逐类核对


def check_file_types(project, graph, tally):
    interesting = (".spg", ".tbl", ".dash", ".rpt", ".tpg", ".mpg", ".action.ts")
    for path in sorted(project.files):
        kind = next((e for e in interesting if path.endswith(e)), None)
        if posixpath.basename(path) == "custom.ts":
            kind = "custom.ts"
        if kind:
            # 表节点的 path 常被引用方的写法覆盖，所以表按节点 id 查。
            found = path in graph.files or path.endswith(".tbl") and \
                "model:" + posixpath.basename(path)[:-4] in graph.nodes
            tally.add("file has a node", kind, "linked" if found else "missing", path)


def check_table_link(kind, key, sources, reference, base, project, graph, tally, has_text=False):
    target = resolve(reference, base, project)
    if target is None or target not in project.tables:
        tally.add(kind + " (target file absent)", key, "missing", "%s -> %s" % (base, reference))
        return
    linked = any(graph.model_links[s] & project.table_ids(target) for s in sources)
    status = "linked" if linked else "text_only" if has_text else "missing"
    tally.add(kind, key, status, "%s -> %s" % (base, reference))


def check_dataflow(flow, sources, base, project, graph, tally, where):
    for node in (flow.get("nodes") or {}).values():
        kind = node.get("type")
        name = "%s %s node" % (where, kind)
        if kind == "ModelTable" and node.get("moduleTablePath"):
            check_table_link("dataflow reads table", name, sources, node["moduleTablePath"], base,
                             project, graph, tally)
        elif kind in ("DbTable", "Sql", "Script", "FileInput"):
            text = node.get("dbTableName") or node.get("tableName") or node.get("scriptName") or \
                node.get("fileName") or node.get("sql") or ""
            found = any(text.lower() in t for s in sources for t in graph.model_links[s]) if text else False
            tally.add("dataflow reads outside source", name, "linked" if found else "missing",
                      "%s: %s" % (base, text[:60]))


def check_tables(project, graph, tally):
    stems = collections.defaultdict(list)
    for path, data in project.tables.items():
        stem = posixpath.basename(path)[:-4]
        stems[stem].append(path)
        model = "model:" + stem
        fields = {t for t in graph.out[model] if t.startswith("field:")}
        for group in ("dimensions", "measures"):
            for column in data.get(group) or []:
                names = {column.get("name"), column.get("dbfield")} - {None, ""}
                found = any("field:%s.%s" % (stem, n) in fields for n in names)
                tally.add("table has column", group, "linked" if found else "missing",
                          "%s: %s" % (path, column.get("name")))
                if column.get("dimensionPath"):
                    check_table_link("column refers to dimension table", "dimensionPath", [model],
                                     column["dimensionPath"], path, project, graph, tally)
                if column.get("originalField") and column.get("originalNode"):
                    field = ["field:%s.%s" % (stem, n) for n in names]
                    found = any(t.startswith("field:") for f in field for t in graph.out[f])
                    text = any((graph.nodes.get(f) or [None] * 4)[3] and
                               "originalField" in graph.nodes[f][3] for f in field)
                    tally.add("column comes from column", "originalField",
                              "linked" if found else "text_only" if text else "missing",
                              "%s: %s <- %s.%s" % (path, column.get("name"), column["originalNode"],
                                                   column["originalField"]))
        properties = data.get("properties") or {}
        for reference in properties.get("depends") or []:
            check_table_link("dataflow runs after table", "depends", [model], reference, path,
                             project, graph, tally)
        check_dataflow(data.get("dataFlow") or {}, [model], path, project, graph, tally, ".tbl")
    for stem, paths in stems.items():
        for path in paths:
            tally.add("table has its own node", "file name", "linked" if len(paths) == 1 else "missing",
                      "%s shares model:%s with %d other file(s)" % (path, stem, len(paths) - 1))


def status_of(graph, page, owner, exact, partial, text):
    """exact/partial 都是对目标 id 的判断函数。"""
    own = graph.targets[(page, owner)]
    if any(exact(t) for t in own):
        return "linked"
    if partial and any(partial(t) for t in own):
        return "partial"
    if any(exact(t) for t in graph.page_targets[page]):
        return "elsewhere"
    if text in graph.owner_text[(page, owner)]:
        return "text_only"
    return "missing"


def check_page(page, project, graph, tally):
    path = page.path
    nodes = graph.nodes
    for ident, items in page.components.items():
        found = "comp:%s|%s" % (path, ident) in nodes
        tally.add("page has component", items[0]["type"] if not found else "id",
                  "linked" if found else "missing", "%s: %s" % (path, ident))
        # 同一页里重复的 id 在图里只剩一个节点，扫描器用 SCANNER_DUPLICATE_COMPONENT_ID 报告。
        if len(items) > 1:
            tally.rows[("page has component", "repeated id")]["diagnosed"] += len(items) - 1
    for owner, action in page.actions:
        found = "action:%s|%s|%s" % (path, owner, action.get("id")) in nodes
        tally.add("component has action", "id", "linked" if found else "missing",
                  "%s: %s.%s" % (path, owner, action.get("id")))
        for kind, key in (("webAPI", "url"), ("script", "scriptFunction")):
            if action["actionType"] == kind and action.get(key):
                node = "action:%s|%s|%s" % (path, owner, action.get("id") or "")
                hit = any(t.startswith("script:") for t in graph.out[node])
                noted = any(at == [key, node] for _, *at in graph.diagnosed[path])
                tally.add("action calls script", "%s.%s" % (kind, key),
                          "linked" if hit else "diagnosed" if noted else "missing",
                          "%s: %s" % (path, action[key].partition("?")[0][:80]))
        if action["actionType"] == "link":
            check_link_action(page, owner, action, project, graph, tally)
    for ident, component in ((i, c) for i, items in page.components.items() for c in items):
        if component["type"].startswith("embed") and isinstance(component.get("resPath"), int):
            check_page_link("component embeds file", page, ident, component["resPath"], project, graph,
                            tally)

    for ident, source in page.sources.items():
        model = "model:%s|%s" % (path, ident)
        if source.get("path"):
            check_table_link("page source reads table", source.get("modelType") or "?", [model],
                             source["path"], path, project, graph, tally)
        if isinstance(source.get("content"), dict):
            check_dataflow(source["content"].get("dataFlow") or {}, [model], path, project, graph, tally,
                           "page dataflow")

    for owner, key, in_action, value, where in page.strings():
        bare = key.split(".")[-1]
        if bare in NOT_REFERENCE_KEYS and "${" not in value:
            continue
        place = "source" if key.startswith("source.") else "action" if in_action else "component"
        label = "%s.%s" % (in_action, key) if in_action else key
        sample = "%s: %s.%s = %s" % (path, owner, key, value[:80])
        if value in page.sources:
            target = "model:%s|%s" % (path, value)
            prefix = "field:%s|%s." % (path, value)
            tally.add(place + " uses data source", label, status_of(
                graph, path, owner, lambda t: t == target or t.startswith(prefix), None, value), sample)
            continue
        text = expressions(value, page.whole_ref)
        if page.model_ref:
            for model, field in sorted(set(page.model_ref.findall(text))):
                prefix = "field:%s|%s." % (path, model)

                def exact(t, prefix=prefix, field=field):
                    return t.startswith(prefix) and re.match(re.escape(field) + r"(?![\w$])", t[len(prefix):])
                node = "model:%s|%s" % (path, model)
                tally.add(place + " uses field", label, status_of(
                    graph, path, owner, exact, lambda t, n=node: t == n, "%s.%s" % (model, field)), sample)
        if page.comp_ref and place != "source" or page.comp_ref and bare in ("exp", "value"):
            for other in sorted(set(page.comp_ref.findall(text)) - {owner}):
                target = "comp:%s|%s" % (path, other)
                tally.add(place + " uses component", label, status_of(
                    graph, path, owner, lambda t, g=target: t == g, None, other), sample)
        if page.param_ref and (bare.lower().endswith(("exp", "condition", "value")) or "${" in value):
            for param in sorted(set(page.param_ref.findall(text))):
                target = "param:%s|%s" % (path, page.param_names.get(param, param))
                tally.add(place + " uses page parameter", label, status_of(
                    graph, path, owner, lambda t, g=target: t == g, None, param), sample)


def check_link_action(page, owner, action, project, graph, tally):
    # targetType 为 url 时 path 是改类型前留下的旧值，平台不用它。
    if action.get("targetType") != "url":
        if isinstance(action.get("path"), int):
            check_page_link("action opens file", page, owner, action["path"], project, graph, tally)
            check_passed_params(page, owner, action, project, graph, tally)
        return
    link = re.search(r"/([^\s?#'\"]+\.(?:spg|mpg|tpg|rpt|dash))(?![\w.])", unquote(action.get("url") or ""))
    if link:
        inner = "/" + link.group(1).partition("://")[2].partition("/")[2] if "://" in link.group(1) \
            else "/" + link.group(1)
        target = next((f for f in (inner[i + 1:] for i, c in enumerate(inner) if c == "/")
                       if f in project.files), None)
        if target:
            found = any(t.partition(":")[2] == target for t in graph.targets[(page.path, owner)])
            tally.add("action opens file", "by URL", "linked" if found else "missing",
                      "%s: %s -> %s" % (page.path, owner, target))


def check_passed_params(page, owner, action, project, graph, tally):
    """传给目标页面的参数，和目标页面里使用它的组件，必须落在同一个节点上。"""
    refs = page.data.get("referenceResources") or []
    reference = refs[action["path"]] if 0 <= action["path"] < len(refs) else None
    target = resolve(reference, page.path, project) if isinstance(reference, str) else None
    if target not in project.files or not target.endswith(".spg"):
        return
    content = project.page(target)
    ids = {p.get("name"): p.get("id") for p in content.get("params") or []}
    text = json.dumps(content.get("canvas"), ensure_ascii=False)
    for item in action.get("data") or []:
        name, ident = item.get("name"), ids.get(item.get("name"))
        if not ident or not re.search(r"(?<![\w.])%s(?!\w)" % re.escape(ident), text):
            continue
        nodes = {"param:%s|%s" % (target, n) for n in (name, ident)}
        sent = nodes & graph.targets[(page.path, owner)]
        shared = sent & graph.page_targets[target]
        tally.add("passed parameter reaches its users", "link.data",
                  "linked" if shared else "partial" if sent else "missing",
                  "%s: %s -> %s %s" % (page.path, owner, target, name))


def check_page_link(kind, page, owner, index, project, graph, tally):
    refs = page.data.get("referenceResources") or []
    reference = refs[index] if 0 <= index < len(refs) else None
    if not isinstance(reference, str):
        reference = (reference or {}).get("path") if isinstance(reference, dict) else None
    target = resolve(reference, page.path, project) if reference else None
    suffix = "." + reference.split("?")[0].rsplit(".", 1)[-1] if reference and "." in reference else "none"
    own = graph.targets[(page.path, owner)]
    if target and any(t.partition(":")[2] == target for t in own):
        status = "linked"
    elif any(code == "SCANNER_UNRESOLVED_REFERENCE" and owner in re.split(r"[:|]", node)
             for code, _, node in graph.diagnosed[page.path]):
        status = "diagnosed"
    else:
        status = "missing"
    tally.add(kind, "to " + suffix, status, "%s: %s -> %s" % (page.path, owner, reference))


# ---------------------------------------------------------------- 误报方向


def check_edges(pages, project, graph):
    """边的目标名必须出现在归属者自己的 JSON 里；canvas 级归属用整页文本。"""
    result, samples = collections.defaultdict(collections.Counter), collections.defaultdict(list)
    texts = {}

    def own_text(page, owner):
        if (page.path, owner) not in texts:
            source = page.sources.get(owner)
            node = source if source is not None else page.components.get(owner)
            texts[(page.path, owner)] = json.dumps(node or page.data, ensure_ascii=False)
        return texts[(page.path, owner)]

    for source, kind, target in graph.edges:
        owner = page_owner(source)
        page = pages.get(owner[0]) if owner else None
        if page is None:
            continue
        prefix, _, rest = target.partition(":")
        if prefix not in ("field", "model", "comp", "param") or "|" not in rest:
            continue
        name = rest.partition("|")[2]
        if prefix == "param":
            name = name if name in own_text(page, owner[1]) else page.param_ids.get(name, name)
        if name.endswith((".*", ".totalRowCount__")):
            name = name.rpartition(".")[0]
        if prefix == "param" and rest.partition("|")[0] != page.path:
            continue  # 传给目标页的参数，由目标页声明
        if owner[1] == name or (prefix == "comp" and kind in ("Contains", "ActionControlsComponent")):
            continue
        # 字段可以单独写，数据源由外层列表的 dataSet 决定；insertData 等动作也把两者分开写。
        # 提交类动作的字段写在被提交的组件上。
        text = own_text(page, owner[1])
        model, _, field = name.partition(".")
        ok = name in text or (field in text and model in page.sources if field else name in text)
        if prefix == "model":
            ok = ok or name in page.sources and name in own_text(page, "")
        if not ok and kind in ("ActionWrites", "FieldWrite", "ActionValidates", "ActionLoadsData"):
            ok = name in own_text(page, "")
        result[kind]["supported" if ok else "unsupported"] += 1
        if not ok and len(samples[kind]) < 3:
            samples[kind].append("%s -> %s" % (source, target))

    known = set()
    for path in project.tables:
        known |= project.table_ids(path)
    for page in pages.values():
        known |= {("model:%s|%s" % (page.path, s)).lower() for s in page.sources}
    invented = [n for n, row in graph.nodes.items() if row[1] == "Model" and n.lower() not in known]
    unknown = set(invented)
    touching = sum(1 for source, _, target in graph.edges if source in unknown or target in unknown)
    return result, samples, invented, touching


def check_used_columns(project, graph):
    """页面读写的物理表字段，表文件里是否真有这一列。totalRowCount__ 和 * 是平台的隐含写法。"""
    columns = collections.defaultdict(set)
    for path, data in project.tables.items():
        for group in ("dimensions", "measures"):
            for column in data.get(group) or []:
                columns[posixpath.basename(path)[:-4]] |= {column.get("name"), column.get("dbfield")}
    result, samples = collections.Counter(), []
    for source, kind, target in graph.edges:
        if kind in ("Contains", "FieldAlias") or not target.startswith("field:") or "|" in target:
            continue
        table, _, field = target[len("field:"):].partition(".")
        if table not in columns:
            status = "table has no file"
        elif field in columns[table] or field in ("totalRowCount__", "*"):
            status = "column exists"
        else:
            status = "no such column"
            samples.append("%s -> %s" % (source, target))
        result[status] += 1
    return result, samples[:10]


# ---------------------------------------------------------------- 输出


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n", 1)[0])
    parser.add_argument("--bin", required=True)
    parser.add_argument("--project-dir", required=True)
    parser.add_argument("--project-ref", required=True)
    parser.add_argument("--graph-db", required=True)
    parser.add_argument("--json")
    parser.add_argument("--no-samples", action="store_true")
    parser.add_argument("--timeout-secs", type=int, default=600)
    args = parser.parse_args()

    root = Path(args.project_dir)
    if not root.is_dir():
        fail("not a directory: %s" % root)
    with ThreadPoolExecutor(1) as pool:  # 查询在子进程里跑，同时在这里读项目文件
        loading = pool.submit(Graph, args)
        project = Project(root)
        pages = {p: Page(p, project.load(p), project) for p in sorted(project.files) if p.endswith(".spg")}
        graph = loading.result()

    tally = Tally()
    check_file_types(project, graph, tally)
    check_tables(project, graph, tally)
    for page in pages.values():
        check_page(page, project, graph, tally)
    supported, bad_samples, invented, touching = check_edges(pages, project, graph)
    used_columns, column_samples = check_used_columns(project, graph)

    kinds = collections.defaultdict(collections.Counter)
    for (kind, _), counts in tally.rows.items():
        kinds[kind].update(counts)
    report = {
        "nodes": len(graph.nodes), "edges": len(graph.edges),
        "coverage": {k: dict(v) for k, v in kinds.items()},
        "coverage_by_key": [
            {"kind": k, "key": key, **{s: c.get(s, 0) for s in STATUSES},
             **({} if args.no_samples else {"samples": {
                 s: tally.samples[(k, key, s)] for s in STATUSES if tally.samples.get((k, key, s))}})}
            for (k, key), c in sorted(tally.rows.items())],
        "used_columns": dict(used_columns),
        "edge_support": {k: dict(v) for k, v in supported.items()},
        "invented_models": len(invented), "edges_touching_invented_models": touching,
    }
    if not args.no_samples:
        report["unsupported_samples"] = dict(bad_samples)
        report["used_column_samples"] = column_samples
        report["invented_model_samples"] = sorted(invented)[:20]
    if args.json:
        Path(args.json).write_text(json.dumps(report, ensure_ascii=False, indent=1), "utf-8")

    def table(rows):
        print("%-46s %7s %7s  " % ("", "total", "linked") + " ".join("%9s" % s for s in STATUSES[1:]))
        for label, counts in rows:
            total = sum(counts.values())
            print("%-46s %7d %6.1f%%  " % (label[:46], total, 100.0 * counts["linked"] / total) +
                  " ".join("%9d" % counts[s] for s in STATUSES[1:]))

    print("graph: %d nodes, %d edges\n\nreferences in the files, and whether the graph has them"
          % (len(graph.nodes), len(graph.edges)))
    table(sorted(kinds.items()))
    print("\nkeys with the most references not linked")
    worst = sorted(tally.rows.items(), key=lambda x: x[1]["linked"] - sum(x[1].values()))[:30]
    table([("%s / %s" % k, c) for k, c in worst if sum(c.values()) > c["linked"]])
    print("\nedges whose target is not named by the owner in the file")
    for kind, counts in sorted(supported.items()):
        print("%-26s %7d supported %6d unsupported" % (kind, counts["supported"], counts["unsupported"]))
    print("\nModel nodes with no table file, page source or output table: %d, with %d edges"
          % (len(invented), touching))
    print("physical table fields used by pages: "
          + ", ".join("%s %d" % item for item in sorted(used_columns.items())))


if __name__ == "__main__":
    main()
