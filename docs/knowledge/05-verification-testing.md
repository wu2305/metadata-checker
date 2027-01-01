# 5. 验证与故障矩阵测试

← [4. CLI 与运行时查询](04-cli-runtime-query.md) · [Wiki 目录](README.md)

> 分析基线：`main` @ `3a842b012d5eb43c22dae1f276b87913ae010256`。本页列出当前测试与验证入口，不代表某次测试运行的结果。

## 5.1 工具链

`Cargo.toml` 使用 `edition = "2024"`，并要求 `rust-version = "1.100"`，这是 Grafeo 所需的最低版本。CNB CI 镜像 `.cnb/images/browser-wasm-ci.Dockerfile` 固定使用 Rust `1.100.0`。

```bash
rustup toolchain install 1.100.0 --component rustfmt
rustup default 1.100.0

cargo fmt --check
cargo test
make test
```

并行测试之间可能争用共享资源；CI 使用 `--test-threads=1` 串行运行。

## 5.2 测试套件

单元测试位于各 `src/` 模块内，集成测试位于 `tests/*.rs`，夹具位于 `tests/fixtures/`。下面按改动区域列出代表性测试。

| 区域 | 测试文件 | 覆盖内容 |
|---|---|---|
| 扫描与引用 | `tests/scanner_tests.rs`、`tests/project_indexer_tests.rs`、`tests/scanner_reference_resolution_tests.rs`、`tests/m59_b3_tbl_parse_failure_tests.rs` | 页面与表解析、项目索引、引用解析、坏表文件 |
| 报表、看板与脚本 | `tests/ui_documents_tests.rs`、`tests/script_link_tests.rs` | `.rpt`、`.dash`、门户，以及脚本调用链接 |
| 血缘 | `tests/dataflow_lineage_tests.rs`、`tests/data_logic_tests.rs`、`tests/m59_b5_full_vs_incremental_diff_tests.rs` | 数据流字段血缘、数据逻辑、全量与增量对比 |
| 图契约 | `tests/graph_schema_tests.rs`、`tests/graph_write_validation_tests.rs`、`tests/graph_invariant_tests.rs` | Schema 契约、写入校验、整图不变式 |
| 存储与归属 | `tests/persistence_tests.rs`、`tests/m39_graph_store_equivalence_tests.rs`、`tests/m59_c1_grafeo_store_tests.rs`、`tests/m59_p2_2_grafeo_ownership_scan_tests.rs`、`tests/p0_cli_project_binding_tests.rs` | redb 持久化、后端等价性、Grafeo 存储、来源账本和项目绑定 |
| 查询与接口 | `tests/runtime_tests.rs`、`tests/m59_c3_grafeo_query_tests.rs`、`tests/m59_c4_grafeo_gql_tests.rs`、`tests/grafeo_query_reader_tests.rs`、`tests/stdio_server_tests.rs`、`tests/session_cli_tests.rs` | 运行时、Grafeo 查询、只读 GQL、stdio 和远端会话 CLI |
| 差量刷新 | `tests/m54_diff_refresh_orchestrator_tests.rs`、`tests/m54_diff_refresh_prepare_tests.rs`、`tests/m56_incremental_persist_tests.rs` | 差量刷新编排、候选准备和增量持久化 |
| 语料与文档 | `tests/corpus_tests.rs`、`tests/corpus_snapshot_tests.rs`、`tests/schema_doc_drift_tests.rs`、`tests/ai_eval_tests.rs` | 语料回归、输出快照、输出 Schema 文档一致性、AI 评测结构 |
| 浏览器 | `tests/browser_runtime_api_tests.rs`、`tests/browser_wasm_smoke_tests.rs`、`tests/visualization_tests.rs` | 浏览器 API、WASM 冒烟和可视化 |

定向运行示例：

```bash
cargo test --test ui_documents_tests --test script_link_tests
cargo test --lib grafeo_generation
```

## 5.3 故障注入与矩阵

```mermaid
flowchart LR
    A["建立完整的 G1"] --> B["写入 G2 候选"]
    B --> C["注入故障"]
    C --> D1["索引与账本持久化 PersistWriteKind"]
    C --> D2["manifest ManifestWriteFault"]
    C --> D3["指针切换 PointerWriteFault"]
    D1 --> E["重新打开"]
    D2 --> E
    D3 --> E
    E --> F["应仍为完整 G1，或为完整 G2"]
    F --> G["缺失或不完整的活动代必须报错"]
```

| 故障点 | 定义 | 含义 |
|---|---|---|
| `PersistWriteKind` / `PersistWriteFault` | `src/graph_grafeo.rs:570` | 在第 `nth` 次指定写入时失败，覆盖扫描条目、文件状态、checkpoint、来源账本、归属标记和脏数据清理 |
| `ManifestWriteFault` | `src/grafeo_generation.rs:77` | `OwnershipLedgerDigest`、`DiagnosticsDigest`、`ManifestWrite` |
| `PointerWriteFault::AfterTempSyncBeforeRename` | `src/grafeo_generation.rs:72` | 临时指针文件已同步、尚未 rename 时失败 |

| 测试 | 实际覆盖范围 |
|---|---|
| `tests/p0_g1_g2_fault_matrix_tests.rs` | 打开真实 Grafeo 候选库；`grafeo_candidate_g1_to_g2_pointer_fault_preserves_g1` 验证切换失败后 G1 保留，`grafeo_candidate_g1_to_g2_reopen_oracle` 验证切换后可重开 |
| `tests/grafeo_candidate_persist_fault_tests.rs` | 候选副本的边状态写入失败后，重开仍是活动的 G1 |
| `tests/grafeo_full_digest_ownership_tests.rs` | G1 到 G2 重新计算全部 manifest 摘要；归属写入故障只影响被丢弃的 G2 |
| `tests/grafeo_persist_fault_recovery_tests.rs` | 直接对真实 Grafeo 存储注入各类持久化写入故障，不覆盖活动指针切换 |
| `tests/grafeo_generation_fault_hooks.rs` | 只测 manifest 辅助文件的摘要和写入失败，不打开 Grafeo，也不测活动指针 |
| `tests/p0_runtime_grafeo_reopen_tests.rs` | 通过 CLI 构建绑定项目的 Grafeo 图，核对重开后的行数、manifest 以及与 redb 的一致性 |
| `src/grafeo_generation.rs` 内的单元测试 | 指针切换前后重开、无变更不推进、manifest 不匹配、候选缺失、账本或诊断缺失 |
| `src/scanner/indexer.rs` 内的单元测试 | `grafeo_scanner_commit_gate_rejects_direct_active_persist` 拒绝直接写活动库；`grafeo_candidate_commit_switches_only_after_complete_manifest` 验证完整 manifest 之后才切换 |

```bash
cargo test --test p0_g1_g2_fault_matrix_tests \
  --test grafeo_candidate_persist_fault_tests \
  --test grafeo_full_digest_ownership_tests \
  --test grafeo_persist_fault_recovery_tests \
  --test grafeo_generation_fault_hooks \
  --test p0_runtime_grafeo_reopen_tests \
  -- --test-threads=1
```

## 5.4 图变更的额外检查

完整规则见 [docs/governance/correctness.md](../governance/correctness.md)。改变图内容时需要提高 `SCANNER_SEMANTICS_VERSION`，否则旧图不会重建。

- `tools/graph-diff.py`：逐类比较改动前后的图。
- `tools/graph-update-check.py`：检查增量更新结果是否等于重建结果。
- `tools/graph-damage-check.py`：随机改坏真实文件后再构建，检查坏文件不会中止构建。

更新快照或生成的参考文档后，要审查 diff 再提交：

```bash
UPDATE_CORPUS_SNAPSHOTS=1 cargo test --test corpus_snapshot_tests
UPDATE_GRAPH_SCHEMA_DOC=1 cargo test --features cli-local --test graph_schema_tests
```

## 5.5 对照构建、WASM 与性能

```bash
# 不带 Grafeo 的对照构建
cargo check --no-default-features --features cli-local

# 浏览器 WASM
cargo check --no-default-features --features browser-wasm --target wasm32-unknown-unknown

# Criterion 基准，定义在 benches/
make perf-m51-profile
make perf-fixture
```

性能基准入口见 `Makefile`。跨平台发布目标为 `aarch64-apple-darwin`、`x86_64-unknown-linux-musl`、`aarch64-unknown-linux-musl` 和 `x86_64-pc-windows-gnu`。

## 5.6 CI

`.cnb.yml` 中，PR 触发 `rust-ci`：检查格式、检查基准编译、用 `cargo llvm-cov test --workspace` 串行运行测试并生成覆盖率，最后检查浏览器 WASM。合并到 `main` 后还会运行性能基准、按修改范围更新知识库，并同步到 GitHub。知识库只由 `main.push` 更新，PR 不会更新线上知识库。

## 已批准计划

无。

## 已知缺陷

- 现有故障矩阵主要针对候选代次发布。运行时来源账本和 `reload` 的缺口仍由 [#85](https://cnb.cool/wu2305/metadata-checker/-/issues/85) 跟踪；Grafeo 差量刷新仍由 [#60](https://cnb.cool/wu2305/metadata-checker/-/issues/60) 跟踪。
- 测试通过只能说明已覆盖的情形符合预期，不能证明软件完全正确。

## 历史状态

无。
