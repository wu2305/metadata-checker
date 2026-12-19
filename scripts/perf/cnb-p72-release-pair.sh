#!/bin/sh
set -eu
PIN=ba7ab9f8c127a0245d6ebdeeb2a7cae13fa4d706
BRANCH=verify/m59-p72-release-pair
test "${CNB_BRANCH:-}" = "$BRANCH"
test "${CNB_EVENT:-}" = api_trigger_m59_p72_release_pair
repo=$(git rev-parse --show-toplevel)
cd "$repo"
git cat-file -e "$PIN^"
git diff --exit-code "$PIN" -- Cargo.toml Cargo.lock src/
t=$(mktemp -d)
trap 'git -C "$repo" worktree remove --force "$t/arm-a" 2>/dev/null || :; rm -rf "$t"' EXIT
export P72_SIZE=4096
export CARGO_TARGET_DIR="$t/head-build"
printf 'M59_P72_START pin=%s head=%s\n' "$PIN" "$(git rev-parse HEAD)"
rustc --version; cargo --version; python3 --version; uname -m
cargo build --locked --profile release-fast --features cli-local,grafeo-store --bin metadata-checker --example m59_p72_export
B="$CARGO_TARGET_DIR/release-fast/metadata-checker"
export P72_EXPORTER="$CARGO_TARGET_DIR/release-fast/examples/m59_p72_export"
git worktree add --detach "$t/arm-a" HEAD
git -C "$t/arm-a" restore --source="$PIN^" -- src/graph_grafeo.rs
test "$(git -C "$t/arm-a" diff --name-only)" = src/graph_grafeo.rs
( cd "$t/arm-a"
  CARGO_TARGET_DIR="$t/base-build" cargo build --locked --profile release-fast \
    --features cli-local,grafeo-store --bin metadata-checker
)
A="$t/base-build/release-fast/metadata-checker"
python3 - "$t/seed" <<'PY'
from pathlib import Path
import json, sys
root = Path(sys.argv[1]) / "tables"
root.mkdir(parents=True)
record = {"version":"1.0","dimensions":[{"name":"value","dbfield":"value","dataType":"C","remark":"x"*4096}]}
data = json.dumps(record,sort_keys=True,separators=(",",":")).encode()+b"\n"
for i in range(515):
    (root/f"m{i:05}.tbl").write_bytes(data)
PY
mkdir -p "$t/work/state"
cp -a "$t/seed" "$t/work/project"
"$B" --project-dir "$t/work/project" --project-ref m59-p72-fixture \
  --graph-db-path "$t/work/state/graph.grafeo" --build-graph > "$t/seed.json"
cp -a "$t/work/state" "$t/closed-state"
rm -rf "$t/work/project" "$t/work/state"
cat > "$t/verifier" <<'WRAP'
#!/bin/sh
exec python3 "$P72_VERIFY_PY" "$@"
WRAP
chmod 700 "$t/verifier"
export P72_VERIFY_PY="$repo/scripts/perf/p72_verify.py"
python3 scripts/perf/p72_paired.py --base "$A" --head "$B" --verifier "$t/verifier" \
  --project-seed "$t/seed" --db-seed "$t/closed-state" --scratch "$t/work" \
  --edit tables/m00000.tbl --warmups 0 --pairs 1 > "$t/result.jsonl" || {
    cat "$t/result.jsonl"; printf 'M59_P72_FAILED\n'; exit 1;
  }
cat "$t/result.jsonl"
python3 - "$t/result.jsonl" <<'PY'
import json,sys
rows = [json.loads(line) for line in open(sys.argv[1])]
pairs = [r for r in rows if r["kind"] == "pair"]
samples = [r for r in rows if r["kind"] == "sample"]
assert len(pairs)==3 and {r["stage"] for r in pairs}=={"cold","noop","edit"}
assert all(r["status"]=="comparable" for r in pairs)
assert len(samples)==6 and all(r["max_rss_kib"]>0 and r["elapsed_ns"]>0 for r in samples)
print("M59_P72_SMOKE_OK pairs=3 samples=6")
PY

