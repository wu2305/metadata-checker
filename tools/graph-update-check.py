#!/usr/bin/env python3
"""随机改动语料的副本，检查「更新出来的图」与「从零构建的图」是否完全相同。

这条规则不需要人工给出期望值，所以能发现没有人想到要测的情形：删掉或改名的文件、
少了列的表、少了数据源或参数的页面。原语料不会被改动。

用法：
  python3 tools/graph-update-check.py --binary target/release/metadata-checker \
      --project-dir <项目目录> --rounds 10 --seed 1
"""

import argparse
import collections
import json
import pathlib
import random
import shutil
import subprocess
import tempfile

PROJECT_REF = "update-check"
SUFFIXES = (".tbl", ".spg", ".dash", ".rpt", ".tpg", ".mpg", ".ts")
QUERIES = {
    "节点": "MATCH (n:Node) RETURN n.id, n.node_type, n.path, n.name, n.meta, n.origin_file",
    "边": "MATCH (a:Node)-[r]->(b:Node) "
    "RETURN a.id, type(r), b.id, r.field_path, r.meta, r.origin_file",
    "诊断": "MATCH (s:IndexState) WHERE s.key STARTS WITH 'scanner_entry:' "
    "RETURN s.key, s.value",
}


def run(binary, database, *arguments):
    command = [binary, "--graph-db-path", str(database), "--project-ref", PROJECT_REF]
    result = subprocess.run([*command, *arguments], capture_output=True, text=True, check=False)
    if result.returncode != 0:
        raise SystemExit(f"运行失败：{result.stderr[-1500:]}")
    return json.loads(result.stdout)


def build(binary, project, database):
    run(binary, database, "--project-dir", str(project), "--build-graph")
    contents = {}
    for name, query in QUERIES.items():
        answer = run(binary, database, "--gql", query, "--gql-max-rows", "10000000")
        rows = answer["rows"]
        if answer.get("truncated"):
            raise SystemExit("查询结果被截断，比较没有意义")
        if name == "诊断":
            # 只比较诊断本身；条目里还有随扫描次序变化的内部记录
            rows = [
                [key, item]
                for key, value in rows
                for item in json.loads(value).get("occurrences") or []
            ]
        contents[name] = collections.Counter(
            json.dumps(row, ensure_ascii=False, sort_keys=True) for row in rows
        )
    return contents


def change(path):
    """改动一个文件，返回做了什么。"""
    action = random.choice(["delete", "rename", "shrink", "shrink", "shrink"])
    if action == "rename":
        stem, dot, suffix = path.name.partition(".")
        path.rename(path.with_name(f"{stem}_renamed{dot}{suffix}"))
        return "改名"
    if action == "shrink":
        try:
            content = json.loads(path.read_text(encoding="utf-8"))
        except ValueError:
            content = None
        keys = ("dimensions", "measures", "sources", "params")
        lists = [key for key in keys if isinstance(content, dict) and content.get(key)]
        if lists:
            key = random.choice(lists)
            for _ in range(max(1, len(content[key]) // 3)):
                content[key].pop(random.randrange(len(content[key])))
            path.write_text(json.dumps(content, ensure_ascii=False), encoding="utf-8")
            return f"减少 {key}"
    path.unlink()
    return "删除"


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--binary", required=True)
    parser.add_argument("--project-dir", required=True, type=pathlib.Path)
    parser.add_argument("--rounds", type=int, default=10)
    parser.add_argument("--seed", type=int, default=1)
    options = parser.parse_args()
    random.seed(options.seed)

    with tempfile.TemporaryDirectory(prefix="graph-update-check-") as work:
        work = pathlib.Path(work)
        project = work / "project"
        shutil.copytree(options.project_dir, project, ignore=shutil.ignore_patterns(".git"))
        updated = work / "updated.grafeo"
        build(options.binary, project, updated)
        for number in range(1, options.rounds + 1):
            for _ in range(random.choice([1, 3, 8])):
                files = [path for path in project.rglob("*") if path.name.endswith(SUFFIXES)]
                tables = [path for path in files if path.suffix == ".tbl"]
                # 表被引用得最多，改表最容易留下没有更新的页面
                pool = tables if tables and random.random() < 0.6 else files
                path = random.choice(sorted(pool))
                print(f"第 {number} 轮：{change(path)} {path.relative_to(project)}")
            fresh = work / f"fresh-{number}"
            fresh.mkdir()
            left = build(options.binary, project, updated)
            right = build(options.binary, project, fresh / "graph.grafeo")
            shutil.rmtree(fresh)
            for name in QUERIES:
                for label, extra in (
                    ("只在更新出来的图里", left[name] - right[name]),
                    ("只在从零构建的图里", right[name] - left[name]),
                ):
                    if extra:
                        examples = "\n".join(list(extra)[:5])
                        raise SystemExit(f"{name}不同，{label} {sum(extra.values())} 处：\n{examples}")
            print(f"第 {number} 轮：相同，{sum(left['边'].values())} 条边")


if __name__ == "__main__":
    main()
