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
        build.status.success(),
        "build-graph failed: {}",
        String::from_utf8_lossy(&build.stderr)
    );

    let pointer_path = db.with_extension("grafeo.active");
    let pointer: Value =
        serde_json::from_str(&fs::read_to_string(&pointer_path).expect("active pointer"))
            .expect("active pointer JSON");
    assert_eq!(pointer["generation"], Value::from(1));
    assert_eq!(pointer["commit_seq"], Value::from(1));

    let candidate = pointer["candidate_file"].as_str().expect("candidate file");
    let manifest_name = format!(
        "{}.manifest.json",
        candidate.strip_suffix(".grafeo").expect("candidate suffix")
    );
    let manifest: Value = serde_json::from_str(
        &fs::read_to_string(output_dir.join(manifest_name)).expect("generation manifest"),
    )
    .expect("manifest JSON");
    for key in [
        "graph_digest",
        "scanner_entries_digest",
        "file_states_digest",
        "ownership_ledger_digest",
        "diagnostics_digest",
        "checkpoint_digest",
    ] {
        assert!(
            manifest[key]
                .as_str()
                .is_some_and(|value| !value.is_empty()),
            "manifest must carry {key}"
        );
    }

    let query = Command::new(binary)
        .args([
            "--project-ref",
            project_ref,
            "--graph-db-path",
            db.to_str().expect("graph path"),
            "--gql",
            "MATCH (n:Node) RETURN n.id",
        ])
        .output()
        .expect("reopen graph with project binding");
    assert!(
        query.status.success(),
        "bound reopen failed: {}",
        String::from_utf8_lossy(&query.stderr)
    );
    let result: Value = serde_json::from_slice(&query.stdout).expect("GQL JSON");
    assert!(result["row_count"].as_u64().unwrap_or(0) > 0);
    assert!(result["total_rows"].as_u64().unwrap_or(0) > 0);
    assert_eq!(result["truncated"], Value::from(false));
}
