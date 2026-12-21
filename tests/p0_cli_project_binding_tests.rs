use std::path::PathBuf;
use std::process::Command;

fn fixture_dir(case_name: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "metadata-checker-p0-cli-{case_name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).expect("create CLI fixture directory");
    path
}

fn run_build_graph(project_dir: &PathBuf, project_ref: Option<&str>) -> std::process::Output {
    let db_path = project_dir.join("graph.grafeo");
    let mut command = Command::new(env!("CARGO_BIN_EXE_metadata-checker"));
    command
        .args(["--project-dir", project_dir.to_str().unwrap()])
        .args([
            "--graph-db-path",
            db_path.to_str().unwrap(),
            "--build-graph",
        ]);
    if let Some(project_ref) = project_ref {
        command.args(["--project-ref", project_ref]);
    }
    command.output().expect("run metadata-checker CLI")
}

#[test]
fn grafeo_build_graph_requires_explicit_project_binding() {
    let project_dir = fixture_dir("missing-ref");
    let output = run_build_graph(&project_dir, None);
    let text = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "unbound Grafeo build unexpectedly succeeded: {text}"
    );
    assert!(
        text.contains("GRAPH_PROJECT_BINDING_REQUIRED"),
        "missing binding error did not identify the fail-closed gate: {text}"
    );
    let _ = std::fs::remove_dir_all(project_dir);
}

#[test]
fn grafeo_build_graph_with_project_binding_opens_candidate_ownership_gate() {
    let project_dir = fixture_dir("bound");
    let output = run_build_graph(&project_dir, Some("p0-cli-fixture"));
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "project-bound Grafeo candidate build failed: stdout={stdout}; stderr={stderr}"
    );
    assert!(
        stdout.contains("\"indexed\":0") || stdout.contains("Graph database built"),
        "bound build did not return a scan report: stdout={stdout}; stderr={stderr}"
    );
    assert!(
        !stderr.contains("GRAPH_COMMIT_UNAVAILABLE: Grafeo ownership ledger is not enabled"),
        "project binding did not enable candidate ownership ledger: {stderr}"
    );
    let _ = std::fs::remove_dir_all(project_dir);
}
