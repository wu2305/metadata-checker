#!/usr/bin/env python3
"""图的速度实测：在真实项目上量建图、增量建图和查询，可与另一个版本在同一轮里对比。

为什么需要它：Criterion 用例跑在小夹具上，看不出两件事——命令行每条查询都要付打开和
关闭图库的钱，以及改一个文件也要重写整张图。两者都只在大项目上才明显。

每一轮、每个版本依次做：
- full build       空目录全量建图
- no-change build  什么都没改，再建一次
- one-page build   给一个中等大小的页面末尾加一个换行（内容哈希变，语义不变），再建一次
- open / close     在进程内打开、关闭图库
- 七条固定查询     在进程内执行，图库已打开；目标表取入边最多的那张
- CLI query        命令行执行一条最便宜的查询，即用户实际等待的时间

给了 `--base-bin` 与 `--base-probe` 时，两个版本逐轮交替先后执行，抵消机器快慢的漂移；
中位数比基准慢超过 `--threshold`（默认 20%）且多出 `--min-delta-ms`（默认 5 ms）以上的项
会标出来，并以退出码 2 结束。共享机器上的绝对数字没有可比性，只看同一轮里的比例。

项目会先复制到临时目录，不改动原目录。每次建图、查询都检查退出码，失败即报错退出。

用法：
    cargo build --bin metadata-checker --example graph_query_probe
    python3 tools/graph-speed.py --bin target/debug/metadata-checker \
        --probe target/debug/examples/graph_query_probe --project-dir <项目目录> \
        [--base-bin … --base-probe …] [--rounds 3] [--keyword 客户] [--json out.json]
"""

import argparse
import json
import os
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path

PROJECT_REF = "graph-speed"
QUERY_REPEATS = 5
BUSIEST_TABLE = ("MATCH (a:Node)-[r]->(b:Node) WHERE b.node_type = 'Model' "
                 "RETURN b.id, count(a) AS users ORDER BY users DESC LIMIT 1")


def fail(message):
    print("graph-speed: " + message, file=sys.stderr)
    sys.exit(1)


def quote(text):
    if "'" in text or "\\" in text:
        fail("cannot use this text in a query: " + text)
    return "'" + text + "'"


def queries(table, keyword):
    t = quote(table)
    return {
        "count all nodes": "MATCH (n:Node) RETURN count(n)",
        "node by id": "MATCH (n:Node) WHERE n.id = %s RETURN n.name" % t,
        "name contains keyword": "MATCH (n:Node) WHERE n.name CONTAINS %s RETURN n.id" % quote(keyword),
        "table readers, table last": "MATCH (a:Node)-[r:Reads]->(b:Node) WHERE b.id = %s RETURN a.id" % t,
        "table readers, table first": "MATCH (b:Node)<-[r:Reads]-(a:Node) WHERE b.id = %s RETURN a.id" % t,
        "two dataflow hops": "MATCH (a:Node)-[:DataflowInput]->(b:Node)-[:DataflowInput]->(c:Node) "
                             "RETURN count(a)",
        "three hops from table": "MATCH (a:Node)-[:Contains]->(b:Node)-[:FieldAlias]->(c:Node)"
                                 "<-[:Contains]-(d:Node) WHERE d.id = %s RETURN count(a)" % t,
    }


def timed(cmd):
    """返回 (毫秒, 峰值内存 MB, 标准输出)。"""
    with tempfile.TemporaryFile() as out, tempfile.TemporaryFile() as err:
        started = time.perf_counter()
        process = subprocess.Popen(cmd, stdout=out, stderr=err)
        _, status, usage = os.wait4(process.pid, 0)
        elapsed = (time.perf_counter() - started) * 1000
        process.returncode = os.waitstatus_to_exitcode(status)
        out.seek(0)
        err.seek(0)
        if process.returncode != 0:
            fail("%s\nexit %d: %s" % (" ".join(cmd), process.returncode,
                                     err.read().decode("utf-8", "replace")[-800:]))
        scale = 1024 * 1024 if sys.platform == "darwin" else 1024
        return elapsed, usage.ru_maxrss / scale, out.read()


class Probe:
    def __init__(self, probe, db):
        self.process = subprocess.Popen([probe, db, PROJECT_REF], stdin=subprocess.PIPE,
                                        stdout=subprocess.PIPE, text=True, encoding="utf-8")
        self.open_ms = self.read()["open_ms"]

    def read(self):
        line = self.process.stdout.readline()
        if not line:
            fail("query probe stopped with exit code %s" % self.process.wait())
        return json.loads(line)

    def query(self, text):
        self.process.stdin.write(text + "\n")
        self.process.stdin.flush()
        return self.read()

    def close(self):
        self.process.stdin.close()
        value = self.read()["close_ms"]
        if self.process.wait() != 0:
            fail("query probe failed while closing")
        return value


def build(binary, project, db):
    cmd = [binary, "--project-dir", str(project), "--build-graph", "--graph-db-path", db,
           "--project-ref", PROJECT_REF]
    elapsed, memory, out = timed(cmd)
    return elapsed, memory, json.loads(out)


def run_round(binary, probe_binary, project, page, keyword, record, facts):
    """一个版本的一整轮；结束后删除它的图库，避免多代图库占满磁盘。"""
    with tempfile.TemporaryDirectory(prefix="graph-speed-db-") as folder:
        db = os.path.join(folder, "x.grafeo")
        elapsed, memory, report = build(binary, project, db)
        record("full build", elapsed)
        facts["peak memory of full build, MB"] = round(memory)
        facts["nodes"], facts["edges"] = report["node_count"], report["edge_count"]
        facts["graph file, MB"] = round(sum(
            p.stat().st_size for p in Path(folder).glob("*.grafeo") if p.is_file()) / 1e6)

        elapsed, _, report = build(binary, project, db)
        if report["dirty"]:
            fail("the no-change build found %d changed files" % report["dirty"])
        record("no-change build", elapsed)

        original = page.read_bytes()
        page.write_bytes(original + b"\n")
        try:
            elapsed, _, report = build(binary, project, db)
        finally:
            page.write_bytes(original)
        if not report["dirty"]:
            fail("the one-page build did not notice the change")
        # 引用这一页的页面也要重读，所以会多于 1
        facts["files read again after a one-page change"] = report["dirty"]
        record("one-page build", elapsed)

        probe = Probe(probe_binary, db)
        record("open", probe.open_ms)
        busiest = probe.query(BUSIEST_TABLE)["first_row"]
        if not busiest:
            fail("this project has no edge to any table")
        facts["table used in queries"] = busiest[0]
        for name, text in queries(busiest[0], keyword).items():
            runs = [probe.query(text) for _ in range(QUERY_REPEATS)]
            record("query: " + name, statistics.median(r["ms"] for r in runs))
            facts["rows: " + name] = runs[0]["row_count"]
        record("close", probe.close())

        elapsed, _, _ = timed([binary, "--graph-db-path", db, "--project-ref", PROJECT_REF, "--gql",
                               "MATCH (n:Node) RETURN count(n)"])
        record("CLI query", elapsed)


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n", 1)[0])
    parser.add_argument("--bin", required=True)
    parser.add_argument("--probe", required=True)
    parser.add_argument("--project-dir", required=True)
    parser.add_argument("--base-bin")
    parser.add_argument("--base-probe")
    parser.add_argument("--rounds", type=int, default=3)
    parser.add_argument("--keyword", default="客户")
    parser.add_argument("--threshold", type=float, default=0.20)
    parser.add_argument("--min-delta-ms", type=float, default=5.0)
    parser.add_argument("--json")
    args = parser.parse_args()
    if bool(args.base_bin) != bool(args.base_probe):
        fail("--base-bin and --base-probe must be given together")
    if args.rounds < 1:
        fail("--rounds must be at least 1")

    versions = {"this": (args.bin, args.probe)}
    if args.base_bin:
        versions["base"] = (args.base_bin, args.base_probe)
    times = {v: {} for v in versions}
    facts = {v: {} for v in versions}

    with tempfile.TemporaryDirectory(prefix="graph-speed-project-") as folder:
        project = Path(folder) / "project"
        shutil.copytree(args.project_dir, project)
        pages = sorted(project.rglob("*.spg"), key=lambda p: (p.stat().st_size, str(p)))
        if not pages:
            fail("no .spg page in " + args.project_dir)
        page = pages[len(pages) // 2]
        for index in range(args.rounds):
            order = list(versions)
            for version in order if index % 2 == 0 else reversed(order):
                def record(name, value, version=version):
                    times[version].setdefault(name, []).append(value)
                run_round(*versions[version], project, page, args.keyword, record, facts[version])

    medians = {v: {k: statistics.median(x) for k, x in t.items()} for v, t in times.items()}
    slower = []
    print("%-36s %12s %20s" % ("median of %d rounds" % args.rounds, "ms", "min to max") +
          ("%12s %8s" % ("base ms", "change") if args.base_bin else ""))
    for name, value in medians["this"].items():
        runs = times["this"][name]
        line = "%-36s %12.1f %20s" % (name, value, "%.1f to %.1f" % (min(runs), max(runs)))
        if args.base_bin:
            base = medians["base"][name]
            change = value / base - 1
            line += "%12.1f %+7.0f%%" % (base, change * 100)
            if change > args.threshold and value - base > args.min_delta_ms:
                slower.append(name)
                line += "  SLOWER"
        print(line)
    print()
    for name, value in facts["this"].items():
        print("%-42s %s" % (name, value))
    if args.json:
        Path(args.json).write_text(json.dumps(
            {"rounds": args.rounds, "median_ms": medians, "runs_ms": times, "facts": facts,
             "slower": slower}, ensure_ascii=False, indent=1), "utf-8")
    if slower:
        sys.exit(2)


if __name__ == "__main__":
    main()
