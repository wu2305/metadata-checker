#!/usr/bin/env python3
"""模拟一个项目被长期使用：反复改动语料的副本，检查「更新出来的图」与「从零构建的图」完全相同。

这条规则不需要人工给出期望值，所以能发现没有人想到要测的情形。每一步随机选一种改动：删改列、
数据源、参数、组件和动作，改名、移动、复制、互换文件，移动整个文件夹，弄坏文件，恢复原样，
内容变了但大小和修改时间都不变；构建也可能在任意时刻被强行终止，或者几个进程同时构建。
原语料不会被改动。

同一个 `--seed` 总是做同样的改动，发现不同后可以原样重放；`--until` 只重放前面几轮。
被终止的时刻随机器快慢而变，这一项不保证重放出同样的结果。

用法：
  python3 tools/graph-update-check.py --binary target/release/metadata-checker \
      --project-dir <项目目录> --rounds 10 --seed 1 --kill 0.3
"""

import argparse
import collections
import json
import os
import pathlib
import random
import shutil
import signal
import subprocess
import tempfile
import time

PROJECT_REF = "check/project"
SUFFIXES = (".tbl", ".spg", ".dash", ".rpt", ".tpg", ".mpg", ".ts")
QUERIES = {
    "节点": "MATCH (n:Node) RETURN n.id, n.node_type, n.path, n.name, n.meta, n.origin_file",
    "边": "MATCH (a:Node)-[r]->(b:Node) "
    "RETURN a.id, type(r), b.id, r.field_path, r.meta, r.origin_file",
    "诊断": "MATCH (s:IndexState) WHERE s.key STARTS WITH 'scanner_entry:' "
    "RETURN s.key, s.value",
}


def command(binary, database, *arguments):
    fixed = [binary, "--graph-db-path", str(database), "--project-ref", PROJECT_REF]
    return [*fixed, *arguments]


def run(binary, database, *arguments):
    line = command(binary, database, *arguments)
    result = subprocess.run(line, capture_output=True, text=True, check=False)
    if result.returncode != 0:
        raise SystemExit(f"运行失败：{result.stderr[-1500:]}")
    return json.loads(result.stdout)


def update(binary, project, database):
    started = time.monotonic()
    run(binary, database, "--project-dir", str(project), "--build-graph")
    return time.monotonic() - started


def contents(binary, database):
    found = {}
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
        found[name] = collections.Counter(
            json.dumps(row, ensure_ascii=False, sort_keys=True) for row in rows
        )
    return found


def interrupted_update(binary, project, database, moment):
    """开始构建，`moment` 秒后强行终止；已经构建完的不算。"""
    line = command(binary, database, "--project-dir", str(project), "--build-graph")
    with subprocess.Popen(
        line, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True
    ) as process:
        try:
            process.wait(moment)
            return False
        except subprocess.TimeoutExpired:
            os.killpg(process.pid, signal.SIGKILL)
            return True


def updates_at_once(binary, project, database):
    """两个进程同时构建同一份图：后来的可以排队，也可以报错退出，但不能弄坏图。"""
    line = command(binary, database, "--project-dir", str(project), "--build-graph")
    both = [
        subprocess.Popen(line, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        for _ in range(2)
    ]
    return [process.wait() for process in both]


def objects(value):
    """JSON 里全部非空的对象。"""
    if isinstance(value, dict):
        if value:
            yield value
        for child in value.values():
            yield from objects(child)
    elif isinstance(value, list):
        for child in value:
            yield from objects(child)


class Simulation:
    """一份会被反复改动的项目副本。"""

    def __init__(self, original, project, rng):
        self.original = original
        self.project = project
        self.rng = rng

    def files(self, *suffixes):
        found = self.project.rglob("*")
        return sorted(path for path in found if path.name.endswith(suffixes or SUFFIXES))

    def pick(self):
        # 表被引用得最多，改表最容易留下没有更新的页面
        tables = self.files(".tbl")
        pool = tables if tables and self.rng.random() < 0.5 else self.files()
        return self.rng.choice(pool)

    def edit(self, path, change):
        """改动 JSON 文件的内容；读不懂的文件不改。"""
        try:
            content = json.loads(path.read_text(encoding="utf-8-sig"))
        except ValueError:
            return None
        done = change(content)
        if done:
            path.write_text(json.dumps(content, ensure_ascii=False), encoding="utf-8")
        return done

    def shrink(self, path):
        def change(content):
            keys = ("dimensions", "measures", "sources", "params")
            lists = [key for key in keys if isinstance(content, dict) and content.get(key)]
            if not lists:
                return None
            key = self.rng.choice(lists)
            for _ in range(max(1, len(content[key]) // 3)):
                content[key].pop(self.rng.randrange(len(content[key])))
            return f"减少 {key}"

        return self.edit(path, change)

    def drop_part(self, path):
        """删掉一个组件、动作、步骤或属性。"""

        def change(content):
            holders = [item for item in objects(content) if len(item) > 1]
            if not holders:
                return None
            holder = self.rng.choice(holders)
            key = self.rng.choice(sorted(holder))
            del holder[key]
            return f"去掉一处 {key}"

        return self.edit(path, change)

    def swap_values(self, path):
        """同名属性的两个值互换：引用仍然成立，指向变了。"""

        def change(content):
            key = self.rng.choice(
                ("id", "dbfield", "name", "path", "field", "dimensionPath", "exp", "value", "dataSet")
            )
            holders = [item for item in objects(content) if isinstance(item.get(key), str)]
            if len(holders) < 2:
                return None
            one, other = self.rng.sample(holders, 2)
            one[key], other[key] = other[key], one[key]
            return f"互换两处 {key}"

        return self.edit(path, change)

    def rename_column(self, path):
        def change(content):
            columns = [item for item in objects(content) if isinstance(item.get("dbfield"), str)]
            if not columns:
                return None
            column = self.rng.choice(columns)
            column["dbfield"] = self.rng.choice(("RENAMED", column["dbfield"].swapcase()))
            return "列改名"

        return self.edit(path, change)

    def quiet_edit(self, path):
        """内容变了，大小与修改时间都不变，例如还原备份或同步工具写回的文件。"""
        before = path.stat()
        text = path.read_bytes()
        places = [at for at in range(len(text)) if text[at : at + 1].isdigit()]
        if not places:
            return None
        at = self.rng.choice(places)
        digit = b"1" if text[at : at + 1] != b"1" else b"2"
        path.write_bytes(text[:at] + digit + text[at + 1 :])
        os.utime(path, ns=(before.st_atime_ns, before.st_mtime_ns))
        return "改一个数字，大小和时间不变"

    def cut(self, path):
        text = path.read_bytes()
        path.write_bytes(text[: self.rng.randrange(len(text) + 1)])
        return "截断"

    def delete(self, path):
        path.unlink()
        return "删除"

    def rename(self, path):
        stem, dot, suffix = path.name.partition(".")
        name = self.rng.choice((f"{stem}_renamed", stem.swapcase()))
        target = path.with_name(f"{name}{dot}{suffix}")
        if target.exists():
            return None
        path.rename(target)
        return f"改名为 {target.name}"

    def folder(self):
        return self.rng.choice(sorted({path.parent for path in self.files()}))

    def move(self, path):
        target = self.folder() / path.name
        if target.exists():
            return None
        path.rename(target)
        return f"移到 {target.parent.relative_to(self.project)}"

    def copy(self, path):
        target = self.folder() / path.name
        if target.exists():
            return None
        shutil.copy2(path, target)
        return f"复制到 {target.parent.relative_to(self.project)}"

    def exchange(self, path):
        same = [other for other in self.files(path.suffix) if other != path]
        if not same:
            return None
        other = self.rng.choice(same)
        one, two = path.read_bytes(), other.read_bytes()
        path.write_bytes(two)
        other.write_bytes(one)
        return f"与 {other.relative_to(self.project)} 互换内容"

    def rename_folder(self, path):
        depth = len(path.relative_to(self.project).parts) - 1
        if depth < 1:
            return None
        folder = path.parents[self.rng.randrange(depth)]
        target = folder.with_name(f"m_{folder.name}")
        if target.exists() or folder == self.project:
            return None
        folder.rename(target)
        return f"文件夹 {folder.relative_to(self.project)} 改名为 {target.name}，其中"

    def restore(self, _path):
        """把几个文件恢复原样，改坏的、删掉的都算。"""
        kept = [path for path in self.original.rglob("*") if path.name.endswith(SUFFIXES)]
        count = self.rng.choice((1, 5, len(kept)))
        for source in self.rng.sample(sorted(kept), min(count, len(kept))):
            target = self.project / source.relative_to(self.original)
            target.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(source, target)
        return f"恢复 {count} 个文件，例如"

    def step(self):
        changes = {
            self.shrink: 3,
            self.drop_part: 3,
            self.swap_values: 3,
            self.rename_column: 2,
            self.quiet_edit: 1,
            self.cut: 1,
            self.delete: 1,
            self.rename: 2,
            self.move: 2,
            self.copy: 2,
            self.exchange: 1,
            self.rename_folder: 1,
            self.restore: 2,
        }
        while True:
            change = self.rng.choices(list(changes), list(changes.values()))[0]
            path = self.pick()
            done = change(path)
            if done:
                return f"{done} {path.relative_to(self.project)}"


def identity(name, row):
    """节点的 id，或者边的两端与类型。"""
    return tuple(json.loads(row)[: 1 if name == "节点" else 3])


def compare(updated, fresh):
    # 读不懂的文件在更新出来的图里留着上次读懂时的内容，并有诊断说明；从零构建时没有上次
    broken = set()
    for row in fresh["诊断"]:
        path, item = json.loads(row)
        if item["code"] == "SCANNER_FILE_PARSE_FAILED":
            broken.add(path.removeprefix("scanner_entry:"))
    for name in QUERIES:
        if broken and name != "诊断":
            # 几个文件共有的节点只记一个来源，可能一边记在坏文件上、另一边记在别的文件上
            sides = (updated[name], fresh[name])
            stale = {
                identity(name, row)
                for rows in sides
                for row in rows
                if json.loads(row)[-1] in broken
            }
            for rows in sides:
                for row in [row for row in rows if identity(name, row) in stale]:
                    del rows[row]
        for label, extra in (
            ("只在更新出来的图里", updated[name] - fresh[name]),
            ("只在从零构建的图里", fresh[name] - updated[name]),
        ):
            if extra:
                examples = "\n".join(sorted(extra)[:5])
                raise SystemExit(f"{name}不同，{label} {sum(extra.values())} 处：\n{examples}")


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--binary", required=True)
    parser.add_argument("--project-dir", required=True, type=pathlib.Path)
    parser.add_argument("--rounds", type=int, default=10)
    parser.add_argument("--until", type=int, help="只做到这一轮为止，用来重放")
    parser.add_argument("--seed", type=int, default=1)
    parser.add_argument("--kill", type=float, default=0.0, help="构建被强行终止的概率")
    parser.add_argument("--keep", type=pathlib.Path, help="在这个目录里进行，并留下改动后的项目")
    options = parser.parse_args()
    rng = random.Random(options.seed)
    # 终止的时刻另用一个随机数，不影响做哪些改动
    faults = random.Random(options.seed + 1)

    with tempfile.TemporaryDirectory(prefix="graph-update-check-") as work:
        work = options.keep or pathlib.Path(work)
        project = work / "project"
        shutil.copytree(options.project_dir, project, ignore=shutil.ignore_patterns(".git"))
        simulation = Simulation(options.project_dir, project, rng)
        updated = work / "updated.grafeo"
        slowest = update(options.binary, project, updated)
        for number in range(1, (options.until or options.rounds) + 1):
            for _ in range(rng.choice([1, 1, 3, 8])):
                print(f"第 {number} 轮：{simulation.step()}", flush=True)
            while faults.random() < options.kill:
                if faults.random() < 0.2:
                    print(f"第 {number} 轮：同时构建 {updates_at_once(options.binary, project, updated)}")
                    continue
                moment = faults.random() * slowest
                if interrupted_update(options.binary, project, updated, moment):
                    print(f"第 {number} 轮：构建 {moment:.2f} 秒后被终止")
                if faults.random() < 0.5:
                    print(f"第 {number} 轮：{simulation.step()}", flush=True)
            slowest = max(slowest, update(options.binary, project, updated))
            left = contents(options.binary, updated)
            fresh = work / f"fresh-{number}"
            fresh.mkdir()
            update(options.binary, project, fresh / "graph.grafeo")
            right = contents(options.binary, fresh / "graph.grafeo")
            shutil.rmtree(fresh)
            compare(left, right)
            print(f"第 {number} 轮：相同，{sum(left['边'].values())} 条边", flush=True)


if __name__ == "__main__":
    main()
