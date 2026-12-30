//! 内存图存储实现
//!
//! M40.1：从 tests/common/memory_graph_store.rs 迁入生产模块。
//! 不依赖 redb / 文件系统，在 browser-wasm 和 native 测试中共用。

use crate::graph::{Edge, FileState, Node};
use crate::graph_store::{
    GraphEdgeView, GraphNeighbors, GraphReadStore, GraphStoreResult, GraphWriteStore, IndexCommit,
    IndexReport, IndexStateStore, OwnershipStore,
};
use crate::ownership::FileContributionLedger;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

/// 内存图存储
///
/// 手工构造节点和边，实现 GraphReadStore / GraphWriteStore / IndexStateStore。
/// 用于 browser-wasm 场景和测试替身。
#[derive(Debug)]
pub struct MemoryGraphStore {
    nodes: HashMap<String, Node>,
    /// M59-B1：邻接表只存**边**，不存节点副本。
    ///
    /// 原先存的是 `(Node, Edge)`——建边时把端点 clone 进来。之后
    /// `upsert_node` 更新节点，`get_node` 返回新值而邻边里仍是旧副本，
    /// 同一个节点从两条路径读出两种内容。redb 侧走 petgraph 的
    /// `node_weight` 实时查，从来没有这个问题。现在读时按 id 现查
    /// （见 `neighbors_of`），结构上消除了不一致的可能。
    outgoing: HashMap<String, Vec<Arc<Edge>>>,
    incoming: HashMap<String, Vec<Arc<Edge>>>,
    /// M59-B1：边去重键集合，与 `graph_redb` 的 `seen_edges` 同口径。
    /// 同一份边供出边表、入边表和去重集合共享，按内容（包括来源和元数据）比较。
    seen_edges: crate::graph::EdgeSet<Arc<Edge>>,
    file_states: HashMap<String, FileState>,
    checkpoint: Option<crate::diff_refresh::DiffRefreshCheckpoint>,
    /// M59 S2 P2-2：内存账本。测试替身要让 `rebuild_graph_from_ledgers` 的
    /// 入参契约（「既会写图也会写账本」）成立，否则账本派生的重建逻辑没法在
    /// 内存图上演一遍。
    ownership_ledgers: BTreeMap<String, FileContributionLedger>,
}

impl MemoryGraphStore {
    pub fn new() -> Self {
        Self {
            nodes: HashMap::new(),
            outgoing: HashMap::new(),
            incoming: HashMap::new(),
            seen_edges: Default::default(),
            file_states: HashMap::new(),
            checkpoint: None,
            ownership_ledgers: BTreeMap::new(),
        }
    }

    /// 消费建图用的临时图。顺序等同于 `iter_nodes` 后逐节点取出边，
    /// 但不为每条边复制两端的节点和元数据，也不构造用不到的入边视图。
    #[cfg(feature = "cli-local")]
    pub(crate) fn into_ordered_facts(self) -> (Vec<Node>, Vec<Edge>) {
        let mut nodes: Vec<_> = self.nodes.into_values().collect();
        nodes.sort_unstable_by(|a, b| a.id.cmp(&b.id));
        let mut outgoing = self.outgoing;
        let mut edges = Vec::with_capacity(self.seen_edges.len());
        // 两个索引释放后，出边表持有唯一引用，转到账本时直接移交边的所有权。
        drop(self.incoming);
        drop(self.seen_edges);
        for node in &nodes {
            if let Some(mut bucket) = outgoing.remove(&node.id) {
                bucket.sort_by_cached_key(|edge| {
                    std::cmp::Reverse(crate::graph_store::edge_storage_key(edge))
                });
                edges.extend(bucket.into_iter().map(Arc::unwrap_or_clone));
            }
        }
        (nodes, edges)
    }

    /// 读取最近一次 persist_index 提交的 diff-refresh checkpoint。
    pub fn diff_refresh_checkpoint(&self) -> Option<&crate::diff_refresh::DiffRefreshCheckpoint> {
        self.checkpoint.as_ref()
    }

    pub fn add_test_node(
        &mut self,
        id: &str,
        name: &str,
        node_type: crate::graph::NodeType,
        path: &str,
    ) {
        self.nodes.insert(
            id.to_string(),
            Node {
                id: id.to_string(),
                node_type,
                path: path.to_string(),
                name: name.to_string(),
                meta: None,
                origin_file: None,
            },
        );
    }

    /// M59-B1：改为直接走 `GraphWriteStore::add_edge`，测试替身与生产写入路径
    /// 共用同一套去重与端点校验。原实现两个 `if let` 各判一次端点，
    /// 只有一端存在时会留下**半悬挂**的单向边——这种状态 redb 侧构造不出来，
    /// 用它搭出来的测试期望是无效基准。
    pub fn add_test_edge(
        &mut self,
        from: &str,
        to: &str,
        edge_type: crate::graph::EdgeType,
        field_path: Option<&str>,
    ) {
        let edge = Edge {
            from: from.to_string(),
            to: to.to_string(),
            edge_type,
            field_path: field_path.map(|s| s.to_string()),
            meta: None,
            origin_file: None,
        };
        let _ = <Self as GraphWriteStore>::add_edge(self, edge);
    }

    /// 按 id 现查端点，拼出邻居视图。端点必然存在（建边时校验过、
    /// 删节点时连带删边），缺失只可能是内部不变量被破坏，故跳过而非 panic。
    fn neighbors_of(
        &self,
        edges: Option<&Vec<Arc<Edge>>>,
        take_target: bool,
    ) -> Vec<GraphEdgeView> {
        let Some(edges) = edges else {
            return Vec::new();
        };
        edges
            .iter()
            .filter_map(|e| {
                let other = if take_target { &e.to } else { &e.from };
                self.nodes.get(other).map(|n| GraphEdgeView {
                    node: n.clone(),
                    edge: e.as_ref().clone(),
                })
            })
            .collect()
    }
}

impl Default for MemoryGraphStore {
    fn default() -> Self {
        Self::new()
    }
}

impl GraphReadStore for MemoryGraphStore {
    fn get_node(&self, node_id: &str) -> GraphStoreResult<Option<Node>> {
        Ok(self.nodes.get(node_id).cloned())
    }

    fn get_node_edges(&self, node_id: &str) -> GraphStoreResult<Option<GraphNeighbors>> {
        // 契约：`None` 表示**节点不存在**，`Some(空邻居)` 表示节点存在但无边。
        // 两者对查询方含义不同，不能混。redb 侧按 node_indices 是否命中判定，
        // 这里按 nodes 是否命中判定，口径一致。
        if !self.nodes.contains_key(node_id) {
            return Ok(None);
        }
        // 排序契约（见 trait 文档）：与持久化后端同为 edge_storage_key 降序。
        let mut outgoing = self.neighbors_of(self.outgoing.get(node_id), true);
        let mut incoming = self.neighbors_of(self.incoming.get(node_id), false);
        outgoing.sort_by_cached_key(|view| {
            std::cmp::Reverse(crate::graph_store::edge_storage_key(&view.edge))
        });
        incoming.sort_by_cached_key(|view| {
            std::cmp::Reverse(crate::graph_store::edge_storage_key(&view.edge))
        });
        Ok(Some(GraphNeighbors { outgoing, incoming }))
    }

    fn node_count(&self) -> GraphStoreResult<usize> {
        Ok(self.nodes.len())
    }

    fn edge_count(&self) -> GraphStoreResult<usize> {
        Ok(self.seen_edges.len())
    }

    fn iter_nodes(&self) -> GraphStoreResult<Box<dyn Iterator<Item = Node> + '_>> {
        // 排序契约（见 trait 文档）：HashMap 枚举序不确定，统一为 id 字典序。
        let mut nodes: Vec<Node> = self.nodes.values().cloned().collect();
        nodes.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(Box::new(nodes.into_iter()))
    }
}

impl GraphWriteStore for MemoryGraphStore {
    fn upsert_node(&mut self, mut node: Node) -> GraphStoreResult<()> {
        // M59-B1：走共享的 meta 合并规则（占位节点不被降级、无 meta 的写入
        // 不抹掉既有 meta），与 redb 侧同一份实现。
        if let Some(existing) = self.nodes.get_mut(&node.id) {
            node.meta = crate::graph_store::merge_upsert_meta(existing.meta.take(), node.meta);
            *existing = node;
        } else {
            self.nodes.insert(node.id.clone(), node);
        }
        Ok(())
    }

    fn add_edge(&mut self, edge: Edge) -> GraphStoreResult<()> {
        // 端点缺失则静默忽略（与 redb 的 add_edge_with_meta 一致）：
        // 扫描顺序会让引用先于定义出现，这里不是错误。
        if !self.nodes.contains_key(&edge.from) || !self.nodes.contains_key(&edge.to) {
            return Ok(());
        }
        // M59-B1：按完整事实去重，保留不同来源的证据，与 redb 的 seen_edges 同口径。
        let edge = Arc::new(edge);
        if !self.seen_edges.insert(Arc::clone(&edge)) {
            return Ok(());
        }
        self.outgoing
            .entry(edge.from.clone())
            .or_default()
            .push(edge.clone());
        self.incoming.entry(edge.to.clone()).or_default().push(edge);
        Ok(())
    }

    fn remove_nodes_by_ids(&mut self, node_ids: &[String]) -> GraphStoreResult<()> {
        let removed_ids: HashSet<&str> = node_ids.iter().map(String::as_str).collect();

        for id in node_ids {
            self.nodes.remove(id);
            self.outgoing.remove(id);
            self.incoming.remove(id);
        }

        for edges in self.outgoing.values_mut() {
            edges.retain(|e| !removed_ids.contains(e.to.as_str()));
        }

        for edges in self.incoming.values_mut() {
            edges.retain(|e| !removed_ids.contains(e.from.as_str()));
        }

        // M59-B1：去重键必须一起清，否则节点被删又重建后，原来那条边会被
        // 当成重复边丢弃——图里永久缺一条边。redb 侧对 seen_edges 做同样的 retain。
        self.seen_edges.retain(|edge| {
            !removed_ids.contains(edge.from.as_str()) && !removed_ids.contains(edge.to.as_str())
        });
        Ok(())
    }

    fn node_type_of(&self, node_id: &str) -> GraphStoreResult<Option<crate::graph::NodeType>> {
        Ok(self.nodes.get(node_id).map(|node| node.node_type.clone()))
    }
}

impl IndexStateStore for MemoryGraphStore {
    fn load_file_states(&self) -> GraphStoreResult<HashMap<String, FileState>> {
        Ok(self.file_states.clone())
    }

    fn persist_index(&mut self, commit: IndexCommit) -> GraphStoreResult<IndexReport> {
        let indexed = commit.file_states.len();
        let dirty = commit.dirty_nodes.len();
        let deleted = commit.deleted_nodes.len();
        let unchanged = indexed.saturating_sub(dirty);
        self.file_states = commit.file_states;
        self.checkpoint = commit.checkpoint;
        Ok(IndexReport {
            indexed,
            unchanged,
            dirty,
            deleted,
        })
    }
}

/// M59 S2 P2-2：内存账本契约。
///
/// 内存库没有「未启用 ownership」这个状态：它由调用方直接喂账本，所以
/// `ownership_ledgers` 恒返回 `Some`。`replace` 只做 key/`origin_file`
/// 一致性校验——内存里没有项目绑定，「绑定是否匹配」在这里无从判断，也不该
/// 假装能判断（真正的绑定校验在 redb / grafeo 的打开入口上）。
impl OwnershipStore for MemoryGraphStore {
    fn ownership_ledgers(&self) -> Option<&BTreeMap<String, FileContributionLedger>> {
        Some(&self.ownership_ledgers)
    }

    fn replace_ownership_ledgers(
        &mut self,
        ledgers: BTreeMap<String, FileContributionLedger>,
    ) -> GraphStoreResult<()> {
        for (path, ledger) in &ledgers {
            if path != &ledger.origin_file {
                return Err(crate::graph_store::GraphStoreError::InvalidArgument {
                    message: format!(
                        "来源账本 key {path} 与 payload origin_file {} 不一致",
                        ledger.origin_file
                    ),
                });
            }
        }
        self.ownership_ledgers = ledgers;
        Ok(())
    }
}

#[cfg(all(test, feature = "cli-local"))]
mod tests {
    use super::*;
    use crate::graph::{EdgeType, NodeType};

    /// 冷建图移交账本与公开读取顺序一致。保留不同来源、元数据和平行边，只合并完全相同的事实。
    #[test]
    fn consuming_facts_matches_sorted_node_and_outgoing_views() -> GraphStoreResult<()> {
        let mut store = MemoryGraphStore::new();
        for id in ["c", "b", "a", "unused"] {
            store.add_test_node(id, id, NodeType::Model, "items.tbl");
        }
        for (from, to) in [("c", "a"), ("a", "a"), ("b", "c"), ("c", "b")] {
            for k in [3, 2, 1, 3] {
                store.add_edge(Edge {
                    from: from.to_owned(),
                    to: to.to_owned(),
                    edge_type: EdgeType::Reads,
                    meta: Some(serde_json::json!({"n":k})),
                    field_path: None,
                    origin_file: Some(format!("{}.spg", k % 2)),
                })?;
            }
        }
        let nodes: Vec<_> = store.iter_nodes()?.collect();
        let mut edges = Vec::new();
        for n in &nodes {
            edges.extend(
                store
                    .get_node_edges(&n.id)?
                    .unwrap()
                    .outgoing
                    .into_iter()
                    .map(|e| e.edge),
            );
        }
        assert_eq!(edges.len(), 12);
        assert_eq!(store.into_ordered_facts(), (nodes, edges));
        Ok(())
    }
}
