//! 不论源文件写了什么，绑定项目的图都必须满足的规则；每次构建都检查，不满足就不发布新图。
//!
//! 测试只能证明想到过的情形，这里的规则由「图是什么」推出，对任何输入都成立：
//!
//! 1. 每条边的两端都存在。写入时缺一端，说明扫描器认错了名称，或漏报了一处失效引用；
//!    存储层会默默丢掉这样的边，所以必须在它之前拦下。
//! 2. 一个 id 只有一个定义。同一文件给同一 id 写两份不同的定义，说明两个对象被并成了一个。
//! 3. 每个节点都有定义它的文件，且 id 就是那个文件的路径加局部名。只有本来就不在项目文件里的
//!    对象例外，见 [`needs_no_definition`]。
//! 4. 文件只陈述与自己的对象有关的事实，「包含」只由容器所在的文件陈述；否则同一事实会按
//!    陈述者重复，计数随之出错。
//! 5. 每个组件、步骤、列恰好属于一个容器，包含关系没有环。
//!
//! 违反任何一条都是工具的错误，不是文件的错误：文件里指不到目标的引用、重复的 id 由扫描诊断
//! 报告，不会走到这里。因此这里返回错误而不是诊断，已发布的旧图保持不变。

use crate::graph::{Edge, EdgeType, Node, NodeType};
use crate::graph_store::{GraphStoreError, GraphStoreResult, GraphWriteStore};
use crate::memory_graph_store::MemoryGraphStore;
use crate::ownership::{ContributionKind, FileContributionLedger};
use anyhow::{Result, bail};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};

/// 报错时最多列出几处；其余只给总数。
const EXAMPLES: usize = 10;

/// 一个文件产生的节点与边，写入时检查规则 1、2。
pub struct StrictFileGraph<'a> {
    source_file: &'a str,
    graph: MemoryGraphStore,
    /// 已写入的节点；写过 `meta` 的节点保留最后一份，用来比较两份定义。
    nodes: HashMap<String, (NodeType, Option<Node>)>,
}

impl<'a> StrictFileGraph<'a> {
    pub fn new(source_file: &'a str) -> Self {
        Self {
            source_file,
            graph: MemoryGraphStore::new(),
            nodes: HashMap::new(),
        }
    }

    pub fn into_graph(self) -> MemoryGraphStore {
        self.graph
    }

    fn violation(&self, problem: String) -> GraphStoreError {
        GraphStoreError::InvariantViolation {
            message: format!("{}: {problem}", self.source_file),
        }
    }
}

impl GraphWriteStore for StrictFileGraph<'_> {
    fn upsert_node(&mut self, node: Node) -> GraphStoreResult<()> {
        let earlier = self.nodes.get(&node.id);
        if let Some((node_type, _)) = earlier
            && *node_type != node.node_type
        {
            let problem = format!(
                "{} is written as {node_type:?} and as {:?}",
                node.id, node.node_type
            );
            return Err(self.violation(problem));
        }
        // 没有 `meta` 的写入只是引用，不是定义
        let earlier = earlier.and_then(|(_, definition)| definition.as_ref());
        if let Some(earlier) = earlier
            && node.meta.is_some()
            && !same_object(earlier, &node)
        {
            let problem = format!("two different definitions of {}", node.id);
            return Err(self.violation(problem));
        }
        let definition = match &node.meta {
            Some(_) => Some(node.clone()),
            None => earlier.cloned(),
        };
        self.nodes
            .insert(node.id.clone(), (node.node_type.clone(), definition));
        self.graph.upsert_node(node)
    }

    fn add_edge(&mut self, edge: Edge) -> GraphStoreResult<()> {
        for end in [&edge.from, &edge.to] {
            if !self.nodes.contains_key(end) {
                let problem = format!(
                    "{:?} from {} to {}: {end} does not exist",
                    edge.edge_type, edge.from, edge.to
                );
                return Err(self.violation(problem));
            }
        }
        self.graph.add_edge(edge)
    }

    fn remove_nodes_by_ids(&mut self, node_ids: &[String]) -> GraphStoreResult<()> {
        for id in node_ids {
            self.nodes.remove(id);
        }
        self.graph.remove_nodes_by_ids(node_ids)
    }

    fn node_type_of(&self, node_id: &str) -> GraphStoreResult<Option<NodeType>> {
        Ok(self
            .nodes
            .get(node_id)
            .map(|(node_type, _)| node_type.clone()))
    }
}

/// 两次写入说的是不是同一个对象。
///
/// 后一次的 `meta` 会整个取代前一次的，所以它可以多几个键，但必须原样带上已有的内容。
fn same_object(earlier: &Node, later: &Node) -> bool {
    let agree = match (&earlier.meta, &later.meta) {
        (Some(Value::Object(earlier)), Some(Value::Object(later))) => earlier
            .iter()
            .all(|(key, value)| later.get(key) == Some(value)),
        (earlier, later) => earlier == later,
    };
    agree && (&earlier.name, &earlier.path) == (&later.name, &later.path)
}

/// Keep a last-known contribution only while its target still exists. A file which
/// failed to parse cannot rescan its outgoing links after another file is removed
/// or one of its fields disappears. Do not hide errors from *current* contributions:
/// the invariant checker below must still reject those.
pub(crate) fn withdraw_stale_references(
    ledgers: &mut BTreeMap<String, FileContributionLedger>,
    unreadable: &[&str],
) {
    if unreadable.is_empty() {
        return;
    }
    let defined: HashSet<&str> = ledgers
        .values()
        .flat_map(|ledger| &ledger.entities)
        .filter(|entry| entry.kind == ContributionKind::Definition)
        .map(|entry| entry.node.id.as_str())
        .collect();
    let mut removals = Vec::new();
    for &file in unreadable {
        let Some(ledger) = ledgers.get(file) else {
            continue;
        };
        let mut ids = HashSet::new();
        for entry in &ledger.entities {
            let id = &entry.node.id;
            if entry.kind != ContributionKind::Reference || defined.contains(id.as_str()) {
                continue;
            }
            // Preserve platform/global and legitimately undeclared entities, subject to
            // the target table still existing for a wildcard column.
            let permitted = if is_wildcard(id) {
                id.strip_prefix("field:")
                    .and_then(|s| s.split_once('|'))
                    .is_some_and(|(table, _)| {
                        ledgers.contains_key(table) || unreadable.contains(&table)
                    })
            } else {
                needs_no_definition(id, ledgers)
            };
            if !permitted && !unreadable.iter().any(|path| belongs_to(id, path)) {
                ids.insert(id.clone());
            }
        }
        if !ids.is_empty() {
            removals.push((file, ids));
        }
    }
    for (file, missing) in removals {
        if let Some(ledger) = ledgers.get_mut(file) {
            ledger
                .entities
                .retain(|entry| !missing.contains(&entry.node.id));
            ledger.edges.retain(|entry| {
                !missing.contains(&entry.edge.from) && !missing.contains(&entry.edge.to)
            });
        }
    }
}

/// 检查全部文件合起来的图，规则 1 到 5。`unreadable` 是在项目里、但读不出内容的文件：
/// 别的文件仍会提到它，而它没有机会定义自己。
///
/// # Errors
///
/// 有违反时返回错误，按规则给出总数和前几处。
pub fn check_ledgers(
    ledgers: &BTreeMap<String, FileContributionLedger>,
    unreadable: &[&str],
) -> Result<()> {
    let mut problems = Problems::default();
    let mut nodes: HashMap<&str, KnownNode<'_>> = HashMap::new();
    for (file, ledger) in ledgers {
        for contribution in &ledger.entities {
            let id = contribution.node.id.as_str();
            let defined = contribution.kind == ContributionKind::Definition;
            if defined && !belongs_to(id, file) {
                problems.add("a file defines an object of another file", || {
                    format!("{file} defines {id}")
                });
            }
            let known = nodes.entry(id).or_insert(KnownNode {
                node_type: &contribution.node.node_type,
                defined,
                named_by: file,
            });
            known.defined |= defined;
        }
    }
    let is_unreadable = |id: &str| unreadable.iter().any(|file| belongs_to(id, file));
    for (id, node) in &nodes {
        if !node.defined && !needs_no_definition(id, ledgers) && !is_unreadable(id) {
            problems.add("no file defines the object", || {
                format!("{id}, named by {}", node.named_by)
            });
        }
    }

    // 每个对象的容器：页面或文档一格，其余一格
    let mut containers: HashMap<(&str, bool), &str> = HashMap::new();
    for (file, ledger) in ledgers {
        for contribution in &ledger.edges {
            let edge = &contribution.edge;
            let describe = || format!("{:?} from {} to {}", edge.edge_type, edge.from, edge.to);
            let ends = (nodes.get(edge.from.as_str()), nodes.get(edge.to.as_str()));
            let (Some(from), Some(_)) = ends else {
                problems.add("one end of a link does not exist", describe);
                continue;
            };
            let about_itself = match edge.edge_type {
                // `*` 指「所有列」，不是表文件里的列，只能由用到它的页面说明
                EdgeType::Contains => belongs_to(&edge.from, file) || is_wildcard(&edge.to),
                _ => belongs_to(&edge.from, file) || belongs_to(&edge.to, file),
            };
            if !about_itself {
                problems.add("a file states a fact about other files only", || {
                    format!("{file}: {}", describe())
                });
            }
            if edge.edge_type == EdgeType::Contains {
                let whole = matches!(from.node_type, NodeType::Page | NodeType::Ui);
                let other = containers.insert((&edge.to, whole), &edge.from);
                if let Some(other) = other.filter(|other| *other != edge.from) {
                    problems.add("an object is in two containers", || {
                        format!("{} is in {other} and in {}", edge.to, edge.from)
                    });
                }
            }
        }
    }
    for (id, node) in &nodes {
        let (in_whole, in_part) = (
            containers.contains_key(&(*id, true)),
            containers.contains_key(&(*id, false)),
        );
        let contained = match node.node_type {
            NodeType::Component => in_whole,
            NodeType::Step => in_part,
            NodeType::Field => in_part || !id.starts_with("field:"),
            _ => true,
        };
        if !contained && !is_unreadable(id) {
            problems.add("an object is in no container", || id.to_string());
        }
        if node.node_type == &NodeType::Component && contains_itself(id, &containers) {
            problems.add("an object contains itself", || id.to_string());
        }
    }
    problems.into_result()
}

/// 图里实际有的节点数、边数，与账本推出来的一致。
///
/// # Errors
///
/// 不一致时返回错误：写入途中有内容被丢掉，或留下了不该有的内容。
pub fn check_stored(expected: (usize, usize), stored: (usize, usize)) -> Result<()> {
    if expected != stored {
        bail!(GraphStoreError::InvariantViolation {
            message: format!(
                "the files give {} objects and {} links, but the graph holds {} and {}",
                expected.0, expected.1, stored.0, stored.1
            ),
        });
    }
    Ok(())
}

struct KnownNode<'a> {
    node_type: &'a NodeType,
    defined: bool,
    /// 第一个提到它的文件。
    named_by: &'a str,
}

/// id 是不是 `file` 的对象：`<种类>:<文件>` 或 `<种类>:<文件>|<局部名>`。
fn belongs_to(id: &str, file: &str) -> bool {
    id.split_once(':')
        .and_then(|(_, rest)| rest.strip_prefix(file))
        .is_some_and(|local| local.is_empty() || local.starts_with('|'))
}

/// `field:<表>|*`：整行，或所有列。
fn is_wildcard(id: &str) -> bool {
    id.starts_with("field:") && id.ends_with("|*")
}

/// 本来就没有文件定义的对象：当前用户与系统变量、数据库里的表、「所有列」，
/// 以及传给一个页面、它却没有声明的参数（图里标为 `declared: false`）。
fn needs_no_definition(id: &str, ledgers: &BTreeMap<String, FileContributionLedger>) -> bool {
    if let Some((page, _)) = id.strip_prefix("param:").and_then(|id| id.split_once('|')) {
        return ledgers.contains_key(page);
    }
    ["user:", "system:", "model:db:"]
        .iter()
        .any(|prefix| id.starts_with(prefix))
        || is_wildcard(id)
}

/// 沿着容器一层层往外走，是否回到自己。
fn contains_itself(id: &str, containers: &HashMap<(&str, bool), &str>) -> bool {
    let mut seen = HashSet::new();
    let mut inner = id;
    while let Some(outer) = containers.get(&(inner, false)) {
        if *outer == id {
            return true;
        }
        if !seen.insert(*outer) {
            // 外层自己成环，由环上的对象报告
            return false;
        }
        inner = outer;
    }
    false
}

/// 按规则归类的违反。
#[derive(Default)]
struct Problems(BTreeMap<&'static str, (usize, Vec<String>)>);

impl Problems {
    fn add(&mut self, rule: &'static str, describe: impl FnOnce() -> String) {
        let (count, examples) = self.0.entry(rule).or_default();
        *count += 1;
        if examples.len() < EXAMPLES {
            examples.push(describe());
        }
    }

    fn into_result(self) -> Result<()> {
        if self.0.is_empty() {
            return Ok(());
        }
        let rules: Vec<String> = self
            .0
            .into_iter()
            .map(|(rule, (count, mut examples))| {
                examples.sort_unstable();
                format!("{rule} ({count}): {}", examples.join("; "))
            })
            .collect();
        bail!(GraphStoreError::InvariantViolation {
            message: rules.join("\n"),
        })
    }
}
