//! M41.10-A: 远程 provider -> session 同步
//!
//! 使用 RemoteSessionProvider 拉取内容，调用 sync_remote_files_to_session 写入 mirror。
//! 覆盖 partial / full 两种同步模式。

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};

use crate::ownership::ProjectBinding;
use crate::remote_metadata::{MetadataContentType, RemoteFileRef};

use crate::graph_store::IndexReport;
use crate::session::remote_provider::fetch_session_content;
use crate::session::{
    RemoteSessionProvider, SessionManager,
    manifest::RemoteSessionFile,
    sync::{
        SessionSyncItem, SessionSyncMode, SessionSyncReport, checked_relative_path,
        project_mirror_root, sync_remote_files_to_session,
    },
};

/// 远程发现与筛选参数。
#[derive(Debug, Clone)]
pub struct SessionRefreshFilter {
    /// 目录/模块筛选条件。
    pub module: Option<String>,
    /// 精确 source_path 筛选条件。
    pub source_path: Option<String>,
    /// 精确 file_id 筛选条件。
    pub file_id: Option<String>,
    /// 当前页面优先顺序标记。
    pub current_source_path: Option<String>,
}

/// 刷新作用域的实际粒度。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RefreshScopeKind {
    Project,
    Module,
    SourcePath,
    FileId,
    Compound,
}

/// 刷新作用域的推断来源。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RefreshScopeResolution {
    Explicit,
    Auto,
    Fallback,
}

/// 会话刷新作用域声明。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RefreshScope {
    /// 作用域类型。
    pub kind: RefreshScopeKind,
    /// 作用域对应值，未命中单一显式条件时为空。
    pub value: Option<String>,
    /// 作用域来源。
    pub resolution: RefreshScopeResolution,
    /// 当前返回是否为显式应用范围。
    pub applied: bool,
    /// 可审计的过滤选择器，按 module/source_path/file_id 展示。
    pub selectors: Vec<String>,
    /// 无法显式确认时的回落原因。
    pub fallback_reason: Option<String>,
}

impl Default for RefreshScope {
    fn default() -> Self {
        RefreshScope {
            kind: RefreshScopeKind::Project,
            value: None,
            resolution: RefreshScopeResolution::Fallback,
            applied: false,
            selectors: Vec::new(),
            fallback_reason: Some("refresh scope fallback to project scope".to_string()),
        }
    }
}

/// 从筛选条件解析可审计的刷新作用域。
pub fn resolve_refresh_scope(filter: Option<&SessionRefreshFilter>) -> RefreshScope {
    let mut selectors = Vec::new();
    let mut explicit_kind = None;
    let mut explicit_value = None;

    if let Some(filter) = filter {
        if let Some(module) = &filter.module {
            selectors.push(format!("module:{module}"));
            if explicit_kind.is_none() {
                explicit_kind = Some(RefreshScopeKind::Module);
                explicit_value = Some(module.clone());
            }
        }
        if let Some(source_path) = &filter.source_path {
            selectors.push(format!("source_path:{source_path}"));
            if explicit_kind.is_none() {
                explicit_kind = Some(RefreshScopeKind::SourcePath);
                explicit_value = Some(source_path.clone());
            }
        }
        if let Some(file_id) = &filter.file_id {
            selectors.push(format!("file_id:{file_id}"));
            if explicit_kind.is_none() {
                explicit_kind = Some(RefreshScopeKind::FileId);
                explicit_value = Some(file_id.clone());
            }
        }
    }

    if selectors.len() > 1 {
        return RefreshScope {
            kind: RefreshScopeKind::Compound,
            value: None,
            resolution: RefreshScopeResolution::Explicit,
            applied: true,
            selectors,
            fallback_reason: None,
        };
    }

    if selectors.len() == 1 {
        return RefreshScope {
            kind: explicit_kind.unwrap_or(RefreshScopeKind::Project),
            value: explicit_value,
            resolution: RefreshScopeResolution::Explicit,
            applied: true,
            selectors,
            fallback_reason: None,
        };
    }

    if let Some(current_source_path) = filter.and_then(|candidate| {
        candidate
            .current_source_path
            .as_ref()
            .filter(|path| !path.trim().is_empty())
            .cloned()
    }) {
        return RefreshScope {
            kind: RefreshScopeKind::SourcePath,
            value: Some(current_source_path.clone()),
            resolution: RefreshScopeResolution::Auto,
            applied: false,
            selectors: vec![format!("source_path:{current_source_path}")],
            fallback_reason: Some("current_source_path is an ordering hint".to_string()),
        };
    }

    RefreshScope::default()
}

/// 远程刷新文件处理统计。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SessionRefreshFileReport {
    /// 发现到的远程文件总量（仅按筛选器后的集合统计）。
    pub discovered: usize,
    /// 成功进入可分析队列的文件数（仅 .spg/.tbl）。
    pub analyzable: usize,
    /// 成功写入 session 的文件数。
    pub synced: usize,
    /// 跳过文件数（不可分析/非目标/已跳过）。
    pub skipped: usize,
    /// 获取失败文件数。
    pub failed: usize,
    /// 本次刷新的作用域声明。
    pub scope: RefreshScope,
}

/// 远程刷新诊断。
#[derive(Debug, Clone)]
pub struct SessionRefreshDiagnostic {
    /// 诊断码。
    pub code: String,
    /// 诊断消息。
    pub message: String,
}

/// 从远程 provider 同步项目元数据到本地 session。
pub fn sync_project_from_remote(
    provider: &dyn RemoteSessionProvider,
    manager: &SessionManager,
    session_id: &str,
    project_ref: &str,
    mode: SessionSyncMode,
) -> Result<SessionSyncReport> {
    let (report, _, _) = sync_project_from_remote_with_filter(
        provider,
        manager,
        session_id,
        project_ref,
        mode,
        None,
    )?;
    Ok(report)
}

/// 带筛选能力的远程同步核心逻辑，返回 sync 报告、文件报告与诊断。
pub fn sync_project_from_remote_with_filter(
    provider: &dyn RemoteSessionProvider,
    manager: &SessionManager,
    session_id: &str,
    project_ref: &str,
    mode: SessionSyncMode,
    filter: Option<&SessionRefreshFilter>,
) -> Result<(
    SessionSyncReport,
    SessionRefreshFileReport,
    Vec<SessionRefreshDiagnostic>,
)> {
    let session_dir = manager.session_dir(session_id);
    let mut manifest = manager.read_manifest(session_id)?;
    anyhow::ensure!(
        manifest.project_ref == project_ref,
        "GRAPH_PROJECT_BINDING_MISMATCH: session belongs to a different project"
    );

    let remote_files = provider
        .list_metafiles(project_ref)
        .with_context(|| format!("failed to list metafiles for project {}", project_ref))?;

    for entry in &remote_files {
        anyhow::ensure!(
            entry.project_ref == project_ref,
            "GRAPH_PROJECT_BINDING_MISMATCH: file belongs to a different project"
        );
        validate_remote_entry(entry)?;
    }

    let mut diagnostics = Vec::new();
    let filtered = filter_remote_entries(&remote_files, filter);
    let is_filter_miss = filter.is_some_and(has_entry_filter) && filtered.is_empty();
    if is_filter_miss {
        diagnostics.push(SessionRefreshDiagnostic {
            code: "REMOTE_FILTER_MISS".to_string(),
            message: format!("remote filter matched no files for project {}", project_ref),
        });
    }
    let ordered = order_remote_entries(filtered, filter);

    let mut file_report = SessionRefreshFileReport {
        scope: resolve_refresh_scope(filter),
        ..SessionRefreshFileReport::default()
    };
    file_report.discovered = ordered.len();
    // 同一个路径可同时出现在新文件与旧墓碑中。下载失败也不能删除旧镜像，
    // 改名时要按稳定的文件 ID 保护先前路径。
    let mut active = HashSet::new();
    let mut tombstones = HashMap::new();
    let mut active_ids = HashSet::new();
    for entry in &ordered {
        if entry.deleted {
            tombstones.insert(entry.source_path.as_str(), entry);
        } else if is_analyzable_entry(entry) {
            if let Some(id) = entry.file_id.as_deref() {
                anyhow::ensure!(
                    active_ids.insert(id),
                    "SESSION_PATH_CONFLICT: same file at multiple active paths: {id}"
                );
            }
            anyhow::ensure!(
                active.insert(entry.source_path.as_str()),
                "SESSION_PATH_CONFLICT: multiple active files at {}",
                entry.source_path
            );
        }
    }
    let mut sync_items = Vec::new();
    let mut failed_ids = HashSet::new();
    for entry in &ordered {
        if !entry.deleted && is_analyzable_entry(entry) {
            file_report.analyzable += 1;
            let file_ref = file_ref_from_entry(entry)?;
            match fetch_session_content(provider, &file_ref).with_context(|| {
                format!(
                    "failed to fetch content for {} in project {}",
                    entry.source_path, project_ref
                )
            }) {
                Ok(content) => {
                    sync_items.push(SessionSyncItem {
                        content,
                        etag: entry.etag.clone(),
                        mtime: entry.mtime,
                        size: entry.size,
                    });
                    file_report.synced += 1;
                }
                Err(error) => {
                    file_report.failed += 1;
                    failed_ids.extend(entry.file_id.as_deref());
                    diagnostics.push(SessionRefreshDiagnostic {
                        code: "REMOTE_FETCH_FAILED".to_string(),
                        message: error.to_string(),
                    });
                }
            }
        } else if !entry.deleted {
            file_report.skipped += 1;
            diagnostics.push(SessionRefreshDiagnostic {
                code: "UNSUPPORTED_FILE_TYPE".to_string(),
                message: format!("skip unsupported entry {}", entry.source_path),
            });
        }
    }

    // 部分下载失败时，独立的成功文件可以更新；改名链上相互占用的路径必须
    // 一起成功。否则 A→B 落盘会覆盖 B 的旧内容，而 B→A 失败后只剩下两份 A。
    if file_report.failed > 0 {
        let fetched: HashSet<_> = sync_items
            .iter()
            .map(|item| item.content.source_path.as_str())
            .collect();
        for prior in manifest.files.iter().filter(|f| !f.deleted) {
            let Some(id) = prior.file_id.as_deref() else {
                continue;
            };
            let path = prior.source_path.as_str();
            if active.contains(path) && active_ids.contains(id) {
                anyhow::ensure!(
                    fetched.contains(path) != failed_ids.contains(id),
                    "SESSION_PATH_CONFLICT: incomplete rename at {path}; retry the download"
                );
            }
        }
    }

    let mut report = sync_remote_files_to_session(
        &session_dir,
        &mut manifest,
        &sync_items,
        SessionSyncMode::Partial,
    )
    .with_context(|| format!("failed to sync files to session {}", session_id))?;

    let infer_deletions = mode == SessionSyncMode::Full && !is_filter_miss;
    for file in &mut manifest.files {
        let path = file.source_path.as_str();
        let deleted = tombstones.remove(path);
        if active.contains(path)
            || file
                .file_id
                .as_deref()
                .is_some_and(|id| failed_ids.contains(id))
        {
            continue;
        }
        // 墓碑的身份属于旧文件。只对同一文件生效，特别是局部刷新不能删除新主人。
        let applies = deleted
            .filter(|e| file.file_id.is_none() || e.file_id.is_none() || file.file_id == e.file_id);
        if let Some(entry) = applies {
            let changed = !file.deleted;
            file.file_id.clone_from(&entry.file_id);
            file.revision.clone_from(&entry.revision);
            file.etag.clone_from(&entry.etag);
            file.mtime = entry.mtime;
            file.size = entry.size;
            file.deleted = true;
            if remove_mirror_file(&session_dir, path)? || changed {
                report.deleted += 1;
            }
        } else if !file.deleted
            && (
                // 新路径已下载，同一 ID 的旧名已失效，局部同步也不能保留第二份。
                file.file_id
                    .as_deref()
                    .is_some_and(|id| active_ids.contains(id))
                    || (infer_deletions
                        && filter.is_none_or(|f| matches_filter(path, file.file_id.as_deref(), f)))
            )
        {
            remove_mirror_file(&session_dir, path)?;
            file.deleted = true;
            file_report.skipped += 1;
            report.deleted += 1;
        }
    }
    let before = manifest.files.len();
    for (path, entry) in tombstones {
        if active.contains(path)
            || entry
                .file_id
                .as_deref()
                .is_some_and(|id| failed_ids.contains(id))
        {
            continue;
        }
        remove_mirror_file(&session_dir, path)?;
        manifest.files.push(RemoteSessionFile {
            source_path: entry.source_path.clone(),
            file_id: entry.file_id.clone(),
            revision: entry.revision.clone(),
            etag: entry.etag.clone(),
            mtime: entry.mtime,
            size: entry.size,
            hash: None,
            indexed_hash: None,
            deleted: true,
        });
        report.deleted += 1;
    }
    if manifest.files.len() > before {
        manifest
            .files
            .sort_by(|a, b| a.source_path.cmp(&b.source_path));
    }

    if mode == SessionSyncMode::Full && is_filter_miss {
        diagnostics.push(SessionRefreshDiagnostic {
            code: "REMOTE_FILTER_MISS_NO_DELETE".to_string(),
            message: "full sync skipped missing-scope file deletion because filter had no matches"
                .to_string(),
        });
    }

    manager.write_manifest(&manifest)?;

    Ok((report, file_report, diagnostics))
}

fn filter_remote_entries(
    entries: &[crate::session::remote_provider::RemoteMetafileEntry],
    filter: Option<&SessionRefreshFilter>,
) -> Vec<crate::session::remote_provider::RemoteMetafileEntry> {
    let Some(filter) = filter else {
        return entries.to_vec();
    };
    entries
        .iter()
        .filter(|entry| matches_filter(&entry.source_path, entry.file_id.as_deref(), filter))
        .cloned()
        .collect()
}

/// 远端选取与本地删除必须使用同一个筛选交集；当前页只影响下载顺序。
fn matches_filter(path: &str, id: Option<&str>, filter: &SessionRefreshFilter) -> bool {
    filter.module.as_deref().is_none_or(|module| {
        let module = module.trim_end_matches('/');
        path == module
            || path
                .strip_prefix(module)
                .is_some_and(|rest| rest.starts_with('/'))
    }) && filter.source_path.as_deref().is_none_or(|p| p == path)
        && filter.file_id.as_deref().is_none_or(|i| Some(i) == id)
}

fn has_entry_filter(filter: &SessionRefreshFilter) -> bool {
    filter.module.is_some() || filter.source_path.is_some() || filter.file_id.is_some()
}

fn order_remote_entries(
    mut entries: Vec<crate::session::remote_provider::RemoteMetafileEntry>,
    filter: Option<&SessionRefreshFilter>,
) -> Vec<crate::session::remote_provider::RemoteMetafileEntry> {
    let current = filter.and_then(|f| f.current_source_path.as_deref());
    entries.sort_by(|left, right| {
        let left_score = if current == Some(left.source_path.as_str()) {
            0
        } else {
            1
        };
        let right_score = if current == Some(right.source_path.as_str()) {
            0
        } else {
            1
        };
        left_score
            .cmp(&right_score)
            .then(left.source_path.cmp(&right.source_path))
    });
    entries
}

fn is_analyzable_entry(entry: &crate::session::remote_provider::RemoteMetafileEntry) -> bool {
    matches!(
        entry.content_type(),
        MetadataContentType::SuperPage | MetadataContentType::Table
    )
}

fn validate_remote_entry(
    entry: &crate::session::remote_provider::RemoteMetafileEntry,
) -> Result<()> {
    if checked_relative_path(&entry.source_path).is_err() {
        return Err(anyhow!(
            "invalid file ref: source_path '{}' is not a project-internal logical path",
            entry.source_path
        ));
    }
    file_ref_from_entry(entry)?;
    Ok(())
}

fn file_ref_from_entry(
    entry: &crate::session::remote_provider::RemoteMetafileEntry,
) -> Result<RemoteFileRef> {
    let mut request = RemoteFileRef::try_new(
        &entry.project_ref,
        &entry.source_path,
        entry.file_id.clone(),
    )
    .map_err(|e| anyhow!("invalid file ref: {}", e))?;
    request.revision.clone_from(&entry.revision);
    Ok(request)
}

fn remove_mirror_file(session_dir: &std::path::Path, source_path: &str) -> Result<bool> {
    let path = project_mirror_root(session_dir).join(checked_relative_path(source_path)?);
    match fs::remove_file(&path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error)
            .with_context(|| format!("failed to remove deleted remote file {}", path.display())),
    }
}

/// 使用稳定项目绑定构建 session ownership 图。
#[cfg(feature = "cli-local")]
pub fn build_session_graph_for_project(
    session_dir: &std::path::Path,
    graph_db_path: &std::path::Path,
    project_binding: &ProjectBinding,
) -> Result<crate::graph_store::IndexReport> {
    let mirror = crate::session::sync::project_mirror_root(session_dir);
    crate::scanner::indexer::ProjectIndexer::scan_for_project(
        &mirror,
        graph_db_path,
        project_binding,
    )
    .with_context(|| {
        format!(
            "failed to build graph for session {}",
            session_dir.display()
        )
    })
}

/// 兼容旧测试/低层调用的无绑定构图入口；生产 session 必须使用 bound 版本。
#[cfg(feature = "cli-local")]
pub fn build_session_graph(
    session_dir: &std::path::Path,
    graph_db_path: &std::path::Path,
) -> Result<crate::graph_store::IndexReport> {
    let mirror = crate::session::sync::project_mirror_root(session_dir);
    crate::scanner::indexer::ProjectIndexer::scan(&mirror, graph_db_path).with_context(|| {
        format!(
            "failed to build legacy graph for session {}",
            session_dir.display()
        )
    })
}

/// Session 刷新选项。
#[derive(Debug, Clone)]
pub struct SessionRefreshOptions {
    pub session_id: String,
    pub remote_server: String,
    pub project_ref: String,
    pub project_name: String,
    pub sync_mode: SessionSyncMode,
    pub create_if_missing: bool,
    /// 可选的同步筛选条件。
    pub filter: Option<SessionRefreshFilter>,
    /// 可选 graph 数据库路径覆盖。
    pub graph_db_path: Option<PathBuf>,
}

/// Session 刷新报告。
#[derive(Debug, Clone)]
pub struct SessionRefreshReport {
    pub ok: bool,
    pub session_id: String,
    pub project_ref: String,
    pub session_dir: String,
    pub graph_db_path: String,
    pub sync: SessionSyncReport,
    pub files: SessionRefreshFileReport,
    pub diagnostics: Vec<SessionRefreshDiagnostic>,
    pub index: IndexReport,
    pub error: Option<SessionRefreshError>,
}

#[derive(Debug, Clone)]
pub struct SessionRefreshError {
    pub code: String,
    pub message: String,
}

/// 统一的 session refresh runner。
///
/// 覆盖：创建/读取 session -> sync -> build graph -> 统一 report。
#[cfg(feature = "cli-local")]
pub fn refresh_session_from_remote(
    provider: &dyn RemoteSessionProvider,
    manager: &SessionManager,
    options: SessionRefreshOptions,
) -> Result<SessionRefreshReport> {
    let SessionRefreshOptions {
        session_id,
        remote_server,
        project_ref,
        project_name,
        sync_mode,
        create_if_missing,
        filter,
        graph_db_path,
    } = options;

    // 读取或创建 session
    let _manifest = match manager.read_manifest(&session_id) {
        Ok(m) => m,
        Err(err)
            if create_if_missing
                && err
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound)
                && fs::symlink_metadata(manager.manifest_path(&session_id))
                    .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
        {
            manager.create_session(
                &session_id,
                &remote_server,
                &project_ref,
                &project_name,
                "remote",
            )?
        }
        Err(e) => return Err(e),
    };

    let session_dir = manager.session_dir(&session_id);
    let graph_db_path = graph_db_path.unwrap_or_else(|| session_dir.join("graph.redb"));
    if let Some(parent) = graph_db_path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to prepare graph db parent {}", parent.display()))?;
    }

    // 同步远程文件
    let (sync_report, file_report, mut diagnostics) = sync_project_from_remote_with_filter(
        provider,
        manager,
        &session_id,
        &project_ref,
        sync_mode,
        filter.as_ref(),
    )
    .with_context(|| {
        format!(
            "failed to sync project {} to session {}",
            project_ref, session_id
        )
    })?;

    let mut manifest = manager.read_manifest(&session_id)?;
    // 会话只在图发布成功后修改目标库路径、确认成功解析过的内容。镜像与已登记
    // 的摘要若不匹配，扫描阶段就要失败，保留已发布的图及原来的确认记录。
    let project_binding =
        ProjectBinding::new(project_ref.clone()).context("invalid session project binding")?;
    let project_root = project_mirror_root(&session_dir);
    let reader = crate::diff_refresh::mirror::MirrorReader::new(&project_root, &manifest)?;
    let scan = crate::scanner::indexer::ProjectIndexer::scan_mirror(
        &project_root,
        &graph_db_path,
        &project_binding,
        &reader,
    )
    .with_context(|| format!("failed to build graph for session {}", session_id))?;
    drop(reader);
    let failed: HashSet<_> = scan
        .parse_failures
        .iter()
        .map(|failure| failure.logical_path.as_str())
        .collect();
    for file in &mut manifest.files {
        if !file.deleted
            && !failed.contains(file.source_path.as_str())
            && (file.source_path.ends_with(".spg") || file.source_path.ends_with(".tbl"))
        {
            file.indexed_hash.clone_from(&file.hash);
        }
    }
    for failure in scan.parse_failures {
        diagnostics.push(SessionRefreshDiagnostic {
            code: crate::diagnostics::CODE_SCANNER_FILE_PARSE_FAILED.into(),
            message: format!("{}: {}", failure.logical_path, failure.reason),
        });
    }
    manifest.graph_db_path = graph_db_path.to_string_lossy().into_owned();
    manager.write_manifest(&manifest)?;

    Ok(SessionRefreshReport {
        ok: true,
        session_id: session_id.clone(),
        project_ref: project_ref.clone(),
        session_dir: session_dir.to_string_lossy().to_string(),
        graph_db_path: graph_db_path.to_string_lossy().to_string(),
        sync: sync_report,
        files: file_report,
        diagnostics,
        index: scan.report,
        error: None,
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote_metadata::{
        MetadataContentType, RemoteFileContent, RemoteFileInfo, RemoteFileRef,
    };
    use crate::session::remote_provider::{
        InMemoryRemoteSessionProvider, RemoteChangeSet, RemoteMetafileEntry, RemoteProjectInfo,
    };
    use std::fs;
    use std::sync::{Arc, Mutex};

    fn test_root(name: &str) -> std::path::PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::SeqCst);
        std::env::temp_dir().join(format!(
            "metadata-checker-remote-sync-test-{}-{}-{}",
            name,
            std::process::id(),
            id
        ))
    }

    fn options_for_session(db: &std::path::Path) -> SessionRefreshOptions {
        SessionRefreshOptions {
            session_id: "s1".into(),
            remote_server: "https://bi.test".into(),
            project_ref: "proj".into(),
            project_name: "proj".into(),
            sync_mode: SessionSyncMode::Full,
            create_if_missing: true,
            filter: None,
            graph_db_path: Some(db.to_owned()),
        }
    }

    /// 筛选是交集。模块中未命中的兄弟页不能被一次单页刷新删掉。
    #[test]
    fn session_filter_intersection_cannot_delete_siblings() {
        for by_id in [true, false] {
            let root = test_root("filter-intersection");
            let manager = SessionManager::new(&root);
            manager
                .create_session("s1", "https://bi.test", "proj", "proj", "remote")
                .unwrap();
            let mut remote = InMemoryRemoteSessionProvider::new();
            register_project(&mut remote);
            add_page(&mut remote, "app/a.spg", "a", "1", false, "old-a");
            add_page(&mut remote, "app/b.spg", "b", "1", false, "old-b");
            sync_project_from_remote(&remote, &manager, "s1", "proj", SessionSyncMode::Full)
                .unwrap();
            add_page(&mut remote, "app/a.spg", "a", "2", false, "new-a");
            add_page(&mut remote, "app/b.spg", "b", "2", false, "new-b");
            let filter = SessionRefreshFilter {
                module: Some("app".into()),
                source_path: (!by_id).then(|| "app/a.spg".into()),
                file_id: by_id.then(|| "a".into()),
                current_source_path: None,
            };
            let (report, files, _) = sync_project_from_remote_with_filter(
                &remote,
                &manager,
                "s1",
                "proj",
                SessionSyncMode::Full,
                Some(&filter),
            )
            .unwrap();
            assert_eq!(
                (files.discovered, report.written, report.deleted),
                (1, 1, 0)
            );
            let mirror = project_mirror_root(&manager.session_dir("s1"));
            assert_eq!(
                fs::read_to_string(mirror.join("app/a.spg")).unwrap(),
                "new-a"
            );
            assert_eq!(
                fs::read_to_string(mirror.join("app/b.spg")).unwrap(),
                "old-b"
            );
            let _ = fs::remove_dir_all(root);
        }
    }

    /// 文件互换路径，其中一个下载失败。即使路径总数不变，也不能让两条记录都属于同一 ID。
    #[test]
    fn session_incomplete_swap_preserves_both_owners() {
        for mode in [SessionSyncMode::Full, SessionSyncMode::Partial] {
            let root = test_root("incomplete-swap");
            let manager = SessionManager::new(&root);
            manager
                .create_session("s1", "https://bi.test", "proj", "proj", "remote")
                .unwrap();
            let mut initial = InMemoryRemoteSessionProvider::new();
            register_project(&mut initial);
            add_page(&mut initial, "app/Page.spg", "broken", "1", false, "old-b");
            add_page(&mut initial, "app/Broken.spg", "id1", "1", false, "old-a");
            sync_project_from_remote(&initial, &manager, "s1", "proj", mode).unwrap();
            let before = fs::read(manager.manifest_path("s1")).unwrap();
            let attempt =
                sync_project_from_remote(&FailingContentProvider, &manager, "s1", "proj", mode);
            let mirror = project_mirror_root(&manager.session_dir("s1"));
            assert_eq!(
                fs::read_to_string(mirror.join("app/Page.spg")).unwrap(),
                "old-b"
            );
            assert_eq!(
                fs::read_to_string(mirror.join("app/Broken.spg")).unwrap(),
                "old-a"
            );
            assert_eq!(fs::read(manager.manifest_path("s1")).unwrap(), before);
            assert!(format!("{:#}", attempt.unwrap_err()).contains("SESSION_PATH_CONFLICT"));

            let mut retry = InMemoryRemoteSessionProvider::new();
            register_project(&mut retry);
            add_page(&mut retry, "app/Page.spg", "id1", "2", false, "new-a");
            add_page(&mut retry, "app/Broken.spg", "broken", "3", false, "new-b");
            sync_project_from_remote(&retry, &manager, "s1", "proj", mode).unwrap();
            for (path, expected) in [("app/Page.spg", "new-a"), ("app/Broken.spg", "new-b")] {
                assert_eq!(fs::read_to_string(mirror.join(path)).unwrap(), expected);
            }
            let _ = fs::remove_dir_all(root);
        }
    }

    /// 一次局部刷新只下载新名。旧路径的同一文件不能继续作为第二个活动页入图。
    #[test]
    fn session_partial_rename_has_one_live_file_for_the_id() {
        let root = test_root("partial-move");
        let manager = SessionManager::new(&root);
        manager
            .create_session("s1", "https://bi.test", "proj", "proj", "remote")
            .unwrap();
        for (name, rev) in [("app/old.spg", "1"), ("app/new.spg", "2")] {
            let mut remote = InMemoryRemoteSessionProvider::new();
            register_project(&mut remote);
            add_page(&mut remote, name, "same", rev, false, "unchanged");
            sync_project_from_remote(&remote, &manager, "s1", "proj", SessionSyncMode::Partial)
                .unwrap();
            let active: Vec<_> = manager
                .read_manifest("s1")
                .unwrap()
                .files
                .into_iter()
                .filter(|f| !f.deleted)
                .map(|f| f.source_path)
                .collect();
            assert_eq!(active, [name]);
        }
        assert!(
            !project_mirror_root(&manager.session_dir("s1"))
                .join("app/old.spg")
                .exists()
        );
        let _ = fs::remove_dir_all(root);
    }

    /// 改名后下载失败，必须保留同一 ID 的上一份可读镜像，不能按路径差集删除它。
    #[test]
    fn session_failed_rename_keeps_last_page_until_recovery() {
        let root = test_root("failed-rename");
        let manager = SessionManager::new(&root);
        manager
            .create_session("s1", "https://bi.test", "proj", "proj", "remote")
            .unwrap();
        let mirror = project_mirror_root(&manager.session_dir("s1"));
        let mut initial = InMemoryRemoteSessionProvider::new();
        register_project(&mut initial);
        add_page(&mut initial, "app/old.spg", "broken", "1", false, "good");
        sync_project_from_remote(&initial, &manager, "s1", "proj", SessionSyncMode::Full).unwrap();
        let (report, files, _) = sync_project_from_remote_with_filter(
            &FailingContentProvider,
            &manager,
            "s1",
            "proj",
            SessionSyncMode::Full,
            None,
        )
        .unwrap();
        assert_eq!((report.written, report.deleted, files.failed), (1, 0, 1));
        assert_eq!(
            fs::read_to_string(mirror.join("app/old.spg")).unwrap(),
            "good"
        );
        let mut recovered = InMemoryRemoteSessionProvider::new();
        register_project(&mut recovered);
        add_page(
            &mut recovered,
            "app/Broken.spg",
            "broken",
            "3",
            false,
            "fixed",
        );
        add_page(&mut recovered, "app/Page.spg", "id1", "2", false, "new");
        sync_project_from_remote(&recovered, &manager, "s1", "proj", SessionSyncMode::Full)
            .unwrap();
        assert!(!mirror.join("app/old.spg").exists());
        assert_eq!(
            fs::read_to_string(mirror.join("app/Broken.spg")).unwrap(),
            "fixed"
        );
        let _ = fs::remove_dir_all(root);
    }

    /// 路径已被新文件占用，局部同步收到旧 ID 的墓碑时不能删当前文件。
    #[test]
    fn session_stale_tombstone_cannot_erase_reused_path() {
        let root = test_root("reused");
        let manager = SessionManager::new(&root);
        manager
            .create_session("s1", "https://bi.test", "proj", "proj", "remote")
            .unwrap();
        let mut remote = InMemoryRemoteSessionProvider::new();
        register_project(&mut remote);
        add_page(&mut remote, "app/a.spg", "new", "1", false, "ok");
        sync_project_from_remote(&remote, &manager, "s1", "proj", SessionSyncMode::Full).unwrap();
        add_page(&mut remote, "app/a.spg", "old", "2", true, "stale");
        let report =
            sync_project_from_remote(&remote, &manager, "s1", "proj", SessionSyncMode::Partial)
                .unwrap();
        assert_eq!(report.deleted, 0);
        assert_eq!(
            fs::read_to_string(project_mirror_root(&manager.session_dir("s1")).join("app/a.spg"))
                .unwrap(),
            "ok"
        );
        let _ = fs::remove_dir_all(root);
    }

    /// 崩溃遗留的未登记文件没有清单版本，不能混进会话图，也不应删除本地文件。
    #[test]
    fn session_unregistered_mirror_page_cannot_enter_graph() {
        let root = test_root("orphan");
        let manager = SessionManager::new(&root);
        let db = root.join("graph.redb");
        let mut remote = InMemoryRemoteSessionProvider::new();
        register_project(&mut remote);
        let good = r#"{"canvas":{"id":"canvas","type":"canvas","components":[]}}"#;
        add_page(&mut remote, "app/a.spg", "a", "1", false, good);
        refresh_session_from_remote(&remote, &manager, options_for_session(&db)).unwrap();
        let orphan = project_mirror_root(&manager.session_dir("s1")).join("app/z.spg");
        fs::write(&orphan, good).unwrap();
        refresh_session_from_remote(&remote, &manager, options_for_session(&db)).unwrap();
        let graph = crate::graph::GraphDB::open_readonly_with_ownership(
            &db,
            &ProjectBinding::new("proj").unwrap(),
        )
        .unwrap();
        let states = graph.load_file_states().unwrap();
        assert_eq!(states.len(), 1, "{:?}", states.keys());
        assert!(states.contains_key("app/a.spg"));
        assert!(orphan.is_file());
        let _ = fs::remove_dir_all(root);
    }

    /// 自动创建会话只能在没有清单时生效。解析失败、串号、串项目都不能动已有文件。
    #[test]
    fn session_bad_or_foreign_manifest_cannot_be_reinitialized_during_refresh() {
        for condition in ["truncated", "session", "project"] {
            let root = test_root(condition);
            let manager = SessionManager::new(&root);
            let mut initial = manager
                .create_session("s1", "https://bi.test", "proj", "proj", "remote")
                .unwrap();
            let path = manager.manifest_path("s1");
            match condition {
                "truncated" => fs::write(&path, "{").unwrap(),
                "session" => {
                    initial.session_id = "s2".into();
                    fs::write(&path, serde_json::to_vec(&initial).unwrap()).unwrap();
                }
                _ => {
                    initial.project_ref = "different".into();
                    manager.write_manifest(&initial).unwrap();
                }
            }
            let before = fs::read(&path).unwrap();
            let mut provider = InMemoryRemoteSessionProvider::new();
            register_project(&mut provider);
            add_page(&mut provider, "app/ok.spg", "a", "1", false, "{}");
            let result = refresh_session_from_remote(
                &provider,
                &manager,
                options_for_session(&root.join("live.redb")),
            );
            assert!(result.is_err(), "清单不对仍然重新同步 {condition}");
            assert_eq!(fs::read(path).unwrap(), before);
            assert!(!manager.manifest_path("s2").exists());
            assert!(
                !project_mirror_root(&manager.session_dir("s1"))
                    .join("app/ok.spg")
                    .exists()
            );
            let _ = fs::remove_dir_all(root);
        }
    }

    /// 用户把镜像中的一个文件移走而局部同步只请求另一页，必须拒绝删除未同步页面。
    #[test]
    fn session_filtered_refresh_cannot_drop_a_missing_unsynced_page() {
        let root = test_root("missing-unsynced");
        let db = root.join("live.redb");
        let manager = SessionManager::new(&root);
        let mut provider = InMemoryRemoteSessionProvider::new();
        register_project(&mut provider);
        let good = r#"{"canvas":{"id":"root","type":"canvas"}}"#;
        for path in ["app/a.spg", "app/b.spg"] {
            add_page(&mut provider, path, path, "1", false, good);
        }
        refresh_session_from_remote(&provider, &manager, options_for_session(&db)).unwrap();
        fs::remove_file(project_mirror_root(&manager.session_dir("s1")).join("app/b.spg")).unwrap();
        let mut option = options_for_session(&db);
        option.filter = Some(SessionRefreshFilter {
            source_path: Some("app/a.spg".into()),
            current_source_path: None,
            module: None,
            file_id: None,
        });
        let error = refresh_session_from_remote(&provider, &manager, option).unwrap_err();
        assert!(format!("{error:#}").contains("DIFF_REFRESH_MIRROR_CHANGED"));
        let graph = crate::graph::GraphDB::open_readonly_with_ownership(
            &db,
            &ProjectBinding::new("proj").unwrap(),
        )
        .unwrap();
        assert_eq!(graph.load_file_states().unwrap().len(), 2);
        let _ = fs::remove_dir_all(root);
    }
    /// 同时提交一好一坏两页。只有成功入图的版本可免于重试，下一轮修好即收敛。
    #[test]
    fn session_receipt_is_issued_only_for_files_in_the_published_graph() {
        for extension in [
            "redb",
            #[cfg(feature = "grafeo-store")]
            "grafeo",
        ] {
            let root = test_root("published-files");
            let db = root.join(format!("graph.{extension}"));
            let manager = SessionManager::new(&root);
            let mut provider = InMemoryRemoteSessionProvider::new();
            register_project(&mut provider);
            let good = r#"{"canvas":{"id":"canvas","type":"canvas","components":[]}}"#;
            add_page(&mut provider, "app/ok.spg", "a", "1", false, good);
            add_page(&mut provider, "app/incomplete.spg", "b", "1", false, "{");
            let report =
                refresh_session_from_remote(&provider, &manager, options_for_session(&db)).unwrap();
            let files = manager.read_manifest("s1").unwrap().files;
            let retry: Vec<_> = files
                .iter()
                .filter(|file| file.needs_index_retry())
                .map(|file| file.source_path.as_str())
                .collect();
            assert_eq!(retry, ["app/incomplete.spg"], "只应重试未入图的文件");
            assert!(
                report
                    .diagnostics
                    .iter()
                    .any(|d| d.code == "SCANNER_FILE_PARSE_FAILED")
            );
            add_page(&mut provider, "app/incomplete.spg", "b", "2", false, good);
            let repaired =
                refresh_session_from_remote(&provider, &manager, options_for_session(&db)).unwrap();
            assert!(
                !repaired
                    .diagnostics
                    .iter()
                    .any(|d| d.code == "SCANNER_FILE_PARSE_FAILED")
            );
            assert!(
                manager
                    .read_manifest("s1")
                    .unwrap()
                    .files
                    .iter()
                    .all(|file| !file.needs_index_retry())
            );
            let _ = fs::remove_dir_all(root);
        }
    }

    /// 首次建图失败不能更改会话所指向的已发布库，也不能给刚下载的内容签发索引确认。
    #[test]
    fn session_receipt_does_not_redirect_a_good_session_to_a_failed_candidate() {
        let root = test_root("failed-candidate");
        let manager = SessionManager::new(&root);
        let mut provider = InMemoryRemoteSessionProvider::new();
        register_project(&mut provider);
        let first = root.join("valid.redb");
        add_page(
            &mut provider,
            "app/edit.spg",
            "a",
            "1",
            false,
            r#"{"canvas":{"type":"canvas","id":"root"}}"#,
        );
        refresh_session_from_remote(&provider, &manager, options_for_session(&first)).unwrap();
        let before = manager.read_manifest("s1").unwrap();
        let other = root.join("bound.redb");
        crate::graph::GraphDB::open_with_ownership(
            &other,
            &ProjectBinding::new("another").unwrap(),
        )
        .unwrap();
        add_page(
            &mut provider,
            "app/edit.spg",
            "a",
            "2",
            false,
            r#"{"canvas":{"type":"canvas","id":"changed"}}"#,
        );
        assert!(
            refresh_session_from_remote(&provider, &manager, options_for_session(&other)).is_err()
        );
        let after = manager.read_manifest("s1").unwrap();
        assert_eq!(after.graph_db_path, before.graph_db_path);
        assert_eq!(after.files[0].indexed_hash, before.files[0].indexed_hash);
        if before.files[0].hash != after.files[0].hash {
            assert!(after.files[0].needs_index_retry());
        }
        let _ = fs::remove_dir_all(root);
    }
    #[test]
    fn sync_project_from_remote_full_mode() {
        let root = test_root("full");
        let manager = SessionManager::new(&root);
        let _session = manager
            .create_session("s1", "https://bi.test", "proj", "proj", "remote")
            .unwrap();

        let mut provider = InMemoryRemoteSessionProvider::new();
        provider
            .register_project(RemoteProjectInfo {
                project_ref: "proj".to_string(),
                project_name: "proj".to_string(),
                source_origin: "remote".to_string(),
            })
            .unwrap();
        provider
            .add_metafile(
                RemoteMetafileEntry {
                    project_ref: "proj".to_string(),
                    source_path: "app/Page.spg".to_string(),
                    file_id: Some("id1".to_string()),
                    revision: Some("1".to_string()),
                    etag: None,
                    mtime: Some(1715000000000),
                    size: Some(100),
                    deleted: false,
                },
                RemoteFileContent {
                    source_path: "app/Page.spg".to_string(),
                    file_id: Some("id1".to_string()),
                    revision: Some("1".to_string()),
                    content_type: crate::remote_metadata::MetadataContentType::SuperPage,
                    raw_text: r#"{"components": []}"#.to_string(),
                },
            )
            .unwrap();

        let report =
            sync_project_from_remote(&provider, &manager, "s1", "proj", SessionSyncMode::Full)
                .unwrap();

        assert_eq!(report.written, 1);

        let manifest = manager.read_manifest("s1").unwrap();
        assert_eq!(manifest.files.len(), 1);
        assert_eq!(manifest.files[0].source_path, "app/Page.spg");
        assert!(manifest.files[0].hash.is_some());

        let mirror_file = root.join("s1").join("project").join("app").join("Page.spg");
        assert!(mirror_file.exists());

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn sync_project_from_remote_partial_mode() {
        let root = test_root("partial");
        let manager = SessionManager::new(&root);
        let _ = manager
            .create_session("s1", "https://bi.test", "proj", "proj", "remote")
            .unwrap();

        let mut provider = InMemoryRemoteSessionProvider::new();
        provider
            .register_project(RemoteProjectInfo {
                project_ref: "proj".to_string(),
                project_name: "proj".to_string(),
                source_origin: "remote".to_string(),
            })
            .unwrap();
        provider
            .add_metafile(
                RemoteMetafileEntry {
                    project_ref: "proj".to_string(),
                    source_path: "app/Page.spg".to_string(),
                    file_id: Some("id1".to_string()),
                    revision: Some("1".to_string()),
                    etag: None,
                    mtime: Some(1715000000000),
                    size: Some(100),
                    deleted: false,
                },
                RemoteFileContent {
                    source_path: "app/Page.spg".to_string(),
                    file_id: Some("id1".to_string()),
                    revision: Some("1".to_string()),
                    content_type: crate::remote_metadata::MetadataContentType::SuperPage,
                    raw_text: r#"{"components": []}"#.to_string(),
                },
            )
            .unwrap();

        let report =
            sync_project_from_remote(&provider, &manager, "s1", "proj", SessionSyncMode::Partial)
                .unwrap();

        assert_eq!(report.written, 1);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn sync_project_from_remote_partial_keeps_unmentioned_files() {
        let root = test_root("partial-keeps");
        let manager = SessionManager::new(&root);
        let _ = manager
            .create_session("s1", "https://bi.test", "proj", "proj", "remote")
            .unwrap();

        let mut initial_provider = InMemoryRemoteSessionProvider::new();
        register_project(&mut initial_provider);
        add_page(
            &mut initial_provider,
            "app/PageA.spg",
            "id-a",
            "1",
            false,
            "old-a",
        );
        add_page(
            &mut initial_provider,
            "app/PageB.spg",
            "id-b",
            "1",
            false,
            "old-b",
        );
        sync_project_from_remote(
            &initial_provider,
            &manager,
            "s1",
            "proj",
            SessionSyncMode::Full,
        )
        .unwrap();

        let mut partial_provider = InMemoryRemoteSessionProvider::new();
        register_project(&mut partial_provider);
        add_page(
            &mut partial_provider,
            "app/PageA.spg",
            "id-a",
            "2",
            false,
            "new-a",
        );
        let report = sync_project_from_remote(
            &partial_provider,
            &manager,
            "s1",
            "proj",
            SessionSyncMode::Partial,
        )
        .unwrap();

        assert_eq!(report.written, 1);
        assert_eq!(report.deleted, 0);
        assert_eq!(
            fs::read_to_string(
                root.join("s1")
                    .join("project")
                    .join("app")
                    .join("PageA.spg")
            )
            .unwrap(),
            "new-a"
        );
        assert_eq!(
            fs::read_to_string(
                root.join("s1")
                    .join("project")
                    .join("app")
                    .join("PageB.spg")
            )
            .unwrap(),
            "old-b"
        );

        let manifest = manager.read_manifest("s1").unwrap();
        assert!(
            manifest
                .files
                .iter()
                .any(|file| file.source_path == "app/PageB.spg" && !file.deleted)
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn sync_project_from_remote_partial_deleted_entry_removes_existing_file() {
        let root = test_root("deleted");
        let manager = SessionManager::new(&root);
        let _ = manager
            .create_session("s1", "https://bi.test", "proj", "proj", "remote")
            .unwrap();

        let mut first_provider = InMemoryRemoteSessionProvider::new();
        register_project(&mut first_provider);
        add_page(
            &mut first_provider,
            "app/Page.spg",
            "id1",
            "1",
            false,
            "old",
        );
        sync_project_from_remote(
            &first_provider,
            &manager,
            "s1",
            "proj",
            SessionSyncMode::Partial,
        )
        .unwrap();

        let mirror_file = root.join("s1").join("project").join("app").join("Page.spg");
        assert!(mirror_file.exists());

        let mut deleted_provider = InMemoryRemoteSessionProvider::new();
        register_project(&mut deleted_provider);
        add_page(
            &mut deleted_provider,
            "app/Page.spg",
            "id1",
            "2",
            true,
            "ignored",
        );
        let report = sync_project_from_remote(
            &deleted_provider,
            &manager,
            "s1",
            "proj",
            SessionSyncMode::Partial,
        )
        .unwrap();

        assert_eq!(report.deleted, 1);
        let manifest = manager.read_manifest("s1").unwrap();
        assert!(
            manifest
                .files
                .iter()
                .any(|file| file.source_path == "app/Page.spg" && file.deleted)
        );
        assert!(!mirror_file.exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn sync_project_from_remote_deleted_entry_does_not_fetch_content() {
        let root = test_root("deleted-no-fetch");
        let manager = SessionManager::new(&root);
        let _ = manager
            .create_session("s1", "https://bi.test", "proj", "proj", "remote")
            .unwrap();

        let mut initial_provider = InMemoryRemoteSessionProvider::new();
        register_project(&mut initial_provider);
        add_page(
            &mut initial_provider,
            "app/Page.spg",
            "id1",
            "1",
            false,
            "old",
        );
        sync_project_from_remote(
            &initial_provider,
            &manager,
            "s1",
            "proj",
            SessionSyncMode::Partial,
        )
        .unwrap();

        let report = sync_project_from_remote(
            &DeletedEntryProvider,
            &manager,
            "s1",
            "proj",
            SessionSyncMode::Partial,
        )
        .unwrap();

        assert_eq!(report.deleted, 1);
        assert!(
            manager
                .read_manifest("s1")
                .unwrap()
                .files
                .iter()
                .any(|file| file.source_path == "app/Page.spg" && file.deleted)
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn sync_project_from_remote_fetch_failure_keeps_previous_session() {
        let root = test_root("failure");
        let manager = SessionManager::new(&root);
        let _ = manager
            .create_session("s1", "https://bi.test", "proj", "proj", "remote")
            .unwrap();

        let mut initial_provider = InMemoryRemoteSessionProvider::new();
        register_project(&mut initial_provider);
        add_page(
            &mut initial_provider,
            "app/Page.spg",
            "id1",
            "1",
            false,
            "old",
        );
        sync_project_from_remote(
            &initial_provider,
            &manager,
            "s1",
            "proj",
            SessionSyncMode::Partial,
        )
        .unwrap();
        let failing_provider = FailingContentProvider;
        let report = sync_project_from_remote(
            &failing_provider,
            &manager,
            "s1",
            "proj",
            SessionSyncMode::Partial,
        )
        .unwrap();

        assert_eq!(report.written, 1);
        let after = manager.read_manifest("s1").unwrap();
        assert!(after.files.len() > 0);
        let mirror_text =
            fs::read_to_string(root.join("s1").join("project").join("app").join("Page.spg"))
                .unwrap();
        assert_eq!(mirror_text, "new");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn sync_project_from_remote_full_deletes_remote_missing_files() {
        let root = test_root("full-delete-missing");
        let manager = SessionManager::new(&root);
        let _ = manager
            .create_session("s1", "https://bi.test", "proj", "proj", "remote")
            .unwrap();

        let mut initial_provider = InMemoryRemoteSessionProvider::new();
        register_project(&mut initial_provider);
        add_page(
            &mut initial_provider,
            "app/Keep.spg",
            "keep",
            "1",
            false,
            "keep-old",
        );
        add_page(
            &mut initial_provider,
            "app/Missing.spg",
            "missing",
            "1",
            false,
            "missing-old",
        );
        sync_project_from_remote(
            &initial_provider,
            &manager,
            "s1",
            "proj",
            SessionSyncMode::Full,
        )
        .unwrap();

        let mut next_provider = InMemoryRemoteSessionProvider::new();
        register_project(&mut next_provider);
        add_page(
            &mut next_provider,
            "app/Keep.spg",
            "keep",
            "2",
            false,
            "keep-new",
        );
        let report = sync_project_from_remote(
            &next_provider,
            &manager,
            "s1",
            "proj",
            SessionSyncMode::Full,
        )
        .unwrap();

        assert_eq!(report.deleted, 1);
        let manifest = manager.read_manifest("s1").unwrap();
        assert!(
            manifest
                .files
                .iter()
                .any(|file| file.source_path == "app/Missing.spg" && file.deleted)
        );
        assert!(
            !root
                .join("s1")
                .join("project")
                .join("app")
                .join("Missing.spg")
                .exists()
        );
        assert_eq!(
            fs::read_to_string(root.join("s1").join("project").join("app").join("Keep.spg"))
                .unwrap(),
            "keep-new"
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn sync_project_from_remote_full_keeps_failed_fetch_file() {
        let root = test_root("full-fetch-failure-keeps");
        let manager = SessionManager::new(&root);
        let _ = manager
            .create_session("s1", "https://bi.test", "proj", "proj", "remote")
            .unwrap();

        let mut initial_provider = InMemoryRemoteSessionProvider::new();
        register_project(&mut initial_provider);
        add_page(
            &mut initial_provider,
            "app/Broken.spg",
            "broken",
            "1",
            false,
            "old-broken",
        );
        sync_project_from_remote(
            &initial_provider,
            &manager,
            "s1",
            "proj",
            SessionSyncMode::Full,
        )
        .unwrap();

        let previous = manager
            .read_manifest("s1")
            .unwrap()
            .files
            .into_iter()
            .find(|file| file.source_path == "app/Broken.spg")
            .unwrap();
        let (report, file_report, diagnostics) = sync_project_from_remote_with_filter(
            &FailingContentProvider,
            &manager,
            "s1",
            "proj",
            SessionSyncMode::Full,
            None,
        )
        .unwrap();

        assert_eq!(file_report.failed, 1);
        assert!(
            diagnostics
                .iter()
                .any(|item| item.code == "REMOTE_FETCH_FAILED")
        );
        let retained = manager
            .read_manifest("s1")
            .unwrap()
            .files
            .into_iter()
            .find(|file| file.source_path == "app/Broken.spg")
            .unwrap();
        assert_eq!(retained, previous, "下载失败不得把旧正文与新版清单组合");
        assert_eq!(report.deleted, 0);
        assert_eq!(
            fs::read_to_string(
                root.join("s1")
                    .join("project")
                    .join("app")
                    .join("Broken.spg")
            )
            .unwrap(),
            "old-broken"
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn sync_project_from_remote_only_spg_tbl_are_analyzable() {
        let root = test_root("analyzable-filter");
        let manager = SessionManager::new(&root);
        let _ = manager
            .create_session("s1", "https://bi.test", "proj", "proj", "remote")
            .unwrap();

        let mut provider = InMemoryRemoteSessionProvider::new();
        provider
            .register_project(RemoteProjectInfo {
                project_ref: "proj".to_string(),
                project_name: "proj".to_string(),
                source_origin: "remote".to_string(),
            })
            .unwrap();
        provider
            .add_metafile(
                RemoteMetafileEntry {
                    project_ref: "proj".to_string(),
                    source_path: "app/Page.spg".to_string(),
                    file_id: Some("id1".to_string()),
                    revision: Some("1".to_string()),
                    etag: None,
                    mtime: Some(1715000000000),
                    size: Some(10),
                    deleted: false,
                },
                RemoteFileContent {
                    source_path: "app/Page.spg".to_string(),
                    file_id: Some("id1".to_string()),
                    revision: Some("1".to_string()),
                    content_type: MetadataContentType::SuperPage,
                    raw_text: "{}".to_string(),
                },
            )
            .unwrap();
        provider
            .add_metafile(
                RemoteMetafileEntry {
                    project_ref: "proj".to_string(),
                    source_path: "data/tables/test.tbl".to_string(),
                    file_id: Some("id2".to_string()),
                    revision: Some("1".to_string()),
                    etag: None,
                    mtime: Some(1715000000000),
                    size: Some(10),
                    deleted: false,
                },
                RemoteFileContent {
                    source_path: "data/tables/test.tbl".to_string(),
                    file_id: Some("id2".to_string()),
                    revision: Some("1".to_string()),
                    content_type: MetadataContentType::Table,
                    raw_text: "{}".to_string(),
                },
            )
            .unwrap();
        provider
            .add_metafile(
                RemoteMetafileEntry {
                    project_ref: "proj".to_string(),
                    source_path: "readme.md".to_string(),
                    file_id: Some("id3".to_string()),
                    revision: Some("1".to_string()),
                    etag: None,
                    mtime: Some(1715000000000),
                    size: Some(10),
                    deleted: false,
                },
                RemoteFileContent {
                    source_path: "readme.md".to_string(),
                    file_id: Some("id3".to_string()),
                    revision: Some("1".to_string()),
                    content_type: MetadataContentType::Unknown,
                    raw_text: "ignore me".to_string(),
                },
            )
            .unwrap();

        let (_sync_report, file_report, diagnostics) = sync_project_from_remote_with_filter(
            &provider,
            &manager,
            "s1",
            "proj",
            SessionSyncMode::Full,
            None,
        )
        .unwrap();

        assert_eq!(file_report.discovered, 3);
        assert_eq!(file_report.analyzable, 2);
        assert_eq!(file_report.synced, 2);
        assert_eq!(file_report.skipped, 1);
        assert!(
            diagnostics
                .iter()
                .any(|item| item.code == "UNSUPPORTED_FILE_TYPE")
        );

        let manifest = manager.read_manifest("s1").unwrap();
        assert!(
            manifest
                .files
                .iter()
                .any(|file| file.source_path == "app/Page.spg")
        );
        assert!(
            manifest
                .files
                .iter()
                .any(|file| file.source_path == "data/tables/test.tbl")
        );
        assert!(
            !manifest
                .files
                .iter()
                .any(|file| file.source_path == "readme.md")
        );

        assert!(!root.join("s1").join("project").join("readme.md").exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn sync_project_from_remote_current_source_path_does_not_limit_full_scope() {
        let root = test_root("current-not-scope");
        let manager = SessionManager::new(&root);
        let _ = manager
            .create_session("s1", "https://bi.test", "proj", "proj", "remote")
            .unwrap();

        let mut initial_provider = InMemoryRemoteSessionProvider::new();
        register_project(&mut initial_provider);
        add_page(
            &mut initial_provider,
            "app/current.spg",
            "current",
            "1",
            false,
            "current-old",
        );
        add_page(
            &mut initial_provider,
            "app/removed.spg",
            "removed",
            "1",
            false,
            "removed-old",
        );
        sync_project_from_remote(
            &initial_provider,
            &manager,
            "s1",
            "proj",
            SessionSyncMode::Full,
        )
        .unwrap();

        let provider = OrderedFetchProvider::new(vec![(
            "app/current.spg".to_string(),
            "current".to_string(),
            "current-new".to_string(),
        )]);
        let filter = SessionRefreshFilter {
            module: None,
            source_path: None,
            file_id: None,
            current_source_path: Some("app/current.spg".to_string()),
        };
        let (report, _, _) = sync_project_from_remote_with_filter(
            &provider,
            &manager,
            "s1",
            "proj",
            SessionSyncMode::Full,
            Some(&filter),
        )
        .unwrap();

        assert_eq!(report.deleted, 1);
        assert!(
            manager
                .read_manifest("s1")
                .unwrap()
                .files
                .iter()
                .any(|file| file.source_path == "app/removed.spg" && file.deleted)
        );
        assert_eq!(
            fs::read_to_string(
                root.join("s1")
                    .join("project")
                    .join("app")
                    .join("current.spg")
            )
            .unwrap(),
            "current-new"
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn sync_project_from_remote_rejects_unsafe_paths_before_fetch() {
        let root = test_root("unsafe");
        let manager = SessionManager::new(&root);
        let _ = manager
            .create_session("s1", "https://bi.test", "proj", "proj", "remote")
            .unwrap();

        let provider = UnsafePathProvider {
            source_path: "C:\\escape.spg".to_string(),
        };
        let err =
            sync_project_from_remote(&provider, &manager, "s1", "proj", SessionSyncMode::Partial)
                .unwrap_err();

        assert!(err.to_string().contains("invalid file ref"));
        assert!(
            !root
                .join("s1")
                .join("project")
                .join("C:\\escape.spg")
                .exists()
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn sync_project_from_remote_current_source_path_first() {
        let root = test_root("current-order");
        let manager = SessionManager::new(&root);
        let _ = manager
            .create_session("s1", "https://bi.test", "proj", "proj", "remote")
            .unwrap();

        let provider = OrderedFetchProvider::new(vec![
            (
                "app/zzz.spg".to_string(),
                "id-zzz".to_string(),
                "{}".to_string(),
            ),
            (
                "app/current.spg".to_string(),
                "id-current".to_string(),
                "{}".to_string(),
            ),
            (
                "app/aaa.spg".to_string(),
                "id-aaa".to_string(),
                "{}".to_string(),
            ),
        ]);

        let filter = SessionRefreshFilter {
            module: None,
            source_path: None,
            file_id: None,
            current_source_path: Some("app/current.spg".to_string()),
        };
        let (_sync_report, file_report, _) = sync_project_from_remote_with_filter(
            &provider,
            &manager,
            "s1",
            "proj",
            SessionSyncMode::Partial,
            Some(&filter),
        )
        .unwrap();

        assert_eq!(file_report.synced, 3);
        assert_eq!(
            provider.fetch_order().unwrap()[0],
            "app/current.spg".to_string()
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    #[cfg(feature = "cli-local")]
    fn sync_and_build_graph_end_to_end() {
        let root = test_root("e2e");
        let manager = SessionManager::new(&root);
        let _session = manager
            .create_session("s1", "https://bi.test", "proj", "proj", "remote")
            .unwrap();

        let mut provider = InMemoryRemoteSessionProvider::new();
        provider
            .register_project(RemoteProjectInfo {
                project_ref: "proj".to_string(),
                project_name: "proj".to_string(),
                source_origin: "remote".to_string(),
            })
            .unwrap();

        // 同步一个最小 .spg
        provider
            .add_metafile(
                RemoteMetafileEntry {
                    project_ref: "proj".to_string(),
                    source_path: "app/Page.spg".to_string(),
                    file_id: Some("spg1".to_string()),
                    revision: Some("1".to_string()),
                    etag: None,
                    mtime: Some(1715000000000),
                    size: Some(200),
                    deleted: false,
                },
                RemoteFileContent {
                    source_path: "app/Page.spg".to_string(),
                    file_id: Some("spg1".to_string()),
                    revision: Some("1".to_string()),
                    content_type: crate::remote_metadata::MetadataContentType::SuperPage,
                    raw_text:
                        r#"{"pageName":"Page","components":[{"name":"btn1","type":"Button"}]}"#
                            .to_string(),
                },
            )
            .unwrap();

        // 同步 .tbl
        provider
            .add_metafile(
                RemoteMetafileEntry {
                    project_ref: "proj".to_string(),
                    source_path: "data/tables/test.tbl".to_string(),
                    file_id: Some("tbl1".to_string()),
                    revision: Some("1".to_string()),
                    etag: None,
                    mtime: Some(1715000000000),
                    size: Some(100),
                    deleted: false,
                },
                RemoteFileContent {
                    source_path: "data/tables/test.tbl".to_string(),
                    file_id: Some("tbl1".to_string()),
                    revision: Some("1".to_string()),
                    content_type: crate::remote_metadata::MetadataContentType::Table,
                    raw_text: r#"{"tableName": "test"}"#.to_string(),
                },
            )
            .unwrap();

        let report =
            sync_project_from_remote(&provider, &manager, "s1", "proj", SessionSyncMode::Full)
                .unwrap();
        assert_eq!(report.written, 2);

        let graph_db_path = root.join("s1").join("graph.redb");
        let binding = ProjectBinding::new("proj").unwrap();
        let index_report =
            build_session_graph_for_project(&manager.session_dir("s1"), &graph_db_path, &binding)
                .unwrap();
        assert!(index_report.indexed >= 1);
        assert!(graph_db_path.exists());

        let _ = fs::remove_dir_all(root);
    }

    fn register_project(provider: &mut InMemoryRemoteSessionProvider) {
        provider
            .register_project(RemoteProjectInfo {
                project_ref: "proj".to_string(),
                project_name: "proj".to_string(),
                source_origin: "remote".to_string(),
            })
            .unwrap();
    }

    fn add_page(
        provider: &mut InMemoryRemoteSessionProvider,
        source_path: &str,
        file_id: &str,
        revision: &str,
        deleted: bool,
        raw_text: &str,
    ) {
        provider
            .add_metafile(
                RemoteMetafileEntry {
                    project_ref: "proj".to_string(),
                    source_path: source_path.to_string(),
                    file_id: Some(file_id.to_string()),
                    revision: Some(revision.to_string()),
                    etag: Some(format!("etag-{revision}")),
                    mtime: Some(1715000000000),
                    size: Some(raw_text.len() as u64),
                    deleted,
                },
                RemoteFileContent {
                    source_path: source_path.to_string(),
                    file_id: Some(file_id.to_string()),
                    revision: Some(revision.to_string()),
                    content_type: MetadataContentType::SuperPage,
                    raw_text: raw_text.to_string(),
                },
            )
            .unwrap();
    }

    struct FailingContentProvider;

    impl RemoteSessionProvider for FailingContentProvider {
        fn list_projects(&self) -> Result<Vec<RemoteProjectInfo>> {
            Ok(Vec::new())
        }

        fn list_metafiles(&self, _project_ref: &str) -> Result<Vec<RemoteMetafileEntry>> {
            Ok(vec![
                RemoteMetafileEntry {
                    project_ref: "proj".to_string(),
                    source_path: "app/Page.spg".to_string(),
                    file_id: Some("id1".to_string()),
                    revision: Some("2".to_string()),
                    etag: Some("etag-2".to_string()),
                    mtime: Some(1715000000001),
                    size: Some(3),
                    deleted: false,
                },
                RemoteMetafileEntry {
                    project_ref: "proj".to_string(),
                    source_path: "app/Broken.spg".to_string(),
                    file_id: Some("broken".to_string()),
                    revision: Some("3".to_string()),
                    etag: None,
                    mtime: None,
                    size: None,
                    deleted: false,
                },
            ])
        }

        fn fetch_metafile_info(&self, file_ref: &RemoteFileRef) -> Result<RemoteFileInfo> {
            Ok(RemoteFileInfo {
                source_path: file_ref.source_path.clone(),
                file_id: file_ref.file_id.clone(),
                revision: file_ref.revision.clone(),
                content_type: MetadataContentType::SuperPage,
                updated_at: None,
            })
        }

        fn fetch_metafile_content(&self, file_ref: &RemoteFileRef) -> Result<RemoteFileContent> {
            if file_ref.source_path == "app/Broken.spg" {
                return Err(anyhow!("mock remote failure"));
            }
            Ok(RemoteFileContent {
                source_path: file_ref.source_path.clone(),
                file_id: file_ref.file_id.clone(),
                revision: Some("2".to_string()),
                content_type: MetadataContentType::SuperPage,
                raw_text: "new".to_string(),
            })
        }

        fn fetch_changed_since(
            &self,
            project_ref: &str,
            since_revision: &str,
        ) -> Result<RemoteChangeSet> {
            Ok(RemoteChangeSet {
                project_ref: project_ref.to_string(),
                project_name: project_ref.to_string(),
                since_revision: since_revision.to_string(),
                to_revision: None,
                changed_files: self.list_metafiles(project_ref)?,
            })
        }
    }

    struct DeletedEntryProvider;

    impl RemoteSessionProvider for DeletedEntryProvider {
        fn list_projects(&self) -> Result<Vec<RemoteProjectInfo>> {
            Ok(Vec::new())
        }

        fn list_metafiles(&self, _project_ref: &str) -> Result<Vec<RemoteMetafileEntry>> {
            Ok(vec![RemoteMetafileEntry {
                project_ref: "proj".to_string(),
                source_path: "app/Page.spg".to_string(),
                file_id: Some("id1".to_string()),
                revision: Some("2".to_string()),
                etag: Some("etag-2".to_string()),
                mtime: Some(1715000000001),
                size: Some(0),
                deleted: true,
            }])
        }

        fn fetch_metafile_info(&self, file_ref: &RemoteFileRef) -> Result<RemoteFileInfo> {
            Ok(RemoteFileInfo {
                source_path: file_ref.source_path.clone(),
                file_id: file_ref.file_id.clone(),
                revision: file_ref.revision.clone(),
                content_type: MetadataContentType::SuperPage,
                updated_at: None,
            })
        }

        fn fetch_metafile_content(&self, _file_ref: &RemoteFileRef) -> Result<RemoteFileContent> {
            Err(anyhow!("deleted entries must not fetch content"))
        }

        fn fetch_changed_since(
            &self,
            project_ref: &str,
            since_revision: &str,
        ) -> Result<RemoteChangeSet> {
            Ok(RemoteChangeSet {
                project_ref: project_ref.to_string(),
                project_name: project_ref.to_string(),
                since_revision: since_revision.to_string(),
                to_revision: None,
                changed_files: self.list_metafiles(project_ref)?,
            })
        }
    }

    struct UnsafePathProvider {
        source_path: String,
    }

    impl RemoteSessionProvider for UnsafePathProvider {
        fn list_projects(&self) -> Result<Vec<RemoteProjectInfo>> {
            Ok(Vec::new())
        }

        fn list_metafiles(&self, _project_ref: &str) -> Result<Vec<RemoteMetafileEntry>> {
            Ok(vec![RemoteMetafileEntry {
                project_ref: "proj".to_string(),
                source_path: self.source_path.clone(),
                file_id: Some("bad".to_string()),
                revision: Some("1".to_string()),
                etag: None,
                mtime: None,
                size: None,
                deleted: false,
            }])
        }

        fn fetch_metafile_info(&self, file_ref: &RemoteFileRef) -> Result<RemoteFileInfo> {
            Ok(RemoteFileInfo {
                source_path: file_ref.source_path.clone(),
                file_id: file_ref.file_id.clone(),
                revision: file_ref.revision.clone(),
                content_type: MetadataContentType::SuperPage,
                updated_at: None,
            })
        }

        fn fetch_metafile_content(&self, _file_ref: &RemoteFileRef) -> Result<RemoteFileContent> {
            Err(anyhow!("fetch should not be called for unsafe path"))
        }

        fn fetch_changed_since(
            &self,
            project_ref: &str,
            since_revision: &str,
        ) -> Result<RemoteChangeSet> {
            Ok(RemoteChangeSet {
                project_ref: project_ref.to_string(),
                project_name: project_ref.to_string(),
                since_revision: since_revision.to_string(),
                to_revision: None,
                changed_files: self.list_metafiles(project_ref)?,
            })
        }
    }

    #[derive(Clone)]
    struct OrderedFetchProvider {
        calls: Arc<Mutex<Vec<String>>>,
        files: Vec<(String, String, String)>,
    }

    impl OrderedFetchProvider {
        fn new(raw_files: Vec<(String, String, String)>) -> Self {
            Self {
                calls: Arc::new(Mutex::new(Vec::new())),
                files: raw_files,
            }
        }

        fn fetch_order(&self) -> Option<Vec<String>> {
            self.calls.lock().ok().map(|calls| calls.clone())
        }
    }

    impl RemoteSessionProvider for OrderedFetchProvider {
        fn list_projects(&self) -> Result<Vec<RemoteProjectInfo>> {
            Ok(vec![RemoteProjectInfo {
                project_ref: "proj".to_string(),
                project_name: "ordered".to_string(),
                source_origin: "remote".to_string(),
            }])
        }

        fn list_metafiles(&self, project_ref: &str) -> Result<Vec<RemoteMetafileEntry>> {
            if project_ref != "proj" {
                return Err(anyhow!("project not found"));
            }
            let items = self
                .files
                .iter()
                .map(|(source_path, file_id, _)| RemoteMetafileEntry {
                    project_ref: project_ref.to_string(),
                    source_path: source_path.clone(),
                    file_id: Some(file_id.clone()),
                    revision: Some("1".to_string()),
                    etag: None,
                    mtime: Some(1715000000000),
                    size: Some(10),
                    deleted: false,
                })
                .collect::<Vec<_>>();
            Ok(items)
        }

        fn fetch_metafile_info(&self, file_ref: &RemoteFileRef) -> Result<RemoteFileInfo> {
            Ok(RemoteFileInfo {
                source_path: file_ref.source_path.clone(),
                file_id: file_ref.file_id.clone(),
                revision: Some("1".to_string()),
                content_type: MetadataContentType::SuperPage,
                updated_at: None,
            })
        }

        fn fetch_metafile_content(&self, file_ref: &RemoteFileRef) -> Result<RemoteFileContent> {
            let mut calls = self
                .calls
                .lock()
                .map_err(|_| anyhow!("failed to record fetch"))?;
            calls.push(file_ref.source_path.clone());

            let raw_text = self
                .files
                .iter()
                .find(|(path, _, _)| path == &file_ref.source_path)
                .ok_or_else(|| anyhow!("file not found"))?
                .2
                .clone();

            Ok(RemoteFileContent {
                source_path: file_ref.source_path.clone(),
                file_id: file_ref.file_id.clone(),
                revision: Some("1".to_string()),
                content_type: MetadataContentType::SuperPage,
                raw_text,
            })
        }

        fn fetch_changed_since(
            &self,
            project_ref: &str,
            since_revision: &str,
        ) -> Result<RemoteChangeSet> {
            Ok(RemoteChangeSet {
                project_ref: project_ref.to_string(),
                project_name: "ordered".to_string(),
                since_revision: since_revision.to_string(),
                to_revision: Some("1".to_string()),
                changed_files: self.list_metafiles(project_ref)?,
            })
        }
    }

    #[test]
    fn sync_project_from_remote_filter_miss_returns_diagnostic() {
        let root = test_root("filter-miss");
        let manager = SessionManager::new(&root);
        let _ = manager
            .create_session("s1", "https://bi.test", "proj", "proj", "remote")
            .unwrap();

        let mut provider = InMemoryRemoteSessionProvider::new();
        provider
            .register_project(RemoteProjectInfo {
                project_ref: "proj".to_string(),
                project_name: "proj".to_string(),
                source_origin: "remote".to_string(),
            })
            .unwrap();
        provider
            .add_metafile(
                RemoteMetafileEntry {
                    project_ref: "proj".to_string(),
                    source_path: "app/Page.spg".to_string(),
                    file_id: Some("id1".to_string()),
                    revision: Some("1".to_string()),
                    etag: None,
                    mtime: Some(1715000000000),
                    size: Some(10),
                    deleted: false,
                },
                RemoteFileContent {
                    source_path: "app/Page.spg".to_string(),
                    file_id: Some("id1".to_string()),
                    revision: Some("1".to_string()),
                    content_type: MetadataContentType::SuperPage,
                    raw_text: "{}".to_string(),
                },
            )
            .unwrap();

        let filter = SessionRefreshFilter {
            module: None,
            source_path: Some("app/missing.spg".to_string()),
            file_id: None,
            current_source_path: None,
        };
        let (sync_report, file_report, diagnostics) = sync_project_from_remote_with_filter(
            &provider,
            &manager,
            "s1",
            "proj",
            SessionSyncMode::Partial,
            Some(&filter),
        )
        .unwrap();

        assert_eq!(sync_report.written, 0);
        assert_eq!(file_report.discovered, 0);
        assert_eq!(file_report.analyzable, 0);
        assert!(
            diagnostics
                .iter()
                .any(|item| item.code == "REMOTE_FILTER_MISS")
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn sync_project_from_remote_full_filter_file_id_miss_keeps_existing_files() {
        let root = test_root("full-filter-miss");
        let manager = SessionManager::new(&root);
        let _ = manager
            .create_session("s1", "https://bi.test", "proj", "proj", "remote")
            .unwrap();

        let mut initial_provider = InMemoryRemoteSessionProvider::new();
        register_project(&mut initial_provider);
        add_page(
            &mut initial_provider,
            "app/Keep.spg",
            "keep",
            "1",
            false,
            "keep-old",
        );
        add_page(
            &mut initial_provider,
            "app/KeepOther.spg",
            "other",
            "1",
            false,
            "other-old",
        );
        sync_project_from_remote(
            &initial_provider,
            &manager,
            "s1",
            "proj",
            SessionSyncMode::Full,
        )
        .unwrap();

        let mut filtered_provider = InMemoryRemoteSessionProvider::new();
        register_project(&mut filtered_provider);
        add_page(
            &mut filtered_provider,
            "app/Unknown.spg",
            "unknown",
            "2",
            false,
            "unknown-new",
        );
        let filter = SessionRefreshFilter {
            module: None,
            source_path: None,
            file_id: Some("file-id-not-exist".to_string()),
            current_source_path: None,
        };
        let (sync_report, file_report, diagnostics) = sync_project_from_remote_with_filter(
            &filtered_provider,
            &manager,
            "s1",
            "proj",
            SessionSyncMode::Full,
            Some(&filter),
        )
        .unwrap();

        assert_eq!(sync_report.deleted, 0);
        assert_eq!(file_report.discovered, 0);
        assert_eq!(file_report.analyzable, 0);
        assert!(
            diagnostics
                .iter()
                .any(|item| item.code == "REMOTE_FILTER_MISS")
        );
        assert!(
            diagnostics
                .iter()
                .any(|item| item.code == "REMOTE_FILTER_MISS_NO_DELETE")
        );

        let manifest = manager.read_manifest("s1").unwrap();
        assert!(
            manifest
                .files
                .iter()
                .any(|file| file.source_path == "app/Keep.spg" && !file.deleted)
        );
        assert!(
            manifest
                .files
                .iter()
                .any(|file| file.source_path == "app/KeepOther.spg" && !file.deleted)
        );
        assert!(
            root.join("s1")
                .join("project")
                .join("app")
                .join("Keep.spg")
                .exists()
        );
        assert!(
            root.join("s1")
                .join("project")
                .join("app")
                .join("KeepOther.spg")
                .exists()
        );
        assert_eq!(
            fs::read_to_string(root.join("s1").join("project").join("app").join("Keep.spg"))
                .unwrap(),
            "keep-old"
        );
        assert_eq!(
            fs::read_to_string(
                root.join("s1")
                    .join("project")
                    .join("app")
                    .join("KeepOther.spg")
            )
            .unwrap(),
            "other-old"
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn sync_debug_does_not_leak_token_cookie_password() {
        let root = test_root("debug-secrets");
        let manager = SessionManager::new(&root);
        let _ = manager
            .create_session("s1", "https://bi.test", "proj", "proj", "remote")
            .unwrap();

        let mut provider = InMemoryRemoteSessionProvider::new();
        provider
            .register_project(RemoteProjectInfo {
                project_ref: "proj".to_string(),
                project_name: "proj".to_string(),
                source_origin: "remote".to_string(),
            })
            .unwrap();
        provider
            .add_metafile(
                RemoteMetafileEntry {
                    project_ref: "proj".to_string(),
                    source_path: "app/Page.spg".to_string(),
                    file_id: Some("id-secret".to_string()),
                    revision: Some("1".to_string()),
                    etag: None,
                    mtime: Some(1715000000000),
                    size: Some(40),
                    deleted: false,
                },
                RemoteFileContent {
                    source_path: "app/Page.spg".to_string(),
                    file_id: Some("id-secret".to_string()),
                    revision: Some("1".to_string()),
                    content_type: MetadataContentType::SuperPage,
                    raw_text: r#"{"token":"secret-token","cookie":"session-cookie","password":"secret-passwd"}"#
                        .to_string(),
                },
            )
            .unwrap();

        let options = SessionRefreshOptions {
            session_id: "s1".to_string(),
            remote_server: "https://bi.test".to_string(),
            project_ref: "proj".to_string(),
            project_name: "proj".to_string(),
            sync_mode: SessionSyncMode::Partial,
            create_if_missing: false,
            filter: None,
            graph_db_path: None,
        };
        let report = refresh_session_from_remote(&provider, &manager, options).unwrap();
        let debug_text = format!("{:?}", report);
        assert!(!debug_text.contains("secret-token"));
        assert!(!debug_text.contains("session-cookie"));
        assert!(!debug_text.contains("secret-passwd"));
        assert!(!debug_text.contains("token=secret-token"));

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    #[cfg(feature = "cli-local")]
    fn refresh_session_from_remote_creates_session_when_missing() {
        let root = test_root("refresh-create");
        let manager = SessionManager::new(&root);

        let mut provider = InMemoryRemoteSessionProvider::new();
        provider
            .register_project(RemoteProjectInfo {
                project_ref: "proj".to_string(),
                project_name: "proj".to_string(),
                source_origin: "remote".to_string(),
            })
            .unwrap();
        provider
            .add_metafile(
                RemoteMetafileEntry {
                    project_ref: "proj".to_string(),
                    source_path: "app/Page.spg".to_string(),
                    file_id: Some("spg1".to_string()),
                    revision: Some("1".to_string()),
                    etag: None,
                    mtime: Some(1715000000000),
                    size: Some(200),
                    deleted: false,
                },
                RemoteFileContent {
                    source_path: "app/Page.spg".to_string(),
                    file_id: Some("spg1".to_string()),
                    revision: Some("1".to_string()),
                    content_type: crate::remote_metadata::MetadataContentType::SuperPage,
                    raw_text: r#"{"pageName":"Page","components":[]}"#.to_string(),
                },
            )
            .unwrap();

        let options = SessionRefreshOptions {
            session_id: "s1".to_string(),
            remote_server: "https://bi.test".to_string(),
            project_ref: "proj".to_string(),
            project_name: "proj".to_string(),
            sync_mode: SessionSyncMode::Full,
            create_if_missing: true,
            filter: None,
            graph_db_path: None,
        };

        let report = refresh_session_from_remote(&provider, &manager, options).unwrap();

        assert!(report.ok);
        assert_eq!(report.session_id, "s1");
        assert_eq!(report.project_ref, "proj");
        assert_eq!(report.sync.written, 1);
        assert!(report.index.indexed >= 1);
        assert!(std::path::Path::new(&report.graph_db_path).exists());

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    #[cfg(feature = "cli-local")]
    fn refresh_session_from_remote_uses_filter_and_graph_db_path_override() {
        let root = test_root("refresh-filter-graph-override");
        let manager = SessionManager::new(&root);
        let _ = manager
            .create_session("s1", "https://bi.test", "proj", "proj", "remote")
            .unwrap();

        let mut initial_provider = InMemoryRemoteSessionProvider::new();
        initial_provider
            .register_project(RemoteProjectInfo {
                project_ref: "proj".to_string(),
                project_name: "proj".to_string(),
                source_origin: "remote".to_string(),
            })
            .unwrap();
        add_page(
            &mut initial_provider,
            "app/Target.spg",
            "target",
            "1",
            false,
            r#"{"components":[]}"#,
        );
        add_page(
            &mut initial_provider,
            "app/Keep.spg",
            "keep",
            "1",
            false,
            r#"{"components":[]}"#,
        );
        sync_project_from_remote(
            &initial_provider,
            &manager,
            "s1",
            "proj",
            SessionSyncMode::Full,
        )
        .unwrap();

        let mut refreshed_provider = InMemoryRemoteSessionProvider::new();
        refreshed_provider
            .register_project(RemoteProjectInfo {
                project_ref: "proj".to_string(),
                project_name: "proj".to_string(),
                source_origin: "remote".to_string(),
            })
            .unwrap();
        add_page(
            &mut refreshed_provider,
            "app/Target.spg",
            "target",
            "2",
            false,
            r#"{"components":[{"name":"c"}]}"#,
        );
        let override_graph_db = root.join("override-session.graphdb");
        let filter = SessionRefreshFilter {
            module: None,
            source_path: Some("app/Target.spg".to_string()),
            file_id: None,
            current_source_path: None,
        };
        let options = SessionRefreshOptions {
            session_id: "s1".to_string(),
            remote_server: "https://bi.test".to_string(),
            project_ref: "proj".to_string(),
            project_name: "proj".to_string(),
            sync_mode: SessionSyncMode::Full,
            create_if_missing: false,
            filter: Some(filter),
            graph_db_path: Some(override_graph_db.clone()),
        };

        let report = refresh_session_from_remote(&refreshed_provider, &manager, options).unwrap();

        assert_eq!(
            report.graph_db_path,
            override_graph_db.to_string_lossy().to_string()
        );
        assert!(std::path::Path::new(&report.graph_db_path).exists());
        assert_eq!(report.files.discovered, 1);
        assert_eq!(report.sync.deleted, 0);
        assert_eq!(
            fs::read_to_string(
                root.join("s1")
                    .join("project")
                    .join("app")
                    .join("Target.spg")
            )
            .unwrap(),
            r#"{"components":[{"name":"c"}]}"#
        );
        assert_eq!(
            fs::read_to_string(root.join("s1").join("project").join("app").join("Keep.spg"))
                .unwrap(),
            r#"{"components":[]}"#
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    #[cfg(feature = "cli-local")]
    fn refresh_session_from_remote_failure_keeps_existing_session() {
        let root = test_root("refresh-failure");
        let manager = SessionManager::new(&root);
        let _ = manager
            .create_session("s1", "https://bi.test", "proj", "proj", "remote")
            .unwrap();

        // Write an existing mirror file
        let mirror = crate::session::sync::project_mirror_root(&manager.session_dir("s1"))
            .join("app/Page.spg");
        std::fs::create_dir_all(mirror.parent().unwrap()).unwrap();
        std::fs::write(&mirror, "old content").unwrap();

        // Provider that always fails list_metafiles
        let provider = FailingRemoteSessionProvider;

        let options = SessionRefreshOptions {
            session_id: "s1".to_string(),
            remote_server: "https://bi.test".to_string(),
            project_ref: "proj".to_string(),
            project_name: "proj".to_string(),
            sync_mode: SessionSyncMode::Full,
            create_if_missing: false,
            filter: None,
            graph_db_path: None,
        };

        let _err = refresh_session_from_remote(&provider, &manager, options).unwrap_err();

        // Existing file should still exist
        assert!(mirror.exists());
        let content = std::fs::read_to_string(&mirror).unwrap();
        assert_eq!(content, "old content");

        let _ = fs::remove_dir_all(root);
    }

    struct FailingRemoteSessionProvider;

    impl RemoteSessionProvider for FailingRemoteSessionProvider {
        fn list_projects(&self) -> Result<Vec<RemoteProjectInfo>> {
            Err(anyhow!("always fails"))
        }

        fn list_metafiles(&self, _project_ref: &str) -> Result<Vec<RemoteMetafileEntry>> {
            Err(anyhow!("always fails"))
        }

        fn fetch_metafile_info(&self, _file_ref: &RemoteFileRef) -> Result<RemoteFileInfo> {
            Err(anyhow!("always fails"))
        }

        fn fetch_metafile_content(&self, _file_ref: &RemoteFileRef) -> Result<RemoteFileContent> {
            Err(anyhow!("always fails"))
        }

        fn fetch_changed_since(
            &self,
            _project_ref: &str,
            _since_revision: &str,
        ) -> Result<RemoteChangeSet> {
            Err(anyhow!("always fails"))
        }
    }
}
