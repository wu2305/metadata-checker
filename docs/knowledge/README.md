# metadata-checker Wiki

`metadata-checker` 解析低代码平台的页面、数据表、数据流、报表、看板、门户和脚本，构建跨文件血缘图，供 CLI 和 stdio 服务查询。

> 分析基线：`main` @ `3a842b012d5eb43c22dae1f276b87913ae010256`。文档与源码冲突时以源码为准。

```bash
cargo build --release
./target/release/metadata-checker --project-dir /path/to/project --project-ref my_project --build-graph
./target/release/metadata-checker --project-dir /path/to/project --project-ref my_project --find orders
```

## 目录

| 页面 | 内容 |
|---|---|
| [1. 项目概览与架构](01-overview-architecture.md) | 系统边界、总体架构图、Cargo 特性与模块地图 |
| [2. 扫描与血缘流水线](02-scanner-lineage.md) | 支持的文件类型、解析与引用解析、节点和边类型 |
| [3. 存储与候选代次生命周期](03-storage-generations.md) | redb 与 Grafeo、候选代次提交与重开、已知缺陷 |
| [4. CLI 与运行时查询](04-cli-runtime-query.md) | 命令参数、默认图库、查询与影响分析、GQL、stdio、远端会话 |
| [5. 验证与故障矩阵测试](05-verification-testing.md) | Rust 工具链、测试套件、故障注入与 CI |

## 当前要点

- 默认图库是 `<project-dir>/.metadata-checker.graphdb`，使用 redb。要使用 Grafeo，显式传入 `--graph-db-path <名称>.grafeo` 和 `--project-ref <项目>`。
- 项目扫描读取 `.spg`、`.tbl`、`.dash`、`.rpt`、`.tpg`、`.mpg`；绑定项目时还读取 `*.action.ts` 和 `custom.ts`。
- 已知运行时缺口见 [存储与候选代次](03-storage-generations.md#38-已知缺陷)：[#85](https://cnb.cool/wu2305/metadata-checker/-/issues/85) 和 [#60](https://cnb.cool/wu2305/metadata-checker/-/issues/60)。
- 需要 Rust 1.100 或更高版本。

## 扩展阅读

以下目录不进入 CNB 知识库索引：

- [docs/README.md](../README.md)：全部文档、里程碑与协作规范的入口
- [docs/reference/graph-schema.md](../reference/graph-schema.md)：由代码生成的完整图 Schema
- [docs/governance/correctness.md](../governance/correctness.md)：图与查询的正确性原则

## CNB 知识库索引与维护

`.cnb.yml` 的 `.knowledge_base_ci` 在 `main.push` 时更新知识库。`include` 白名单为本目录的 `docs/knowledge/**/*.md`、`AGENTS.md` 和 `SKILL.md`；`exclude` 兜底排除 `docs/ai-eval-runs/**`、`docs/archive/**` 和 `docs/knowledge-acceptance/**`。源码和 Issue 不会被这条流水线索引。

CNB 的 CodeWiki 自动生成内容可以直接写入同一个知识库，绕过上述白名单。不要用自动生成内容替代这里的人工维护文档（[#30](https://cnb.cool/wu2305/metadata-checker/-/issues/30)）。如果索引混入了白名单之外的内容，需要在合并后对固定的 `main` 提交执行一次 `forceRebuild: true`。强制重建会先删除整个知识库；完成后确认只召回白名单文档。常驻配置保持 `forceRebuild: false`。具体步骤见不入库的 [CNB 知识库强制重建](../runbooks/cnb-knowledge-base-rebuild.md)。

维护本目录时遵守：

- 每页标注分析基线 SHA，使用源码路径和符号名说明调用链；关键位置可附行号。
- 每页区分当前实现、已批准计划、已知缺陷和历史状态。限制条件与所描述的行为写在同一小节，因为知识库按 `chunkSize: 1200`、`chunkOverlap: 150` 分块。
- 不写入验收问题、评测答案、凭据、内网域名或本机绝对路径。
- 表格不超过 5 列。
- 行为变更时同步更新对应页面。

验收问题集单独放在不入库的 [docs/knowledge-acceptance/](../knowledge-acceptance/README.md)。重建索引后，由看不到仓库文件的空上下文 agent 按其中的流程检查检索结果；参与过语料修正的题目只能作为回归证据。
