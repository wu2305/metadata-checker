//! Real Grafeo candidate/reopen oracle tests.
//! These tests open actual .grafeo candidates and exercise the active pointer.
//! Manifest-only sidecar helpers are intentionally kept in grafeo_generation_fault_hooks.rs.

#![cfg(all(feature = "cli-local", feature = "grafeo-store"))]
use metadata_checker::diff_refresh::{DiffRefreshCheckpoint, SourceCursor};
use metadata_checker::grafeo_generation::{
    ActivePointer, PointerWriteFault, reopen_complete_grafeo_candidate, stage_grafeo_candidate,
};
use metadata_checker::graph::{FileState, Node, NodeType};
use metadata_checker::graph_grafeo::GrafeoGraphStore;
use metadata_checker::graph_store::{
    GraphReadStore, GraphWriteStore, IndexCommit, IndexStateStore,
};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
fn root() -> PathBuf {
    let p = std::env::temp_dir().join(format!(
        "m59-g1-g2-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(&p).unwrap();
    p
}
fn commit(h: &str) -> IndexCommit {
    let mut states = HashMap::new();
    states.insert(
        "source.tbl".into(),
        FileState {
            file_path: "source.tbl".into(),
            file_hash: h.into(),
            mtime: 1,
            size: 1,
            node_ids: vec![format!("page:{h}")],
        },
    );
    IndexCommit {
        file_states: states,
        dirty_nodes: vec![],
        deleted_nodes: vec![],
        checkpoint: Some(DiffRefreshCheckpoint {
            active: SourceCursor::new(1, vec![format!("event-{h}")]),
            deleted: SourceCursor::new(1, vec![format!("deleted-{h}")]),
        }),
        delta: None,
        scanner_entries: vec![("source.tbl".into(), format!("entry-{h}").into_bytes())],
        scanner_deleted_paths: vec![],
    }
}
fn graph(
    id: &str,
) -> impl FnOnce(&mut GrafeoGraphStore) -> metadata_checker::graph_store::GraphStoreResult<()> {
    let id = id.to_string();
    move |g| {
        g.upsert_node(Node {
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
fn grafeo_candidate_g1_to_g2_pointer_fault_preserves_g1() {
    let r = root();
    let p = ActivePointer::from_path(r.join("graph.active"));
    let g1 = stage_grafeo_candidate(
        &p,
        "generations/g00000000000000000001.grafeo",
        1,
        1,
        commit("g1"),
        Some("ledger:g1".into()),
        Some("diagnostics:g1".into()),
        None,
        graph("g1"),
    )
    .unwrap();
    let path = reopen_complete_grafeo_candidate(&p).unwrap();
    let s = GrafeoGraphStore::open_read_only(&path).unwrap();
    assert_eq!(s.load_file_states().unwrap()["source.tbl"].file_hash, "g1");
    assert!(s.iter_nodes().unwrap().next().is_some());
    s.close().unwrap();
    let e = stage_grafeo_candidate(
        &p,
        "generations/g00000000000000000002.grafeo",
        2,
        2,
        commit("g2"),
        Some("ledger:g2".into()),
        Some("diagnostics:g2".into()),
        Some(PointerWriteFault::AfterTempSyncBeforeRename),
        graph("g2"),
    )
    .unwrap_err();
    assert!(e.to_string().contains("injected pointer switch failure"));
    assert_eq!(p.read().unwrap().unwrap(), g1.pointer);
    assert_eq!(reopen_complete_grafeo_candidate(&p).unwrap(), path);
    let s = GrafeoGraphStore::open_read_only(&path).unwrap();
    assert_eq!(s.load_file_states().unwrap()["source.tbl"].file_hash, "g1");
    s.close().unwrap();
    fs::remove_dir_all(r).ok();
}

#[test]
fn grafeo_candidate_g1_to_g2_reopen_oracle() {
    let r = root();
    let p = ActivePointer::from_path(r.join("graph.active"));
    let g1 = stage_grafeo_candidate(
        &p,
        "generations/g00000000000000000001.grafeo",
        1,
        1,
        commit("g1"),
        Some("ledger:g1".into()),
        Some("diagnostics:g1".into()),
        None,
        graph("g1"),
    )
    .unwrap();
    assert_eq!(g1.pointer.generation, 1);
    assert_eq!(g1.pointer.commit_seq, 1);
    let g1_path = reopen_complete_grafeo_candidate(&p).unwrap();
    let s1 = GrafeoGraphStore::open_read_only(&g1_path).unwrap();
    assert_eq!(s1.load_file_states().unwrap()["source.tbl"].file_hash, "g1");
    assert!(s1.load_diff_refresh_checkpoint().unwrap().is_some());
    assert!(s1.iter_nodes().unwrap().next().is_some());
    s1.close().unwrap();
    let g2 = stage_grafeo_candidate(
        &p,
        "generations/g00000000000000000002.grafeo",
        2,
        2,
        commit("g2"),
        Some("ledger:g2".into()),
        Some("diagnostics:g2".into()),
        None,
        graph("g2"),
    )
    .unwrap();
    assert_eq!(g2.pointer.generation, 2);
    assert_eq!(g2.pointer.commit_seq, 2);
    assert_ne!(g1.pointer.manifest_digest, g2.pointer.manifest_digest);
    assert_eq!(p.read().unwrap().unwrap(), g2.pointer);
    let g2_path = reopen_complete_grafeo_candidate(&p).unwrap();
    let s2 = GrafeoGraphStore::open_read_only(&g2_path).unwrap();
    assert_eq!(s2.load_file_states().unwrap()["source.tbl"].file_hash, "g2");
    assert!(s2.load_diff_refresh_checkpoint().unwrap().is_some());
    assert!(s2.iter_nodes().unwrap().next().is_some());
    s2.close().unwrap();
    fs::remove_dir_all(r).ok();
}
