#![cfg(all(feature = "cli-local", feature = "grafeo-store"))]

//! Active-pointer rollback oracle for real candidate side-state writes.
//! Ownership ledger writer faults are covered separately; this file exercises
//! candidate copy, real Grafeo reopen, and the active G1 preservation invariant.

use metadata_checker::diff_refresh::{DiffRefreshCheckpoint, SourceCursor};
use metadata_checker::grafeo_generation::{
    ActivePointer, reopen_complete_grafeo_candidate, stage_grafeo_candidate,
};
use metadata_checker::graph::{FileState, Node, NodeType};
use metadata_checker::graph_grafeo::{GrafeoGraphStore, PersistWriteFault, PersistWriteKind};
use metadata_checker::graph_store::{
    GraphReadStore, GraphWriteStore, IndexCommit, IndexStateStore,
};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;

fn root(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "metadata-checker-candidate-fault-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos()
    ));
    fs::create_dir_all(&root).expect("root");
    root
}

fn commit(hash: &str) -> IndexCommit {
    let mut file_states = HashMap::new();
    file_states.insert(
        "source.tbl".into(),
        FileState {
            file_path: "source.tbl".into(),
            file_hash: hash.into(),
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
        scanner_entries: vec![("source.tbl".into(), format!("entry-{hash}").into_bytes())],
        scanner_deleted_paths: Vec::new(),
    }
}

fn graph(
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
            origin_file: Some("source.tbl".into()),
        })
    }
}

#[test]
fn grafeo_candidate_writer_fault_preserves_active_g1_after_reopen() {
    for kind in [
        PersistWriteKind::ScannerEntryUpsert,
        PersistWriteKind::FileStateUpsert,
        PersistWriteKind::CheckpointUpsert,
        PersistWriteKind::DirtyCleanup,
    ] {
        let root = root(&format!("{kind:?}"));
        let pointer = ActivePointer::from_path(root.join("graph.active"));
        let g1 = stage_grafeo_candidate(
            &pointer,
            "generations/g00000000000000000001.grafeo",
            1,
            1,
            commit("g1"),
            Some("ledger:g1".into()),
            Some("diagnostics:g1".into()),
            None,
            graph("g1"),
        )
        .expect("stage G1");
        let g1_path = reopen_complete_grafeo_candidate(&pointer).expect("reopen G1");
        let g2_path = root.join("generations/g00000000000000000002.grafeo");
        fs::create_dir_all(g2_path.parent().expect("generations")).expect("generations");
        fs::copy(&g1_path, &g2_path).expect("copy G1 to candidate G2");
        let mut candidate = GrafeoGraphStore::open(&g2_path).expect("open G2 candidate");
        let error = candidate
            .persist_index_with_fault(commit("g2"), PersistWriteFault { kind, nth: 1 })
            .expect_err("injected candidate writer fault");
        assert!(error.to_string().contains("GRAPH_COMMIT_UNAVAILABLE"));
        candidate.close().expect("close failed G2");

        assert_eq!(
            pointer.read().expect("pointer read").expect("G1"),
            g1.pointer
        );
        let active = reopen_complete_grafeo_candidate(&pointer).expect("reopen active G1");
        assert_eq!(active, g1_path);
        let reopened = GrafeoGraphStore::open_read_only(&active).expect("read G1");
        assert_eq!(
            reopened.load_file_states().expect("states")["source.tbl"].file_hash,
            "g1"
        );
        assert!(reopened.iter_nodes().expect("nodes").next().is_some());
        reopened.close().expect("close G1");
        fs::remove_dir_all(root).expect("cleanup");
    }
}
