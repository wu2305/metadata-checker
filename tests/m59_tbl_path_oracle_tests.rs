//! M59 §2.4：用完整声明路径做独立判据，不能用后端一致性替代正确性。

#![cfg(all(feature = "cli-local", feature = "grafeo-store"))]

use metadata_checker::graph_grafeo::GrafeoGraphStore;
use metadata_checker::graph_redb::GraphDB;
use metadata_checker::graph_store::{GraphReadStore, OwnershipStore};
use metadata_checker::ownership::ProjectBinding;
use metadata_checker::query::build_query_dataflow_output;
use metadata_checker::scanner::indexer::ProjectIndexer;
use serde_json::{Value, json};
use std::path::Path;

const A: &str = "data/tables/a/orders.tbl";
const B: &str = "data/tables/b/orders.tbl";
const CONSUMER: &str = "data/tables/out.tbl";
const REF: &str = "$DATA:/b/orders.tbl";

/// 仅写入独立夹具，不读任何线上数据。
fn fixture(project: &Path, path: &str, value: Value) {
    let file = project.join(path);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, value.to_string()).unwrap();
}

fn model(field: &str) -> Value {
    json!({
        "version": "1.0",
        "dimensions": [{"name": field, "dbfield": field, "dataType": "C"}]
    })
}

/// 只读取目标 DataFlow 对所声明路径发布的输入，不把整图中的 A 当作错误。
fn input_paths(graph: &impl GraphReadStore) -> Vec<String> {
    let response = build_query_dataflow_output(graph, "model:out").unwrap();
    let inputs = response["details"]["inputs"]
        .as_array()
        .expect("expected DataFlow input details");
    let mut paths: Vec<String> = inputs
        .iter()
        .filter(|input| input["field_path"] == REF)
        .map(|input| input["path"].as_str().expect("input path").to_owned())
        .collect();
    paths.sort();
    paths
}

/// 每次显式重开持久库，确保并非读到了建图过程的内存。
fn rebuild_or_refresh(project: &Path, db: &Path, binding: &ProjectBinding) -> Vec<String> {
    ProjectIndexer::scan_with_diagnostics_for_project(project, db, binding).unwrap();
    if db.extension().unwrap() == "grafeo" {
        let graph = GrafeoGraphStore::open_read_only_with_ownership(db, binding).unwrap();
        let paths = input_paths(&graph);
        graph.close().unwrap();
        paths
    } else {
        let graph = GraphDB::open_readonly_with_ownership(db, binding).unwrap();
        input_paths(&graph)
    }
}

/// 当前实现的显式复现入口；修复同名路径绑定后移除 ignore。
#[test]
#[ignore = "known M59 TBL path-resolution gap; opt in to diagnose"]
fn dataflow_model_table_resolves_exact_declared_path_after_refresh() {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("m59-tbl-{}-{stamp}", std::process::id()));
    let project = dir.join("project");
    fixture(
        &project,
        CONSUMER,
        json!({
            "version": "1.0",
            "dimensions": [{"name": "out_col", "dbfield": "out_col", "dataType": "C"}],
            "dataFlow": {"nodes": {
                "input": {"id": "input", "alias": "Orders B", "type": "ModelTable", "moduleTablePath": REF}
            }}
        }),
    );
    fixture(&project, A, model("a_only"));
    let binding = ProjectBinding::new("m59-tbl-path-oracle").unwrap();
    let mut differences = Vec::new();
    for (step, name, present) in [
        (0, "only_a", false),
        (1, "add_b", true),
        (2, "delete_a", true),
        (3, "delete_b", false),
        (4, "restore_b", true),
    ] {
        match step {
            1 | 4 => fixture(&project, B, model("b_only")),
            2 => std::fs::remove_file(project.join(A)).unwrap(),
            3 => std::fs::remove_file(project.join(B)).unwrap(),
            _ => {}
        }
        for extension in ["graphdb", "grafeo"] {
            let live = dir.join(format!("incremental.{extension}"));
            let fresh = dir.join(format!("fresh-{step}.{extension}"));
            let actual = rebuild_or_refresh(&project, &live, &binding);
            let rebuilt = rebuild_or_refresh(&project, &fresh, &binding);
            if actual != rebuilt {
                differences.push(format!(
                    "{name}/{extension}: refresh {actual:?} != clean {rebuilt:?}"
                ));
            }
            // 目标缺席时允许保留未解析引用（原路径占位），不得绑定已存在的 A；
            // 目标出现时必须发布真实 B 路径，不能只给原始声明或同名候选。
            let pass = |paths: &[String]| {
                if present {
                    paths == [B.to_owned()]
                } else {
                    paths.iter().all(|path| path == REF)
                }
            };
            if !pass(&actual) || !pass(&rebuilt) {
                differences.push(format!(
                    "{name}/{extension}: expected B present={present}; refresh={actual:?}; clean={rebuilt:?}"
                ));
            }
        }
    }
    std::fs::remove_dir_all(dir).unwrap();
    use std::io::Write;
    writeln!(
        std::io::stdout().lock(),
        "M59_LEGACY_PATH_OBSERVED {}",
        json!(differences)
    )
    .unwrap();
    assert_eq!(
        differences,
        Vec::<String>::new(),
        "\n{}",
        differences.join("\n")
    );
}

#[derive(Debug, PartialEq, Eq)]
enum ShadowFreshness {
    Missing,
    Unreadable,
    LastGood,
    Current,
}

fn exact_binding_facts(
    graph: &(impl GraphReadStore + OwnershipStore),
    exists: bool,
    parse_failed: bool,
) -> (ShadowFreshness, Option<String>, String) {
    let consumer = graph.get_node("model:out").unwrap().unwrap();
    let meta = consumer.meta.unwrap();
    assert_eq!(meta["nodeTypes"]["input"], "ModelTable");
    let raw = meta["nodeTablePaths"]["input"].as_str().unwrap();
    assert_eq!(raw, REF);
    let path = format!("data/tables/{}", raw.strip_prefix("$DATA:/").unwrap());
    let ledgers = graph.ownership_ledgers().unwrap();
    let exact = |target: &str| {
        ledgers
            .values()
            .find(|record| record.origin_file.replace('\\', "/") == target)
            .map(|record| record.revision.clone())
    };
    let sibling = exact(A).expect("independent same-named sibling must stay indexed");
    let revision = exact(&path);
    let result = match (exists, parse_failed, revision.is_some()) {
        (false, false, false) => ShadowFreshness::Missing,
        (true, true, false) => ShadowFreshness::Unreadable,
        (true, true, true) => ShadowFreshness::LastGood,
        (true, false, true) => ShadowFreshness::Current,
        other => panic!("inconsistent exact-path facts: {other:?}"),
    };
    (result, revision, sibling)
}

#[test]
fn exact_tbl_shadow_reads_native_declaration_and_retained_revision_on_reopen() {
    use ShadowFreshness::*;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("m59-shadow-{}-{stamp}", std::process::id()));
    for ext in ["graphdb", "grafeo"] {
        let project = dir.join(ext);
        fixture(
            &project,
            CONSUMER,
            json!({
                "dimensions": [{"name": "out_col", "dbfield": "out_col", "dataType": "C"}],
                "dataFlow": {"nodes": {
                    "input": {"id": "input", "type": "ModelTable", "moduleTablePath": REF}
                }}
            }),
        );
        let mut a = model("a_only");
        a["dbTableName"] = json!("shared_orders");
        let mut b = model("b_only");
        b["dbTableName"] = json!("shared_orders");
        fixture(&project, A, a);
        let unrelated = "data/tables/c/customers.tbl";
        fixture(&project, unrelated, model("c_before"));
        let b_file = project.join(B);
        std::fs::create_dir_all(b_file.parent().unwrap()).unwrap();
        let db = dir.join(format!("shadow.{ext}"));
        let binding = ProjectBinding::new("m59-tbl-shadow").unwrap();
        let mut validated_revision = None;
        let mut a_revision = None;
        let mut unrelated_revision = None;
        for (step, expected) in [
            (0, Missing),
            (1, Unreadable),
            (2, Current),
            (3, LastGood),
            (4, Current),
            (5, Missing),
            (6, Current),
        ] {
            match step {
                1 | 3 => std::fs::write(&b_file, "{\"dimensions\": [").unwrap(),
                2 | 4 => fixture(&project, B, b.clone()),
                5 => std::fs::remove_file(&b_file).unwrap(),
                6 => {
                    b["dimensions"] = model("b_revised")["dimensions"].clone();
                    fixture(&project, B, b.clone());
                }
                _ => {}
            }
            if step == 3 {
                fixture(&project, unrelated, model("c_after"));
            }
            let report =
                ProjectIndexer::scan_with_diagnostics_for_project(&project, &db, &binding).unwrap();
            let failed = report.diagnostics.iter().any(|d| {
                d.code == "SCANNER_FILE_PARSE_FAILED"
                    && d.location
                        .source_file
                        .as_ref()
                        .is_some_and(|p| p.replace('\\', "/").ends_with(B))
            });
            assert_eq!(failed, matches!(step, 1 | 3), "{ext} step {step}");
            let (state, revision, sibling, c_revision) = if ext == "grafeo" {
                let g = GrafeoGraphStore::open_read_only_with_ownership(&db, &binding).unwrap();
                let (s, r, a) = exact_binding_facts(&g, b_file.exists(), failed);
                let c = g.ownership_ledgers().unwrap()[unrelated].revision.clone();
                g.close().unwrap();
                (s, r, a, c)
            } else {
                let g = GraphDB::open_readonly_with_ownership(&db, &binding).unwrap();
                let (s, r, a) = exact_binding_facts(&g, b_file.exists(), failed);
                let c = g.ownership_ledgers().unwrap()[unrelated].revision.clone();
                (s, r, a, c)
            };
            assert_eq!(state, expected, "{ext} step {step}");
            match step {
                0 => a_revision = Some(sibling.clone()),
                2 => validated_revision = revision.clone(),
                3 | 4 => assert_eq!(revision, validated_revision),
                6 => assert_ne!(revision, validated_revision),
                _ => {}
            }
            match step {
                0 => unrelated_revision = Some(c_revision.clone()),
                3 => assert_ne!(unrelated_revision.as_ref(), Some(&c_revision)),
                _ => {}
            }
            assert_eq!(a_revision.as_ref(), Some(&sibling));
        }
    }
    std::fs::remove_dir_all(dir).unwrap();
}
