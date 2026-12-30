//! Crash-safe active-generation pointer primitives for the Grafeo P0 protocol.
//!
//! This module deliberately owns only the pointer file and its atomic switch. It
//! does not open or mutate a Grafeo database yet. The scanner must stage all
//! graph and side-state writes in a candidate file, then call ActivePointer::activate
//! as the final commit step. Keeping the pointer primitive separate makes failure
//! injection and reopen oracles executable before the scanner wiring lands.
#![cfg(feature = "cli-local")]

use serde::{Deserialize, Serialize};
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};

const POINTER_SCHEMA_VERSION: u32 = 1;

/// 读取指针、归属和清单前核对文件类型。命名管道可能永远等不到另一端。
fn read_regular(path: &Path) -> io::Result<Vec<u8>> {
    if !fs::metadata(path)?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "GRAPH_COMMIT_UNAVAILABLE: expected a regular file at {}",
                path.display()
            ),
        ));
    }
    fs::read(path)
}

/// The only durable record that readers use to select a complete generation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveGeneration {
    pub schema_version: u32,
    pub generation: u64,
    pub commit_seq: u64,
    /// Candidate file name relative to the pointer directory, never an absolute path.
    pub candidate_file: String,
    /// Digest over graph, file states, scanner entries, ownership and checkpoint.
    pub manifest_digest: String,
}

impl ActiveGeneration {
    pub fn new(
        generation: u64,
        commit_seq: u64,
        candidate_file: impl Into<String>,
        digest: impl Into<String>,
    ) -> Self {
        Self {
            schema_version: POINTER_SCHEMA_VERSION,
            generation,
            commit_seq,
            candidate_file: candidate_file.into(),
            manifest_digest: digest.into(),
        }
    }
}

#[derive(Debug)]
pub enum GenerationError {
    Io(io::Error),
    InvalidPointer(String),
}

impl fmt::Display for GenerationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "{err}"),
            Self::InvalidPointer(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for GenerationError {}
impl From<io::Error> for GenerationError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// Fault point used by named P0 tests. It is intentionally before rename, so a
/// failed switch must leave the old pointer untouched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointerWriteFault {
    AfterTempSyncBeforeRename,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ManifestWriteFault {
    OwnershipLedgerDigest,
    DiagnosticsDigest,
    ManifestWrite,
}

/// Atomic active pointer for one logical .grafeo database.
pub struct ActivePointer {
    path: PathBuf,
}

impl ActivePointer {
    pub fn for_database(db_path: impl AsRef<Path>) -> Self {
        let db_path = db_path.as_ref();
        let name = db_path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("graph.grafeo");
        Self {
            path: db_path.with_file_name(format!("{name}.active")),
        }
    }

    pub fn from_path(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn read(&self) -> Result<Option<ActiveGeneration>, GenerationError> {
        if !self.path.try_exists()? {
            return Ok(None);
        }
        let bytes = read_regular(&self.path)?;
        let pointer: ActiveGeneration = serde_json::from_slice(&bytes).map_err(|err| {
            GenerationError::InvalidPointer(format!(
                "GRAPH_COMMIT_REFRESH_REQUIRED: invalid active pointer: {err}"
            ))
        })?;
        validate_pointer(&pointer)?;
        Ok(Some(pointer))
    }

    /// Resolve the selected candidate, refusing a missing file instead of
    /// falling back to an older generation or returning a fake empty graph.
    pub fn resolve_candidate(&self) -> Result<Option<PathBuf>, GenerationError> {
        self.resolve_candidate_checked(None)
    }

    pub fn resolve_candidate_checked(
        &self,
        expected_digest: Option<&str>,
    ) -> Result<Option<PathBuf>, GenerationError> {
        let Some(pointer) = self.read()? else {
            return Ok(None);
        };
        if let Some(expected) = expected_digest {
            if pointer.manifest_digest != expected {
                return Err(GenerationError::InvalidPointer(
                    "GRAPH_COMMIT_REFRESH_REQUIRED: active generation manifest mismatch"
                        .to_string(),
                ));
            }
        }
        self.candidate_path(&pointer).map(Some)
    }

    fn candidate_path(&self, pointer: &ActiveGeneration) -> Result<PathBuf, GenerationError> {
        let parent = containing_dir(&self.path);
        let candidate = parent.join(&pointer.candidate_file);
        if !candidate.is_file()
            || candidate.extension().and_then(|ext| ext.to_str()) != Some("grafeo")
        {
            return Err(GenerationError::InvalidPointer(
                "GRAPH_COMMIT_UNAVAILABLE: active generation candidate is missing".to_string(),
            ));
        }
        Ok(candidate)
    }

    pub fn activate(&self, next: &ActiveGeneration) -> Result<(), GenerationError> {
        self.activate_with_fault(next, None)
    }

    /// Do not advance the pointer for a same-source/no-op manifest.
    pub fn activate_if_changed(&self, next: &ActiveGeneration) -> Result<bool, GenerationError> {
        if let Some(current) = self.read()? {
            if current.manifest_digest == next.manifest_digest {
                return Ok(false);
            }
        }
        self.activate(next)?;
        Ok(true)
    }

    pub fn activate_with_fault(
        &self,
        next: &ActiveGeneration,
        fault: Option<PointerWriteFault>,
    ) -> Result<(), GenerationError> {
        validate_pointer(next)?;
        let bytes = serde_json::to_vec(next).map_err(|err| {
            GenerationError::InvalidPointer(format!("serialize active pointer: {err}"))
        })?;
        install_sidecar(&self.path, &bytes, Sidecar::Replace(fault))?;
        Ok(())
    }
}

/// 指针与清单可以整份替换，项目标记只能首次登记。
enum Sidecar {
    Replace(Option<PointerWriteFault>),
    #[cfg(feature = "grafeo-store")]
    Register,
}

/// 临时文件与目标同目录。文件名还带序号与时间，重启后复用进程号也不会删掉别的临时文件。
fn install_sidecar(path: &Path, data: &[u8], mode: Sidecar) -> io::Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let parent = containing_dir(path);
    fs::create_dir_all(parent)?;
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let tmp = parent.join(format!(
        ".graph-tmp-{}-{nonce}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let mut file = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
    let result = (|| {
        file.write_all(data)?;
        file.sync_all()?;
        drop(file);
        match mode {
            Sidecar::Replace(Some(PointerWriteFault::AfterTempSyncBeforeRename)) => {
                return Err(io::Error::other("injected pointer switch failure"));
            }
            Sidecar::Replace(None) => fs::rename(&tmp, path)?,
            #[cfg(feature = "grafeo-store")]
            Sidecar::Register => {
                // 已存在的归属绝不覆盖。支持硬链接的文件系统上，读者只可能看到完整标记。
                // 不支持的卷仍按原来独占新建的方式写，意外中断留下的残缺标记会阻止认领。
                if let Err(err) = fs::hard_link(&tmp, path) {
                    if err.kind() == io::ErrorKind::AlreadyExists {
                        return Err(err);
                    }
                    let mut owner = OpenOptions::new().write(true).create_new(true).open(path)?;
                    owner.write_all(data)?;
                    owner.sync_all()?;
                }
            }
        }
        sync_parent(parent)
    })();
    let _ = fs::remove_file(&tmp);
    result
}

fn validate_pointer(pointer: &ActiveGeneration) -> Result<(), GenerationError> {
    if pointer.schema_version != POINTER_SCHEMA_VERSION
        || pointer.generation == 0
        || pointer.commit_seq == 0
    {
        return Err(GenerationError::InvalidPointer(
            "GRAPH_COMMIT_REFRESH_REQUIRED: active pointer schema or sequence is invalid"
                .to_string(),
        ));
    }
    let path = Path::new(&pointer.candidate_file);
    if !crate::graph_store::is_grafeo_db_path(path)
        || path.is_absolute()
        || path.components().any(|component| {
            matches!(
                component,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        return Err(GenerationError::InvalidPointer(
            "GRAPH_COMMIT_REFRESH_REQUIRED: active pointer candidate path is unsafe".to_string(),
        ));
    }
    if pointer.manifest_digest.is_empty() {
        return Err(GenerationError::InvalidPointer(
            "GRAPH_COMMIT_REFRESH_REQUIRED: active pointer has no manifest digest".to_string(),
        ));
    }
    Ok(())
}

/// 文件所在目录。只有文件名的相对路径（如 `graph.grafeo`）的 `parent()` 是空串而不是
/// `None`，空串能拼路径却打不开目录，所以同样归到当前目录。
fn containing_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn sync_parent(parent: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        fs::File::open(parent)?.sync_all()?;
    }
    Ok(())
}

#[cfg(feature = "grafeo-store")]
use crate::{
    graph_grafeo::GrafeoGraphStore,
    graph_store::{GraphStoreResult, IndexCommit, IndexReport, IndexStateStore},
};

/// Manifest written beside a real Grafeo candidate before the active pointer can move.
/// The ledger and diagnostics slots stay explicit Options until those writers are wired.
#[cfg(feature = "grafeo-store")]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrafeoCommitManifest {
    pub schema_version: u32,
    pub generation: u64,
    pub commit_seq: u64,
    pub graph_digest: String,
    pub scanner_entries_digest: String,
    pub file_states_digest: String,
    pub checkpoint_digest: String,
    pub ownership_ledger_digest: Option<String>,
    pub diagnostics_digest: Option<String>,
    /// 本代由哪些源文件、哪些内容建成（见 [`source_files_digest`]）；旧 manifest 没有这一项。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_files_digest: Option<String>,
    /// 本代有哪些源文件，只看路径（见 [`source_paths_digest`]）；旧 manifest 没有这一项。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_paths_digest: Option<String>,
    /// 开始读源文件的时刻，Unix 毫秒；此后改动的文件本代不一定读到。旧 manifest 没有这一项。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sources_read_at: Option<u64>,
    /// 候选的完整文件名。旧清单不能证明归属，自动回收会保留它。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_file: Option<String>,
}

#[cfg(feature = "grafeo-store")]
#[derive(Debug)]
pub struct GrafeoStageResult {
    pub pointer: ActiveGeneration,
    pub persist_report: IndexReport,
}

#[cfg(feature = "grafeo-store")]
fn stable_digest_bytes(bytes: &[u8]) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

#[cfg(feature = "grafeo-store")]
pub fn stable_digest<T: Serialize>(value: &T) -> Result<String, GenerationError> {
    let bytes = serde_json::to_vec(value).map_err(|err| {
        GenerationError::InvalidPointer(format!(
            "GRAPH_COMMIT_UNAVAILABLE: manifest serialization failed: {err}"
        ))
    })?;
    Ok(stable_digest_bytes(&bytes))
}

/// 源文件清单的摘要：逻辑路径与内容指纹，与枚举顺序无关。
///
/// 只看 manifest 就能判断「自上次构建以来没有文件变过」，不必为此打开图库。
#[cfg(feature = "grafeo-store")]
pub(crate) fn source_files_digest<'a>(
    files: impl Iterator<Item = (&'a str, &'a str)>,
) -> Result<String, GenerationError> {
    stable_digest(&files.collect::<std::collections::BTreeMap<_, _>>())
}

/// 源文件路径清单的摘要。列目录就能算出，不必读文件内容。
#[cfg(feature = "grafeo-store")]
pub(crate) fn source_paths_digest<'a>(
    paths: impl Iterator<Item = &'a str>,
) -> Result<String, GenerationError> {
    stable_digest(&paths.collect::<std::collections::BTreeSet<_>>())
}

#[cfg(feature = "grafeo-store")]
/// 候选图库旁边的 manifest 文件。
pub(crate) fn manifest_path(candidate: &Path) -> PathBuf {
    candidate.with_extension("manifest.json")
}

#[cfg(feature = "grafeo-store")]
fn write_manifest_atomic(
    path: &Path,
    manifest: &GrafeoCommitManifest,
) -> Result<(), GenerationError> {
    let bytes = serde_json::to_vec_pretty(manifest).map_err(|err| {
        GenerationError::InvalidPointer(format!(
            "GRAPH_COMMIT_UNAVAILABLE: manifest serialization failed: {err}"
        ))
    })?;
    install_sidecar(path, &bytes, Sidecar::Replace(None))?;
    Ok(())
}

#[cfg(feature = "grafeo-store")]
fn manifest_is_complete(manifest: &GrafeoCommitManifest) -> bool {
    !manifest.graph_digest.is_empty()
        && !manifest.scanner_entries_digest.is_empty()
        && !manifest.file_states_digest.is_empty()
        && !manifest.checkpoint_digest.is_empty()
        && manifest.ownership_ledger_digest.is_some()
        && manifest.diagnostics_digest.is_some()
}

#[cfg(feature = "grafeo-store")]
fn stable_digest_path(path: &Path) -> Result<String, GenerationError> {
    use std::hash::{Hash, Hasher};
    use std::io::Read;
    if !fs::metadata(path)?.is_file() {
        return Err(GenerationError::InvalidPointer(
            "GRAPH_COMMIT_UNAVAILABLE: expected a regular Grafeo file".into(),
        ));
    }
    let mut file = fs::File::open(path)?;
    let len: usize = file.metadata()?.len().try_into().map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "graph is larger than the address space",
        )
    })?;
    // 与 stable_digest_bytes 的 [u8] 格式一致，先写入长度，再逐块送入字节。
    // 无变化构建同样校验完整图库，峰值内存不必再随文件字节数增长。
    let mut digest = std::collections::hash_map::DefaultHasher::new();
    len.hash(&mut digest);
    let mut buf = [0u8; 64 * 1024];
    let mut left = len;
    while left > 0 {
        let take = left.min(buf.len());
        file.read_exact(&mut buf[..take])?;
        digest.write(&buf[..take]);
        left -= take;
    }
    if file.metadata()?.len() != len as u64 {
        return Err(GenerationError::InvalidPointer(
            "GRAPH_COMMIT_REFRESH_REQUIRED: graph length changed during verification".into(),
        ));
    }
    Ok(format!("{:016x}", digest.finish()))
}

#[cfg(feature = "grafeo-store")]
fn commit_manifest(
    candidate: &Path,
    generation: u64,
    commit_seq: u64,
    commit: &IndexCommit,
    ownership_ledger_digest: Option<String>,
    diagnostics_digest: Option<String>,
    sources_read_at: Option<u64>,
) -> Result<GrafeoCommitManifest, GenerationError> {
    let mut scanner_entries = commit.scanner_entries.clone();
    scanner_entries.sort_by(|a, b| a.0.cmp(&b.0));
    let mut scanner_deleted = commit.scanner_deleted_paths.clone();
    scanner_deleted.sort();
    let scanner_payload = (scanner_entries, scanner_deleted);
    let mut states = std::collections::BTreeMap::new();
    for (path, state) in &commit.file_states {
        states.insert(path, state);
    }
    Ok(GrafeoCommitManifest {
        schema_version: 1,
        generation,
        commit_seq,
        graph_digest: stable_digest_path(candidate)?,
        scanner_entries_digest: stable_digest(&scanner_payload)?,
        file_states_digest: stable_digest(&states)?,
        checkpoint_digest: stable_digest(&commit.checkpoint)?,
        ownership_ledger_digest,
        diagnostics_digest,
        // 跳过坏文件时，文件状态是上次成功值，不能用来证明本代覆盖了全部输入。
        source_files_digest: if crate::scanner::indexer::source_snapshot_complete(
            &commit.scanner_entries,
        ) {
            Some(source_files_digest(commit.file_states.iter().map(
                |(path, state)| (path.as_str(), state.file_hash.as_str()),
            ))?)
        } else {
            None
        },
        source_paths_digest: Some(source_paths_digest(
            commit.file_states.keys().map(String::as_str),
        )?),
        sources_read_at,
        candidate_file: sources_read_at
            .and_then(|_| candidate.file_name()?.to_str().map(str::to_owned)),
    })
}

#[cfg(feature = "grafeo-store")]
fn validate_manifest(
    pointer: &ActiveGeneration,
    manifest: &GrafeoCommitManifest,
) -> Result<(), GenerationError> {
    if manifest.schema_version != 1
        || manifest.generation != pointer.generation
        || manifest.commit_seq != pointer.commit_seq
    {
        return Err(GenerationError::InvalidPointer(
            "GRAPH_COMMIT_REFRESH_REQUIRED: Grafeo manifest generation mismatch".to_string(),
        ));
    }
    if stable_digest(manifest)? != pointer.manifest_digest {
        return Err(GenerationError::InvalidPointer(
            "GRAPH_COMMIT_REFRESH_REQUIRED: Grafeo manifest digest mismatch".to_string(),
        ));
    }
    if !manifest_is_complete(manifest) {
        return Err(GenerationError::InvalidPointer(
            "GRAPH_COMMIT_UNAVAILABLE: Grafeo candidate lacks ownership ledger or diagnostics"
                .to_string(),
        ));
    }
    Ok(())
}

/// Reopen a Grafeo candidate only when its sidecar proves all commit components.
/// A scanner/file-state/checkpoint-only candidate is deliberately unavailable.
#[cfg(feature = "grafeo-store")]
pub fn reopen_complete_grafeo_candidate(
    pointer: &ActivePointer,
) -> Result<PathBuf, GenerationError> {
    active_candidate_with_manifest(pointer).map(|(candidate, _)| candidate)
}

/// 当前生效的一代及其 manifest；两者对不上或内容不全时报错。
#[cfg(feature = "grafeo-store")]
pub(crate) fn active_candidate_with_manifest(
    pointer: &ActivePointer,
) -> Result<(PathBuf, GrafeoCommitManifest), GenerationError> {
    // 指针只读一次，避免把两次原子切换之间不同代的候选和清单拼在一起。
    let active = pointer.read()?.ok_or_else(|| {
        GenerationError::InvalidPointer(
            "GRAPH_COMMIT_UNAVAILABLE: no active Grafeo pointer".to_string(),
        )
    })?;
    let candidate = pointer.candidate_path(&active)?;
    let bytes = read_regular(&manifest_path(&candidate)).map_err(|_| {
        GenerationError::InvalidPointer(
            "GRAPH_COMMIT_UNAVAILABLE: Grafeo candidate manifest is missing".to_string(),
        )
    })?;
    let manifest: GrafeoCommitManifest = serde_json::from_slice(&bytes).map_err(|err| {
        GenerationError::InvalidPointer(format!(
            "GRAPH_COMMIT_REFRESH_REQUIRED: invalid Grafeo manifest: {err}"
        ))
    })?;
    validate_manifest(&active, &manifest)?;
    Ok((candidate, manifest))
}

#[cfg(feature = "grafeo-store")]
use crate::ownership::ProjectBinding;

/// 候选与清单共用的文件名，不含扩展名。库名本身也可以包含 .candidate-。
#[cfg(feature = "grafeo-store")]
fn generation_stem(stem: &str, prefix: &str) -> bool {
    let Some((pid, nonce)) = stem.strip_prefix(prefix).and_then(|s| s.split_once('-')) else {
        return false;
    };
    pid.parse::<u32>().is_ok() && nonce.parse::<u128>().is_ok()
}

#[cfg(feature = "grafeo-store")]
impl ActivePointer {
    /// 两种查询入口都要校验逻辑库的归属，候选里的绑定还要由引擎独立核对。
    /// 已发布库丢了指针时不能退回旧文件，也不能让读操作新建空库。
    pub(crate) fn query_path(
        db_path: &Path,
        binding: Option<&ProjectBinding>,
    ) -> anyhow::Result<PathBuf> {
        let pointer = Self::for_database(db_path);
        let registered = pointer.check_owner(binding)?;
        let path = match pointer.resolve_candidate()? {
            Some(path) => path,
            None => {
                anyhow::ensure!(
                    !registered && !pointer.has_candidates()?,
                    "GRAPH_COMMIT_UNAVAILABLE: missing active pointer, rebuild the graph"
                );
                db_path.to_path_buf()
            }
        };
        let meta = fs::metadata(&path)?;
        anyhow::ensure!(
            meta.is_file() && meta.len() > 0,
            "GRAPH_COMMIT_UNAVAILABLE: graph file missing or empty"
        );
        Ok(path)
    }

    /// 逻辑库的绑定不随代切换。丢失或损坏的指针和候选不能用来证明归属。
    pub(crate) fn check_owner(&self, binding: Option<&ProjectBinding>) -> anyhow::Result<bool> {
        let path = self.path.with_extension("owner");
        let bytes = match read_regular(&path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(err) => return Err(err.into()),
        };
        let saved: ProjectBinding = serde_json::from_slice(&bytes).map_err(|err| {
            anyhow::anyhow!(
                "GRAPH_PROJECT_BINDING_REQUIRED: invalid {}: {err}",
                path.display()
            )
        })?;
        anyhow::ensure!(
            binding.is_some(),
            "GRAPH_PROJECT_BINDING_REQUIRED: use a project-bound entry point"
        );
        anyhow::ensure!(
            Some(&saved) == binding,
            "GRAPH_PROJECT_BINDING_MISMATCH: graph belongs to another project"
        );
        Ok(true)
    }

    /// 新库在写任何候选前登记，旧库仅在校验通过后登记。返回本次新建的标记供取消时撤销。
    pub(crate) fn register_owner(
        &self,
        binding: &ProjectBinding,
    ) -> anyhow::Result<Option<PathBuf>> {
        if self.check_owner(Some(binding))? {
            return Ok(None);
        }
        let path = self.path.with_extension("owner");
        install_sidecar(&path, &serde_json::to_vec(binding)?, Sidecar::Register)?;
        Ok(Some(path))
    }

    /// 旧版本没有独立绑定。遗留的候选也可能是唯一仍可恢复的副本。
    pub(crate) fn has_candidates(&self) -> io::Result<bool> {
        let parent = containing_dir(&self.path);
        if !parent.try_exists()? {
            return Ok(false);
        }
        let prefix = format!(
            "{}.candidate-",
            self.path.file_stem().unwrap_or_default().to_string_lossy()
        );
        for entry in fs::read_dir(parent)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            // 另一个逻辑库可能与此库同前缀。空文件本身也不能证明曾经发布过；
            // 有清单时即使候选已清空或丢失，仍然保留现场。
            if name
                .strip_suffix(".manifest.json")
                .is_some_and(|s| generation_stem(s, &prefix))
                || (name
                    .strip_suffix(".grafeo")
                    .is_some_and(|s| generation_stem(s, &prefix))
                    && entry.metadata()?.len() > 0)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// 构建开始时，磁盘上那份图的状况。
#[cfg(feature = "grafeo-store")]
pub(crate) enum StoredGraph {
    /// 没有 `.active`：从未发布过，或是指针机制之前的旧库。
    Unpublished,
    /// `verified` 为真时，文件内容与发布时登记的摘要一致。
    Published { path: PathBuf, verified: bool },
    /// 指针读不懂，或它选中的文件不在了。
    Lost { reason: String },
}

/// 查看当前生效的图是否还是发布时的样子。只读，不打开图库。
///
/// 图完全由源文件推出，所以坏了可以重建；但更新版本写的指针不是损坏，仍然报错。
#[cfg(feature = "grafeo-store")]
pub(crate) fn inspect_stored_graph(
    pointer: &ActivePointer,
) -> Result<StoredGraph, GenerationError> {
    if !pointer.path.try_exists()? {
        return Ok(StoredGraph::Unpublished);
    }
    let lost = |reason: String| Ok(StoredGraph::Lost { reason });
    let bytes = read_regular(&pointer.path)?;
    let Ok(saved) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return lost("the .active file is not readable".to_string());
    };
    if let Some(version) = saved.get("schema_version").and_then(|v| v.as_u64()) {
        if version != u64::from(POINTER_SCHEMA_VERSION) {
            return Err(GenerationError::InvalidPointer(format!(
                "GRAPH_COMMIT_REFRESH_REQUIRED: the .active file has format {version}, this version reads {POINTER_SCHEMA_VERSION}"
            )));
        }
    }
    let active = match serde_json::from_value::<ActiveGeneration>(saved) {
        Ok(active) if validate_pointer(&active).is_ok() => active,
        _ => return lost("the .active file is not complete".to_string()),
    };
    let path = containing_dir(&pointer.path).join(&active.candidate_file);
    let manifest = match read_regular(&manifest_path(&path)) {
        Ok(bytes) => {
            // 新格式可能改动了必填字段，先看版本再解码，不能当成旧清单损坏重写。
            let saved = serde_json::from_slice::<serde_json::Value>(&bytes).ok();
            if let Some(version) = saved
                .as_ref()
                .and_then(|v| v.get("schema_version"))
                .and_then(|v| v.as_u64())
                && version != 1
            {
                return Err(GenerationError::InvalidPointer(format!(
                    "GRAPH_COMMIT_REFRESH_REQUIRED: unsupported manifest format {version}"
                )));
            }
            saved.and_then(|v| serde_json::from_value::<GrafeoCommitManifest>(v).ok())
        }
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::InvalidData
            ) =>
        {
            None
        }
        Err(err) => return Err(err.into()),
    }
    .filter(|manifest| validate_manifest(&active, manifest).is_ok());
    match fs::metadata(&path) {
        Ok(info) if info.is_file() && info.len() > 0 => {}
        Ok(_) => {
            return lost(format!(
                "{} is empty or not a regular file",
                active.candidate_file
            ));
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return lost(format!("{} is missing", active.candidate_file));
        }
        Err(err) => return Err(err.into()),
    }
    let verified = match manifest {
        Some(manifest) => graph_file_matches(&path, &manifest)?,
        None => false,
    };
    Ok(StoredGraph::Published { path, verified })
}

/// 图库文件是否仍与发布时逐字节一致。引擎只在读到某一段时才校验那一段，
/// 没读到的损坏不会自己暴露。
#[cfg(feature = "grafeo-store")]
pub(crate) fn graph_file_matches(
    path: &Path,
    manifest: &GrafeoCommitManifest,
) -> Result<bool, GenerationError> {
    Ok(stable_digest_path(path)? == manifest.graph_digest)
}

/// 只回收这个逻辑库发布过的候选，保留当前和上一代。
/// 无清单、无归属记录、文件被改名等情况均不能证明归属，宁可留下文件。
#[cfg(feature = "grafeo-store")]
pub(crate) fn remove_superseded_generations(
    pointer: &ActivePointer,
    active: &Path,
    generation: u64,
) {
    // 从 <库名>.active 取得完整库名，库名本身可以含有 .candidate-。
    let Some(db_name) = pointer.path().file_stem().and_then(|stem| stem.to_str()) else {
        return;
    };
    let prefix = format!("{db_name}.candidate-");
    let Ok(entries) = fs::read_dir(containing_dir(active)) else {
        return;
    };
    for candidate in entries.flatten().map(|entry| entry.path()) {
        let Some(name) = candidate.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !name
            .strip_suffix(".grafeo")
            .is_some_and(|s| generation_stem(s, &prefix))
            || candidate.file_name() == active.file_name()
            || !candidate.is_file()
        {
            continue;
        }
        let manifest = manifest_path(&candidate);
        let Ok(bytes) = read_regular(&manifest) else {
            continue;
        };
        let Ok(saved) = serde_json::from_slice::<GrafeoCommitManifest>(&bytes) else {
            continue;
        };
        if saved.schema_version != 1
            || saved.candidate_file.as_deref() != Some(name)
            || !manifest_is_complete(&saved)
            || saved.generation == 0
            || saved.generation >= generation.saturating_sub(1)
        {
            continue;
        }
        if fs::remove_file(&candidate).is_ok() {
            let _ = fs::remove_file(&manifest);
            let _ = fs::remove_dir_all(crate::graph_grafeo::wal_path(&candidate));
        }
    }
}

/// Build a real Grafeo candidate, persist scanner entries/FileState/checkpoint into it,
/// write the manifest, and switch the active pointer only when every manifest slot is set.
/// The current scanner path passes None for ownership/diagnostics, so it fails closed.
#[cfg(feature = "grafeo-store")]
pub fn stage_grafeo_candidate<F>(
    pointer: &ActivePointer,
    candidate_file: impl AsRef<Path>,
    generation: u64,
    commit_seq: u64,
    commit: IndexCommit,
    ownership_ledger_digest: Option<String>,
    diagnostics_digest: Option<String>,
    pointer_fault: Option<PointerWriteFault>,
    prepare_graph: F,
) -> Result<GrafeoStageResult, GenerationError>
where
    F: FnOnce(&mut GrafeoGraphStore) -> GraphStoreResult<()>,
{
    let relative = candidate_file.as_ref();
    if !crate::graph_store::is_grafeo_db_path(relative)
        || relative.is_absolute()
        || relative.components().any(|component| {
            matches!(
                component,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        return Err(GenerationError::InvalidPointer(
            "GRAPH_COMMIT_REFRESH_REQUIRED: unsafe Grafeo candidate path".to_string(),
        ));
    }
    let parent = containing_dir(pointer.path());
    let candidate = parent.join(relative);
    if candidate.exists() {
        return Err(GenerationError::InvalidPointer(
            "GRAPH_COMMIT_UNAVAILABLE: Grafeo candidate already exists".to_string(),
        ));
    }
    if let Some(dir) = candidate.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut graph = GrafeoGraphStore::open(&candidate).map_err(|err| {
        GenerationError::InvalidPointer(format!(
            "GRAPH_COMMIT_UNAVAILABLE: open Grafeo candidate failed: {err}"
        ))
    })?;
    prepare_graph(&mut graph).map_err(|err| {
        GenerationError::InvalidPointer(format!(
            "GRAPH_COMMIT_UNAVAILABLE: graph staging failed: {err}"
        ))
    })?;
    let report = graph.persist_index(commit.clone()).map_err(|err| {
        GenerationError::InvalidPointer(format!(
            "GRAPH_COMMIT_UNAVAILABLE: index-state staging failed: {err}"
        ))
    })?;
    graph.close().map_err(|err| {
        GenerationError::InvalidPointer(format!(
            "GRAPH_COMMIT_UNAVAILABLE: close candidate failed: {err}"
        ))
    })?;
    let manifest = commit_manifest(
        &candidate,
        generation,
        commit_seq,
        &commit,
        ownership_ledger_digest,
        diagnostics_digest,
        None,
    )?;
    let manifest_digest = stable_digest(&manifest)?;
    write_manifest_atomic(&manifest_path(&candidate), &manifest)?;
    if !manifest_is_complete(&manifest) {
        return Err(GenerationError::InvalidPointer(
            "GRAPH_COMMIT_UNAVAILABLE: Grafeo candidate is missing ownership ledger or diagnostics"
                .to_string(),
        ));
    }
    let next = ActiveGeneration::new(
        generation,
        commit_seq,
        relative.to_string_lossy(),
        manifest_digest,
    );
    pointer.activate_with_fault(&next, pointer_fault)?;
    Ok(GrafeoStageResult {
        pointer: next,
        persist_report: report,
    })
}

#[cfg(feature = "grafeo-store")]
/// Hash the persisted ledger snapshot for the generation manifest.
pub fn grafeo_ownership_ledger_digest(
    ledgers: &std::collections::BTreeMap<String, crate::ownership::FileContributionLedger>,
) -> Result<String, GenerationError> {
    grafeo_ownership_ledger_digest_with_fault(ledgers, None)
}

#[cfg(feature = "grafeo-store")]
pub fn grafeo_ownership_ledger_digest_with_fault(
    ledgers: &std::collections::BTreeMap<String, crate::ownership::FileContributionLedger>,
    fault: Option<ManifestWriteFault>,
) -> Result<String, GenerationError> {
    if fault == Some(ManifestWriteFault::OwnershipLedgerDigest) {
        return Err(GenerationError::InvalidPointer(
            "GRAPH_COMMIT_UNAVAILABLE: ownership ledger writer fault injected".to_string(),
        ));
    }
    stable_digest(ledgers)
}

#[cfg(feature = "grafeo-store")]
/// Write the manifest sidecar for a Grafeo candidate produced by the scanner path.
/// This helper only writes and validates the candidate manifest; the caller must
/// activate the active pointer after complete candidate persistence. Missing
/// ledger/diagnostics still fail closed.
/// Hash the complete persisted diagnostics state for one generation.
#[cfg(feature = "grafeo-store")]
pub fn grafeo_diagnostics_digest(
    scanner_entries: &[(String, Vec<u8>)],
    scanner_deleted_paths: &[String],
    ownership_conflicts: &[crate::ownership::OwnershipConflict],
) -> Result<String, GenerationError> {
    grafeo_diagnostics_digest_with_fault(
        scanner_entries,
        scanner_deleted_paths,
        ownership_conflicts,
        None,
    )
}

#[cfg(feature = "grafeo-store")]
pub fn grafeo_diagnostics_digest_with_fault(
    scanner_entries: &[(String, Vec<u8>)],
    scanner_deleted_paths: &[String],
    ownership_conflicts: &[crate::ownership::OwnershipConflict],
    fault: Option<ManifestWriteFault>,
) -> Result<String, GenerationError> {
    if fault == Some(ManifestWriteFault::DiagnosticsDigest) {
        return Err(GenerationError::InvalidPointer(
            "GRAPH_COMMIT_UNAVAILABLE: diagnostics writer fault injected".to_string(),
        ));
    }
    stable_digest(&(scanner_entries, scanner_deleted_paths, ownership_conflicts))
}

#[cfg(feature = "grafeo-store")]
pub fn write_existing_grafeo_manifest(
    db_path: &Path,
    commit: &IndexCommit,
    ownership_ledger_digest: Option<String>,
    ownership_conflicts: &[crate::ownership::OwnershipConflict],
    identity: Option<(u64, u64)>,
    sources_read_at: Option<u64>,
) -> Result<GrafeoCommitManifest, GenerationError> {
    write_existing_grafeo_manifest_with_fault(
        db_path,
        commit,
        ownership_ledger_digest,
        ownership_conflicts,
        identity,
        sources_read_at,
        None,
    )
}

#[cfg(feature = "grafeo-store")]
pub fn write_existing_grafeo_manifest_with_fault(
    db_path: &Path,
    commit: &IndexCommit,
    ownership_ledger_digest: Option<String>,
    ownership_conflicts: &[crate::ownership::OwnershipConflict],
    identity: Option<(u64, u64)>,
    sources_read_at: Option<u64>,
    fault: Option<ManifestWriteFault>,
) -> Result<GrafeoCommitManifest, GenerationError> {
    let previous = read_regular(&manifest_path(db_path))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<GrafeoCommitManifest>(&bytes).ok());
    let (generation, commit_seq) = identity.unwrap_or_else(|| {
        (
            previous
                .as_ref()
                .map_or(1, |manifest| manifest.generation.saturating_add(1)),
            previous
                .as_ref()
                .map_or(1, |manifest| manifest.commit_seq.saturating_add(1)),
        )
    });
    if fault == Some(ManifestWriteFault::DiagnosticsDigest) {
        return Err(GenerationError::InvalidPointer(
            "GRAPH_COMMIT_UNAVAILABLE: diagnostics writer fault injected".to_string(),
        ));
    }

    let diagnostics_digest = grafeo_diagnostics_digest(
        &commit.scanner_entries,
        &commit.scanner_deleted_paths,
        ownership_conflicts,
    )?;
    let manifest = commit_manifest(
        db_path,
        generation,
        commit_seq,
        commit,
        ownership_ledger_digest,
        Some(diagnostics_digest),
        sources_read_at,
    )?;
    if fault == Some(ManifestWriteFault::ManifestWrite) {
        return Err(GenerationError::InvalidPointer(
            "GRAPH_COMMIT_UNAVAILABLE: manifest writer fault injected".to_string(),
        ));
    }

    write_manifest_atomic(&manifest_path(db_path), &manifest)?;
    if !manifest_is_complete(&manifest) {
        return Err(GenerationError::InvalidPointer(
            "GRAPH_COMMIT_UNAVAILABLE: scanner manifest is missing ownership ledger or diagnostics"
                .to_string(),
        ));
    }
    Ok(manifest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_root(tag: &str) -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "grafeo-generation-{tag}-{stamp}-{}",
            std::process::id()
        ));
        fs::create_dir_all(&root).expect("temp root");
        root
    }

    fn generation(root: &Path, number: u64, digest: &str) -> ActiveGeneration {
        let candidate = format!("g{number:020}.grafeo");
        fs::write(root.join(&candidate), format!("candidate-{digest}")).expect("candidate");
        ActiveGeneration::new(number, number, candidate, digest)
    }

    /// 旧清单按整个字节切片生成。跨缓冲区和非对齐长度也必须逐字节兼容。
    #[cfg(feature = "grafeo-store")]
    #[test]
    fn streamed_graph_digest_accepts_existing_manifests() {
        let root = temp_root("streamed");
        let path = root.join("graph.grafeo");
        for len in [0, 1, 7, 8, 9, 65535, 65536, 65537, 131072, 250017] {
            let bytes: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
            fs::write(&path, &bytes).unwrap();
            assert_eq!(
                stable_digest_path(&path).unwrap(),
                stable_digest_bytes(&bytes),
                "{len}"
            );
        }
        assert!(stable_digest_path(&root).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn grafeo_generation_nth_write_failure_keeps_g0() {
        let root = temp_root("nth-write");
        let pointer = ActivePointer::from_path(root.join("graph.active"));
        let g0 = generation(&root, 1, "conflict:a");
        let g1 = generation(&root, 2, "conflict:b");
        pointer.activate(&g0).expect("g0");
        assert!(
            pointer
                .activate_with_fault(&g1, Some(PointerWriteFault::AfterTempSyncBeforeRename))
                .is_err()
        );
        assert_eq!(pointer.read().expect("read").expect("active"), g0);
        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn grafeo_generation_pointer_switch_crash_reopens_old_or_new_complete() {
        let root = temp_root("crash-reopen");
        let pointer = ActivePointer::from_path(root.join("graph.active"));
        let g0 = generation(&root, 1, "state:g0");
        let g1 = generation(&root, 2, "state:g1");
        pointer.activate(&g0).expect("g0");
        pointer
            .activate_with_fault(&g1, Some(PointerWriteFault::AfterTempSyncBeforeRename))
            .expect_err("injected crash");
        assert_eq!(
            pointer
                .resolve_candidate()
                .expect("resolve")
                .expect("candidate")
                .file_name()
                .unwrap(),
            "g00000000000000000001.grafeo"
        );
        pointer.activate(&g1).expect("g1");
        assert_eq!(pointer.read().expect("read").expect("active"), g1);
        assert!(pointer.resolve_candidate().expect("resolve").is_some());
        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn grafeo_generation_same_source_noop_does_not_advance() {
        let root = temp_root("noop");
        let pointer = ActivePointer::from_path(root.join("graph.active"));
        let g0 = generation(&root, 1, "same-source");
        let g1 = generation(&root, 2, "same-source");
        pointer.activate(&g0).expect("g0");
        assert!(!pointer.activate_if_changed(&g1).expect("noop"));
        assert_eq!(pointer.read().expect("read").expect("active").generation, 1);
        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn grafeo_generation_g0_conflict_a_to_g1_conflict_b_reopens_b() {
        let root = temp_root("conflict");
        let pointer = ActivePointer::from_path(root.join("graph.active"));
        let g0 = generation(&root, 1, "conflict:a");
        let g1 = generation(&root, 2, "conflict:b");
        pointer.activate(&g0).expect("g0");
        pointer.activate(&g1).expect("g1");
        assert_eq!(
            pointer
                .read()
                .expect("read")
                .expect("active")
                .manifest_digest,
            "conflict:b"
        );
        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn grafeo_generation_mismatch_returns_refresh_required() {
        let root = temp_root("mismatch");
        let pointer = ActivePointer::from_path(root.join("graph.active"));
        pointer
            .activate(&generation(&root, 1, "digest:g0"))
            .expect("g0");
        let error = pointer
            .resolve_candidate_checked(Some("digest:other"))
            .expect_err("mismatch");
        assert!(
            error
                .to_string()
                .starts_with("GRAPH_COMMIT_REFRESH_REQUIRED")
        );
        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn grafeo_generation_missing_candidate_returns_unavailable() {
        let root = temp_root("unavailable");
        let pointer = ActivePointer::from_path(root.join("graph.active"));
        pointer
            .activate(&ActiveGeneration::new(1, 1, "missing.grafeo", "digest:g0"))
            .expect("pointer");
        let error = pointer.resolve_candidate().expect_err("missing candidate");
        assert!(error.to_string().starts_with("GRAPH_COMMIT_UNAVAILABLE"));
        fs::remove_dir_all(root).ok();
    }

    #[cfg(all(feature = "cli-local", feature = "grafeo-store"))]
    mod grafeo_real_commit_tests {
        use super::*;
        use crate::diff_refresh::{DiffRefreshCheckpoint, SourceCursor};
        use crate::graph::{FileState, Node, NodeType};
        use crate::graph_grafeo::GrafeoGraphStore;
        use crate::graph_store::{GraphWriteStore, IndexCommit, IndexStateStore};
        use std::collections::HashMap;

        fn commit(path: &str, hash: &str) -> IndexCommit {
            let mut file_states = HashMap::new();
            file_states.insert(
                path.to_string(),
                FileState {
                    file_path: path.to_string(),
                    file_hash: hash.to_string(),
                    mtime: 1,
                    size: 1,
                    node_ids: Vec::new(),
                },
            );
            IndexCommit {
                file_states,
                dirty_nodes: Vec::new(),
                deleted_nodes: Vec::new(),
                checkpoint: Some(DiffRefreshCheckpoint {
                    active: SourceCursor::new(1, vec![format!("event-{hash}")]),
                    deleted: SourceCursor::new(1, vec![format!("deleted-{hash}")]),
                }),
                delta: None,
                scanner_entries: vec![(path.to_string(), format!("entry-{hash}").into_bytes())],
                scanner_deleted_paths: Vec::new(),
            }
        }

        fn prepare_graph(
            id: &str,
        ) -> impl FnOnce(&mut GrafeoGraphStore) -> crate::graph_store::GraphStoreResult<()>
        {
            let id = id.to_string();
            move |graph| {
                graph.upsert_node(Node {
                    id,
                    node_type: NodeType::Page,
                    path: "fixture/page".to_string(),
                    name: "fixture".to_string(),
                    meta: None,
                    origin_file: Some("source.tbl".to_string()),
                })
            }
        }

        #[test]
        fn grafeo_real_candidate_missing_ledger_or_diagnostics_is_unavailable_after_reopen() {
            let root = temp_root("real-grafeo-commit");
            let pointer = ActivePointer::from_path(root.join("graph.active"));
            let g0 = stage_grafeo_candidate(
                &pointer,
                "generations/g00000000000000000001.grafeo",
                1,
                1,
                commit("source.tbl", "g0"),
                Some("ledger:g0".to_string()),
                Some("diagnostics:g0".to_string()),
                None,
                prepare_graph("g0"),
            )
            .expect("complete G0");
            let g0_path = reopen_complete_grafeo_candidate(&pointer).expect("reopen G0");
            let reopened = GrafeoGraphStore::open_read_only(&g0_path).expect("open G0");
            assert!(
                reopened
                    .load_file_states()
                    .expect("file states")
                    .contains_key("source.tbl")
            );
            reopened.close().expect("close G0");

            let failed = stage_grafeo_candidate(
                &pointer,
                "generations/g00000000000000000002.grafeo",
                2,
                2,
                commit("source.tbl", "g1"),
                None,
                None,
                None,
                prepare_graph("g1"),
            )
            .expect_err("unwired ledger/diagnostics must fail closed");
            assert!(failed.to_string().starts_with("GRAPH_COMMIT_UNAVAILABLE"));
            assert_eq!(
                pointer.read().expect("read G0").expect("active"),
                g0.pointer
            );
            assert_eq!(
                reopen_complete_grafeo_candidate(&pointer).expect("reopen old G0"),
                g0_path
            );

            let g1_candidate = root.join("generations/g00000000000000000002.grafeo");
            let bytes = fs::read(manifest_path(&g1_candidate)).expect("G1 manifest");
            let g1_manifest: GrafeoCommitManifest =
                serde_json::from_slice(&bytes).expect("manifest");
            pointer
                .activate(&ActiveGeneration::new(
                    2,
                    2,
                    "generations/g00000000000000000002.grafeo",
                    stable_digest(&g1_manifest).expect("manifest digest"),
                ))
                .expect("simulate bad active pointer");
            let unavailable =
                reopen_complete_grafeo_candidate(&pointer).expect_err("incomplete G1");
            assert!(
                unavailable
                    .to_string()
                    .starts_with("GRAPH_COMMIT_UNAVAILABLE")
            );

            let pointer = ActivePointer::from_path(root.join("graph-recovered.active"));
            let _ = stage_grafeo_candidate(
                &pointer,
                "generations/g00000000000000000003.grafeo",
                3,
                3,
                commit("source.tbl", "g2"),
                Some("ledger:g2".to_string()),
                Some("diagnostics:g2".to_string()),
                Some(PointerWriteFault::AfterTempSyncBeforeRename),
                prepare_graph("g2"),
            )
            .expect_err("pointer switch fault");
            assert!(pointer.read().expect("read failed pointer").is_none());
            fs::remove_dir_all(root).ok();
        }
    }
}

#[cfg(test)]
mod active_pointer_reader_regression_tests {
    use super::*;

    #[test]
    fn active_pointer_reader_accepts_file_and_rejects_directory_candidate() {
        let root = std::env::temp_dir().join(format!(
            "metadata-checker-active-pointer-reader-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("create root");
        let db = root.join("graph.grafeo");
        let pointer = ActivePointer::for_database(&db);

        let file_name = "graph.grafeo.candidate-file.grafeo";
        let file_path = root.join(file_name);
        std::fs::write(&file_path, b"grafeo-placeholder").expect("write candidate file");
        pointer
            .activate(&ActiveGeneration::new(1, 1, file_name, "digest:file"))
            .expect("activate file candidate");
        assert_eq!(
            pointer.resolve_candidate().expect("resolve file candidate"),
            Some(file_path)
        );

        let dir_name = "graph.grafeo.candidate-directory.grafeo";
        std::fs::create_dir_all(root.join(dir_name)).expect("create candidate directory");
        pointer
            .activate(&ActiveGeneration::new(2, 2, dir_name, "digest:directory"))
            .expect("activate directory candidate");
        let error = pointer
            .resolve_candidate()
            .expect_err("directory candidate must fail closed");
        assert!(error.to_string().contains("GRAPH_COMMIT_UNAVAILABLE"));

        let _ = std::fs::remove_dir_all(&root);
    }
}
