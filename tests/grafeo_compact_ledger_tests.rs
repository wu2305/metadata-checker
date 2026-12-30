//! `.grafeo` 来源账本只存图里没有的部分：重开后账本完整、旧格式可读、对不上就报错。
//!
//! 两个后端逐步比对图与账本的用例在 `m59_p2_2_grafeo_ownership_scan_tests.rs`；
//! 这里只覆盖落盘形态本身，以及「没有文件变化」时的只读捷径。

#![cfg(all(feature = "cli-local", feature = "grafeo-store"))]

#[path = "support/active_grafeo.rs"]
mod active_grafeo;

use active_grafeo::{active_path, binding, open, scan};
use metadata_checker::graph::{Edge, EdgeType, Node, NodeType};
use metadata_checker::graph_grafeo::{GrafeoGraphStore, GrafeoQueryReader};
use metadata_checker::graph_store::{GraphReadStore, GraphWriteStore};
use metadata_checker::ownership::FileContributionLedger;
use serde_json::{Value, json};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const PAGE: &str = "app/a.spg";
const TABLE: &str = "data/tables/shared.tbl";
const LEDGER_VERSION: &str = "ownership_ledger_version";

struct Project {
    dir: PathBuf,
}

impl Project {
    fn new(case: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("compact-ledger-{case}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("db")).expect("create dir");
        let project = Self { dir };
        project.write(PAGE, &page("A"));
        project.write("app/b.spg", &page("B"));
        project.write(TABLE, &table(&["amount", "region"]));
        project
    }

    fn write(&self, rel: &str, content: &str) {
        let path = self.source().join(rel);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
        std::fs::write(path, content).expect("write source");
    }

    fn remove(&self, rel: &str) {
        std::fs::remove_file(self.source().join(rel)).expect("remove source");
    }

    fn source(&self) -> PathBuf {
        self.dir.join("src")
    }

    fn db(&self, name: &str) -> PathBuf {
        self.dir.join("db").join(name)
    }

    /// 在 `db` 上接着扫，再与从零建的一份逐项比对。
    fn assert_same_as_clean_build(&self, db: &Path, step: &str) {
        let clean = self.db(&format!("clean-{step}.grafeo"));
        let updated_report = scan(&self.source(), db).expect("incremental build");
        let clean_report = scan(&self.source(), &clean).expect("clean build");
        assert_eq!(contents(db), contents(&clean), "{step}");
        assert_eq!(
            json!(updated_report.diagnostics),
            json!(clean_report.diagnostics),
            "{step}"
        );
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn page(title: &str) -> String {
    json!({
        "version": "4.19.7",
        "sources": [{"id": "src1", "modelType": "dwtable", "path": "$DATA:/shared.tbl"}],
        "canvas": {"id": "canvas", "type": "canvas", "components": [
            {"id": "label", "type": "text", "value": title},
            {"id": "cell", "type": "text", "value": "=src1.amount"}
        ]}
    })
    .to_string()
}

fn table(fields: &[&str]) -> String {
    let dimensions: Vec<Value> = fields
        .iter()
        .map(|name| json!({"name": name, "dataType": "C"}))
        .collect();
    json!({"version": "1.0", "name": "shared", "dimensions": dimensions}).to_string()
}

type Contents = (
    Vec<Node>,
    Vec<String>,
    BTreeMap<String, FileContributionLedger>,
);

/// 图里的节点、边，以及重开后拼回的完整账本。
fn contents(db: &Path) -> Contents {
    let store = open(db);
    let nodes: Vec<Node> = store.iter_nodes().expect("nodes").collect();
    let mut edges = Vec::new();
    for node in &nodes {
        let neighbors = store
            .get_node_edges(&node.id)
            .expect("edges")
            .expect("node");
        edges.extend(
            neighbors
                .outgoing
                .iter()
                .map(|view| json!(view.edge).to_string()),
        );
    }
    let ledgers = store.ownership_ledgers().expect("ledgers").clone();
    (nodes, edges, ledgers)
}

fn record(store: &GrafeoGraphStore, origin: &str) -> Value {
    let text = store
        .test_state_record_value(&format!("origin_file:{origin}"))
        .expect("ledger record");
    serde_json::from_str(&text).expect("record json")
}

#[test]
fn records_hold_only_what_the_graph_does_not_say() {
    let project = Project::new("shape");
    let db = project.db("x.grafeo");
    scan(&project.source(), &db).expect("scan");
    let store = open(&db);

    let page = record(&store, PAGE);
    assert!(
        page.get("edges").is_none(),
        "边都在图里，不该再存一份：{page}"
    );
    let shared: Vec<&str> = page["shared"]
        .as_array()
        .expect("shared")
        .iter()
        .map(|entry| entry["node"]["id"].as_str().expect("id"))
        .collect();
    assert!(
        shared.contains(&"model:data/tables/shared.tbl"),
        "{shared:?}"
    );
    assert!(
        shared.iter().all(|id| !id.contains(PAGE)),
        "页面自己的节点已在图里：{shared:?}"
    );

    let ledger = &store.ownership_ledgers().expect("ledgers")[PAGE];
    assert_eq!(page["graph_edges"], json!(ledger.edges.len()));
    assert!(
        ledger
            .entities
            .iter()
            .any(|entry| entry.node.id == format!("page:{PAGE}"))
    );
    assert_eq!(
        store.test_state_record_value(LEDGER_VERSION).as_deref(),
        Some("2")
    );
}

/// 表被删后它的节点消失，引用它的页面改为报告；表回来后恢复。每一步都等于从零建一遍。
#[test]
fn a_table_leaves_and_returns_with_its_file() {
    let project = Project::new("owner");
    let db = project.db("x.grafeo");
    scan(&project.source(), &db).expect("scan");
    let owner = |db: &Path| {
        let node = open(db).get_node("model:data/tables/shared.tbl");
        node.expect("read").and_then(|node| node.origin_file)
    };
    assert_eq!(owner(&db).as_deref(), Some(TABLE));

    project.remove(TABLE);
    project.assert_same_as_clean_build(&db, "table-removed");
    assert_eq!(owner(&db), None);

    project.remove(PAGE);
    project.assert_same_as_clean_build(&db, "first-page-removed");

    project.write(TABLE, &table(&["amount"]));
    project.assert_same_as_clean_build(&db, "table-back");
    assert_eq!(owner(&db).as_deref(), Some(TABLE));
}

/// 账本里两个文件定义同一个节点：无变化的那一轮照样报告，其中一个重扫后冲突消失。
///
/// 节点 id 含文件路径，扫描自己写不出这种账本，所以直接改记录。
#[test]
fn a_second_definition_in_the_record_is_reported_until_rescanned() {
    let project = Project::new("two-definitions");
    let db = project.db("x.grafeo");
    scan(&project.source(), &db).expect("scan");
    let mut store = open(&db);
    let mut ledgers = store.ownership_ledgers().expect("ledgers").clone();
    let table_node = "model:data/tables/shared.tbl";
    let mut second = ledgers[TABLE]
        .entities
        .iter()
        .find(|entry| entry.node.id == table_node)
        .expect("table definition")
        .clone();
    second.origin_file = PAGE.to_string();
    let entities = &mut ledgers.get_mut(PAGE).expect("page ledger").entities;
    entities.retain(|entry| entry.node.id != table_node);
    entities.push(second);
    entities.sort_by(|left, right| left.node.id.cmp(&right.node.id));
    write_full_records(&mut store, &ledgers);
    store.close().expect("close");

    let conflicts = |report: &metadata_checker::scanner::IndexReportWithDiagnostics| {
        json!(report.diagnostics)
            .as_array()
            .expect("diagnostics")
            .iter()
            .filter(|item| item["code"] == "GRAPH_OWNERSHIP_CONFLICT")
            .count()
    };
    let unchanged = scan(&project.source(), &db).expect("no change");
    assert_eq!((unchanged.report.dirty, conflicts(&unchanged)), (0, 1));

    project.write(PAGE, &page("A2"));
    project.assert_same_as_clean_build(&db, "page-rescanned");
    let rescanned = scan(&project.source(), &db).expect("after rescan");
    assert_eq!(conflicts(&rescanned), 0);
}

/// 把图库改回上一版的样子：每条记录都是整份账本，版本标记为 1。
fn downgrade_to_full_records(db: &Path) {
    let mut store = open(db);
    let ledgers = store.ownership_ledgers().expect("ledgers").clone();
    write_full_records(&mut store, &ledgers);
    store.close().expect("close");
}

fn write_full_records(
    store: &mut GrafeoGraphStore,
    ledgers: &BTreeMap<String, FileContributionLedger>,
) {
    for (origin, ledger) in ledgers {
        let text = serde_json::to_string(ledger).expect("ledger json");
        store
            .test_force_state_record(&format!("origin_file:{origin}"), &text)
            .expect("full record");
    }
    store
        .test_force_state_record(LEDGER_VERSION, "1")
        .expect("old version");
}

#[test]
fn graphs_with_full_records_open_and_are_rewritten_by_the_next_change() {
    let project = Project::new("old-format");
    let db = project.db("x.grafeo");
    let first = scan(&project.source(), &db).expect("scan");
    let before = contents(&db);
    downgrade_to_full_records(&db);
    assert_eq!(contents(&db), before);

    let unchanged = scan(&project.source(), &db).expect("no change on an old graph");
    assert_eq!(unchanged.report.dirty, 0);
    assert_eq!(json!(unchanged.diagnostics), json!(first.diagnostics));
    assert_eq!(
        (unchanged.node_count, unchanged.edge_count),
        (first.node_count, first.edge_count)
    );

    project.write(PAGE, &page("A2"));
    project.assert_same_as_clean_build(&db, "page-changed");
    let store = open(&db);
    assert_eq!(
        store.test_state_record_value(LEDGER_VERSION).as_deref(),
        Some("2")
    );
    // 没改过的文件也换成新格式。
    assert!(record(&store, TABLE).get("graph_nodes").is_some());
}

#[test]
fn a_graph_that_no_longer_matches_its_records_is_rejected_then_rebuilt() {
    let project = Project::new("mismatch");
    let db = project.db("x.grafeo");
    scan(&project.source(), &db).expect("scan");
    let mut store = open(&db);
    store
        .remove_nodes_by_ids(&["comp:app/a.spg|cell".to_string()])
        .expect("remove behind the ledger's back");
    store.close().expect("close");

    let opened = GrafeoGraphStore::open_with_ownership(active_path(&db), &binding());
    let error = opened.err().expect("must not open").to_string();
    assert!(
        error.contains("GRAPH_OWNERSHIP_SCHEMA_STALE") && error.contains(PAGE),
        "{error}"
    );
    // 没有文件变化时也不能绕过核对；源文件都在，这次构建把图恢复完整。
    let report = scan(&project.source(), &db).expect("rebuild");
    assert_eq!(report.report.dirty, report.report.indexed);
    assert!(
        report
            .diagnostics
            .iter()
            .any(|item| item.code == "GRAPH_REBUILT_AFTER_DAMAGE")
    );
    open(&db);
}

#[test]
fn a_build_without_changes_writes_nothing() {
    let project = Project::new("no-change");
    let db = project.db("x.grafeo");
    let first = scan(&project.source(), &db).expect("scan");
    let stamp = || {
        let path = active_path(&db);
        let modified = std::fs::metadata(&path).expect("metadata").modified();
        (
            std::fs::read(&path).expect("read"),
            path,
            modified.expect("mtime"),
        )
    };
    let before = stamp();
    let again = scan(&project.source(), &db).expect("no change");
    assert!(stamp() == before, "图库文件被改写");
    assert_eq!(again.report.unchanged, 3);
    assert_eq!(again.report.dirty, 0);
    assert_eq!(json!(again.diagnostics), json!(first.diagnostics));
    assert_eq!(
        (again.node_count, again.edge_count),
        (first.node_count, first.edge_count)
    );
}

fn node(id: &str, meta: Option<Value>) -> Node {
    Node {
        id: id.to_string(),
        node_type: NodeType::Component,
        path: PAGE.to_string(),
        name: id.to_string(),
        meta,
        origin_file: None,
    }
}

fn edge(to: &str, field_path: &str) -> Edge {
    Edge {
        from: "a".to_string(),
        to: to.to_string(),
        edge_type: EdgeType::DependsOn,
        field_path: Some(field_path.to_string()),
        meta: None,
        origin_file: None,
    }
}

/// 只写差异与清空重写同结果：旧 meta 不残留，过期的边和节点都被删掉，重复写不出重边。
#[test]
fn replacing_a_graph_leaves_exactly_the_given_content() {
    let mut store = GrafeoGraphStore::in_memory().expect("store");
    let old_nodes = [
        node("a", Some(json!({"old": true}))),
        node("b", None),
        node("gone", None),
    ];
    let old_edges = [edge("b", "kept"), edge("b", "stale"), edge("gone", "x")];
    let new_nodes = [
        node("a", None),
        node("b", None),
        node("c", Some(json!({"n": 1}))),
    ];
    let new_edges = [edge("b", "kept"), edge("c", "added")];

    for (nodes, edges) in [
        (&old_nodes, &old_edges[..]),
        (&new_nodes, &new_edges[..]),
        (&new_nodes, &new_edges[..]),
    ] {
        let borrowed: Vec<Cow<'_, Node>> = nodes.iter().map(Cow::Borrowed).collect();
        let edge_refs: Vec<&Edge> = edges.iter().collect();
        assert!(
            store
                .replace_graph(&borrowed, &edge_refs)
                .expect("replace graph")
        );
        let stored: Vec<Node> = store.iter_nodes().expect("nodes").collect();
        assert_eq!(stored, nodes);
        let mut fields: Vec<String> = store
            .get_node_edges("a")
            .expect("edges")
            .expect("node a")
            .outgoing
            .into_iter()
            .filter_map(|view| view.edge.field_path)
            .collect();
        fields.sort();
        let mut wanted: Vec<String> = edges.iter().filter_map(|e| e.field_path.clone()).collect();
        wanted.sort();
        assert_eq!(fields, wanted);
        assert_eq!(store.edge_count().expect("count"), edges.len());
    }
}

/// 引擎 0.5.43 写出的图库：查询直接可用且不改文件，下一次有变化的构建把它换成新格式。
#[test]
fn a_graph_written_by_the_previous_engine_is_read_and_then_converted() {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let old_bytes = std::fs::read(fixtures.join("grafeo_0_5_43_cross_page_project.grafeo"))
        .expect("read old graph");
    let project = Project::new("old-engine");
    for shipped in [PAGE, "app/b.spg", TABLE] {
        project.remove(shipped);
    }
    for name in ["reader_page", "update_writer_page", "writer_page"] {
        let rel = format!("app/{name}.spg");
        let text = std::fs::read_to_string(fixtures.join("cross_page_project").join(&rel))
            .expect("read page");
        project.write(&rel, &text);
    }
    let db = project.db("x.grafeo");
    std::fs::write(&db, &old_bytes).expect("place old graph");

    let count = GrafeoQueryReader::open_active(&db, Some(&binding()))
        .expect("open old graph")
        .query_gql_read_only("MATCH (n:Node) RETURN count(n)", 10)
        .expect("query old graph")
        .to_json();
    assert_eq!(count["rows"], json!([[24]]));
    assert_eq!(std::fs::read(&db).expect("read back"), old_bytes);

    project.write("app/a.spg", &page("A"));
    project.assert_same_as_clean_build(&db, "converted");
    assert_eq!(std::fs::read(&db).expect("read back"), old_bytes);
    let leftovers: Vec<_> = std::fs::read_dir(project.dir.join("db"))
        .expect("list databases")
        .map(|entry| entry.expect("entry").file_name())
        .filter(|name| name.to_string_lossy().ends_with(".pre-0.6"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

/// 跨越多批写入，核对同端点不同元数据、重复事实、自环与重复节点的最后一次覆盖。
/// 只比条数可能看不到两个返回编号被错误交换。
#[test]
fn replacing_large_batches_preserves_each_endpoint_and_parallel_fact_on_reopen() {
    let dir = Project::new("parallel-batches");
    let db = dir.db("many.grafeo");
    let mut nodes = vec![node("a", None)];
    let mut edges = vec![edge("a", "self")];
    for i in 0..1025 {
        let name = format!("b{i:04}");
        nodes.push(node(&name, Some(json!({"n":i}))));
        for source in ["left", "right"] {
            let mut e = edge(&name, "same");
            e.meta = Some(json!({"input_ids":[source], "n":i}));
            e.origin_file = Some(PAGE.to_string());
            edges.push(e);
        }
    }
    let mut store = GrafeoGraphStore::open(&db).unwrap();
    let mut borrowed: Vec<_> = nodes.iter().map(Cow::Borrowed).collect();
    let replacement = node("b0000", None);
    borrowed.push(Cow::Borrowed(&replacement));
    let mut all: Vec<_> = edges.iter().collect();
    // 排序后同一条事实落在不同批次，去重仍必须生效。
    all.extend(std::iter::repeat_n(&edges[0], 1025));
    for _ in 0..2 {
        assert!(store.replace_graph(&borrowed, &all).unwrap());
    }
    store.close().unwrap();
    let mut store = GrafeoGraphStore::open(&db).unwrap();
    nodes[1] = replacement;
    let restored: Vec<_> = store.iter_nodes().unwrap().collect();
    assert_eq!(restored, nodes);
    assert_eq!(store.edge_count().unwrap(), edges.len());
    let facts = || {
        store
            .get_node_edges("a")
            .unwrap()
            .unwrap()
            .outgoing
            .into_iter()
            .map(|item| item.edge)
            .collect::<std::collections::HashSet<_>>()
    };
    assert_eq!(facts(), edges.iter().cloned().collect());
    let keep: Vec<_> = nodes.iter().take(513).map(Cow::Borrowed).collect();
    let subset: Vec<_> = edges.iter().take(1025).step_by(2).collect();
    store.replace_graph(&keep, &subset).unwrap();
    store.close().unwrap();
    let store = GrafeoGraphStore::open_read_only(&db).unwrap();
    assert_eq!(store.node_count().unwrap(), keep.len());
    assert_eq!(store.edge_count().unwrap(), subset.len());
    let actual = store
        .get_node_edges("a")
        .unwrap()
        .unwrap()
        .outgoing
        .into_iter()
        .map(|item| item.edge)
        .collect::<std::collections::HashSet<_>>();
    assert_eq!(actual, subset.into_iter().cloned().collect());
}

/// 同一批次混入坏端点，补齐端点并原样重试，不能留下半批实体或提前登记去重键。
#[test]
fn retrying_a_failed_edge_batch_keeps_its_valid_prefix_exactly_once() {
    let mut store = GrafeoGraphStore::in_memory().unwrap();
    let nodes = [node("a", None), node("b", None), node("missing", None)];
    let borrowed: Vec<_> = nodes.iter().map(Cow::Borrowed).collect();
    let valid = edge("b", "id");
    let missing = edge("missing", "id");
    let batch = [&valid, &valid, &missing];
    assert!(matches!(
        store.replace_graph(&borrowed[..2], &batch),
        Err(metadata_checker::graph_store::GraphStoreError::NotFound { .. })
    ));
    assert_eq!(store.edge_count().unwrap(), 0);
    assert!(store.replace_graph(&borrowed, &batch).unwrap());
    assert_eq!(store.edge_count().unwrap(), 2);
    for id in ["b", "missing"] {
        assert_eq!(store.get_node_edges(id).unwrap().unwrap().incoming.len(), 1);
    }
}
