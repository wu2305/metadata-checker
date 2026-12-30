//! redb v2 图布局 shadow build。
//!
//! M52 只设计和验证 v2 存储布局，不切换默认读写路径。v1 仍是主路径，
//! v2 作为 shadow 写入并在测试中做等价校验；M53 再切入 hydrate / incremental persist。

use crate::graph::{Edge, EdgeType, FileState, Node};
use crate::graph_redb::GraphDB;
use anyhow::{Context, Result};
use petgraph::graph::DiGraph;
use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::hash::Hasher;
use std::path::Path;
use twox_hash::XxHash64;

/// v2 shadow layout schema 版本。
pub const REDB_V2_SCHEMA_VERSION: &str = "m52-redb-v2-shadow";

const V2_META_TABLE: TableDefinition<&str, Vec<u8>> = TableDefinition::new("v2_meta");
const V2_NODE_IDS_TABLE: TableDefinition<&str, Vec<u8>> = TableDefinition::new("v2_node_ids");
const V2_NODE_META_TABLE: TableDefinition<&str, Vec<u8>> = TableDefinition::new("v2_node_meta");
const V2_OUT_ADJ_TABLE: TableDefinition<&str, Vec<u8>> = TableDefinition::new("v2_out_adj");
const V2_IN_ADJ_TABLE: TableDefinition<&str, Vec<u8>> = TableDefinition::new("v2_in_adj");
const V2_FIELD_PATHS_TABLE: TableDefinition<&str, Vec<u8>> = TableDefinition::new("v2_field_paths");
const V2_FILE_STATES_TABLE: TableDefinition<&str, Vec<u8>> = TableDefinition::new("v2_file_states");

const V2_SINGLE_KEY: &str = "bundle";
/// M56：v2 shadow 状态在 V2_META_TABLE 中的键（独立于 RedbV2Meta blob，
/// 旧库无该键时视为 Current，向后兼容）。
const V2_SHADOW_STATE_KEY: &str = "shadow_state";
/// M56 P1：Stale 期间累计受影响节点 keys 数在 V2_META_TABLE 中的键。
const V2_STALE_DIRTY_NODES_KEY: &str = "stale_dirty_nodes";

pub use crate::graph_store::V2ShadowState;

/// 在已有 write transaction 中写入 v2 shadow 状态（与 v1 persist 共用单次 commit）。
pub fn write_v2_shadow_state(
    write_txn: &redb::WriteTransaction,
    state: V2ShadowState,
) -> Result<()> {
    let mut table = write_txn.open_table(V2_META_TABLE)?;
    let bytes = serde_json::to_vec(&state).context("serialize v2 shadow state")?;
    table.insert(V2_SHADOW_STATE_KEY, bytes)?;
    Ok(())
}

/// 读取 v2 shadow 状态。
///
/// 旧库无 v2_meta 表或无该键时返回 `Current`（向后兼容，维持 v2 优先 hydrate）；
/// 状态值无法解析时保守返回 `Stale`（v1 hydrate 总是正确的）。
pub fn read_v2_shadow_state(db_path: &Path) -> Result<V2ShadowState> {
    if !db_path.exists() {
        return Ok(V2ShadowState::Current);
    }
    let db = Database::open(db_path)
        .with_context(|| format!("open redb for v2 shadow state read at {:?}", db_path))?;
    let read_txn = db.begin_read()?;
    let table = match read_txn.open_table(V2_META_TABLE) {
        Ok(table) => table,
        Err(_) => return Ok(V2ShadowState::Current),
    };
    let Some(bytes) = table.get(V2_SHADOW_STATE_KEY)? else {
        return Ok(V2ShadowState::Current);
    };
    Ok(serde_json::from_slice(bytes.value().as_slice()).unwrap_or(V2ShadowState::Stale))
}

/// 在已有 write transaction 中写入 stale 累计受影响节点 keys 数。
pub fn write_v2_stale_dirty_nodes(write_txn: &redb::WriteTransaction, count: u64) -> Result<()> {
    let mut table = write_txn.open_table(V2_META_TABLE)?;
    table.insert(V2_STALE_DIRTY_NODES_KEY, count.to_le_bytes().to_vec())?;
    Ok(())
}

/// 读取 stale 累计受影响节点 keys 数（无记录为 0；Current 状态下语义上恒为 0）。
pub fn read_v2_stale_dirty_nodes(db_path: &Path) -> Result<u64> {
    if !db_path.exists() {
        return Ok(0);
    }
    let db = Database::open(db_path)
        .with_context(|| format!("open redb for v2 stale dirty read at {:?}", db_path))?;
    let read_txn = db.begin_read()?;
    let table = match read_txn.open_table(V2_META_TABLE) {
        Ok(table) => table,
        Err(_) => return Ok(0),
    };
    let Some(bytes) = table.get(V2_STALE_DIRTY_NODES_KEY)? else {
        return Ok(0);
    };
    let raw: [u8; 8] = bytes
        .value()
        .as_slice()
        .try_into()
        .map_err(|_| anyhow::anyhow!("invalid v2 stale_dirty_nodes record"))?;
    Ok(u64::from_le_bytes(raw))
}

/// v2 布局元信息。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RedbV2Meta {
    pub schema_version: String,
    pub node_count: u32,
    pub edge_count: u32,
    pub field_path_count: u32,
    pub file_state_count: u32,
    pub content_fingerprint: u64,
}

/// 稠密节点元数据（node id 单独存放在 `node_ids`）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RedbV2NodeRecord {
    pub node_type: crate::graph::NodeType,
    pub path: String,
    pub name: String,
    pub meta: Option<serde_json::Value>,
    #[serde(default)]
    pub origin_file: Option<String>,
}

/// CSR 邻接切片。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RedbV2Adjacency {
    pub offsets: Vec<u32>,
    pub entries: Vec<RedbV2AdjacencyEntry>,
}

/// 邻接项，使用稠密 ID 和 field path 字典索引。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RedbV2AdjacencyEntry {
    pub adjacent_dense_id: u32,
    pub edge_type: EdgeType,
    pub field_path_id: Option<u32>,
    pub meta: Option<serde_json::Value>,
    #[serde(default)]
    pub origin_file: Option<String>,
}

/// v2 shadow 布局的完整内存表示。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RedbV2Layout {
    pub meta: RedbV2Meta,
    pub node_ids: Vec<String>,
    pub nodes: Vec<RedbV2NodeRecord>,
    pub out_adjacency: RedbV2Adjacency,
    pub in_adjacency: RedbV2Adjacency,
    pub field_paths: Vec<String>,
    pub file_states: HashMap<String, FileState>,
}

/// shadow compare 结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedbV2ShadowReport {
    pub equivalent: bool,
    pub v1_node_count: usize,
    pub v2_node_count: usize,
    pub v1_edge_count: usize,
    pub v2_edge_count: usize,
    pub missing_nodes_in_v2: Vec<String>,
    pub extra_nodes_in_v2: Vec<String>,
    pub missing_edges_in_v2: usize,
    pub extra_edges_in_v2: usize,
    pub file_state_mismatch: bool,
}

impl RedbV2NodeRecord {
    fn from_node(node: &Node) -> Self {
        Self {
            node_type: node.node_type.clone(),
            path: node.path.clone(),
            name: node.name.clone(),
            meta: node.meta.clone(),
            origin_file: node.origin_file.clone(),
        }
    }

    fn to_node(&self, id: &str) -> Node {
        Node {
            id: id.to_string(),
            node_type: self.node_type.clone(),
            path: self.path.clone(),
            name: self.name.clone(),
            meta: self.meta.clone(),
            origin_file: self.origin_file.clone(),
        }
    }
}

/// 从 v1 内存图构建 v2 shadow layout。
pub fn build_v2_layout(
    graph: &GraphDB,
    file_states: &HashMap<String, FileState>,
) -> Result<RedbV2Layout> {
    let mut node_ids: Vec<String> = graph.node_indices.keys().cloned().collect();
    node_ids.sort();

    let dense_by_id: HashMap<&str, u32> = node_ids
        .iter()
        .enumerate()
        .map(|(idx, id)| (id.as_str(), idx as u32))
        .collect();
    let nodes: Vec<RedbV2NodeRecord> = node_ids
        .iter()
        .map(|id| {
            let idx = graph.node_indices[id];
            RedbV2NodeRecord::from_node(graph.graph.node_weight(idx).expect("node must exist"))
        })
        .collect();

    let mut field_path_ids: HashMap<String, u32> = HashMap::new();
    let mut field_paths: Vec<String> = Vec::new();
    let mut intern_field_path = |field_path: Option<&str>| -> Option<u32> {
        let Some(path) = field_path.filter(|value| !value.is_empty()) else {
            return None;
        };
        if let Some(id) = field_path_ids.get(path) {
            return Some(*id);
        }
        let id = field_paths.len() as u32;
        field_path_ids.insert(path.to_string(), id);
        field_paths.push(path.to_string());
        Some(id)
    };

    let mut outgoing_by_node = vec![Vec::<RedbV2AdjacencyEntry>::new(); node_ids.len()];
    let mut incoming_by_node = vec![Vec::<RedbV2AdjacencyEntry>::new(); node_ids.len()];
    for edge_ref in graph.graph.edge_references() {
        let edge = edge_ref.weight();
        let Some(&from_dense) = dense_by_id.get(edge.from.as_str()) else {
            continue;
        };
        let Some(&to_dense) = dense_by_id.get(edge.to.as_str()) else {
            continue;
        };
        let field_path_id = intern_field_path(edge.field_path.as_deref());
        outgoing_by_node[from_dense as usize].push(RedbV2AdjacencyEntry {
            adjacent_dense_id: to_dense,
            edge_type: edge.edge_type.clone(),
            field_path_id,
            meta: edge.meta.clone(),
            origin_file: edge.origin_file.clone(),
        });
        incoming_by_node[to_dense as usize].push(RedbV2AdjacencyEntry {
            adjacent_dense_id: from_dense,
            edge_type: edge.edge_type.clone(),
            field_path_id,
            meta: edge.meta.clone(),
            origin_file: edge.origin_file.clone(),
        });
    }

    let out_adjacency = flatten_adjacency(outgoing_by_node);
    let in_adjacency = flatten_adjacency(incoming_by_node);
    let edge_count = out_adjacency.entries.len() as u32;

    let mut layout = RedbV2Layout {
        meta: RedbV2Meta {
            schema_version: REDB_V2_SCHEMA_VERSION.to_string(),
            node_count: node_ids.len() as u32,
            edge_count,
            field_path_count: field_paths.len() as u32,
            file_state_count: file_states.len() as u32,
            content_fingerprint: 0,
        },
        node_ids,
        nodes,
        out_adjacency,
        in_adjacency,
        field_paths,
        file_states: file_states.clone(),
    };
    layout.meta.content_fingerprint = fingerprint_layout(&layout)?;
    Ok(layout)
}

/// 增量更新 v2 layout 中 dirty 节点的 meta 与 file_states，不重建邻接。
///
/// ponytail: 仅适用于节点 meta 变更且拓扑不变；边变更或 removed node 必须全量 rebuild。
pub fn patch_v2_layout_node_meta(
    layout: &mut RedbV2Layout,
    graph: &GraphDB,
    dirty_nodes: &std::collections::HashSet<String>,
    file_states: &HashMap<String, FileState>,
) -> Result<()> {
    let dense_by_id: HashMap<&str, usize> = layout
        .node_ids
        .iter()
        .enumerate()
        .map(|(idx, id)| (id.as_str(), idx))
        .collect();
    for node_id in dirty_nodes {
        let Some(&dense_idx) = dense_by_id.get(node_id.as_str()) else {
            anyhow::bail!(
                "incremental v2 patch requires existing node {}, run full rebuild",
                node_id
            );
        };
        let Some(&graph_idx) = graph.node_indices.get(node_id) else {
            anyhow::bail!("dirty node {} missing from in-memory graph", node_id);
        };
        let node = graph
            .graph
            .node_weight(graph_idx)
            .context("dirty node weight missing")?;
        layout.nodes[dense_idx] = RedbV2NodeRecord::from_node(node);
    }
    layout.file_states = file_states.clone();
    layout.meta.file_state_count = file_states.len() as u32;
    layout.meta.content_fingerprint = fingerprint_layout(layout)?;
    Ok(())
}

/// 将 v2 shadow layout 写入已有 write transaction，与 v1 persist 共用单次 commit。
pub(crate) fn write_v2_shadow_tables(
    write_txn: &redb::WriteTransaction,
    layout: &RedbV2Layout,
) -> Result<()> {
    {
        let mut table = write_txn.open_table(V2_META_TABLE)?;
        let bytes = serde_json::to_vec(&layout.meta).context("serialize v2 meta")?;
        table.insert(V2_SINGLE_KEY, bytes)?;
    }
    // 全量 layout 写入后 shadow 与 v1 一致，标记 Current
    write_v2_shadow_state(write_txn, V2ShadowState::Current)?;
    {
        let mut table = write_txn.open_table(V2_NODE_IDS_TABLE)?;
        let bytes = serde_json::to_vec(&layout.node_ids).context("serialize v2 node ids")?;
        table.insert(V2_SINGLE_KEY, bytes)?;
    }
    {
        let mut table = write_txn.open_table(V2_NODE_META_TABLE)?;
        let bytes = serde_json::to_vec(&layout.nodes).context("serialize v2 node meta")?;
        table.insert(V2_SINGLE_KEY, bytes)?;
    }
    {
        let mut table = write_txn.open_table(V2_OUT_ADJ_TABLE)?;
        let bytes =
            serde_json::to_vec(&layout.out_adjacency).context("serialize v2 out adjacency")?;
        table.insert(V2_SINGLE_KEY, bytes)?;
    }
    {
        let mut table = write_txn.open_table(V2_IN_ADJ_TABLE)?;
        let bytes =
            serde_json::to_vec(&layout.in_adjacency).context("serialize v2 in adjacency")?;
        table.insert(V2_SINGLE_KEY, bytes)?;
    }
    {
        let mut table = write_txn.open_table(V2_FIELD_PATHS_TABLE)?;
        let bytes = serde_json::to_vec(&layout.field_paths).context("serialize v2 field paths")?;
        table.insert(V2_SINGLE_KEY, bytes)?;
    }
    {
        let mut table = write_txn.open_table(V2_FILE_STATES_TABLE)?;
        table.retain(|_, _| false)?;
        for (path, state) in &layout.file_states {
            let bytes = serde_json::to_vec(state)
                .with_context(|| format!("serialize v2 file state {}", path))?;
            table.insert(path.as_str(), bytes)?;
        }
    }
    Ok(())
}

/// 将 v2 shadow layout 写入 redb，不改动 v1 表。
pub fn write_v2_shadow(db_path: &Path, layout: &RedbV2Layout) -> Result<()> {
    let _lock = crate::graph_redb::acquire_graph_db_lock(db_path)?;
    let db = Database::create(db_path)
        .with_context(|| format!("open redb for v2 shadow write at {:?}", db_path))?;
    crate::graph_redb::validate_project_access(&db.begin_read()?, None)?;
    let write_txn = db.begin_write()?;
    write_v2_shadow_tables(&write_txn, layout)?;
    write_txn.commit()?;
    Ok(())
}

/// 读取 v2 shadow layout；表缺失或 schema 不匹配时返回 `None`。
///
/// 注意：`Ok(None)` 同时覆盖「从未写过 v2 shadow」（v1-only 遗留库/新建库，
/// 正常态）与「有 shadow 但版本/fingerprint 不匹配」两类情形；需要区分时应
/// 先调 [`has_v2_shadow_meta`] 判断 shadow 元数据是否存在。
pub fn read_v2_layout(db_path: &Path) -> Result<Option<RedbV2Layout>> {
    read_v2_layout_for_project(db_path, None)
}

/// 内部绑定读取入口；调用方在同一图锁内已校验绑定。
pub(crate) fn read_v2_layout_for_project(
    db_path: &Path,
    binding: Option<&crate::ownership::ProjectBinding>,
) -> Result<Option<RedbV2Layout>> {
    if !db_path.exists() {
        return Ok(None);
    }
    let db = Database::open(db_path)
        .with_context(|| format!("open redb for v2 shadow read at {:?}", db_path))?;
    let read_txn = db.begin_read()?;
    crate::graph_redb::validate_fact_schema(&read_txn)?;
    crate::graph_redb::validate_project_access(&read_txn, binding)?;
    let meta_table = match read_txn.open_table(V2_META_TABLE) {
        Ok(table) => table,
        Err(_) => return Ok(None),
    };
    let Some(meta_bytes) = meta_table
        .get(V2_SINGLE_KEY)?
        .map(|value| value.value().to_vec())
    else {
        return Ok(None);
    };
    let meta: RedbV2Meta = serde_json::from_slice(&meta_bytes).context("parse v2 meta")?;
    if meta.schema_version != REDB_V2_SCHEMA_VERSION {
        return Ok(None);
    }

    let node_ids = read_single_blob(&read_txn, V2_NODE_IDS_TABLE)?.unwrap_or_default();
    let nodes = read_single_blob(&read_txn, V2_NODE_META_TABLE)?.unwrap_or_default();
    let out_adjacency =
        read_single_blob(&read_txn, V2_OUT_ADJ_TABLE)?.context("v2 out adjacency missing")?;
    let in_adjacency =
        read_single_blob(&read_txn, V2_IN_ADJ_TABLE)?.context("v2 in adjacency missing")?;
    let field_paths =
        read_single_blob(&read_txn, V2_FIELD_PATHS_TABLE)?.context("v2 field paths missing")?;

    let mut file_states = HashMap::new();
    if let Ok(table) = read_txn.open_table(V2_FILE_STATES_TABLE) {
        for item in table.iter()? {
            let (key, value) = item?;
            if let Ok(state) = serde_json::from_slice::<FileState>(value.value().as_slice()) {
                file_states.insert(key.value().to_string(), state);
            }
        }
    }

    let layout = RedbV2Layout {
        meta,
        node_ids,
        nodes,
        out_adjacency,
        in_adjacency,
        field_paths,
        file_states,
    };
    validate_layout(&layout)?;
    if layout.meta.content_fingerprint != fingerprint_layout(&layout)? {
        return Ok(None);
    }
    Ok(Some(layout))
}

/// 判断库中是否存在 v2 shadow 元数据（`v2_meta` 表且含 bundle 键）。
///
/// M58.3 复核返修 P1-d：用于把 [`read_v2_layout`] 的 `Ok(None)` 细分为
/// 「从未写过 v2 shadow」（v1-only 遗留库/新建库，正常态，不计诊断）与
/// 「有 shadow 但不可读/版本不匹配/fingerprint 不匹配」（才应计
/// `GRAPH_DB_V2_LAYOUT_UNREADABLE`）。meta blob 本身损坏（不可解析）时
/// 本函数仍返回 `true`，由调用方计为 unreadable。
pub fn has_v2_shadow_meta(db_path: &Path) -> Result<bool> {
    if !db_path.exists() {
        return Ok(false);
    }
    let db = Database::open(db_path)
        .with_context(|| format!("open redb for v2 shadow meta probe at {:?}", db_path))?;
    let read_txn = db.begin_read()?;
    let meta_table = match read_txn.open_table(V2_META_TABLE) {
        Ok(table) => table,
        Err(_) => return Ok(false),
    };
    Ok(meta_table.get(V2_SINGLE_KEY)?.is_some())
}

/// 从 v2 layout hydrate 内存图，供 shadow compare 和 M53 预研。
pub fn hydrate_graph_from_v2(layout: &RedbV2Layout, db_path: &str) -> Result<GraphDB> {
    validate_layout(layout)?;

    let mut graph = DiGraph::new();
    let mut node_indices = HashMap::new();
    for (dense_id, node_record) in layout.nodes.iter().enumerate() {
        let id = layout
            .node_ids
            .get(dense_id)
            .context("v2 node id missing for dense index")?;
        let idx = graph.add_node(node_record.to_node(id));
        node_indices.insert(id.clone(), idx);
    }

    // v2 邻接表沿用构图顺序。按 v1 的存储键插入后，petgraph 的入边和出边
    // 才都会以同一降序枚举，带截断的路径查询也才能在两种恢复方式间复现。
    let mut edges = materialize_edges_from_out_adjacency(layout)?;
    edges.sort_by_cached_key(crate::graph_store::edge_storage_key);
    let mut seen_edges = HashSet::new();
    for edge in edges {
        let key = edge_key(&edge);
        if !seen_edges.insert(key) {
            continue;
        }
        if let (Some(&from_idx), Some(&to_idx)) =
            (node_indices.get(&edge.from), node_indices.get(&edge.to))
        {
            graph.add_edge(from_idx, to_idx, edge);
        }
    }

    Ok(GraphDB::from_memory_graph(
        graph,
        node_indices,
        db_path.to_string(),
    ))
}

/// 对比 v1 内存图与 v2 layout hydrate 结果。
pub fn shadow_compare_v1_v2(v1: &GraphDB, layout: &RedbV2Layout) -> Result<RedbV2ShadowReport> {
    let v2 = hydrate_graph_from_v2(layout, &v1.db_path)?;
    Ok(compare_graph_dbs(
        v1,
        &v2,
        &v1.load_file_states()?,
        &layout.file_states,
    ))
}

fn compare_graph_dbs(
    v1: &GraphDB,
    v2: &GraphDB,
    v1_file_states: &HashMap<String, FileState>,
    v2_file_states: &HashMap<String, FileState>,
) -> RedbV2ShadowReport {
    let v1_nodes: HashSet<String> = v1.node_indices.keys().cloned().collect();
    let v2_nodes: HashSet<String> = v2.node_indices.keys().cloned().collect();
    let missing_nodes_in_v2: Vec<String> = v1_nodes.difference(&v2_nodes).cloned().collect();
    let extra_nodes_in_v2: Vec<String> = v2_nodes.difference(&v1_nodes).cloned().collect();

    let v1_edges = collect_edge_keys(v1);
    let v2_edges = collect_edge_keys(v2);
    let missing_edges_in_v2 = v1_edges.difference(&v2_edges).count();
    let extra_edges_in_v2 = v2_edges.difference(&v1_edges).count();

    let equivalent = missing_nodes_in_v2.is_empty()
        && extra_nodes_in_v2.is_empty()
        && missing_edges_in_v2 == 0
        && extra_edges_in_v2 == 0
        && v1_file_states == v2_file_states
        && nodes_semantically_equal(v1, v2, &v1_nodes);

    RedbV2ShadowReport {
        equivalent,
        v1_node_count: v1_nodes.len(),
        v2_node_count: v2_nodes.len(),
        v1_edge_count: v1_edges.len(),
        v2_edge_count: v2_edges.len(),
        missing_nodes_in_v2,
        extra_nodes_in_v2,
        missing_edges_in_v2,
        extra_edges_in_v2,
        file_state_mismatch: v1_file_states != v2_file_states,
    }
}

fn nodes_semantically_equal(v1: &GraphDB, v2: &GraphDB, node_ids: &HashSet<String>) -> bool {
    node_ids
        .iter()
        .all(|id| match (v1.get_node(id), v2.get_node(id)) {
            (Some(left), Some(right)) => left == right,
            _ => false,
        })
}

fn collect_edge_keys(graph: &GraphDB) -> HashSet<EdgeKey> {
    let mut keys = HashSet::new();
    for edge_ref in graph.graph.edge_references() {
        keys.insert(edge_key(edge_ref.weight()));
    }
    keys
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct EdgeKey {
    from: String,
    to: String,
    edge_type: EdgeType,
    field_path: Option<String>,
    meta: Option<serde_json::Value>,
    origin_file: Option<String>,
}

fn edge_key(edge: &Edge) -> EdgeKey {
    EdgeKey {
        from: edge.from.clone(),
        to: edge.to.clone(),
        edge_type: edge.edge_type.clone(),
        field_path: edge.field_path.clone(),
        meta: edge.meta.clone(),
        origin_file: edge.origin_file.clone(),
    }
}

fn materialize_edges_from_out_adjacency(layout: &RedbV2Layout) -> Result<Vec<Edge>> {
    let mut edges = Vec::new();
    for dense_id in 0..layout.node_ids.len() {
        let from = layout.node_ids[dense_id].clone();
        let start = layout.out_adjacency.offsets[dense_id] as usize;
        let end = layout.out_adjacency.offsets[dense_id + 1] as usize;
        for entry in &layout.out_adjacency.entries[start..end] {
            let to = layout
                .node_ids
                .get(entry.adjacent_dense_id as usize)
                .context("v2 adjacent dense id out of range")?
                .clone();
            let field_path = entry
                .field_path_id
                .map(|id| {
                    layout
                        .field_paths
                        .get(id as usize)
                        .cloned()
                        .context("v2 field path id out of range")
                })
                .transpose()?;
            edges.push(Edge {
                from: from.clone(),
                to,
                edge_type: entry.edge_type.clone(),
                field_path,
                meta: entry.meta.clone(),
                origin_file: entry.origin_file.clone(),
            });
        }
    }
    Ok(edges)
}

fn flatten_adjacency(adjacency_by_node: Vec<Vec<RedbV2AdjacencyEntry>>) -> RedbV2Adjacency {
    let mut offsets = Vec::with_capacity(adjacency_by_node.len() + 1);
    let total_edges = adjacency_by_node.iter().map(Vec::len).sum();
    let mut entries = Vec::with_capacity(total_edges);
    let mut cursor = 0u32;
    for mut adjacency in adjacency_by_node {
        offsets.push(cursor);
        for entry in adjacency.drain(..) {
            entries.push(entry);
            cursor += 1;
        }
    }
    offsets.push(cursor);
    RedbV2Adjacency { offsets, entries }
}

fn read_single_blob<T: for<'de> Deserialize<'de>>(
    read_txn: &redb::ReadTransaction,
    table_def: TableDefinition<&str, Vec<u8>>,
) -> Result<Option<T>> {
    let table = match read_txn.open_table(table_def) {
        Ok(table) => table,
        Err(_) => return Ok(None),
    };
    let Some(bytes) = table
        .get(V2_SINGLE_KEY)?
        .map(|value| value.value().to_vec())
    else {
        return Ok(None);
    };
    Ok(Some(
        serde_json::from_slice(&bytes).context("parse v2 blob")?,
    ))
}

fn validate_layout(layout: &RedbV2Layout) -> Result<()> {
    let node_count = layout.node_ids.len();
    if layout.nodes.len() != node_count || layout.meta.node_count as usize != node_count {
        anyhow::bail!("v2 layout node count mismatch");
    }
    if layout.node_ids.iter().collect::<HashSet<_>>().len() != node_count {
        anyhow::bail!("v2 layout contains duplicate node ids");
    }
    if layout.meta.field_path_count as usize != layout.field_paths.len() {
        anyhow::bail!("v2 layout field path count mismatch");
    }
    if layout.meta.file_state_count as usize != layout.file_states.len() {
        anyhow::bail!("v2 layout file state count mismatch");
    }
    validate_adjacency(
        "out",
        &layout.out_adjacency,
        node_count,
        layout.field_paths.len(),
    )?;
    validate_adjacency(
        "in",
        &layout.in_adjacency,
        node_count,
        layout.field_paths.len(),
    )?;
    if layout.out_adjacency.entries.len() != layout.in_adjacency.entries.len()
        || layout.meta.edge_count as usize != layout.out_adjacency.entries.len()
    {
        anyhow::bail!("v2 layout edge count mismatch");
    }
    Ok(())
}

fn validate_adjacency(
    name: &str,
    adjacency: &RedbV2Adjacency,
    node_count: usize,
    field_path_count: usize,
) -> Result<()> {
    if adjacency.offsets.len() != node_count + 1
        || adjacency.offsets.first().copied() != Some(0)
        || adjacency.offsets.last().copied() != Some(adjacency.entries.len() as u32)
        || adjacency
            .offsets
            .windows(2)
            .any(|pair| pair[0] > pair[1] || pair[1] as usize > adjacency.entries.len())
    {
        anyhow::bail!("v2 {name} adjacency offsets are invalid");
    }
    for entry in &adjacency.entries {
        if entry.adjacent_dense_id as usize >= node_count {
            anyhow::bail!("v2 {name} adjacency dense id out of range");
        }
        if entry
            .field_path_id
            .is_some_and(|id| id as usize >= field_path_count)
        {
            anyhow::bail!("v2 {name} adjacency field path id out of range");
        }
    }
    Ok(())
}

fn fingerprint_layout(layout: &RedbV2Layout) -> Result<u64> {
    let mut hasher = XxHash64::default();
    hash_serialized(
        &mut hasher,
        &(
            &layout.meta.schema_version,
            layout.meta.node_count,
            layout.meta.edge_count,
            layout.meta.field_path_count,
            layout.meta.file_state_count,
            &layout.node_ids,
            &layout.nodes,
            &layout.out_adjacency,
            &layout.in_adjacency,
            &layout.field_paths,
        ),
    )?;
    let mut file_state_paths: Vec<&String> = layout.file_states.keys().collect();
    file_state_paths.sort();
    for path in file_state_paths {
        hash_serialized(&mut hasher, &(path, &layout.file_states[path]))?;
    }
    Ok(hasher.finish())
}

fn hash_serialized<T: Serialize>(hasher: &mut XxHash64, value: &T) -> Result<()> {
    let bytes = serde_json::to_vec(value).context("serialize v2 fingerprint content")?;
    hasher.write_u64(bytes.len() as u64);
    hasher.write(&bytes);
    Ok(())
}
