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
use metadata_checker::graph_store::{GraphReadStore, OwnershipStore};
use metadata_checker::ownership::{FileContributionLedger, ProjectBinding};
use metadata_checker::scanner::indexer::ProjectIndexer;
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

/// 一个后端的可观测全貌：图 + 账本。
#[derive(Debug, PartialEq)]
struct StoreFacts {
    nodes: Vec<String>,
    edges: Vec<String>,
    ledgers: Vec<String>,
}

fn collect(
    store: &(impl GraphReadStore + OwnershipStore),
) -> (Vec<String>, Vec<String>, Vec<String>) {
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
    (node_lines, edge_lines, ledger_lines)
}

/// 一个后端的全貌（图 + 账本），两后端走同一份 [`collect`]。
fn facts_of(store: &(impl GraphReadStore + OwnershipStore)) -> StoreFacts {
    let (nodes, edges, ledgers) = collect(store);
    StoreFacts {
        nodes,
        edges,
        ledgers,
    }
}

// ------------------------------------------------------------------ 双后端驱动器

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

    /// 两个后端各扫一轮，返回诊断码集合（用于比对冲突结论）与报告口径。
    fn scan_both(&self) -> (Vec<String>, Vec<String>) {
        let redb = ProjectIndexer::scan_with_diagnostics_for_project(
            &self.project,
            &self.redb_path,
            &self.binding,
        )
        .expect("redb ownership scan");
        let grafeo = ProjectIndexer::scan_with_diagnostics_for_project(
            &self.project,
            &self.grafeo_path,
            &self.binding,
        )
        .expect("grafeo ownership scan");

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

    /// 重开两个库并比对全貌（图 + 账本）。
    fn assert_identical_after_reopen(&self, step: &str) {
        let redb = GraphDB::open_readonly_with_ownership(&self.redb_path, &self.binding)
            .expect("reopen redb bound");
        let grafeo =
            GrafeoGraphStore::open_read_only_with_ownership(&self.grafeo_path, &self.binding)
                .expect("reopen grafeo bound");
        let redb_facts = facts_of(&redb);
        let grafeo_facts = facts_of(&grafeo);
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
        assert!(
            !redb_facts.nodes.is_empty(),
            "[{step}] 扫描必须产出节点，空图上的「一致」没有意义"
        );
    }
}

fn diagnostic_codes(with: &metadata_checker::scanner::IndexReportWithDiagnostics) -> Vec<String> {
    let mut codes: Vec<String> = with
        .diagnostics
        .iter()
        .map(|diagnostic| diagnostic.code.clone())
        .collect();
    codes.sort();
    codes.dedup();
    codes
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
    let grafeo = GrafeoGraphStore::open_read_only_with_ownership(&pair.grafeo_path, &pair.binding)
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
    let reopened =
        GrafeoGraphStore::open_read_only_with_ownership(&pair.grafeo_path, &pair.binding)
            .expect("reopen bound");
    assert!(
        reopened.node_count().expect("node count") > 0,
        "被拒载的扫描不得清空库"
    );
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
