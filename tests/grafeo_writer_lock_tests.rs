#![cfg(all(feature = "cli-local", feature = "grafeo-store"))]

use fs2::FileExt;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct Sandbox(PathBuf);
impl Sandbox {
    fn new() -> Self {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("mc-writer-{}-{n}", std::process::id()));
        std::fs::create_dir_all(root.join("project")).unwrap();
        Self(root)
    }
    fn write(&self, name: &str) {
        std::fs::write(
            self.0.join("project/a.tbl"),
            json!({"properties":{},"dimensions":[{"name":name,"dbfield":name}]}).to_string(),
        )
        .unwrap();
    }
    fn call(&self, db: &Path, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_metadata-checker"))
            .arg("--project-dir")
            .arg(self.0.join("project"))
            .arg("--project-ref")
            .arg("fixture")
            .arg("--graph-db-path")
            .arg(db)
            .args(args)
            .output()
            .unwrap()
    }
}
impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn success(output: Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn logical_graph_has_one_writer_but_readers_and_independent_graphs_still_work() {
    let case = Sandbox::new();
    let db = case.0.join("graph.grafeo");
    let ptr = case.0.join("graph.grafeo.active");
    let lock_path = case.0.join("graph.grafeo.writer.lock");
    case.write("OLD");
    success(case.call(&db, &["--build-graph"]));
    let original = std::fs::read(&ptr).unwrap();
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock_path)
        .unwrap();
    FileExt::try_lock_exclusive(&lock).unwrap();
    // Even a no-op must not claim success while another process can publish.
    for change in [false, true] {
        if change {
            case.write("NEW");
        }
        let busy = case.call(&db, &["--build-graph"]);
        assert!(!busy.status.success());
        assert!(String::from_utf8_lossy(&busy.stderr).contains("GRAPH_WRITER_BUSY"));
        assert_eq!(std::fs::read(&ptr).unwrap(), original);
    }
    let query = "MATCH (n:Node) WHERE n.id = 'field:a.tbl|OLD' RETURN n.id";
    assert_eq!(
        success(case.call(&db, &["--gql", query]))["rows"],
        json!([["field:a.tbl|OLD"]])
    );
    let other = case.0.join("new-output/other.grafeo");
    success(case.call(&other, &["--build-graph"]));
    // OS closes the file on normal exit or process death; lock's name must remain.
    drop(lock);
    success(case.call(&db, &["--build-graph"]));
    assert_ne!(std::fs::read(&ptr).unwrap(), original);
    assert!(lock_path.is_file());
    let query = "MATCH (n:Node) WHERE n.id = 'field:a.tbl|NEW' RETURN n.id";
    assert_eq!(
        success(case.call(&db, &["--gql", query]))["rows"],
        json!([["field:a.tbl|NEW"]])
    );
}
