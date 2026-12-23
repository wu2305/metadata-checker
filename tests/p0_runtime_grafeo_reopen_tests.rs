#![cfg(feature = "grafeo-store")]

use metadata_checker::grafeo_generation::{ActivePointer, reopen_complete_grafeo_candidate};
use metadata_checker::graph_grafeo::GrafeoGraphStore;
use metadata_checker::ownership::ProjectBinding;
use serde_json::Value;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

#[test]
fn grafeo_project_binding_reopen_row_count_and_manifest_are_consistent() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let project = root.join("tests/fixtures/cross_page_project");
    let output_dir = std::env::temp_dir().join(format!(
        "metadata-checker-p0-runtime-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&output_dir);
    fs::create_dir_all(&output_dir).expect("temporary graph directory");
    let db = output_dir.join("graph.grafeo");
    let project_ref = "p0-runtime-row-count";
    let binary = env!("CARGO_BIN_EXE_metadata-checker");

    let build = Command::new(binary)
        .args([
            "--project-dir",
            project.to_str().expect("project path"),
            "--project-ref",
            project_ref,
            "--graph-db-path",
            db.to_str().expect("graph path"),
            "--build-graph",
        ])
        .output()
        .expect("run build-graph");
    assert!(
        build.status.success(),
        "非空项目必须能建成 .grafeo 图：{}",
        String::from_utf8_lossy(&build.stderr)
    );
    let report: Value = serde_json::from_slice(&build.stdout).expect("build report JSON");
    let node_count = report["node_count"].as_u64().expect("node_count");
    assert!(node_count > 0, "非空项目不得建出空图：{report}");

    // 指针已切到一份 manifest 完整的候选，且没有伪造远端同步水位。
    let pointer = ActivePointer::for_database(&db);
    let active = reopen_complete_grafeo_candidate(&pointer).expect("active generation");
    let binding = ProjectBinding::new(project_ref).expect("binding");
    let store = GrafeoGraphStore::open_with_ownership(&active, &binding).expect("open active");
    assert_eq!(
        store.load_diff_refresh_checkpoint().expect("checkpoint"),
        None,
        "本地扫描不得写入远端 diff-refresh 水位"
    );
    store.close().expect("close active");

    // 换一个进程重开，查到的节点数等于建图报告。
    let query = Command::new(binary)
        .args([
            "--project-ref",
            project_ref,
            "--graph-db-path",
            db.to_str().expect("graph path"),
            "--gql",
            "MATCH (n:Node) RETURN count(n) AS total",
        ])
        .output()
        .expect("run gql");
    assert!(
        query.status.success(),
        "{}",
        String::from_utf8_lossy(&query.stderr)
    );
    let result: Value = serde_json::from_slice(&query.stdout).expect("gql JSON");
    assert_eq!(result["rows"], serde_json::json!([[node_count]]));
    let _ = fs::remove_dir_all(&output_dir);
}

#[test]
fn redb_reopen_row_count_parity() {
    let project =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/test_project");
    let dir = std::env::temp_dir().join("m59-redb-reopen-parity");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("dir");
    let db = dir.join("graph.graphdb");
    let first =
        metadata_checker::scanner::indexer::ProjectIndexer::scan_with_diagnostics(&project, &db)
            .expect("redb scan");
    assert!(first.node_count > 0);
    let store = metadata_checker::graph_redb::GraphDB::open(&db).expect("reopen redb");
    let reopened = metadata_checker::graph_store::GraphReadStore::iter_nodes(&store)
        .expect("nodes")
        .count();
    assert_eq!(reopened, first.node_count);
    let second =
        metadata_checker::scanner::indexer::ProjectIndexer::scan_with_diagnostics(&project, &db)
            .expect("noop");
    assert_eq!(second.node_count, first.node_count);
    let _ = std::fs::remove_dir_all(dir);
}
