//! M54 META_FILES 变更源接口
//!
//! `MetaFilesChangeSource` 统一 fixture 与 BI 真源的产出契约：
//! `poll` 按水位增量拉取，`bootstrap` 供无 checkpoint 的既有 session 安全初始化。

use anyhow::Result;

use super::types::{ChangeSet, MetaFilesWatermark};
use crate::session::{RemoteSessionFile, SessionManifest};
use std::collections::HashMap;

/// 全量同步可能保留改名前的历史墓碑，同一文件以活动记录为准。
pub(super) fn manifest_index(manifest: &SessionManifest) -> HashMap<&str, &RemoteSessionFile> {
    let mut by_id = HashMap::new();
    for entry in &manifest.files {
        if let Some(id) = entry.file_id.as_deref()
            && (!entry.deleted || !by_id.contains_key(id))
        {
            by_id.insert(id, entry);
        }
    }
    by_id
}

/// META_FILES 变更源契约。
///
/// 实现方负责按真源字段语义（见 `types` 模块注释）生成事件，
/// 且任一事件非法时整次调用失败、双 cursor 均不推进。
pub trait MetaFilesChangeSource {
    /// 拉取严格晚于 `since` 的变更；无新事件时返回空集合且 cursor 原样保留。
    fn poll(&self, since: &MetaFilesWatermark) -> Result<ChangeSet>;

    /// 会话轮询可利用同一份完整清单补回时钟落后、只改名或恢复的文件。
    /// 纯事件源保持原有的游标契约，不要求提供全量快照。
    fn poll_for_session(
        &self,
        since: &MetaFilesWatermark,
        _manifest: &SessionManifest,
        _pending_hashes: &HashMap<String, String>,
    ) -> Result<ChangeSet> {
        self.poll(since)
    }

    /// 无 checkpoint 的既有 session 安全初始化：
    /// 对照 manifest 与远端快照，只产出新增/不一致/远端已缺失的文件，
    /// 并把 active/deleted cursor 初始化到各自快照边界。
    fn bootstrap(&self, manifest: &SessionManifest) -> Result<ChangeSet>;
}
