#!/usr/bin/env bash
#
# CNB → GitHub 出站同步：推送所有 CNB 开发分支，排除 github-sync 回流。
# main.push、定时补齐和手动出站共用此入口；不强推、不删引用、不推标签。
# GITHUB_MIRROR_URL 和 GITHUB_MIRROR_TOKEN 由现有密钥仓库导入。
set -euo pipefail

REMOTE_NAME="github-mirror"

# GITHUB_MIRROR_URL 未配置时使用仓库约定的默认 GitHub 地址。
if [ -z "${GITHUB_MIRROR_URL:-}" ]; then
  GITHUB_MIRROR_URL="https://github.com/wu2305/metadata-checker.git"
fi

# 没有凭据不算同步成功（含定时出站任务）。
if [ -z "${GITHUB_MIRROR_TOKEN:-}" ]; then
  echo "GITHUB_SYNC_ERROR: 未配置 GITHUB_MIRROR_TOKEN，未执行 GitHub 同步。" >&2
  exit 1
fi

# 复用或新增 GitHub remote。
if git remote | grep -qx "$REMOTE_NAME"; then
  git remote set-url "$REMOTE_NAME" "$GITHUB_MIRROR_URL"
else
  git remote add "$REMOTE_NAME" "$GITHUB_MIRROR_URL"
fi

# 以 credential store 注入 token，避免 token 出现在日志或 URL 中。
# 使用追加重定向，避免覆盖同一容器内其它阶段写入的凭证。
git config --global credential.helper store
printf 'https://x-access-token:%s@github.com\n' "$GITHUB_MIRROR_TOKEN" >> "$HOME/.git-credentials"
chmod 0600 "$HOME/.git-credentials"

# 每次抓取到独立临时命名空间，避免把早先缓存或并发任务的引用推出去。
run_dir=$(mktemp -d)
source_prefix="refs/cnb-github-outbound/${run_dir##*/}"
cleanup() {
  while IFS= read -r ref; do
    git update-ref -d "$ref" || true
  done < <(git for-each-ref --format='%(refname)' "$source_prefix/")
  rmdir "$run_dir" || true
}
trap cleanup EXIT

git fetch --no-tags --no-recurse-submodules origin \
  "refs/heads/*:$source_prefix/*" \
  '^refs/heads/github-sync' '^refs/heads/github-sync/*'
if ! git show-ref --verify --quiet "$source_prefix/main"; then
  echo "GITHUB_SYNC_ERROR: 源仓库缺少 main，未推送。" >&2
  exit 1
fi

# 只新增或快进分支；分叉的分支由 GitHub 拒绝，不覆盖，也不删除目标引用。
git -c "remote.$REMOTE_NAME.mirror=false" push \
  --no-follow-tags --recurse-submodules=no "$REMOTE_NAME" \
  "$source_prefix/*:refs/heads/*"
echo "GITHUB_SYNC_DONE: 已同步 CNB 开发分支"
