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
        if !self.path.exists() {
            return Ok(None);
        }
        let bytes = fs::read(&self.path)?;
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
        let parent = self.path.parent().unwrap_or_else(|| Path::new("."));
        let candidate = parent.join(&pointer.candidate_file);
        if !candidate.is_file() {
            return Err(GenerationError::InvalidPointer(
                "GRAPH_COMMIT_UNAVAILABLE: active generation candidate is missing".to_string(),
            ));
        }
        Ok(Some(candidate))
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
        let parent = self.path.parent().unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)?;
        let file_name = self
            .path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("active");
        let tmp = parent.join(format!(".{file_name}.tmp-{}", std::process::id()));
        let bytes = serde_json::to_vec(next).map_err(|err| {
            GenerationError::InvalidPointer(format!("serialize active pointer: {err}"))
        })?;
        let result = (|| {
            let mut file = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            if fault == Some(PointerWriteFault::AfterTempSyncBeforeRename) {
                return Err(io::Error::new(
                    io::ErrorKind::Other,
                    "injected pointer switch failure",
                ));
            }
            fs::rename(&tmp, &self.path)?;
            sync_parent(parent)?;
            Ok(())
        })();
        let _ = fs::remove_file(&tmp);
        result.map_err(GenerationError::Io)
    }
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
    if pointer.candidate_file.is_empty()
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

fn sync_parent(parent: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        fs::File::open(parent)?.sync_all()?;
    }
    Ok(())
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
}
