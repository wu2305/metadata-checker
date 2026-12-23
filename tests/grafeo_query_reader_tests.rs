//! `--gql` 的只读打开路径：结果与读写打开一致，且不改动图库。
#![cfg(feature = "grafeo-store")]

#[path = "support/active_grafeo.rs"]
mod active_grafeo;

use grafeo::GrafeoDB;
use metadata_checker::graph_grafeo::GrafeoQueryReader;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const ALL_EDGES: &str =
    "MATCH (a:Node)-[r]->(b:Node) RETURN a.id, type(r), b.id, r.meta ORDER BY a.id, b.id";

fn temp_dir(case: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("mc-query-reader-{case}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/cross_page_project")
}

fn built_graph(case: &str) -> (PathBuf, PathBuf) {
    let dir = temp_dir(case);
    let db = dir.join("graph.grafeo");
    active_grafeo::scan(&fixture(), &db).expect("build graph");
    (dir, db)
}

fn gql(db: &Path, project_ref: Option<&str>, query: &str) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_metadata-checker"));
    command.arg("--graph-db-path").arg(db);
    if let Some(project_ref) = project_ref {
        command.args(["--project-ref", project_ref]);
    }
    command.args(["--gql", query]).output().expect("run --gql")
}

fn sorted_rows(table: &serde_json::Value) -> Vec<String> {
    let mut rows: Vec<String> = table["rows"]
        .as_array()
        .expect("rows")
        .iter()
        .map(ToString::to_string)
        .collect();
    rows.sort();
    rows
}

#[test]
fn reader_returns_the_same_rows_as_the_full_store() {
    let (dir, db) = built_graph("same-rows");

    let reader = GrafeoQueryReader::open_active(&db, Some(&active_grafeo::binding()))
        .expect("open read-only");
    let from_reader = reader
        .query_gql_read_only(ALL_EDGES, 100_000)
        .expect("query reader")
        .to_json();
    drop(reader);
    let store = active_grafeo::open(&db);
    let from_store = store
        .query_gql_read_only(ALL_EDGES, 100_000)
        .expect("query store")
        .to_json();
    store.close().expect("close store");

    let rows = sorted_rows(&from_reader);
    assert!(!rows.is_empty(), "夹具必须建出边，否则本用例什么也没比");
    assert_eq!(rows, sorted_rows(&from_store));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn gql_command_leaves_the_graph_file_untouched_and_can_run_beside_another_reader() {
    let (dir, db) = built_graph("untouched");
    let active = active_grafeo::active_path(&db);
    let stamp = |path: &Path| {
        let modified = std::fs::metadata(path)
            .and_then(|meta| meta.modified())
            .expect("graph file mtime");
        (modified, std::fs::read(path).expect("graph file"))
    };
    let before = stamp(&active);

    // 另一个读者一直开着：旧的读写打开会因独占锁失败。
    let other = GrafeoQueryReader::open_active(&db, Some(&active_grafeo::binding()))
        .expect("open other reader");
    let output = gql(&db, Some("grafeo-tests"), "MATCH (n:Node) RETURN count(n)");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let table: serde_json::Value = serde_json::from_slice(&output.stdout).expect("query JSON");
    assert!(table["rows"][0][0].as_u64().expect("count") > 0);
    drop(other);

    assert!(before == stamp(&active), "查询不得改写图库文件");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn reader_keeps_the_write_and_project_gates() {
    let (dir, db) = built_graph("gates");

    let write = gql(
        &db,
        Some("grafeo-tests"),
        "INSERT (:Node {id: 'model:injected'})",
    );
    let answer: serde_json::Value = serde_json::from_slice(&write.stdout).expect("error JSON");
    assert_eq!(answer["ok"], false, "写语句必须被拒绝：{answer}");

    for (project_ref, code) in [
        (Some("another-project"), "GRAPH_PROJECT_BINDING_MISMATCH"),
        (None, "GRAPH_PROJECT_BINDING_REQUIRED"),
    ] {
        let output = gql(&db, project_ref, "MATCH (n:Node) RETURN count(n)");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{project_ref:?} 不得读到图");
        assert!(stderr.contains(code), "{project_ref:?}: {stderr}");
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_mistyped_path_is_an_error_and_creates_nothing() {
    let dir = temp_dir("missing");
    let db = dir.join("typo.grafeo");
    let output = gql(&db, Some("grafeo-tests"), "MATCH (n:Node) RETURN count(n)");
    assert!(!output.status.success(), "不存在的图库不能答成空图");
    assert_eq!(
        std::fs::read_dir(&dir).expect("list dir").count(),
        0,
        "查询不得新建图库"
    );
    let _ = std::fs::remove_dir_all(dir);
}

/// 写者没有正常关闭时，已提交的内容可能还只在 WAL 里。引擎的只读打开会忽略 WAL
/// 且不报错，所以这种库必须先回放。
#[test]
fn committed_content_left_in_the_write_ahead_log_is_not_lost() {
    let dir = temp_dir("wal");
    let live = dir.join("live.grafeo");
    let crashed = dir.join("crashed.grafeo");

    let writer = GrafeoDB::open(&live).expect("open writer");
    // 引擎攒够一批才把 WAL 写到文件，所以写入量要超过它的缓冲区。
    for index in 0..500 {
        writer
            .session()
            .execute(&format!("INSERT (:Node {{id: 'model:logged_{index:04}'}})"))
            .expect("committed insert");
    }
    // 在写者关闭之前复制一份，等同于进程此刻退出后留在磁盘上的样子。
    std::fs::copy(&live, &crashed).expect("copy graph file");
    let crashed_log = dir.join("crashed.grafeo.wal");
    std::fs::create_dir_all(&crashed_log).expect("create log dir");
    for entry in std::fs::read_dir(dir.join("live.grafeo.wal")).expect("read log dir") {
        let entry = entry.expect("log entry");
        std::fs::copy(entry.path(), crashed_log.join(entry.file_name())).expect("copy log file");
    }
    writer.close().expect("close writer");

    let table = GrafeoQueryReader::open_active(&crashed, None)
        .expect("open crashed graph")
        .query_gql_read_only(
            "MATCH (n:Node) WHERE n.id = 'model:logged_0000' RETURN n.id",
            10,
        )
        .expect("query crashed graph")
        .to_json();
    assert_eq!(table["row_count"], 1, "WAL 里的内容丢了：{table}");
    let _ = std::fs::remove_dir_all(dir);
}
