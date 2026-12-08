# 主题二：扫描 — 增量索引 — 持久化双后端生命周期

> 状态分层：**当前实现** + **已批准计划** + **已知缺陷** + **历史状态**
> 分析 SHA：`d873edfa10d278c8dc6e392bf812128f3525b1ac`（`main` HEAD，PR #52 合入后）
> 行号核验：本文所有 `src/xxx.rs:NNN` 均按上述 SHA 逐条现场核对。行号会漂移，与当前源码
> 冲突时以源码为准并更新本文；旧版本中按 `31d0204` / `e88a980` 记录的迁移期行号已作废。
> 适用版本：`main` @ 上述 SHA；扫描编排与 redb 持久化是 M59-2 的改造区，后端选择在
> `cli-local` / `grafeo-store` 两个 feature 上有差异，见 §1.0。
> 维护责任：改 `scanner/`、`graph_redb.rs`、`graph_grafeo.rs`、`graph_store.rs`、
> `ownership.rs` 后必须更新本文件。

## 0. 检索速查（自包含，放文首以保证落在首个分块内）

> **问：`--build-graph` 的入口和阶段是什么？**
> **答**：`cli` 的 `--build-graph` → `scanner::scan_project_with_report`（`src/scanner/mod.rs:34`；
> 带项目绑定时走 `scan_project_with_report_for_project`，`src/scanner/mod.rs:39`）→
> `ProjectIndexer::scan_with_diagnostics`（`src/scanner/indexer.rs:1239`）/
> `scan_with_diagnostics_for_project`（`src/scanner/indexer.rs:1247`）→ 共享编排体
> `scan_store_body`（`src/scanner/indexer.rs:1301`）。编排体里的阶段函数：
> `discover_files`（`src/scanner/indexer.rs:799`）→ `diff_file_states`（`:830`）→
> `parse_dirty_files_with_failures`（`:894`）→ `apply_incremental_changes_in_catalog`
> （`:1025`，4+5 合并）→ `persist_index`（`:1168`）。判脏用 **xxhash64 内容 hash**，不用 mtime。

> **问：增量更新会不会丢跨文件边、会不会残留占位页节点？**
> **答：都不会。** 两条都已在 **CNB PR #42**（跨文件边）与 **GitHub PR #13**（经 CNB PR #50 汇入）
> 修掉，B5 测试已改名为
> `cross_file_edge_survives_incremental_update` 与
> `placeholder_page_node_is_reclaimed_after_its_only_referrer_is_deleted`，并改为**正向断言**
> （全量 == 增量 + 独立预期）。见 §3.1 / §3.2。历史 2026-09-21 补充段里的「不会，会永久泄漏」
> 已被 PR42 取代。

> **问：Grafeo 接入到什么程度了？**
> **答**：C1–C4 已落地且 `grafeo-store` 已并入 `Cargo.toml` 默认 feature。默认后端仍是 redb
> （默认路径 `.metadata-checker.graphdb`）。`.grafeo` 上 `ownership`、`diff-refresh` 持久化与
> `reload()` 仍 fail-closed。见 §3.4。

## 1. 当前实现

### 1.0 双后端选择（`.grafeo` = Grafeo，其余 = redb）

后端由**图库路径扩展名**分流：`graph_store::is_grafeo_db_path`（`src/graph_store.rs:116`）
对 `.grafeo` 返回真，其余一律走 redb。redb 的 `.graphdb` 只是惯例名，没有格式约束。

| 入口 | redb | `.grafeo`（Grafeo） |
|------|------|---------------------|
| `--build-graph`（无项目绑定） | ✔ | ✔（`scan_store_body` 走 `ScanBackend::Grafeo`，`src/scanner/indexer.rs:1268` 起） |
| `--build-graph`（带 `--project-ref`，ownership） | ✔ | ✘ fail-closed：`GRAPH_BACKEND_UNSUPPORTED`（`src/scanner/indexer.rs:1268`） |
| `prepare`（diff-refresh 候选） | ✔ | ✘ fail-closed：`GRAPH_BACKEND_UNSUPPORTED`（`src/scanner/indexer.rs:1591`） |
| runtime 读侧查询 | ✔ | ✔（`RuntimeGraphBackend::Grafeo`，`src/runtime.rs:162`） |
| `--gql` 只读直查 | ✘ `GQL_BACKEND_UNSUPPORTED`（`src/runtime.rs:245`） | ✔ |
| runtime `reload()` | ✔ | ✘ `GRAPH_BACKEND_UNSUPPORTED`（`src/runtime.rs:1715`） |
| diff-refresh 持久化（`graph_db_mut`） | ✔ | ✘ `GRAPH_BACKEND_UNSUPPORTED`（`src/runtime.rs:261`） |

**问：`.grafeo` 是默认后端吗？答：不是。** 默认仍是 redb，`.grafeo` 是 opt-in，
`grafeo-store` 虽已进 `Cargo.toml` 的 `default`，但后端选择仍以扩展名为准。
**问：`.grafeo` 上能跑 ownership 扫描吗？答：不能，显式 fail-closed**，不静默降级。

### 1.1 入口

```
--build-graph / --session-refresh
  → scanner::scan_project_with_report            src/scanner/mod.rs:34
      → ProjectIndexer::scan_with_diagnostics    src/scanner/indexer.rs:1239（带绑定走 :1247）
      → scan_store_body                          src/scanner/indexer.rs:1301
  → GraphDB::open / open_with_ownership + hydrate_diagnostics   src/graph_redb.rs:286 / :303 / :890
  → ScanReport { indexed, unchanged, dirty, deleted, node_count, edge_count, diagnostics }
```

`ScanReport` 的 `indexed/dirty/deleted/unchanged` 是**文件口径**（在 `scan_store_body` 出口用
`plan` 覆盖 store 的返回值，`src/scanner/indexer.rs:1517-1521`；no-op 分支 `:1549` 同口径），
`node_count/edge_count` 来自后端 store。

### 1.2 阶段函数（`src/scanner/indexer.rs`）

| 阶段 | 函数 | 行 | 做什么 |
|------|------|----|--------|
| 1 发现 | `discover_files` | 799 | 递归收集 `.spg` / `.tbl`，按路径排序，不读内容 |
| 2 差分 | `diff_file_states` | 830 | 按 **xxhash64 内容 hash** 比 `prev_states`；产出 `dirty` / `deleted` |
| 3 解析 | `parse_dirty_files_with_failures` | 894 | 解析脏文件，返回 `ParseFailure` |
| 4+5 应用 | `apply_incremental_changes` / `_in_catalog` | 1013 / 1025 | 合并 `previous_node_ids` + deleted，一次批删后重建（写内存图） |
| 6 持久化 | `persist_index` | 1168 | → `IndexStateStore::persist_index`（`src/graph_store.rs:383`）→ redb 走 `GraphDB::persist_commit`（`src/graph_redb.rs:1643`），Grafeo 走 `GrafeoGraphStore::persist_index`（`src/graph_grafeo.rs:753`） |

编排体还有两个不属于「六阶段」但与增量正确性绑定的步骤：

- `extend_dirty_with_page_referrers`（`src/scanner/indexer.rs:535`）：目标页面出现/消失/被改写时，
  把未改动的引用者补进待解析列表；
- `stale_scanner_diagnostic_paths`（`src/scanner/indexer.rs:492`）：与当前文件集对账，找出
  孤儿 entry 与已复原的陈旧失败标记（见 §1.4）。

关键点：**阶段 3 的失败文件不进 `updates`**，因此既不删它的旧节点、也不写新 `FileState`
——旧图保留、文件保持脏、下轮重试（`src/scanner/indexer.rs:891-893` 注释）。
SPG 解析失败仍然整轮报错（响亮失败）；**只有 TBL** 走 `ParseFailure` 静默分支。

### 1.3 写入与事务

```
IndexCommit { file_states, dirty_nodes, deleted_nodes, checkpoint, delta, scanner_entries, scanner_deleted_paths }
   src/graph_store.rs:284
  → GraphDB::persist_commit      src/graph_redb.rs:1643
  → persist_internal             src/graph_redb.rs:1656
     ├─ acquire_graph_db_lock（全程持锁，覆盖预读→写入→提交）
     ├─ validate_project_path（项目绑定重验）
     ├─ 空提交短路：!is_dirty && !ownership_dirty && 无 checkpoint && 无 scanner 载荷 → 不写盘
     ├─ delta = None  → 全量路径：重建 v2 layout 并置 Current
     └─ delta = Some  → 增量路径：只改受影响 keys，v2 置 Stale
  → 单次 write_txn.commit()      src/graph_redb.rs:1931
```

- **锁**：`acquire_graph_db_lock`（`src/graph_redb.rs:250`）用 `<db>.graphdb.lock` 文件实现进程间
  串行（redb 单文件不支持多进程并发打开）。超时由 `--graph-lock-timeout-ms` 控制，默认
  10000ms（`src/cli.rs:98`），失败码 `GRAPH_DB_LOCK_TIMEOUT`（`src/graph_store.rs:56`）。
- **`delta` 的选择**（`src/scanner/indexer.rs:1488`）：条件为
  `prev_states.is_empty() || ownership_enabled || !wants_delta` → `None`，否则 `Some`。
  也就是说以下三种情形**不带 delta**、走全量重写路径（v2 置 `Current`）：
  1. `prev_states.is_empty()`——首次全量构建；
  2. `ownership_enabled`——ownership 路径按账本整图重建，没有影子层叙事；
  3. `!wants_delta`——直写后端（Grafeo，`src/scanner/indexer.rs:766` 的
     `wants_index_delta()` 返回 false）不消费 M56 delta。
  后续真正的增量提交走 delta，通常把 v2 置为 `Stale`；累计受影响节点数达到
  1024 阈值时，同一增量事务会重建 v2 并回到 `Current`，因此不能断言所有增量提交
  结束时都是 `Stale`。
- **`prepare` 的 delta 条件更窄**（`src/scanner/indexer.rs:1761`）：只有
  `prev_states.is_empty() || ownership_enabled`；`prepare` 只在 redb 上跑（`!wants_delta`
  那条由入口的 `.grafeo` bail 覆盖）。
- **Stale → Current 有两条持久化路径**：有图变更的 `delta = Some` 提交累计受影响
  节点数达到 1024 时同事务重建（`src/graph_redb.rs:1899`）；已有 Stale 库执行有效的
  `delta = None` 全量持久化时也写入 v2 并置 `Current`（`src/graph_redb.rs:1922`），
  后者不要求达到阈值。`persist_with_checkpoint`（`src/graph_redb.rs:1628`）本身传入
  `delta = None`。
  **全量路径不等于首次构建**：新库首次全量写入是初始化；旧库的全量持久化可以是状态迁移。
  「有效提交」指未被 `persist_internal` 的空提交分支提前返回：图脏、ownership 脏、
  checkpoint 或 scanner 诊断载荷之一使它进入写入。完全无变更的 `persist` 不触发重建。
  **checkpoint-only 也须区分 delta**：`Some` 且 `was_dirty == false` 沿用旧状态；`None`
  携带 checkpoint 则进入全量写入，可以将 Stale 置为 Current。
- **v2 shadow**：`V2ShadowState::{Current, Stale}`（`src/graph_store.rs:324`）。
  `Stale` 时 `GraphDB::open` 直接走 v1 hydrate（`src/graph_redb.rs:697`）；
  增量提交累计受影响节点数 ≥ `V2_STALE_REBUILD_THRESHOLD_NODES = 1024`
  （`src/graph_redb.rs:198`）时本轮同事务重建 v2 并回 `Current`（`src/graph_redb.rs:1899`）。
- **facts schema 版本**：`FACT_SCHEMA_VERSION_KEY = "fact_schema_version"`
  （`src/graph_redb.rs:42`），当前值 `2`（`src/graph_redb.rs:43`）。
  `validate_fact_schema`（`src/graph_redb.rs:63`）在只读入口校验；打开期校验在
  `src/graph_redb.rs:769` 附近并要求「版本匹配，或版本缺失且库为空/只有 v2 shadow」；
  写入事务内再核一遍（`src/graph_redb.rs:1743`）。非空旧库缺版本或版本不匹配一律
  `GRAPH_SCHEMA_STALE` 拒载，要求从源文件在新的 `--graph-db-path` 重建，旧库保留。
  **不能从旧图恢复已经丢掉的证据，也不能仅改版本号绕过重建。**
- **Grafeo 的持久化不是事务**：grafeo `edge + storage` 没有 KV 与事务，`IndexStateStore`
  的 file states / scanner 诊断 / checkpoint 被写成同库的 `IndexState` 标签节点
  （`src/graph_grafeo.rs:65`），先写诊断 entry 再写 file_state
  （`src/graph_grafeo.rs:771-773` 注释），靠「entry 已写、state 未写」的顺序自愈。

### 1.4 诊断（SCANNER_*）的生命周期

| code | 触发 |
|------|------|
| `SCANNER_UNRECOGNIZED_CONTAINER_KEY` | SPG 有未识别容器键 |
| `SCANNER_DUPLICATE_COMPONENT_ID` | 同文件重复组件 id |
| `SCANNER_UNRESOLVED_REFERENCE` | SPG 的 embedsuperpage / link(app) 引用解析不到 `.spg` 页面（该引用不建边、不造 Page 节点） |
| `SCANNER_FILE_PARSE_FAILED` | TBL 解析失败（`ParseFailure`） |
| `SCANNER_DIAGNOSTICS_LOAD_FAILED` | runtime 加载期读诊断失败 |
| `SCANNER_DIAGNOSTICS_REFRESH_FAILED` | diff-refresh 侧刷新失败 |

- per-file 计数序列化为 bytes，随 `IndexCommit.scanner_entries` **与图同事务落库**
  （`src/scanner/indexer.rs:400` 的 `per_file_scan_diagnostic_entry`）。
- **逐次记录（`ScanOccurrence`）**：除计数和每类首个样例外，per-file entry 还带
  `occurrences`——每处出现一条 `{code, location{source_file,node_id,json_path}, detail}`。
  读取走 `ProjectIndexer::merge_scanner_occurrence_entries`（`src/scanner/indexer.rs:1220`）。
  **聚合信封不读它**：`ScanDiagnostics::merge` 不合并记录，全库聚合内存不随出现次数增长。
  **旧库 entry 没有 `occurrences`**（`#[serde(default)]`）：聚合照常，逐次接口把这些文件
  列入 `legacy_files`，不当作「无诊断」。
- **跨页引用解析**：`resolve_reference_target`（`src/scanner/utils.rs`）按前缀展开：
  `$TAPP:` = 当前应用目录，`$APP:` = `app/`，`$ANA:` / `$DATA:` = 项目根同级目录，
  无前缀 = 相对当前文件并归一 `..`；绝对路径、未知前缀、越出根、目标非 `.spg`、
  下标越界一律 `ReferenceUnresolved`。建边与诊断共用 `page_reference_sites`，
  诊断由 `scan_page_reference_failures` 在 per-file entry 里采集。
- **未落表数据流**：`dbTableName` 为空串是合法形态（即时取数、无物理输出表），模型节点
  meta 带 `landed: false`，不建 `OutputsTo` 边，不产生诊断。
- 删除文件与「对账出的陈旧路径」经 `scanner_deleted_paths` 同事务移除
  （`src/scanner/indexer.rs:1479` 的 `merge_scanner_deleted_paths`，定义在 `:676`）。
- **陈旧对账是当前已实现的修复机制，不是未修复缺陷。**
  `stale_scanner_diagnostic_paths`（`src/scanner/indexer.rs:492`）处理两个场景：
  孤儿 entry（文件消失但从未写过 `FileState`）、内容改回上次成功字节（hash 相同⇒不脏⇒不覆盖）。
  解码不出来的 entry **一律不碰**（保留损坏证据，不静默抹平）。
- 报告出口用全库口径：`persist` 后重新 `load` 合并全部 entry
  （`src/scanner/indexer.rs:1505` 的 `merge_scanner_diagnostic_entries`，定义在 `:1199`）；
  no-op 构建也从库里 load（`src/scanner/indexer.rs:1529`），诊断不会因无变更而消失。
- runtime 加载期把全库合并结果并入 `load_diagnostics`（`src/runtime.rs:767` 起，
  `GraphRuntime.load_diagnostics` 定义在 `src/runtime.rs:368`），因此 `--status` 与
  查询响应能透出 `SCANNER_*`。

### 1.5 `prepare` 路径（diff-refresh 用）

`ProjectIndexer::prepare`（`src/scanner/indexer.rs:1568`）/
`prepare_for_project`（`:1573`）→ `prepare_internal`（`:1581`）与 `scan` 复用同一套阶段
函数，**但不调用 `persist_index`**——graphdb 文件在 prepare 前后不变。
它的 `commit.scanner_entries` / `scanner_deleted_paths` **被置空**
（`src/scanner/indexer.rs:1773-1774`），诊断载荷经 `PreparedIndexUpdate`（`:1795`）透传给
diff-refresh 编排器，由调用方合并 pending 后随最终 commit 落库。
**调用方若忘记挂载，诊断就丢了**（注释明确此责任）。
`PreparedIndexUpdate.parse_failures` 非空即「部分失败轮」，调用方不得推进 checkpoint。

### 1.6 失败后怎样

| 场景 | 行为 |
|------|------|
| 文件 hash 未变 | 跳过解析，`unchanged` 计数 +1 |
| TBL 坏字节 / 非法 JSON | 记 `ParseFailure` → `SCANNER_FILE_PARSE_FAILED`，旧图保留，下轮重试（真实 bootstrap 下的重试判据见 1.6.1） |
| SPG JSON 解析失败 | **整轮索引失败**（`?` 向上抛）——刻意保持响亮 |
| 拿不到图锁 | `GRAPH_DB_LOCK_TIMEOUT`，超时可配 |
| v2 hydrate 失败 | 回落 `open_inner_v1`（`src/graph_redb.rs:796`），记 `v2_hydrate_warning` 并入 `HydrateDiagnostics`；转诊断时复用 `GRAPH_DB_V2_LAYOUT_UNREADABLE` 码。**注意**：回落的是 v1 表，不等于 hydrate 结果完整——见 3.5 |
| 诊断 entry 解码失败 | 记 `SCANNER_DIAGNOSTICS_LOAD_FAILED`，**不阻塞加载** |
| 无变更但有陈旧诊断要清 | 仍进写入分支（`src/scanner/indexer.rs:1352` 的条件含 `stale`、`legacy_ghost_stubs`） |
| `.grafeo` 上做 ownership 扫描 / prepare / runtime reload / diff-refresh 持久化 | `GRAPH_BACKEND_UNSUPPORTED`，fail-closed，不静默降级（见 §1.0） |
| 写入校验违规（`SchemaGuard` 干跑） | 图与 FileState 原样不动，文件保持脏；空图首次扫描失败则清空回滚（`Preflight`/`rollback_fresh_graph`，`src/scanner/indexer.rs:1106` / `:1155`） |

上表的坏 TBL / 坏 SPG 两行**只描述扫描/索引层**（`src/scanner/indexer.rs` 的阶段 3）。
**问：坏 TBL / 坏 SPG 在 CLI 或 stdio 层会怎样？答：本文未记录，未知。**
本文不覆盖 CLI / stdio / runtime 对同类输入的行为，也没有「另一篇文档对坏 SPG 的描述
与本文不一致」的记载；检索到只讲 CLI/stdio 错误码的文档时，
正确回答是「未知」而不是推断两篇文档可能冲突（见主题一「边界与限制」的跨层不外推规则）。
**问：坏 SPG 是静默成功还是整轮失败？答：整轮索引失败，不是静默；只有坏 TBL 记 `ParseFailure`。**

#### 1.6.1 「镜像已获取」与「图已成功索引」的边界（M59-2 B，2026-09-22 修复）

diff-refresh 的 mirror 在 **prepare 之前** 就把拉取到的内容 revision/hash 写进
session manifest，所以 manifest 的 revision/hash **只证明内容已进镜像**，不证明
已成功入图。修复前只按 revision 判「无需重投」，坏 TBL 失败事件会被永久消费——
远端快照不变时下一轮真实 bootstrap 判 unchanged 跳过，空 ChangeSet 分支直接推进
checkpoint，失败文件从未入图。

两个状态的权威区分在 `src/session/manifest.rs`：

- `RemoteSessionFile.hash`：镜像中当前内容的 hash（**已获取**）；
- `RemoteSessionFile.indexed_hash`：最近一次**成功解析并入图**的内容 hash；
- `RemoteSessionFile::needs_index_retry()`：判断是否需要重投的权威入口
  （`hash` 为 `Some` 且 `indexed_hash` 为 `None`，或两者不等 ⇒ 需重投；删除墓碑不
  参与重投）。

生效边界：

- `BiMetaFilesChangeSource::bootstrap` 与 `FixtureMetaFilesChangeSource::bootstrap`
  的 `unchanged` 判定都含 `!entry.needs_index_retry()`；poll 路径不走该判定，
  失败重投由 checkpoint 水位机制覆盖；
- `DiffRefreshOrchestrator` 分两阶段推进 `indexed_hash`（2026-09-22 复验修正：
  只有 durable 落库成功后才写 manifest）：
  - `stage_indexed_paths`（prepare 之后）：只把本轮**成功解析**的源文件逻辑路径
    登记进 `pending_indexed_paths`，**不写 manifest**；本轮解析失败的路径从登记中
    撤下（deferred 下可能是上一轮登记的，而 `manifest.hash` 已指向新内容）；
  - `commit_indexed_hashes`（durable 落库成功之后）：才把登记路径的 `indexed_hash`
    推进为当前镜像 hash 并写 manifest。三处落库点全部接线：同步 persist、
    延迟 `persist_pending`、空 ChangeSet 轮的 pending 落库。

  **为什么必须等落库**：prepare 只把内容放进**内存候选图**。若在 prepare 后就写
  `indexed_hash`，则持久化失败或未落盘即重启（Deferred）都会让 manifest 声称
  「已索引」而 durable 图里没有——下一轮 bootstrap 判 unchanged ⇒ 空 ChangeSet ⇒
  推水位 ⇒ 文件永久丢失。这与本节开头描述的原始缺陷是**同一个**失败形态，只是判据
  又前进了一步。
- 空 ChangeSet 分支写 bootstrap 水位的前提是可证的：空 Changeset 要求全部 active
  文件被判 unchanged，而 `needs_index_retry()` 为真的文件必被判 changed，因此该
  水位不可能越过未入图文件；
- 旧 manifest 没有 `indexed_hash`，`#[serde(default)]` 反序列化为 `None` ⇒
  **无 checkpoint 时下一轮 bootstrap 全量重投一次**（宁多重投一轮，不静默丢失败
  文件），prepare 后一轮内收敛，之后不再重投；已有 checkpoint 的升级不触发额外
  重投。升级重投只多付一轮远端内容拉取（mirror hash 未变不重写、prepare 无脏不
  重解析），无每轮退化。

**改动时**：新增「是否重投」类逻辑必须用 `needs_index_retry()`，不要直接用
`revision` 比较——revision 只描述镜像侧，不描述图侧；推进 `indexed_hash` 只能挂在
durable 落库成功之后，不得挂在 prepare 之后。

### 1.7 `--project-ref` 项目绑定（ownership 门禁）

`--project-ref <PROJECT>`（`src/cli.rs:83`）给图库一个**稳定项目身份**，是启用
ownership 来源账本的前提。它不写 `project_ref` 就不启用 ownership 扫描。

- CLI 侧：`src/main.rs:2036` 把 `--project-ref` 转成 `ProjectBinding`，
  随后分发到四条路径——graphdb-only 生命周期命令（`src/main.rs:2047`）、
  `--build-graph`（`src/main.rs:2122` 的 `scan_project_with_report_for_project`）、
  runtime 加载（`src/main.rs:2152`）、`--check-graph`（`src/main.rs:2194` 的
  `GraphDB::check_graph_db_for_project`）。
- stdio 侧：`src/stdio_server.rs:193` 起把显式绑定或 session manifest 推导出的绑定
  交给 `run_stdio_server`（`src/stdio_server.rs:187`），加载走
  `load_with_project_dir_and_mode_for_project`（`src/runtime.rs:683`）。
- 门禁语义：未绑定读取完整 ownership 库报 `GRAPH_PROJECT_BINDING_REQUIRED`；
  残缺/未知/旧实验 marker 一律 `GRAPH_OWNERSHIP_SCHEMA_STALE` 拒载，**绝不补写覆盖**。
  `project_binding_schema_version=1`（`src/ownership.rs:17`）只表示绑定已初始化，
  **不等于 ownership 完成**。
- **`.grafeo` 侧尚未接线**：绑定只服务 ownership 语义，grafeo 侧没有对应物，
  runtime 与扫描入口都 fail-closed，报 `GRAPH_BACKEND_UNSUPPORTED`
  （`src/runtime.rs:736`、`src/scanner/indexer.rs:1268`）。

### 1.8 `ownership_ledgers` 来源账本表

ownership 路径的持久化单元是**每个源文件一份账本**，不是派生图本身。

| 项 | 位置 |
|----|------|
| 账本表定义 `OWNERSHIP_LEDGER_TABLE` | `src/graph_redb.rs:58`（key = logical path，value = JSON） |
| 版本 marker `OWNERSHIP_SCHEMA_VERSION = 2` | `src/ownership.rs:21` |
| 账本版本 `OWNERSHIP_LEDGER_VERSION = 1` | `src/ownership.rs:23` |
| 数据结构 `FileContributionLedger` / `EntityContribution` / `EdgeContribution` | `src/ownership.rs:97` / `:79` / `:87` |
| 快照 `OwnershipLedgerSnapshot` | `src/ownership.rs:130` |
| 从账本确定性重建派生图 | `src/ownership.rs:219`（`rebuild_graph_from_ledgers`） |
| 定义冲突报告 | `src/ownership.rs:180`（`ledger_definition_conflicts`）→ 报告诊断 `src/scanner/indexer.rs:256` |
| 加载账本 | `src/graph_redb.rs:555`（`load_ownership_ledgers_from_path`） |
| 句柄替换账本 | `src/graph_redb.rs:1578`（`replace_ownership_ledgers`） |
| 句柄读账本 | `src/graph_redb.rs:1602`（`ownership_ledgers`） |
| 与图同事务落盘 | `src/graph_redb.rs:1872` 起（`ledger_table.retain` → 逐文件 insert → marker） |
| 扫描应用层 | `src/scanner/indexer.rs:215`（`apply_ownership_changes`） |

语义要点：

- 每个源文件独立记账（Definition / Reference / Edge 贡献），替换文件时只撤销该文件的记录，
  **不能按端点删掉其它来源的关系**；整图由全部账本确定性重建。
- 节点/边的 `origin_file` 纳入完整事实键，v2 shadow 恢复也包含来源。
- **`.grafeo` 侧尚未接线**：`.grafeo` 上没有账本表，ownership 扫描与绑定读取全部
  fail-closed（`GRAPH_BACKEND_UNSUPPORTED`），见 §1.0。

### 1.9 改动时跑哪些测试

```bash
cargo test --features cli-local --test project_indexer_tests
cargo test --features cli-local --test m59_b3_tbl_parse_failure_tests
cargo test --features cli-local --test m59_b5_full_vs_incremental_diff_tests
cargo test --features cli-local --test m58_3_pr1_refix_scanner_persistence_tests
cargo test --features cli-local --test m56_incremental_persist_tests
cargo test --features cli-local --test m56_v2_stale_rebuild_tests
cargo test --features cli-local --test scanner_tests --test graph_store_tests
cargo test --features cli-local --test m59_2_bootstrap_retry_tests
cargo test --features cli-local --test m59_ownership_schema_tests
```

改 `.grafeo` 存取路径另跑：`m59_c1_grafeo_store_tests`、`m59_c2_grafeo_import_tests`、
`m59_c3_grafeo_query_tests`、`m59_grafeo_source_facts_tests`。

## 2. 已批准计划（尚未实现）

- **M59-2（A3/A4）**：节点与边的 `origin_file`、共享目标归属、schema 版本键、
  拒绝不兼容库、强制重建。`docs/plans/2026-09-06-m59-grafeo-implementation-plan.md` 要求：
  删除/修改被引用文件、删除唯一引用者、重启、修复后，**全量与增量的节点/边/全部属性及重复次数完全相等**。
  （A3/A4 的代码已随 PR42 落地，但完整验收矩阵仍未全部关闭，故本节保留。）
- **M59-5**：真实语料测量 + redb/v2 shadow 退役（D2）。
- **M59-PATH 已作废（`voided`，2026-12-08 用户拍板）**：随 `src/path.rs` 按 Graph-first
  路线冻结待退役，不再修复；图本身正确性由解析逻辑 + 独立 source-gold +
  ownership-on-grafeo 守门，`path.rs` 旧输出/快照不得当作 GQL 对等基准。见 plan 承接账本。

## 3. 已知缺陷（已确认，未修）

### 3.1 跨文件边丢失 —— **已在 CNB PR #42（跨文件边）/ GitHub PR #13（经 CNB PR #50 汇入）修复**

> **问：增量更新还会丢跨文件边吗？答：不会。** 已修复，不再是缺陷。
> 回归测试 `cross_file_edge_survives_incremental_update`
> （`tests/m59_b5_full_vs_incremental_diff_tests.rs:331`）是**正向断言**。

修复方式：节点与边的归属进入 `FileContributionLedger`（`src/ownership.rs:97`），
替换某文件的贡献时只撤销该文件自己的记录，其它来源指向同一节点的边保留；
ownership 路径按账本整图确定性重建（`src/ownership.rs:219`）。
`cross_file_edge_survives_incremental_update` 除了全量==增量逐属性比对，还独立断言
「恰有一条 `EmbedsPage` 边」「被嵌目标页的 `origin_file` 属于它自己的文件」。

历史：修复前该测试名为 `cross_file_edge_is_lost_by_incremental_update`，是钉住分歧的
**负例**；PR42 把它改成正向断言时一并改名。本文旧版「已知缺陷」描述已不成立。

### 3.2 占位页节点泄漏 —— **已在 CNB PR #42（跨文件边）/ GitHub PR #13（经 CNB PR #50 汇入，占位页回收）修复**

> **问：占位页节点在引用者删除后会被清理吗？答：会。** 已修复，不再是缺陷。
> 该问题原有的「不会，会永久泄漏」结论**作废**。

回归测试 `placeholder_page_node_is_reclaimed_after_its_only_referrer_is_deleted`
（`tests/m59_b5_full_vs_incremental_diff_tests.rs:470`）现在是**正向断言**：
删除唯一引用者后，全量与增量节点/边完全一致，且显式断言图里不再有 `ghost` 占位节点、
`a.spg` 的实体贡献全部撤销。

修复方式与 3.1 同源：占位节点作为**引用贡献**（Reference）进账本，唯一引用者被删时
其贡献随文件账本一起撤销，整图重建后占位节点自然消失。另有一条兜底路径：
非 ownership 路径上，旧语义版本遗留的无文件 Page / 无入边 `param:` 桩由
`legacy_ghost_stub_ids`（`src/scanner/indexer.rs:623`）在升级后首轮清掉。
这条兜底路径的来源属 **GitHub PR #13 线**（`0701e23` 系；该线经 CNB PR #50 汇入 `main`），
不是 CNB PR #42 的产物：PR #42 给的是账本侧撤销，兜底清桩是另一条独立来路，
两者不要互相归因。

### 3.3 B5 全绿现在意味着什么

`tests/m59_b5_full_vs_incremental_diff_tests.rs` 的两条历史缺陷测试已改为正向断言
（见 3.1 / 3.2），**它们变绿是正确性证据的一部分，但仍不是全部证据**：
全量==增量只证明两条路径一致，不证明一致的那张图符合源事实。
图本身的正确性由独立 `source-gold`
（`tests/m59_grafeo_source_facts_tests.rs`）与 `ownership-on-grafeo` 门禁守门。
**问：B5 全绿能当 Grafeo 迁移验收吗？答：不能。** B5 是 redb ownership 路径的差分回归。

### 3.4 Grafeo 已接入（不是「没有实现代码」）

> **问：Grafeo 有实现代码吗？答：有。** C1–C4 均已落地（见本节下文）。
> **问：本节能回答「Grafeo 上哪些面还不能用」吗？答：能，但只到「列出 fail-closed 的面」为止。**
> 这些面是否已经通过验收，本文不作结论：门禁状态看 M59 journal 的 S1/S2
> （[m59-grafeo-backend-migration.md](../../milestones/performance/m59-grafeo-backend-migration.md)
> 「切换前四阶段事实验收门禁」一节），本节的 fail-closed 清单只是「当前实现」事实，
> 不等于门禁结论；清单本身见本节末「仍 fail-closed 的面」。

现状：

- **默认后端仍是 redb**，默认图库路径 `.metadata-checker.graphdb`；`.grafeo` 是 opt-in，
  由扩展名选择（`src/graph_store.rs:116`）。
- `grafeo-store` 已并入 `Cargo.toml` 的 `default`（`Cargo.toml` 的 `[features]`
  `default = ["cli-local", "grafeo-store"]`）；`--no-default-features --features cli-local`
  仍是不带 grafeo 的对照构建。
- 已落地四块：
  - **C1 存储**：`GrafeoGraphStore` 实现 `GraphReadStore` + `GraphWriteStore`，全程直写 API，
    不经任何查询语言（`src/graph_grafeo.rs:301` 之前的存取路径）；
  - **C2 直写导入**：`.grafeo` 的 `--build-graph` 与 `IndexState` 边状态落图
    （`src/graph_grafeo.rs:739` 起的 `IndexStateStore` 实现，`:753` 的 `persist_index`）；
  - **C3 查询运行时**：`RuntimeGraphBackend::Grafeo`（`src/runtime.rs:162`）；
  - **C4 只读 GQL**：CLI `--gql`（`src/cli.rs:197`）→
    `GrafeoGraphStore::query_gql_read_only`（`src/graph_grafeo.rs:301`）。
- **仍 fail-closed 的面**（`.grafeo` 上）：
  - `ownership` 扫描与绑定读取（`src/scanner/indexer.rs:1268`、`src/runtime.rs:736`）；
  - diff-refresh 候选 `prepare`（`src/scanner/indexer.rs:1591`）与持久化
    `graph_db_mut`（`src/runtime.rs:261`）；
  - runtime `reload()`（`src/runtime.rs:1715`，独占文件锁下新句柄无法与旧句柄共存）。
  这些正是 M59 S1/S2 门禁未通过的部分。
- M59 journal 记录的真实语料测量（pin `c3c0528`、501 SPG / 828 TBL、旧后端
  89,178 节点 / 200,028 边、驻留约 3.72 GiB）是**迁移前测量**，**不是 Grafeo 验收**。
  该测量不能验收 Grafeo 的原因是**实际测量对象为迁移前的旧后端**，与报告所在目录无关。
  报告 `docs/ai-eval-runs/2026-09-06-m59-real-corpus-measurements.md` 可作为上述旧后端
  测量的记录；它不入知识库索引是语料管理规则，不否定其作为迁移前基线的用途。
  判断新的 Grafeo 证据须核对实际执行后端、版本与运行条件，仅凭目录名或是否入索引
  无法判断其有效性。

### 3.5 v1 hydrate 也可能得到**部分缺失**的图

`GraphDB::open_inner_v1`（`src/graph_redb.rs:796`）逐行解码 v1 节点/边表时，
对三类坏数据**计数并跳过**，不报错、不中断：

| 情况 | 处理 | 诊断码 |
|------|------|--------|
| 节点 value 反序列化失败 | 跳过该节点，`node_decode_failed += 1` | `GRAPH_DB_NODE_DECODE_FAILED` |
| 边 value 反序列化失败 | 跳过该边，`edge_decode_failed += 1` | `GRAPH_DB_EDGE_DECODE_FAILED` |
| 边端点节点不存在 | 跳过该边，`dangling_edge += 1` | `GRAPH_DB_EDGE_DANGLING_ENDPOINT` |

三者任一非零 → `HydrateDiagnostics::has_partial_loss()` 为真
（`src/diagnostics.rs:213`）→ 再汇总一条 `GRAPH_DB_PARTIAL_HYDRATE`（`src/diagnostics.rs:231`）。
这三类码的 `impact` 都是 `partial`（`src/diagnostics.rs:81-83`），即**当前图只覆盖
部分数据，查询结论可能是错的**；对照 `GRAPH_DB_V2_LAYOUT_UNREADABLE` 的 `impact` 是
`none`（`src/diagnostics.rs:84`）——丢 v2 shadow 不影响正确性，丢 v1 行会。

因此「v1 是权威布局、v2 只是 shadow」成立，但「fallback v1 得到的图一定完整」**不成立**。
旧的仓库注释与文档曾写「fallback v1（始终正确）」，其本意只是「v2 损坏时应当回落到 v1
布局」，不是保证 hydrate 结果无缺失（`src/graph_redb.rs:726-727` 注释已随之修正措辞）。
调用方应读 `GraphDB::hydrate_diagnostics()`（`src/graph_redb.rs:890`）并上报，
不要假设 `GraphDB::open` 成功即图完整。

## 4. 历史状态

- M54 建 diff-refresh 通路（`prepare` + `install_replacement` 分离）。
- M56 落 delta 持久化（`commit batch`）：增量提交只改受影响 keys。
- M58.3 PR1 refix（F2）把 per-file scanner 诊断从「随报告消失」改为「随 commit 同事务落库」，
  并改为全库口径合并。
- M59-B3 修掉 TBL 静默成功：坏 TBL 不再「删旧图 + 写空图 + 照常记 hash」。
- **2026-09-21 语义完整性补充（已被 PR42 取代的部分）**：当时记录「页面局部身份 helper
  仍未启用，来源撤销和共享节点生命周期未修」，「B5 跨文件边丢失/占位残留仍属已知缺陷」。
  CNB PR #42（跨文件边）与 GitHub PR #13（经 CNB PR #50 汇入，占位页回收）
  已把这两条改成正向断言（§3.1 / §3.2），该段结论不再适用，
  仅保留作演进记录：事实键含 metadata、`fact_schema_version=2` 拒载旧库、全局
  model/field 分隔符校验进 scanner，这些**仍然成立**。
- M59-M59-2 来源账本闭环（PR42）：ownership schema v2 + `ownership_ledgers` 表、
  `origin_file` 进事实键、页面局部 ID 在 SPG 内嵌 Dataflow 上启用、Definition/Reference
  分类修正、`--project-ref` 接入、B5 改为严格验收。
- 2026-09-22 三个根因级缺陷修复：身份塌陷（`PageScope` 在建节点前定身份）、
  checkpoint 原子性（失败轮保持旧值）、来源冲突透出（scan/prepare 双入口）。

## 5. 边界与限制

- 本文覆盖**本地目录扫描 + 双后端持久化（redb 默认 / `.grafeo` opt-in）**。远程 BI 会话
  内容拉取（`src/session/`）、diff-refresh 编排（`src/diff_refresh/`）与 browser/WASM
  持久化（`src/persistence/indexeddb.rs`）**均不在范围**；`.grafeo` 上这些通路全部
  fail-closed，见 §1.0。
- `docs/ai-eval-runs/2026-09-05-grafeo-spike-measurements.md` 与
  `2026-09-06-m59-real-corpus-measurements.md` 属评测产物，被排除出知识库索引。
- **问：本文能回答 CLI / stdio 层对坏 SPG 的错误码吗？答：不能，未知。**
  跨层行为见 [topic-cli-stdio-to-query.md](topic-cli-stdio-to-query.md)，两篇不得互相外推。
