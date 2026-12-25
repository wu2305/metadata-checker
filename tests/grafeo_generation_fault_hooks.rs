//! Manifest-only fault helpers. These tests do not open Grafeo or exercise the active pointer.
//! Real candidate/reopen coverage lives in p0_g1_g2_fault_matrix_tests.rs.
//! Keep this file limited to sidecar manifest digest/write fail-closed behavior.
#![cfg(all(feature = "cli-local", feature = "grafeo-store"))]

use metadata_checker::grafeo_generation::{
    ManifestWriteFault, grafeo_diagnostics_digest, grafeo_diagnostics_digest_with_fault,
    grafeo_ownership_ledger_digest, grafeo_ownership_ledger_digest_with_fault,
    write_existing_grafeo_manifest_with_fault,
};
use metadata_checker::graph_store::IndexCommit;
use metadata_checker::ownership::FileContributionLedger;
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

fn temp_manifest_target(tag: &str) -> (PathBuf, PathBuf) {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos()
        .to_string();
    let root = std::env::temp_dir().join("metadata-checker-".to_string() + tag + "-" + &unique);
    fs::create_dir_all(&root).unwrap();
    // Deliberately not a Grafeo database: this target only gives the manifest helper a file to hash.
    let target = root.join("manifest-source");
    fs::write(&target, b"manifest-only fixture").unwrap();
    (root, target)
}

fn commit(path: &str, hash: &str) -> IndexCommit {
    IndexCommit {
        file_states: Default::default(),
        dirty_nodes: Vec::new(),
        deleted_nodes: Vec::new(),
        checkpoint: None,
        delta: None,
        scanner_entries: vec![(path.to_string(), hash.as_bytes().to_vec())],
        scanner_deleted_paths: Vec::new(),
    }
}

#[test]
fn grafeo_manifest_writer_persists_side_state_digests() -> Result<(), Box<dyn std::error::Error>> {
    let (root, target) = temp_manifest_target("g2-success");
    let ledgers: BTreeMap<String, FileContributionLedger> = BTreeMap::new();
    let ledger = grafeo_ownership_ledger_digest(&ledgers)?;
    let entries = vec![("source.tbl".to_string(), b"diagnostic-g2".to_vec())];
    let diagnostics = grafeo_diagnostics_digest(&entries, &[], &[])?;
    let manifest = write_existing_grafeo_manifest_with_fault(
        &target,
        &commit("source.tbl", "diagnostic-g2"),
        Some(ledger.clone()),
        &[],
        Some((2, 2)),
        None,
        None,
    )?;
    if (manifest.generation, manifest.commit_seq) != (2, 2) {
        return Err("generation mismatch".into());
    }
    if manifest.ownership_ledger_digest.as_deref() != Some(ledger.as_str()) {
        return Err("ledger digest mismatch".into());
    }
    if manifest.diagnostics_digest.as_deref() != Some(diagnostics.as_str()) {
        return Err("diagnostics digest mismatch".into());
    }
    let persisted: metadata_checker::grafeo_generation::GrafeoCommitManifest =
        serde_json::from_slice(&fs::read(target.with_extension("manifest.json"))?)?;
    if persisted != manifest {
        return Err("persisted manifest differs".into());
    }
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn grafeo_manifest_writer_fault_preserves_previous_manifest()
-> Result<(), Box<dyn std::error::Error>> {
    let (root, target) = temp_manifest_target("rollback");
    let ledgers: BTreeMap<String, FileContributionLedger> = BTreeMap::new();
    let ledger = grafeo_ownership_ledger_digest(&ledgers)?;
    let g1 = write_existing_grafeo_manifest_with_fault(
        &target,
        &commit("source.tbl", "g1"),
        Some(ledger.clone()),
        &[],
        Some((1, 1)),
        None,
        None,
    )?;
    let old = fs::read(target.with_extension("manifest.json"))?;
    let error = write_existing_grafeo_manifest_with_fault(
        &target,
        &commit("source.tbl", "diagnostic-g2"),
        Some(ledger),
        &[],
        Some((2, 2)),
        None,
        Some(ManifestWriteFault::ManifestWrite),
    );
    if error.is_ok() {
        return Err("fault unexpectedly succeeded".into());
    }
    if fs::read(target.with_extension("manifest.json"))? != old {
        return Err("G1 manifest was changed".into());
    }
    if g1.generation != 1 {
        return Err("G1 generation mismatch".into());
    }
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn grafeo_manifest_digest_helpers_fail_closed() -> Result<(), Box<dyn std::error::Error>> {
    let ledgers: BTreeMap<String, FileContributionLedger> = BTreeMap::new();
    if grafeo_ownership_ledger_digest_with_fault(
        &ledgers,
        Some(ManifestWriteFault::OwnershipLedgerDigest),
    )
    .is_ok()
    {
        return Err("ledger fault unexpectedly succeeded".into());
    }
    if grafeo_diagnostics_digest_with_fault(
        &[],
        &[],
        &[],
        Some(ManifestWriteFault::DiagnosticsDigest),
    )
    .is_ok()
    {
        return Err("diagnostics fault unexpectedly succeeded".into());
    }
    Ok(())
}
