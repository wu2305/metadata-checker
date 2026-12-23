//! `.grafeo` 图库里来源账本的落盘形态。
//!
//! 图里的每条边、几乎每个节点都已写明来自哪个文件（`origin_file`），整份账本再存一遍
//! 就是图的第二份副本：真实项目里占到图库的七成。这里只存图说不出来的部分——别的文件
//! 拥有的节点，本文件也提到过——打开时再与图拼回完整账本。
//!
//! 拼回之前核对数量：图与记录对不上就报错要求重建，不猜。

use crate::graph::{Edge, Node};
use crate::graph_store::GraphStoreError;
use crate::ownership::{
    ContributionKind, EdgeContribution, EntityContribution, FileContributionLedger,
    OwnershipConflict,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// `.grafeo` 账本记录的格式版本：1 是整份账本，2 是只存图里没有的部分。
pub(crate) const LEDGER_RECORD_VERSION: u32 = 2;

/// 当前代码能读的格式版本。版本 1 的库照常打开，下一次有改动的构建写成版本 2。
pub(crate) fn is_readable_version(marker: Option<&str>) -> bool {
    marker
        .and_then(|text| text.parse::<u32>().ok())
        .is_some_and(|version| (1..=LEDGER_RECORD_VERSION).contains(&version))
}

/// 一个文件的账本里，图没有记下的部分。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct CompactLedger {
    pub origin_file: String,
    pub revision: String,
    /// 图里归属本文件的节点数、边数，打开时用来核对。
    pub graph_nodes: usize,
    pub graph_edges: usize,
    /// 图里归属本文件、但本文件只是引用（没有文件定义它）的节点 id。
    pub references: Vec<String>,
    /// 与图中同 id 节点不一致的贡献：节点归属别的文件，或已被改写成占位。
    pub shared: Vec<EntityContribution>,
}

/// 一条账本记录。版本 1 的库，以及账本与图对不上的文件，仍是整份账本。
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum LedgerRecord {
    Compact(CompactLedger),
    Full(FileContributionLedger),
}

impl LedgerRecord {
    pub(crate) fn origin_file(&self) -> &str {
        match self {
            Self::Compact(record) => &record.origin_file,
            Self::Full(ledger) => &ledger.origin_file,
        }
    }

    pub(crate) fn from_json(text: &str) -> serde_json::Result<Self> {
        match serde_json::from_str(text) {
            Ok(record) => Ok(Self::Compact(record)),
            Err(compact) => serde_json::from_str(text).map(Self::Full).map_err(|full| {
                serde::de::Error::custom(format!("新格式：{compact}；旧格式：{full}"))
            }),
        }
    }

    pub(crate) fn to_json(&self) -> serde_json::Result<String> {
        match self {
            Self::Compact(record) => serde_json::to_string(record),
            Self::Full(ledger) => serde_json::to_string(ledger),
        }
    }
}

/// 当前图按来源文件归类后的样子，压缩账本时逐项对照。
pub(crate) struct GraphByOrigin {
    nodes: HashMap<String, Node>,
    node_counts: HashMap<String, usize>,
    edge_counts: HashMap<String, usize>,
}

impl GraphByOrigin {
    pub(crate) fn new<'a>(
        nodes: impl Iterator<Item = Node>,
        edge_origins: impl Iterator<Item = &'a str>,
    ) -> Self {
        let mut graph = Self {
            nodes: HashMap::new(),
            node_counts: HashMap::new(),
            edge_counts: HashMap::new(),
        };
        for node in nodes {
            if let Some(origin) = &node.origin_file {
                *graph.node_counts.entry(origin.clone()).or_default() += 1;
            }
            graph.nodes.insert(node.id.clone(), node);
        }
        for origin in edge_origins {
            match graph.edge_counts.get_mut(origin) {
                Some(count) => *count += 1,
                None => {
                    graph.edge_counts.insert(origin.to_string(), 1);
                }
            }
        }
        graph
    }

    /// 去掉账本里图已经记下的部分。
    ///
    /// 图与账本对不上时原样保留整份：扫描器总是先按账本写图，走不到这里；直接写账本的
    /// 调用方则不能因为压缩丢内容。
    pub(crate) fn compact(
        &self,
        ledger: &FileContributionLedger,
        has_edge: impl Fn(&Edge) -> bool,
    ) -> LedgerRecord {
        let origin = ledger.origin_file.as_str();
        let count_of = |counts: &HashMap<String, usize>| counts.get(origin).copied().unwrap_or(0);
        let mut references = Vec::new();
        let mut shared = Vec::new();
        let mut ids = HashSet::new();
        let mut owned = 0;
        for contribution in &ledger.entities {
            let in_graph = self.nodes.get(&contribution.node.id);
            if in_graph.is_some_and(|node| node.origin_file.as_deref() == Some(origin)) {
                owned += 1;
            }
            if in_graph != Some(&contribution.node) {
                shared.push(contribution.clone());
            } else if contribution.kind == ContributionKind::Reference {
                references.push(contribution.node.id.clone());
            }
            ids.insert(contribution.node.id.as_str());
        }
        let agrees = ids.len() == ledger.entities.len()
            && owned == count_of(&self.node_counts)
            && ledger.edges.len() == count_of(&self.edge_counts)
            && ledger.edges.iter().all(|entry| {
                entry.edge.origin_file.as_deref() == Some(origin) && has_edge(&entry.edge)
            })
            && ledger
                .entities
                .iter()
                .all(|entry| entry.origin_file == origin);
        if !agrees {
            return LedgerRecord::Full(ledger.clone());
        }
        LedgerRecord::Compact(CompactLedger {
            origin_file: ledger.origin_file.clone(),
            revision: ledger.revision.clone(),
            graph_nodes: owned,
            graph_edges: ledger.edges.len(),
            references,
            shared,
        })
    }
}

/// 把账本记录与图里的节点、边拼回完整账本。
pub(crate) fn restore_ledgers(
    records: Vec<LedgerRecord>,
    nodes: impl Iterator<Item = Node>,
    edges: impl Iterator<Item = Edge>,
) -> Result<BTreeMap<String, FileContributionLedger>, GraphStoreError> {
    /// 正在拼回的一个文件。
    struct Restoring {
        ledger: FileContributionLedger,
        references: HashSet<String>,
        shared: HashSet<String>,
        expected: (usize, usize),
        owned: usize,
    }

    let mut ledgers = BTreeMap::new();
    let mut restoring: HashMap<String, Restoring> = HashMap::new();
    for record in records {
        match record {
            LedgerRecord::Full(ledger) => {
                ledgers.insert(ledger.origin_file.clone(), ledger);
            }
            LedgerRecord::Compact(record) => {
                let mut ledger =
                    FileContributionLedger::new(record.origin_file.clone(), record.revision);
                let shared = record.shared.iter().map(|c| c.node.id.clone()).collect();
                ledger.entities = record.shared;
                restoring.insert(
                    record.origin_file,
                    Restoring {
                        ledger,
                        references: record.references.into_iter().collect(),
                        shared,
                        expected: (record.graph_nodes, record.graph_edges),
                        owned: 0,
                    },
                );
            }
        }
    }

    for node in nodes {
        let Some(origin) = node.origin_file.clone() else {
            continue;
        };
        let Some(file) = restoring.get_mut(&origin) else {
            continue;
        };
        file.owned += 1;
        if file.shared.contains(&node.id) {
            // 图里是改写后的占位，账本里的原样已随记录存下。
            continue;
        }
        let kind = if file.references.contains(&node.id) {
            ContributionKind::Reference
        } else {
            ContributionKind::Definition
        };
        file.ledger.entities.push(EntityContribution {
            origin_file: origin,
            node,
            kind,
        });
    }
    for edge in edges {
        let Some(file) = edge
            .origin_file
            .as_deref()
            .and_then(|origin| restoring.get_mut(origin))
        else {
            continue;
        };
        file.ledger.edges.push(EdgeContribution {
            origin_file: file.ledger.origin_file.clone(),
            edge,
        });
    }

    for (origin, mut file) in restoring {
        let found = (file.owned, file.ledger.edges.len());
        if found != file.expected {
            return Err(GraphStoreError::OpenFailed {
                path: "<grafeo>".to_string(),
                reason: format!(
                    "GRAPH_OWNERSHIP_SCHEMA_STALE: the graph no longer matches the source ledger of {origin} (nodes {} of {}, edges {} of {}); rebuild from source into a new graph path",
                    found.0, file.expected.0, found.1, file.expected.1
                ),
            });
        }
        // 与扫描器产出的账本同序：同一份内容在写入前后摘要一致。
        file.ledger
            .entities
            .sort_by(|left, right| left.node.id.cmp(&right.node.id));
        file.ledger.edges.sort_by_cached_key(|entry| {
            (
                entry.edge.from.clone(),
                std::cmp::Reverse(crate::graph_store::edge_storage_key(&entry.edge)),
            )
        });
        ledgers.insert(origin, file.ledger);
    }
    Ok(ledgers)
}

/// 账本记录里登记的全图节点数、边数；有整份账本的记录时无从得知，返回 `None`。
pub(crate) fn graph_size(records: &[LedgerRecord]) -> Option<(usize, usize)> {
    records.iter().try_fold((0, 0), |(nodes, edges), record| {
        let LedgerRecord::Compact(record) = record else {
            return None;
        };
        Some((nodes + record.graph_nodes, edges + record.graph_edges))
    })
}

/// 只凭账本记录算出来源冲突，结果与 [`crate::ownership::ledger_definition_conflicts`] 相同。
///
/// 同一节点有多个定义时，图里只留一个，其余都在 `shared` 里；`owner_of` 给出图里那个
/// 属于哪个文件。遇到整份账本的记录返回 `None`，由调用方走完整打开。
pub(crate) fn conflicts_from_records(
    records: &[LedgerRecord],
    owner_of: impl Fn(&str) -> Result<Option<String>, GraphStoreError>,
) -> Result<Option<Vec<OwnershipConflict>>, GraphStoreError> {
    let mut origins: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    for record in records {
        let LedgerRecord::Compact(record) = record else {
            return Ok(None);
        };
        for contribution in &record.shared {
            if contribution.kind == ContributionKind::Definition {
                origins
                    .entry(contribution.node.id.as_str())
                    .or_default()
                    .insert(contribution.origin_file.clone());
            }
        }
    }
    let mut conflicts = Vec::new();
    for (node_id, mut origins) in origins {
        // 有定义时图里留下的必是其中一个定义，不会是引用。
        origins.extend(owner_of(node_id)?);
        if origins.len() > 1 {
            conflicts.push(OwnershipConflict {
                node_id: node_id.to_string(),
                definition_origins: origins.into_iter().collect(),
            });
        }
    }
    Ok(Some(conflicts))
}
