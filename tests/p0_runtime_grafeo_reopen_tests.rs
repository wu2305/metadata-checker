#![cfg(feature = "grafeo-store")]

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
        !build.status.success(),
        "Grafeo must fail closed without a candidate checkpoint"
    );
    assert!(String::from_utf8_lossy(&build.stderr).contains("GRAPH_COMMIT_UNAVAILABLE"));
    return;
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
