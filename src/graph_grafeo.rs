//! Grafeo 图存储实现（M59-3 C1）
//!
//! 只走 grafeo 的直写/直读 API（`batch_create_nodes_with_props`、`batch_create_edges`、
//! `get_neighbors_outgoing/incoming`、`delete_node/delete_edge`），写入与读取路径上
//! 没有任何查询语言。依据是 M59 的 grafeo spike 实测：逐条 Cypher 导入 90,400 节点
//! 要 287.75s，同一批数据走直写 API 是 4.71s；而无属性索引的
//! `MATCH (n) WHERE n.id = $id` 建边在实验窗口内根本跑不完（全标签扫描）。
//! 所以本实现自持「稳定字符串 id → `NodeId`」映射，建边时直接用 `NodeId`，
//! 图库里不留 `id` 属性索引，原因见 `attach_writable`。
//!
//! 存取路径之外，C4 另开一个**只读** GQL 入口 `query_gql_read_only`，让 LLM 直接
//! 查询图而不经由我们手写的查询语言。它不影响上面的结论——写入与点查仍是直写 API，
//! GQL 只读、且只在调用方显式请求时才进引擎。
//!
//! 本模块同时承担 C1（GraphStore 契约）与 C2（索引状态提交 + 导入接线）。
//! 扫描编排侧见 `scanner::indexer::IndexScanStore`：file states、per-file
//! scanner 诊断、diff-refresh checkpoint 都以 `IndexState` 标签的 meta 节点
//! 形式存进同一张图（grafeo 没有独立 KV 接口，named graph 又依赖我们刻意
//! 不启用的 `lpg` feature），打开时按标签还原成内存缓存。
//! redb 仍是默认后端，退役在 D2，前置条件见
//! `docs/plans/2026-09-06-m59-grafeo-implementation-plan.md`。
//!
//! M59 S2 P2-1 起，本模块还承载 **ownership 落盘层**（项目绑定 marker + 来源账本）：
//! 与 `graph_redb` 的 `open_with_ownership` / `replace_ownership_ledgers` /
//! `ownership_ledgers` 同名能力，落在同一批 `IndexState` 节点上。生产 ownership
//! 扫描由 `scanner::indexer::scan_with_diagnostics_for_project` 通过 Grafeo candidate、
//! 完整 manifest 与 active pointer 接入；未绑定或不完整状态仍 fail-closed。

use crate::diff_refresh::DiffRefreshCheckpoint;
use crate::grafeo_ledger::{
    GraphByOrigin, LEDGER_RECORD_VERSION, LedgerRecord, conflicts_from_records, graph_size,
    is_readable_version, restore_ledgers,
};
use crate::graph::{Edge, EdgeSet, FileState, Node, NodeType};
use crate::graph_store::{
    GqlError, GqlRows, GraphEdgeView, GraphNeighbors, GraphReadStore, GraphStoreError,
    GraphStoreResult, GraphWriteStore, IndexCommit, IndexReport, IndexStateStore,
    merge_upsert_meta,
};
use crate::ownership::{
    FileContributionLedger, OWNERSHIP_SCHEMA_VERSION, OwnershipConflict, OwnershipLedgerSnapshot,
    PROJECT_BINDING_SCHEMA_VERSION, ProjectBinding,
};
use grafeo::database::BatchEdge;
use grafeo::{Config, GrafeoDB, NodeId, Role, Value};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

/// 限制单次构建给引擎的属性副本数。发布仍以整份校验过的候选库为单位。
const INSERT_BATCH: usize = 512;

/// 所有项目节点共用的标签。
///
/// 没有把 `NodeType` 编成标签：grafeo 的 `Session` 不提供改标签的 API
/// （`add_label`/`remove_label` 只在 core 的 `Node` 值上，改不回 store），
/// 而 `upsert_node` 必须支持把占位节点的类型改成确认后的类型
/// （B1 契约用例 `node_update_is_visible_through_adjacency` 直接要求这点）。
/// 标签一旦写死就会与 `node_type` 属性分叉，所以类型只存属性。
const LABEL_NODE: &str = "Node";

/// 稳定字符串 id
const PROP_ID: &str = "id";
/// 节点类型（`NodeType` 的 serde 变体名）
const PROP_NODE_TYPE: &str = "node_type";
/// 节点路径
const PROP_PATH: &str = "path";
/// 节点名
const PROP_NAME: &str = "name";
/// 节点/边 meta（JSON 文本；`Null` 表示无）
const PROP_META: &str = "meta";
/// 产生该实体或关系的源文件
const PROP_ORIGIN_FILE: &str = "origin_file";
/// 边的字段路径
const PROP_FIELD_PATH: &str = "field_path";

/// 索引侧状态记录共用的标签（file states / scanner 诊断 / checkpoint）。
///
/// 不用 grafeo 的 named graph 隔离：`store.graph(name)` 在 `lpg` feature 下
/// 才返回独立图，而我们刻意不开 `lpg`（它连带 gql/cypher/gremlin/sql-pgq
/// 四个解析器，正是体积大头），所以侧状态只能共存在同一张图里，靠标签与
/// 项目节点区分。`iter_nodes`/`node_count`/`rebuild_lookups` 全部按标签
/// 过滤，侧状态不会泄进项目图口径。
const LABEL_INDEX_STATE: &str = "IndexState";
/// IndexState 节点：命名空间 key（`{前缀}{logical_path}` 或单例名）
const PROP_STATE_KEY: &str = "key";
/// IndexState 节点：JSON 载荷
const PROP_STATE_VALUE: &str = "value";

/// meta key 前缀：file state（`file_state:{logical_path}`）
const PREFIX_FILE_STATE: &str = "file_state:";
/// meta key 前缀：per-file scanner 诊断 entry（`scanner_entry:{logical_path}`）
const PREFIX_SCANNER_ENTRY: &str = "scanner_entry:";
/// meta key 单例：diff-refresh checkpoint
const KEY_DIFF_REFRESH_CHECKPOINT: &str = "diff_refresh_checkpoint";

/// 下面是 M59 S2 P2-1 的 ownership 记录 key。
///
/// key 文本刻意与 redb 的 meta 键 / 所有权账本表键逐字相同：两后端的 marker
/// 语义是同一份契约，只是承载方式不同（redb 用 meta 表 + ledger 表，grafeo
/// 用 `IndexState` 节点 + `origin_file:` 前缀）。对齐 key 之后，人工核查
/// 「这个库到底声明了什么」时看的是同一组名字。
///
/// marker 节点放在 `KEY_` 单例名下（与 `diff_refresh_checkpoint` 同形），
/// 账本记录放 `origin_file:` 前缀名下——这个前缀加不进 `file_state:` /
/// `scanner_entry:` 的原因有两条：其一，账本键是来源文件路径，将来若与
/// 「文件状态」共用一个前缀会在 `load_state_record` 里分不清是哪一类；其二，
/// `graph_schema.rs` 的 `internal_records` 是 GQL 用户查询侧状态表的入口，
/// 前缀必须能唯一定位一类记录（前缀 → `WHERE s.key STARTS WITH '<前缀>'`）。
const KEY_OWNERSHIP_SCHEMA_VERSION: &str = "ownership_schema_version";
const KEY_OWNERSHIP_LEDGER_VERSION: &str = "ownership_ledger_version";
const KEY_PROJECT_BINDING_SCHEMA_VERSION: &str = "project_binding_schema_version";
const KEY_PROJECT_BINDING: &str = "project_binding";
/// 4 个归属标记的固定读取与校验顺序
const OWNERSHIP_MARKER_KEYS: [&str; 4] = [
    KEY_OWNERSHIP_SCHEMA_VERSION,
    KEY_OWNERSHIP_LEDGER_VERSION,
    KEY_PROJECT_BINDING_SCHEMA_VERSION,
    KEY_PROJECT_BINDING,
];
/// meta key 前缀：来源账本（`origin_file:{来源文件路径}`）
const PREFIX_OWNERSHIP_LEDGER: &str = "origin_file:";

/// 本项目共用的库配置。
///
/// 去掉单属性 16 MiB 的默认上限：每个文件的记录存成一条，大小随文件增长；上一版写的
/// 整份账本在真实项目里有 23 MB 一条的。写入方只有扫描器自己，不需要靠上限防外部输入。
fn store_config(config: Config) -> Config {
    config.without_max_property_size()
}

fn file_state_key(path: &str) -> String {
    format!("{PREFIX_FILE_STATE}{path}")
}

fn scanner_entry_key(path: &str) -> String {
    format!("{PREFIX_SCANNER_ENTRY}{path}")
}

fn ownership_ledger_key(origin_file: &str) -> String {
    format!("{PREFIX_OWNERSHIP_LEDGER}{origin_file}")
}

/// 只把有结构损坏证据的读写错误交给扫描器重建，权限、锁和普通 I/O 错误照常返回。
fn is_corruption(err: &grafeo::Error) -> bool {
    matches!(
        err,
        grafeo::Error::Corruption(_) | grafeo::Error::Serialization(_)
    ) || matches!(err, grafeo::Error::Io(e) if matches!(e.kind(), std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::InvalidData))
}

fn read_failed(err: grafeo::Error) -> GraphStoreError {
    if is_corruption(&err) {
        return GraphStoreError::Corrupted {
            reason: err.to_string(),
        };
    }
    GraphStoreError::ReadFailed {
        reason: err.to_string(),
    }
}

/// 引擎写入失败 → 本层错误；`what` 说明当时在写什么。
fn write_failed(what: impl std::fmt::Display) -> impl FnOnce(grafeo::Error) -> GraphStoreError {
    move |err| GraphStoreError::WriteFailed {
        reason: format!("{what}失败：{err}"),
    }
}

/// 解出一条账本记录，并核对内容里的来源文件与 key 一致。
fn read_ledger_record(origin_file: &str, value: &str) -> GraphStoreResult<LedgerRecord> {
    let record =
        LedgerRecord::from_json(value).map_err(|err| GraphStoreError::DeserializeFailed {
            reason: format!("还原来源账本 {origin_file} 失败：{err}"),
        })?;
    if record.origin_file() != origin_file {
        return Err(GraphStoreError::Corrupted {
            reason: format!(
                "来源账本 {origin_file} 的 payload origin_file 是 {}，与 key 不一致",
                record.origin_file()
            ),
        });
    }
    Ok(record)
}

/// 是否为 ownership 的 4 个单例 marker 之一。
///
/// 抽成函数而不是散在匹配分支里：写入侧（`sync_ownership_records` 的删除阶段）
/// 和读取侧（`load_state_record`）必须认同同一组 key，两处各抄一份清单迟早分叉。
fn is_ownership_marker_key(key: &str) -> bool {
    OWNERSHIP_MARKER_KEYS.contains(&key)
}

/// 构造一条 ownership 拒载错误。
///
/// 统一走 `GraphStoreError::OpenFailed`：`code()` 只按变体取码，ownership 的
/// 三种稳定错误（STALE / REQUIRED / MISMATCH）都靠 reason 文本承载，与 redb
/// 侧 `anyhow::bail!("GRAPH_...")` 的文本形态一致。做成 `OpenFailed` 而不是
/// `Corrupted` 是因为这些状态**都可通过从源重建解决**，不是数据损坏。
fn ownership_stale(reason: &str) -> GraphStoreError {
    GraphStoreError::OpenFailed {
        path: "<grafeo>".to_string(),
        reason: reason.to_string(),
    }
}

/// 断言一条 ownership marker 判定成立；不成立就按拒绝载入处理。
///
/// `reason` 必须带稳定错误码前缀（`GRAPH_OWNERSHIP_SCHEMA_STALE` /
/// `GRAPH_PROJECT_BINDING_*`）：调用方与诊断层按前缀分流，这是两后端共用的
/// 唯一可 grep 证据。
fn ensure_marker(condition: bool, reason: &str) -> GraphStoreResult<()> {
    if condition {
        return Ok(());
    }
    Err(ownership_stale(reason))
}

/// 只读 GQL 允许的起始关键字：引擎里能作为语句开头的纯读形态。
///
/// 白名单而非黑名单：引擎的 GQL 语句集还包含 INSERT/DELETE/MERGE/CREATE/DROP/
/// ALTER/SESSION/START/COMMIT/CALL 等，这些要么是写、要么会改会话状态、要么调
/// 内置过程，LLM 的图查询都用不到。`CALL` 刻意不放行：内置过程（图算法等）的
/// 副作用边界没有逐个审过。`WITH` / `SELECT` 也不在内：引擎的 GQL 语法里它们
/// 不能开头（`WITH` 只能出现在 MATCH 之后，`SELECT` 要求 `FROM` 的 SQL 形态），
/// 列进来只会放行必然语法错误的语句，并扩大需要审计的表面。
const GQL_READ_LEAD_KEYWORDS: &[&str] = &["MATCH", "OPTIONAL", "UNWIND", "FOR", "RETURN"];

/// 单条 GQL 查询的字节上限。查询文本来自 LLM，过长的输入没有合法用途。
const GQL_MAX_QUERY_BYTES: usize = 16 * 1024;

/// 严格校验 4 个 marker（顺序同 [`OWNERSHIP_MARKER_KEYS`]）与给定绑定是否匹配。
///
/// 判定顺序刻意与 redb `validate_ownership_markers` 一致：先版本、再绑定、
/// 最后完整性。先报版本是因为「版本不认识」比「绑定不对」更靠上游——版本
/// 都不认识时谈绑定没有意义。
fn check_ownership_markers(
    [ownership, ledger_version, binding_schema, project]: [Option<String>; 4],
    binding: &ProjectBinding,
) -> GraphStoreResult<()> {
    // 1) ownership schema 版本。缺失或不是当前值一律 STALE：旧实验库的
    //    `ownership_schema_version=1` 没有可证明的账本，不得认作当前格式。
    ensure_marker(
        ownership.as_deref() == Some(OWNERSHIP_SCHEMA_VERSION.to_string().as_str()),
        "GRAPH_OWNERSHIP_SCHEMA_STALE: ownership schema marker is missing or incompatible",
    )?;
    // 2) 账本载荷版本。marker 存在但账本版本缺失/不符，说明 marker 与账本
    //    不是同一版代码写的，账本内容不可解析。
    ensure_marker(
        is_readable_version(ledger_version.as_deref()),
        "GRAPH_OWNERSHIP_SCHEMA_STALE: ownership ledger version marker is missing or incompatible",
    )?;
    // 3) 绑定 schema 版本。它是「绑定记录本身可解释」的前提。
    ensure_marker(
        binding_schema.as_deref() == Some(PROJECT_BINDING_SCHEMA_VERSION.to_string().as_str()),
        "GRAPH_OWNERSHIP_SCHEMA_STALE: project binding schema marker is missing or incompatible",
    )?;
    // 4) 绑定值。缺 marker 报 REQUIRED（用绑定入口打开没有绑定的库），
    //    绑定值不同报 MISMATCH（跨项目打开别人构建的库）。
    let project = project.ok_or_else(|| {
        ownership_stale("GRAPH_PROJECT_BINDING_REQUIRED: use a project-bound entry point")
    })?;
    ensure_marker(
        project == binding.as_str(),
        "GRAPH_PROJECT_BINDING_MISMATCH: open with the original project binding",
    )?;
    Ok(())
}

/// 有任何 marker 就说明库声明过项目归属，未绑定入口一律拒载。
fn reject_unbound_markers(markers: &[Option<String>; 4]) -> GraphStoreResult<()> {
    if markers.iter().any(Option::is_some) {
        return Err(ownership_stale(
            "GRAPH_PROJECT_BINDING_REQUIRED: this graph declares project ownership; open it with its project binding (open_with_ownership / open_read_only_with_ownership)",
        ));
    }
    Ok(())
}

/// 在只读会话里执行一条 GQL；两道只读闸的说明见 `GrafeoGraphStore::query_gql_read_only`。
fn run_gql_read_only(db: &GrafeoDB, query: &str, max_rows: usize) -> Result<GqlRows, GqlError> {
    check_gql_read_only_shape(query)?;
    let session = db.session_with_role(Role::ReadOnly);
    let result =
        crate::gql_known_end::execute(&session, query).map_err(|err| classify_gql_error(&err))?;
    let total_rows = result.row_count();
    let rows = result
        .rows()
        .iter()
        .take(max_rows)
        .map(|row| row.iter().map(gql_value_to_json).collect())
        .collect();
    Ok(GqlRows {
        columns: result.columns.clone(),
        rows,
        total_rows,
        truncated: total_rows > max_rows,
        warnings: crate::gql_names::unknown_names(query),
    })
}

/// 只为执行 GQL 打开的图库。
///
/// `GrafeoGraphStore` 打开时要读出全部节点、边和来源账本来还原查找表，GQL 用不到。这里以
/// 文件级只读打开：引擎只读查询碰到的部分，关闭不写盘，多个查询进程可以同时读，写者异常
/// 退出留下的 WAL 由引擎在内存里回放，路径写错时报错而不是新建一个空库。
pub struct GrafeoQueryReader {
    db: GrafeoDB,
    /// 只读句柄实际打开的文件。后续检查不能把新发布的图当成本次查询所读的图。
    pub(crate) candidate: PathBuf,
}

impl GrafeoQueryReader {
    /// 打开 `db_path` 当前生效的一代；归属校验与 `GrafeoGraphStore` 的打开入口同口径。
    pub fn open_active(db_path: &Path, binding: Option<&ProjectBinding>) -> GraphStoreResult<Self> {
        let path = crate::grafeo_generation::ActivePointer::query_path(db_path, binding).map_err(
            |err| GraphStoreError::OpenFailed {
                path: db_path.display().to_string(),
                reason: err.to_string(),
            },
        )?;

        let db = GrafeoDB::open_read_only(&path).map_err(|err| GraphStoreError::OpenFailed {
            path: path.display().to_string(),
            reason: err.to_string(),
        })?;
        let reader = Self {
            db,
            candidate: path,
        };
        let markers = reader.ownership_markers()?;
        match binding {
            Some(binding) => check_ownership_markers(markers, binding)?,
            None => reject_unbound_markers(&markers)?,
        }
        Ok(reader)
    }

    /// 与 `GrafeoGraphStore::query_gql_read_only` 相同的只读边界。
    pub fn query_gql_read_only(&self, query: &str, max_rows: usize) -> Result<GqlRows, GqlError> {
        run_gql_read_only(&self.db, query, max_rows)
    }

    /// 不还原查找表，只读出「没有文件变化」这一轮要报告的内容。
    ///
    /// 库里有旧格式的整份账本，或图与账本的总数对不上时返回 `None`，由调用方走完整打开。
    pub(crate) fn build_state(&self) -> GraphStoreResult<Option<StoredBuildState>> {
        let query = format!(
            "MATCH (s:{LABEL_INDEX_STATE}) RETURN s.{PROP_STATE_KEY}, s.{PROP_STATE_VALUE}"
        );
        let result =
            self.db
                .session()
                .execute(&query)
                .map_err(|err| GraphStoreError::Corrupted {
                    reason: format!("读取索引状态失败：{err}"),
                })?;
        let mut file_states = HashMap::new();
        let mut scanner_entries = Vec::new();
        let mut records = Vec::new();
        for row in result.rows() {
            let [Some(key), Some(value)] = [0, 1].map(|i| row.get(i).and_then(Value::as_str))
            else {
                return Err(GraphStoreError::Corrupted {
                    reason: "索引状态记录缺少 key 或 value".to_string(),
                });
            };
            if let Some(path) = key.strip_prefix(PREFIX_FILE_STATE) {
                let state: FileState = serde_json::from_str(value).map_err(|err| {
                    GraphStoreError::DeserializeFailed {
                        reason: format!("还原 file_state {path} 失败：{err}"),
                    }
                })?;
                file_states.insert(path.to_string(), state);
            } else if let Some(path) = key.strip_prefix(PREFIX_SCANNER_ENTRY) {
                scanner_entries.push((path.to_string(), value.as_bytes().to_vec()));
            } else if let Some(origin_file) = key.strip_prefix(PREFIX_OWNERSHIP_LEDGER) {
                records.push(read_ledger_record(origin_file, value)?);
            }
        }

        let node_count = self
            .db
            .node_count()
            .map_err(read_failed)?
            .saturating_sub(result.row_count());
        let edge_count = self.db.edge_count().map_err(read_failed)?;
        if graph_size(&records) != Some((node_count, edge_count)) {
            return Ok(None);
        }
        let Some(conflicts) = conflicts_from_records(&records, |id| self.owner_of(id))? else {
            return Ok(None);
        };
        Ok(Some(StoredBuildState {
            file_states,
            scanner_entries,
            conflicts,
            node_count,
            edge_count,
        }))
    }

    /// 图里这个节点归属哪个来源文件。
    fn owner_of(&self, node_id: &str) -> GraphStoreResult<Option<String>> {
        let found = self
            .db
            .find_nodes_by_property(PROP_ID, &Value::from(node_id))
            .map_err(read_failed)?;
        let node = match found.first() {
            Some(id) => self.db.session().get_node(*id).map_err(read_failed)?,
            None => None,
        };
        let node = node.ok_or_else(|| GraphStoreError::Corrupted {
            reason: format!("来源账本里的节点 {node_id} 不在图中"),
        })?;
        Ok(read_text(
            |key| node.get_property(key).cloned(),
            PROP_ORIGIN_FILE,
        ))
    }

    fn ownership_markers(&self) -> GraphStoreResult<[Option<String>; 4]> {
        let mut markers = [None, None, None, None];
        for (marker, key) in markers.iter_mut().zip(OWNERSHIP_MARKER_KEYS) {
            let query = format!(
                "MATCH (s:{LABEL_INDEX_STATE}) WHERE s.{PROP_STATE_KEY} = '{key}' RETURN s.{PROP_STATE_VALUE}"
            );
            let result =
                self.db
                    .session()
                    .execute(&query)
                    .map_err(|err| GraphStoreError::Corrupted {
                        reason: format!("读取归属标记 {key} 失败：{err}"),
                    })?;
            *marker = result
                .rows()
                .first()
                .and_then(|row| row.first())
                .and_then(|value| value.as_str().map(str::to_string));
        }
        Ok(markers)
    }
}

/// 一代图库已提交的构建状态，见 [`GrafeoQueryReader::build_state`]。
pub(crate) struct StoredBuildState {
    pub file_states: HashMap<String, FileState>,
    pub scanner_entries: Vec<(String, Vec<u8>)>,
    pub conflicts: Vec<OwnershipConflict>,
    pub node_count: usize,
    pub edge_count: usize,
}

/// 引擎放在单文件库旁边的 WAL 目录；正常关闭时由引擎删除。
pub(crate) fn wal_path(db_path: &Path) -> PathBuf {
    beside(db_path, ".wal")
}

/// 引擎第一次以读写方式打开 0.5 版图库时，把原文件另存到这里。
pub(crate) fn pre_upgrade_path(db_path: &Path) -> PathBuf {
    beside(db_path, ".pre-0.6")
}

fn beside(db_path: &Path, suffix: &str) -> PathBuf {
    let mut path = db_path.as_os_str().to_owned();
    path.push(suffix);
    PathBuf::from(path)
}

/// 引擎之外的第二道闸：拦截「不改图、但越出图本身」的语句形态。
///
/// 引擎的 `Role::ReadOnly` 会话已经挡掉所有写入（见 `query_gql_read_only`），
/// 但 grafeo 的 GQL 带 `LOAD DATA FROM '<本地路径>' FORMAT CSV|JSONL|PARQUET AS row`
///（以及 Cypher 兼容写法 `LOAD CSV FROM ...`）：它是读，只读会话照样放行，
/// 结果就是 LLM 能把任意本地文本文件当 CSV 读出来。图查询没有理由碰文件系统。
///
/// `LOAD` 在引擎词法里是普通标识符（可出现在语句开头，也可出现在任意子句位置），
/// 所以不按位置判断，而是对全文做 ASCII 单词切分：任何一个单词等于 `LOAD`
///（大小写不敏感、含反引号包裹和字符串字面量内的出现）就整条拒绝。代价是
/// 变量/属性/字符串里恰好出现 `load` 一词的合法查询也会被拒，改个写法即可，
/// 而拒绝方向是安全方向——判定边界与引擎词法不一致时，宁可误拒也不能漏放。
fn check_gql_read_only_shape(query: &str) -> Result<(), GqlError> {
    if query.len() > GQL_MAX_QUERY_BYTES {
        return Err(GqlError::new(
            "GQL_QUERY_INVALID",
            format!(
                "查询长度 {} 字节，超过上限 {GQL_MAX_QUERY_BYTES}",
                query.len()
            ),
        ));
    }
    let trimmed = query.trim_start();
    let lead: String = trimmed
        .chars()
        .take_while(|ch| ch.is_ascii_alphabetic())
        .collect();
    if !GQL_READ_LEAD_KEYWORDS
        .iter()
        .any(|keyword| keyword.eq_ignore_ascii_case(&lead))
    {
        return Err(GqlError::new(
            "GQL_READ_ONLY",
            format!(
                "只允许以 {} 开头的只读查询",
                GQL_READ_LEAD_KEYWORDS.join("/")
            ),
        ));
    }
    let mentions_load = query
        .split(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_'))
        .any(|word| word.eq_ignore_ascii_case("LOAD"));
    if mentions_load {
        return Err(GqlError::new(
            "GQL_READ_ONLY",
            "不允许 LOAD（读取本地文件）；查询里的变量、属性或字符串字面量也不能含 LOAD 一词",
        ));
    }
    Ok(())
}

/// 把引擎错误归到稳定的 GQL 错误码：写入被拒、查询本身有误、其余读取失败。
///
/// 只读会话挡写有两条出口：计划里带写算子时返回 `TransactionReadOnly`
///（GRAFEO-T003），而角色鉴权先于它触发时是 `permission denied` 的语义错误，
/// 两者都是「被拒绝的写入」，对调用方是同一个信号。
fn classify_gql_error(err: &grafeo::Error) -> GqlError {
    let code = err.error_code().as_str();
    let detail = err.to_string();
    if code == "GRAFEO-T003" || detail.contains("permission denied") {
        return GqlError::new("GQL_READ_ONLY", format!("只读会话拒绝写入语句（{detail}）"));
    }
    match code {
        // 词法/语法/语义错误：调用方改写查询即可，错误文本带位置与期望项。
        "GRAFEO-Q001" | "GRAFEO-Q002" | "GRAFEO-Q005" => GqlError::new("GQL_QUERY_INVALID", detail),
        "GRAFEO-Q003" => GqlError::new("GQL_QUERY_TIMEOUT", detail),
        _ => GqlError::new("GQL_QUERY_FAILED", detail),
    }
}

/// 引擎值 → JSON。标量与容器按语义映射；时间、字节、向量、路径等没有自然 JSON
/// 形态的值走 `Display` 文本，保证 LLM 拿到的永远是可读的 JSON 而不是外部枚举标签。
fn gql_value_to_json(value: &Value) -> serde_json::Value {
    match value {
        Value::Null => serde_json::Value::Null,
        Value::Bool(flag) => serde_json::Value::Bool(*flag),
        Value::Int64(number) => serde_json::Value::from(*number),
        // NaN / ±inf 没有 JSON 数字表示，退回文本而不是静默变 null。
        Value::Float64(number) => serde_json::Number::from_f64(*number)
            .map(serde_json::Value::Number)
            .unwrap_or_else(|| serde_json::Value::String(number.to_string())),
        // GQL 里带小数点的字面量与除法结果是精确小数；JSON 只有一种数字。
        Value::Decimal(number) => serde_json::Value::from(number.to_f64()),
        Value::String(text) => serde_json::Value::String(text.to_string()),
        Value::List(items) => {
            serde_json::Value::Array(items.iter().map(gql_value_to_json).collect())
        }
        Value::Map(entries) => serde_json::Value::Object(
            entries
                .iter()
                .map(|(key, entry)| (key.to_string(), gql_value_to_json(entry)))
                .collect(),
        ),
        other => serde_json::Value::String(other.to_string()),
    }
}

/// Grafeo 图存储
///
/// 计数口径：`node_count` 取 `node_ids.len()`（排除 IndexState meta 节点与
/// 任何外来标签节点），`edge_count` 取 `db.edge_count()`——meta 节点从不上边，
/// 引擎计数又按当前 epoch 过滤 tombstone，两边都恰好是项目图口径。
///
/// 删除节点必须自己先删光它的邻边：grafeo 的 `delete_node` 只标记节点版本链
/// 并摘掉标签/属性索引，**不级联删边**，残留的边会让邻接表指向一个已删节点。
///
/// 与 redb 的提交语义差异：这里不把一轮写入包进引擎事务，apply 阶段的
/// 节点/边写入立即生效，`persist_index` 只落侧状态。中途崩溃会留下
/// 「图已部分更新、file_states 仍旧」的窗口——下轮 diff 把同一批文件再判脏，
/// 按旧 state 的 `node_ids` 重放删除+重写即可收敛（节点 id 与边事实都是
/// 内容决定的，重放幂等）。已知残留风险：崩溃后文件内容又回滚时，崩溃前
/// 写入的新节点可能变成无人引用的孤儿（没有任何已提交 state 记得它们）；
/// 是否引入按 `origin_file` 的 GC 留给 D1 验收再评估。
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum PersistWriteKind {
    ScannerEntryUpsert,
    ScannerEntryDelete,
    FileStateUpsert,
    FileStateDelete,
    CheckpointUpsert,
    CheckpointDelete,
    OwnershipLedgerUpsert,
    OwnershipLedgerDelete,
    OwnershipSchemaMarker,
    OwnershipLedgerVersionMarker,
    ProjectBindingSchemaMarker,
    ProjectBindingMarker,
    DirtyCleanup,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PersistWriteFault {
    pub kind: PersistWriteKind,
    pub nth: usize,
}

#[derive(Default)]
struct PersistFaultInjector {
    fault: Option<PersistWriteFault>,
    counts: HashMap<PersistWriteKind, usize>,
}

impl PersistFaultInjector {
    fn before(&mut self, kind: PersistWriteKind) -> GraphStoreResult<()> {
        let count = {
            let count = self.counts.entry(kind).or_insert(0);
            *count += 1;
            *count
        };
        if self.fault == Some(PersistWriteFault { kind, nth: count }) {
            return Err(GraphStoreError::WriteFailed {
                reason: format!(
                    "GRAPH_COMMIT_UNAVAILABLE: injected Grafeo persist fault kind={kind:?} nth={count}",
                ),
            });
        }
        Ok(())
    }
}

pub struct GrafeoGraphStore {
    db: GrafeoDB,
    /// Persistent database path; None for in-memory stores.
    db_path: Option<PathBuf>,
    /// 稳定字符串 id → grafeo `NodeId`，建边与点查都靠它，避免按属性扫描
    node_ids: HashMap<String, NodeId>,
    /// 已在库里的边，用来去重；全部字段相同才算同一条，与 `memory_graph_store` /
    /// `graph_redb` 的 `seen_edges` 同口径
    seen_edges: EdgeSet<Edge>,
    /// IndexState meta 节点：key → `NodeId` 定位表
    meta_nodes: HashMap<String, NodeId>,
    /// 已落库的 file states 缓存（打开时随 meta 节点复原，diff 的唯一输入）
    file_states: HashMap<String, FileState>,
    /// 已落库的 per-file scanner 诊断缓存
    scanner_entries: HashMap<String, Vec<u8>>,
    /// 已落库的 diff-refresh checkpoint
    checkpoint: Option<DiffRefreshCheckpoint>,
    /// 打开时核验的项目绑定；未绑定的普通句柄为 `None`。
    ///
    /// 与磁盘上的 `project_binding` marker 是两件事：这里记的是「本句柄以
    /// 哪个绑定打开」，提交前要再和磁盘比一次，防止句柄打开后库被别人重新
    /// 绑定（redb 侧 `persist_internal` 的同一道校验）。
    project_binding: Option<ProjectBinding>,
    /// 是否已启用真实来源账本。只有 `open_with_ownership` 能把它置真。
    ownership_enabled: bool,
    /// 当前句柄持有的来源账本，与 grafeo 里的 `origin_file:` 记录一一对应。
    ///
    /// 用 `BTreeMap` 而非 `HashMap`：提交时按 key 有序重写，同一批账本在任何
    /// 句柄上序列化出的字节序一致，diff 与快照对比才不会因迭代序抖动。
    ownership_ledgers: BTreeMap<String, FileContributionLedger>,
    /// 本轮账本是否变化。与 `IndexStateStore::persist_index` 的提交条件同位：
    /// 无图变化、无侧状态变化、但账本变了，也必须真的落一次盘。
    ownership_dirty: bool,
    /// 本轮 upsert 过的节点 id（persist 后清空，与 redb `dirty_nodes` 同口径）
    dirty_nodes: HashSet<String>,
    /// 本轮删除的节点 id（persist 后清空，与 redb `removed_nodes` 同口径）
    removed_nodes: HashSet<String>,
}

impl std::fmt::Debug for GrafeoGraphStore {
    /// `GrafeoDB` 未实现 `Debug`，这里只打印可观测的规模信息。
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GrafeoGraphStore")
            .field("nodes", &self.node_ids.len())
            .field("edge_facts", &self.seen_edges.len())
            .finish()
    }
}

impl GrafeoGraphStore {
    /// 建一个纯内存库（测试与 browser 侧的等价后端）
    pub fn in_memory() -> GraphStoreResult<Self> {
        let db = GrafeoDB::with_config(store_config(Config::in_memory())).map_err(|err| {
            GraphStoreError::OpenFailed {
                path: "<memory>".to_string(),
                reason: err.to_string(),
            }
        })?;
        Self::attach_writable(db)
    }

    /// 打开（或创建）一个持久化库，并从现有内容重建 id 映射与去重键。
    ///
    /// **路径须以 `.grafeo` 结尾**：grafeo 对新路径按扩展名选存储格式，
    /// 只有单文件格式支持 `open_read_only`（共享读），目录格式是 legacy WAL 布局。
    pub fn open(path: impl AsRef<Path>) -> GraphStoreResult<Self> {
        let store = Self::open_persistent_unchecked(path.as_ref())?;
        store.reject_unbound_open_of_owned_database()?;
        Ok(store)
    }

    /// 以只读方式打开已有库（多进程共享读，不回放 WAL、不允许写）
    ///
    /// 与 `open` 共用同一道未绑定拒载闸：只读入口同样不许读绑定库，否则
    /// 「换个入口就能看别人的库」这条越权读永远绕得过去。
    pub fn open_read_only(path: impl AsRef<Path>) -> GraphStoreResult<Self> {
        let store = Self::open_read_only_unchecked(path.as_ref())?;
        store.reject_unbound_open_of_owned_database()?;
        Ok(store)
    }

    /// 打开持久化库并重建查找表，**不**做未绑定拒载判定。
    ///
    /// 两个调用方：`open()` 在它之后补上那道闸；带绑定入口
    /// （`open_with_ownership`）以及测试用的 raw 入口直接用它——闸门的语义是
    /// 「未绑定入口不许碰绑定库」，不是「谁也不许碰」。
    fn open_persistent_unchecked(path: &Path) -> GraphStoreResult<Self> {
        let db = GrafeoDB::with_config(store_config(Config::persistent(path))).map_err(|err| {
            if is_corruption(&err) {
                return GraphStoreError::Corrupted {
                    reason: err.to_string(),
                };
            }
            GraphStoreError::OpenFailed {
                path: path.display().to_string(),
                reason: err.to_string(),
            }
        })?;
        let mut store = Self::attach_writable(db)?;
        store.db_path = Some(path.to_path_buf());
        store.rebuild_lookups()?;
        Ok(store)
    }

    /// 只读打开并重建查找表，**不**做未绑定拒载判定（理由同上）。
    fn open_read_only_unchecked(path: &Path) -> GraphStoreResult<Self> {
        let db = GrafeoDB::open_read_only(path).map_err(|err| GraphStoreError::OpenFailed {
            path: path.display().to_string(),
            reason: err.to_string(),
        })?;
        let mut store = Self::attach(db);
        store.db_path = Some(path.to_path_buf());
        store.rebuild_lookups()?;
        Ok(store)
    }

    /// 读一遍整个库文件并核对每一段的校验和。打开和查询只校验读到的部分。
    pub(crate) fn check_whole_file(&self) -> GraphStoreResult<()> {
        let found = self.db.validate().map_err(read_failed)?;
        match found.errors.first() {
            Some(first) => Err(GraphStoreError::Corrupted {
                reason: format!("{}（共 {} 处）", first.message, found.errors.len()),
            }),
            None => Ok(()),
        }
    }

    /// 关闭库：落 checkpoint 到 `.grafeo` 文件并释放文件锁。
    /// 消费 `self`，因为 grafeo 关闭后该句柄不可再用。
    pub fn close(self) -> GraphStoreResult<()> {
        self.db.close().map_err(|err| GraphStoreError::WriteFailed {
            reason: err.to_string(),
        })
    }

    // ------------------------------------------------------------------
    // M59 S2 P2-1：ownership 落盘层
    // ------------------------------------------------------------------

    /// 以「已启用来源账本」的绑定句柄打开（或初始化）一个库。
    ///
    /// 与 `graph_redb::GraphDB::open_with_ownership` 的契约对齐：这里负责账本
    /// marker/records 的读取、替换、校验与持久化。生产扫描入口通过
    /// `scan_with_diagnostics_for_project` 打开 candidate，并在完整 manifest
    /// 写入后切换 active pointer；未绑定或缺失状态仍 fail-closed。
    ///
    /// 三条路径按磁盘现状分流：
    /// - 空库/新库：写全套 marker，并当场写成「空账本」形状（见
    ///   `initialize_ownership`，最后一步才落 marker）；
    /// - 已有完整 marker：**只校验，一个字节都不写**。补写等于用当前代码
    ///   猜测历史库的真实状态，会把「版本对不上的旧库」洗成看起来健康的新库；
    /// - 残缺/未知 marker：报 `GRAPH_OWNERSHIP_SCHEMA_STALE` 要求重建。
    pub fn open_with_ownership(
        path: impl AsRef<Path>,
        binding: &ProjectBinding,
    ) -> GraphStoreResult<Self> {
        let path = path.as_ref();
        // 不走 `open()`：那正是这道闸要求调用方换掉的未绑定入口，从它进来会被
        // 自己的闸拒掉。带绑定入口本来就该能打开绑定库，所以直接用未校验底层打开。
        let mut store = Self::open_persistent_unchecked(path)?;
        store.initialize_ownership(binding)?;
        store.with_validated_binding(binding)
    }

    /// 已发布的副本即使被截断成空库也不能按新库初始化。
    pub(crate) fn open_existing_bound(
        path: &Path,
        binding: &ProjectBinding,
    ) -> GraphStoreResult<Self> {
        Self::open_persistent_unchecked(path)?.with_validated_binding(binding)
    }

    fn with_validated_binding(mut self, binding: &ProjectBinding) -> GraphStoreResult<Self> {
        // 初始化/校验走完之后再复核一次 marker：初始化写下的 marker 要能被
        // 同一套严格校验承认，否则就成了「写进去、自己却读不回来」的自证错误。
        // 这里只是复用校验函数，不做任何补写。
        self.validate_ownership_markers(binding)?;
        self.project_binding = Some(binding.clone());
        self.ownership_enabled = true;
        Ok(self)
    }

    /// 以只读方式打开一个已启用来源账本的绑定句柄。
    ///
    /// 与写入入口的关键差别：这里**不初始化、不修补**。库不存在、marker 缺失
    /// 或版本不符都直接拒载——只读入口一旦「顺手初始化」，读方就成了写方。
    pub fn open_read_only_with_ownership(
        path: impl AsRef<Path>,
        binding: &ProjectBinding,
    ) -> GraphStoreResult<Self> {
        let path = path.as_ref();
        // 同上：只读侧也直接走未校验底层打开。
        let mut store = Self::open_read_only_unchecked(path)?;
        store.validate_ownership_markers(binding)?;
        store.project_binding = Some(binding.clone());
        store.ownership_enabled = true;
        Ok(store)
    }

    /// 用给定的完整账本替换当前句柄的账本（真正的落盘发生在下一次
    /// `persist_index`）。
    ///
    /// 先确认项目绑定并校验 key 与 `origin_file`，再替换内存状态。
    /// 持久化快照的版本和项目归属仍在加载时验证。
    pub fn replace_ownership_ledgers(
        &mut self,
        ledgers: BTreeMap<String, FileContributionLedger>,
    ) -> GraphStoreResult<()> {
        self.require_ownership_binding()?;
        OwnershipLedgerSnapshot::validate_files(&ledgers).map_err(|err| {
            GraphStoreError::InvalidArgument {
                message: format!("来源账本校验失败：{err:#}"),
            }
        })?;
        self.ownership_ledgers = ledgers;
        self.ownership_dirty = true;
        Ok(())
    }

    /// 当前句柄持有的来源账本；未启用 ownership 时为 `None`。
    pub fn ownership_ledgers(&self) -> Option<&BTreeMap<String, FileContributionLedger>> {
        self.ownership_enabled.then_some(&self.ownership_ledgers)
    }

    /// 仅供独占候选图的扫描器取走账本。成功时必须整份放回，失败时丢弃候选。
    pub(crate) fn take_scan_ledgers(
        &mut self,
    ) -> Option<std::collections::BTreeMap<String, FileContributionLedger>> {
        self.ownership_enabled
            .then(|| std::mem::take(&mut self.ownership_ledgers))
    }

    /// 当前句柄打开时核验的项目绑定；未绑定为 `None`。
    pub fn project_binding(&self) -> Option<&ProjectBinding> {
        self.project_binding.as_ref()
    }

    /// 当前句柄是否已启用来源账本（ownership）路径。
    pub fn ownership_enabled(&self) -> bool {
        self.ownership_enabled
    }

    /// Persistent path used by the generation manifest writer.
    pub fn database_path(&self) -> Option<&Path> {
        self.db_path.as_deref()
    }

    /// 未绑定入口的拒载闸：磁盘上存在任一 ownership marker 即拒绝打开。
    ///
    /// 为什么需要这道闸：`open` / `open_read_only` 是普通扫描（`scanner::indexer`）、
    /// runtime 读侧与所有未带项目绑定的调用方会走的入口，它们不知道绑定、也不校验
    /// 绑定。若放行，两条真实的坏后果是：
    /// 1. **写污染**：普通 `--build-graph` 会往一个已绑定库写节点、`file_state:`、
    ///    `scanner_entry:`，而账本（`origin_file:` 记录）说的是「这些文件贡献了哪些
    ///    事实」——图被改、账本没动，绑定方下次打开读到的是「账本与图对不上」却
    ///    被判成健康的库。
    /// 2. **越权读**：不给绑定就能把别人项目的库当普通图读出来，项目绑定形同虚设。
    ///
    /// 判据取「任一 marker 存在」（含残缺 marker）而不是「4 个 marker 齐」：残缺
    /// marker 正说明这个库处在 ownership 状态机里，交给普通路径去「顺手修一下」
    /// 只会把可诊断的坏库洗成看不出来的坏库。同理不放过
    /// `project_binding_schema_version` 单独存在的准备态库——它已经声明了绑定意图，
    /// 不属于未绑定入口的处理范围。
    ///
    /// 错误码用 `GRAPH_PROJECT_BINDING_REQUIRED` 而不是 STALE：库没坏，是打开方式
    /// 不对，换成带绑定的入口（`open_with_ownership` / `open_read_only_with_ownership`）
    /// 就能读。这是 spec `2026-09-21-project-binding-gate-design.md` 第 3 条
    /// 「未绑定 open / readonly / scanner 不能访问绑定库」的落地位置。
    fn reject_unbound_open_of_owned_database(&self) -> GraphStoreResult<()> {
        reject_unbound_markers(&self.disk_ownership_markers()?)
    }

    // ------------------------------------------------------------------
    // 测试专用：绕过未绑定拒载闸的底层打开入口。
    // ------------------------------------------------------------------

    /// 底层原始入口：**不设未绑定拒载闸**，只开库并重建查找表。
    ///
    /// 只给测试用，所以 `#[doc(hidden)]`：集成测试（`tests/`）在当前 crate 结构
    /// 下拿不到 `pub(crate)`，而「坏库 / 半写库」这类现场必须绕过生产入口才造得
    /// 出来、才读得回原值：
    /// - 造坏 marker、事后核对磁盘值有没有被补写（`test_*` 三件套的前置）；
    /// - 断言未绑定入口拒载之后库内容一个字节没动。
    ///
    /// 生产代码不得调用：它存在的意义恰恰是**能**打开绑定库，而这正是
    /// `open()` / `open_read_only()` 要挡的事。
    #[doc(hidden)]
    pub fn test_open_raw(path: impl AsRef<Path>) -> GraphStoreResult<Self> {
        Self::open_persistent_unchecked(path.as_ref())
    }

    // ------------------------------------------------------------------
    // 测试专用：构造「正常流程不会写出」的库状态，供打开入口的拒载用例使用。
    //
    // 这些方法 `#[doc(hidden)]` 且带 `test_` 前缀，是**有意**存在的公开面：
    // 拒载逻辑只能靠「磁盘上有一个坏库」来验证，而坏库必须绕过正常写入流程
    // 才能造出来。集成测试（`tests/m59_p2_grafeo_ownership_tests.rs`）在当前
    // crate 结构下拿不到 `pub(crate)` 可见性，所以这里选择显式暴露而不另建
    // 一套 feature 或给生产路径加后门开关。
    // ------------------------------------------------------------------

    /// 直接覆盖/新建一条 `IndexState` 记录（绕过一切校验）。
    #[doc(hidden)]
    pub fn test_force_state_record(&mut self, key: &str, value: &str) -> GraphStoreResult<()> {
        // 定位表里没有这条 key 时 `put_state` 会新建节点并登记；已失效的记录
        // （节点已被删但 key 还在表里）先摘掉，避免写到已删节点上。
        if let Some(node_id) = self.meta_nodes.get(key).copied() {
            let node = self.db.session().get_node(node_id).map_err(read_failed)?;
            if node.is_none() {
                self.meta_nodes.remove(key);
            }
        }
        self.put_state(key, value)
    }

    /// 直接删除一条 `IndexState` 记录（不存在即 no-op）。
    #[doc(hidden)]
    pub fn test_drop_state_record(&mut self, key: &str) -> GraphStoreResult<()> {
        self.delete_state(key)
    }

    /// 读取一条 `IndexState` 记录的 value 原文；不存在为 `None`。
    ///
    /// 读磁盘节点而非缓存：验收「拒载后库内容有没有被补写覆盖」时，必须看到
    /// 磁盘上的真实字节。
    #[doc(hidden)]
    pub fn test_state_record_value(&self, key: &str) -> Option<String> {
        self.disk_state_value(key).expect("read state record")
    }

    /// 从磁盘节点读一条 `IndexState` 记录的原文；不存在为 `None`。
    fn disk_state_value(&self, key: &str) -> GraphStoreResult<Option<String>> {
        let Some(&node_id) = self.meta_nodes.get(key) else {
            return Ok(None);
        };
        let node = self.db.session().get_node(node_id).map_err(read_failed)?;
        Ok(node
            .and_then(|node| read_text(|prop| node.get_property(prop).cloned(), PROP_STATE_VALUE)))
    }

    /// 取当前绑定，缺失时按「ownership 库缺绑定」报错。
    fn require_ownership_binding(&self) -> GraphStoreResult<&ProjectBinding> {
        self.project_binding
            .as_ref()
            .ok_or(GraphStoreError::InvalidArgument {
            message:
                "GRAPH_OWNERSHIP_SCHEMA_STALE: ownership ledger requires an ownership-bound graph"
                    .to_string(),
        })
    }

    /// 初始化或严格校验 ownership marker。
    ///
    /// 内部两类错误按同一套稳定错误码归并（`GraphStoreError::code()` 只认
    /// 变体、不认文本），因此统一用 `OpenFailed { reason }` 承载，reason 里带
    /// `GRAPH_OWNERSHIP_SCHEMA_STALE` / `GRAPH_PROJECT_BINDING_*` 前缀，与 redb
    /// 侧的 `anyhow::bail!` 文本保持同一套可 grep 的证据。
    fn initialize_ownership(&mut self, binding: &ProjectBinding) -> GraphStoreResult<()> {
        // 先取磁盘现状。`rebuild_lookups` 已经把 marker 与账本还原进缓存，
        // 但**这里必须重新读一遍节点内容**，不能只看「缓存里有这个 key」：
        // 缓存只说存在，说不了版本对不对。
        let markers = self.disk_ownership_markers()?;
        let has_any_marker = markers.iter().any(Option::is_some);

        if !has_any_marker {
            // 一个 marker 都没有：这是「从未启用过 ownership」的库。
            // 只有在库本身为空时才允许初始化——已建好图却没 marker 的库，
            // 账本从哪来无从证明，只能从源重建。
            if self.ownership_database_is_populated()? {
                return Err(ownership_stale(
                    "GRAPH_OWNERSHIP_SCHEMA_STALE: existing graph has no source ledger; rebuild from source into a new graph path",
                ));
            }
            return self.write_ownership_markers(binding);
        }

        // 有 marker：逐条严格校验，绝不补写覆盖。
        self.validate_ownership_markers(binding)
    }

    /// 从磁盘节点读出 4 个 marker 的原始文本（顺序：ownership schema、
    /// ledger 版本、binding schema、binding 值）。
    ///
    /// 直接读节点属性而不用 `self.meta_nodes` 定位表：调用点可能在
    /// `rebuild_lookups` 之外的时机，且这里只需要「磁盘上到底写了什么」这一
    /// 事实，不关心缓存。
    fn disk_ownership_markers(&self) -> GraphStoreResult<[Option<String>; 4]> {
        let mut markers = [None, None, None, None];
        for (marker, key) in markers.iter_mut().zip(OWNERSHIP_MARKER_KEYS) {
            *marker = self.disk_state_value(key)?;
        }
        Ok(markers)
    }

    /// 库里是否已有任何持久化内容（节点、边、侧状态、账本都算）。
    ///
    /// 与 redb `ensure_or_initialize_ownership` 的 `populated` 判据对齐：判的是
    /// 「这个库曾经存过东西」，不是「图好不好看」。`IndexState` 节点不能算进
    /// 项目图，但属于库里已有的内容，必须算——否则一个只写过 checkpoint 的
    /// 库会被误认为空库而被补上 ownership marker。
    fn ownership_database_is_populated(&self) -> GraphStoreResult<bool> {
        if !self.node_ids.is_empty() || self.edge_count()? > 0 {
            return Ok(true);
        }
        Ok(!self.file_states.is_empty()
            || !self.scanner_entries.is_empty()
            || self.checkpoint.is_some()
            || !self.ownership_ledgers.is_empty())
    }

    /// 空库初始化：按「账本记录先写、版本 marker 最后写」的顺序落盘。
    ///
    /// 这里逐条写、不用引擎事务，写序列本身没有原子性保证，
    /// 所以只能靠**顺序**换取「失败后仍可判读」：
    /// 1. 先把 4 个 marker 的旧记录清干净（正常情况下一个都没有）；
    /// 2. **最后**写 4 个 marker（空账本就是没有记录，不需要另写）。
    ///
    /// 反过来的话，中途崩溃会留下「标记齐了、账本却没有」的半 marker 库——
    /// 这种库在下次打开时会被严格校验判成残缺而要求重建，等于把一次可重试的
    /// 初始化失败升级成整库重建。按上面顺序，崩溃留下的只是「没有 marker 的
    /// 空库」，下次打开重新初始化即可，代价为零。
    fn write_ownership_markers(&mut self, binding: &ProjectBinding) -> GraphStoreResult<()> {
        // 第 1 步：清掉可能残留的 marker / 账本记录。账本也一起清，
        // 避免出现「marker 全新、账本却是上一轮遗留」的混合态。
        let stale_keys: Vec<String> = self
            .meta_nodes
            .keys()
            .filter(|key| is_ownership_marker_key(key) || key.starts_with(PREFIX_OWNERSHIP_LEDGER))
            .cloned()
            .collect();
        for key in stale_keys {
            self.delete_state(&key)?;
        }
        self.ownership_ledgers.clear();

        // 第 2 步（最后一笔）：写 marker。空库的账本就是「一条记录都没有」，
        // marker 一旦落盘就代表「这个库的 ownership 状态是完整的」。
        self.put_state(
            KEY_OWNERSHIP_SCHEMA_VERSION,
            &OWNERSHIP_SCHEMA_VERSION.to_string(),
        )?;
        self.put_state(
            KEY_OWNERSHIP_LEDGER_VERSION,
            &LEDGER_RECORD_VERSION.to_string(),
        )?;
        self.put_state(
            KEY_PROJECT_BINDING_SCHEMA_VERSION,
            &PROJECT_BINDING_SCHEMA_VERSION.to_string(),
        )?;
        self.put_state(KEY_PROJECT_BINDING, binding.as_str())?;
        Ok(())
    }

    /// 严格校验磁盘上的 marker 与本句柄的绑定是否匹配。
    fn validate_ownership_markers(&self, binding: &ProjectBinding) -> GraphStoreResult<()> {
        check_ownership_markers(self.disk_ownership_markers()?, binding)
    }

    /// 把内存账本中图没有记下的部分落到磁盘，并保证「账本 → marker」的写入顺序。
    ///
    /// 这一步是 `persist_index` 的尾部动作，也是本包最需要小心的地方：
    /// 这里不用引擎事务，任何一步失败都可能留下半状态。这里按下面的顺序换取
    /// 失败后仍可判读的结果：
    ///
    /// 1. **先写/更新**新增与变更的账本记录；
    /// 2. **再删除**已消失的账本记录；
    /// 3. **最后**写 marker（版本不变时是幂等重写同一批值）。
    ///
    /// 为什么 marker 必须最后：marker 是「账本完整」的承诺。中途失败若停在
    /// 1/2 之间，磁盘上账本可能是半新半旧，但 marker 还在（旧值没动），下次
    /// 打开会读到半账本——所以顺序之外还要靠**提交整体重放**收敛：账本是
    /// 全量替换语义（调用方 `replace_ownership_ledgers` 给的是完整快照），
    /// 下一轮提交会把这份快照重新写一遍，届时缺失的记录会被补齐、多余的记录
    /// 会被删除。而如果 marker 先写、账本没写完，判读方看到的是「承诺已给出、
    /// 内容不齐」，连重放的机会都没有。
    ///
    /// 删除排在写入之后：先删后写的话，中途失败会让「本应保留的记录」暂时
    /// 消失；先写后删则只是「旧记录多留一会儿」，两种都是半状态，但后者在
    /// 崩溃后不影响已有键的解析（多出来的记录本身就是合法的账本条目）。
    fn sync_ownership_records(
        &mut self,
        injector: &mut PersistFaultInjector,
    ) -> GraphStoreResult<()> {
        if !self.ownership_enabled {
            // 非 ownership 句柄不写 marker、也不碰账本记录。这里静默返回而不是
            // 报错：`persist_index` 是所有后端共用的提交出口，普通扫描会走到
            // 这里，报错等于让正常扫描失败。
            return Ok(());
        }
        if !self.ownership_dirty {
            return Ok(());
        }
        let binding = self.require_ownership_binding()?.clone();

        // 提交前重新校验内存账本；不改变后续 marker 的写入顺序。
        OwnershipLedgerSnapshot::validate_files(&self.ownership_ledgers).map_err(|err| {
            GraphStoreError::WriteFailed {
                reason: format!("提交前来源账本校验失败：{err:#}"),
            }
        })?;

        // 1) 新增/更新的账本记录先落盘。图里已有的内容不再存一遍（见 `grafeo_ledger`）；
        //    没有改动的文件也要重算：别的文件增删定义，会改变共享节点归谁所有。
        let graph = GraphByOrigin::new(
            self.iter_nodes()?,
            self.seen_edges
                .iter()
                .filter_map(|edge| edge.origin_file.as_deref()),
        );
        let records: Vec<LedgerRecord> = self
            .ownership_ledgers
            .values()
            .map(|ledger| graph.compact(ledger, |edge| self.seen_edges.contains(edge)))
            .collect();
        drop(graph);
        for record in records {
            let origin_file = record.origin_file();
            let text = record
                .to_json()
                .map_err(|err| GraphStoreError::SerializeFailed {
                    reason: format!("序列化来源账本 {origin_file} 失败：{err}"),
                })?;
            injector.before(PersistWriteKind::OwnershipLedgerUpsert)?;
            let key = ownership_ledger_key(origin_file);
            // 改一个文件时，其余上千条记录的内容不变，重写只会撑大图库。
            if self.disk_state_value(&key)?.as_deref() != Some(text.as_str()) {
                self.put_state(&key, &text)?;
            }
        }

        // 2) 删除磁盘上已不再属于本快照的账本记录。判据是「当前磁盘有、快照里
        //    没有」。逐个按 key 删而不是先清空再重建：账本可能很大，清空重建会
        //    在崩溃时把全部账本一起丢掉，而这里最多留下几条已失效条目。
        let live_keys: Vec<String> = self
            .meta_nodes
            .keys()
            .filter(|key| key.starts_with(PREFIX_OWNERSHIP_LEDGER))
            .filter(|key| {
                let origin = key.trim_start_matches(PREFIX_OWNERSHIP_LEDGER);
                !self.ownership_ledgers.contains_key(origin)
            })
            .cloned()
            .collect();
        for key in live_keys {
            injector.before(PersistWriteKind::OwnershipLedgerDelete)?;
            self.delete_state(&key)?;
        }

        // 3) 最后写 marker：走「已存在则原地改值、不存在则新建」的幂等路径，
        //    顺序仍是 schema → ledger → binding schema → binding 值，
        //    与 `write_ownership_markers` 完全一致（两个写入点必须同序，
        //    否则两处崩溃窗口的形状会不一样，排错时要分别记两套事实）。
        injector.before(PersistWriteKind::OwnershipSchemaMarker)?;
        self.put_state(
            KEY_OWNERSHIP_SCHEMA_VERSION,
            &OWNERSHIP_SCHEMA_VERSION.to_string(),
        )?;
        injector.before(PersistWriteKind::OwnershipLedgerVersionMarker)?;
        self.put_state(
            KEY_OWNERSHIP_LEDGER_VERSION,
            &LEDGER_RECORD_VERSION.to_string(),
        )?;
        injector.before(PersistWriteKind::ProjectBindingSchemaMarker)?;
        self.put_state(
            KEY_PROJECT_BINDING_SCHEMA_VERSION,
            &PROJECT_BINDING_SCHEMA_VERSION.to_string(),
        )?;
        injector.before(PersistWriteKind::ProjectBindingMarker)?;
        self.put_state(KEY_PROJECT_BINDING, binding.as_str())?;

        self.ownership_dirty = false;
        Ok(())
    }

    /// 在只读会话里执行一条 GQL 查询，最多返回 `max_rows` 行（M59-3 C4）。
    ///
    /// 只读由两道闸保证，缺一不可：
    /// 1. **引擎闸**：`session_with_role(Role::ReadOnly)`。引擎在执行前检查计划，
    ///    带写算子（INSERT/SET/DELETE/REMOVE/MERGE 等）或 DDL（建索引、建图、
    ///    DROP）一律拒绝，图与索引不会被改动。runtime 打开 `.grafeo` 用的是
    ///    读写 `open()`（WAL 回放需要），所以不能指望文件级只读，只读必须落在会话上。
    /// 2. **形态闸**：`check_gql_read_only_shape` 拦截引擎视为「读」、但会越出图
    ///    本身的 `LOAD`（本地文件读取），并把起始关键字收窄到纯读语句。
    ///
    /// 查询超时沿用引擎默认（30 秒），超时报 `GQL_QUERY_TIMEOUT`。
    pub fn query_gql_read_only(&self, query: &str, max_rows: usize) -> Result<GqlRows, GqlError> {
        run_gql_read_only(&self.db, query, max_rows)
    }

    /// 去掉旧图库里的 `id` 属性索引再包装成 store。
    ///
    /// 引擎只把索引的定义落盘，内容要在每次打开后第一次用到时由全部节点重建；命令行一次
    /// 只执行一条查询，重建（约 0.1 秒）比不用索引、直接扫 `id` 列（1–2 毫秒）慢得多。
    /// 索引只影响怎么找，不影响找到什么，去掉它不改变任何查询的答案。
    fn attach_writable(db: GrafeoDB) -> GraphStoreResult<Self> {
        db.drop_property_index(PROP_ID)
            .map_err(write_failed("去掉 id 索引"))?;
        Ok(Self::attach(db))
    }

    fn attach(db: GrafeoDB) -> Self {
        Self {
            db,
            db_path: None,
            node_ids: HashMap::new(),
            seen_edges: EdgeSet::default(),
            meta_nodes: HashMap::new(),
            file_states: HashMap::new(),
            scanner_entries: HashMap::new(),
            checkpoint: None,
            project_binding: None,
            ownership_enabled: false,
            ownership_ledgers: BTreeMap::new(),
            ownership_dirty: false,
            dirty_nodes: HashSet::new(),
            removed_nodes: HashSet::new(),
        }
    }

    /// 从库里现有的节点和边重建 `node_ids`、`seen_edges` 与索引侧状态缓存。
    ///
    /// 前两样是进程内派生状态，重启后必须复原，否则重开的库会把已存在的边
    /// 当成新事实重复写入，也无法按字符串 id 定位节点。IndexState 记录同样
    /// 在这里还原成内存缓存——file states 是下一轮增量 diff 的唯一输入，
    /// 丢了它等于全库强制重建。
    fn rebuild_lookups(&mut self) -> GraphStoreResult<()> {
        let mut by_node_id: HashMap<NodeId, String> = HashMap::new();
        // IndexState 记录先只收裸 (key, value, NodeId)：iter_nodes 持有 db 的
        // 不可变借用，解码写不进自身字段——循环结束后统一还原进缓存。
        let mut state_records = Vec::new();
        for node in self.db.iter_nodes().map_err(read_failed)? {
            if node.has_label(LABEL_INDEX_STATE) {
                state_records.push((
                    read_text(|key| node.get_property(key).cloned(), PROP_STATE_KEY),
                    read_text(|key| node.get_property(key).cloned(), PROP_STATE_VALUE),
                    node.id,
                ));
                continue;
            }
            // 非本实现写入的标签不归本 store 解释（未来 projection 等形态）。
            if !node.has_label(LABEL_NODE) {
                continue;
            }
            let id =
                read_text(|key| node.get_property(key).cloned(), PROP_ID).ok_or_else(|| {
                    GraphStoreError::Corrupted {
                        reason: format!("grafeo 节点 {:?} 缺少 {PROP_ID} 属性", node.id),
                    }
                })?;
            // id 是应用侧唯一键：两个 LABEL_NODE 节点共用同一 id 意味着库被写坏，
            // 与 redb 主键唯一约束同口径判 Corrupted，不做静默 last-wins。
            if self.node_ids.insert(id.clone(), node.id).is_some() {
                return Err(GraphStoreError::Corrupted {
                    reason: format!("grafeo 库中存在重复节点 id：{id}"),
                });
            }
            by_node_id.insert(node.id, id);
        }
        let mut ledger_records = Vec::new();
        for (key, value, node_id) in state_records {
            self.load_state_record(key, value, node_id, &mut ledger_records)?;
        }

        let mut facts = EdgeSet::default();
        // 只有带账本的库才需要留下边的内容，用来拼回账本。
        let mut owned_edges = Vec::new();
        for edge in self.db.iter_edges().map_err(read_failed)? {
            let (Some(from), Some(to)) = (by_node_id.get(&edge.src), by_node_id.get(&edge.dst))
            else {
                return Err(GraphStoreError::Corrupted {
                    reason: format!("grafeo 边 {:?} 的端点不存在", edge.id),
                });
            };
            let restored = edge_from_props(from.clone(), to.clone(), &edge.edge_type, |key| {
                edge.get_property(key).cloned()
            })?;
            if !ledger_records.is_empty() {
                owned_edges.push(restored.clone());
            }
            facts.insert(restored);
        }
        self.seen_edges = facts;
        if !ledger_records.is_empty() {
            let ledgers =
                restore_ledgers(ledger_records, self.iter_nodes()?, owned_edges.into_iter())?;
            self.ownership_ledgers = ledgers;
        }
        Ok(())
    }

    /// 把一条 IndexState 记录的裸字段还原进侧状态缓存并登记定位表。
    ///
    /// 未知 key 按 Corrupted 报错而不是跳过：本文件只由本实现写入，出现
    /// 不认识的记录形态等于持久化数据超出当前 schema——静默跳过会让下一轮
    /// 扫描读到残缺的侧状态，表现为「文件怎么改都不脏」这种更难查的症状。
    fn load_state_record(
        &mut self,
        key: Option<String>,
        value: Option<String>,
        node_id: NodeId,
        ledger_records: &mut Vec<LedgerRecord>,
    ) -> GraphStoreResult<()> {
        let key = key.ok_or_else(|| GraphStoreError::Corrupted {
            reason: format!("索引状态节点 {node_id:?} 缺少 {PROP_STATE_KEY} 属性"),
        })?;
        let value = value.ok_or_else(|| GraphStoreError::Corrupted {
            reason: format!("索引状态记录 {key} 缺少 {PROP_STATE_VALUE} 属性"),
        })?;
        if let Some(path) = key.strip_prefix(PREFIX_FILE_STATE) {
            let state = serde_json::from_str::<FileState>(&value).map_err(|err| {
                GraphStoreError::DeserializeFailed {
                    reason: format!("还原 file_state {path} 失败：{err}"),
                }
            })?;
            self.file_states.insert(path.to_string(), state);
        } else if let Some(path) = key.strip_prefix(PREFIX_SCANNER_ENTRY) {
            self.scanner_entries
                .insert(path.to_string(), value.into_bytes());
        } else if key == KEY_DIFF_REFRESH_CHECKPOINT {
            self.checkpoint = Some(serde_json::from_str(&value).map_err(|err| {
                GraphStoreError::DeserializeFailed {
                    reason: format!("还原 diff-refresh checkpoint 失败：{err}"),
                }
            })?);
        } else if is_ownership_marker_key(&key) {
            // ownership marker（4 个单例）在打开时只登记定位、不解释内容：
            // 内容校验有唯一出口 `validate_ownership_markers`，那里按绑定逐条
            // 比版本号并给出 `GRAPH_OWNERSHIP_SCHEMA_STALE` /
            // `GRAPH_PROJECT_BINDING_*` 稳定错误。在这里再判一次会让错误码
            // 变成 `GRAPH_DB_CORRUPTED` 的形态，调用方（CLI/诊断）拿不到
            // 「重建库」这个可执行结论。
        } else if let Some(origin_file) = key.strip_prefix(PREFIX_OWNERSHIP_LEDGER) {
            // 账本记录按来源文件路径还原。这里做两件校验：JSON 能解出来、
            // 且 payload 里的 `origin_file` 与 key 的后缀一致（与 redb
            // `load_ownership_ledgers_from_path` 的同类断言同口径）。
            // 不一致意味着 key 与内容已经分叉，按损坏处理比「信 key 丢 payload」
            // 或「信 payload 丢 key」都诚实。
            ledger_records.push(read_ledger_record(origin_file, &value)?);
        } else {
            return Err(GraphStoreError::Corrupted {
                reason: format!("未知索引状态 key：{key}"),
            });
        }
        self.meta_nodes.insert(key, node_id);
        Ok(())
    }

    /// upsert 一条 IndexState 记录（按 key 定位，value 为 JSON 文本）
    fn put_state(&mut self, key: &str, value: &str) -> GraphStoreResult<()> {
        let session = self.db.session();
        if let Some(&existing) = self.meta_nodes.get(key) {
            session
                .set_node_property(existing, PROP_STATE_VALUE, Value::from(value))
                .map_err(|err| GraphStoreError::WriteFailed {
                    reason: format!("写索引状态 {key} 失败：{err}"),
                })?;
            return Ok(());
        }
        let created = session
            .create_node_with_props(
                &[LABEL_INDEX_STATE],
                [
                    (PROP_STATE_KEY, Value::from(key)),
                    (PROP_STATE_VALUE, Value::from(value)),
                ],
            )
            .map_err(|err| GraphStoreError::WriteFailed {
                reason: format!("建索引状态 {key} 失败：{err}"),
            })?;
        self.meta_nodes.insert(key.to_string(), created);
        Ok(())
    }

    /// 删除一条 IndexState 记录（不存在则视为幂等 no-op）
    fn delete_state(&mut self, key: &str) -> GraphStoreResult<()> {
        let Some(node) = self.meta_nodes.remove(key) else {
            return Ok(());
        };
        // meta 节点从不上边，不需要级联删邻边。
        self.db
            .session()
            .delete_node(node)
            .map_err(write_failed(format_args!("删索引状态 {key} ")))?;
        Ok(())
    }

    /// 全库 per-file scanner 诊断 entry（顺序不保证，调用方自行排序）。
    /// 与 `GraphDB::load_scanner_diagnostic_entries` 同出口。
    pub fn load_scanner_diagnostic_entries(&self) -> GraphStoreResult<Vec<(String, Vec<u8>)>> {
        Ok(self
            .scanner_entries
            .iter()
            .map(|(path, bytes)| (path.clone(), bytes.clone()))
            .collect())
    }

    /// 已落库的 diff-refresh checkpoint（无则 `None`），
    /// 与 `GraphDB::load_diff_refresh_checkpoint` 同出口。
    pub fn load_diff_refresh_checkpoint(&self) -> GraphStoreResult<Option<DiffRefreshCheckpoint>> {
        Ok(self.checkpoint.clone())
    }

    /// 按方向组装邻居视图。`outgoing` 为真表示出边（对端是 `to`）。
    fn neighbors_of(
        &self,
        node_id: &str,
        node: NodeId,
        outgoing: bool,
    ) -> GraphStoreResult<Vec<GraphEdgeView>> {
        let session = self.db.session();
        let pairs = if outgoing {
            session.get_neighbors_outgoing(node)
        } else {
            session.get_neighbors_incoming(node)
        }
        .map_err(read_failed)?;

        let mut views = Vec::with_capacity(pairs.len());
        for (other, edge_id) in pairs {
            // 端点与边必然可读：建边时校验过端点，删节点时连带删边。
            // 读不到说明不变量已被破坏，按 Corrupted 报错而不是静默跳过——
            // 静默跳过会把「图少了一条边」伪装成正常结果。
            let edge = session
                .get_edge(edge_id)
                .map_err(read_failed)?
                .ok_or_else(|| GraphStoreError::Corrupted {
                    reason: format!("邻接表引用了不存在的边 {edge_id:?}"),
                })?;
            let other_node = session
                .get_node(other)
                .map_err(read_failed)?
                .ok_or_else(|| GraphStoreError::Corrupted {
                    reason: format!("边 {edge_id:?} 的对端节点 {other:?} 不存在"),
                })?;
            let node_view = node_from_props(|key| other_node.get_property(key).cloned())?;
            let (from, to) = if outgoing {
                (node_id.to_string(), node_view.id.clone())
            } else {
                (node_view.id.clone(), node_id.to_string())
            };
            let edge_view = edge_from_props(from, to, &edge.edge_type, |key| {
                edge.get_property(key).cloned()
            })?;
            views.push(GraphEdgeView {
                node: node_view,
                edge: edge_view,
            });
        }
        // 排序契约（见 trait 文档）：redb hydrate 按 edge_storage_key 升序
        // 插边、petgraph 邻接取反 ⇒ 事实标准为该键降序，据此对齐而非依赖
        // EdgeId/邻接枚举序。
        // 键含 JSON 序列化，按键缓存排序，每条边只构造一次（高扇出节点热路径）。
        views.sort_by_cached_key(|view| {
            std::cmp::Reverse(crate::graph_store::edge_storage_key(&view.edge))
        });
        Ok(views)
    }
}

impl GraphReadStore for GrafeoGraphStore {
    fn get_node(&self, node_id: &str) -> GraphStoreResult<Option<Node>> {
        let Some(&node) = self.node_ids.get(node_id) else {
            return Ok(None);
        };
        let session = self.db.session();
        let Some(raw) = session.get_node(node).map_err(read_failed)? else {
            return Err(GraphStoreError::Corrupted {
                reason: format!("id 映射指向不存在的 grafeo 节点：{node_id}"),
            });
        };
        Ok(Some(node_from_props(|key| raw.get_property(key).cloned())?))
    }

    fn get_node_edges(&self, node_id: &str) -> GraphStoreResult<Option<GraphNeighbors>> {
        // 契约：`None` = 节点不存在，`Some(空邻居)` = 节点存在但孤立。
        let Some(&node) = self.node_ids.get(node_id) else {
            return Ok(None);
        };
        Ok(Some(GraphNeighbors {
            outgoing: self.neighbors_of(node_id, node, true)?,
            incoming: self.neighbors_of(node_id, node, false)?,
        }))
    }

    fn node_count(&self) -> GraphStoreResult<usize> {
        // `db.node_count()` 会把 IndexState meta 节点一起算进来；项目图口径
        // 以 id 映射表为准（与 `iter_nodes`/`rebuild_lookups` 的标签过滤一致）。
        Ok(self.node_ids.len())
    }

    fn edge_count(&self) -> GraphStoreResult<usize> {
        self.db.edge_count().map_err(read_failed)
    }

    fn iter_nodes(&self) -> GraphStoreResult<Box<dyn Iterator<Item = Node> + '_>> {
        // 先收集再返回：属性还原会失败（坏数据），而 Iterator<Item = Node>
        // 没有报错位置，惰性地 `filter_map(.ok())` 会静默少节点。
        // 返回类型本来就是 owned Node，collect 不额外增加克隆量级。
        let mut nodes = Vec::with_capacity(self.node_ids.len());
        for raw in self.db.iter_nodes().map_err(read_failed)? {
            if !raw.has_label(LABEL_NODE) {
                continue;
            }
            nodes.push(node_from_props(|key| raw.get_property(key).cloned())?);
        }
        // 排序契约（见 trait 文档）：redb hydrate 按 NODES_TABLE 键序
        //（= 节点 id 字典序）插点，id 字典序与之对齐。
        nodes.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(Box::new(nodes.into_iter()))
    }
}

impl GrafeoGraphStore {
    /// 用给定内容覆盖已有节点；与 `upsert_node` 不同，旧 meta 不参与合并。
    fn overwrite_node(&mut self, node: &Node) -> GraphStoreResult<()> {
        let existing = *self
            .node_ids
            .get(&node.id)
            .ok_or_else(|| GraphStoreError::NotFound {
                resource: format!("node {}", node.id),
            })?;
        self.set_node_content(existing, node, node.meta.as_ref())?;
        self.dirty_nodes.insert(node.id.clone());
        Ok(())
    }

    /// 写一个已有节点除 id 以外的全部属性。
    fn set_node_content(
        &self,
        existing: NodeId,
        node: &Node,
        meta: Option<&serde_json::Value>,
    ) -> GraphStoreResult<()> {
        let session = self.db.session();
        let updates = [
            (
                PROP_NODE_TYPE,
                Value::from(enum_name(&node.node_type)?.as_str()),
            ),
            (PROP_PATH, Value::from(node.path.as_str())),
            (PROP_NAME, Value::from(node.name.as_str())),
            (PROP_META, meta_to_text(meta)?),
            (PROP_ORIGIN_FILE, optional_text(node.origin_file.as_deref())),
        ];
        for (key, value) in updates {
            session
                .set_node_property(existing, key, value)
                .map_err(|err| GraphStoreError::WriteFailed {
                    reason: format!("写节点属性 {key} 失败：{err}"),
                })?;
        }
        Ok(())
    }

    /// 按完整事实删边。找不到对应的边说明去重表与库不一致，按损坏报错。
    fn remove_edges(&mut self, facts: &EdgeSet<Edge>) -> GraphStoreResult<()> {
        if facts.is_empty() {
            return Ok(());
        }
        let names: HashMap<NodeId, &str> = self
            .node_ids
            .iter()
            .map(|(id, node)| (*node, id.as_str()))
            .collect();
        let sources: HashSet<&str> = facts.iter().map(|edge| edge.from.as_str()).collect();
        let session = self.db.session();
        let mut removed = 0;
        for from in sources {
            let Some(&source) = self.node_ids.get(from) else {
                continue;
            };
            for (target, edge_id) in session
                .get_neighbors_outgoing(source)
                .map_err(read_failed)?
            {
                let edge = session.get_edge(edge_id).map_err(read_failed)?;
                let (Some(edge), Some(to)) = (edge, names.get(&target)) else {
                    return Err(GraphStoreError::Corrupted {
                        reason: format!("节点 {from} 的边 {edge_id:?} 不完整"),
                    });
                };
                let edge =
                    edge_from_props(from.to_string(), to.to_string(), &edge.edge_type, |key| {
                        edge.get_property(key).cloned()
                    })?;
                if facts.contains(&edge) {
                    session
                        .delete_edge(edge_id)
                        .map_err(write_failed(format_args!("删节点 {from} 的边")))?;
                    removed += 1;
                }
            }
        }
        if removed != facts.len() {
            return Err(GraphStoreError::Corrupted {
                reason: format!("要删除 {} 条边，库里只找到 {removed} 条", facts.len()),
            });
        }
        self.seen_edges.retain(|fact| !facts.contains(fact));
        Ok(())
    }

    /// 调用者已排除更新或同批同名节点。Grafeo 按输入顺序返回新 id。
    fn insert_nodes(&mut self, nodes: &[&Node]) -> GraphStoreResult<()> {
        if nodes.is_empty() {
            return Ok(());
        }
        let mut rows = Vec::with_capacity(nodes.len());
        for node in nodes {
            let properties = [
                (PROP_ID, Value::from(node.id.as_str())),
                (
                    PROP_NODE_TYPE,
                    Value::from(enum_name(&node.node_type)?.as_str()),
                ),
                (PROP_PATH, Value::from(node.path.as_str())),
                (PROP_NAME, Value::from(node.name.as_str())),
                (PROP_META, meta_to_text(node.meta.as_ref())?),
                (PROP_ORIGIN_FILE, optional_text(node.origin_file.as_deref())),
            ];
            rows.push(
                properties
                    .into_iter()
                    .map(|(key, v)| (key.into(), v))
                    .collect(),
            );
        }
        let created = self
            .db
            .session()
            .batch_create_nodes_with_props(LABEL_NODE, rows)
            .map_err(write_failed(format_args!(
                "从 {} 开始建 {} 个节点",
                nodes[0].id,
                nodes.len()
            )))?;
        if created.len() != nodes.len() {
            return Err(GraphStoreError::WriteFailed {
                reason: format!("建 {} 个节点，返回 {} 个编号", nodes.len(), created.len()),
            });
        }
        for (node, id) in nodes.iter().zip(created) {
            self.node_ids.insert(node.id.clone(), id);
            self.dirty_nodes.insert(node.id.clone());
            self.removed_nodes.remove(&node.id);
        }
        Ok(())
    }

    /// 先检查整批端点，属性、路径或来源不同的平行边各自保留。成功后才登记去重键。
    fn insert_edges(&mut self, edges: &[&Edge]) -> GraphStoreResult<()> {
        let mut batch = Vec::with_capacity(edges.len());
        let mut pending = EdgeSet::default();
        for &edge in edges {
            if self.seen_edges.contains(edge) || !pending.insert(edge) {
                continue;
            }
            let source = self.node_ids.get(&edge.from).copied().ok_or_else(|| {
                GraphStoreError::NotFound {
                    resource: format!("edge source node {}", edge.from),
                }
            })?;
            let target =
                self.node_ids
                    .get(&edge.to)
                    .copied()
                    .ok_or_else(|| GraphStoreError::NotFound {
                        resource: format!("edge target node {}", edge.to),
                    })?;
            batch.push(
                BatchEdge::new(source, target, enum_name(&edge.edge_type)?).with_properties([
                    (PROP_FIELD_PATH, optional_text(edge.field_path.as_deref())),
                    (PROP_META, meta_to_text(edge.meta.as_ref())?),
                    (PROP_ORIGIN_FILE, optional_text(edge.origin_file.as_deref())),
                ]),
            );
        }
        if batch.is_empty() {
            return Ok(());
        }
        let created = self
            .db
            .session()
            .batch_create_edges(batch)
            .map_err(write_failed(format_args!(
                "从 {} 开始建 {} 条边",
                edges[0].from,
                pending.len()
            )))?;
        if created.len() != pending.len() {
            return Err(GraphStoreError::WriteFailed {
                reason: format!("建 {} 条边，返回 {} 个编号", pending.len(), created.len()),
            });
        }
        self.seen_edges.extend(pending.into_iter().cloned());
        Ok(())
    }
}

impl GraphWriteStore for GrafeoGraphStore {
    fn upsert_node(&mut self, node: Node) -> GraphStoreResult<()> {
        if let Some(&existing) = self.node_ids.get(&node.id) {
            let session = self.db.session();
            // 共享的 meta 合并规则：无 meta 的写入不抹掉既有 meta，
            // 占位类型不降级已确认类型。与 memory/redb 调的是同一份函数。
            let previous = session
                .get_node(existing)
                .map_err(read_failed)?
                .ok_or_else(|| GraphStoreError::Corrupted {
                    reason: format!("id 映射指向不存在的 grafeo 节点：{}", node.id),
                })?;
            let merged = merge_upsert_meta(
                read_meta(|key| previous.get_property(key).cloned())?,
                node.meta.clone(),
            );
            self.set_node_content(existing, &node, merged.as_ref())?;
            self.dirty_nodes.insert(node.id.clone());
            self.removed_nodes.remove(&node.id);
            return Ok(());
        }

        self.insert_nodes(&[&node])
    }

    fn add_edge(&mut self, edge: Edge) -> GraphStoreResult<()> {
        self.insert_edges(&[&edge])
    }

    fn remove_nodes_by_ids(&mut self, node_ids: &[String]) -> GraphStoreResult<()> {
        let session = self.db.session();
        for id in node_ids {
            // 与 redb 同口径：即使 id 不在图里也进 removed 账（调用方只关心
            // 「本轮要求删除的集合」，不区分它先前是否存在）。
            self.removed_nodes.insert(id.clone());
            self.dirty_nodes.remove(id);
            let Some(node) = self.node_ids.remove(id) else {
                continue;
            };
            // 必须显式删邻边：grafeo 的 delete_node 不级联。
            let outgoing = session.get_neighbors_outgoing(node).map_err(read_failed)?;
            let incoming = session.get_neighbors_incoming(node).map_err(read_failed)?;
            for (_, edge_id) in outgoing.into_iter().chain(incoming) {
                session
                    .delete_edge(edge_id)
                    .map_err(write_failed(format_args!("删节点 {id} 的边")))?;
            }
            session
                .delete_node(node)
                .map_err(write_failed(format_args!("删节点 {id} ")))?;
        }

        // 去重键一起清：否则节点删后重建，原来那条边会被当重复丢弃，图里永久缺边。
        let removed: HashSet<&str> = node_ids.iter().map(String::as_str).collect();
        self.seen_edges.retain(|edge| {
            !removed.contains(edge.from.as_str()) && !removed.contains(edge.to.as_str())
        });
        Ok(())
    }

    /// 只写差异：大图里改一个页面，绝大多数节点和边原样不动。
    ///
    /// 先删后加：节点被删时引擎不级联删边，过期的边要在端点还在时先摘掉。
    fn replace_graph(
        &mut self,
        nodes: &[Cow<'_, Node>],
        edges: &[&Edge],
    ) -> GraphStoreResult<bool> {
        // 新库没有待撤回的内容，不为全部事实再建两张临时哈希表。
        if !self.seen_edges.is_empty() {
            let wanted_edges: EdgeSet<&Edge> = edges.iter().copied().collect();
            let stale_edges: EdgeSet<Edge> = self
                .seen_edges
                .iter()
                .filter(|edge| !wanted_edges.contains(edge))
                .cloned()
                .collect();
            drop(wanted_edges);
            self.remove_edges(&stale_edges)?;
        }
        if !self.node_ids.is_empty() {
            let wanted_ids: HashSet<&str> = nodes.iter().map(|node| node.id.as_str()).collect();
            let stale_ids: Vec<String> = self
                .node_ids
                .keys()
                .filter(|id| !wanted_ids.contains(id.as_str()))
                .cloned()
                .collect();
            if !stale_ids.is_empty() {
                self.remove_nodes_by_ids(&stale_ids)?;
            }
        }

        for group in nodes.chunks(INSERT_BATCH) {
            // 来源账本给出按 id 排序的唯一节点。其他调用者可能重复给出同一个 id，
            // 这时按原顺序逐个覆盖，不能让两份内容各占一个引擎节点。
            let ordered = group.windows(2).all(|pair| pair[0].id < pair[1].id);
            let mut new = Vec::new();
            for node in group {
                match self.get_node(&node.id)? {
                    None if ordered => new.push(node.as_ref()),
                    None => self.upsert_node(node.clone().into_owned())?,
                    Some(current) if current == **node => {}
                    Some(_) => self.overwrite_node(node)?,
                }
            }
            self.insert_nodes(&new)?;
        }
        let mut missing: Vec<&Edge> = edges
            .iter()
            .copied()
            .filter(|edge| !self.seen_edges.contains(*edge))
            .collect();
        crate::ownership::sort_edges(&mut missing);
        for group in missing.chunks(INSERT_BATCH) {
            self.insert_edges(group)?;
        }
        Ok(true)
    }

    fn node_type_of(&self, node_id: &str) -> GraphStoreResult<Option<NodeType>> {
        let Some(&node) = self.node_ids.get(node_id) else {
            return Ok(None);
        };
        // 只读 node_type 一个属性：不走 `get_node`，免得为一次类型查询解析整份 meta。
        let session = self.db.session();
        let Some(raw) = session.get_node(node).map_err(read_failed)? else {
            return Err(GraphStoreError::Corrupted {
                reason: format!("id 映射指向不存在的 grafeo 节点：{node_id}"),
            });
        };
        let name = read_text(|key: &str| raw.get_property(key).cloned(), PROP_NODE_TYPE)
            .ok_or_else(|| GraphStoreError::Corrupted {
                reason: format!("grafeo 节点 {node_id} 缺少 {PROP_NODE_TYPE} 属性"),
            })?;
        Ok(Some(enum_from_name(&name)?))
    }
}

impl GrafeoGraphStore {
    #[cfg(feature = "cli-local")]
    pub fn persist_index_with_fault(
        &mut self,
        commit: IndexCommit,
        fault: PersistWriteFault,
    ) -> GraphStoreResult<IndexReport> {
        let mut injector = PersistFaultInjector {
            fault: Some(fault),
            counts: HashMap::new(),
        };
        self.persist_index_internal(commit, &mut injector)
    }

    fn persist_index_internal(
        &mut self,
        commit: IndexCommit,
        injector: &mut PersistFaultInjector,
    ) -> GraphStoreResult<IndexReport> {
        let IndexCommit {
            file_states,
            dirty_nodes,
            deleted_nodes,
            checkpoint,
            // grafeo 直写不消费 M56 delta：edge-key 快照服务于 redb v2 shadow
            // 的 Stale/Current 翻转，本后端没有影子层；`wants_index_delta`
            // 返回 false 已保证扫描端不会收集它。
            delta: _,
            scanner_entries,
            scanner_deleted_paths,
        } = commit;

        let indexed = file_states.len();
        let dirty = dirty_nodes.len();
        let deleted = deleted_nodes.len();

        // 先写诊断 entry 再写 file_state：无事务，若中途崩溃，留下的是
        // “entry 已写、state 未写”——下轮重扫按 state 判脏会重解析并覆盖
        // entry，自愈；反过来会留下“state 在、entry 缺”的永久诊断空洞。
        for (path, bytes) in &scanner_entries {
            // entry 是本实现自己序列化的 JSON，非 UTF-8 意味着上游写坏了格式。
            let text = String::from_utf8(bytes.clone()).map_err(|err| {
                GraphStoreError::SerializeFailed {
                    reason: format!("scanner 诊断 entry {path} 不是有效 UTF-8：{err}"),
                }
            })?;
            injector.before(PersistWriteKind::ScannerEntryUpsert)?;
            self.put_state(&scanner_entry_key(path), &text)?;
            self.scanner_entries.insert(path.clone(), bytes.clone());
        }
        for path in &scanner_deleted_paths {
            injector.before(PersistWriteKind::ScannerEntryDelete)?;
            self.delete_state(&scanner_entry_key(path))?;
            self.scanner_entries.remove(path);
        }

        for (path, state) in &file_states {
            if self.file_states.get(path) != Some(state) {
                let text = serde_json::to_string(state).map_err(|err| {
                    GraphStoreError::SerializeFailed {
                        reason: format!("序列化 file_state {path} 失败：{err}"),
                    }
                })?;
                injector.before(PersistWriteKind::FileStateUpsert)?;
                self.put_state(&file_state_key(path), &text)?;
            }
        }
        let stale_states: Vec<String> = self
            .file_states
            .keys()
            .filter(|path| !file_states.contains_key(*path))
            .cloned()
            .collect();
        for path in stale_states {
            injector.before(PersistWriteKind::FileStateDelete)?;
            self.delete_state(&file_state_key(&path))?;
        }
        self.file_states = file_states;

        match &checkpoint {
            Some(checkpoint) => {
                let text = serde_json::to_string(checkpoint).map_err(|err| {
                    GraphStoreError::SerializeFailed {
                        reason: format!("序列化 diff-refresh checkpoint 失败：{err}"),
                    }
                })?;
                injector.before(PersistWriteKind::CheckpointUpsert)?;
                self.put_state(KEY_DIFF_REFRESH_CHECKPOINT, &text)?;
            }
            None => {
                injector.before(PersistWriteKind::CheckpointDelete)?;
                self.delete_state(KEY_DIFF_REFRESH_CHECKPOINT)?;
            }
        }
        self.checkpoint = checkpoint;

        // M59 S2 P2-1：账本与 marker 的落盘排在侧状态之后、清脏集合之前。
        // 排在侧状态之后的理由：账本是「这些文件贡献了哪些事实」的记录，
        // 事实本身（节点/边/file_states）先落到库里，账本才有指向的对象；
        // 万一账本写失败，留下的也只是「图新、账本旧」，下轮全量重放即可收敛。
        // 非 ownership 句柄在这里是 no-op，普通扫描不受影响。
        self.sync_ownership_records(injector)?;

        injector.before(PersistWriteKind::DirtyCleanup)?;
        self.dirty_nodes.clear();
        self.removed_nodes.clear();

        // 与 memory/redb 同一出口口径：store 层报节点账数，
        // 文件口径由报告出口层覆盖。
        Ok(IndexReport {
            indexed,
            unchanged: indexed.saturating_sub(dirty),
            dirty,
            deleted,
        })
    }
}

impl IndexStateStore for GrafeoGraphStore {
    /// file states 是增量 diff 的唯一输入，打开时已随 meta 节点复原成缓存，
    /// 这里直接返回克隆——与 redb 每次新开只读事务扫表的语义等价。
    fn load_file_states(&self) -> GraphStoreResult<HashMap<String, FileState>> {
        Ok(self.file_states.clone())
    }

    /// 提交语义与 redb `persist_commit` 同口径：file states 全量对账
    /// （新增/变化 upsert、缺席删除）、scanner entries 覆盖 + 按删除清单移除、
    /// checkpoint 覆盖或清除。
    ///
    /// 与 redb 的差异：这里不用引擎事务，逐条写就是提交本身——函数中途失败会
    /// 留下部分落库的侧状态。这与 redb 单事务的原子性不同，但各条记录
    /// 互相独立、幂等可重放，下轮提交自然会补齐（见类型文档的崩溃窗口说明）。
    ///
    /// ownership 句柄（`open_with_ownership`）在侧状态之后追加一段账本同步，
    /// 写入顺序与失败语义见 `sync_ownership_records`。
    fn persist_index(&mut self, commit: IndexCommit) -> GraphStoreResult<IndexReport> {
        self.persist_index_internal(commit, &mut PersistFaultInjector::default())
    }
}

/// M59 S2 P2-2：账本契约（`graph_store::OwnershipStore`）在 grafeo 上的实现。
///
/// 与 `GraphDB` 的同名实现共用一套语义：未启用 ownership 的句柄读到 `None`
/// 而不是空账本，`replace` 先校验快照再替换。差别只在承载方式——这边是
/// `origin_file:` 前缀的 `IndexState` 节点，redb 是 `OWNERSHIP_LEDGER_TABLE`。
impl crate::graph_store::OwnershipStore for GrafeoGraphStore {
    fn ownership_ledgers(&self) -> Option<&BTreeMap<String, FileContributionLedger>> {
        GrafeoGraphStore::ownership_ledgers(self)
    }

    fn replace_ownership_ledgers(
        &mut self,
        ledgers: BTreeMap<String, FileContributionLedger>,
    ) -> GraphStoreResult<()> {
        GrafeoGraphStore::replace_ownership_ledgers(self, ledgers)
    }
}

#[cfg(feature = "cli-local")]
impl crate::scanner::indexer::IndexScanStore for GrafeoGraphStore {
    fn load_scanner_diagnostic_entries(&self) -> GraphStoreResult<Vec<(String, Vec<u8>)>> {
        GrafeoGraphStore::load_scanner_diagnostic_entries(self)
    }

    fn pending_dirty_nodes(&self) -> Vec<String> {
        self.dirty_nodes.iter().cloned().collect()
    }

    fn pending_removed_nodes(&self) -> Vec<String> {
        self.removed_nodes.iter().cloned().collect()
    }

    /// grafeo 直写不消费 M56 delta（无 redb v2 shadow 层），返回 false 让扫描
    /// 端跳过两次 incident-edge 全邻接收集。
    fn wants_index_delta(&self) -> bool {
        false
    }
}

/// 把 serde 单元变体枚举转成稳定字符串。
///
/// 不手写 match：`NodeType` 6 个、`EdgeType` 22 个变体，抄一遍就多一处
/// 会和 serde 口径分叉的真相，新增边类型时还得记得改这里。
fn enum_name<T: serde::Serialize>(value: &T) -> GraphStoreResult<String> {
    match serde_json::to_value(value) {
        Ok(serde_json::Value::String(name)) => Ok(name),
        Ok(other) => Err(GraphStoreError::SerializeFailed {
            reason: format!("期望单元变体字符串，实际得到 {other}"),
        }),
        Err(err) => Err(GraphStoreError::SerializeFailed {
            reason: err.to_string(),
        }),
    }
}

/// 由稳定字符串还原 serde 单元变体枚举
fn enum_from_name<T: serde::de::DeserializeOwned>(name: &str) -> GraphStoreResult<T> {
    serde_json::from_value(serde_json::Value::String(name.to_string())).map_err(|err| {
        GraphStoreError::DeserializeFailed {
            reason: format!("无法还原枚举变体 {name}：{err}"),
        }
    })
}

/// `Option<&str>` → grafeo 属性值；`None` 写成 `Null` 而不是省略属性，
/// 这样 upsert 覆盖写回 `None` 时也是一次普通的属性赋值。
fn optional_text(value: Option<&str>) -> Value {
    match value {
        Some(text) => Value::from(text),
        None => Value::Null,
    }
}

/// meta JSON → 属性值（紧凑 JSON 文本）
fn meta_to_text(meta: Option<&serde_json::Value>) -> GraphStoreResult<Value> {
    match meta {
        Some(meta) => serde_json::to_string(meta)
            .map(|text| Value::from(text.as_str()))
            .map_err(|err| GraphStoreError::SerializeFailed {
                reason: format!("序列化 meta 失败：{err}"),
            }),
        None => Ok(Value::Null),
    }
}

/// 读字符串属性；`Null` 与缺失都视为 `None`
fn read_text(lookup: impl Fn(&str) -> Option<Value>, key: &str) -> Option<String> {
    lookup(key)
        .as_ref()
        .and_then(Value::as_str)
        .map(str::to_string)
}

/// 读 meta 属性并反序列化
fn read_meta(
    lookup: impl Fn(&str) -> Option<Value>,
) -> GraphStoreResult<Option<serde_json::Value>> {
    let Some(text) = read_text(lookup, PROP_META) else {
        return Ok(None);
    };
    serde_json::from_str(&text)
        .map(Some)
        .map_err(|err| GraphStoreError::DeserializeFailed {
            reason: format!("反序列化 meta 失败：{err}"),
        })
}

/// 由 grafeo 节点属性还原项目 `Node`。
///
/// 入参是属性读取闭包而不是 `&grafeo_core::graph::lpg::Node`：该类型没有
/// 被 `grafeo` 顶层 re-export，写进函数签名就得为此多引一个 `grafeo-core`
/// 直接依赖并自己对齐版本。值可以照用，只是不能命名。
fn node_from_props(lookup: impl Fn(&str) -> Option<Value>) -> GraphStoreResult<Node> {
    let id = read_text(&lookup, PROP_ID).ok_or_else(|| GraphStoreError::Corrupted {
        reason: format!("grafeo 节点缺少 {PROP_ID} 属性"),
    })?;
    let node_type_name =
        read_text(&lookup, PROP_NODE_TYPE).ok_or_else(|| GraphStoreError::Corrupted {
            reason: format!("grafeo 节点 {id} 缺少 {PROP_NODE_TYPE} 属性"),
        })?;
    // upsert_node 两条路径都必写 path/name——缺失同样是坏数据，与 id/node_type 同口径报 Corrupted，
    // 不能让损坏节点以空路径/空名字混进 adjacency 结果。
    let path = read_text(&lookup, PROP_PATH).ok_or_else(|| GraphStoreError::Corrupted {
        reason: format!("grafeo 节点 {id} 缺少 {PROP_PATH} 属性"),
    })?;
    let name = read_text(&lookup, PROP_NAME).ok_or_else(|| GraphStoreError::Corrupted {
        reason: format!("grafeo 节点 {id} 缺少 {PROP_NAME} 属性"),
    })?;
    Ok(Node {
        id,
        node_type: enum_from_name(&node_type_name)?,
        path,
        name,
        meta: read_meta(&lookup)?,
        origin_file: read_text(&lookup, PROP_ORIGIN_FILE),
    })
}

/// 由 grafeo 边类型与属性还原项目 `Edge`（端点字符串 id 由调用方给出）
fn edge_from_props(
    from: String,
    to: String,
    edge_type_name: &str,
    lookup: impl Fn(&str) -> Option<Value>,
) -> GraphStoreResult<Edge> {
    Ok(Edge {
        from,
        to,
        edge_type: enum_from_name(edge_type_name)?,
        field_path: read_text(&lookup, PROP_FIELD_PATH),
        meta: read_meta(&lookup)?,
        origin_file: read_text(&lookup, PROP_ORIGIN_FILE),
    })
}
