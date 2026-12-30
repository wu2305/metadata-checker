#![cfg(feature = "cli-local")]
//! M54 Task 4：FileMirrorSync 差量写、删除与改名测试
//!
//! 验证 apply_changeset_to_mirror：仅变更文件被重写、fetch 次数等于
//! 非删除事件数、删除移除镜像并标记 manifest、改名后新路径存在且
//! manifest 只保留新路径、内容一致时跳过写入。

use std::cell::Cell;
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Result, anyhow};

use metadata_checker::diff_refresh::{
    ChangeSet, ChangedRemoteFile, MetaFilesWatermark, SourceCursor, apply_changeset_to_mirror,
};
use metadata_checker::remote_metadata::{
    MetadataContentType, RemoteFileContent, RemoteFileInfo, RemoteFileRef,
};
use metadata_checker::session::RemoteSessionProvider;
use metadata_checker::session::manifest::SessionManifest;
use metadata_checker::session::remote_provider::{
    RemoteChangeSet, RemoteMetafileEntry, RemoteProjectInfo,
};
use metadata_checker::session::sync::{
    SessionSyncItem, SessionSyncMode, project_mirror_root, sync_remote_files_to_session,
};

static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

/// 每次测试使用独立的临时 session 目录。
fn test_root(name: &str) -> PathBuf {
    let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::SeqCst);
    let pid = std::process::id();
    let path = std::env::temp_dir().join(format!(
        "metadata-checker-m54-mirror-test-{pid}-{seq}-{name}"
    ));
    let _ = fs::remove_dir_all(&path);
    path
}

/// 记录 fetch 次数的 test double provider；内容按 source_path 索引。
struct CountingProvider {
    contents: HashMap<String, RemoteFileContent>,
    fetch_count: Cell<usize>,
}

impl CountingProvider {
    fn new() -> Self {
        Self {
            contents: HashMap::new(),
            fetch_count: Cell::new(0),
        }
    }

    fn register(&mut self, path: &str, file_id: &str, revision: &str, raw_text: &str) {
        self.contents.insert(
            path.to_string(),
            RemoteFileContent {
                source_path: path.to_string(),
                file_id: Some(file_id.to_string()),
                revision: Some(revision.to_string()),
                content_type: MetadataContentType::from_extension(
                    path.rsplit('.').next().unwrap_or(""),
                ),
                raw_text: raw_text.to_string(),
            },
        );
    }
}

impl RemoteSessionProvider for CountingProvider {
    fn list_projects(&self) -> Result<Vec<RemoteProjectInfo>> {
        Err(anyhow!("test double does not support list_projects"))
    }

    fn list_metafiles(&self, _project_ref: &str) -> Result<Vec<RemoteMetafileEntry>> {
        Err(anyhow!("test double does not support list_metafiles"))
    }

    fn fetch_metafile_info(&self, _file_ref: &RemoteFileRef) -> Result<RemoteFileInfo> {
        Err(anyhow!("test double does not support fetch_metafile_info"))
    }

    fn fetch_metafile_content(&self, file_ref: &RemoteFileRef) -> Result<RemoteFileContent> {
        self.fetch_count.set(self.fetch_count.get() + 1);
        self.contents
            .get(&file_ref.source_path)
            .cloned()
            .ok_or_else(|| anyhow!("no content for {}", file_ref.source_path))
    }

    fn fetch_changed_since(
        &self,
        _project_ref: &str,
        _since_revision: &str,
    ) -> Result<RemoteChangeSet> {
        Err(anyhow!("test double does not support fetch_changed_since"))
    }
}

fn make_manifest() -> SessionManifest {
    SessionManifest::new(
        "s1",
        "https://bi.test",
        "proj",
        "proj",
        "remote",
        "graph.redb",
        1,
    )
}

/// 用既有 sync 通路构造初始 mirror + manifest 状态。
fn seed_file(
    root: &std::path::Path,
    manifest: &mut SessionManifest,
    path: &str,
    file_id: &str,
    revision: &str,
    raw_text: &str,
) {
    let content = RemoteFileContent {
        source_path: path.to_string(),
        file_id: Some(file_id.to_string()),
        revision: Some(revision.to_string()),
        content_type: MetadataContentType::from_extension(path.rsplit('.').next().unwrap_or("")),
        raw_text: raw_text.to_string(),
    };
    sync_remote_files_to_session(
        root,
        manifest,
        &[SessionSyncItem::new(content)],
        SessionSyncMode::Partial,
    )
    .expect("seed mirror file");
}

fn active_event(
    event_id: &str,
    file_id: &str,
    source_path: &str,
    previous_source_path: Option<&str>,
    updated_at_ms: u64,
) -> ChangedRemoteFile {
    ChangedRemoteFile {
        event_id: event_id.to_string(),
        file_id: file_id.to_string(),
        source_path: source_path.to_string(),
        previous_source_path: previous_source_path.map(str::to_string),
        content_type: MetadataContentType::SuperPage,
        updated_at_ms,
        deleted: false,
    }
}

fn delete_event(
    event_id: &str,
    file_id: &str,
    source_path: &str,
    updated_at_ms: u64,
) -> ChangedRemoteFile {
    ChangedRemoteFile {
        event_id: event_id.to_string(),
        file_id: file_id.to_string(),
        source_path: source_path.to_string(),
        previous_source_path: None,
        content_type: MetadataContentType::SuperPage,
        updated_at_ms,
        deleted: true,
    }
}

/// manifest 记录断言辅助：按路径取记录。
fn manifest_record<'a>(
    manifest: &'a SessionManifest,
    source_path: &str,
) -> Option<&'a metadata_checker::session::manifest::RemoteSessionFile> {
    manifest
        .files
        .iter()
        .find(|file| file.source_path == source_path)
}

fn mirror_read(root: &std::path::Path, source_path: &str) -> String {
    fs::read_to_string(project_mirror_root(root).join(source_path)).expect("read mirror file")
}

/// 仅 page_a 更新时 page_b 字节不变，fetch 次数等于非删除事件数。
#[test]
fn m54_diff_refresh_mirror_updates_only_changed_file_and_fetches_active_events() {
    let root = test_root("update-only");
    let mut manifest = make_manifest();
    seed_file(&root, &mut manifest, "app/page_a.spg", "file-a", "1", "A1");
    seed_file(&root, &mut manifest, "app/page_b.spg", "file-b", "1", "B1");

    let mut provider = CountingProvider::new();
    provider.register("app/page_a.spg", "file-a", "2", "A2");

    let changeset = ChangeSet::new(
        vec![active_event(
            "active:file-a:2",
            "file-a",
            "app/page_a.spg",
            None,
            1000,
        )],
        MetaFilesWatermark {
            active: SourceCursor::new(1000, vec!["active:file-a:2".into()]),
            deleted: SourceCursor::new(0, Vec::new()),
        },
    );
    let report = apply_changeset_to_mirror(&root, &mut manifest, &changeset, &provider)
        .expect("apply changeset");

    assert_eq!(report.written, 1);
    assert_eq!(report.deleted, 0);
    assert_eq!(report.renamed, 0);
    assert_eq!(report.unchanged, 0);
    // fetch 次数等于非删除事件数
    assert_eq!(provider.fetch_count.get(), 1);
    // page_a 更新、page_b 字节不变
    assert_eq!(mirror_read(&root, "app/page_a.spg"), "A2");
    assert_eq!(mirror_read(&root, "app/page_b.spg"), "B1");
    // manifest：page_a revision 推进，page_b 记录不受影响
    assert_eq!(
        manifest_record(&manifest, "app/page_a.spg")
            .expect("page_a record")
            .revision
            .as_deref(),
        Some("2")
    );
    assert_eq!(
        manifest_record(&manifest, "app/page_b.spg")
            .expect("page_b record")
            .revision
            .as_deref(),
        Some("1")
    );
    let _ = fs::remove_dir_all(root);
}

/// 删除事件移除 mirror 文件并把 manifest 记录标为 deleted，且不触发 fetch。
#[test]
fn m54_diff_refresh_mirror_delete_removes_file_and_marks_manifest_deleted() {
    let root = test_root("delete");
    let mut manifest = make_manifest();
    seed_file(&root, &mut manifest, "app/page_c.spg", "file-c", "1", "C1");

    let provider = CountingProvider::new();
    let changeset = ChangeSet::new(
        vec![delete_event(
            "deleted:uuid-c-1",
            "file-c",
            "app/page_c.spg",
            1001,
        )],
        MetaFilesWatermark {
            active: SourceCursor::new(0, Vec::new()),
            deleted: SourceCursor::new(1001, vec!["deleted:uuid-c-1".into()]),
        },
    );
    let report = apply_changeset_to_mirror(&root, &mut manifest, &changeset, &provider)
        .expect("apply changeset");

    assert_eq!(report.deleted, 1);
    assert_eq!(report.written, 0);
    assert_eq!(provider.fetch_count.get(), 0);
    assert!(!project_mirror_root(&root).join("app/page_c.spg").exists());
    let record = manifest_record(&manifest, "app/page_c.spg").expect("page_c record");
    assert_eq!(record.deleted, true);
    let _ = fs::remove_dir_all(root);
}

/// 同 file_id 改名：新路径内容存在、旧路径不存在、manifest 只保留新路径。
#[test]
fn m54_diff_refresh_mirror_rename_moves_path_and_keeps_single_manifest_record() {
    let root = test_root("rename");
    let mut manifest = make_manifest();
    seed_file(
        &root,
        &mut manifest,
        "app/old_name.spg",
        "file-d",
        "1",
        "D1",
    );

    let mut provider = CountingProvider::new();
    provider.register("app/new_name.spg", "file-d", "2", "D2");

    let changeset = ChangeSet::new(
        vec![active_event(
            "active:file-d:2",
            "file-d",
            "app/new_name.spg",
            Some("app/old_name.spg"),
            1002,
        )],
        MetaFilesWatermark {
            active: SourceCursor::new(1002, vec!["active:file-d:2".into()]),
            deleted: SourceCursor::new(0, Vec::new()),
        },
    );
    let report = apply_changeset_to_mirror(&root, &mut manifest, &changeset, &provider)
        .expect("apply changeset");

    assert_eq!(report.renamed, 1);
    assert_eq!(report.written, 0);
    assert_eq!(provider.fetch_count.get(), 1);
    // 新路径内容存在、旧路径不存在
    assert_eq!(mirror_read(&root, "app/new_name.spg"), "D2");
    assert!(!project_mirror_root(&root).join("app/old_name.spg").exists());
    // manifest 只保留新路径记录
    assert!(manifest_record(&manifest, "app/old_name.spg").is_none());
    let records: Vec<_> = manifest
        .files
        .iter()
        .filter(|file| file.file_id.as_deref() == Some("file-d"))
        .collect();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].source_path, "app/new_name.spg");
    assert_eq!(records[0].revision.as_deref(), Some("2"));
    assert_eq!(records[0].deleted, false);
    let _ = fs::remove_dir_all(root);
}

/// 拉取内容与本地 hash 一致时跳过写入，计入 unchanged（fetch 仍发生）。
#[test]
fn m54_diff_refresh_mirror_unchanged_content_skips_write() {
    let root = test_root("unchanged");
    let mut manifest = make_manifest();
    seed_file(&root, &mut manifest, "app/page_a.spg", "file-a", "1", "A1");

    let mut provider = CountingProvider::new();
    provider.register("app/page_a.spg", "file-a", "2", "A1");

    let changeset = ChangeSet::new(
        vec![active_event(
            "active:file-a:2",
            "file-a",
            "app/page_a.spg",
            None,
            1000,
        )],
        MetaFilesWatermark {
            active: SourceCursor::new(1000, vec!["active:file-a:2".into()]),
            deleted: SourceCursor::new(0, Vec::new()),
        },
    );
    let report = apply_changeset_to_mirror(&root, &mut manifest, &changeset, &provider)
        .expect("apply changeset");

    assert_eq!(report.unchanged, 1);
    assert_eq!(report.written, 0);
    assert_eq!(provider.fetch_count.get(), 1);
    assert_eq!(mirror_read(&root, "app/page_a.spg"), "A1");
    let _ = fs::remove_dir_all(root);
}

fn apply(
    root: &std::path::Path,
    manifest: &mut SessionManifest,
    events: Vec<ChangedRemoteFile>,
    provider: &CountingProvider,
) -> Result<metadata_checker::diff_refresh::MirrorApplyReport> {
    apply_changeset_to_mirror(
        root,
        manifest,
        &ChangeSet::new(
            events,
            MetaFilesWatermark {
                active: SourceCursor::new(500, vec![]),
                deleted: SourceCursor::new(500, vec![]),
            },
        ),
        provider,
    )
}

/// bootstrap 会把改名事件的旧路径带回来。两页交换名字后，B 的旧路径刚好成了 A 的新路径。
#[test]
fn swapping_paths_keeps_both_pages_and_their_file_identities() {
    let root = test_root("swap");
    let mut manifest = make_manifest();
    let mut provider = CountingProvider::new();
    let a = "app/a.spg";
    let b = "app/b.spg";
    seed_file(&root, &mut manifest, a, "one", "1", "one-v1");
    seed_file(&root, &mut manifest, b, "two", "1", "two-v1");
    // 模拟两个文件在改名前均已入图，确保互换时可追踪各自的旧确认值。
    for file in &mut manifest.files {
        file.indexed_hash.clone_from(&file.hash);
    }
    let prior = manifest.clone();
    provider.register(b, "one", "2", "one-v2");
    provider.register(a, "two", "2", "two-v2");
    let events = vec![
        active_event("active:one:2", "one", b, Some(a), 100),
        active_event("active:two:2", "two", a, Some(b), 100),
    ];
    for _ in 0..2 {
        apply(&root, &mut manifest, events.clone(), &provider).unwrap();
        assert_eq!(manifest.files.len(), 2);
        for (new, old, id, content) in [(a, b, "two", "two-v2"), (b, a, "one", "one-v2")] {
            assert_eq!(mirror_read(&root, new), content);
            let file = manifest_record(&manifest, new).unwrap();
            assert_eq!(file.file_id.as_deref(), Some(id));
            assert_eq!(
                file.indexed_hash,
                manifest_record(&prior, old).unwrap().indexed_hash
            );
            assert!(file.needs_index_retry());
        }
    }
    let _ = fs::remove_dir_all(root);
}

/// bootstrap 同毫秒按 event_id 排序，active 先于 deleted。旧 file_id 的删除不得撤回另一条新记录。
#[test]
fn old_delete_cannot_erase_a_replacement_at_the_same_path() {
    let root = test_root("replace-path");
    let mut manifest = make_manifest();
    let mut provider = CountingProvider::new();
    let p = "app/keep.spg";
    seed_file(&root, &mut manifest, p, "old", "1", "old");
    provider.register(p, "new", "1", "new");
    apply(
        &root,
        &mut manifest,
        vec![
            active_event("active:new:1", "new", p, None, 200),
            delete_event("deleted:old", "old", p, 200),
        ],
        &provider,
    )
    .unwrap();
    assert_eq!(
        fs::read_to_string(project_mirror_root(&root).join(p))
            .ok()
            .as_deref(),
        Some("new")
    );
    assert_eq!(manifest.files.len(), 1);
    assert!(!manifest.files[0].deleted);
    assert_eq!(manifest.files[0].file_id.as_deref(), Some("new"));
    assert!(manifest.files[0].needs_index_retry());
    let _ = fs::remove_dir_all(root);
}

/// 镜像记录相同不说明文件内容相同，重投必须能修复被移走、截断或同长度改写的文件。
#[test]
fn fetched_content_repairs_a_missing_or_changed_mirror() {
    let root = test_root("repair");
    let mut manifest = make_manifest();
    let mut provider = CountingProvider::new();
    let p = "app/keep.spg";
    seed_file(&root, &mut manifest, p, "id", "1", "good");
    provider.register(p, "id", "2", "good");
    let path = project_mirror_root(&root).join(p);
    for bytes in [None, Some("evil"), Some("")] {
        if let Some(s) = bytes {
            fs::write(&path, s).unwrap();
        } else {
            fs::remove_file(&path).unwrap();
        }
        let r = apply(
            &root,
            &mut manifest,
            vec![active_event("active:id:2", "id", p, None, 200)],
            &provider,
        )
        .unwrap();
        assert_eq!(r.written, 1);
        assert_eq!(mirror_read(&root, p), "good");
        assert_eq!(manifest.files[0].revision.as_deref(), Some("2"));
    }
    let _ = fs::remove_dir_all(root);
}

/// 后一次下载失败时，第一次下载与前面的删除都不可提前生效。重试同一批仍能完整替换。
#[test]
fn a_late_fetch_failure_keeps_files_and_manifest_together() {
    let root = test_root("late-download");
    let mut manifest = make_manifest();
    let a = "app/a.spg";
    let b = "app/b.spg";
    let c = "app/c.spg";
    seed_file(&root, &mut manifest, a, "a", "1", "old-a");
    seed_file(&root, &mut manifest, b, "b", "1", "old-b");
    let mut provider = CountingProvider::new();
    provider.register(a, "a", "2", "new-a");
    let original = manifest.clone();
    let events = vec![
        delete_event("deleted:b", "b", b, 1),
        active_event("active:a:2", "a", a, None, 2),
        active_event("active:c:1", "c", c, None, 3),
    ];
    assert!(apply(&root, &mut manifest, events.clone(), &provider).is_err());
    assert_eq!(provider.fetch_count.get(), 2);
    assert_eq!(manifest, original);
    assert_eq!(mirror_read(&root, a), "old-a");
    assert_eq!(mirror_read(&root, b), "old-b");
    assert_eq!(
        fs::read_dir(project_mirror_root(&root).join("app"))
            .unwrap()
            .count(),
        2
    );
    provider.register(c, "c", "1", "new-c");
    apply(&root, &mut manifest, events, &provider).unwrap();
    assert_eq!(mirror_read(&root, a), "new-a");
    assert!(!project_mirror_root(&root).join(b).exists());
    assert_eq!(mirror_read(&root, c), "new-c");
    let _ = fs::remove_dir_all(root);
}

/// 服务返回的身份与事件不符时，即使 JSON 合法也不能装到另一个文件名下。
#[test]
fn a_different_file_cannot_supply_the_bytes_for_an_active_event() {
    let path = "app/reference.spg";
    for mismatch in ["path", "id", "version"] {
        let root = test_root(mismatch);
        let mut manifest = make_manifest();
        seed_file(&root, &mut manifest, path, "one", "1", "old");
        let before = manifest.clone();
        let mut provider = CountingProvider::new();
        provider.register(path, "one", "2", "wrong");
        let content = provider.contents.get_mut(path).unwrap();
        match mismatch {
            "path" => content.source_path = "app/other.spg".into(),
            "id" => content.file_id = Some("other".into()),
            _ => content.revision = Some("3".into()),
        }
        let result = apply(
            &root,
            &mut manifest,
            vec![active_event("active:one:2", "one", path, None, 100)],
            &provider,
        );
        assert!(result.is_err(), "正文身份不匹配 {mismatch}");
        assert_eq!(manifest, before);
        assert_eq!(mirror_read(&root, path), "old");
        let _ = fs::remove_dir_all(root);
    }
}

/// 穷举三个文件的所有路径排列、同毫秒事件的所有顺序、有无旧路径提示，随后重放。
/// a 与 b 的内容相同，c 保持原内容。只看文件个数和摘要集合不足以判断改名归属。
#[test]
fn replaying_three_way_moves_is_independent_of_event_order() {
    const PERMS: [[usize; 3]; 6] = [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ];
    let paths = ["app/a.spg", "app/b.spg", "app/c.spg"];
    let ids = ["one", "two", "three"];
    let old = ["shared", "shared", "stable"];
    let new = ["shared", "new", "stable"];
    for targets in PERMS {
        for order in PERMS {
            for hint in [false, true] {
                let root = test_root("permutations");
                let mut manifest = make_manifest();
                let mut provider = CountingProvider::new();
                for i in 0..3 {
                    seed_file(&root, &mut manifest, paths[i], ids[i], "1", old[i]);
                    provider.register(paths[targets[i]], ids[i], "2", new[i]);
                }
                for file in &mut manifest.files {
                    file.indexed_hash.clone_from(&file.hash);
                }
                let events = order.map(|i| {
                    active_event(
                        &format!("active:{}:2", ids[i]),
                        ids[i],
                        paths[targets[i]],
                        hint.then_some(paths[i]),
                        777,
                    )
                });
                for pass in 0..2 {
                    let report = apply(&root, &mut manifest, events.to_vec(), &provider).unwrap();
                    if pass == 1 {
                        assert_eq!(report.unchanged, 3);
                    }
                    assert_eq!(manifest.files.len(), 3);
                    for i in 0..3 {
                        let path = paths[targets[i]];
                        let file = manifest_record(&manifest, path).unwrap();
                        assert_eq!(file.file_id.as_deref(), Some(ids[i]));
                        assert_eq!(file.revision.as_deref(), Some("2"));
                        assert_eq!(mirror_read(&root, path), new[i]);
                        assert!(!file.deleted);
                        assert_eq!(
                            file.needs_index_retry(),
                            targets[i] != i || new[i] != old[i],
                            "路径 {targets:?} 顺序 {order:?} 提示 {hint} 重放 {pass} 文件 {i}"
                        );
                    }
                }
                let _ = fs::remove_dir_all(root);
            }
        }
    }
}
