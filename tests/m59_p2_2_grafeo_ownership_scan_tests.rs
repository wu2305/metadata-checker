//! M59 S2 P2-2：Grafeo ownership 扫描路径接线验收（双后端一致性）。
//!
//! 本包做的事只有一件：让 ownership 扫描在 `.grafeo` 上真的能跑。因此判据不能
//! 停在「不报错了」，而是**两个后端在同一条 ownership 语义下产出同一张图**。
//! 每条用例都同时在 redb 与 grafeo 上执行同一串操作，逐项比对：
//!
//! - 节点集合（id、类型、路径、名字、meta、`origin_file`）；
//! - 边集合（端点、类型、`field_path`、meta、`origin_file`）；
//! - 账本记录（每个源文件的 `entities` / `edges` / `revision`）；
//! - 扫描诊断里的来源冲突结论（`GRAPH_OWNERSHIP_CONFLICT`）。
//!
//! 覆盖：全量首扫、单文件修改/新增/删除、no-op 重复扫描、跨页同名局部模型、
//! 共享物理表。
//!
//! 口径说明：`origin_file` 参与比对——ownership 路径的全部意义就是把事实追溯到
//! 来源文件，漏掉它等于只验了「节点数量对得上」。

#![cfg(all(feature = "cli-local", feature = "grafeo-store"))]

use metadata_checker::graph::{Edge, Node};
use metadata_checker::graph_grafeo::GrafeoGraphStore;
use metadata_checker::graph_redb::GraphDB;
use metadata_checker::graph_store::{
    GraphReadStore, GraphWriteStore, IndexStateStore, OwnershipStore,
};
use metadata_checker::ownership::{FileContributionLedger, ProjectBinding};
use metadata_checker::scanner::IndexReportWithDiagnostics;
use metadata_checker::scanner::indexer::{IndexScanStore, ProjectIndexer};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

// ------------------------------------------------------------------ 夹具

fn unique_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("m59-p2-2-{tag}-{nanos}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create dir");
    dir
}

fn write(project: &Path, rel: &str, content: &str) {
    let path = project.join(rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create parent");
    }
    std::fs::write(&path, content).expect("write fixture");
}

fn binding(tag: &str) -> ProjectBinding {
    ProjectBinding::new(format!("m59-p2-2-{tag}")).expect("binding")
}

/// `dwtable` source：`id` 是页面局部名，`path` 指向物理表。
fn page_with_dwtable(title: &str, source_id: &str, tbl_path: &str) -> String {
    serde_json::json!({
        "version": "4.19.7",
        "theme": "default",
        "params": [],
        "sources": [{"id": source_id, "modelType": "dwtable", "path": tbl_path}],
        "canvas": {
            "id": "canvas",
            "type": "canvas",
            "components": [{"id": "label", "type": "text", "value": title}]
        }
    })
    .to_string()
}

/// 内嵌另一页的页面：产生跨文件 `EmbedsPage` 边与目标页的引用贡献。
fn page_embedding(title: &str, target: &str) -> String {
    serde_json::json!({
        "version": "4.19.7",
        "theme": "default",
        "params": [],
        "referenceResources": [target],
        "sources": [],
        "canvas": {
            "id": "canvas",
            "type": "canvas",
            "components": [
                {"id": "embed1", "type": "embedsuperpage", "resPath": "0"},
                {"id": "label", "type": "text", "value": title}
            ]
        }
    })
    .to_string()
}

fn table_json(name: &str, fields: &[&str]) -> String {
    let dims: Vec<_> = fields
        .iter()
        .map(|f| serde_json::json!({"name": f, "dataType": "C"}))
        .collect();
    serde_json::json!({"version": "1.0", "name": name, "dimensions": dims}).to_string()
}

/// 跨页同名局部模型 + 共享物理表：两条最容易在 ownership 上分叉的场景同时出现。
fn seed_corpus(project: &Path) {
    write(
        project,
        "app/a.spg",
        &page_with_dwtable("A", "src1", "$DATA:/tables/shared.tbl"),
    );
    write(
        project,
        "app/b.spg",
        &page_with_dwtable("B", "src1", "$DATA:/tables/shared.tbl"),
    );
    write(
        project,
        "tables/shared.tbl",
        &table_json("shared", &["col1", "col2"]),
    );
    write(project, "app/c.spg", &page_embedding("C", "a.spg"));
}

// ------------------------------------------------------------------ 快照

/// 一个后端的可观测全貌：图 + 账本 + 侧状态。
///
/// `file_states` 与 `scanner_entries` 是**增量扫描的唯一输入**：两个后端都记错
/// 同一份文件状态时，上面的图比对依然「一致」，但下一轮 diff 会在两个后端上
/// 一起错下去。只比图与账本堵不住这个洞，所以侧状态也进比对。
#[derive(Debug)]
struct StoreFacts {
    nodes: Vec<String>,
    edges: Vec<String>,
    ledgers: Vec<String>,
    file_states: Vec<String>,
    scanner_entries: Vec<String>,
}

/// 图的逐项快照（节点 + 出边），两个入口共用。
///
/// 边只从「节点视角」收集：`collect` 与 `facts_of_plain` 用的是同一份逻辑，
/// 写两遍早晚会漂。
fn graph_lines(store: &impl GraphReadStore) -> (Vec<String>, Vec<String>) {
    let mut nodes: Vec<Node> = store.iter_nodes().expect("iter_nodes").collect();
    nodes.sort_by(|a, b| a.id.cmp(&b.id));
    let mut node_lines = Vec::new();
    let mut edge_lines = Vec::new();
    for node in &nodes {
        node_lines.push(format!(
            "N|{}|{:?}|{}|{}|{}|{}",
            node.id,
            node.node_type,
            node.path,
            node.name,
            serde_json::to_string(&node.meta).expect("node meta"),
            node.origin_file.as_deref().unwrap_or("<none>"),
        ));
        let neighbors = store
            .get_node_edges(&node.id)
            .expect("get_node_edges")
            .expect("node exists");
        for view in neighbors.outgoing {
            let edge: &Edge = &view.edge;
            edge_lines.push(format!(
                "E|{}->{}|{:?}|{}|{}|{}",
                edge.from,
                edge.to,
                edge.edge_type,
                edge.field_path.as_deref().unwrap_or("<none>"),
                serde_json::to_string(&edge.meta).expect("edge meta"),
                edge.origin_file.as_deref().unwrap_or("<none>"),
            ));
        }
    }
    edge_lines.sort();
    (node_lines, edge_lines)
}

/// 侧状态快照（file states + scanner 诊断 entry），两个入口共用。
///
/// 诊断 entry 的读口只在 `IndexScanStore` 上（`IndexStateStore` 没有），所以签名
/// 取 `IndexScanStore`：它已把 `GraphReadStore`/`GraphWriteStore`/`IndexStateStore`
/// 收成 supertrait。
fn side_state_lines(store: &impl IndexScanStore) -> (Vec<String>, Vec<String>) {
    // file_state 逐字段展开：`node_ids` 也要比——只比 hash/size 的话，
    // 「两个后端都把 node_ids 记成空」这类一致地错不会被发现。
    let mut file_state_lines: Vec<String> = store
        .load_file_states()
        .expect("load_file_states")
        .into_iter()
        .map(|(logical_path, state)| {
            let mut node_ids = state.node_ids;
            node_ids.sort();
            format!(
                "F|{}|{}|{}|{}|node_ids=[{}]",
                logical_path,
                state.file_path,
                state.file_hash,
                state.size,
                node_ids.join(",")
            )
        })
        .collect();
    file_state_lines.sort();

    let mut scanner_entries: Vec<(String, String)> = store
        .load_scanner_diagnostic_entries()
        .expect("load_scanner_diagnostic_entries")
        .into_iter()
        .map(|(logical_path, bytes)| (logical_path, String::from_utf8_lossy(&bytes).to_string()))
        .collect();
    scanner_entries.sort();
    let scanner_entry_lines = scanner_entries
        .into_iter()
        .map(|(logical_path, payload)| format!("S|{logical_path}|{payload}"))
        .collect();
    (file_state_lines, scanner_entry_lines)
}

fn collect(
    store: &(impl GraphReadStore + OwnershipStore + IndexScanStore),
) -> (
    Vec<String>,
    Vec<String>,
    Vec<String>,
    Vec<String>,
    Vec<String>,
) {
    let (node_lines, edge_lines) = graph_lines(store);

    let ledgers: &BTreeMap<String, FileContributionLedger> =
        store.ownership_ledgers().expect("ownership 库必须有账本");
    let mut ledger_lines: Vec<String> = ledgers
        .values()
        .map(|ledger| {
            let mut entities: Vec<String> = ledger
                .entities
                .iter()
                .map(|contribution| {
                    format!(
                        "{}|{:?}|{}",
                        contribution.node.id, contribution.kind, contribution.origin_file
                    )
                })
                .collect();
            entities.sort();
            let mut edges: Vec<String> = ledger
                .edges
                .iter()
                .map(|contribution| {
                    format!(
                        "{}->{}|{:?}|{}",
                        contribution.edge.from,
                        contribution.edge.to,
                        contribution.edge.edge_type,
                        contribution.origin_file
                    )
                })
                .collect();
            edges.sort();
            format!(
                "{}|rev={}|entities=[{}]|edges=[{}]",
                ledger.origin_file,
                ledger.revision,
                entities.join(","),
                edges.join(",")
            )
        })
        .collect();
    ledger_lines.sort();

    let (file_state_lines, scanner_entry_lines) = side_state_lines(store);
    (
        node_lines,
        edge_lines,
        ledger_lines,
        file_state_lines,
        scanner_entry_lines,
    )
}

/// 未启用 ownership 的普通库的可观测事实：只收图与侧状态。
///
/// `ledgers` 恒为空——`facts_of` 要求 `ownership_ledgers()` 存在，普通库返回
/// `None` 会 panic，所以不能直接复用它。结构体复用是为了让「被拒前后」的比对
/// 直接复用同一批断言口径。
fn facts_of_plain(store: &impl IndexScanStore) -> StoreFacts {
    let (nodes, edges) = graph_lines(store);
    let (file_states, scanner_entries) = side_state_lines(store);
    StoreFacts {
        nodes,
        edges,
        ledgers: Vec::new(),
        file_states,
        scanner_entries,
    }
}

/// 一个后端的全部可观测事实，两后端走同一份 [`collect`]。
fn facts_of(store: &(impl GraphReadStore + OwnershipStore + IndexScanStore)) -> StoreFacts {
    let (nodes, edges, ledgers, file_states, scanner_entries) = collect(store);
    StoreFacts {
        nodes,
        edges,
        ledgers,
        file_states,
        scanner_entries,
    }
}

// ------------------------------------------------------------------ 双后端驱动器

/// 当前生效的图库文件：扫描写候选文件再切换指针，`db` 路径本身不是图库。
fn active_path(db: &Path) -> PathBuf {
    let pointer = metadata_checker::grafeo_generation::ActivePointer::for_database(db);
    metadata_checker::grafeo_generation::reopen_complete_grafeo_candidate(&pointer)
        .expect("active generation")
}

/// 一对同内容、同绑定、同步数的后端，操作必须成对施加。
struct Pair {
    project: PathBuf,
    redb_path: PathBuf,
    grafeo_path: PathBuf,
    binding: ProjectBinding,
}

impl Pair {
    fn new(tag: &str) -> Self {
        let dir = unique_dir(tag);
        let project = dir.join("project");
        std::fs::create_dir_all(&project).expect("create project");
        Self {
            redb_path: dir.join("graph.graphdb"),
            grafeo_path: dir.join("graph.grafeo"),
            project,
            binding: binding(tag),
        }
    }

    fn write(&self, rel: &str, content: &str) {
        write(&self.project, rel, content);
    }

    fn remove(&self, rel: &str) {
        std::fs::remove_file(self.project.join(rel)).expect("remove fixture");
    }

    fn redb_scan_with_diagnostics(&self) -> IndexReportWithDiagnostics {
        ProjectIndexer::scan_with_diagnostics_for_project(
            &self.project,
            &self.redb_path,
            &self.binding,
        )
        .expect("redb ownership scan")
    }

    fn grafeo_scan_with_diagnostics(&self) -> IndexReportWithDiagnostics {
        ProjectIndexer::scan_with_diagnostics_for_project(
            &self.project,
            &self.grafeo_path,
            &self.binding,
        )
        .expect("grafeo ownership scan")
    }

    /// 两个后端各扫一轮，返回诊断码集合（用于比对冲突结论）与报告口径。
    fn scan_both(&self) -> (Vec<String>, Vec<String>) {
        let redb = self.redb_scan_with_diagnostics();
        let grafeo = self.grafeo_scan_with_diagnostics();

        assert_eq!(
            redb.report.indexed, grafeo.report.indexed,
            "文件口径必须一致"
        );
        assert_eq!(redb.report.dirty, grafeo.report.dirty);
        assert_eq!(redb.report.deleted, grafeo.report.deleted);
        assert_eq!(redb.node_count, grafeo.node_count);
        assert_eq!(redb.edge_count, grafeo.edge_count);

        (diagnostic_codes(&redb), diagnostic_codes(&grafeo))
    }

    /// 重开两个库并比对全貌（图 + 账本 + 侧状态）。
    ///
    /// 比对前显式 `close()` 掉 grafeo 句柄：不关就等于在同一进程里复用上一次的
    /// 内存缓存，落盘 / 关闭边界根本没被穿过——「写进去没落盘」这类问题会被
    /// 缓存掩盖成通过。redb 每个入口自己开事务、没有常驻句柄，不需要这一步。
    fn assert_identical_after_reopen(&self, step: &str) {
        let grafeo = GrafeoGraphStore::open_read_only_with_ownership(
            &active_path(&self.grafeo_path),
            &self.binding,
        )
        .expect("reopen grafeo bound");
        let grafeo_facts = facts_of(&grafeo);
        grafeo.close().expect("close grafeo handle");

        let redb = GraphDB::open_readonly_with_ownership(&self.redb_path, &self.binding)
            .expect("reopen redb bound");
        let redb_facts = facts_of(&redb);

        assert_eq!(
            redb_facts.nodes, grafeo_facts.nodes,
            "[{step}] 节点集合（含 meta/origin_file）必须一致"
        );
        assert_eq!(
            redb_facts.edges, grafeo_facts.edges,
            "[{step}] 边集合（含 meta/origin_file）必须一致"
        );
        assert_eq!(
            redb_facts.ledgers, grafeo_facts.ledgers,
            "[{step}] 账本记录（entities/edges/revision）必须一致"
        );
        assert_eq!(
            redb_facts.file_states, grafeo_facts.file_states,
            "[{step}] file states（含 node_ids）必须一致"
        );
        assert_eq!(
            redb_facts.scanner_entries, grafeo_facts.scanner_entries,
            "[{step}] scanner 诊断侧状态必须一致"
        );
        assert!(
            !redb_facts.nodes.is_empty(),
            "[{step}] 扫描必须产出节点，空图上的「一致」没有意义"
        );
        assert!(
            !redb_facts.file_states.is_empty(),
            "[{step}] file states 必须落盘，空侧状态上的「一致」没有意义"
        );
    }
}

fn diagnostic_codes(with: &IndexReportWithDiagnostics) -> Vec<String> {
    let mut codes: Vec<String> = with
        .diagnostics
        .iter()
        .map(|diagnostic| diagnostic.code.clone())
        .collect();
    codes.sort();
    codes.dedup();
    codes
}

/// 冲突诊断的逐项指纹：`(code, node_id, count)`。
///
/// 只比裸 `code` 太弱——冲突落在**哪个**节点、聚合了**几个**来源，恰恰是
/// 择一规则要不要报警的判据。两后端在计数或节点上分叉时，裸 code 集合依然
/// 一致，比对就白做了。
fn conflict_fingerprints(with: &IndexReportWithDiagnostics) -> Vec<String> {
    let mut prints: Vec<String> = with
        .diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.code == "GRAPH_OWNERSHIP_CONFLICT")
        .map(|diagnostic| {
            format!(
                "{}|{}|{}",
                diagnostic.code,
                diagnostic.location.node_id.as_deref().unwrap_or("<none>"),
                diagnostic.count.unwrap_or(0)
            )
        })
        .collect();
    prints.sort();
    prints
}

// ------------------------------------------------------------------ 用例

/// 全量首扫：空库上跑 ownership 扫描，两后端必须产出同一张图与同一份账本。
#[test]
fn ownership_full_scan_matches_across_backends() {
    let pair = Pair::new("full");
    seed_corpus(&pair.project);
    let (redb_codes, grafeo_codes) = pair.scan_both();
    assert_eq!(redb_codes, grafeo_codes, "诊断码集合必须一致");
    pair.assert_identical_after_reopen("全量首扫");
}

/// no-op 重复扫描：文件没动时第二轮不得改动图与账本，两后端同样一致。
#[test]
fn ownership_noop_rescan_matches_across_backends() {
    let pair = Pair::new("noop");
    seed_corpus(&pair.project);
    pair.scan_both();
    pair.assert_identical_after_reopen("首扫后");

    for round in 1..=2 {
        let (redb_codes, grafeo_codes) = pair.scan_both();
        assert_eq!(redb_codes, grafeo_codes);
        pair.assert_identical_after_reopen(&format!("no-op 第 {round} 轮"));
    }
}

/// 单文件增量：修改 / 新增 / 删除各跑一轮，每轮后两后端必须一致。
///
/// 三件事分开验而不是一轮做完：合并成一轮时，若两后端都在同一处漏掉同一个
/// 变更，比对依然会「一致地错」。分开施加时每轮只推进一步，差分的落点才有
/// 可归因的单一步骤。
#[test]
fn ownership_incremental_modify_add_delete_matches_across_backends() {
    let pair = Pair::new("incremental");
    seed_corpus(&pair.project);
    pair.scan_both();
    pair.assert_identical_after_reopen("首扫后");

    // 1) 修改：改页面 A 的局部 source 名与组件文案。
    pair.write(
        "app/a.spg",
        &page_with_dwtable("A2", "src2", "$DATA:/tables/shared.tbl"),
    );
    pair.scan_both();
    pair.assert_identical_after_reopen("单文件修改后");

    // 2) 新增：新页面引用共享物理表，同时新增一张表。
    pair.write(
        "app/d.spg",
        &page_with_dwtable("D", "src1", "$DATA:/tables/extra.tbl"),
    );
    pair.write("tables/extra.tbl", &table_json("extra", &["id", "amount"]));
    pair.scan_both();
    pair.assert_identical_after_reopen("新增文件后");

    // 3) 删除：删掉刚新增的两个文件，图与账本都要回到「不含它们」的形态。
    pair.remove("app/d.spg");
    pair.remove("tables/extra.tbl");
    pair.scan_both();
    pair.assert_identical_after_reopen("删除文件后");
}

/// 跨页同名局部模型 + 共享物理表：ownership 身份隔离必须在两后端上同样成立。
///
/// 这条单独钉独立预期，而不是只做两后端比对：如果两个后端都把跨页同名局部
/// 模型塌成一个节点，比对仍然通过，但语义已经错了。所以先断言形态，再比对。
#[test]
fn cross_page_local_models_and_shared_table_match_across_backends() {
    let pair = Pair::new("cross-page");
    seed_corpus(&pair.project);
    pair.scan_both();

    let redb = GraphDB::open_readonly_with_ownership(&pair.redb_path, &pair.binding)
        .expect("reopen redb bound");
    let grafeo = GrafeoGraphStore::open_read_only_with_ownership(
        &active_path(&pair.grafeo_path),
        &pair.binding,
    )
    .expect("reopen grafeo bound");

    for (label, node_of) in [
        (
            "redb",
            &(|id: &str| GraphReadStore::get_node(&redb, id).expect("get node"))
                as &dyn Fn(&str) -> Option<Node>,
        ),
        ("grafeo", &|id: &str| {
            GraphReadStore::get_node(&grafeo, id).expect("get node")
        }),
    ] {
        let local_a = node_of("model:app/a.spg|src1")
            .unwrap_or_else(|| panic!("[{label}] 页面 A 的局部 src1 必须存在"));
        let local_b = node_of("model:app/b.spg|src1")
            .unwrap_or_else(|| panic!("[{label}] 页面 B 的局部 src1 必须存在"));
        assert_ne!(local_a.id, local_b.id, "[{label}] 跨页同名必须是两个节点");
        assert_eq!(
            local_a.origin_file.as_deref(),
            Some("app/a.spg"),
            "[{label}]"
        );
        assert_eq!(
            local_b.origin_file.as_deref(),
            Some("app/b.spg"),
            "[{label}]"
        );
        // 共享物理表恒全局，且必须真的存在（不是被局部模型取代）。
        let physical = node_of("model:shared")
            .unwrap_or_else(|| panic!("[{label}] 共享物理表 model:shared 必须存在"));
        assert_eq!(physical.node_type, metadata_checker::graph::NodeType::Model);
    }

    pair.assert_identical_after_reopen("跨页同名 + 共享物理表");

    // 账本层面：页面 A/B 各持自己的局部实体，物理表由 tbl 文件定义。
    let ledgers = grafeo.ownership_ledgers().expect("grafeo 账本必须存在");
    let a_entities: Vec<&str> = ledgers["app/a.spg"]
        .entities
        .iter()
        .map(|contribution| contribution.node.id.as_str())
        .collect();
    assert!(
        a_entities.contains(&"model:app/a.spg|src1"),
        "页面 A 的账本必须持有自己的局部模型：{a_entities:?}"
    );
    assert!(
        !a_entities.contains(&"model:app/b.spg|src1"),
        "页面 A 的账本不得持有页面 B 的局部模型：{a_entities:?}"
    );

    let redb_ledgers = redb.ownership_ledgers().expect("redb 账本必须存在");
    let redb_a_entities: Vec<&str> = redb_ledgers["app/a.spg"]
        .entities
        .iter()
        .map(|contribution| contribution.node.id.as_str())
        .collect();
    assert_eq!(a_entities, redb_a_entities, "两后端的账本内容必须一致");
}

/// 合法空的文件状态不是读故障，普通扫描和不绑定的候选准备仍可冷启动。
#[test]
fn empty_redb_file_state_is_valid_for_ordinary_scan_and_prepare() {
    const A: &str = "a.tbl";
    let pair = Pair::new("empty-file-state-ordinary");
    pair.write(A, &table_json("a", &["value"]));
    let store = GraphDB::open(&pair.redb_path).expect("initialize empty tables");
    assert_eq!(store.load_file_states().unwrap().is_empty(), true);
    drop(store);

    let prepared = ProjectIndexer::prepare(&pair.project, &pair.redb_path).unwrap();
    assert_eq!(prepared.commit.file_states.contains_key(A), true);
    drop(prepared);
    let store = GraphDB::open_readonly(&pair.redb_path).unwrap();
    assert_eq!(store.load_file_states().unwrap().is_empty(), true);
    drop(store);

    let scan = ProjectIndexer::scan_with_diagnostics(&pair.project, &pair.redb_path).unwrap();
    assert_eq!((scan.report.dirty, scan.report.deleted), (1, 0));
    std::fs::remove_dir_all(pair.project.parent().unwrap()).unwrap();
}

/// 损坏的来源状态不能把已删除的文件留在图里并把扫描标为成功。
#[test]
fn unreadable_redb_file_state_stops_scan_and_prepare_before_mutation() {
    const A: &str = "a.tbl";
    const B: &str = "b.tbl";
    const BAD: &[u8] = b"{broken";
    const STATES: redb::TableDefinition<&str, Vec<u8>> = redb::TableDefinition::new("file_states");

    fn read_state(db_path: &Path) -> Vec<u8> {
        use redb::ReadableDatabase as _;

        let db = redb::Database::open(db_path).unwrap();
        let txn = db.begin_read().unwrap();
        let table = txn.open_table(STATES).unwrap();
        table.get(A).unwrap().unwrap().value()
    }

    fn write_state(db_path: &Path, bytes: Vec<u8>) {
        let db = redb::Database::open(db_path).unwrap();
        let txn = db.begin_write().unwrap();
        {
            let mut table = txn.open_table(STATES).unwrap();
            table.insert(A, bytes).unwrap();
        }
        txn.commit().unwrap();
    }

    let pair = Pair::new("corrupt-file-state-ownership");
    pair.write(A, &table_json("a", &["value"]));
    pair.write(B, &table_json("b", &["value"]));
    pair.redb_scan_with_diagnostics();
    let before = GraphDB::open_readonly_with_ownership(&pair.redb_path, &pair.binding).unwrap();
    let diagnostics_before = before.load_scanner_diagnostic_entries().unwrap();
    drop(before);
    let good = read_state(&pair.redb_path);
    write_state(&pair.redb_path, BAD.to_vec());
    pair.remove(A);

    let scan = ProjectIndexer::scan_with_diagnostics_for_project(
        &pair.project,
        &pair.redb_path,
        &pair.binding,
    )
    .err()
    .expect("scan must reject unreadable state");
    let prepare =
        ProjectIndexer::prepare_for_project(&pair.project, &pair.redb_path, &pair.binding)
            .err()
            .expect("prepare must reject unreadable state");
    for error in [scan, prepare] {
        let error = format!("{error:#}");
        assert_eq!(
            error.contains("Failed to decode file state for a.tbl"),
            true,
            "{error}"
        );
    }
    assert_eq!(read_state(&pair.redb_path).as_slice(), BAD);
    let after = GraphDB::open_readonly_with_ownership(&pair.redb_path, &pair.binding).unwrap();
    assert_eq!(
        after.load_scanner_diagnostic_entries().unwrap(),
        diagnostics_before
    );
    assert_eq!(after.get_node("model:a").is_some(), true);
    assert_eq!(after.get_node("model:b").is_some(), true);
    assert_eq!(after.ownership_ledgers().unwrap().contains_key(A), true);
    assert_eq!(after.ownership_ledgers().unwrap().contains_key(B), true);
    drop(after);

    // 使用原始文件状态作对照：同一个真实删除应撤销 A，保留 B。
    write_state(&pair.redb_path, good);
    let report = pair.redb_scan_with_diagnostics();
    assert_eq!((report.report.dirty, report.report.deleted), (0, 1));
    let after = GraphDB::open_readonly_with_ownership(&pair.redb_path, &pair.binding).unwrap();
    assert_eq!(after.get_node("model:a").is_none(), true);
    assert_eq!(after.get_node("model:b").is_some(), true);
    assert_eq!(after.ownership_ledgers().unwrap().contains_key(A), false);
    assert_eq!(after.ownership_ledgers().unwrap().contains_key(B), true);
    drop(after);
    std::fs::remove_dir_all(pair.project.parent().unwrap()).unwrap();
}

/// 来源冲突：同一物理模型 id 被两个源文件同时定义为 Definition ⇒ 两后端都必须
/// 报 `GRAPH_OWNERSHIP_CONFLICT`，且 no-op 轮仍然报（冲突是持久状态，不是一次性
/// 扫描告警）。
///
/// 构造方式：`.tbl` 的主模型 id 取**文件 stem**，所以不同目录下的同名 stem
/// （`tables/v1/dup.tbl` 与 `tables/v2/dup.tbl`）会产出同一个 `model:dup`，
/// 但它们的 logical_path 不同——于是两个来源都声明自己是 `model:dup` 的
/// Definition。
#[test]
fn ownership_conflict_is_reported_on_both_backends_and_persists() {
    let pair = Pair::new("conflict");
    pair.write("tables/v1/dup.tbl", &table_json("dup", &["a"]));
    pair.write("tables/v2/dup.tbl", &table_json("dup", &["b"]));

    let (redb_codes, grafeo_codes) = pair.scan_both();
    assert_eq!(redb_codes, grafeo_codes, "冲突结论必须一致");
    assert!(
        grafeo_codes
            .iter()
            .any(|code| code == "GRAPH_OWNERSHIP_CONFLICT"),
        "grafeo 必须报来源冲突，实际：{grafeo_codes:?}"
    );
    // 逐项比对 (code, node_id, count)：冲突落在 model:dup 上、聚合 2 个来源，
    // 两后端都必须给出同一份结论。裸 code 集合对不上这个粒度。
    let expected = vec!["GRAPH_OWNERSHIP_CONFLICT|model:dup|2".to_string()];
    assert_eq!(
        conflict_fingerprints(&pair.redb_scan_with_diagnostics()),
        expected,
        "redb 冲突指纹必须精确到 (code, node_id, count)"
    );
    assert_eq!(
        conflict_fingerprints(&pair.grafeo_scan_with_diagnostics()),
        expected,
        "grafeo 冲突指纹必须精确到 (code, node_id, count)"
    );
    pair.assert_identical_after_reopen("冲突场景");

    // no-op 轮：文件没动，冲突仍然在——只报「本轮重建产出的冲突」会在这里丢。
    let (redb_again, grafeo_again) = pair.scan_both();
    assert_eq!(redb_again, grafeo_again);
    assert!(
        grafeo_again
            .iter()
            .any(|code| code == "GRAPH_OWNERSHIP_CONFLICT"),
        "no-op 轮必须继续报来源冲突，实际：{grafeo_again:?}"
    );
}

/// 未绑定 / 错绑定入口在灰度后仍被拒：接线不得顺手把 P2-1 闸门绕掉。
#[test]
fn ownership_scan_keeps_binding_gate_on_grafeo() {
    let pair = Pair::new("gate");
    seed_corpus(&pair.project);
    ProjectIndexer::scan_with_diagnostics_for_project(
        &pair.project,
        &pair.grafeo_path,
        &pair.binding,
    )
    .expect("grafeo ownership scan");

    let unbound = ProjectIndexer::scan_with_diagnostics(&pair.project, &pair.grafeo_path)
        .expect_err("未绑定入口必须拒载");
    assert!(
        format!("{unbound:#}").contains("GRAPH_PROJECT_BINDING_REQUIRED"),
        "期望未绑定拒载，实际：{unbound:#}"
    );

    let intruder = ProjectBinding::new("another-project").expect("binding");
    let mismatch = ProjectIndexer::scan_with_diagnostics_for_project(
        &pair.project,
        &pair.grafeo_path,
        &intruder,
    )
    .expect_err("错绑定入口必须拒载");
    assert!(
        format!("{mismatch:#}").contains("GRAPH_PROJECT_BINDING_MISMATCH"),
        "期望绑定不匹配，实际：{mismatch:#}"
    );

    // 拒载之后库内容一个字节没动：重开仍与原绑定一致，且图非空。
    // 只比节点数不够——「图没清、但账本被改写」同样是通过不了的损坏。
    let before = {
        let opened = GrafeoGraphStore::open_read_only_with_ownership(
            &active_path(&pair.grafeo_path),
            &pair.binding,
        )
        .expect("reopen bound");
        let facts = facts_of(&opened);
        opened.close().expect("close grafeo handle");
        facts
    };
    assert!(!before.nodes.is_empty(), "被拒载的扫描不得清空库");
    // 再拒一次，然后逐项比对内容没变。
    let _ = ProjectIndexer::scan_with_diagnostics(&pair.project, &pair.grafeo_path)
        .expect_err("未绑定入口必须拒载");
    let after = {
        let opened = GrafeoGraphStore::open_read_only_with_ownership(
            &active_path(&pair.grafeo_path),
            &pair.binding,
        )
        .expect("reopen bound");
        let facts = facts_of(&opened);
        opened.close().expect("close grafeo handle");
        facts
    };
    assert_eq!(before.nodes, after.nodes, "拒载不得改动节点");
    assert_eq!(before.edges, after.edges, "拒载不得改动边");
    assert_eq!(before.ledgers, after.ledgers, "拒载不得改动账本");
    assert_eq!(
        before.file_states, after.file_states,
        "拒载不得改动 file states"
    );
    assert_eq!(
        before.scanner_entries, after.scanner_entries,
        "拒载不得改动 scanner 诊断侧状态"
    );
}

/// 扫描入口级回归：所有权扫描拒载**未带 marker 的非空普通 `.grafeo` 库**。
///
/// 为什么非要在入口层验：落盘层（P2-1）与扫描入口（P2-2）是两段代码，
/// 前者拒绝不代表后者不会绕过。这里先造一个「有节点、但一个 ownership marker
/// 都没有」的普通库，再用 `scan_with_diagnostics_for_project` 走真正的扫描入口，
/// 断言：
/// 1. 返回错误带 `GRAPH_OWNERSHIP_SCHEMA_STALE`（不是别的失败，也不是静默通过）；
/// 2. 原库内容逐项完好（节点 / 边 / file states 一条不少、一条没变）；
/// 3. 没有写入任何 ownership marker——被拒的扫描不得把普通库「就地认领」成
///    自己的项目库。
#[test]
fn scan_entry_rejects_non_empty_plain_grafeo_library() {
    let pair = Pair::new("no-marker");
    seed_corpus(&pair.project);

    // 普通未绑定入口打开（空库会初始化，但**不写**任何 ownership marker），
    // 写两个节点进去，做成「非空且无 marker」的库。
    let plain_node = metadata_checker::graph::Node {
        id: "plain:component".to_string(),
        node_type: metadata_checker::graph::NodeType::Component,
        path: "plain/component".to_string(),
        name: "plain".to_string(),
        meta: None,
        origin_file: None,
    };
    {
        let mut store = GrafeoGraphStore::open(&pair.grafeo_path).expect("open plain grafeo");
        GraphWriteStore::upsert_node(&mut store, plain_node.clone()).expect("upsert plain node");
        store.close().expect("close plain grafeo");
    }
    let before = {
        let opened = GrafeoGraphStore::open(&pair.grafeo_path).expect("reopen plain grafeo");
        let facts = facts_of_plain(&opened);
        opened.close().expect("close plain grafeo");
        facts
    };
    assert!(
        !before.nodes.is_empty(),
        "普通库必须先是非空的，才有拒绝的意义"
    );

    let error = ProjectIndexer::scan_with_diagnostics_for_project(
        &pair.project,
        &pair.grafeo_path,
        &pair.binding,
    )
    .expect_err("ownership 扫描必须拒载无 marker 的普通库");
    assert!(
        format!("{error:#}").contains("GRAPH_OWNERSHIP_SCHEMA_STALE"),
        "期望 GRAPH_OWNERSHIP_SCHEMA_STALE，实际：{error:#}"
    );

    // 原库完好：逐项比对（节点含 meta / origin_file，边、file states 全数）。
    let after = {
        let opened = GrafeoGraphStore::open(&pair.grafeo_path).expect("reopen plain grafeo");
        let facts = facts_of_plain(&opened);
        opened.close().expect("close plain grafeo");
        facts
    };
    assert_eq!(before.nodes, after.nodes, "拒载不得改动普通库的节点");
    assert_eq!(before.edges, after.edges, "拒载不得改动普通库的边");
    assert_eq!(
        before.file_states, after.file_states,
        "拒载不得改动普通库的 file states"
    );

    // 用既有 ownership 入口再开一次：能开成功就说明 marker 被写进去了。
    match GrafeoGraphStore::open_read_only_with_ownership(&pair.grafeo_path, &pair.binding) {
        Ok(store) => {
            store.close().expect("close");
            panic!("被拒的扫描不得给普通库写入 ownership marker");
        }
        Err(error) => assert!(
            format!("{error:#}").contains("GRAPH_OWNERSHIP_SCHEMA_STALE"),
            "期望仍无 marker，实际：{error:#}"
        ),
    }
}

/// `prepare` 在 `.grafeo` 上仍 fail-closed（P2-3 的范围，本包不碰）。
#[test]
fn prepare_still_fails_closed_on_grafeo() {
    let pair = Pair::new("prepare");
    seed_corpus(&pair.project);
    let error = match ProjectIndexer::prepare(&pair.project, &pair.grafeo_path) {
        Ok(_) => panic!("候选 prepare 必须在 .grafeo 上失败"),
        Err(error) => error,
    };
    assert!(format!("{error:#}").contains("GRAPH_BACKEND_UNSUPPORTED"));
}

#[test]
fn embedded_dataflows_keep_distinct_declared_table_paths_after_reopen() {
    use metadata_checker::graph::EdgeType;
    use serde_json::json;

    const PAGE: &str = "app/decl.spg";
    const INPUTS: [(&str, &str, &str); 2] = [
        ("source_a", "$DATA:/a/users.tbl", "data/tables/a/users.tbl"),
        ("source_b", "$DATA:/b/users.tbl", "data/tables/b/users.tbl"),
    ];

    let pair = Pair::new("embedded-declared-table-paths");
    let sources: Vec<_> = INPUTS
        .iter()
        .map(|(id, reference, _)| {
            json!({
                "id": id,
                "modelType": "dataflow",
                "content": {
                    "version": "1.0",
                    "properties": {"modelDataType": "DataFlow"},
                    "dataFlow": {"nodes": {"input": {
                        "id": "input",
                        "type": "ModelTable",
                        "moduleTablePath": reference
                    }}}
                }
            })
        })
        .collect();
    pair.write(
        PAGE,
        &json!({
            "version": "4.19.0",
            "sources": sources,
            "canvas": {"id": "canvas", "type": "canvas", "components": []}
        })
        .to_string(),
    );
    for (_, _, path) in INPUTS {
        pair.write(
            path,
            &json!({
                "version": "1.0",
                "properties": {"dbTableName": "users"},
                "dimensions": [{"name": "标识", "dbfield": "ID", "dataType": "C"}]
            })
            .to_string(),
        );
    }
    let _ = pair.scan_both();

    fn assert_paths(graph: &impl GraphReadStore) {
        for (source, reference, _) in INPUTS {
            let model = format!("model:{PAGE}|{source}");
            let neighbors = graph
                .get_node_edges(&model)
                .expect("read source model")
                .expect("page-local source model");
            let input_edges: Vec<_> = neighbors
                .outgoing
                .iter()
                .filter(|view| view.edge.edge_type == EdgeType::DataflowInput)
                .map(|view| {
                    (
                        view.edge.from.as_str(),
                        view.edge.field_path.as_deref(),
                        view.edge.origin_file.as_deref(),
                    )
                })
                .collect();
            // 这条边保留声明；它不证明同名表已正确解析。
            assert_eq!(
                input_edges,
                vec![(model.as_str(), Some(reference), Some(PAGE))],
                "{model}"
            );
        }
    }

    let redb =
        GraphDB::open_readonly_with_ownership(&pair.redb_path, &pair.binding).expect("reopen redb");
    assert_paths(&redb);
    let grafeo = GrafeoGraphStore::open_read_only_with_ownership(
        &active_path(&pair.grafeo_path),
        &pair.binding,
    )
    .expect("reopen grafeo");
    assert_paths(&grafeo);
    grafeo.close().expect("close grafeo");
}

/// 重开同时校验图与侧状态，覆盖实际落盘边界。
fn reopen_pair(pair: &Pair) -> [StoreFacts; 2] {
    let redb =
        GraphDB::open_readonly_with_ownership(&pair.redb_path, &pair.binding).expect("reopen redb");
    let grafeo = GrafeoGraphStore::open_read_only_with_ownership(
        &active_path(&pair.grafeo_path),
        &pair.binding,
    )
    .expect("reopen grafeo");
    let facts = [facts_of(&redb), facts_of(&grafeo)];
    grafeo.close().expect("close grafeo");
    facts
}

/// 不只比较两端：重试必须仍脏，真正没有改动的轮次必须安静。
fn scan_expect_changes(
    pair: &Pair,
    dirty: usize,
    deleted: usize,
) -> [IndexReportWithDiagnostics; 2] {
    let reports = [
        pair.redb_scan_with_diagnostics(),
        pair.grafeo_scan_with_diagnostics(),
    ];
    for result in &reports {
        assert_eq!(result.report.dirty, dirty);
        assert_eq!(result.report.deleted, deleted);
    }
    reports
}

/// 即使关系不变，冲突诊断更新和来源账本也必须落盘。
#[test]
fn unchanged_graph_does_not_hide_added_or_removed_definition_conflict() {
    let pair = Pair::new("same-graph-conflict");
    let table = table_json("dup", &[]);
    let conflict = ["GRAPH_OWNERSHIP_CONFLICT|model:dup|2".to_string()];
    pair.write("a/dup.tbl", &table);
    scan_expect_changes(&pair, 1, 0);
    let before = reopen_pair(&pair);
    for original in &before {
        assert_eq!(original.nodes.len(), 1);
        assert!(original.nodes[0].starts_with("N|model:dup|Model|a/dup.tbl|"));
        assert_eq!(original.ledgers.len(), 1);
        assert_eq!(original.file_states.len(), 1);
    }
    pair.write("b/dup.tbl", &table);
    for dirty in [1, 0] {
        for result in scan_expect_changes(&pair, dirty, 0) {
            assert_eq!(conflict_fingerprints(&result), conflict);
        }
        for (current, original) in reopen_pair(&pair).iter().zip(&before) {
            assert_eq!(current.nodes, original.nodes);
            assert_eq!(current.edges, original.edges);
            assert_eq!(current.ledgers.len(), 2);
            assert!(current.ledgers[1].starts_with("b/dup.tbl|"));
            assert_eq!(current.file_states.len(), 2);
            assert!(current.file_states[1].starts_with("F|b/dup.tbl|b/dup.tbl|"));
        }
    }
    pair.remove("b/dup.tbl");
    for result in scan_expect_changes(&pair, 0, 1) {
        assert!(conflict_fingerprints(&result).is_empty());
    }
    for (current, original) in reopen_pair(&pair).iter().zip(&before) {
        assert_eq!(current.nodes, original.nodes);
        assert_eq!(current.edges, original.edges);
        assert_eq!(current.ledgers, original.ledgers);
        assert_eq!(current.file_states, original.file_states);
        assert_eq!(current.scanner_entries, original.scanner_entries);
    }
}

/// 从持久化诊断的计数验证失败状态，不依赖渲染后的诊断码。
fn has_persisted_parse_failure(facts: &StoreFacts, source: &str) -> bool {
    let prefix = format!("S|{source}|");
    facts
        .scanner_entries
        .iter()
        .filter_map(|entry| entry.strip_prefix(&prefix))
        .any(|payload| {
            let entry: serde_json::Value = serde_json::from_str(payload).expect("scanner entry");
            entry["parse_failed"].as_u64() == Some(1)
        })
}

#[test]
fn malformed_revision_keeps_last_good_facts_and_retryable_state() {
    let pair = Pair::new("last-good-graph");
    let source = "data/only.tbl";
    let table = table_json("only", &["id"]);
    let parse_code = "SCANNER_FILE_PARSE_FAILED";
    pair.write(source, &table);
    scan_expect_changes(&pair, 1, 0);
    let before = reopen_pair(&pair);
    for original in &before {
        assert_eq!(original.edges.len(), 1);
        assert!(original.edges[0].starts_with("E|model:only->field:only.id|Contains|"));
        assert_eq!(original.ledgers.len(), 1);
        assert_eq!(original.file_states.len(), 1);
    }
    pair.write(source, "{broken");
    for _ in 0..2 {
        for result in scan_expect_changes(&pair, 1, 0) {
            assert!(
                result
                    .diagnostics
                    .iter()
                    .any(|item| item.code == parse_code)
            );
        }
        for (current, original) in reopen_pair(&pair).iter().zip(&before) {
            assert_eq!(current.nodes, original.nodes);
            assert_eq!(current.edges, original.edges);
            assert_eq!(current.ledgers, original.ledgers);
            assert_eq!(current.file_states, original.file_states);
            assert!(has_persisted_parse_failure(current, source));
        }
    }
    pair.write(source, &table);
    for result in scan_expect_changes(&pair, 0, 0) {
        assert!(
            !result
                .diagnostics
                .iter()
                .any(|item| item.code == parse_code)
        );
    }
    for (current, original) in reopen_pair(&pair).iter().zip(&before) {
        assert_eq!(current.nodes, original.nodes);
        assert_eq!(current.edges, original.edges);
        assert_eq!(current.ledgers, original.ledgers);
        assert_eq!(current.file_states, original.file_states);
        assert!(!has_persisted_parse_failure(current, source));
    }
}

/// 空白编辑不动图，但账本版本必须与新文件指纹同步；不能只更新文件大小。
#[test]
fn whitespace_revision_updates_ledger_and_file_fingerprint_without_changing_graph() {
    let pair = Pair::new("whitespace-revision");
    let source = "data/only.tbl";
    let table = table_json("only", &["id"]);
    pair.write(source, &table);
    scan_expect_changes(&pair, 1, 0);
    let before = reopen_pair(&pair);
    pair.write(source, &format!("{table}\n"));
    for dirty in [1, 0] {
        scan_expect_changes(&pair, dirty, 0);
        for (current, original) in reopen_pair(&pair).iter().zip(&before) {
            assert_eq!(current.nodes, original.nodes);
            assert_eq!(current.edges, original.edges);
            assert_eq!(current.scanner_entries, original.scanner_entries);
            assert_eq!(current.file_states.len(), 1);
            assert_eq!(current.ledgers.len(), 1);
            let hash = current.file_states[0].split('|').nth(3).expect("hash");
            assert!(!hash.is_empty());
            assert_ne!(original.file_states[0].split('|').nth(3), Some(hash));
            assert!(current.ledgers[0].starts_with(&format!("{source}|rev={hash}|")));
        }
    }
}

/// 相同端点与表达式的两个槽位必须可分别撤销，且来源证据必须落盘。
#[test]
fn ownership_refresh_preserves_independent_expression_slots() {
    const PAGE: &str = "app/slots.spg";
    const READER: &str = "comp:app/slots.spg|reader";
    const TARGET: &str = "comp:app/slots.spg|target";
    const EXPR: &str = "${target}";

    fn fixture(show: bool) -> String {
        let mut reader = serde_json::json!({"id": "reader", "type": "text", "value": EXPR});
        if show {
            reader["visible"] = serde_json::json!(EXPR);
        }
        serde_json::json!({
            "canvas": {"id": "canvas", "type": "canvas", "components": [
                reader, {"id": "target", "type": "text"}
            ]}
        })
        .to_string()
    }

    fn slots<'a>(edges: impl Iterator<Item = &'a Edge>) -> Vec<(&'a str, &'a str)> {
        let mut rows = Vec::new();
        for edge in edges.filter(|edge| {
            edge.from == READER
                && edge.to == TARGET
                && edge.edge_type == metadata_checker::graph::EdgeType::DependsOn
        }) {
            assert_eq!(edge.field_path.as_deref(), Some("comp:target.value"));
            assert_eq!(edge.origin_file.as_deref(), Some(PAGE));
            let meta = edge.meta.as_ref().expect("expression evidence");
            assert_eq!(meta["source_expr"].as_str(), Some(EXPR));
            assert_eq!(meta["source_file"].as_str(), Some(PAGE));
            rows.push((
                meta["source_field"].as_str().expect("slot"),
                meta["json_path"].as_str().expect("locator"),
            ));
        }
        rows.sort_unstable();
        rows
    }

    fn assert_slots(graph: &(impl GraphReadStore + OwnershipStore), show: bool) {
        let mut expected = vec![("value", "canvas.components[0].value")];
        if show {
            expected.push(("visible", "canvas.components[0].visible"));
        }
        assert_eq!(graph.get_node(TARGET).unwrap().unwrap().id, TARGET);
        let neighbors = graph.get_node_edges(READER).unwrap().unwrap();
        assert_eq!(
            slots(neighbors.outgoing.iter().map(|view| &view.edge)),
            expected
        );
        let ledger = &graph.ownership_ledgers().unwrap()[PAGE];
        assert_eq!(slots(ledger.edges.iter().map(|item| &item.edge)), expected);
    }

    fn check_pair(pair: &Pair, show: bool) {
        let redb = GraphDB::open_readonly_with_ownership(&pair.redb_path, &pair.binding).unwrap();
        assert_slots(&redb, show);
        let grafeo = GrafeoGraphStore::open_read_only_with_ownership(
            &active_path(&pair.grafeo_path),
            &pair.binding,
        )
        .unwrap();
        assert_slots(&grafeo, show);
        grafeo.close().unwrap();
    }

    let pair = Pair::new("source-slot-evidence");
    for show in [true, false, true] {
        let contents = fixture(show);
        pair.write(PAGE, &contents);
        pair.scan_both();
        check_pair(&pair, show);

        let fresh = Pair::new("fresh-slot-evidence");
        fresh.write(PAGE, &contents);
        fresh.scan_both();
        check_pair(&fresh, show);
        std::fs::remove_dir_all(fresh.project.parent().unwrap()).unwrap();
    }
    std::fs::remove_dir_all(pair.project.parent().unwrap()).unwrap();
}

/// 未被组件使用的筛选仍属于来源模型；撤销筛选不删除模型的物理来源。
#[test]
fn unused_dwtable_source_preserves_filter_owner_after_refresh() {
    use metadata_checker::graph::EdgeType;

    const PAGE: &str = "app/filtered.spg";
    const MODEL: &str = "model:app/filtered.spg|filtered";
    const ROW_COUNT: &str = "field:app/filtered.spg|filtered.totalRowCount__";
    const CONDITION: &str = "cond:app/filtered.spg|filtered#filter#0#exp";
    const LOCATOR: &str = "sources[0].filter.clauses[0].exp";
    const DECLARED_PATH: &str = "$DATA:/tables/shared.tbl";

    fn fixture(with_filter: bool) -> String {
        let mut source = serde_json::json!({
            "id": "filtered", "modelType": "dwtable", "path": DECLARED_PATH
        });
        if with_filter {
            source["filter"] = serde_json::json!({"clauses": [{"exp": "1 = 1"}]});
        }
        serde_json::json!({
            "sources": [source],
            "canvas": {"id": "canvas", "type": "canvas", "components": []}
        })
        .to_string()
    }

    fn assert_source(graph: &impl GraphReadStore, with_filter: bool) {
        let outgoing = graph.get_node_edges(MODEL).unwrap().unwrap().outgoing;
        let inputs = outgoing.iter().filter(|view| {
            let edge = &view.edge;
            edge.edge_type == EdgeType::DataflowInput
                && edge.to == "model:shared"
                && edge.field_path.as_deref() == Some(DECLARED_PATH)
        });
        assert_eq!(inputs.count(), 1, "物理来源绑定不能随筛选撤销");
        let row_count = outgoing
            .iter()
            .filter(|view| view.edge.edge_type == EdgeType::Contains && view.edge.to == ROW_COUNT);
        assert_eq!(row_count.count(), if with_filter { 1 } else { 0 });
        if with_filter {
            let condition = graph.get_node(CONDITION).unwrap().unwrap();
            let meta = condition.meta.unwrap();
            assert_eq!(meta["raw_expr"].as_str(), Some("1 = 1"));
            assert_eq!(meta["json_path"].as_str(), Some(LOCATOR));
            let edges = graph.get_node_edges(CONDITION).unwrap().unwrap().outgoing;
            let owners: Vec<_> = edges
                .iter()
                .filter(|view| {
                    view.edge.edge_type == EdgeType::DependsOn
                        && view
                            .edge
                            .meta
                            .as_ref()
                            .and_then(|meta| meta["operation"].as_str())
                            == Some("Conditions")
                })
                .collect();
            assert_eq!(owners.len(), 1);
            assert_eq!(owners[0].edge.to, MODEL);
            assert_eq!(owners[0].edge.field_path.as_deref(), Some(LOCATOR));
            assert_eq!(owners[0].edge.origin_file.as_deref(), Some(PAGE));
            let effects = edges.iter().filter(|view| {
                view.edge.edge_type == EdgeType::DependsOn && view.edge.to == ROW_COUNT
            });
            assert_eq!(effects.count(), 1);
        } else {
            assert_eq!(graph.get_node(CONDITION).unwrap().is_none(), true);
            assert_eq!(graph.get_node(ROW_COUNT).unwrap().is_none(), true);
        }
    }

    let pair = Pair::new("unused-dwtable-filter-owner");
    pair.write("tables/shared.tbl", &table_json("shared", &["status"]));
    for with_filter in [true, false, true] {
        pair.write(PAGE, &fixture(with_filter));
        pair.scan_both();
        let redb = GraphDB::open_readonly_with_ownership(&pair.redb_path, &pair.binding).unwrap();
        assert_source(&redb, with_filter);
        let grafeo = GrafeoGraphStore::open_read_only_with_ownership(
            &active_path(&pair.grafeo_path),
            &pair.binding,
        )
        .unwrap();
        assert_source(&grafeo, with_filter);
        grafeo.close().unwrap();
    }
    std::fs::remove_dir_all(pair.project.parent().unwrap()).unwrap();
}
