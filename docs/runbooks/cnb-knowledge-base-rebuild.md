# CNB 知识库强制重建

本手册不被知识库索引。对应 [#30](https://cnb.cool/wu2305/metadata-checker/-/issues/30)。

常驻配置 `.cnb.yml` 的 `knowledge-base` 流水线在 `main.push` 时增量更新，`forceRebuild: false`。CNB CodeWiki 可以直接向知识库写入 `type: codewiki` 的内容，这些内容不受文件白名单和 `exclude` 控制。

`cnb knowledge-base` 只能读取知识库信息、查询知识库或删除整个知识库，没有逐条删除 CodeWiki 内容的命令。

## 合并后执行

以下命令会删除现有知识库索引并从白名单重建。只在目标文档已合并到 `main` 后执行，并等待合并触发的增量知识库流水线结束，避免两个索引任务交错。独立的 CodeWiki 页面本身不会被本流程删除。

1. 获取合并后的 `main` 提交：

```bash
git fetch origin main
git rev-parse origin/main
```

2. 将下面的 YAML 保存为 `/tmp/kb_rebuild.yml`：

```yaml
main:
  api_trigger_kb_force_rebuild:
    - name: knowledge-base-force-rebuild
      stages:
        - name: rebuild knowledge base from whitelist
          type: knowledge:update
          options:
            include:
              - "docs/knowledge/**/*.md"
              - "AGENTS.md"
              - "SKILL.md"
            exclude:
              - "docs/ai-eval-runs/**"
              - "docs/archive/**"
              - "docs/knowledge-acceptance/**"
            chunkSize: 1200
            chunkOverlap: 150
            issueSyncEnabled: false
            ignoreProcessFailures: false
            forceRebuild: true
```

3. 固定该提交触发一次重建：

```bash
cnb build start-build --repo wu2305/metadata-checker \
  --branch main \
  --sha "$(git rev-parse origin/main)" \
  --event api_trigger_kb_force_rebuild \
  --config "$(cat /tmp/kb_rebuild.yml)" \
  --sync false
```

## 验证

```bash
cnb knowledge-base get-knowledge-base-info --repo wu2305/metadata-checker
cnb knowledge-base query-knowledge-base-get --repo wu2305/metadata-checker \
  --query "知识库" --top-k 20 \
  --metadata-filtering-conditions '{"logical_operator":"and","conditions":[{"name":"type","comparison_operator":"is","value":"codewiki"}]}'
cnb knowledge-base query-knowledge-base-get --repo wu2305/metadata-checker \
  --query "Grafeo 候选代次提交与重开" --top-k 5
```

- `last_commit_sha` 应为本次重建固定的提交；当前白名单共 8 个文件：`docs/knowledge/` 下 6 篇、`AGENTS.md` 和 `SKILL.md`。
- `codewiki` 过滤查询应无结果，并且没有来自 `docs/ai-eval-runs/`、`docs/archive/` 或 `docs/knowledge-acceptance/` 的结果。
- 按 [知识库验收说明](../knowledge-acceptance/README.md) 做一次检索回归，确认正常后再关闭 #30。

如果强制重建失败，排除流水线或 CNB 配额问题后，用同一提交重试。不要把常驻配置长期改为 `forceRebuild: true`。不要再次运行会自动入库的 CodeWiki，否则索引会再次混入白名单之外的内容。
