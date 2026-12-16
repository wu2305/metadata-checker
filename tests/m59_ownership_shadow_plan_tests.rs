//! 来源账本的测试专用增量计划；不会应用到生产图库。
use std::collections::{BTreeMap, BTreeSet, HashMap};

use metadata_checker::graph::{Edge, EdgeType, Node, NodeType};
use metadata_checker::graph_store::{EdgeFactKey, GraphReadStore, edge_dedup_key};
use metadata_checker::memory_graph_store::MemoryGraphStore;
use metadata_checker::ownership::{
    ContributionKind, EdgeContribution, EntityContribution, FileContributionLedger,
    OwnershipConflict, rebuild_graph_from_ledgers,
};
use serde_json::json;

type Ledgers = BTreeMap<String, FileContributionLedger>;
type EntityBuckets = BTreeMap<String, BTreeMap<String, Vec<EntityContribution>>>;

#[derive(Clone, Debug, Default, PartialEq)]
struct Snapshot {
    nodes: BTreeMap<String, Node>,
    edges: HashMap<EdgeFactKey, Edge>,
    conflicts: BTreeMap<String, OwnershipConflict>,
}

#[derive(Default)]
struct Plan {
    nodes: BTreeMap<String, Option<Node>>,
    edges: HashMap<EdgeFactKey, Option<Edge>>,
    conflicts: BTreeMap<String, Option<OwnershipConflict>>,
}

impl Plan {
    fn replay(self, mut base: Snapshot) -> Snapshot {
        for (id, value) in self.nodes {
            match value {
                Some(node) => base.nodes.insert(id, node),
                None => base.nodes.remove(&id),
            };
        }
        for (key, value) in self.edges {
            match value {
                Some(edge) => base.edges.insert(key, edge),
                None => base.edges.remove(&key),
            };
        }
        for (id, value) in self.conflicts {
            match value {
                Some(conflict) => base.conflicts.insert(id, conflict),
                None => base.conflicts.remove(&id),
            };
        }
        base
    }
}

#[derive(Default)]
struct Index {
    ledgers: Ledgers,
    entities: EntityBuckets,
    facts: HashMap<EdgeFactKey, (usize, Edge)>,
}

impl Index {
    fn plan(&mut self, edits: BTreeMap<String, Option<FileContributionLedger>>) -> Plan {
        let mut dirty_nodes = BTreeSet::new();
        let mut dirty_edges = HashMap::new();
        // 首次触及时记录旧聚合状态，待整批应用后再生成差量。
        for (file, new) in edits {
            if let Some(ledger) = self.ledgers.remove(&file) {
                for contribution in ledger.entities {
                    let id = contribution.node.id;
                    dirty_nodes.insert(id.clone());
                    self.entities.get_mut(&id).unwrap().remove(&file);
                }
                for contribution in ledger.edges {
                    let key = edge_dedup_key(&contribution.edge);
                    let entry = self.facts.get_mut(&key).unwrap();
                    dirty_edges
                        .entry(key)
                        .or_insert_with(|| Some(entry.1.clone()));
                    entry.0 -= 1;
                }
            }
            if let Some(ledger) = new {
                assert_eq!(file, ledger.origin_file);
                for contribution in &ledger.entities {
                    let id = contribution.node.id.clone();
                    dirty_nodes.insert(id.clone());
                    self.entities
                        .entry(id)
                        .or_default()
                        .entry(file.clone())
                        .or_default()
                        .push(contribution.clone());
                }
                for contribution in &ledger.edges {
                    let key = edge_dedup_key(&contribution.edge);
                    let entry = self.facts.get(&key);
                    dirty_edges
                        .entry(key.clone())
                        .or_insert_with(|| entry.map(|(_, edge)| edge.clone()));
                    self.facts
                        .entry(key)
                        .or_insert_with(|| (0, contribution.edge.clone()))
                        .0 += 1;
                }
                self.ledgers.insert(file, ledger);
            }
        }
        let mut plan = Plan::default();
        for id in dirty_nodes {
            let contributors = &self.entities[&id];
            let mut definitions: Vec<_> = contributors
                .values()
                .flatten()
                .filter(|item| item.kind == ContributionKind::Definition)
                .collect();
            definitions.sort_by_cached_key(|item| {
                (
                    item.origin_file.clone(),
                    serde_json::to_string(&item.node).unwrap(),
                )
            });
            let conflict = (definitions.len() > 1).then(|| OwnershipConflict {
                node_id: id.clone(),
                definition_origins: definitions
                    .iter()
                    .map(|item| item.origin_file.clone())
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect(),
            });
            let node = definitions
                .first()
                .map(|item| item.node.clone())
                .or_else(|| {
                    let reference = contributors
                        .values()
                        .flatten()
                        .find(|item| item.kind == ContributionKind::Reference)?;
                    let mut node = reference.node.clone();
                    if node.node_type == NodeType::Model {
                        match node.meta.as_mut().and_then(|meta| meta.as_object_mut()) {
                            Some(meta) => {
                                meta.insert("modelType".into(), json!("PhysicalTable"));
                            }
                            None => node.meta = Some(json!({"modelType": "PhysicalTable"})),
                        }
                    }
                    Some(node)
                });
            if contributors.is_empty() {
                self.entities.remove(&id);
            }
            plan.nodes.insert(id.clone(), node);
            plan.conflicts.insert(id, conflict);
        }
        for (key, was) in dirty_edges {
            let (count, edge) = &self.facts[&key];
            let now = (*count > 0).then(|| edge.clone());
            if now.is_none() {
                self.facts.remove(&key);
            }
            if now != was {
                plan.edges.insert(key, now);
            }
        }
        plan
    }
}

const MODEL: &str = "model:orders";
const FILES: [&str; 4] = ["a/orders.tbl", "b/orders.tbl", "app/p.spg", "app/q.spg"];

fn node(id: &str, file: &str, node_type: NodeType, meta: Option<serde_json::Value>) -> Node {
    Node {
        id: id.into(),
        node_type,
        path: file.into(),
        name: id.into(),
        meta,
        origin_file: Some(file.into()),
    }
}

fn ledger(slot: usize, state: u8) -> Option<FileContributionLedger> {
    if state == 0 {
        return None;
    }
    let file = FILES[slot];
    let mut ledger = FileContributionLedger::new(file, format!("r{state}"));
    let label = if state == 1 { "App" } else { "DataFlow" };
    let physical_meta = (slot < 2).then(|| json!({ "modelType": label }));
    ledger.entities.push(EntityContribution {
        node: node(MODEL, file, NodeType::Model, physical_meta),
        origin_file: file.into(),
        kind: if slot < 2 {
            ContributionKind::Definition
        } else {
            ContributionKind::Reference
        },
    });
    if slot >= 2 {
        let id = format!("comp:{file}|local");
        ledger.entities.push(EntityContribution {
            node: node(&id, file, NodeType::Component, None),
            origin_file: file.into(),
            kind: ContributionKind::Definition,
        });
        let display = EdgeContribution {
            edge: Edge {
                from: id,
                to: MODEL.into(),
                edge_type: EdgeType::Reads,
                meta: Some(json!({"use": "display"})),
                field_path: Some("amount".into()),
                origin_file: Some(file.into()),
            },
            origin_file: file.into(),
        };
        ledger.edges.push(display.clone());
        if state == 2 {
            ledger.edges.push(display);
        } else if state == 3 {
            let mut filter = display;
            filter.edge.meta = Some(json!({"use": "filter"}));
            ledger.edges.push(filter);
        }
    }
    Some(ledger)
}

fn oracle(ledgers: &Ledgers) -> Snapshot {
    let mut graph = MemoryGraphStore::new();
    let conflicts = rebuild_graph_from_ledgers(&mut graph, ledgers).unwrap();
    let mut full = Snapshot::default();
    for node in graph.iter_nodes().unwrap() {
        for view in graph.get_node_edges(&node.id).unwrap().unwrap().outgoing {
            full.edges.insert(edge_dedup_key(&view.edge), view.edge);
        }
        full.nodes.insert(node.id.clone(), node);
    }
    full.conflicts = conflicts
        .into_iter()
        .map(|item| (item.node_id.clone(), item))
        .collect();
    full
}

fn edits(state: [u8; 4]) -> BTreeMap<String, Option<FileContributionLedger>> {
    state
        .into_iter()
        .enumerate()
        .map(|(slot, value)| (FILES[slot].into(), ledger(slot, value)))
        .collect()
}

#[test]
fn shadow_plan_matches_full_ownership_rebuild_for_every_source_transition() {
    let states: Vec<_> = (0..3)
        .flat_map(|a| {
            (0..3).flat_map(move |b| (0..4).flat_map(move |p| (0..4).map(move |q| [a, b, p, q])))
        })
        .collect();
    let expected: Vec<_> = states
        .iter()
        .map(|state| {
            let ledgers = edits(*state)
                .into_iter()
                .filter_map(|(file, item)| item.map(|l| (file, l)))
                .collect();
            oracle(&ledgers)
        })
        .collect();
    for (src, old) in states.iter().enumerate() {
        for (dest, new) in states.iter().enumerate() {
            let mut index = Index::default();
            let before = index.plan(edits(*old)).replay(Snapshot::default());
            assert_eq!(before, expected[src]);
            let mut changed = edits(*new);
            for (slot, file) in FILES.iter().enumerate() {
                if old[slot] == new[slot] {
                    changed.remove(*file);
                }
            }
            let after = index.plan(changed.clone()).replay(before);
            assert_eq!(after, expected[dest], "transition {old:?} -> {new:?}");
            assert_eq!(index.plan(changed).replay(after), expected[dest]);
        }
    }
}

#[test]
fn last_definition_retracts_without_removing_unmodified_reference_edges() {
    let mut index = Index::default();
    let before = index.plan(edits([0, 2, 3, 1])).replay(Snapshot::default());
    let plan = index.plan(BTreeMap::from([(FILES[1].into(), None)]));
    assert!(plan.edges.is_empty());
    let after = plan.replay(before.clone());
    assert_eq!(after.edges, before.edges);
    assert_eq!(
        after.nodes[MODEL].meta,
        Some(json!({"modelType": "PhysicalTable"}))
    );
    assert_eq!(after.nodes[MODEL].origin_file.as_deref(), Some(FILES[2]));
}
