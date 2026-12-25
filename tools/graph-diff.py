#!/usr/bin/env python3
"""比较两份 `.grafeo` 图：每一类节点、每一类边多了什么、少了什么，并各举几例。

修改扫描器之后，用改动前后的两个程序各扫一遍语料，再运行本脚本。只比总数看不出问题：
少连一千条、多连一千条，总数不变。每一类减少都要能逐条说清原因，见
docs/governance/correctness.md。

用法：
  python3 tools/graph-diff.py --binary target/release/metadata-checker \
      --project-ref <绑定> 旧.grafeo 新.grafeo
"""

import argparse
import collections
import json
import subprocess


def rows(binary, project_ref, database, query):
    command = [binary, "--graph-db-path", database, "--project-ref", project_ref]
    command += ["--gql", query, "--gql-max-rows", "10000000"]
    result = subprocess.run(command, capture_output=True, text=True, check=False)
    if result.returncode != 0:
        raise SystemExit(f"查询 {database} 失败：{result.stderr[-800:]}")
    answer = json.loads(result.stdout)
    if answer.get("truncated"):
        raise SystemExit(f"查询 {database} 的结果被截断，比较没有意义")
    return answer["rows"]


def kind(node_id):
    return node_id.split(":", 1)[0]


def contents(binary, project_ref, database):
    """节点、边、诊断各一个多重集；键的第一项是归类用的标签。"""

    def ask(query):
        return rows(binary, project_ref, database, query)

    nodes = collections.Counter(
        (node_type, node_id)
        for node_id, node_type in ask("MATCH (n:Node) RETURN n.id, n.node_type")
    )
    edges = collections.Counter()
    for source, target, edge_type, meta in ask(
        "MATCH (a:Node)-[r]->(b:Node) RETURN a.id, b.id, type(r), r.meta"
    ):
        place = json.loads(meta).get("source_field") if meta else None
        label = f"{edge_type} {kind(source)}->{kind(target)}"
        edges[(f"{label} ({place})" if place else label, source, target)] += 1
    reports = collections.Counter()
    for key, value in ask(
        "MATCH (s:IndexState) WHERE s.key STARTS WITH 'scanner_entry:' RETURN s.key, s.value"
    ):
        for item in json.loads(value).get("occurrences") or []:
            place = (item.get("location") or {}).get("json_path")
            reports[(item.get("code"), key, place, item.get("detail"))] += 1
    return {"节点": nodes, "边": edges, "诊断": reports}


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--binary", required=True, help="能读两份图的 metadata-checker")
    parser.add_argument("--project-ref", required=True)
    parser.add_argument("--examples", type=int, default=3)
    parser.add_argument("old")
    parser.add_argument("new")
    options = parser.parse_args()

    old = contents(options.binary, options.project_ref, options.old)
    new = contents(options.binary, options.project_ref, options.new)
    for name in old:
        print(f"{name}：{sum(old[name].values())} -> {sum(new[name].values())}")
        for sign, changed in (("少", old[name] - new[name]), ("多", new[name] - old[name])):
            groups = collections.defaultdict(list)
            for item in changed.elements():
                groups[item[0]].append(item[1:])
            for label, items in sorted(groups.items(), key=lambda group: -len(group[1])):
                print(f"  {sign} {len(items)}  {label}")
                for item in items[: options.examples]:
                    print("      ", *item)


if __name__ == "__main__":
    main()
