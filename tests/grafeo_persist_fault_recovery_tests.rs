#![cfg(all(feature = "cli-local", feature = "grafeo-store"))]

//! Real Grafeo writer fault hooks. These tests invoke the fault-enabled persist
//! entry against actual Grafeo stores; active-pointer G1/G2 reopen remains a separate oracle.

use metadata_checker::diff_refresh::{DiffRefreshCheckpoint, SourceCursor};
use metadata_checker::grafeo_generation::{PersistWriteFault, PersistWriteKind};
use metadata_checker::graph::FileState;
use metadata_checker::graph_grafeo::GrafeoGraphStore;
use metadata_checker::graph_store::{GraphWriteStore, IndexCommit, IndexStateStore};
use metadata_checker::ownership::{FileContributionLedger, ProjectBinding};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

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

fn state_commit(hash: &str) -> IndexCommit {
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

fn assert_injected(store: &mut GrafeoGraphStore, commit: IndexCommit, kind: PersistWriteKind) {
    let error = store
        .persist_index_with_fault(commit, PersistWriteFault { kind, nth: 1 })
        .expect_err("fault hook must stop the real writer");
    assert!(
        error.to_string().contains("GRAPH_COMMIT_UNAVAILABLE"),
        "unexpected fault error: {error}"
    );
}

#[test]
fn grafeo_persist_index_fault_hooks_cover_scanner_file_state_checkpoint_and_cleanup() {
    for kind in [
        PersistWriteKind::ScannerEntryUpsert,
        PersistWriteKind::ScannerEntryDelete,
        PersistWriteKind::FileStateUpsert,
        PersistWriteKind::CheckpointUpsert,
        PersistWriteKind::CheckpointDelete,
        PersistWriteKind::DirtyCleanup,
    ] {
        let mut store = GrafeoGraphStore::in_memory().expect("in-memory Grafeo");
        let commit = match kind {
            PersistWriteKind::ScannerEntryUpsert
            | PersistWriteKind::FileStateUpsert
            | PersistWriteKind::CheckpointUpsert => state_commit("g1"),
            PersistWriteKind::ScannerEntryDelete => {
                let mut commit = empty_commit();
                commit.scanner_deleted_paths = vec!["source.tbl".into()];
                commit
            }
            _ => empty_commit(),
        };
        assert_injected(&mut store, commit, kind);
    }

    let mut file_state_store = GrafeoGraphStore::in_memory().expect("in-memory Grafeo");
    file_state_store
        .persist_index(state_commit("g1"))
        .expect("baseline state");
    assert_injected(
        &mut file_state_store,
        empty_commit(),
        PersistWriteKind::FileStateDelete,
    );
}

fn owned_path(tag: &str) -> (PathBuf, ProjectBinding) {
    let root = std::env::temp_dir().join(format!(
        "metadata-checker-persist-fault-{tag}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create root");
    let path = root.join("graph.grafeo");
    let binding = ProjectBinding::new(format!("persist-fault-{tag}")).expect("binding");
    (path, binding)
}

#[test]
fn grafeo_persist_index_fault_hooks_cover_ownership_ledger_and_markers() {
    for kind in [
        PersistWriteKind::OwnershipLedgerUpsert,
        PersistWriteKind::OwnershipSchemaMarker,
        PersistWriteKind::OwnershipLedgerVersionMarker,
        PersistWriteKind::ProjectBindingSchemaMarker,
        PersistWriteKind::ProjectBindingMarker,
    ] {
        let (path, binding) = owned_path(&format!("{kind:?}"));
        let mut store = GrafeoGraphStore::open_with_ownership(&path, &binding)
            .expect("owned Grafeo");
        let mut ledgers = BTreeMap::new();
        ledgers.insert(
            "source.tbl".to_string(),
            FileContributionLedger::new("source.tbl", "g1"),
        );
        store
            .replace_ownership_ledgers(ledgers)
            .expect("ledger replacement");
        assert_injected(&mut store, empty_commit(), kind);
        store.close().expect("close owned Grafeo");
        let _ = std::fs::remove_dir_all(path.parent().expect("root"));
    }

    let (path, binding) = owned_path("ledger-delete");
    let mut store = GrafeoGraphStore::open_with_ownership(&path, &binding)
        .expect("owned Grafeo");
    let mut ledgers = BTreeMap::new();
    ledgers.insert(
        "source.tbl".to_string(),
        FileContributionLedger::new("source.tbl", "g1"),
    );
    store
        .replace_ownership_ledgers(ledgers)
        .expect("ledger replacement");
    store.persist_index(empty_commit()).expect("baseline ledger");
    store
        .replace_ownership_ledgers(BTreeMap::new())
        .expect("remove ledger");
    assert_injected(
        &mut store,
        empty_commit(),
        PersistWriteKind::OwnershipLedgerDelete,
    );
    store.close().expect("close owned Grafeo");
    let _ = std::fs::remove_dir_all(path.parent().expect("root"));
}
