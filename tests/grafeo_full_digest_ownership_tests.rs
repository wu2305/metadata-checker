#![cfg(all(feature = "cli-local", feature = "grafeo-store"))]

use metadata_checker::diff_refresh::{DiffRefreshCheckpoint, SourceCursor};
use metadata_checker::grafeo_generation::{
    ActivePointer, GrafeoCommitManifest, grafeo_diagnostics_digest, grafeo_ownership_ledger_digest,
    reopen_complete_grafeo_candidate, stable_digest, stage_grafeo_candidate,
};
use metadata_checker::graph::{FileState, Node, NodeType};
use metadata_checker::graph_grafeo::{GrafeoGraphStore, PersistWriteFault, PersistWriteKind};
use metadata_checker::graph_store::{
    GraphReadStore, GraphWriteStore, IndexCommit, IndexStateStore,
};
use metadata_checker::ownership::{FileContributionLedger, ProjectBinding};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

fn empty_commit() -> IndexCommit {
    IndexCommit {
        file_states: HashMap::new(),
        dirty_nodes: Vec::new(),
        deleted_nodes: Vec::new(),
        checkpoint: None,
        delta: None,
        scanner_entries: Vec::new(),
        scanner_deleted_paths: Vec::new(),
    }
}

fn commit(hash: &str) -> IndexCommit {
    let mut file_states = HashMap::new();
    file_states.insert(
        "source.tbl".to_string(),
        FileState {
            file_path: "source.tbl".to_string(),
            file_hash: hash.to_string(),
            mtime: 1,
            size: 1,
            node_ids: vec![format!("page:{hash}")],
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
        scanner_entries: vec![(
            "source.tbl".to_string(),
            format!("entry-{hash}").into_bytes(),
        )],
        scanner_deleted_paths: Vec::new(),
    }
}

fn ledger(hash: &str) -> BTreeMap<String, FileContributionLedger> {
    let mut ledgers = BTreeMap::new();
    ledgers.insert(
        "source.tbl".to_string(),
        FileContributionLedger::new("source.tbl", hash),
    );
    ledgers
}

fn root(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "metadata-checker-full-digest-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos()
    ));
    fs::create_dir_all(&root).expect("root");
    root
}

fn prepare(
    id: &str,
) -> impl FnOnce(&mut GrafeoGraphStore) -> metadata_checker::graph_store::GraphStoreResult<()> {
    let id = id.to_string();
    move |store| {
        store.upsert_node(Node {
            id: format!("page:{id}"),
            node_type: NodeType::Page,
            path: format!("fixture/{id}"),
            name: id,
            meta: None,
            origin_file: Some("source.tbl".to_string()),
        })
    }
}

fn read_manifest(candidate: &Path) -> GrafeoCommitManifest {
    serde_json::from_slice(
        &fs::read(candidate.with_extension("manifest.json")).expect("manifest bytes"),
    )
    .expect("manifest json")
}

fn assert_manifest_digests(
    candidate: &Path,
    commit: &IndexCommit,
    ledgers: &BTreeMap<String, FileContributionLedger>,
    ledger_digest: &str,
    diagnostics_digest: &str,
) {
    let manifest = read_manifest(candidate);
    assert!(
        !manifest.graph_digest.is_empty(),
        "graph digest must be real"
    );
    let mut states = BTreeMap::new();
    for (path, state) in &commit.file_states {
        states.insert(path, state);
    }
    assert_eq!(
        manifest.scanner_entries_digest,
        stable_digest(&(
            commit.scanner_entries.clone(),
            commit.scanner_deleted_paths.clone()
        ))
        .expect("scanner digest")
    );
    assert_eq!(
        manifest.file_states_digest,
        stable_digest(&states).expect("file state digest")
    );
    assert_eq!(
        manifest.checkpoint_digest,
        stable_digest(&commit.checkpoint).expect("checkpoint digest")
    );
    assert_eq!(
        manifest.ownership_ledger_digest.as_deref(),
        Some(ledger_digest)
    );
    assert_eq!(
        manifest.diagnostics_digest.as_deref(),
        Some(diagnostics_digest)
    );
    assert_eq!(
        grafeo_ownership_ledger_digest(ledgers).expect("ledger recompute"),
        ledger_digest
    );
    assert_eq!(
        grafeo_diagnostics_digest(&commit.scanner_entries, &commit.scanner_deleted_paths, &[])
            .expect("diagnostics recompute"),
        diagnostics_digest
    );
}

#[test]
fn grafeo_candidate_g1_to_g2_recomputes_all_manifest_digests() {
    let root = root("g1-g2");
    let pointer = ActivePointer::from_path(root.join("graph.active"));
    let c1 = commit("g1");
    let l1 = ledger("g1");
    let ld1 = grafeo_ownership_ledger_digest(&l1).expect("ledger digest g1");
    let dd1 = grafeo_diagnostics_digest(&c1.scanner_entries, &c1.scanner_deleted_paths, &[])
        .expect("diagnostics digest g1");
    let g1 = stage_grafeo_candidate(
        &pointer,
        "generations/g00000000000000000001.grafeo",
        1,
        1,
        c1.clone(),
        Some(ld1.clone()),
        Some(dd1.clone()),
        None,
        prepare("g1"),
    )
    .expect("stage G1");
    let g1_path = reopen_complete_grafeo_candidate(&pointer).expect("reopen G1");
    assert_manifest_digests(&g1_path, &c1, &l1, &ld1, &dd1);
    assert_eq!(g1.pointer.generation, 1);

    let c2 = commit("g2");
    let l2 = ledger("g2");
    let ld2 = grafeo_ownership_ledger_digest(&l2).expect("ledger digest g2");
    let dd2 = grafeo_diagnostics_digest(&c2.scanner_entries, &c2.scanner_deleted_paths, &[])
        .expect("diagnostics digest g2");
    let g2 = stage_grafeo_candidate(
        &pointer,
        "generations/g00000000000000000002.grafeo",
        2,
        2,
        c2.clone(),
        Some(ld2.clone()),
        Some(dd2.clone()),
        None,
        prepare("g2"),
    )
    .expect("stage G2");
    let g2_path = reopen_complete_grafeo_candidate(&pointer).expect("reopen G2");
    assert_manifest_digests(&g2_path, &c2, &l2, &ld2, &dd2);
    assert_eq!(
        pointer.read().expect("pointer").expect("active").generation,
        2
    );
    assert_eq!(g2.pointer.commit_seq, 2);
    let reopened = GrafeoGraphStore::open_read_only(&g2_path).expect("read G2");
    assert_eq!(
        reopened.load_file_states().expect("states")["source.tbl"].file_hash,
        "g2"
    );
    assert_eq!(
        reopened
            .load_scanner_diagnostic_entries()
            .expect("diagnostics"),
        vec![("source.tbl".to_string(), b"entry-g2".to_vec())]
    );
    assert_eq!(
        reopened
            .load_diff_refresh_checkpoint()
            .expect("checkpoint")
            .expect("checkpoint")
            .active
            .boundary_event_ids,
        vec!["event-g2".to_string()]
    );
    assert!(reopened.iter_nodes().expect("nodes").next().is_some());
    reopened.close().expect("close G2");
    fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn grafeo_ownership_writer_faults_are_isolated_to_discarded_g2() {
    for kind in [
        PersistWriteKind::OwnershipLedgerUpsert,
        PersistWriteKind::OwnershipLedgerDelete,
        PersistWriteKind::OwnershipSchemaMarker,
        PersistWriteKind::OwnershipLedgerVersionMarker,
        PersistWriteKind::ProjectBindingSchemaMarker,
        PersistWriteKind::ProjectBindingMarker,
    ] {
        let root = root(&format!("ownership-{kind:?}"));
        let binding = ProjectBinding::new(format!("ownership-fault-{kind:?}")).expect("binding");
        let g1_path = root.join("g1.grafeo");
        let old = ledger("g1");
        let mut g1 = GrafeoGraphStore::open_with_ownership(&g1_path, &binding).expect("open G1");
        g1.replace_ownership_ledgers(old.clone())
            .expect("ledger G1");
        g1.persist_index(empty_commit()).expect("persist G1");
        g1.close().expect("close G1");

        let g2_path = root.join("g2.grafeo");
        fs::copy(&g1_path, &g2_path).expect("copy candidate");
        let mut g2 = GrafeoGraphStore::open_with_ownership(&g2_path, &binding).expect("open G2");
        let next = if kind == PersistWriteKind::OwnershipLedgerDelete {
            BTreeMap::new()
        } else {
            ledger("g2")
        };
        g2.replace_ownership_ledgers(next).expect("ledger G2");
        let error = g2
            .persist_index_with_fault(empty_commit(), PersistWriteFault { kind, nth: 1 })
            .expect_err("fault must reject G2");
        assert!(error.to_string().contains("GRAPH_COMMIT_UNAVAILABLE"));
        g2.close().expect("close failed G2");
        let reopened = GrafeoGraphStore::open_read_only_with_ownership(&g1_path, &binding)
            .expect("reopen active G1");
        assert_eq!(reopened.ownership_ledgers().expect("ledger"), &old);
        reopened.close().expect("close active G1");
        fs::remove_dir_all(root).expect("cleanup");
    }
}
