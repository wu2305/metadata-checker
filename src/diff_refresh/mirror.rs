//! M54 文件 mirror 差量应用。
//!
//! 文件身份和路径分开处理。先按 file_id 折叠本轮事件、暂存下载的内容，再按最终路径
//! 安装文件，最后删除无人使用的旧路径。互换文件名、改名链和同路径重建都走同一规则。
//! 下载或校验失败不替换文件；安装逐文件原子，安装中断可能留下一部分新内容。
//! 发生错误不改变内存清单或推进水位，重放会用实际字节复核镜像。

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::Path;

use anyhow::{Context, Result, anyhow};

use super::types::{ChangeSet, ChangedRemoteFile};
use crate::remote_metadata::RemoteFileRef;
use crate::session::RemoteSessionProvider;
use crate::session::manifest::{RemoteSessionFile, SessionManifest};
use crate::session::remote_provider::fetch_session_content;
use crate::session::sync::{
    StagedText, checked_relative_path, hash_text, mirror_matches, project_mirror_root,
};
use crate::storage_provider::{DocumentFileMetadata, DocumentProvider, LocalDocumentProvider};

/// mirror 差量应用统计。
///
/// 四类计数互斥：改名只计入 `renamed`，不再计入 `written`。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MirrorApplyReport {
    /// 原子写入的非改名文件数。
    pub written: usize,
    /// 删除的文件数。
    pub deleted: usize,
    /// 改名（同 file_id 路径迁移）文件数。
    pub renamed: usize,
    /// 内容与本地 hash 一致、跳过写入的文件数。
    pub unchanged: usize,
}

/// 同毫秒的 active 可能排在另一个 file_id 的 deleted 之前，不能按路径逐事件删文件。
pub fn apply_changeset_to_mirror(
    session_dir: &Path,
    manifest: &mut SessionManifest,
    changeset: &ChangeSet,
    provider: &dyn RemoteSessionProvider,
) -> Result<MirrorApplyReport> {
    let root = project_mirror_root(session_dir);
    fs::create_dir_all(&root)
        .with_context(|| format!("failed to create session project mirror {}", root.display()))?;
    let ids: HashSet<_> = changeset
        .changed
        .iter()
        .map(|e| e.file_id.as_str())
        .collect();
    let mut files = BTreeMap::new();
    let mut changed = BTreeMap::new();
    for file in &manifest.files {
        if let Some(id) = file.file_id.as_deref().filter(|id| ids.contains(id)) {
            // 兼容全量同步留下的同 id 历史墓碑，活动记录优先。
            if !file.deleted || !changed.contains_key(id) {
                changed.insert(id, file.clone());
            }
        } else {
            files.insert(file.source_path.clone(), file.clone());
        }
    }
    let mut retired = BTreeSet::new();
    let mut staged = BTreeMap::new();
    let mut report = MirrorApplyReport::default();
    for event in &changeset.changed {
        let id = event.file_id.as_str();
        let prior = changed.remove(id);
        staged.remove(id);
        if event.deleted {
            let mut file = prior.unwrap_or_else(|| tombstone(event));
            file.deleted = true;
            retired.insert(file.source_path.clone());
            changed.insert(id, file);
            report.deleted += 1;
            continue;
        }
        let mut file_ref = RemoteFileRef::try_new(
            &manifest.project_ref,
            &event.source_path,
            Some(event.file_id.clone()),
        )
        .map_err(|e| anyhow!("invalid diff refresh file ref: {e}"))?;
        // getFileContent 只返回正文，版本来自已经读取的活动清单。完整前缀
        // 包含文件 ID，不能简单地用冒号切割文件 ID 或版本字符串。
        file_ref.revision = event
            .event_id
            .strip_prefix("active:")
            .and_then(|text| text.strip_prefix(id))
            .and_then(|text| text.strip_prefix(':'))
            .filter(|version| !version.is_empty())
            .map(str::to_owned);
        let content = fetch_session_content(provider, &file_ref)
            .with_context(|| format!("failed to fetch diff refresh file {}", event.source_path))?;
        let path = root.join(checked_relative_path(&event.source_path)?);
        let hash = hash_text(&content.raw_text);
        // 重放一次已完成的互换时，当前登记路径比旧事件的 previous_source_path 更新。
        let old = prior
            .as_ref()
            .map(|f| f.source_path.as_str())
            .or(event.previous_source_path.as_deref())
            .filter(|p| *p != event.source_path);
        let unchanged = old.is_none()
            && prior
                .as_ref()
                .is_some_and(|f| !f.deleted && f.hash.as_ref() == Some(&hash))
            && mirror_matches(&path, &content.raw_text)?;
        if unchanged {
            report.unchanged += 1;
        } else {
            staged.insert(id, StagedText::new(&path, &content.raw_text)?);
            if let Some(previous) = old {
                retired.insert(previous.to_owned());
                report.renamed += 1;
            } else {
                report.written += 1;
            }
        }
        // 恢复、仅改路径的操作即使没有改动字节，也必须等新路径提交后再确认。
        let indexed_hash = prior.and_then(|file| {
            if (file.deleted || file.source_path != event.source_path)
                && file.indexed_hash.as_ref() == Some(&hash)
            {
                None
            } else {
                file.indexed_hash
            }
        });
        changed.insert(
            id,
            RemoteSessionFile {
                source_path: event.source_path.clone(),
                file_id: Some(event.file_id.clone()),
                revision: content.revision,
                etag: None,
                mtime: Some(event.updated_at_ms),
                size: Some(content.raw_text.len() as u64),
                hash: Some(hash),
                indexed_hash,
                deleted: false,
            },
        );
    }
    // 保留活动记录，旧文件的删除只在路径没有新主人时留下墓碑。
    let mut destinations = HashSet::new();
    for file in changed.into_values() {
        if file.deleted {
            files.entry(file.source_path.clone()).or_insert(file);
            continue;
        }
        let relative = checked_relative_path(&file.source_path)?;
        anyhow::ensure!(
            destinations.insert(relative),
            "DIFF_REFRESH_PATH_CONFLICT: multiple active files at {}",
            file.source_path
        );
        files.insert(file.source_path.clone(), file);
    }
    let mut removals = Vec::new();
    for old in retired {
        let relative = checked_relative_path(&old)?;
        if !files.get(&old).is_some_and(|f| !f.deleted) && !destinations.contains(&relative) {
            removals.push(root.join(relative));
        }
    }
    for write in staged.into_values() {
        write.install()?;
    }
    for path in removals {
        match fs::remove_file(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            result => result.with_context(|| {
                format!("failed to remove retired session file {}", path.display())
            })?,
        }
    }
    manifest.files = files.into_values().collect();
    Ok(report)
}

fn tombstone(event: &ChangedRemoteFile) -> RemoteSessionFile {
    RemoteSessionFile {
        source_path: event.source_path.clone(),
        file_id: Some(event.file_id.clone()),
        revision: None,
        etag: None,
        mtime: Some(event.updated_at_ms),
        size: None,
        hash: None,
        indexed_hash: None,
        deleted: true,
    }
}

/// 会话中只有清单里的活动页与表可入图，避免把崩溃残留或已删除的副本当作页面。
/// 其他本地扩展（如脚本）仍由扫描器处理。
/// 在扫描阶段第一次读文件时核对字节，避免两次读到不同版本，也避免每次刷新重读整个镜像。
pub(crate) struct MirrorReader<'a> {
    active: HashSet<&'a str>,
    deleted: BTreeSet<&'a str>,
    pending: std::cell::RefCell<BTreeMap<std::path::PathBuf, &'a RemoteSessionFile>>,
}

impl<'a> MirrorReader<'a> {
    pub(crate) fn new(root: &Path, manifest: &'a SessionManifest) -> Result<Self> {
        let mut pending = BTreeMap::new();
        let mut active = HashSet::new();
        for f in &manifest.files {
            if !f.deleted {
                anyhow::ensure!(
                    active.insert(f.source_path.as_str()),
                    "DIFF_REFRESH_PATH_CONFLICT: multiple active files at {}",
                    f.source_path
                );
            }
            if !f.deleted
                && f.hash.is_some()
                && (f.source_path.ends_with(".spg") || f.source_path.ends_with(".tbl"))
            {
                pending.insert(root.join(checked_relative_path(&f.source_path)?), f);
            }
        }
        Ok(Self {
            active,
            pending: pending.into(),
            deleted: manifest
                .files
                .iter()
                .filter(|file| file.deleted)
                .map(|file| file.source_path.as_str())
                .collect(),
        })
    }

    /// 恢复丢失、截断或被本地编辑过的缓存。只接受本轮清单已确认的版本，
    /// 若服务器已变化则交回下一轮重新拉取事件，不让候选图越过水位。
    pub(super) fn repair(self, project: &str, provider: &dyn RemoteSessionProvider) -> Result<()> {
        let mut writes = Vec::new();
        for (path, file) in self.pending.into_inner() {
            let mut file_ref =
                RemoteFileRef::try_new(project, &file.source_path, file.file_id.clone())
                    .map_err(|e| anyhow!("invalid session mirror path: {e}"))?;
            file_ref.revision.clone_from(&file.revision);
            let content = fetch_session_content(provider, &file_ref)
                .with_context(|| format!("failed to restore mirror file {}", file.source_path))?;
            anyhow::ensure!(
                Some(hash_text(&content.raw_text)) == file.hash,
                "DIFF_REFRESH_MIRROR_CHANGED: {}",
                file.source_path
            );
            writes.push(StagedText::new(&path, &content.raw_text)?);
        }
        for write in writes {
            write.install()?;
        }
        Ok(())
    }
}

impl crate::scanner::indexer::VerifiedMirror for MirrorReader<'_> {
    fn includes(&self, logical_path: &str) -> bool {
        !(logical_path.ends_with(".spg") || logical_path.ends_with(".tbl"))
            || self.active.contains(logical_path)
    }
    fn complete(&self) -> bool {
        self.pending.borrow().is_empty()
    }
    fn confirms_empty(
        &self,
        previous: &std::collections::HashMap<String, crate::graph::FileState>,
    ) -> bool {
        previous
            .keys()
            .all(|path| self.deleted.contains(path.as_str()))
    }
}

impl DocumentProvider for MirrorReader<'_> {
    fn read_bytes(&self, path: &Path) -> Result<Vec<u8>> {
        let content = LocalDocumentProvider.read_bytes(path)?;
        let mut pending = self.pending.borrow_mut();
        if let Some(file) = pending.get(path) {
            let text = std::str::from_utf8(&content)?;
            anyhow::ensure!(
                Some(hash_text(text)) == file.hash,
                "DIFF_REFRESH_MIRROR_CHANGED: {}",
                file.source_path
            );
            pending.remove(path);
        }
        Ok(content)
    }

    fn metadata(&self, path: &Path) -> Result<DocumentFileMetadata> {
        LocalDocumentProvider.metadata(path)
    }
}
