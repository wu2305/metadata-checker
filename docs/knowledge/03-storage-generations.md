# 3. 存储与候选代次生命周期

← [2. 扫描与血缘](02-scanner-lineage.md) · [Wiki 目录](README.md) · [4. CLI 与运行时查询](04-cli-runtime-query.md) →

> 分析基线：`main` @ `3a842b012d5eb43c22dae1f276b87913ae010256`。本页除「已知缺陷」外均描述当前实现。

## 3.1 后端选择

`Cli::resolve_graph_db_path()` 优先使用 `--graph-db-path`；未指定时使用 `<project-dir>/.metadata-checker.graphdb`。`graph_store::is_grafeo_db_path()` 只把扩展名为 `grafeo` 的路径视为 Grafeo，其余路径使用 redb。两个后端不会互相自动转换。

| 项目 | redb：`GraphDB` | Grafeo：`GrafeoGraphStore` |
|---|---|---|
| 实现 | `src/graph_redb.rs`、`src/graph_redb_v2.rs` | `src/graph_grafeo.rs`、`src/grafeo_generation.rs` |
| 路径 | 默认 `<project-dir>/.metadata-checker.graphdb`，或任意非 `.grafeo` 路径 | CLI 中必须显式指定以 `.grafeo` 结尾的 `--graph-db-path` |
| 项目绑定 | `--project-ref` 可选 | CLI `--build-graph` 必须提供 `--project-ref`，否则 `GRAPH_PROJECT_BINDING_REQUIRED` |
| 数据结构 | 内存 petgraph `DiGraph` 加 redb 表 | 属性图；所有项目节点共用标签 `:Node`，类型存在 `node_type` 属性中 |
| 提交方式 | `GraphDB::persist_commit()` 在同一个 redb 写事务中写入 | 写入独立候选副本，关闭后写 manifest，最后切换 `<库名>.grafeo.active` |
| GQL | 不支持，返回 `GQL_BACKEND_UNSUPPORTED` | 支持只读 `--gql` |
| 运行时重新加载 | 支持 `GraphRuntime::reload()` | `reload()` 返回 `GRAPH_BACKEND_UNSUPPORTED` |
| 远端差量刷新 | 支持 | 不支持（[#60](https://cnb.cool/wu2305/metadata-checker/-/issues/60)） |

扫描和查询通过 `src/graph_store.rs` 的 `GraphReadStore`、`GraphWriteStore`、`OwnershipStore` 和 `IndexStateStore` 访问后端。`src/memory_graph_store.rs` 提供内存实现，供浏览器 WASM 和测试使用。

## 3.2 redb / GraphDB

redb 表包括 `nodes`、`edges`、`file_states`、`meta`、`scanner_diagnostics` 和 `ownership_ledger`。`GraphDB::persist_commit()` 根据 `IndexCommit.delta` 选择写入方式：

- `delta` 为 `Some`：增量写入受影响的边和文件状态，拓扑变化时把 v2 shadow 标记为 `Stale`；超过阈值时可在同一事务中重建 v2。
- `delta` 为 `None`：全量写入，v2 置为 `Current`。首次构建和绑定项目的账本重建都走这条路径。
- 扫描诊断、文件状态、来源账本和 checkpoint 与图在同一个写事务中提交。

redb 通过 `.graphdb.lock` 辅助锁文件串行化进程间访问，超时由 `--graph-lock-timeout-ms` 控制，默认 10000 毫秒。

## 3.3 来源账本

绑定项目时，每个源文件在 `src/ownership.rs` 的 `FileContributionLedger` 中记录自己贡献的节点和边。数据库同时保存项目绑定标记；读取已绑定的 Grafeo 图时，未提供 `--project-ref` 或绑定不匹配会被拒绝。

Grafeo 把文件状态、扫描诊断、checkpoint、项目绑定标记和来源账本作为内部标签 `:IndexState` 的节点与图存在同一个库里（`src/graph_grafeo.rs`）。紧凑账本的编码和还原在 `src/grafeo_ledger.rs`。Grafeo 的 `add_edge()` 遇到缺失端点会报错，不会创建占位节点。

## 3.4 Grafeo 磁盘布局

以逻辑路径 `/tmp/project.grafeo` 为例：

| 文件 | 内容 |
|---|---|
| `/tmp/project.grafeo.active` | `ActiveGeneration` 指针：`schema_version`、`generation`、`commit_seq`、相对路径 `candidate_file`、`manifest_digest` |
| `/tmp/project.grafeo.candidate-<pid>-<nonce>.grafeo` | 某一代的完整 Grafeo 图库 |
| `/tmp/project.grafeo.candidate-<pid>-<nonce>.manifest.json` | 该代的 `GrafeoCommitManifest` |

指针机制之前创建的旧库没有 `.active` 文件，此时逻辑路径本身就是图库。下一次有变更的扫描会从旧库复制出候选代次，并发布新指针。

`GrafeoCommitManifest` 记录图文件、扫描诊断条目、文件状态、checkpoint、来源账本和诊断冲突的摘要，以及源文件摘要、开始读取源文件的时间和候选文件名。本地扫描没有远端同步水位，checkpoint 如实保存为 `None`，这不会阻止发布。缺少来源账本或诊断摘要的候选不能发布。

## 3.5 提交与重新打开

```mermaid
sequenceDiagram
    participant S as ProjectIndexer
    participant C as 候选图库
    participant M as manifest
    participant A as .active 指针
    participant R as 重新打开的读取方
    S->>A: 读取当前指针
    alt 源文件与诊断均未变化
        S-->>S: 返回未变更报告，不新建代次
    else 需要扫描变更
        S->>C: 复制当前代（首次构建则新建）
        S->>C: 应用变更并持久化索引状态
        alt 中途失败
            S->>C: 丢弃未发布的候选
            Note over A: 指针仍指向旧代
        else 写入成功
            S->>C: close()，内容落盘
            S->>M: 写入摘要，临时文件 sync 后 rename
            S->>A: 临时指针 sync 后 rename，原子切换
            S->>S: 回收更早的代次，保留当前和上一代
        end
    end
    R->>A: 解析当前指针
    R->>C: 打开指针选中的候选并校验项目绑定
```

对应实现位于 `src/scanner/indexer.rs`：

1. 绑定的 Grafeo 扫描先调用 `unchanged_grafeo_report()`（`src/scanner/indexer.rs:2460`）。它通过 `active_candidate_with_manifest()` 校验指针和 manifest；无变化时直接返回，仍会报告已持久化的来源冲突。
2. `ScanBackend::open_grafeo_candidate()`（`src/scanner/indexer.rs:1255`）复制当前代。不经过候选代次、直接向 Grafeo 活动库写入的扫描提交会被拒绝。
3. `ScanBackend::publish_generation()`（`src/scanner/indexer.rs:1360`）读取来源账本和已持久化诊断，**先关闭候选库**，再写 manifest。这样下一代复制时不会漏掉尚在 WAL 中的内容。
4. `ActivePointer::activate()` 写入临时文件、`sync_all()`、`rename()` 到指针文件，再同步父目录。这一步是新代次生效的提交点。
5. 切换报错时，`CandidateFile::activate()` 会读回指针：只有确认指针没有指向该候选才删除它，因为 rename 可能已成功而随后的目录同步失败。
6. `remove_superseded_generations()` 只回收能证明属于该逻辑库的旧代次，保留当前代和上一代；没有 manifest 或无法证明归属的文件会保留。

未发布的候选在 `CandidateFile` 析构时删除。绑定项目的 Grafeo 本地构建在无变更时不会发布新代次。

## 3.6 各读取路径的校验

| 读取路径 | 打开方式 | 读取 manifest |
|---|---|---|
| `reopen_complete_grafeo_candidate()` | 解析指针并校验 manifest 的代次、`commit_seq`、摘要和完整性 | 是 |
| `ProjectIndexer` 的无变更快速路径与查询新鲜度检查 | `matching_snapshot()` | 是 |
| `GraphRuntime` 的 `--find` / `--explain` / `--relations` | `open_grafeo_graph_backend()` 解析指针后打开候选库 | 不直接校验 manifest |
| `--gql` | `GrafeoQueryReader::open_active()` 以只读方式打开当前候选库 | 不直接校验 manifest |

指针无效或与 manifest 不匹配时，相关校验返回 `GRAPH_COMMIT_REFRESH_REQUIRED`；没有活动代次、候选文件或 manifest 缺失时，完整重开返回 `GRAPH_COMMIT_UNAVAILABLE`。指针存在但候选文件缺失时，不会退回到更早的代次，也不会返回空图。

## 3.7 运行时加载与差量刷新

`GraphRuntime::load()` 及其带项目绑定的变体加载图库，并合并扫描诊断和来源冲突。一次性 CLI 查询使用 `RuntimeMode::OneShot`；stdio 服务使用 `RuntimeMode::LongLived`，初始化时构建可复用的读模型。

远端差量刷新由 `src/diff_refresh/orchestrator.rs` 的 `DiffRefreshOrchestrator::refresh_once()` 编排。`ProjectIndexer::prepare_internal()` 为 redb 准备尚未持久化的更新，运行时再持久化并替换读模型。

## 3.8 已知缺陷

- **[#85](https://cnb.cool/wu2305/metadata-checker/-/issues/85)**：本地 Grafeo 扫描已经通过候选代次原子发布，但运行时仍有缺口。`RuntimeGraphBackend::ownership_ledgers()`（`src/runtime.rs:193`）对 Grafeo 恒返回 `None`，所以 `GraphRuntime` 加载 Grafeo 图时不会重算持久化的来源冲突。redb 的 `GraphRuntime::reload()`（`src/runtime.rs:1721`）复制新 runtime 的状态时没有更新 `ownership_conflicts` 字段。该 issue 仍未关闭。
- **重新打开的校验范围**：如上表，`GraphRuntime` 和 `GrafeoQueryReader` 跟随指针打开候选库，但打开时不调用 `reopen_complete_grafeo_candidate()`。不要假设每次查询都会重新校验 manifest。
- **[#60](https://cnb.cool/wu2305/metadata-checker/-/issues/60)**：`ProjectIndexer::prepare_internal()`（`src/scanner/indexer.rs:2526`）和 `RuntimeGraphBackend::graph_db_mut()` 对 Grafeo 返回 `GRAPH_BACKEND_UNSUPPORTED`，远端 `--session-diff-refresh` 需要使用 redb。Grafeo 的 `GraphRuntime::reload()` 同样返回 `GRAPH_BACKEND_UNSUPPORTED`；需要读取新代次时，释放旧 runtime 后重新加载，或重启 stdio 服务。
- **默认后端尚未迁移**：默认图库仍是 redb，`--check-graph` 在 CLI 中始终调用 redb 的 `GraphDB::check_graph_db_for_project()`。检查 Grafeo 图请用带 `--project-ref` 的 `--status` 或 `--gql`。

## 已批准计划

无单独写入本页的已批准计划。上述缺口的处理以对应 issue 为准。

## 历史状态

无。源码中 `stage_grafeo_candidate()` 等处保留了较早的注释；当前扫描器的发布路径是 `ScanBackend::publish_generation()`。
