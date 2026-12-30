//! 图库文件损坏后的构建：源文件都在，就应当自己恢复；说不清是谁的图，则保持原样。
#![cfg(all(feature = "cli-local", feature = "grafeo-store"))]

use metadata_checker::grafeo_generation::{ActivePointer, reopen_complete_grafeo_candidate};
use metadata_checker::graph_grafeo::GrafeoQueryReader;
use metadata_checker::ownership::ProjectBinding;
use metadata_checker::scanner::IndexReportWithDiagnostics;
use metadata_checker::scanner::indexer::ProjectIndexer;
use std::path::PathBuf;

const REBUILT: &str = "GRAPH_REBUILT_AFTER_DAMAGE";

struct Project {
    root: PathBuf,
    db: PathBuf,
}

impl Project {
    fn built(name: &str) -> Self {
        let root =
            std::env::temp_dir().join(format!("graph-recovery-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let tables = root.join("project/data/tables");
        std::fs::create_dir_all(&tables).expect("tables");
        std::fs::write(
            tables.join("orders.tbl"),
            r#"{"dimensions":[{"name":"ID","dbfield":"ID"}],"measures":[],"properties":{"dbTableName":"orders"}}"#,
        )
        .expect("table");
        let project = Self {
            db: root.join("graph.grafeo"),
            root,
        };
        assert_eq!(project.scan("one").expect("first build").report.indexed, 1);
        project
    }

    fn scan(&self, owner: &str) -> anyhow::Result<IndexReportWithDiagnostics> {
        let binding = ProjectBinding::new(owner).expect("binding");
        ProjectIndexer::scan_with_diagnostics_for_project(
            &self.root.join("project"),
            &self.db,
            &binding,
        )
    }

    fn nodes(&self) -> usize {
        let binding = ProjectBinding::new("one").expect("binding");
        GrafeoQueryReader::open_active(&self.db, Some(&binding))
            .expect("open")
            .query_gql_read_only("MATCH (n:Node) RETURN n.id", 10)
            .expect("query")
            .to_json()["rows"]
            .as_array()
            .map_or(0, Vec::len)
    }

    fn graph(&self) -> PathBuf {
        reopen_complete_grafeo_candidate(&ActivePointer::for_database(&self.db))
            .expect("active generation")
    }

    fn pointer(&self) -> PathBuf {
        PathBuf::from(format!("{}.active", self.db.display()))
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn rebuilt(report: &IndexReportWithDiagnostics) -> bool {
    report.diagnostics.iter().any(|item| item.code == REBUILT)
}

/// 目的：没有文件改动时也要发现图库文件坏了，重建并说明；下一次不再重复说明。
/// 坏在没有内容的位置时不必重建，但图必须仍然完整可读。
#[test]
fn a_flipped_bit_is_found_and_repaired_without_any_source_change() {
    let project = Project::built("flip");
    let nodes = project.nodes();
    assert!(nodes > 1);
    let mut repaired = 0;
    for part in 0..64 {
        let graph = project.graph();
        let mut bytes = std::fs::read(&graph).expect("graph");
        let at = bytes.len() * part / 64;
        bytes[at] ^= 4;
        std::fs::write(&graph, bytes).expect("damage");
        if rebuilt(&project.scan("one").expect("build after damage")) {
            repaired += 1;
            assert!(!rebuilt(&project.scan("one").expect("no change")));
        }
        assert_eq!(project.nodes(), nodes, "第 {part} 处");
    }
    assert!(repaired > 0, "没有一处损坏落在内容上");
}

/// 目的：只有清单丢失或读不懂时，图不必重建，但要重新登记：否则「图是不是最新」一直答不出来。
#[test]
fn a_lost_manifest_is_written_again_without_any_source_change() {
    let project = Project::built("manifest");
    let source = project.root.join("project");
    for content in [None, Some("x")] {
        let manifest = project.graph().with_extension("manifest.json");
        match content {
            None => std::fs::remove_file(&manifest).expect("remove"),
            Some(text) => std::fs::write(&manifest, text).expect("garble"),
        }
        ProjectIndexer::is_graph_current(&source, &project.db).expect_err("no usable manifest");
        let report = project.scan("one").expect("build");
        assert_eq!((report.report.dirty, rebuilt(&report)), (0, false));
        assert!(ProjectIndexer::is_graph_current(&source, &project.db).expect("registered again"));
    }
}

/// 目的：图坏了而源目录又是空的（没挂载、路径写错），不能发布一张空图。
#[test]
fn a_damaged_graph_is_not_replaced_by_an_empty_one() {
    let project = Project::built("empty");
    std::fs::write(project.pointer(), "").expect("damage");
    std::fs::remove_file(project.root.join("project/data/tables/orders.tbl")).expect("unmount");
    let err = project.scan("one").expect_err("nothing to rebuild from");
    assert!(err.to_string().contains("GRAPH_PROJECT_EMPTY"), "{err}");
    assert_eq!(std::fs::read(project.pointer()).expect("pointer"), b"");
}

/// 目的：图属于别的项目时，即使文件校验不通过，也不替它重建。
#[test]
fn another_projects_graph_is_still_refused() {
    let project = Project::built("owner");
    std::fs::remove_file(project.graph().with_extension("manifest.json")).expect("damage");
    let before = std::fs::read(project.pointer()).expect("pointer");
    let err = project.scan("two").expect_err("other project");
    assert!(err.to_string().contains("GRAPH_PROJECT_BINDING"), "{err}");
    assert_eq!(std::fs::read(project.pointer()).expect("pointer"), before);
}

/// 目的：更新版本写的指针不是损坏，不能用旧版本的图顶替。
#[test]
fn a_pointer_from_a_newer_version_is_left_alone() {
    let project = Project::built("newer");
    let newer = std::fs::read_to_string(project.pointer())
        .expect("pointer")
        .replace("\"schema_version\":1", "\"schema_version\":2");
    std::fs::write(project.pointer(), &newer).expect("newer");
    project.scan("one").expect_err("newer format");
    assert_eq!(
        std::fs::read_to_string(project.pointer()).expect("pointer"),
        newer
    );
}

#[test]
fn damaged_publication_cannot_be_claimed_by_a_different_project() {
    for fault in ["pointer", "removed", "missing", "empty"] {
        let project = Project::built(fault);
        let nodes = project.nodes();
        match fault {
            "pointer" => std::fs::write(project.pointer(), "{").unwrap(),
            "removed" => std::fs::remove_file(project.pointer()).unwrap(),
            "missing" => std::fs::remove_file(project.graph()).unwrap(),
            _ => std::fs::write(project.graph(), []).unwrap(),
        }
        let before = std::fs::read(project.pointer()).ok();
        let err = project.scan("two").expect_err(fault);
        assert!(
            err.to_string().contains("GRAPH_PROJECT_BINDING"),
            "{fault}: {err}"
        );
        assert_eq!(std::fs::read(project.pointer()).ok(), before);
        assert!(rebuilt(&project.scan("one").expect(fault)));
        assert_eq!(project.nodes(), nodes);
    }
}

#[test]
fn only_an_intact_bound_graph_can_bootstrap_a_missing_owner() {
    let project = Project::built("bootstrap");
    let owner = project.pointer().with_extension("owner");
    let _ = std::fs::remove_file(&owner);
    project.scan("two").expect_err("wrong owner");
    assert!(!owner.exists());
    project.scan("one").expect("legacy graph");
    assert!(owner.is_file());
    std::fs::write(&owner, "{").unwrap();
    project.scan("one").expect_err("unreadable owner");
    std::fs::remove_file(owner).unwrap();
    std::fs::write(project.graph(), []).unwrap();
    project.scan("two").expect_err("unproven owner");
    std::fs::remove_file(project.pointer()).unwrap();
    project.scan("two").expect_err("orphaned publication");
}

#[test]
fn an_unknown_manifest_format_does_not_trigger_recovery() {
    let project = Project::built("new-manifest");
    let manifest = project.graph().with_extension("manifest.json");
    let before = std::fs::read(project.pointer()).unwrap();
    std::fs::write(&manifest, r#"{"schema_version":2}"#).unwrap();
    let error = project.scan("one").expect_err("unknown format");
    assert!(
        error.to_string().contains("GRAPH_COMMIT_REFRESH_REQUIRED"),
        "{error}"
    );
    assert_eq!(std::fs::read(project.pointer()).unwrap(), before);
}

#[test]
fn publishing_a_change_reopens_the_new_generation_and_rechecks_ownership() {
    let project = Project::built("republish");
    let old = project.graph();
    let count = project.nodes();
    std::fs::write(project.root.join("project/data/tables/orders.tbl"),
        r#"{"dimensions":[{"name":"ID","dbfield":"ID"},{"name":"qty","dbfield":"qty"}],"measures":[],"properties":{"dbTableName":"orders"}}"#).unwrap();
    assert_eq!(project.scan("one").unwrap().report.dirty, 1);
    assert_ne!(project.graph(), old);
    assert_eq!(project.nodes(), count + 1);
    project.scan("two").expect_err("different owner");
    assert_eq!(project.scan("one").unwrap().report.dirty, 0);
}

/// 恢复备份时可能把两个库的指针放反。查询只能读逻辑库和候选共同确认的项目。
#[test]
fn both_readers_refuse_a_misplaced_pointer_and_never_initialize_a_missing_graph() {
    use metadata_checker::runtime::{GraphRuntime, RuntimeMode};
    let project = Project::built("read-ownership");
    let binding = ProjectBinding::new("one").unwrap();
    let other = ProjectBinding::new("two").unwrap();
    let second = project.root.join("other.grafeo");
    ProjectIndexer::scan_with_diagnostics_for_project(
        &project.root.join("project"),
        &second,
        &other,
    )
    .unwrap();
    let original = std::fs::read(project.pointer()).unwrap();
    let foreign = std::fs::read(ActivePointer::for_database(&second).path()).unwrap();
    let refuse = |owner: &ProjectBinding| {
        assert!(GrafeoQueryReader::open_active(&project.db, Some(owner)).is_err());
        assert!(
            GraphRuntime::load_with_project_dir_and_mode_for_project(
                &project.db,
                None::<&std::path::Path>,
                RuntimeMode::OneShot,
                owner
            )
            .is_err()
        );
        assert!(!project.db.exists());
    };
    std::fs::write(project.pointer(), &foreign).unwrap();
    refuse(&other);
    refuse(&binding);
    assert_eq!(std::fs::read(project.pointer()).unwrap(), foreign);
    std::fs::remove_file(project.pointer()).unwrap();
    refuse(&binding);
    refuse(&other);
    std::fs::write(project.pointer(), original).unwrap();
    assert!(project.nodes() > 1);
    let graph = project.graph();
    std::fs::write(&graph, []).unwrap();
    refuse(&binding);
    assert_eq!(std::fs::metadata(graph).unwrap().len(), 0);
}

/// 正常读者拒绝目录，修复时也不能把一个目录当成候选图库递归复制或清理。
#[test]
fn a_directory_in_place_of_the_candidate_is_never_copied() {
    let project = Project::built("directory-candidate");
    let count = project.nodes();
    let bad = project.graph();
    std::fs::remove_file(&bad).unwrap();
    std::fs::create_dir(&bad).unwrap();
    let other = bad.join("unrelated");
    std::fs::write(&other, b"keep").unwrap();
    project.scan("wrong-owner").expect_err("ownership");
    assert!(rebuilt(&project.scan("one").unwrap()));
    assert_eq!(project.nodes(), count);
    assert_eq!(std::fs::read(&other).unwrap(), b"keep");
    assert!(
        !std::fs::read_dir(&project.root)
            .unwrap()
            .flatten()
            .any(|entry| entry.path() != bad && entry.path().join("unrelated").exists())
    );
}

/// 源目录仍在同步，两个写入者不能各自基于同一旧代构建，后发布的旧副本会盖住新内容。
/// 进程间锁只约束构建；读请求仍能读到上一次完整发布。
#[test]
fn a_scan_waits_for_the_logical_database_writer_while_reads_continue() {
    use std::sync::mpsc;
    use std::time::Duration;
    let project = Project::built("writers");
    let initial = project.nodes();
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .read(true)
        .open(project.pointer().with_extension("lock"))
        .unwrap();
    fs2::FileExt::lock_exclusive(&file).unwrap();
    std::fs::write(
        project.root.join("project/new.spg"),
        r#"{"canvas":{"id":"canvas","type":"canvas"}}"#,
    )
    .unwrap();
    std::thread::scope(|s| {
        let (send, rx) = mpsc::channel();
        let (ready, started) = mpsc::channel();
        let project = &project;
        s.spawn(move || {
            ready.send(()).unwrap();
            send.send(project.scan("one")).unwrap();
        });
        started.recv().unwrap();
        let blocked = matches!(
            rx.recv_timeout(Duration::from_millis(350)),
            Err(mpsc::RecvTimeoutError::Timeout)
        );
        let while_locked = project.nodes();
        fs2::FileExt::unlock(&file).unwrap();
        assert!(blocked, "scan did not wait for the writer");
        assert_eq!(while_locked, initial);
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(15))
                .unwrap()
                .unwrap()
                .report
                .dirty,
            1
        );
    });
    assert!(project.nodes() > initial);
}
