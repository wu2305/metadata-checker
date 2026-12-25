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

/// 空项目走的是「无改动」分支，根本不提交；只有非空项目才会真正写图并切换指针。
/// 首建、改动后重建各走一遍命令行，并用查询确认读到的是最新一代。
#[test]
fn grafeo_build_graph_saves_and_updates_a_non_empty_project() {
    let project_dir = fixture_dir("non-empty");
    let project_ref = "p0-cli-non-empty";
    let page = |label: &str| {
        serde_json::json!({
            "version": "4.19.7", "theme": "default", "params": [], "sources": [],
            "canvas": {"id": "canvas", "type": "canvas", "components": [
                {"id": label, "type": "text", "value": label}
            ]}
        })
        .to_string()
    };
    let build = || {
        let output = run_build_graph(&project_dir, Some(project_ref));
        assert!(
            output.status.success(),
            "非空项目建图失败：{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<serde_json::Value>(&output.stdout).expect("build report JSON")
    };
    let components = || {
        let output = Command::new(env!("CARGO_BIN_EXE_metadata-checker"))
            .arg("--graph-db-path")
            .arg(project_dir.join("graph.grafeo"))
            .args(["--project-ref", project_ref, "--gql"])
            .arg("MATCH (n:Node) WHERE n.node_type = 'Component' RETURN n.id ORDER BY n.id")
            .output()
            .expect("run --gql");
        serde_json::from_slice::<serde_json::Value>(&output.stdout).expect("gql JSON")["rows"]
            .clone()
    };

    std::fs::write(project_dir.join("a.spg"), page("first")).expect("write page");
    let first = build();
    assert_eq!(first["indexed"], 1);
    assert_eq!(first["dirty"], 1);
    assert_eq!(
        components(),
        serde_json::json!([["comp:a.spg|canvas"], ["comp:a.spg|first"]])
    );

    // 无改动的重建不得留下多余的图库副本。
    let files = || {
        let mut names: Vec<_> = std::fs::read_dir(&project_dir)
            .expect("list")
            .map(|entry| entry.expect("entry").file_name())
            .collect();
        names.sort();
        names
    };
    let after_first = files();
    assert_eq!(build()["dirty"], 0);
    assert_eq!(files(), after_first);

    // 列没有名称的表读不成：跳过并报告，其余文件照常可查。
    std::fs::write(
        project_dir.join("bad.tbl"),
        r#"{"properties":{"dbTableName":"t"},"dimensions":[{"name":""}]}"#,
    )
    .expect("write invalid table");
    let report = build();
    assert_eq!(
        report["diagnostics"][0]["code"],
        "SCANNER_FILE_PARSE_FAILED"
    );
    std::fs::remove_file(project_dir.join("bad.tbl")).expect("remove invalid table");
    assert_eq!(
        components(),
        serde_json::json!([["comp:a.spg|canvas"], ["comp:a.spg|first"]])
    );

    // 源目录里一个文件也没有：多半是目录写错了，拒绝清空已有的图，也不留副本。
    let before_empty = files();
    std::fs::rename(project_dir.join("a.spg"), project_dir.join("a.txt")).expect("hide page");
    let refused = run_build_graph(&project_dir, Some(project_ref));
    assert!(!refused.status.success());
    let message = String::from_utf8_lossy(&refused.stderr).to_string();
    assert!(message.contains("GRAPH_PROJECT_EMPTY"), "{message}");
    std::fs::rename(project_dir.join("a.txt"), project_dir.join("a.spg")).expect("restore page");
    assert_eq!(files(), before_empty);
    assert_eq!(
        components(),
        serde_json::json!([["comp:a.spg|canvas"], ["comp:a.spg|first"]])
    );

    std::fs::write(project_dir.join("a.spg"), page("second")).expect("rewrite page");
    assert_eq!(build()["dirty"], 1);
    assert_eq!(
        components(),
        serde_json::json!([["comp:a.spg|canvas"], ["comp:a.spg|second"]])
    );
    let _ = std::fs::remove_dir_all(project_dir);
}

/// 图库路径只写文件名（相对当前目录）也要能建成：这时路径的 `parent()` 是空串。
#[test]
fn grafeo_build_graph_accepts_a_bare_relative_file_name() {
    let project_dir = fixture_dir("relative");
    std::fs::write(
        project_dir.join("a.spg"),
        serde_json::json!({
            "version": "4.19.7", "theme": "default", "params": [], "sources": [],
            "canvas": {"id": "canvas", "type": "canvas", "components": []}
        })
        .to_string(),
    )
    .expect("write page");
    let output = Command::new(env!("CARGO_BIN_EXE_metadata-checker"))
        .current_dir(&project_dir)
        .args(["--project-dir", ".", "--project-ref", "p0-cli-relative"])
        .args(["--graph-db-path", "graph.grafeo", "--build-graph"])
        .output()
        .expect("run metadata-checker CLI");
    assert!(
        output.status.success(),
        "相对文件名建图失败：{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(project_dir.join("graph.grafeo.active").is_file(), true);
    let _ = std::fs::remove_dir_all(project_dir);
}
