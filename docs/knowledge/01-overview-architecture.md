# 1. 项目概览与架构

[Wiki 目录](README.md) · [2. 扫描与血缘](02-scanner-lineage.md) →

> 分析基线：`main` @ `3a842b012d5eb43c22dae1f276b87913ae010256`。本页描述当前实现。

## 1.1 系统定位与边界

`metadata-checker` 是用 Rust 编写的低代码平台元数据分析工具。它读取 SuperPage 页面、数据表与数据流、报表、看板、门户和脚本，生成一张跨文件的有向图，用来回答三个问题：某个对象在哪里、它的值来自哪里、还有哪些对象读取或写入它。

- **本地分析**：`--build-graph` 扫描 `--project-dir` 并写入图库；查询读取已有图库，不会自动重建。
- **单文件分析**：直接传入 `page.spg` 或 `table.tbl`，由 `src/parser.rs` 解析并输出，不需要项目图库。
- **远端会话**：`src/session/` 从 BI 服务拉取元数据，写入本地会话镜像，再复用同一套扫描与查询。会话 manifest 只记录远端文件索引和本地图库位置，不记录 token、cookie 或密码。
- **浏览器**：`browser-wasm` feature 通过 `src/browser.rs` 和 `src/browser_wasm_bindgen.rs` 提供浏览器运行时，`browser/` 只放 JS 接入层。
- **分析边界**：工具提取的是静态元数据关系。脚本部分只记录有哪些脚本、谁调用哪个函数，不分析函数体，也不保存脚本原文（`src/scripts/mod.rs`）。

## 1.2 总体架构

```mermaid
flowchart LR
    Local["本地项目目录"] --> Scanner["扫描器 src/scanner/"]
    BI["远端 BI 服务"] --> Session["会话镜像 src/session/"]
    Session --> Scanner
    Scanner --> Schema["图模型与写入校验"]
    Schema --> Store["存储抽象 src/graph_store.rs"]
    Store --> Redb["redb GraphDB（默认）"]
    Store --> Grafeo["Grafeo 候选代次（.grafeo）"]
    Redb --> Runtime["GraphRuntime src/runtime.rs"]
    Grafeo --> Runtime
    Grafeo --> GQL["只读 GQL"]
    CLI["CLI src/main.rs"] --> Scanner
    CLI --> Single["单文件解析 src/parser.rs"]
    CLI --> Runtime
    CLI --> GQL
    Stdio["JSONL stdio 服务"] --> Runtime
    Runtime --> Query["查询与解释 src/query.rs / src/explain.rs"]
    Browser["浏览器 WASM"] --> BrowserCore["单文件解析与浏览器图分析"]
```

CLI 是扁平参数形式，参数定义在 `src/cli.rs`，由 `src/main.rs` 的 `main()` 分发。CLI 的结构化查询与 stdio 请求都会转换为 `ToolInvocation`，最后进入 `GraphRuntime::query`；`--gql` 走单独的只读入口 `GrafeoQueryReader::open_active`。

## 1.3 Crate 与构建特性

仓库是单个 Cargo 包 `metadata-checker`（`Cargo.toml`），同时产出主二进制 `src/main.rs` 和库 `metadata_checker`（`src/lib.rs`，`cdylib` + `rlib`）。另有 `src/bin/` 下的辅助二进制，用于生成浏览器性能夹具和性能报告。

| Feature | 默认 | 作用 |
|---|---|---|
| `cli-local` | 是 | CLI、redb、本地会话与远端 HTTP |
| `grafeo-store` | 是 | Grafeo 图存储与只读 GQL |
| `browser-wasm` | 否 | 浏览器 WASM 接口，不链接 Grafeo |
| `telemetry` / `telemetry-otlp` | 否 | tracing 输出与 OTLP 导出 |

## 1.4 模块地图

| 层次 | 路径 | 职责 |
|---|---|---|
| 入口 | `src/main.rs`、`src/cli.rs` | 参数定义、命令分发、查询目标归一与结果合并 |
| 入口 | `src/stdio_server.rs`、`src/tool_contract.rs` | JSONL 长驻服务和 CLI/stdio 共用的工具调用契约 |
| 扫描 | `src/scanner/mod.rs`、`src/scanner/indexer.rs` | 扫描入口；文件发现、增量比对、引用者重解析与提交 |
| 扫描 | `src/scanner/spg.rs`、`src/scanner/tbl.rs`、`src/scanner/ui.rs`、`src/scanner/flow.rs`、`src/scanner/script.rs` | 把各类元数据写成图节点和边 |
| 解析 | `src/parser.rs`、`src/tbl_single.rs` | 单文件解析 |
| 解析 | `src/superpage/`、`src/ui_sources/`、`src/scripts/` | SuperPage；报表、看板、门户与数据流；脚本名称与调用解析 |
| 解析 | `src/scanner/utils.rs`、`src/scanner/shape.rs`、`src/graph_identity.rs` | 页面引用解析、文件内容形态判断、节点身份与路径规范化 |
| 图契约 | `src/graph.rs`、`src/graph_schema.rs` | `NodeType`、`EdgeType`、`Node`、`Edge` 以及节点/边契约表 |
| 图契约 | `src/graph_write_guard.rs`、`src/graph_invariants.rs` | 写入时的 Schema 校验和绑定项目的整图不变式检查 |
| 图契约 | `src/ownership.rs` | 项目绑定、按源文件记录的贡献账本、由账本重建图 |
| 存储 | `src/graph_store.rs` | `GraphReadStore`、`GraphWriteStore`、`OwnershipStore`、`IndexStateStore` |
| 存储 | `src/graph_redb.rs`、`src/graph_redb_v2.rs` | 默认 redb 后端 `GraphDB` 及其 v2 shadow 布局 |
| 存储 | `src/graph_grafeo.rs`、`src/grafeo_generation.rs`、`src/grafeo_ledger.rs` | Grafeo 后端、候选代次指针与 manifest、压缩账本 |
| 存储 | `src/memory_graph_store.rs`、`src/persistence/` | 内存图；其他持久化 provider |
| 运行时 | `src/runtime.rs`、`src/dense_graph.rs` | 加载图库、读模型、缓存、状态与重新加载 |
| 运行时 | `src/diff_refresh/`、`src/session/`、`src/remote_metadata.rs` | 远端差量刷新、会话同步与远端元数据获取 |
| 查询 | `src/route.rs`、`src/candidate.rs` | `--find`、`--explain`、`--relations` 的路由与候选匹配 |
| 查询 | `src/query.rs`、`src/query/` | 页面、跨页、数据流与页面逻辑查询 |
| 查询 | `src/explain.rs`、`src/explain/`、`src/path.rs`、`src/context.rs` | 语义解释、条件与值来源分析、路径提取 |
| 查询 | `src/gql_known_end.rs`、`src/gql_names.rs` | GQL 执行优化与未知名称提醒 |
| 单文件分析 | `src/dependency.rs`、`src/priority.rs` | 组件依赖图、拓扑排序、循环检测与计算优先级 |
| 输出 | `src/output.rs`、`src/output/`、`src/diagnostics.rs` | JSON 与人类可读输出、诊断 |
| 浏览器 | `src/browser.rs`、`src/browser_wasm_bindgen.rs`、`src/visualization/` | WASM API；Mermaid 与 ECharts 可视化数据 |

## 1.5 阅读顺序

先读 [扫描与血缘流水线](02-scanner-lineage.md) 了解图里有什么，再读 [存储与候选代次](03-storage-generations.md) 了解图如何落盘。使用工具时查阅 [CLI 与运行时查询](04-cli-runtime-query.md)，修改代码后按 [验证与故障矩阵测试](05-verification-testing.md) 运行测试。

## 已批准计划

无单独的已批准计划写入本页；里程碑与计划见不入库的 [docs/README.md](../README.md)。

## 已知缺陷

运行时未向查询暴露 Grafeo 来源账本（[#85](https://cnb.cool/wu2305/metadata-checker/-/issues/85)）；Grafeo 尚未接入远端差量刷新和运行时 `reload`（[#60](https://cnb.cool/wu2305/metadata-checker/-/issues/60)）。详见 [存储与候选代次](03-storage-generations.md#38-已知缺陷)。

## 历史状态

本页不保留历史结论；需要追溯时查看 Git 历史。
