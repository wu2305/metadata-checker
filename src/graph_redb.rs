//! redb 持久化图数据库实现
//!
//! M40.1：从 graph.rs 拆出，只在 cli-local feature 下编译。
//! 包含 GraphDB struct、redb table 定义、lock file、open/load/persist/check。

use crate::graph::{Edge, EdgeType, FileState, Node};
use crate::graph_store::{
    GraphEdgeView, GraphNeighbors, GraphReadStore, GraphStoreError, GraphStoreResult,
    GraphWriteStore, IndexCommit, IndexReport, IndexStateStore,
};
use crate::output::schema::{
    AiOutput, Confidence, Evidence, Location, OutputKind, format_next_query,
};
use crate::ownership::{
    FileContributionLedger, OWNERSHIP_LEDGER_VERSION, OWNERSHIP_SCHEMA_VERSION,
    OwnershipLedgerSnapshot, PROJECT_BINDING_SCHEMA_VERSION, ProjectBinding,
};
use anyhow::{Context, Result};
use fs2::FileExt;
use petgraph::graph::{DiGraph, NodeIndex};
use petgraph::visit::EdgeRef;
use redb::{
    Database, ReadableDatabase, ReadableTable, ReadableTableMetadata, TableDefinition, TableHandle,
};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

/// 图数据库锁等待超时（毫秒），进程级可配置
static GRAPH_LOCK_TIMEOUT_MS: AtomicU64 = AtomicU64::new(3000);

/// 设置 graphdb 锁等待超时（毫秒）
pub fn set_graph_lock_timeout_ms(ms: u64) {
    GRAPH_LOCK_TIMEOUT_MS.store(ms, Ordering::Relaxed);
}

const NODES_TABLE: TableDefinition<&str, Vec<u8>> = TableDefinition::new("nodes");
const EDGES_TABLE: TableDefinition<&str, Vec<u8>> = TableDefinition::new("edges");
const FILE_STATES_TABLE: TableDefinition<&str, Vec<u8>> = TableDefinition::new("file_states");
const META_TABLE: TableDefinition<&str, Vec<u8>> = TableDefinition::new("meta");
/// 完整事实键版本；独立于 M59-2 的页面身份与归属版本。
const FACT_SCHEMA_VERSION_KEY: &str = "fact_schema_version";
const FACT_SCHEMA_VERSION: &[u8] = b"2";
/// M59-2 归属账本的独立 schema marker。
const BINDING_SCHEMA_VERSION_KEY: &str = "project_binding_schema_version";
const OWNERSHIP_SCHEMA_VERSION_KEY: &str = "ownership_schema_version";
const PROJECT_BINDING_KEY: &str = "project_binding";
const META_DIFF_REFRESH_CHECKPOINT_KEY: &str = "diff_refresh_checkpoint";
/// M58.3 PR1 refix（F2）：per-file scanner 诊断计数表。
///
/// key = 文件 logical_path，value = 该文件诊断计数的序列化 bytes。
/// 按文件存储而非单行聚合：增量扫描只重算脏文件，单行聚合无法正确
/// 淘汰已修复/已删除文件的计数。store 层只存取原始 bytes，
/// 序列化/合并归 `scanner::indexer`。
const SCANNER_DIAGNOSTICS_TABLE: TableDefinition<&str, Vec<u8>> =
    TableDefinition::new("scanner_diagnostics");
/// 来源账本：key 为 origin_file，value 为 FileContributionLedger JSON。
const OWNERSHIP_LEDGER_TABLE: TableDefinition<&str, Vec<u8>> =
    TableDefinition::new("ownership_ledger");
const OWNERSHIP_LEDGER_VERSION_KEY: &str = "ownership_ledger_version";

/// 所有持久化事实读取入口共用版本门槛，不能从 shadow 绕过。
pub(crate) fn validate_fact_schema(transaction: &redb::ReadTransaction) -> Result<()> {
    let version = transaction.open_table(META_TABLE).ok().and_then(|table| {
        table
            .get(FACT_SCHEMA_VERSION_KEY)
            .ok()
            .flatten()
            .map(|value| value.value())
    });
    anyhow::ensure!(
        version.as_deref() == Some(FACT_SCHEMA_VERSION),
        "GRAPH_SCHEMA_STALE: rebuild from source into a new --graph-db-path; old facts lack complete evidence"
    );
    Ok(())
}

/// 读取项目准备状态，缺表只视为尚未初始化，读取故障不得静默放行。
pub(crate) fn validate_project_access(
    transaction: &redb::ReadTransaction,
    binding: Option<&ProjectBinding>,
) -> Result<()> {
    let meta = match transaction.open_table(META_TABLE) {
        Ok(table) => table,
        Err(redb::TableError::TableDoesNotExist(_)) => {
            return validate_project_markers(None, None, None, None, binding);
        }
        Err(error) => return Err(error.into()),
    };
    validate_project_markers(
        meta.get(BINDING_SCHEMA_VERSION_KEY)?
            .map(|v| v.value())
            .as_deref(),
        meta.get(PROJECT_BINDING_KEY)?.map(|v| v.value()).as_deref(),
        meta.get(OWNERSHIP_SCHEMA_VERSION_KEY)?
            .map(|v| v.value())
            .as_deref(),
        meta.get(OWNERSHIP_LEDGER_VERSION_KEY)?
            .map(|v| v.value())
            .as_deref(),
        binding,
    )
}

/// 所有入口共享状态矩阵；旧实验 ownership marker 没有可证明的账本，必须拒载。
fn validate_project_markers(
    version: Option<&[u8]>,
    project: Option<&[u8]>,
    ownership: Option<&[u8]>,
    ledger_version: Option<&[u8]>,
    binding: Option<&ProjectBinding>,
) -> Result<()> {
    if let Some(ownership) = ownership {
        anyhow::ensure!(
            ownership == OWNERSHIP_SCHEMA_VERSION.to_string().as_bytes(),
            "GRAPH_OWNERSHIP_SCHEMA_STALE: unsupported ownership schema; rebuild from source into a new graph path"
        );
        // 完整且当前的 ownership 库只缺绑定入口时不需要重建，改报 REQUIRED；
        // 伴随 marker 残缺（无绑定 schema 版本或无账本版本）仍按 STALE 拒载。
        let ownership_complete = version
            == Some(PROJECT_BINDING_SCHEMA_VERSION.to_string().as_bytes())
            && ledger_version == Some(OWNERSHIP_LEDGER_VERSION.to_string().as_bytes());
        if binding.is_none() && !ownership_complete {
            anyhow::bail!(
                "GRAPH_OWNERSHIP_SCHEMA_STALE: incomplete ownership markers; rebuild from source into a new graph path"
            );
        }
        anyhow::ensure!(
            binding.is_some(),
            "GRAPH_PROJECT_BINDING_REQUIRED: use a project-bound entry point to access an ownership database"
        );
    }
    if let Some(version) = version {
        anyhow::ensure!(
            version == PROJECT_BINDING_SCHEMA_VERSION.to_string().as_bytes(),
            "GRAPH_OWNERSHIP_SCHEMA_STALE: incompatible project binding schema"
        );
    }
    match (version, project, binding, ownership) {
        (None, None, None, None) => Ok(()),
        (Some(_), Some(project), Some(binding), None) => {
            anyhow::ensure!(
                project == binding.as_str().as_bytes(),
                "GRAPH_PROJECT_BINDING_MISMATCH: open with the original project binding"
            );
            Ok(())
        }
        (Some(_), Some(_), None, None) => {
            anyhow::bail!("GRAPH_PROJECT_BINDING_REQUIRED: use a project-bound entry point")
        }
        (Some(_), Some(project), Some(binding), Some(ownership)) => {
            anyhow::ensure!(
                project == binding.as_str().as_bytes(),
                "GRAPH_PROJECT_BINDING_MISMATCH: open with the original project binding"
            );
            anyhow::ensure!(
                ownership == OWNERSHIP_SCHEMA_VERSION.to_string().as_bytes(),
                "GRAPH_OWNERSHIP_SCHEMA_STALE: unsupported ownership schema"
            );
            Ok(())
        }
        _ => anyhow::bail!("GRAPH_OWNERSHIP_SCHEMA_STALE: incomplete project binding markers"),
    }
}

// M56：edge 在 EDGES_TABLE 的存储键（存储格式契约），实现已上移到
// ungated 的 graph_store（grafeo/memory 的邻接排序契约共用）；此处 re-export
// 保持既有 `graph_redb::edge_storage_key` 调用面不变。
pub use crate::graph_store::edge_storage_key;

/// M58.3 复核返修：在给定 write transaction 内按文件覆盖/删除 scanner 诊断
/// 计数 entry（`persist_internal` 专用，保证诊断与图/checkpoint 同生共死）。
///
/// `entries` 为脏文件的 `(logical_path, 序列化计数 bytes)`，覆盖同 key 旧值
/// （计数为零的修复文件也携带 entry 以覆盖旧值）；`deleted` 为已删除文件的
/// logical_path，移除其 entry。计数结构的序列化由调用方
/// （`scanner::indexer`）负责，本层不感知格式。
fn write_scanner_diagnostic_entries(
    write_txn: &redb::WriteTransaction,
    entries: &[(String, Vec<u8>)],
    deleted: &[String],
) -> Result<()> {
    let mut table = write_txn.open_table(SCANNER_DIAGNOSTICS_TABLE)?;
    for path in deleted {
        table.remove(path.as_str())?;
    }
    for (path, bytes) in entries {
        table.insert(path.as_str(), bytes)?;
    }
    Ok(())
}

/// M56 P1：Stale 累计重建阈值（受影响节点 keys 数）。
///
/// 真图测量（release、77,077 节点）：v1 hydrate 1604ms / v2 hydrate 1408ms
/// （每轮差 196ms），v2 全量重建 8575ms —— 每轮重建（A/C）要 ~44 轮小 delta
/// 才回本，不划算；取 1024 节点 keys 作为阈值，超过时本轮同事务重建 v2。
const V2_STALE_REBUILD_THRESHOLD_NODES: u64 = 1024;

/// 进程间文件锁（用于串行化 graphdb 访问）
///
/// redb 同一文件不支持多进程并发打开，因此通过辅助锁文件实现串行。
fn acquire_graph_lock(db_path: &Path) -> Result<std::fs::File> {
    let lock_path = db_path.with_extension("graphdb.lock");
    let timeout_ms = GRAPH_LOCK_TIMEOUT_MS.load(Ordering::Relaxed);
    let interval_ms = 100u64;
    let max_attempts = timeout_ms.div_ceil(interval_ms).max(1);
    let lock_file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .open(&lock_path)
        .with_context(|| format!("无法打开 graphdb 锁文件 {}", lock_path.display()))?;

    for attempt in 0..max_attempts {
        match lock_file.try_lock_exclusive() {
            Ok(()) => return Ok(lock_file),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                if attempt + 1 < max_attempts {
                    std::thread::sleep(std::time::Duration::from_millis(interval_ms));
                }
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("无法锁定 graphdb 锁文件 {}", lock_path.display()));
            }
        }
    }
    anyhow::bail!(
        "Cannot acquire graphdb lock after {}ms: {:?}",
        timeout_ms,
        lock_path
    )
}

/// GraphDB 锁守卫，Drop 时释放与 GraphDB 相同的锁文件
pub(crate) struct GraphDbLockGuard {
    lock_file: Option<std::fs::File>,
}

impl Drop for GraphDbLockGuard {
    fn drop(&mut self) {
        if let Some(lock_file) = self.lock_file.take() {
            let _ = lock_file.unlock();
        }
    }
}

/// 获取 GraphDB 共享锁语义，供同一 graphdb 文件的附加持久化表复用
pub(crate) fn acquire_graph_db_lock(db_path: &Path) -> Result<GraphDbLockGuard> {
    let lock_file = acquire_graph_lock(db_path)?;
    Ok(GraphDbLockGuard {
        lock_file: Some(lock_file),
    })
}

/// 图数据库（内存图 + redb 持久化）
pub struct GraphDB {
    pub graph: DiGraph<Node, Edge>,
    pub node_indices: HashMap<String, NodeIndex>,
    pub db_path: String,
    /// 打开时核验的绑定；提交前必须与磁盘再次匹配。
    project_binding: Option<ProjectBinding>,
    /// 是否已启用真实来源账本。
    ownership_enabled: bool,
    /// 当前句柄持有的来源账本，提交时与图和文件状态一起落盘。
    ownership_ledgers: std::collections::BTreeMap<String, FileContributionLedger>,
    /// 本轮账本是否发生变化，需要与图状态一同提交。
    ownership_dirty: bool,
    is_dirty: bool,
    seen_edges: HashSet<crate::graph_store::EdgeFactKey>,
    dirty_nodes: HashSet<String>,
    removed_nodes: HashSet<String>,
    topology_dirty: bool,
    /// v2 hydrate 失败时的诊断信息（fallback 到 v1 后仍可正常使用，
    /// 调用方可读取此字段决定是否上报 diagnostic）。
    v2_hydrate_warning: Option<String>,
    /// hydrate 阶段的结构化诊断统计（PR1 引入，供 runtime 统一信封透出）
    hydrate_diagnostics: crate::diagnostics::HydrateDiagnostics,
}

type NodeEdgePair<'a> = (&'a Node, &'a Edge);

impl GraphDB {
    /// 打开或创建图数据库
    pub fn open(db_path: &Path) -> Result<Self> {
        let _lock = acquire_graph_db_lock(db_path)?;
        Self::validate_project_path(db_path, None)?;
        Self::open_inner(db_path, None)
    }

    /// 打开仅完成项目绑定准备的库；该状态不宣称来源账本已启用。
    pub fn open_for_project(db_path: &Path, binding: &ProjectBinding) -> Result<Self> {
        let _lock = acquire_graph_db_lock(db_path)?;
        Self::ensure_redb_tables(db_path)?;
        Self::ensure_project_binding(db_path, binding)?;
        let mut graph = Self::open_inner(db_path, Some(binding))?;
        graph.project_binding = Some(binding.clone());
        Ok(graph)
    }

    /// 打开已启用来源账本的项目库。
    pub fn open_with_ownership(db_path: &Path, binding: &ProjectBinding) -> Result<Self> {
        let _lock = acquire_graph_db_lock(db_path)?;
        Self::ensure_redb_tables(db_path)?;
        Self::ensure_or_initialize_ownership(db_path, binding)?;
        let mut graph = Self::open_inner(db_path, Some(binding))?;
        graph.project_binding = Some(binding.clone());
        graph.ownership_enabled = true;
        graph.ownership_ledgers = Self::load_ownership_ledgers_from_path(db_path, binding)?;
        Ok(graph)
    }

    /// 只读访问绑定库，不初始化或修补任何 marker。
    pub fn open_readonly_for_project(db_path: &Path, binding: &ProjectBinding) -> Result<Self> {
        let _lock = acquire_graph_db_lock(db_path)?;
        Self::validate_prepared_project_path(db_path, binding)?;
        let mut graph = Self::open_readonly_inner(db_path)?;
        graph.project_binding = Some(binding.clone());
        Ok(graph)
    }

    /// 只读访问已启用来源账本的项目库。
    pub fn open_readonly_with_ownership(db_path: &Path, binding: &ProjectBinding) -> Result<Self> {
        let _lock = acquire_graph_db_lock(db_path)?;
        Self::validate_ownership_path(db_path, binding)?;
        let mut graph = Self::open_readonly_inner(db_path)?;
        graph.project_binding = Some(binding.clone());
        graph.ownership_enabled = true;
        graph.ownership_ledgers = Self::load_ownership_ledgers_from_path(db_path, binding)?;
        Ok(graph)
    }

    /// 文件不存在时允许后续新建；存在时严格校验项目状态。
    fn validate_project_path(db_path: &Path, binding: Option<&ProjectBinding>) -> Result<()> {
        if db_path.exists() {
            let db = Database::open(db_path)?;
            validate_project_access(&db.begin_read()?, binding)?;
        }
        Ok(())
    }

    fn validate_prepared_project_path(db_path: &Path, binding: &ProjectBinding) -> Result<()> {
        if db_path.exists() {
            let db = Database::open(db_path)?;
            let transaction = db.begin_read()?;
            let meta = transaction.open_table(META_TABLE)?;
            let ownership = meta
                .get(OWNERSHIP_SCHEMA_VERSION_KEY)?
                .map(|value| value.value());
            anyhow::ensure!(
                ownership.is_none(),
                "GRAPH_OWNERSHIP_SCHEMA_STALE: ownership database requires the ownership-bound readonly entry point"
            );
            validate_project_access(&transaction, Some(binding))?;
        }
        Ok(())
    }

    /// 首次真实 ownership 构建只允许空库初始化；已有图必须来自完整源重建。
    fn ensure_or_initialize_ownership(db_path: &Path, binding: &ProjectBinding) -> Result<()> {
        if !db_path.exists() {
            return Ok(());
        }
        let db = Database::open(db_path)?;
        let read_txn = db.begin_read()?;
        let meta_table = match read_txn.open_table(META_TABLE) {
            Ok(t) => Some(t),
            Err(redb::TableError::TableDoesNotExist(_)) => None,
            Err(err) => return Err(err.into()),
        };

        let ownership_marker = meta_table
            .as_ref()
            .and_then(|m| m.get(OWNERSHIP_SCHEMA_VERSION_KEY).ok().flatten())
            .map(|v| v.value());
        let ledger_marker = meta_table
            .as_ref()
            .and_then(|m| m.get(OWNERSHIP_LEDGER_VERSION_KEY).ok().flatten())
            .map(|v| v.value());
        let binding_version_marker = meta_table
            .as_ref()
            .and_then(|m| m.get(BINDING_SCHEMA_VERSION_KEY).ok().flatten())
            .map(|v| v.value());
        let project_binding_marker = meta_table
            .as_ref()
            .and_then(|m| m.get(PROJECT_BINDING_KEY).ok().flatten())
            .map(|v| v.value());

        let has_any_marker = ownership_marker.is_some()
            || ledger_marker.is_some()
            || binding_version_marker.is_some()
            || project_binding_marker.is_some();

        if !has_any_marker {
            let populated = match read_txn.open_table(NODES_TABLE) {
                Ok(t) => !t.is_empty()?,
                Err(_) => false,
            } || match read_txn.open_table(EDGES_TABLE) {
                Ok(t) => !t.is_empty()?,
                Err(_) => false,
            } || match read_txn.open_table(FILE_STATES_TABLE) {
                Ok(t) => !t.is_empty()?,
                Err(_) => false,
            } || match read_txn.open_table(SCANNER_DIAGNOSTICS_TABLE) {
                Ok(t) => !t.is_empty()?,
                Err(_) => false,
            } || match read_txn.open_table(OWNERSHIP_LEDGER_TABLE) {
                Ok(t) => !t.is_empty()?,
                Err(_) => false,
            } || meta_table.as_ref().map_or(Ok(false), |m| {
                m.get(META_DIFF_REFRESH_CHECKPOINT_KEY).map(|v| v.is_some())
            })? || read_txn
                .list_tables()?
                .any(|table| table.name().starts_with("v2_"));

            anyhow::ensure!(
                !populated,
                "GRAPH_OWNERSHIP_SCHEMA_STALE: existing graph has no source ledger; rebuild from source into a new graph path"
            );

            drop(meta_table);
            drop(read_txn);
            let write_txn = db.begin_write()?;
            {
                let mut meta = write_txn.open_table(META_TABLE)?;
                meta.insert(
                    OWNERSHIP_SCHEMA_VERSION_KEY,
                    OWNERSHIP_SCHEMA_VERSION.to_string().into_bytes(),
                )?;
                meta.insert(
                    OWNERSHIP_LEDGER_VERSION_KEY,
                    OWNERSHIP_LEDGER_VERSION.to_string().into_bytes(),
                )?;
                meta.insert(PROJECT_BINDING_KEY, binding.as_str().as_bytes().to_vec())?;
                meta.insert(
                    BINDING_SCHEMA_VERSION_KEY,
                    PROJECT_BINDING_SCHEMA_VERSION.to_string().into_bytes(),
                )?;
                let _ = write_txn.open_table(OWNERSHIP_LEDGER_TABLE)?;
            }
            write_txn.commit()?;
            return Ok(());
        }

        // 存在 marker 时，绝不补写覆盖，只做严格只读检查
        if let Some(ref ownership) = ownership_marker {
            anyhow::ensure!(
                ownership.as_slice() == OWNERSHIP_SCHEMA_VERSION.to_string().as_bytes(),
                "GRAPH_OWNERSHIP_SCHEMA_STALE: unsupported ownership schema; rebuild from source into a new graph path"
            );
        }
        if let Some(ref ledger) = ledger_marker {
            anyhow::ensure!(
                ledger.as_slice() == OWNERSHIP_LEDGER_VERSION.to_string().as_bytes(),
                "GRAPH_OWNERSHIP_SCHEMA_STALE: ownership ledger payload version is missing or incompatible"
            );
        }
        if let Some(ref version) = binding_version_marker {
            anyhow::ensure!(
                version.as_slice() == PROJECT_BINDING_SCHEMA_VERSION.to_string().as_bytes(),
                "GRAPH_OWNERSHIP_SCHEMA_STALE: incompatible project binding schema"
            );
        }

        anyhow::ensure!(
            ownership_marker.is_some()
                && ledger_marker.is_some()
                && binding_version_marker.is_some()
                && project_binding_marker.is_some(),
            "GRAPH_OWNERSHIP_SCHEMA_STALE: incomplete ownership markers; rebuild from source into a new graph path"
        );

        anyhow::ensure!(
            project_binding_marker.as_deref() == Some(binding.as_str().as_bytes()),
            "GRAPH_PROJECT_BINDING_MISMATCH: open with the original project binding"
        );

        let ledger_table = match read_txn.open_table(OWNERSHIP_LEDGER_TABLE) {
            Ok(t) => t,
            Err(_) => {
                anyhow::bail!("GRAPH_OWNERSHIP_SCHEMA_STALE: ownership ledger table is missing");
            }
        };
        if ledger_table.is_empty()? {
            let nodes_empty = match read_txn.open_table(NODES_TABLE) {
                Ok(t) => t.is_empty()?,
                Err(_) => true,
            };
            let edges_empty = match read_txn.open_table(EDGES_TABLE) {
                Ok(t) => t.is_empty()?,
                Err(_) => true,
            };
            let states_empty = match read_txn.open_table(FILE_STATES_TABLE) {
                Ok(t) => t.is_empty()?,
                Err(_) => true,
            };
            anyhow::ensure!(
                nodes_empty && edges_empty && states_empty,
                "GRAPH_OWNERSHIP_SCHEMA_STALE: non-empty graph has no source ledger; rebuild from source into a new graph path"
            );
        }

        Ok(())
    }

    fn validate_ownership_path(db_path: &Path, binding: &ProjectBinding) -> Result<()> {
        if !db_path.exists() {
            anyhow::bail!(
                "GRAPH_OWNERSHIP_SCHEMA_STALE: ownership database does not exist; rebuild from source"
            )
        }
        let db = Database::open(db_path)?;
        let read_txn = db.begin_read()?;
        validate_fact_schema(&read_txn)?;
        Self::validate_ownership_markers(&read_txn, binding)
    }

    fn validate_ownership_markers(
        transaction: &redb::ReadTransaction,
        binding: &ProjectBinding,
    ) -> Result<()> {
        let meta = transaction.open_table(META_TABLE)?;
        anyhow::ensure!(
            meta.get(OWNERSHIP_SCHEMA_VERSION_KEY)?
                .map(|value| value.value())
                .as_deref()
                == Some(OWNERSHIP_SCHEMA_VERSION.to_string().as_bytes()),
            "GRAPH_OWNERSHIP_SCHEMA_STALE: ownership schema marker is missing or incompatible"
        );
        anyhow::ensure!(
            meta.get(PROJECT_BINDING_KEY)?
                .map(|value| value.value())
                .as_deref()
                == Some(binding.as_str().as_bytes()),
            "GRAPH_PROJECT_BINDING_MISMATCH: open with the original project binding"
        );
        anyhow::ensure!(
            meta.get(OWNERSHIP_LEDGER_VERSION_KEY)?
                .map(|value| value.value())
                .as_deref()
                == Some(OWNERSHIP_LEDGER_VERSION.to_string().as_bytes()),
            "GRAPH_OWNERSHIP_SCHEMA_STALE: ownership ledger payload version is missing or incompatible"
        );
        anyhow::ensure!(
            meta.get(BINDING_SCHEMA_VERSION_KEY)?
                .map(|value| value.value())
                .as_deref()
                == Some(PROJECT_BINDING_SCHEMA_VERSION.to_string().as_bytes()),
            "GRAPH_OWNERSHIP_SCHEMA_STALE: incompatible project binding schema"
        );
        Ok(())
    }

    fn load_ownership_ledgers_from_path(
        db_path: &Path,
        binding: &ProjectBinding,
    ) -> Result<std::collections::BTreeMap<String, FileContributionLedger>> {
        let db = Database::open(db_path)?;
        let read_txn = db.begin_read()?;
        Self::validate_ownership_markers(&read_txn, binding)?;
        let table = read_txn.open_table(OWNERSHIP_LEDGER_TABLE)?;
        let mut ledgers = std::collections::BTreeMap::new();
        for item in table.iter()? {
            let (key, value) = item?;
            let ledger: FileContributionLedger = serde_json::from_slice(value.value().as_slice())
                .with_context(|| {
                format!("Failed to deserialize ownership ledger {}", key.value())
            })?;
            anyhow::ensure!(
                ledger.origin_file == key.value(),
                "GRAPH_OWNERSHIP_SCHEMA_STALE: ledger key does not match origin_file"
            );
            ledgers.insert(key.value().to_string(), ledger);
        }
        Ok(ledgers)
    }

    /// 仅两个准备键都缺失且库为空时初始化，残缺状态绝不补写。
    fn ensure_project_binding(db_path: &Path, binding: &ProjectBinding) -> Result<()> {
        let db = Database::open(db_path)?;
        let read_txn = db.begin_read()?;
        let meta_table = match read_txn.open_table(META_TABLE) {
            Ok(t) => Some(t),
            Err(redb::TableError::TableDoesNotExist(_)) => None,
            Err(err) => return Err(err.into()),
        };

        let version = meta_table
            .as_ref()
            .and_then(|m| m.get(BINDING_SCHEMA_VERSION_KEY).ok().flatten())
            .map(|value| value.value());
        let project = meta_table
            .as_ref()
            .and_then(|m| m.get(PROJECT_BINDING_KEY).ok().flatten())
            .map(|value| value.value());
        let ownership = meta_table
            .as_ref()
            .and_then(|m| m.get(OWNERSHIP_SCHEMA_VERSION_KEY).ok().flatten())
            .map(|value| value.value());
        let ledger = meta_table
            .as_ref()
            .and_then(|m| m.get(OWNERSHIP_LEDGER_VERSION_KEY).ok().flatten())
            .map(|value| value.value());

        if version.is_none() && project.is_none() && ownership.is_none() && ledger.is_none() {
            let populated = match read_txn.open_table(NODES_TABLE) {
                Ok(t) => !t.is_empty()?,
                Err(_) => false,
            } || match read_txn.open_table(EDGES_TABLE) {
                Ok(t) => !t.is_empty()?,
                Err(_) => false,
            } || match read_txn.open_table(FILE_STATES_TABLE) {
                Ok(t) => !t.is_empty()?,
                Err(_) => false,
            } || match read_txn.open_table(SCANNER_DIAGNOSTICS_TABLE) {
                Ok(t) => !t.is_empty()?,
                Err(_) => false,
            } || meta_table.as_ref().map_or(Ok(false), |m| {
                m.get(META_DIFF_REFRESH_CHECKPOINT_KEY).map(|v| v.is_some())
            })? || read_txn
                .list_tables()?
                .any(|table| table.name().starts_with("v2_"));

            anyhow::ensure!(
                !populated,
                "GRAPH_OWNERSHIP_SCHEMA_STALE: rebuild from source into a new --graph-db-path"
            );

            drop(meta_table);
            drop(read_txn);
            let write_txn = db.begin_write()?;
            {
                let mut meta = write_txn.open_table(META_TABLE)?;
                meta.insert(
                    BINDING_SCHEMA_VERSION_KEY,
                    PROJECT_BINDING_SCHEMA_VERSION.to_string().into_bytes(),
                )?;
                meta.insert(PROJECT_BINDING_KEY, binding.as_str().as_bytes().to_vec())?;
            }
            write_txn.commit()?;
            return Ok(());
        }

        anyhow::ensure!(
            ownership.is_none() && ledger.is_none(),
            "GRAPH_OWNERSHIP_SCHEMA_STALE: ownership database requires the ownership-bound entry point"
        );
        validate_project_markers(
            version.as_deref(),
            project.as_deref(),
            ownership.as_deref(),
            ledger.as_deref(),
            Some(binding),
        )?;
        Ok(())
    }

    /// 从已构建的内存图创建 GraphDB，供 v2 hydrate 与 shadow compare 使用。
    pub(crate) fn from_memory_graph(
        graph: DiGraph<Node, Edge>,
        node_indices: HashMap<String, NodeIndex>,
        db_path: String,
    ) -> Self {
        let mut seen_edges = HashSet::new();
        for edge_ref in graph.edge_references() {
            let edge = edge_ref.weight();
            seen_edges.insert(crate::graph_store::edge_dedup_key(&edge));
        }
        Self {
            graph,
            node_indices,
            db_path,
            project_binding: None,
            ownership_enabled: false,
            ownership_ledgers: std::collections::BTreeMap::new(),
            ownership_dirty: false,
            is_dirty: false,
            seen_edges,
            dirty_nodes: HashSet::new(),
            removed_nodes: HashSet::new(),
            topology_dirty: false,
            v2_hydrate_warning: None,
            hydrate_diagnostics: crate::diagnostics::HydrateDiagnostics::default(),
        }
    }

    fn open_inner(db_path: &Path, binding: Option<&ProjectBinding>) -> Result<Self> {
        Self::ensure_redb_tables(db_path)?;

        // M56：先查 v2 shadow 状态。Stale 时跳过 v2，从增量更新后的 v1 hydrate，
        // 且不跑 read_v2_layout 全量探针（Stale 路径用不到探针结果，大读白费，
        // 也不应新发 v2_layout 诊断）。
        if crate::graph_redb_v2::read_v2_shadow_state(db_path)?
            == crate::graph_redb_v2::V2ShadowState::Stale
        {
            return Self::open_inner_v1(db_path);
        }

        let mut pending_hydrate_diagnostics = crate::diagnostics::HydrateDiagnostics::default();

        // 检测 v2 layout 可读性（Current 或旧库无记录时）：
        // - Err（打开/解析/校验失败）：计为一次 V2_LAYOUT_UNREADABLE；
        // - Ok(None)：仅当 v2 shadow 元数据确实存在（schema 版本不匹配或
        //   fingerprint 不匹配）才计 unreadable；从未写过 v2 shadow 的
        //   v1-only 遗留库/新建库属正常态，不计诊断。
        // 与后续 v1 hydrate 的细粒度计数并行记录（不折叠）。
        let v2_layout_probe = crate::graph_redb_v2::read_v2_layout_for_project(db_path, binding);
        let v2_layout_unreadable = match &v2_layout_probe {
            Ok(Some(_)) => false,
            Ok(None) => crate::graph_redb_v2::has_v2_shadow_meta(db_path)?,
            Err(_) => true,
        };
        if v2_layout_unreadable {
            pending_hydrate_diagnostics.v2_layout_unreadable = 1;
        }

        if let Ok(Some(layout)) = v2_layout_probe {
            match crate::graph_redb_v2::hydrate_graph_from_v2(&layout, &db_path.to_string_lossy()) {
                Ok(mut graph) => {
                    graph.hydrate_diagnostics = pending_hydrate_diagnostics;
                    return Ok(graph);
                }
                Err(error) => {
                    // v2 hydrate 失败时回落 v1 布局（v1 权威，v2 只是 shadow）。
                    // 注意「v1 权威」不等于「hydrate 完整」：open_inner_v1 会跳过解码失败的
                    // 节点/边与悬空边，得到部分缺失的图（见 HydrateDiagnostics）。
                    let mut graph = Self::open_inner_v1(db_path)?;
                    graph.v2_hydrate_warning = Some(format!(
                        "v2 shadow hydrate failed, fell back to v1: {error:#}"
                    ));
                    if graph.hydrate_diagnostics.v2_hydrate_warning.is_none() {
                        graph.hydrate_diagnostics.v2_hydrate_warning =
                            graph.v2_hydrate_warning.clone();
                    }
                    if graph.hydrate_diagnostics.v2_layout_unreadable == 0
                        && pending_hydrate_diagnostics.v2_layout_unreadable > 0
                    {
                        graph.hydrate_diagnostics.v2_layout_unreadable =
                            pending_hydrate_diagnostics.v2_layout_unreadable;
                    }
                    return Ok(graph);
                }
            }
        }

        let mut graph = Self::open_inner_v1(db_path)?;
        // 合并 v2 探针诊断（仅非 Stale 路径存在探针结果）
        if graph.hydrate_diagnostics.v2_layout_unreadable == 0
            && pending_hydrate_diagnostics.v2_layout_unreadable > 0
        {
            graph.hydrate_diagnostics.v2_layout_unreadable =
                pending_hydrate_diagnostics.v2_layout_unreadable;
        }
        Ok(graph)
    }

    /// 确保 redb 基础表存在。
    fn ensure_redb_tables(db_path: &Path) -> Result<()> {
        let db = Database::create(db_path)
            .with_context(|| format!("Failed to create/open database at {:?}", db_path))?;
        let write_txn = db.begin_write()?;
        {
            let _ = write_txn.open_table(NODES_TABLE)?;
            let _ = write_txn.open_table(EDGES_TABLE)?;
            let _ = write_txn.open_table(FILE_STATES_TABLE)?;
            let mut meta = write_txn.open_table(META_TABLE)?;
            let version = meta
                .get(FACT_SCHEMA_VERSION_KEY)?
                .map(|value| value.value());
            // 独立 shadow writer 可产生只有 v2 表的旧库；它也不是可自动初始化的空库。
            let has_shadow_tables = write_txn
                .list_tables()?
                .any(|table| table.name().starts_with("v2_"));
            let populated = has_shadow_tables
                || !write_txn.open_table(NODES_TABLE)?.is_empty()?
                || !write_txn.open_table(EDGES_TABLE)?.is_empty()?
                || !write_txn.open_table(FILE_STATES_TABLE)?.is_empty()?
                || meta.get(META_DIFF_REFRESH_CHECKPOINT_KEY)?.is_some();
            anyhow::ensure!(
                version.as_deref() == Some(FACT_SCHEMA_VERSION)
                    || (version.is_none() && !populated),
                "GRAPH_SCHEMA_STALE: fact schema requires rebuild from source into a new --graph-db-path; preserve the old database as backup"
            );
            if version.is_none() {
                meta.insert(FACT_SCHEMA_VERSION_KEY, FACT_SCHEMA_VERSION.to_vec())?;
            }
            // M58.3 PR1 refix（F2）：旧库兼容——打开即补建 scanner 诊断表
            let _ = write_txn.open_table(SCANNER_DIAGNOSTICS_TABLE)?;
        }
        write_txn.commit()?;
        Ok(())
    }

    /// 从 v1 节点/边表 hydrate 内存图。
    fn open_inner_v1(db_path: &Path) -> Result<Self> {
        let db = Database::create(db_path)
            .with_context(|| format!("Failed to create/open database at {:?}", db_path))?;

        let mut graph = DiGraph::new();
        let mut node_indices = HashMap::new();
        let mut hydrate_diagnostics = crate::diagnostics::HydrateDiagnostics::default();

        let read_txn = db.begin_read()?;
        let nodes_table = read_txn.open_table(NODES_TABLE)?;
        for item in nodes_table.iter()? {
            let (key, value) = item?;
            let id = key.value();
            match serde_json::from_slice::<Node>(value.value().as_slice()) {
                Ok(node) => {
                    let idx = graph.add_node(node);
                    node_indices.insert(id.to_string(), idx);
                }
                Err(_) => {
                    hydrate_diagnostics.node_decode_failed += 1;
                    if hydrate_diagnostics.sample_node_location.is_none() {
                        hydrate_diagnostics.sample_node_location = Some(crate::output::Location {
                            source_file: Some(db_path.to_string_lossy().to_string()),
                            node_id: Some(id.to_string()),
                            json_path: None,
                        });
                    }
                }
            }
        }

        let mut seen_edges: HashSet<crate::graph_store::EdgeFactKey> = HashSet::new();
        let edges_table = read_txn.open_table(EDGES_TABLE)?;
        for item in edges_table.iter()? {
            let (key, value) = item?;
            let raw_key = key.value().to_string();
            match serde_json::from_slice::<Edge>(value.value().as_slice()) {
                Ok(edge) => {
                    if let (Some(&from_idx), Some(&to_idx)) =
                        (node_indices.get(&edge.from), node_indices.get(&edge.to))
                    {
                        graph.add_edge(from_idx, to_idx, edge.clone());
                        seen_edges.insert(crate::graph_store::edge_dedup_key(&edge));
                    } else {
                        hydrate_diagnostics.dangling_edge += 1;
                        if hydrate_diagnostics.sample_dangling_location.is_none() {
                            hydrate_diagnostics.sample_dangling_location =
                                Some(crate::output::Location {
                                    source_file: Some(db_path.to_string_lossy().to_string()),
                                    node_id: Some(edge.from.clone()),
                                    json_path: Some(raw_key.clone()),
                                });
                        }
                    }
                }
                Err(_) => {
                    hydrate_diagnostics.edge_decode_failed += 1;
                    if hydrate_diagnostics.sample_edge_location.is_none() {
                        hydrate_diagnostics.sample_edge_location = Some(crate::output::Location {
                            source_file: Some(db_path.to_string_lossy().to_string()),
                            node_id: None,
                            json_path: Some(raw_key.clone()),
                        });
                    }
                }
            }
        }

        Ok(GraphDB {
            graph,
            node_indices,
            db_path: db_path.to_string_lossy().to_string(),
            project_binding: None,
            ownership_enabled: false,
            ownership_ledgers: std::collections::BTreeMap::new(),
            ownership_dirty: false,
            is_dirty: false,
            seen_edges,
            dirty_nodes: HashSet::new(),
            removed_nodes: HashSet::new(),
            topology_dirty: false,
            v2_hydrate_warning: None,
            hydrate_diagnostics,
        })
    }

    /// 读取 v2 hydrate 诊断信息（fallback 到 v1 时记录的失败原因）。
    ///
    /// 调用方可据此决定是否上报 diagnostic；`None` 表示 v2 hydrate 正常或未尝试。
    pub fn v2_hydrate_warning(&self) -> Option<&str> {
        self.v2_hydrate_warning.as_deref()
    }

    /// 读取 hydrate 结构化诊断统计
    pub fn hydrate_diagnostics(&self) -> &crate::diagnostics::HydrateDiagnostics {
        &self.hydrate_diagnostics
    }

    /// 检查图数据库状态，返回结构化 AiOutput（不 panic）
    pub fn check_graph_db(db_path: &Path) -> AiOutput {
        Self::check_graph_db_for_project(db_path, None)
    }

    /// 检查图数据库状态，支持项目绑定检查，返回结构化 AiOutput（不 panic）
    pub fn check_graph_db_for_project(
        db_path: &Path,
        binding: Option<&ProjectBinding>,
    ) -> AiOutput {
        let mut out = AiOutput::new(
            OutputKind::GraphDbCheck,
            serde_json::json!({
                "db_path": db_path.to_string_lossy().to_string(),
                "exists": false,
                "readable": false,
                "writable": false,
                "needs_rebuild": true,
            }),
        );
        out.query_target = Some(db_path.to_string_lossy().to_string());

        if !db_path.exists() {
            let mut diag = crate::diagnostics::envelope_diagnostic(
                "GRAPH_DB_NOT_FOUND",
                1,
                Location {
                    source_file: Some(db_path.to_string_lossy().to_string()),
                    node_id: None,
                    json_path: None,
                },
                format!("Graph database not found at {:?}", db_path),
            );
            diag.suggestion = Some(
                "Run metadata-checker --project-dir <DIR> --build-graph to create it".to_string(),
            );
            out.diagnostics.push(diag);
            out.next_queries.push(format_next_query(
                "metadata-checker --project-dir <DIR> --build-graph --graph-db-path {}",
                &db_path.to_string_lossy(),
            ));
            return out;
        }

        let file_readable = std::fs::File::open(db_path).is_ok();
        let writable = std::fs::OpenOptions::new()
            .write(true)
            .open(db_path)
            .is_ok();

        out.summary["exists"] = serde_json::json!(true);
        out.summary["readable"] = serde_json::json!(file_readable);
        out.summary["writable"] = serde_json::json!(writable);

        let _lock = match acquire_graph_lock(db_path) {
            Ok(l) => l,
            Err(e) => {
                let mut diag = crate::diagnostics::envelope_diagnostic(
                    "GRAPH_DB_LOCKED",
                    1,
                    Location {
                        source_file: Some(db_path.to_string_lossy().to_string()),
                        node_id: None,
                        json_path: None,
                    },
                    format!("Cannot acquire graphdb lock: {}", e),
                );
                diag.suggestion = Some(
                    "Wait for other process to finish, or use a different --graph-db-path"
                        .to_string(),
                );
                out.diagnostics.push(diag);
                out.next_queries.push(format_next_query(
                    "metadata-checker --graph-db-path {} --graph-lock-timeout-ms <MS>",
                    &db_path.to_string_lossy(),
                ));
                return out;
            }
        };
        let db_result = Database::open(db_path);
        match db_result {
            Ok(db) => {
                let read_txn = db.begin_read();
                if let Ok(transaction) = &read_txn {
                    if let Err(error) = validate_project_access(transaction, binding) {
                        let message = error.to_string();
                        let code = message
                            .split(':')
                            .next()
                            .unwrap_or("GRAPH_OWNERSHIP_SCHEMA_STALE");
                        out.summary["readable"] = serde_json::json!(false);
                        out.summary["needs_rebuild"] =
                            serde_json::json!(code == "GRAPH_OWNERSHIP_SCHEMA_STALE");
                        out.diagnostics
                            .push(crate::diagnostics::envelope_diagnostic(
                                code,
                                1,
                                Location {
                                    source_file: Some(db_path.to_string_lossy().to_string()),
                                    node_id: None,
                                    json_path: None,
                                },
                                message.clone(),
                            ));
                        return out;
                    }
                }
                let schema_current = read_txn
                    .as_ref()
                    .ok()
                    .and_then(|tx| tx.open_table(META_TABLE).ok())
                    .and_then(|table| {
                        table
                            .get(FACT_SCHEMA_VERSION_KEY)
                            .ok()
                            .flatten()
                            .map(|value| value.value())
                    })
                    .is_some_and(|version| version == FACT_SCHEMA_VERSION);
                let tables_ok = read_txn
                    .as_ref()
                    .map(|tx| {
                        tx.open_table(NODES_TABLE).is_ok() && tx.open_table(EDGES_TABLE).is_ok()
                    })
                    .unwrap_or(false);
                out.summary["needs_rebuild"] = serde_json::json!(!tables_ok || !schema_current);
                if !schema_current {
                    out.summary["readable"] = serde_json::json!(false);
                    let mut diagnostic = crate::diagnostics::envelope_diagnostic(
                        crate::diagnostics::CODE_GRAPH_SCHEMA_STALE,
                        1,
                        Location {
                            source_file: Some(db_path.to_string_lossy().to_string()),
                            node_id: None,
                            json_path: None,
                        },
                        "Stored facts use an incompatible or missing schema version".to_string(),
                    );
                    diagnostic.suggestion = Some("Rebuild from source into a new --graph-db-path; keep the old database as backup".into());
                    out.diagnostics.push(diagnostic);
                } else if tables_ok {
                    out.evidence.push(
                        Evidence::new(
                            "Graph database opened successfully",
                            "redb open + schema + read",
                        )
                        .with_source_file(db_path.to_string_lossy().to_string())
                        .with_confidence(Confidence::High),
                    );
                }
            }
            Err(e) => {
                let msg = e.to_string();
                if msg.contains("GRAPH_SCHEMA_STALE") {
                    let mut diagnostic = crate::diagnostics::envelope_diagnostic(
                        "GRAPH_SCHEMA_STALE",
                        1,
                        Location {
                            source_file: Some(db_path.to_string_lossy().to_string()),
                            node_id: None,
                            json_path: None,
                        },
                        msg.clone(),
                    );
                    diagnostic.suggestion = Some("Rebuild from source into a new --graph-db-path; keep the old database as backup".to_string());
                    out.diagnostics.push(diagnostic);
                } else if msg.contains("lock")
                    || msg.contains("already open")
                    || msg.contains("Cannot acquire")
                {
                    out.diagnostics.push({
                        let mut diag = crate::diagnostics::envelope_diagnostic(
                            "GRAPH_DB_LOCKED",
                            1,
                            Location {
                                source_file: Some(db_path.to_string_lossy().to_string()),
                                node_id: None,
                                json_path: None,
                            },
                            format!("Graph database is locked by another process: {}", msg),
                        );
                        diag.suggestion = Some(
                            "Wait for other process to finish, or use a different --graph-db-path"
                                .to_string(),
                        );
                        diag
                    });
                } else if msg.contains("permission")
                    || msg.contains("denied")
                    || msg.contains("read-only")
                {
                    if file_readable && !writable {
                        out.diagnostics.push({
                            let mut diag = crate::diagnostics::envelope_diagnostic(
                                "GRAPH_DB_READ_ONLY",
                                1,
                                Location {
                                    source_file: Some(db_path.to_string_lossy().to_string()),
                                    node_id: None,
                                    json_path: None,
                                },
                                format!("Graph database file is read-only: {}", msg),
                            );
                            diag.suggestion = Some("redb requires write access even for read. Copy to a writable path with --graph-db-path".to_string());
                            diag
                        });
                    } else {
                        out.diagnostics.push({
                            let mut diag = crate::diagnostics::envelope_diagnostic(
                                "GRAPH_DB_PERMISSION_DENIED",
                                1,
                                Location {
                                    source_file: Some(db_path.to_string_lossy().to_string()),
                                    node_id: None,
                                    json_path: None,
                                },
                                format!("Graph database permission denied: {}", msg),
                            );
                            diag.suggestion = Some(
                                "Use --graph-db-path pointing to a writable directory".to_string(),
                            );
                            diag
                        });
                    }
                } else {
                    out.diagnostics.push({
                        let mut diag = crate::diagnostics::envelope_diagnostic(
                            "GRAPH_DB_OPEN_ERROR",
                            1,
                            Location {
                                source_file: Some(db_path.to_string_lossy().to_string()),
                                node_id: None,
                                json_path: None,
                            },
                            format!("Failed to open graph database: {}", msg),
                        );
                        diag.suggestion = Some("Try --build-graph to rebuild".to_string());
                        diag
                    });
                }
                out.summary["needs_rebuild"] = serde_json::json!(true);
            }
        }

        out
    }

    /// 尝试打开图数据库，失败时返回结构化 AiOutput 错误
    pub fn open_or_diagnostic(db_path: &Path) -> Result<Self, Box<AiOutput>> {
        if !db_path.exists() {
            let mut out = AiOutput::new(
                OutputKind::GraphDbCheck,
                serde_json::json!({
                    "db_path": db_path.to_string_lossy().to_string(),
                    "exists": false,
                }),
            );
            out.query_target = Some(db_path.to_string_lossy().to_string());
            out.diagnostics.push({
                let mut diag = crate::diagnostics::envelope_diagnostic(
                    "GRAPH_DB_NOT_FOUND",
                    1,
                    Location {
                        source_file: Some(db_path.to_string_lossy().to_string()),
                        node_id: None,
                        json_path: None,
                    },
                    format!("Graph database not found at {:?}", db_path),
                );
                diag.suggestion = Some(
                    "Run metadata-checker --project-dir <DIR> --build-graph to create it"
                        .to_string(),
                );
                diag
            });
            out.next_queries.push(format_next_query(
                "metadata-checker --project-dir <DIR> --build-graph --graph-db-path {}",
                &db_path.to_string_lossy(),
            ));
            return Err(Box::new(out));
        }

        match Self::open_readonly(db_path) {
            Ok(g) => Ok(g),
            Err(e) => {
                let msg = e.to_string();
                let mut out = AiOutput::new(
                    OutputKind::GraphDbCheck,
                    serde_json::json!({
                        "db_path": db_path.to_string_lossy().to_string(),
                        "exists": true,
                    }),
                );
                out.query_target = Some(db_path.to_string_lossy().to_string());
                if msg.starts_with("GRAPH_PROJECT_BINDING_")
                    || msg.starts_with("GRAPH_OWNERSHIP_SCHEMA_STALE")
                {
                    let code = msg
                        .split(':')
                        .next()
                        .unwrap_or("GRAPH_OWNERSHIP_SCHEMA_STALE");
                    out.summary["readable"] = serde_json::json!(false);
                    out.diagnostics
                        .push(crate::diagnostics::envelope_diagnostic(
                            code,
                            1,
                            Location {
                                source_file: Some(db_path.to_string_lossy().to_string()),
                                node_id: None,
                                json_path: None,
                            },
                            msg.clone(),
                        ));
                } else if msg.contains("GRAPH_SCHEMA_STALE") {
                    let mut diagnostic = crate::diagnostics::envelope_diagnostic(
                        "GRAPH_SCHEMA_STALE",
                        1,
                        Location {
                            source_file: Some(db_path.to_string_lossy().to_string()),
                            node_id: None,
                            json_path: None,
                        },
                        msg.clone(),
                    );
                    diagnostic.suggestion = Some("Rebuild from source into a new --graph-db-path; keep the old database as backup".to_string());
                    out.diagnostics.push(diagnostic);
                } else if msg.contains("lock")
                    || msg.contains("already open")
                    || msg.contains("Cannot acquire")
                {
                    out.diagnostics.push({
                        let mut diag = crate::diagnostics::envelope_diagnostic(
                            "GRAPH_DB_LOCKED",
                            1,
                            Location {
                                source_file: Some(db_path.to_string_lossy().to_string()),
                                node_id: None,
                                json_path: None,
                            },
                            format!("Graph database locked: {}", msg),
                        );
                        diag.suggestion = Some("Use --graph-db-path to a separate path, wait for other process, or increase --graph-lock-timeout-ms".to_string());
                        diag
                    });
                    out.next_queries.push(format_next_query(
                        "metadata-checker --project-dir <DIR> --query-model <MODEL> --graph-db-path {} --graph-lock-timeout-ms 30000",
                        &db_path.to_string_lossy(),
                    ));
                } else if msg.contains("permission")
                    || msg.contains("denied")
                    || msg.contains("read-only")
                {
                    out.diagnostics.push({
                        let mut diag = crate::diagnostics::envelope_diagnostic(
                            "GRAPH_DB_PERMISSION_DENIED",
                            1,
                            Location {
                                source_file: Some(db_path.to_string_lossy().to_string()),
                                node_id: None,
                                json_path: None,
                            },
                            format!("Graph database permission denied: {}", msg),
                        );
                        diag.suggestion = Some(
                            "Use --graph-db-path pointing to a writable directory".to_string(),
                        );
                        diag
                    });
                } else {
                    out.diagnostics.push({
                        let mut diag = crate::diagnostics::envelope_diagnostic(
                            "GRAPH_DB_OPEN_ERROR",
                            1,
                            Location {
                                source_file: Some(db_path.to_string_lossy().to_string()),
                                node_id: None,
                                json_path: None,
                            },
                            format!("Failed to open graph database: {}", msg),
                        );
                        diag.suggestion = Some("Try --build-graph to rebuild".to_string());
                        diag
                    });
                }
                Err(Box::new(out))
            }
        }
    }

    /// 以只读模式打开图数据库（不创建表，不持有写锁）
    pub fn open_readonly(db_path: &Path) -> Result<Self> {
        let _lock = acquire_graph_db_lock(db_path)?;
        Self::validate_project_path(db_path, None)?;
        Self::open_readonly_inner(db_path)
    }

    fn open_readonly_inner(db_path: &Path) -> Result<Self> {
        if !db_path.exists() {
            anyhow::bail!("Graph database not found at {:?}", db_path);
        }
        let mut last_err = None;
        for attempt in 0..3 {
            match Database::open(db_path) {
                Ok(db) => {
                    return Self::load_from_db(db, db_path);
                }
                Err(e) => {
                    let msg = e.to_string();
                    if (msg.contains("lock")
                        || msg.contains("already open")
                        || msg.contains("Cannot acquire"))
                        && attempt < 2
                    {
                        std::thread::sleep(std::time::Duration::from_millis(100));
                        continue;
                    }
                    last_err = Some(e);
                    break;
                }
            }
        }
        let err = last_err
            .map(|e| e.to_string())
            .unwrap_or_else(|| "Unknown redb error".to_string());
        Err(anyhow::anyhow!(
            "Failed to open database at {:?}: {}",
            db_path,
            err
        ))
    }

    fn load_from_db(db: Database, db_path: &Path) -> Result<Self> {
        {
            let transaction = db.begin_read()?;
            validate_fact_schema(&transaction)?;
        }
        let mut graph = DiGraph::new();
        let mut node_indices = HashMap::new();
        let mut hydrate_diagnostics = crate::diagnostics::HydrateDiagnostics::default();

        let read_txn = db.begin_read()?;
        let nodes_table = read_txn.open_table(NODES_TABLE)?;
        for item in nodes_table.iter()? {
            let (key, value) = item?;
            let id = key.value();
            match serde_json::from_slice::<Node>(value.value().as_slice()) {
                Ok(node) => {
                    let idx = graph.add_node(node);
                    node_indices.insert(id.to_string(), idx);
                }
                Err(_) => {
                    hydrate_diagnostics.node_decode_failed += 1;
                    if hydrate_diagnostics.sample_node_location.is_none() {
                        hydrate_diagnostics.sample_node_location = Some(crate::output::Location {
                            source_file: Some(db_path.to_string_lossy().to_string()),
                            node_id: Some(id.to_string()),
                            json_path: None,
                        });
                    }
                }
            }
        }

        let mut seen_edges: HashSet<crate::graph_store::EdgeFactKey> = HashSet::new();
        let edges_table = read_txn.open_table(EDGES_TABLE)?;
        for item in edges_table.iter()? {
            let (key, value) = item?;
            let raw_key = key.value().to_string();
            match serde_json::from_slice::<Edge>(value.value().as_slice()) {
                Ok(edge) => {
                    if let (Some(&from_idx), Some(&to_idx)) =
                        (node_indices.get(&edge.from), node_indices.get(&edge.to))
                    {
                        graph.add_edge(from_idx, to_idx, edge.clone());
                        seen_edges.insert(crate::graph_store::edge_dedup_key(&edge));
                    } else {
                        hydrate_diagnostics.dangling_edge += 1;
                        if hydrate_diagnostics.sample_dangling_location.is_none() {
                            hydrate_diagnostics.sample_dangling_location =
                                Some(crate::output::Location {
                                    source_file: Some(db_path.to_string_lossy().to_string()),
                                    node_id: Some(edge.from.clone()),
                                    json_path: Some(raw_key.clone()),
                                });
                        }
                    }
                }
                Err(_) => {
                    hydrate_diagnostics.edge_decode_failed += 1;
                    if hydrate_diagnostics.sample_edge_location.is_none() {
                        hydrate_diagnostics.sample_edge_location = Some(crate::output::Location {
                            source_file: Some(db_path.to_string_lossy().to_string()),
                            node_id: None,
                            json_path: Some(raw_key.clone()),
                        });
                    }
                }
            }
        }

        Ok(GraphDB {
            graph,
            node_indices,
            db_path: db_path.to_string_lossy().to_string(),
            project_binding: None,
            ownership_enabled: false,
            ownership_ledgers: std::collections::BTreeMap::new(),
            ownership_dirty: false,
            is_dirty: false,
            seen_edges,
            dirty_nodes: HashSet::new(),
            removed_nodes: HashSet::new(),
            topology_dirty: false,
            v2_hydrate_warning: None,
            hydrate_diagnostics,
        })
    }

    /// 添加节点
    pub fn add_node(
        &mut self,
        id: String,
        node_type: crate::graph::NodeType,
        path: String,
        name: String,
        meta: Option<serde_json::Value>,
    ) -> NodeIndex {
        if let Some(&idx) = self.node_indices.get(&id) {
            if let Some(existing) = self.graph.node_weight_mut(idx) {
                if meta.is_some() {
                    existing.meta = meta;
                }
                existing.node_type = node_type;
                existing.path = path;
                existing.name = name;
            }
            self.is_dirty = true;
            self.dirty_nodes.insert(id.clone());
            self.removed_nodes.remove(&id);
            return idx;
        }
        let node = Node {
            id: id.clone(),
            node_type,
            path,
            name,
            meta,
            origin_file: None,
        };
        let idx = self.graph.add_node(node);
        self.is_dirty = true;
        self.topology_dirty = true;
        self.dirty_nodes.insert(id.clone());
        self.removed_nodes.remove(&id);
        self.node_indices.insert(id, idx);
        idx
    }

    /// 添加有向边
    pub fn add_edge(
        &mut self,
        from: &str,
        to: &str,
        edge_type: EdgeType,
        field_path: Option<String>,
    ) {
        self.add_edge_with_meta(from, to, edge_type, field_path, None)
    }

    pub fn add_edge_with_meta(
        &mut self,
        from: &str,
        to: &str,
        edge_type: EdgeType,
        field_path: Option<String>,
        meta: Option<serde_json::Value>,
    ) {
        self.add_edge_record(Edge {
            from: from.to_string(),
            to: to.to_string(),
            edge_type,
            field_path,
            meta,
            origin_file: None,
        });
    }

    fn add_edge_record(&mut self, edge: Edge) {
        if let (Some(&from_idx), Some(&to_idx)) = (
            self.node_indices.get(&edge.from),
            self.node_indices.get(&edge.to),
        ) {
            if !self
                .seen_edges
                .insert(crate::graph_store::edge_dedup_key(&edge))
            {
                return;
            }
            self.is_dirty = true;
            self.topology_dirty = true;
            self.graph.add_edge(from_idx, to_idx, edge);
        }
    }

    /// 批量删除节点（in-place，不重建整图）
    ///
    /// 使用 petgraph 的 `remove_node` 逐个删除（swap_remove 语义），
    /// 同时维护 `node_indices` 和 `seen_edges`。每次删除后更新被 swap
    /// 的节点的索引映射。O(k * avg_degree) 其中 k 为待删节点数，
    /// 不随全图规模放大。
    pub fn remove_nodes_by_ids(&mut self, node_ids: &[String]) {
        if node_ids.is_empty() {
            return;
        }
        self.is_dirty = true;
        self.topology_dirty = true;

        for id in node_ids {
            self.removed_nodes.insert(id.clone());
            self.dirty_nodes.remove(id);

            // 从 seen_edges 移除涉及该节点的所有边
            self.seen_edges
                .retain(|(from, to, _, _, _, _)| from != id && to != id);

            // 从内存图删除节点（petgraph swap_remove 自动移除关联边，
            // 但会把末尾节点 swap 到被删位置，需更新其索引）
            if let Some(&idx) = self.node_indices.get(id) {
                // petgraph 的 remove_node 用 swap_remove：末尾节点被移到 idx 位置。
                // 删除前记录末尾节点 ID，删除后更新其索引。
                let last_node_id = self.graph.node_weights().last().map(|n| n.id.clone());
                self.graph.remove_node(idx);

                // 末尾节点被 swap 到 idx 位置，更新其索引映射
                // （被删节点本身是末尾时 last_node_id 为 None，无需更新）
                if let Some(swap_id) = last_node_id {
                    // swap_id 不应等于被删 id（删除前它还存在于图中）
                    if swap_id != *id {
                        self.node_indices.insert(swap_id, idx);
                    }
                }
            }
            self.node_indices.remove(id);
        }
    }

    /// 为 persist 选择 v2 layout：仅当 dirty 节点全是既有 v2 节点且拓扑未删改时做 meta patch。
    fn build_v2_layout_for_persist(
        graph: &GraphDB,
        file_states: &HashMap<String, FileState>,
        db_path: &std::path::Path,
    ) -> Result<crate::graph_redb_v2::RedbV2Layout> {
        const INCREMENTAL_V2_MAX_DIRTY: usize = 32;
        let can_try_incremental = !graph.topology_dirty
            && graph.removed_nodes.is_empty()
            && !graph.dirty_nodes.is_empty()
            && graph.dirty_nodes.len() <= INCREMENTAL_V2_MAX_DIRTY;
        if can_try_incremental {
            if let Ok(Some(mut existing)) = crate::graph_redb_v2::read_v2_layout_for_project(
                db_path,
                graph.project_binding.as_ref(),
            ) {
                let dirty_subset_of_v2 = graph.dirty_nodes.iter().all(|node_id| {
                    existing
                        .node_ids
                        .iter()
                        .any(|existing_id| existing_id == node_id)
                });
                if dirty_subset_of_v2 {
                    crate::graph_redb_v2::patch_v2_layout_node_meta(
                        &mut existing,
                        graph,
                        &graph.dirty_nodes,
                        file_states,
                    )
                    .context("incremental patch v2 layout")?;
                    return Ok(existing);
                }
            }
        }
        crate::graph_redb_v2::build_v2_layout(graph, file_states)
            .context("build redb v2 shadow layout")
    }

    pub fn replace_ownership_ledgers(
        &mut self,
        ledgers: std::collections::BTreeMap<String, FileContributionLedger>,
    ) -> Result<()> {
        anyhow::ensure!(
            self.ownership_enabled,
            "GRAPH_OWNERSHIP_SCHEMA_STALE: ownership ledger requires an ownership-bound graph"
        );
        let binding = self
            .project_binding
            .as_ref()
            .context("ownership graph missing project binding")?;
        let snapshot = OwnershipLedgerSnapshot {
            schema_version: OWNERSHIP_LEDGER_VERSION,
            project_binding: binding.as_str().to_string(),
            files: ledgers.clone(),
        };
        snapshot.validate(binding)?;
        self.ownership_ledgers = ledgers;
        self.ownership_dirty = true;
        Ok(())
    }

    /// 读取当前句柄中的来源账本。
    pub fn ownership_ledgers(
        &self,
    ) -> Option<&std::collections::BTreeMap<String, FileContributionLedger>> {
        self.ownership_enabled.then_some(&self.ownership_ledgers)
    }

    /// 当前句柄打开时核验的项目绑定；未绑定为 None。
    pub fn project_binding(&self) -> Option<&ProjectBinding> {
        self.project_binding.as_ref()
    }

    /// 当前句柄是否已启用真实来源账本（ownership）路径。
    pub fn ownership_enabled(&self) -> bool {
        self.ownership_enabled
    }

    pub fn persist(&mut self, file_states: &HashMap<String, FileState>) -> Result<()> {
        self.persist_with_checkpoint(file_states, None)?;
        Ok(())
    }

    /// M54：持久化图与 file states，并在同一 write transaction 写入
    /// diff-refresh checkpoint（`META_TABLE`）。
    ///
    /// checkpoint-only commit（graph 无 dirty、checkpoint 为 Some）也必须
    /// 写入 `META_TABLE`；graph 与 checkpoint 要么同时生效要么同时保持旧值。
    pub fn persist_with_checkpoint(
        &mut self,
        file_states: &HashMap<String, FileState>,
        checkpoint: Option<&crate::diff_refresh::DiffRefreshCheckpoint>,
    ) -> Result<crate::graph_store::PersistReport> {
        self.persist_internal(file_states, checkpoint, None, &[], &[])
    }

    /// M56：按 IndexCommit 持久化并返回本次提交的成本报告。
    ///
    /// `commit.delta` 为 `Some` 时走增量路径：edges/file_states 只写受影响
    /// keys，topology dirty 时只把 v2 shadow 标记 `Stale`（不写全量 v2 blobs）；
    /// 为 `None` 时维持全量重写（显式 full rebuild/compaction 路径，v2 置 Current）。
    /// M58.3 复核返修：`commit` 的 scanner 诊断载荷（entries/删除路径）在同一
    /// write transaction 写入 SCANNER_* 表，与图和 checkpoint 同生共死。
    pub fn persist_commit(
        &mut self,
        commit: &crate::graph_store::IndexCommit,
    ) -> Result<crate::graph_store::PersistReport> {
        self.persist_internal(
            &commit.file_states,
            commit.checkpoint.as_ref(),
            commit.delta.as_ref(),
            &commit.scanner_entries,
            &commit.scanner_deleted_paths,
        )
    }

    fn persist_internal(
        &mut self,
        file_states: &HashMap<String, FileState>,
        checkpoint: Option<&crate::diff_refresh::DiffRefreshCheckpoint>,
        delta: Option<&crate::graph_store::IndexDelta>,
        scanner_entries: &[(String, Vec<u8>)],
        scanner_deleted_paths: &[String],
    ) -> Result<crate::graph_store::PersistReport> {
        let commit_started = std::time::Instant::now();
        // P1 修复：persist 全程持有 graph lock，覆盖预读→写入→提交，
        // 防止并发 CLI/--build-graph 在 mutate→persist 间隙写入不一致边集
        let _lock = acquire_graph_db_lock(std::path::Path::new(&self.db_path))?;

        Self::validate_project_path(
            std::path::Path::new(&self.db_path),
            self.project_binding.as_ref(),
        )?;

        // 空提交判断须计入 scanner 诊断载荷：仅携带 scanner 诊断变更的提交
        // （图与 checkpoint 均无变化）也必须落库
        if !self.is_dirty
            && !self.ownership_dirty
            && checkpoint.is_none()
            && scanner_entries.is_empty()
            && scanner_deleted_paths.is_empty()
        {
            // 空提交：无写入，report 全零（v2 状态读当前值）
            return Ok(crate::graph_store::PersistReport::with_redb_facts(
                0,
                0,
                0,
                commit_started.elapsed().as_millis(),
                false,
                0,
                crate::graph_redb_v2::read_v2_shadow_state(std::path::Path::new(&self.db_path))?,
            ));
        }
        let was_dirty = self.is_dirty;
        let mut bytes_written: u64 = 0;
        // M56 P1：在打开写库之前预读 stale 状态（redb 单文件单实例，
        // persist 过程中不能再开读库）
        let stale_base = if delta.is_some() && was_dirty {
            crate::graph_redb_v2::read_v2_stale_dirty_nodes(std::path::Path::new(&self.db_path))?
        } else {
            0
        };
        let prev_shadow_state = if delta.is_some() && !was_dirty {
            Some(crate::graph_redb_v2::read_v2_shadow_state(
                std::path::Path::new(&self.db_path),
            )?)
        } else {
            None
        };

        // delta 路径不构建 v2 layout（topology dirty 只标记 Stale）；
        // 全量路径维持现状：构建/patch v2 layout 并写 v2 blobs（Current）
        let layout = if delta.is_none() {
            let db_path = std::path::Path::new(&self.db_path);
            Some(Self::build_v2_layout_for_persist(
                self,
                file_states,
                db_path,
            )?)
        } else {
            None
        };

        let db = Database::create(&self.db_path)?;
        let write_txn = db.begin_write()?;
        {
            let meta = write_txn.open_table(META_TABLE)?;
            validate_project_markers(
                meta.get(BINDING_SCHEMA_VERSION_KEY)?
                    .map(|v| v.value())
                    .as_deref(),
                meta.get(PROJECT_BINDING_KEY)?.map(|v| v.value()).as_deref(),
                meta.get(OWNERSHIP_SCHEMA_VERSION_KEY)?
                    .map(|v| v.value())
                    .as_deref(),
                meta.get(OWNERSHIP_LEDGER_VERSION_KEY)?
                    .map(|v| v.value())
                    .as_deref(),
                self.project_binding.as_ref(),
            )?;
            let version = meta
                .get(FACT_SCHEMA_VERSION_KEY)?
                .map(|value| value.value());
            anyhow::ensure!(
                version.as_deref() == Some(FACT_SCHEMA_VERSION),
                "GRAPH_SCHEMA_STALE: refusing to write incompatible fact storage; rebuild into a new --graph-db-path"
            );
        }

        // nodes：两路径相同（removed/dirty 集合增量写）
        if !self.removed_nodes.is_empty() {
            let mut nodes_table = write_txn.open_table(NODES_TABLE)?;
            for id in &self.removed_nodes {
                nodes_table.remove(id.as_str())?;
            }
        }
        if !self.dirty_nodes.is_empty() {
            let mut nodes_table = write_txn.open_table(NODES_TABLE)?;
            for id in &self.dirty_nodes {
                if let Some(&idx) = self.node_indices.get(id)
                    && let Some(node) = self.graph.node_weight(idx)
                {
                    let bytes = serde_json::to_vec(node)
                        .with_context(|| format!("Failed to serialize node {}", id))?;
                    bytes_written += (id.len() + bytes.len()) as u64;
                    nodes_table.insert(id.as_str(), bytes)?;
                }
            }
        }

        let mut dirty_edge_count = 0_usize;
        let mut changed_state_count = 0_usize;
        match delta {
            Some(delta) => {
                // M56 edges delta：只删/写受影响 keys，不扫描全图
                {
                    let mut edges_table = write_txn.open_table(EDGES_TABLE)?;
                    for key in &delta.removed_edge_keys {
                        edges_table.remove(key.as_str())?;
                    }
                    for edge in &delta.dirty_edges {
                        let bytes =
                            serde_json::to_vec(edge).with_context(|| "Failed to serialize edge")?;
                        let key = edge_storage_key(edge);
                        bytes_written += (key.len() + bytes.len()) as u64;
                        edges_table.insert(key.as_str(), bytes)?;
                    }
                    dirty_edge_count = delta.removed_edge_keys.len() + delta.dirty_edges.len();
                }
                // M56 file_states delta：只删/写受影响 paths
                {
                    let mut states_table = write_txn.open_table(FILE_STATES_TABLE)?;
                    for path in &delta.removed_file_paths {
                        states_table.remove(path.as_str())?;
                    }
                    for path in &delta.changed_file_states {
                        let state = file_states
                            .get(path)
                            .with_context(|| format!("delta changed file state missing: {path}"))?;
                        let bytes = serde_json::to_vec(state)
                            .with_context(|| format!("Failed to serialize file state {path}"))?;
                        bytes_written += (path.len() + bytes.len()) as u64;
                        states_table.insert(path.as_str(), bytes)?;
                    }
                    changed_state_count =
                        delta.changed_file_states.len() + delta.removed_file_paths.len();
                }
            }
            None => {
                {
                    let mut edges_table = write_txn.open_table(EDGES_TABLE)?;
                    edges_table.retain(|_, _| false)?;
                    for edge_ref in self.graph.edge_references() {
                        let edge = edge_ref.weight();
                        let key = edge_storage_key(edge);
                        let bytes =
                            serde_json::to_vec(edge).with_context(|| "Failed to serialize edge")?;
                        bytes_written += (key.len() + bytes.len()) as u64;
                        edges_table.insert(key.as_str(), bytes)?;
                        dirty_edge_count += 1;
                    }
                }

                {
                    let mut states_table = write_txn.open_table(FILE_STATES_TABLE)?;
                    states_table.retain(|_, _| false)?;
                    for (path, state) in file_states {
                        let bytes = serde_json::to_vec(state)
                            .with_context(|| format!("Failed to serialize file state {}", path))?;
                        bytes_written += (path.len() + bytes.len()) as u64;
                        states_table.insert(path.as_str(), bytes)?;
                        changed_state_count += 1;
                    }
                }
            }
        }

        if let Some(checkpoint) = checkpoint {
            let bytes = serde_json::to_vec(checkpoint)
                .context("Failed to serialize diff refresh checkpoint")?;
            bytes_written += (META_DIFF_REFRESH_CHECKPOINT_KEY.len() + bytes.len()) as u64;
            let mut meta_table = write_txn.open_table(META_TABLE)?;
            meta_table.insert(META_DIFF_REFRESH_CHECKPOINT_KEY, bytes)?;
        }

        // M58.3 复核返修：scanner 诊断载荷与图/checkpoint 同一事务落库，
        // 崩溃或写失败不会留下「checkpoint 已推进但诊断陈旧」的不一致
        if !scanner_entries.is_empty() || !scanner_deleted_paths.is_empty() {
            for (path, bytes) in scanner_entries {
                bytes_written += (path.len() + bytes.len()) as u64;
            }
            write_scanner_diagnostic_entries(&write_txn, scanner_entries, scanner_deleted_paths)?;
        }

        if self.ownership_enabled && self.ownership_dirty {
            let snapshot = OwnershipLedgerSnapshot {
                schema_version: OWNERSHIP_LEDGER_VERSION,
                project_binding: self
                    .project_binding
                    .as_ref()
                    .context("ownership graph missing project binding")?
                    .as_str()
                    .to_string(),
                files: self.ownership_ledgers.clone(),
            };
            snapshot.validate(
                self.project_binding
                    .as_ref()
                    .context("ownership graph missing project binding")?,
            )?;
            let mut ledger_table = write_txn.open_table(OWNERSHIP_LEDGER_TABLE)?;
            ledger_table.retain(|_, _| false)?;
            for (path, ledger) in &snapshot.files {
                let bytes = serde_json::to_vec(ledger)
                    .with_context(|| format!("Failed to serialize ownership ledger {path}"))?;
                bytes_written += (path.len() + bytes.len()) as u64;
                ledger_table.insert(path.as_str(), bytes)?;
            }
            let mut meta_table = write_txn.open_table(META_TABLE)?;
            meta_table.insert(
                OWNERSHIP_SCHEMA_VERSION_KEY,
                OWNERSHIP_SCHEMA_VERSION.to_string().into_bytes(),
            )?;
            meta_table.insert(
                OWNERSHIP_LEDGER_VERSION_KEY,
                OWNERSHIP_LEDGER_VERSION.to_string().into_bytes(),
            )?;
        }

        let v2_shadow_state = match delta {
            Some(_) => {
                // graph 未变化（checkpoint-only）时不动 v2 状态
                if was_dirty {
                    // M56 P1：累计 stale 受影响节点 keys；超阈值时本轮同事务
                    // 重建 v2 并置 Current（每轮重建不回本，见阈值常量注释）
                    let affected = (self.dirty_nodes.len() + self.removed_nodes.len()) as u64;
                    let accumulated = stale_base + affected;
                    if accumulated >= V2_STALE_REBUILD_THRESHOLD_NODES {
                        let layout = crate::graph_redb_v2::build_v2_layout(self, file_states)
                            .context("rebuild redb v2 shadow layout after stale threshold")?;
                        crate::graph_redb_v2::write_v2_shadow_tables(&write_txn, &layout)
                            .context("write redb v2 shadow tables after stale threshold")?;
                        crate::graph_redb_v2::write_v2_stale_dirty_nodes(&write_txn, 0)?;
                        crate::graph_store::V2ShadowState::Current
                    } else {
                        crate::graph_redb_v2::write_v2_shadow_state(
                            &write_txn,
                            crate::graph_redb_v2::V2ShadowState::Stale,
                        )
                        .context("mark v2 shadow stale")?;
                        crate::graph_redb_v2::write_v2_stale_dirty_nodes(&write_txn, accumulated)?;
                        crate::graph_store::V2ShadowState::Stale
                    }
                } else {
                    prev_shadow_state.expect("prev shadow state captured before opening write db")
                }
            }
            None => {
                crate::graph_redb_v2::write_v2_shadow_tables(
                    &write_txn,
                    layout.as_ref().expect("layout built for full persist path"),
                )
                .context("write redb v2 shadow tables")?;
                // 全量 layout 写入后无 stale 累计
                crate::graph_redb_v2::write_v2_stale_dirty_nodes(&write_txn, 0)?;
                crate::graph_store::V2ShadowState::Current
            }
        };

        write_txn.commit()?;

        self.is_dirty = false;
        self.ownership_dirty = false;
        let dirty_node_count = self.dirty_nodes.len() + self.removed_nodes.len();
        self.dirty_nodes.clear();
        self.removed_nodes.clear();
        self.topology_dirty = false;
        Ok(crate::graph_store::PersistReport::with_redb_facts(
            dirty_node_count,
            dirty_edge_count,
            changed_state_count,
            commit_started.elapsed().as_millis(),
            delta.is_none(),
            bytes_written,
            v2_shadow_state,
        ))
    }

    /// 从 redb 加载文件状态
    pub fn load_file_states(&self) -> Result<HashMap<String, FileState>> {
        let db = Database::create(&self.db_path)?;
        let read_txn = db.begin_read()?;
        validate_project_access(&read_txn, self.project_binding.as_ref())?;
        let table = read_txn.open_table(FILE_STATES_TABLE)?;
        let mut states = HashMap::new();
        for item in table.iter()? {
            let (key, value) = item?;
            let path = key.value();
            let state = serde_json::from_slice::<FileState>(value.value().as_slice())
                .with_context(|| format!("Failed to decode file state for {path}"))?;
            states.insert(path.to_string(), state);
        }
        Ok(states)
    }

    /// M58.3 PR1 refix（F2）：读取全部 per-file scanner 诊断计数 entry。
    ///
    /// redb 按 key（logical_path）字典序迭代，返回顺序确定；
    /// 反序列化与「首个非空样例胜出」合并由调用方（`scanner::indexer`）负责。
    pub fn load_scanner_diagnostic_entries(&self) -> Result<Vec<(String, Vec<u8>)>> {
        let db = Database::create(&self.db_path)?;
        let read_txn = db.begin_read()?;
        validate_project_access(&read_txn, self.project_binding.as_ref())?;
        let table = read_txn.open_table(SCANNER_DIAGNOSTICS_TABLE)?;
        let mut entries = Vec::new();
        for item in table.iter()? {
            let (key, value) = item?;
            entries.push((key.value().to_string(), value.value()));
        }
        Ok(entries)
    }

    /// M54：加载 diff-refresh checkpoint。
    ///
    /// 旧 graphdb 无 `META_TABLE`（或表内无该键）时返回 `None`，
    /// 由调用方走 bootstrap 初始化路径。
    pub fn load_diff_refresh_checkpoint(
        &self,
    ) -> Result<Option<crate::diff_refresh::DiffRefreshCheckpoint>> {
        let db = Database::create(&self.db_path)?;
        let read_txn = db.begin_read()?;
        validate_project_access(&read_txn, self.project_binding.as_ref())?;
        let table = match read_txn.open_table(META_TABLE) {
            Ok(table) => table,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let Some(value) = table.get(META_DIFF_REFRESH_CHECKPOINT_KEY)? else {
            return Ok(None);
        };
        let checkpoint = serde_json::from_slice(value.value().as_slice())
            .context("Failed to deserialize diff refresh checkpoint")?;
        Ok(Some(checkpoint))
    }

    /// 查找读取指定模型的所有节点
    pub fn find_readers<'a>(&'a self, model_id: &str) -> Vec<NodeEdgePair<'a>> {
        let mut results = Vec::new();
        if let Some(&model_idx) = self.node_indices.get(model_id) {
            for edge_ref in self
                .graph
                .edges_directed(model_idx, petgraph::Direction::Incoming)
            {
                let edge = edge_ref.weight();
                if matches!(edge.edge_type, EdgeType::Reads)
                    && let Some(node) = self.graph.node_weight(edge_ref.source())
                {
                    results.push((node, edge));
                }
            }
        }
        results
    }

    /// 查找写入指定模型的所有节点
    pub fn find_writers<'a>(&'a self, model_id: &str) -> Vec<NodeEdgePair<'a>> {
        let mut results = Vec::new();
        if let Some(&model_idx) = self.node_indices.get(model_id) {
            for edge_ref in self
                .graph
                .edges_directed(model_idx, petgraph::Direction::Incoming)
            {
                let edge = edge_ref.weight();
                if matches!(edge.edge_type, EdgeType::Writes | EdgeType::ActionWrites)
                    && let Some(node) = self.graph.node_weight(edge_ref.source())
                {
                    results.push((node, edge));
                }
            }
        }
        results
    }

    /// 查找两个页面之间的共同依赖路径
    pub fn find_cross_relations<'a>(
        &'a self,
        page_a: &str,
        page_b: &str,
    ) -> Vec<Vec<NodeEdgePair<'a>>> {
        let mut paths = Vec::new();
        if let (Some(&a_idx), Some(&b_idx)) =
            (self.node_indices.get(page_a), self.node_indices.get(page_b))
        {
            let a_neighbors: Vec<NodeIndex> = self
                .graph
                .neighbors_directed(a_idx, petgraph::Direction::Outgoing)
                .collect();
            let b_neighbors: Vec<NodeIndex> = self
                .graph
                .neighbors_directed(b_idx, petgraph::Direction::Outgoing)
                .collect();

            for a_n in &a_neighbors {
                if b_neighbors.contains(a_n)
                    && let (Some(a_node), Some(mid_node)) =
                        (self.graph.node_weight(a_idx), self.graph.node_weight(*a_n))
                    && let Some(edge_a) = self.graph.edges_connecting(a_idx, *a_n).next()
                    && let Some(edge_b) = self.graph.edges_connecting(b_idx, *a_n).next()
                {
                    paths.push(vec![(a_node, edge_a.weight()), (mid_node, edge_b.weight())]);
                }
            }
        }
        paths
    }

    /// 查询 DataFlow 的输入依赖
    pub fn find_dataflow_inputs<'a>(&'a self, model_id: &str) -> Vec<NodeEdgePair<'a>> {
        let mut results = Vec::new();
        if let Some(&idx) = self.node_indices.get(model_id) {
            for edge_ref in self
                .graph
                .edges_directed(idx, petgraph::Direction::Outgoing)
            {
                let edge = edge_ref.weight();
                if matches!(edge.edge_type, EdgeType::DataflowInput)
                    && let Some(node) = self.graph.node_weight(edge_ref.target())
                {
                    results.push((node, edge));
                }
            }
        }
        results
    }

    /// 查询 DataFlow 的输出目标
    pub fn find_dataflow_outputs<'a>(&'a self, model_id: &str) -> Vec<NodeEdgePair<'a>> {
        let mut results = Vec::new();
        if let Some(&idx) = self.node_indices.get(model_id) {
            for edge_ref in self
                .graph
                .edges_directed(idx, petgraph::Direction::Outgoing)
            {
                let edge = edge_ref.weight();
                if matches!(edge.edge_type, EdgeType::OutputsTo)
                    && let Some(node) = self.graph.node_weight(edge_ref.target())
                {
                    results.push((node, edge));
                }
            }
        }
        results
    }

    /// 查询物理表的生产者
    pub fn find_produced_by<'a>(&'a self, model_id: &str) -> Vec<NodeEdgePair<'a>> {
        let mut results = Vec::new();
        if let Some(&idx) = self.node_indices.get(model_id) {
            for edge_ref in self
                .graph
                .edges_directed(idx, petgraph::Direction::Incoming)
            {
                let edge = edge_ref.weight();
                if matches!(edge.edge_type, EdgeType::OutputsTo)
                    && let Some(node) = self.graph.node_weight(edge_ref.source())
                {
                    results.push((node, edge));
                }
            }
        }
        results
    }

    /// 查询哪些 DataFlow 消费了该输入表
    pub fn find_consumed_by_dataflows<'a>(&'a self, model_id: &str) -> Vec<NodeEdgePair<'a>> {
        let mut results = Vec::new();
        if let Some(&idx) = self.node_indices.get(model_id) {
            for edge_ref in self
                .graph
                .edges_directed(idx, petgraph::Direction::Incoming)
            {
                let edge = edge_ref.weight();
                if matches!(edge.edge_type, EdgeType::DataflowInput)
                    && let Some(node) = self.graph.node_weight(edge_ref.source())
                {
                    results.push((node, edge));
                }
            }
        }
        results
    }

    /// 兼容性保留
    pub fn find_upstream_dependencies<'a>(&'a self, model_id: &str) -> Vec<NodeEdgePair<'a>> {
        self.find_consumed_by_dataflows(model_id)
    }

    /// 兼容性保留
    pub fn find_downstream_outputs<'a>(&'a self, model_id: &str) -> Vec<NodeEdgePair<'a>> {
        self.find_dataflow_outputs(model_id)
    }

    pub fn get_node(&self, node_id: &str) -> Option<Node> {
        self.node_indices
            .get(node_id)
            .and_then(|&idx| self.graph.node_weight(idx))
            .cloned()
    }

    /// 按 ID 获取节点边
    pub fn get_node_edges<'a>(
        &'a self,
        node_id: &str,
    ) -> Option<(Vec<NodeEdgePair<'a>>, Vec<NodeEdgePair<'a>>)> {
        let idx = self.node_indices.get(node_id)?;

        let outgoing: Vec<NodeEdgePair<'a>> = self
            .graph
            .edges_directed(*idx, petgraph::Direction::Outgoing)
            .filter_map(|e| self.graph.node_weight(e.target()).map(|n| (n, e.weight())))
            .collect();

        let incoming: Vec<NodeEdgePair<'a>> = self
            .graph
            .edges_directed(*idx, petgraph::Direction::Incoming)
            .filter_map(|e| self.graph.node_weight(e.source()).map(|n| (n, e.weight())))
            .collect();

        Some((outgoing, incoming))
    }

    /// 返回当前脏节点 ID 集合的引用
    pub fn dirty_nodes_set(&self) -> &std::collections::HashSet<String> {
        &self.dirty_nodes
    }

    /// 返回当前已移除节点 ID 集合的引用
    pub fn removed_nodes_set(&self) -> &std::collections::HashSet<String> {
        &self.removed_nodes
    }

    /// 搜索与目标 ID 相似的候选节点
    pub fn find_candidates(&self, target_id: &str, limit: usize) -> Vec<(Node, String)> {
        crate::candidate::rank_candidates(
            self.node_indices
                .values()
                .filter_map(|index| self.graph.node_weight(*index).cloned()),
            target_id,
            limit,
        )
    }
}

impl GraphReadStore for GraphDB {
    fn get_node(&self, node_id: &str) -> GraphStoreResult<Option<Node>> {
        Ok(self
            .node_indices
            .get(node_id)
            .and_then(|&idx| self.graph.node_weight(idx))
            .cloned())
    }

    fn get_node_edges(&self, node_id: &str) -> GraphStoreResult<Option<GraphNeighbors>> {
        let idx = match self.node_indices.get(node_id) {
            Some(i) => *i,
            None => return Ok(None),
        };

        let outgoing: Vec<GraphEdgeView> = self
            .graph
            .edges_directed(idx, petgraph::Direction::Outgoing)
            .filter_map(|e| {
                self.graph.node_weight(e.target()).map(|n| GraphEdgeView {
                    node: n.clone(),
                    edge: e.weight().clone(),
                })
            })
            .collect();

        let incoming: Vec<GraphEdgeView> = self
            .graph
            .edges_directed(idx, petgraph::Direction::Incoming)
            .filter_map(|e| {
                self.graph.node_weight(e.source()).map(|n| GraphEdgeView {
                    node: n.clone(),
                    edge: e.weight().clone(),
                })
            })
            .collect();

        // petgraph 邻接 = 插入序；此顺序是既有查询输出的事实标准
        // （快照语料与其绑死），排序契约见 trait 文档。
        Ok(Some(GraphNeighbors { outgoing, incoming }))
    }

    fn node_count(&self) -> GraphStoreResult<usize> {
        Ok(self.graph.node_count())
    }

    fn edge_count(&self) -> GraphStoreResult<usize> {
        Ok(self.graph.edge_count())
    }

    fn iter_nodes(&self) -> GraphStoreResult<Box<dyn Iterator<Item = Node> + '_>> {
        // hydrate 按 NODES_TABLE 键序（id 字典序）插点 ⇒ NodeIndex 序即
        // id 字典序；该顺序是既有输出的事实标准（排序契约见 trait 文档）。
        Ok(Box::new(self.graph.node_weights().cloned()))
    }
}

impl GraphWriteStore for GraphDB {
    fn upsert_node(&mut self, node: Node) -> GraphStoreResult<()> {
        let node_id = node.id.clone();
        if let Some(idx) = self.node_indices.get(&node_id).copied() {
            let preserve_meta =
                crate::graph_store::merge_upsert_meta(self.graph[idx].meta.clone(), node.meta);
            self.graph[idx] = Node {
                meta: preserve_meta,
                ..node
            };
        } else {
            let idx = self.graph.add_node(node);
            self.node_indices.insert(node_id.clone(), idx);
            self.topology_dirty = true;
        }
        self.is_dirty = true;
        self.dirty_nodes.insert(node_id.clone());
        self.removed_nodes.remove(&node_id);
        Ok(())
    }

    fn add_edge(&mut self, edge: Edge) -> GraphStoreResult<()> {
        self.add_edge_record(edge);
        Ok(())
    }

    fn remove_nodes_by_ids(&mut self, node_ids: &[String]) -> GraphStoreResult<()> {
        GraphDB::remove_nodes_by_ids(self, &node_ids.to_vec());
        Ok(())
    }

    fn node_type_of(&self, node_id: &str) -> GraphStoreResult<Option<crate::graph::NodeType>> {
        Ok(self
            .node_indices
            .get(node_id)
            .map(|idx| self.graph[*idx].node_type.clone()))
    }
}

/// M59 S2 P2-2：`GraphDB` 以「有账本 ⟺ 以 ownership 入口打开」实现账本契约。
///
/// 未绑定句柄返回 `None`（而不是空账本）：空账本会被编排层当成「这个库贡献
/// 为零」进而把整图清空，二者语义完全不同。`replace` 在未启用 ownership 的
/// 句柄上直接报错——真正会走到那里的只有编排层串错入口。
impl crate::graph_store::OwnershipStore for GraphDB {
    fn ownership_ledgers(
        &self,
    ) -> Option<&std::collections::BTreeMap<String, FileContributionLedger>> {
        GraphDB::ownership_ledgers(self)
    }

    fn replace_ownership_ledgers(
        &mut self,
        ledgers: std::collections::BTreeMap<String, FileContributionLedger>,
    ) -> crate::graph_store::GraphStoreResult<()> {
        GraphDB::replace_ownership_ledgers(self, ledgers).map_err(|error| {
            crate::graph_store::GraphStoreError::InvalidArgument {
                message: format!("来源账本替换失败：{error:#}"),
            }
        })
    }
}

impl IndexStateStore for GraphDB {
    fn load_file_states(&self) -> GraphStoreResult<HashMap<String, FileState>> {
        GraphDB::load_file_states(self).map_err(|e| GraphStoreError::ReadFailed {
            reason: format!("{}", e),
        })
    }

    fn persist_index(&mut self, commit: IndexCommit) -> GraphStoreResult<IndexReport> {
        // 与 `PersistCommitStore` 走同一个翻译函数：扫描侧与 diff-refresh 侧
        // 看到同一份错误码口径，不会一条通路报 STALE、另一条报 WRITE_FAILED。
        GraphDB::persist_commit(self, &commit).map_err(persist_error_to_store_error)?;
        Ok(IndexReport {
            indexed: commit.file_states.len(),
            unchanged: commit
                .file_states
                .len()
                .saturating_sub(commit.dirty_nodes.len()),
            dirty: commit.dirty_nodes.len(),
            deleted: commit.deleted_nodes.len(),
        })
    }
}

/// M59 S2 P2-3：`PersistCommitStore` 在 redb 上的实现。
///
/// 只是 `GraphDB::persist_commit` 的 thin wrapper + 错误映射：语义（事务边界、
/// v2 shadow 翻转、锁粒度）全在 `persist_internal` 里，本 trait 不为 redb 引入
/// 第二条提交路径。
impl crate::graph_store::PersistCommitStore for GraphDB {
    /// 入参 owned（P1-4）：redb 侧本来就要从 commit 里读四份引用传给
    /// `persist_internal`，改按所有权接收不增加任何复制——只是把「谁拥有」
    /// 从调用方移到本函数，函数体里的 `&commit.*` 照旧。
    fn persist_commit(
        &mut self,
        commit: crate::graph_store::IndexCommit,
    ) -> GraphStoreResult<crate::graph_store::PersistReport> {
        GraphDB::persist_commit(self, &commit).map_err(persist_error_to_store_error)
    }
}

/// 把 `GraphDB::persist_commit` 的 `anyhow::Error` 翻译成结构化 `GraphStoreError`。
///
/// 为什么不能一律塌成 `GraphStoreError::WriteFailed`（`GRAPH_DB_WRITE_FAILED`）：
/// 提交链路上有几类**语义完全不同**的失败，调用方（以及诊断层）是**按错误码
/// 分流**的——
/// - `GRAPH_OWNERSHIP_SCHEMA_STALE`：库的 marker 残缺/版本不符，只能从源重建；
/// - `GRAPH_PROJECT_BINDING_REQUIRED` / `GRAPH_PROJECT_BINDING_MISMATCH`：打开
///   方式不对（没带绑定 / 带错绑定），换个入口就好，库本身没坏。
///
/// 把这三类压成「写失败」会让上层失去可执行的下一步：既没法提示「用绑定入口
/// 重开」，也分不清「库坏了」与「入口错了」。因此这里按稳定前缀还原成
/// [`GraphStoreError::StableCode`]（码与 message 原样保留，下游按码分流的口径
/// 不变），其余的才落 `WriteFailed`。
///
/// **P1-4 的两处修正**：
/// 1. 不再映射到 `InvalidArgument`。那个变体的 `code()` 是 `INVALID_ARGUMENT`，
///    经 `ToolErrorCode` 出口会把这四类失败统一说成「参数非法」——重传同样的参数
///    永远不会好。改用 `StableCode` 后 `code()` 与 `From<..> for ToolError` 都按
///    原码分流。
/// 2. 补上 `GRAPH_SCHEMA_STALE`。它和上面三类是同一层级的前提失败（`persist_internal`
///    的 `ensure!(version == Some(FACT_SCHEMA_VERSION))` 直接产出它），早先只有
///    另外三个在名单里，这一类因此一直落到 `WriteFailed`。
///
/// 前缀判定而不是 `downcast`：这几类错误来自 `anyhow::bail!` / `ensure!`
/// 的字符串，没有可 downcast 的具体类型；而前缀是两后端共用的稳定契约
/// （`graph_grafeo` 的 `ownership_stale` 同口径）。
fn persist_error_to_store_error(error: anyhow::Error) -> GraphStoreError {
    let message = format!("{error:#}");
    // 顺序敏感：`GRAPH_SCHEMA_STALE` 不是任何其它码的前缀，但反过来
    // `GRAPH_OWNERSHIP_SCHEMA_STALE` **含** `SCHEMA_STALE` 子串。按「整串匹配
    // 完整码边界」而不是 `contains` 会过于复杂，这里改成先按最长/最具体匹配：
    // 未命中专用码时再退回 `GRAPH_SCHEMA_STALE`。
    const STABLE_CODES: [&str; 4] = [
        "GRAPH_OWNERSHIP_SCHEMA_STALE",
        "GRAPH_PROJECT_BINDING_REQUIRED",
        "GRAPH_PROJECT_BINDING_MISMATCH",
        "GRAPH_SCHEMA_STALE",
    ];
    if let Some(code) = STABLE_CODES
        .iter()
        .find(|code| stable_code_appears_in(&message, code))
    {
        return GraphStoreError::StableCode {
            code: (*code).to_string(),
            message,
        };
    }
    GraphStoreError::WriteFailed { reason: message }
}

/// 稳定码是否**作为完整码**出现在文本里。
///
/// 不能裸 `contains`：`GRAPH_OWNERSHIP_SCHEMA_STALE` 的后缀就是 `SCHEMA_STALE`，
/// 裸包含会让 `GRAPH_SCHEMA_STALE` 这个码同时命中 ownership 那串——虽然当前
/// 两个码都进同一个变体、后果只是 message 里的码没变，但「查 A 命中 B」这件事
/// 本身会让后来的人不敢往名单里加码。这里按码字符边界判定，与
/// [`crate::graph_store::GraphStoreError::reason_code_is`] 同一套规则。
fn stable_code_appears_in(text: &str, code: &str) -> bool {
    text.match_indices(code).any(|(start, _)| {
        let left_ok = start == 0
            || !text[..start]
                .chars()
                .next_back()
                .is_some_and(is_stable_code_char);
        let rest = &text[start + code.len()..];
        let right_ok = !rest.chars().next().is_some_and(is_stable_code_char);
        left_ok && right_ok
    })
}

/// 稳定码允许出现的字符：大写字母、数字、下划线（与 `graph_store` 同规则）。
fn is_stable_code_char(ch: char) -> bool {
    ch.is_ascii_uppercase() || ch.is_ascii_digit() || ch == '_'
}

// M59-3 C2：redb 与 grafeo 共享同一条非 ownership 扫描编排，
// 这里只做 inherent 方法的转发，不另起语义。
impl crate::scanner::indexer::IndexScanStore for GraphDB {
    fn load_scanner_diagnostic_entries(&self) -> GraphStoreResult<Vec<(String, Vec<u8>)>> {
        GraphDB::load_scanner_diagnostic_entries(self).map_err(|e| GraphStoreError::ReadFailed {
            reason: format!("{}", e),
        })
    }

    fn pending_dirty_nodes(&self) -> Vec<String> {
        self.dirty_nodes_set().iter().cloned().collect()
    }

    fn pending_removed_nodes(&self) -> Vec<String> {
        self.removed_nodes_set().iter().cloned().collect()
    }

    /// redb 需要 M56 delta（edge-key 快照供 v2 shadow 置 Stale）。
    fn wants_index_delta(&self) -> bool {
        true
    }
}
