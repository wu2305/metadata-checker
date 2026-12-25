#!/usr/bin/env python3
"""随机弄坏语料副本里的文件，检查构建照样完成。

读不懂的文件只该让它自己缺席并留下诊断，不能让整个项目都建不成图。每一轮抽一批文件，
把其中若干属性换成别的类型、放进保留字符、删掉或截断内容，再从零构建。原语料不会被改动。

用法：
  python3 tools/graph-damage-check.py --binary target/release/metadata-checker \
      --project-dir <项目目录> --rounds 20 --seed 1
"""

import argparse
import json
import pathlib
import random
import shutil
import subprocess
import tempfile

SUFFIXES = (".tbl", ".spg", ".dash", ".rpt", ".tpg", ".mpg")
WRONG_VALUES = (None, 0, 1.5, True, "", " ", "a|b", "#", "@2", "${", "=", [], {}, [None], ["x"], {"id": None})


def containers(value):
    """文件里全部对象和列表，不含空的。"""
    if isinstance(value, (dict, list)) and value:
        yield value
        for child in value.values() if isinstance(value, dict) else value:
            yield from containers(child)


def damage(content, rng):
    try:
        root = json.loads(content.decode("utf-8-sig"))
    except ValueError:
        return content
    places = list(containers(root))
    if not places or rng.random() < 0.05:
        return content[: rng.randrange(len(content) + 1)]
    for _ in range(rng.randint(1, 6)):
        place = rng.choice(places)
        if not place:
            continue
        key = rng.choice(list(place) if isinstance(place, dict) else range(len(place)))
        action = rng.random()
        if action < 0.15:
            del place[key]
        elif action < 0.25 and isinstance(place, list):
            place.append(place[key])
        else:
            place[key] = rng.choice(WRONG_VALUES)
    return json.dumps(root, ensure_ascii=False).encode()


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--binary", required=True)
    parser.add_argument("--project-dir", required=True, type=pathlib.Path)
    parser.add_argument("--rounds", type=int, default=20)
    parser.add_argument("--files", type=int, default=120, help="每轮抽取的文件数")
    parser.add_argument("--seed", type=int, default=1)
    options = parser.parse_args()

    files = sorted(
        path
        for path in options.project_dir.rglob("*")
        if path.suffix in SUFFIXES and path.is_file()
    )
    failed = skipped = 0
    for number in range(options.seed, options.seed + options.rounds):
        rng = random.Random(number)
        with tempfile.TemporaryDirectory() as folder:
            project = pathlib.Path(folder) / options.project_dir.resolve().name
            for path in rng.sample(files, min(options.files, len(files))):
                target = project / path.relative_to(options.project_dir)
                target.parent.mkdir(parents=True, exist_ok=True)
                target.write_bytes(damage(path.read_bytes(), rng))
            result = subprocess.run(
                [
                    options.binary,
                    "--project-dir",
                    str(project),
                    "--project-ref",
                    project.name,
                    "--build-graph",
                    "--graph-db-path",
                    f"{folder}/graph.grafeo",
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            if result.returncode != 0:
                failed += 1
                kept = pathlib.Path(tempfile.mkdtemp(prefix=f"damage-{number}-"))
                shutil.copytree(project, kept / project.name)
                print(f"种子 {number}：构建失败，文件留在 {kept}\n{result.stderr[-1200:]}")
                continue
            for item in json.loads(result.stdout)["diagnostics"]:
                if item["code"] == "SCANNER_FILE_PARSE_FAILED":
                    skipped += item["count"]
    print(f"{options.rounds} 轮，{failed} 轮构建失败；共跳过 {skipped} 个读不懂的文件")
    raise SystemExit(1 if failed else 0)


if __name__ == "__main__":
    main()
