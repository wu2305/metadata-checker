#!/usr/bin/env bash
set -euo pipefail
SCRIPT="$(cd "$(dirname "$0")" && pwd)/sync-to-github.sh"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
export HOME="$TMP/home" GIT_ALLOW_PROTOCOL=file
mkdir "$HOME"
git init -q --bare "$TMP/source.git"
git init -q --bare "$TMP/target.git"
git init -q -b main "$TMP/seed"
cd "$TMP/seed"
git config user.email fixture@invalid.example
git config user.name Fixture
git config push.followTags true
git -c commit.gpgsign=false commit -q --allow-empty -m base
BASE="$(git rev-parse HEAD)"
git push -q "$TMP/target.git" HEAD:refs/heads/main HEAD:refs/heads/target-only
git tag target-only "$BASE"
git push -q "$TMP/target.git" refs/tags/target-only
git -c commit.gpgsign=false commit -q --allow-empty -m source-main
NEXT="$(git rev-parse HEAD)"
git tag -a source-release -m synthetic
git push -q "$TMP/source.git" HEAD:refs/heads/main HEAD:refs/heads/validation HEAD:refs/heads/github-sync/example refs/tags/source-release
git remote add origin "$TMP/source.git"
export GITHUB_MIRROR_URL="$TMP/target.git" GITHUB_MIRROR_TOKEN=fake-local-token
snapshot(){ git -C "$TMP/target.git" for-each-ref --format='%(refname) %(objectname)' | sort; }
expect(){ test "$(git -C "$TMP/target.git" rev-parse "$1")" = "$2"; }
bash "$SCRIPT"
expect refs/heads/main "$NEXT"
expect refs/heads/validation "$NEXT"
expect refs/heads/target-only "$BASE"
expect refs/tags/target-only "$BASE"
test "$(git -C "$TMP/target.git" for-each-ref --format='%(refname)' | wc -l)" -eq 4
test -z "$(git for-each-ref refs/cnb-github-outbound)"
FIRST="$(snapshot)"
bash "$SCRIPT"
test "$FIRST" = "$(snapshot)"
git checkout -q --detach "$BASE"
git -c commit.gpgsign=false commit -q --allow-empty -m target-diverged
git push -q "$TMP/target.git" +HEAD:refs/heads/main
DIVERGED="$(snapshot)"
if bash "$SCRIPT"; then echo 'expected non-fast-forward failure' >&2; exit 1; fi
test "$DIVERGED" = "$(snapshot)"
if env -u GITHUB_MIRROR_TOKEN bash "$SCRIPT"; then echo 'expected missing token failure' >&2; exit 1; fi
printf '%s\n' 'mirror assertions passed'
