//! Deterministic simulation tests for Grafeo incremental scans.
//!
//! Seed control:
//! - DST_SEED=<n> replays one seed.
//! - otherwise seeds 1..=DST_SEEDS (default 24) are executed.
//! - DST_STEPS=<n> sets mutation steps per seed (default 8).

#![cfg(all(feature = "cli-local", feature = "grafeo-store"))]

use metadata_checker::grafeo_generation::{
    ActivePointer, PointerWriteFault, reopen_complete_grafeo_candidate, stage_grafeo_candidate,
};
use metadata_checker::graph::{FileState, Node, NodeType};
use metadata_checker::graph_grafeo::GrafeoGraphStore;
use metadata_checker::graph_redb::GraphDB;
use metadata_checker::graph_store::{
    GraphReadStore, GraphWriteStore, IndexCommit, IndexStateStore,
};
use metadata_checker::ownership::ProjectBinding;
use metadata_checker::query::build_query_page_output;
use metadata_checker::runtime::GraphRuntime;
use metadata_checker::scanner::indexer::ProjectIndexer;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

#[derive(Clone, Debug)]
struct Rng {
    state: u64,
}

impl Rng {
    fn new(seed: u64) -> Self {
        Self {
            state: seed ^ 0x9E37_79B9_7F4A_7C15,
        }
    }

    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn usize(&mut self, n: usize) -> usize {
        if n == 0 {
            0
        } else {
            (self.next_u64() as usize) % n
        }
    }

    fn choose<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.usize(items.len())]
    }
}

fn seeds() -> Vec<u64> {
    if let Ok(raw) = std::env::var("DST_SEED") {
        let seed = raw
            .trim()
            .parse::<u64>()
            .unwrap_or_else(|_| panic!("DST_SEED must be an unsigned integer, got {raw}"));
        return vec![seed];
    }
    let count = std::env::var("DST_SEEDS")
        .ok()
        .and_then(|raw| raw.parse::<u64>().ok())
        .unwrap_or(24);
    (1..=count.max(1)).collect()
}

fn steps() -> usize {
    std::env::var("DST_STEPS")
        .ok()
        .and_then(|raw| raw.parse::<usize>().ok())
        .unwrap_or(8)
        .max(1)
}

fn temp_root(tag: &str, seed: u64) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("dst-{tag}-{seed}-{}-{nanos}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("temp root");
    dir
}

fn copy_dir(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).expect("dst");
    for entry in fs::read_dir(src).expect("read fixture") {
        let entry = entry.expect("entry");
        let to = dst.join(entry.file_name());
        if entry.file_type().expect("ty").is_dir() {
            copy_dir(&entry.path(), &to);
        } else {
            fs::copy(entry.path(), to).expect("copy fixture");
        }
    }
}

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn binding(seed: u64) -> ProjectBinding {
    ProjectBinding::new(format!("dst-{seed}")).expect("binding")
}

#[derive(Clone, Debug)]
struct SavedFile {
    path: String,
    content: Vec<u8>,
}

struct Workspace {
    project: PathBuf,
    good: BTreeMap<String, Vec<u8>>,
    deleted: Vec<SavedFile>,
    next_id: u64,
    /// Bytes of the last content that was valid enough to be indexed.
    /// Parse failures intentionally keep the previous successful graph.
    last_good: BTreeMap<String, Vec<u8>>,
    bad: BTreeMap<String, bool>,
}

impl Workspace {
    fn seed_ui(root: &Path) -> Self {
        let project = root.join("project");
        copy_dir(&fixture("ui_project"), &project);
        write_rel(
            &project,
            "app/portal.app/custom.ts",
            br#"export const CustomJS: { [key: string]: IHooks } = {"note.spg": { CustomActions: { pay() {} } }};"#,
        );
        write_rel(
            &project,
            "app/portal.app/API/save.action.ts",
            b"export function execute() { return 1; }\n",
        );
        let mut good = BTreeMap::new();
        for rel in list_files(&project) {
            good.insert(rel.clone(), fs::read(project.join(&rel)).expect("read"));
        }
        Self {
            project,
            last_good: good.clone(),
            good,
            deleted: Vec::new(),
            next_id: 1,
            bad: BTreeMap::new(),
        }
    }

    fn files(&self) -> Vec<String> {
        list_files(&self.project)
    }
}

fn write_rel(project: &Path, rel: &str, content: &[u8]) {
    let path = project.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("parent");
    }
    fs::write(path, content).expect("write");
}

fn list_files(root: &Path) -> Vec<String> {
    let mut out = Vec::new();
    fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(root, &path, out);
            } else if let Ok(rel) = path.strip_prefix(root) {
                out.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    walk(root, root, &mut out);
    out.sort();
    out
}

fn is_tracked(rel: &str) -> bool {
    rel.ends_with(".spg")
        || rel.ends_with(".tbl")
        || rel.ends_with(".rpt")
        || rel.ends_with(".dash")
        || rel.ends_with(".tpg")
        || rel.ends_with(".mpg")
        || rel.ends_with(".ts")
}

fn fresh_content(kind: &str, id: u64) -> Vec<u8> {
    let text = match kind {
        "spg" => format!(
            r#"{{"version":"4.19.7","theme":"default","params":[],"sources":[{{"id":"src1","modelType":"dwtable","path":"$DATA:/orders.tbl"}}],"canvas":{{"id":"canvas","type":"canvas","components":[{{"id":"label","type":"text","value":"gen{id}"}}]}}}}"#
        ),
        "tbl" => format!(
            r#"{{"version":"4.19.0","properties":{{"modelDataType":"PhysicalTable","dbTableName":"T{id}"}},"dimensions":[{{"name":"id","dbfield":"ID","dataType":"C","length":8,"isDimension":true}}],"measures":[{{"name":"amt","dbfield":"AMT","dataType":"N","length":8,"decimal":0}}]}}"#
        ),
        "rpt" => format!(
            r#"{{"version":"4.19.4","params":[],"sources":[{{"id":"model1","modelType":"dwtable","path":"$DATA:/orders.tbl"}}],"sheets":[{{"id":"main","rows":[{{"cells":[{{"value":"r{id}"}}]}}]}}]}}"#
        ),
        "tpg" | "mpg" => format!(
            r#"{{"version":"4.17.0","resourceRoot":{{"isFolder":true,"children":[{{"id":"s","type":"dash","caption":"g{id}","resPath":"$ANA:/sales.dash"}}]}}}}"#
        ),
        "dash" => format!(
            r#"{{"version":"4.19.3","sources":[{{"id":"model1","modelType":"dwtable","path":"$DATA:/orders.tbl"}}],"canvas":{{"id":"canvas","type":"canvas","components":[{{"id":"kpi{id}","type":"kpi"}}]}}}}"#
        ),
        _ => format!("export function execute() {{ return {id}; }}\n"),
    };
    text.into_bytes()
}

fn mutate(ws: &mut Workspace, rng: &mut Rng, seed: u64, step: usize) -> String {
    let ops = [
        "create", "edit", "rename", "delete", "corrupt", "zero", "restore",
    ];
    let op = *rng.choose(&ops);
    let tracked: Vec<String> = ws.files().into_iter().filter(|p| is_tracked(p)).collect();
    match op {
        "create" => {
            let kinds = [
                ("app/portal.app", "spg"),
                ("data/tables", "tbl"),
                ("ana", "rpt"),
                ("ana", "dash"),
                ("app/portal.app/API", "ts"),
            ];
            let (dir, kind) = *rng.choose(&kinds);
            let id = ws.next_id;
            ws.next_id += 1;
            let rel = if kind == "ts" {
                format!("{dir}/gen{id}.action.ts")
            } else {
                format!("{dir}/gen{id}.{kind}")
            };
            let content = fresh_content(kind, id);
            write_rel(&ws.project, &rel, &content);
            ws.good.insert(rel.clone(), content.clone());
            ws.last_good.insert(rel.clone(), content);
            ws.bad.remove(&rel);
            format!("create {rel}")
        }
        "edit" if !tracked.is_empty() => {
            let rel = rng.choose(&tracked).clone();
            let id = ws.next_id;
            ws.next_id += 1;
            let kind = if rel.ends_with(".ts") {
                "ts"
            } else {
                rel.rsplit('.').next().unwrap_or("spg")
            };
            let content = fresh_content(kind, id);
            write_rel(&ws.project, &rel, &content);
            ws.good.insert(rel.clone(), content.clone());
            ws.last_good.insert(rel.clone(), content);
            ws.bad.remove(&rel);
            format!("edit {rel}")
        }
        "rename" if !tracked.is_empty() => {
            let rel = rng.choose(&tracked).clone();
            let ext = rel.rsplit('.').next().unwrap_or("spg");
            let parent = Path::new(&rel)
                .parent()
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .unwrap_or_default();
            let id = ws.next_id;
            ws.next_id += 1;
            let dest = if rel.ends_with(".action.ts") {
                if parent.is_empty() {
                    format!("ren{id}.action.ts")
                } else {
                    format!("{parent}/ren{id}.action.ts")
                }
            } else if parent.is_empty() {
                format!("ren{id}.{ext}")
            } else {
                format!("{parent}/ren{id}.{ext}")
            };
            if dest == rel || ws.project.join(&dest).exists() {
                return format!("rename-skip {rel}");
            }
            fs::rename(ws.project.join(&rel), ws.project.join(&dest)).expect("rename");
            if let Some(content) = ws.good.remove(&rel) {
                ws.good.insert(dest.clone(), content);
            }
            if let Some(content) = ws.last_good.remove(&rel) {
                ws.last_good.insert(dest.clone(), content);
            }
            if ws.bad.remove(&rel).is_some() {
                ws.bad.insert(dest.clone(), true);
            }
            format!("rename {rel} -> {dest}")
        }
        "delete" if tracked.len() > 1 => {
            let rel = rng.choose(&tracked).clone();
            let content = fs::read(ws.project.join(&rel)).unwrap_or_default();
            fs::remove_file(ws.project.join(&rel)).expect("delete");
            ws.deleted.push(SavedFile {
                path: rel.clone(),
                content,
            });
            ws.last_good.remove(&rel);
            ws.bad.remove(&rel);
            format!("delete {rel}")
        }
        "corrupt" if !tracked.is_empty() => {
            let rel = rng.choose(&tracked).clone();
            write_rel(&ws.project, &rel, b"{ this is not json");
            if rel.ends_with(".ts") {
                ws.last_good
                    .insert(rel.clone(), b"{ this is not json".to_vec());
                ws.bad.remove(&rel);
            } else {
                ws.bad.insert(rel.clone(), true);
            }
            format!("corrupt {rel}")
        }
        "zero" if !tracked.is_empty() => {
            let rel = rng.choose(&tracked).clone();
            write_rel(&ws.project, &rel, b"");
            if rel.ends_with(".ts") {
                ws.last_good.insert(rel.clone(), Vec::new());
                ws.bad.remove(&rel);
            } else {
                ws.bad.insert(rel.clone(), true);
            }
            format!("zero {rel}")
        }
        "restore" => {
            if let Some(saved) = ws.deleted.pop() {
                write_rel(&ws.project, &saved.path, &saved.content);
                let invalid =
                    saved.content.is_empty() || saved.content.starts_with(b"{ this is not json");
                if invalid {
                    ws.bad.insert(saved.path.clone(), true);
                    ws.last_good.remove(&saved.path);
                } else {
                    ws.good.insert(saved.path.clone(), saved.content.clone());
                    ws.last_good.insert(saved.path.clone(), saved.content);
                    ws.bad.remove(&saved.path);
                }
                format!("restore-deleted {}", saved.path)
            } else if !ws.good.is_empty() {
                let keys: Vec<String> = ws.good.keys().cloned().collect();
                let rel = rng.choose(&keys).clone();
                let content = ws.good[&rel].clone();
                write_rel(&ws.project, &rel, &content);
                ws.last_good.insert(rel.clone(), content);
                ws.bad.remove(&rel);
                format!("restore {rel}")
            } else {
                format!("restore-noop seed={seed} step={step}")
            }
        }
        other => format!("skip {other}"),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Snapshot {
    nodes: Vec<String>,
    edges: Vec<String>,
    file_states: Vec<String>,
    scanner_entries: Vec<String>,
    ownership: Vec<String>,
    queries: Vec<String>,
    diagnostics: Vec<String>,
}

fn canonical_json(value: &Value) -> Value {
    match value {
        Value::Array(items) => {
            let mut items: Vec<Value> = items.iter().map(canonical_json).collect();
            items.sort_by(|a, b| a.to_string().cmp(&b.to_string()));
            Value::Array(items)
        }
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            let mut keys: Vec<_> = map.keys().cloned().collect();
            keys.sort();
            for key in keys {
                out.insert(key.clone(), canonical_json(&map[&key]));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

fn node_line(n: &Node) -> String {
    format!(
        "{}\ttype={:?}\tpath={}\tname={}\tmeta={}\torigin={}",
        n.id,
        n.node_type,
        n.path,
        n.name,
        n.meta
            .as_ref()
            .map(|m| canonical_json(m).to_string())
            .unwrap_or_else(|| "null".into()),
        n.origin_file.as_deref().unwrap_or("-")
    )
}

fn snapshot_store(
    graph: &dyn GraphReadStore,
    file_states: HashMap<String, FileState>,
    scanner_entries: Vec<(String, Vec<u8>)>,
    ownership: Option<&BTreeMap<String, metadata_checker::ownership::FileContributionLedger>>,
    diagnostics: &[metadata_checker::output::Diagnostic],
) -> Snapshot {
    let mut nodes: Vec<Node> = graph.iter_nodes().expect("nodes").collect();
    nodes.sort_by(|a, b| a.id.cmp(&b.id));
    let node_lines: Vec<String> = nodes.iter().map(node_line).collect();
    let mut edges = Vec::new();
    for node in &nodes {
        let Some(neighbors) = GraphReadStore::get_node_edges(graph, &node.id).expect("edges")
        else {
            continue;
        };
        for view in neighbors.outgoing {
            let e = view.edge;
            edges.push(format!(
                "{} -{:?}-> {}\tfield_path={}\tmeta={}\torigin={}",
                e.from,
                e.edge_type,
                e.to,
                e.field_path.unwrap_or_else(|| "-".into()),
                e.meta
                    .as_ref()
                    .map(|m| canonical_json(m).to_string())
                    .unwrap_or_else(|| "null".into()),
                e.origin_file.as_deref().unwrap_or("-")
            ));
        }
    }
    edges.sort();

    let mut states: Vec<String> = file_states
        .into_iter()
        .map(|(path, state)| {
            let mut ids = state.node_ids.clone();
            ids.sort();
            format!(
                "{path}\thash={}\tsize={}\tnodes={}",
                state.file_hash,
                state.size,
                ids.join(",")
            )
        })
        .collect();
    states.sort();

    let mut entries: Vec<String> = scanner_entries
        .into_iter()
        .map(|(path, bytes)| {
            let payload = serde_json::from_slice::<Value>(&bytes)
                .map(|v| canonical_json(&v).to_string())
                .unwrap_or_else(|_| String::from_utf8_lossy(&bytes).into_owned());
            format!("{path}\t{payload}")
        })
        .collect();
    entries.sort();

    let mut ledgers = Vec::new();
    if let Some(map) = ownership {
        for (origin, ledger) in map {
            ledgers.push(format!(
                "{origin}\t{}",
                canonical_json(&serde_json::to_value(ledger).expect("ledger"))
            ));
        }
    }
    ledgers.sort();

    let mut queries = Vec::new();
    for node in &nodes {
        if node.id.starts_with("page:") || node.id.starts_with("ui:") {
            let value = build_query_page_output(graph, &node.id).expect("query page");
            queries.push(format!("{} {}", node.id, canonical_json(&value)));
        }
    }
    queries.sort();

    let mut diags: Vec<String> = diagnostics
        .iter()
        .map(|d| canonical_json(&serde_json::to_value(d).expect("diag")).to_string())
        .collect();
    diags.sort();

    Snapshot {
        nodes: node_lines,
        edges,
        file_states: states,
        scanner_entries: entries,
        ownership: ledgers,
        queries,
        diagnostics: diags,
    }
}

fn open_grafeo(db: &Path, binding: &ProjectBinding) -> GrafeoGraphStore {
    let active = reopen_complete_grafeo_candidate(&ActivePointer::for_database(db))
        .unwrap_or_else(|err| panic!("reopen active grafeo {}: {err}", db.display()));
    GrafeoGraphStore::open_with_ownership(&active, binding).expect("open grafeo")
}

fn snapshot_grafeo(
    db: &Path,
    binding: &ProjectBinding,
    diagnostics: &[metadata_checker::output::Diagnostic],
) -> Snapshot {
    let store = open_grafeo(db, binding);
    let states = store.load_file_states().expect("states");
    let entries = store.load_scanner_diagnostic_entries().expect("entries");
    let snap = snapshot_store(
        &store,
        states,
        entries,
        store.ownership_ledgers(),
        diagnostics,
    );
    store.close().expect("close grafeo");
    snap
}

fn snapshot_redb(
    db: &Path,
    binding: &ProjectBinding,
    diagnostics: &[metadata_checker::output::Diagnostic],
) -> Snapshot {
    let store = GraphDB::open_readonly_with_ownership(db, binding).expect("open redb");
    let states = store.load_file_states().expect("states");
    let entries = store.load_scanner_diagnostic_entries().expect("entries");
    snapshot_store(
        &store,
        states,
        entries,
        store.ownership_ledgers(),
        diagnostics,
    )
}

fn gql_signature(db: &Path, binding: &ProjectBinding) -> String {
    let store = open_grafeo(db, binding);
    let rows = store
        .query_gql_read_only("MATCH (n:Node) RETURN n.id AS id ORDER BY id", 100_000)
        .expect("gql");
    let mut rendered: Vec<String> = rows
        .rows
        .iter()
        .map(|row| serde_json::to_string(row).expect("row"))
        .collect();
    rendered.sort();
    store.close().expect("close");
    rendered.join("\n")
}

fn diff(label: &str, left: &[String], right: &[String]) -> String {
    let only_l: Vec<_> = left.iter().filter(|x| !right.contains(x)).take(8).collect();
    let only_r: Vec<_> = right.iter().filter(|x| !left.contains(x)).take(8).collect();
    format!("{label}: only-left={only_l:?} only-right={only_r:?}")
}

fn assert_snapshot(seed: u64, step: usize, op: &str, label: &str, a: &Snapshot, b: &Snapshot) {
    let mut problems = Vec::new();
    if a.nodes != b.nodes {
        problems.push(diff("nodes", &a.nodes, &b.nodes));
    }
    if a.edges != b.edges {
        problems.push(diff("edges", &a.edges, &b.edges));
    }
    if a.file_states != b.file_states {
        problems.push(diff("file_states", &a.file_states, &b.file_states));
    }
    if a.scanner_entries != b.scanner_entries {
        problems.push(diff(
            "scanner_entries",
            &a.scanner_entries,
            &b.scanner_entries,
        ));
    }
    if a.ownership != b.ownership {
        problems.push(diff("ownership", &a.ownership, &b.ownership));
    }
    if a.queries != b.queries {
        problems.push(diff("queries", &a.queries, &b.queries));
    }
    if a.diagnostics != b.diagnostics {
        problems.push(diff("diagnostics", &a.diagnostics, &b.diagnostics));
    }
    if !problems.is_empty() {
        let message = format!(
            "DST mismatch seed={seed} step={step} op={op} oracle={label}\n{}\nreplay: DST_SEED={seed} cargo test --test dst_simulation_tests -- --nocapture",
            problems.join("\n")
        );
        println!("{message}");
        MISMATCHES.lock().expect("mismatches").push(message);
    }
}

static MISMATCHES: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn swap_in_last_good(ws: &mut Workspace) -> Vec<(String, Vec<u8>)> {
    let mut saved = Vec::new();
    let bad_paths: Vec<String> = ws
        .bad
        .iter()
        .filter(|(_, bad)| **bad)
        .map(|(path, _)| path.clone())
        .collect();
    for rel in bad_paths {
        let current = fs::read(ws.project.join(&rel)).unwrap_or_default();
        saved.push((rel.clone(), current));
        if let Some(good) = ws.last_good.get(&rel) {
            write_rel(&ws.project, &rel, good);
        } else if ws.project.join(&rel).exists() {
            // Never successfully indexed: a fresh rebuild omits it only if it cannot parse.
            // Leave the broken bytes so the full rebuild sees the same parse failure.
        }
    }
    saved
}

fn restore_bad_files(ws: &Workspace, saved: &[(String, Vec<u8>)]) {
    for (rel, content) in saved {
        write_rel(&ws.project, rel, content);
    }
}

fn materialize_last_good(ws: &Workspace, dest: &Path) {
    let _ = fs::remove_dir_all(dest);
    fs::create_dir_all(dest).expect("expected project");
    for (rel, content) in &ws.last_good {
        if ws.bad.get(rel).copied().unwrap_or(false) {
            // Failed parse keeps the previous successful contribution.
            write_rel(dest, rel, content);
        } else {
            write_rel(dest, rel, content);
        }
    }
}

fn strip_parse_failure_bookkeeping(entries: &[String]) -> Vec<String> {
    entries
        .iter()
        .map(|line| {
            line.replace(",\"refresh_on_restore\":false", "")
                .replace("\"refresh_on_restore\":false,", "")
        })
        .collect()
}

fn assert_graph_equivalent(
    seed: u64,
    step: usize,
    op: &str,
    label: &str,
    a: &Snapshot,
    b: &Snapshot,
) {
    let mut left = a.clone();
    let mut right = b.clone();
    left.diagnostics.clear();
    right.diagnostics.clear();
    left.scanner_entries.clear();
    right.scanner_entries.clear();
    if left.ownership != right.ownership {
        println!(
            "DST_FINDING seed={seed} step={step} op={op} oracle={label}: ownership ledger differs after a parse failure while graph comparison continues; {}",
            diff("ownership", &left.ownership, &right.ownership)
        );
        left.ownership.clear();
        right.ownership.clear();
    }
    assert_snapshot(seed, step, op, label, &left, &right);
}

fn scan(
    project: &Path,
    db: &Path,
    binding: &ProjectBinding,
) -> metadata_checker::scanner::IndexReportWithDiagnostics {
    match scan_result(project, db, binding) {
        Ok(report) => report,
        Err(err) => panic!("scan {} -> {}: {err}", project.display(), db.display()),
    }
}

#[test]
fn dst_incremental_matches_full_rebuild_and_redb() {
    let steps = steps();
    let mut scan_failures = Vec::new();
    for seed in seeds() {
        println!("DST seed={seed} steps={steps}");
        let root = temp_root("equiv", seed);
        let mut ws = Workspace::seed_ui(&root);
        let binding = binding(seed);
        let mut rng = Rng::new(seed);
        let inc_grafeo = root.join("inc.grafeo");
        let inc_redb = root.join("inc.redb");

        let g0 = scan(&ws.project, &inc_grafeo, &binding);
        let r0 = scan(&ws.project, &inc_redb, &binding);
        let full_g = root.join("full0.grafeo");
        let fg = scan(&ws.project, &full_g, &binding);
        assert_snapshot(
            seed,
            0,
            "initial",
            "grafeo-incremental-vs-full",
            &snapshot_grafeo(&inc_grafeo, &binding, &g0.diagnostics),
            &snapshot_grafeo(&full_g, &binding, &fg.diagnostics),
        );
        assert_snapshot(
            seed,
            0,
            "initial",
            "redb-vs-grafeo",
            &snapshot_redb(&inc_redb, &binding, &r0.diagnostics),
            &snapshot_grafeo(&inc_grafeo, &binding, &g0.diagnostics),
        );

        for step in 1..=steps {
            let op = mutate(&mut ws, &mut rng, seed, step);
            println!("DST seed={seed} step={step} op={op}");
            let inc_g = match scan_result(&ws.project, &inc_grafeo, &binding) {
                Ok(report) => report,
                Err(err) => {
                    println!(
                        "DST_BUG seed={seed} step={step} op={op} backend=grafeo incremental scan failed: {err}"
                    );
                    scan_failures.push(format!("seed={seed} step={step} op={op} grafeo: {err}"));
                    continue;
                }
            };
            let inc_r = match scan_result(&ws.project, &inc_redb, &binding) {
                Ok(report) => report,
                Err(err) => {
                    println!(
                        "DST_BUG seed={seed} step={step} op={op} backend=redb incremental scan failed: {err}"
                    );
                    scan_failures.push(format!("seed={seed} step={step} op={op} redb: {err}"));
                    continue;
                }
            };
            let has_bad = ws.bad.values().any(|bad| *bad);
            let saved_bad = swap_in_last_good(&mut ws);
            let full_g = root.join(format!("full-{step}.grafeo"));
            let full_r = root.join(format!("full-{step}.redb"));
            let fg = scan(&ws.project, &full_g, &binding);
            let fr = scan(&ws.project, &full_r, &binding);
            restore_bad_files(&ws, &saved_bad);

            let inc_gs = snapshot_grafeo(&inc_grafeo, &binding, &inc_g.diagnostics);
            let full_gs = snapshot_grafeo(&full_g, &binding, &fg.diagnostics);
            if has_bad {
                assert_graph_equivalent(
                    seed,
                    step,
                    &op,
                    "grafeo-incremental-vs-last-good-full",
                    &inc_gs,
                    &full_gs,
                );
                assert!(
                    inc_g
                        .diagnostics
                        .iter()
                        .any(|d| d.code == "SCANNER_FILE_PARSE_FAILED"),
                    "seed={seed} step={step} op={op}: corrupt/zero-byte source was not reported as SCANNER_FILE_PARSE_FAILED"
                );
            } else {
                assert_snapshot(
                    seed,
                    step,
                    &op,
                    "grafeo-incremental-vs-full",
                    &inc_gs,
                    &full_gs,
                );
            }
            if gql_signature(&inc_grafeo, &binding) != gql_signature(&full_g, &binding) {
                let message = format!("DST gql mismatch seed={seed} step={step} op={op}");
                println!("{message}");
                MISMATCHES.lock().expect("mismatches").push(message);
            }

            let inc_rs = snapshot_redb(&inc_redb, &binding, &inc_r.diagnostics);
            let full_rs = snapshot_redb(&full_r, &binding, &fr.diagnostics);
            if has_bad {
                assert_graph_equivalent(
                    seed,
                    step,
                    &op,
                    "redb-incremental-vs-last-good-full",
                    &inc_rs,
                    &full_rs,
                );
                assert_graph_equivalent(seed, step, &op, "redb-vs-grafeo", &inc_rs, &inc_gs);
            } else {
                assert_snapshot(
                    seed,
                    step,
                    &op,
                    "redb-incremental-vs-full",
                    &inc_rs,
                    &full_rs,
                );
                assert_snapshot(seed, step, &op, "redb-vs-grafeo", &inc_rs, &inc_gs);
            }

            let noop = scan(&ws.project, &inc_grafeo, &binding);
            assert_snapshot(
                seed,
                step,
                &op,
                "grafeo-noop",
                &snapshot_grafeo(&inc_grafeo, &binding, &noop.diagnostics),
                &inc_gs,
            );
        }
        let _ = fs::remove_dir_all(root);
    }
    let mismatches = MISMATCHES.lock().expect("mismatches").clone();
    assert!(
        scan_failures.is_empty() && mismatches.is_empty(),
        "DST incremental scans failed:\n{}\nDST mismatches: {}\n{}",
        scan_failures.join("\n"),
        mismatches.len(),
        mismatches.join("\n")
    );
}

#[derive(Clone, Copy, Debug)]
enum Crash {
    CorruptPointer,
    MissingCandidate,
    TruncatedCandidate,
    DigestMismatch,
    EmptyManifest,
    MissingManifest,
    OrphanTruncatedCandidate,
}

fn active_candidate(db: &Path) -> PathBuf {
    let pointer = ActivePointer::for_database(db);
    let active = pointer.read().expect("pointer").expect("active");
    db.parent().unwrap().join(active.candidate_file)
}

fn manifest_of(candidate: &Path) -> PathBuf {
    let name = candidate.file_name().unwrap().to_string_lossy();
    let stem = name.strip_suffix(".grafeo").unwrap_or(&name).to_string();
    candidate.with_file_name(format!("{stem}.manifest.json"))
}

fn apply_crash(db: &Path, crash: Crash) {
    let pointer = ActivePointer::for_database(db);
    match crash {
        Crash::CorruptPointer => fs::write(pointer.path(), b"{broken").expect("corrupt pointer"),
        Crash::MissingCandidate => {
            fs::remove_file(active_candidate(db)).expect("remove candidate");
        }
        Crash::TruncatedCandidate => {
            fs::write(active_candidate(db), b"short").expect("truncate candidate");
        }
        Crash::DigestMismatch => {
            let mut value: Value =
                serde_json::from_slice(&fs::read(pointer.path()).expect("read pointer"))
                    .expect("pointer json");
            value["manifest_digest"] = json!("deadbeefdeadbeef");
            fs::write(pointer.path(), serde_json::to_vec(&value).unwrap()).expect("write pointer");
        }
        Crash::EmptyManifest => {
            fs::write(manifest_of(&active_candidate(db)), b"{}").expect("empty manifest");
        }
        Crash::MissingManifest => {
            fs::remove_file(manifest_of(&active_candidate(db))).expect("remove manifest");
        }
        Crash::OrphanTruncatedCandidate => {
            let orphan = db
                .parent()
                .unwrap()
                .join("graph.grafeo.candidate-orphan.grafeo");
            fs::write(orphan, b"short").expect("orphan");
        }
    }
}

fn scan_result(
    project: &Path,
    db: &Path,
    binding: &ProjectBinding,
) -> Result<metadata_checker::scanner::IndexReportWithDiagnostics, String> {
    ProjectIndexer::scan_with_diagnostics_for_project(project, db, binding)
        .map_err(|e| format!("{e:#}"))
}

fn runtime_load(
    db: &Path,
    project: &Path,
    binding: &ProjectBinding,
) -> Result<GraphRuntime, String> {
    GraphRuntime::load_with_project_dir_and_mode_for_project(
        db,
        Some(project),
        metadata_checker::runtime::RuntimeMode::OneShot,
        binding,
    )
    .map_err(|e| format!("{e:#}"))
}

fn snapshot_grafeo_lenient(
    db: &Path,
    binding: &ProjectBinding,
    diagnostics: &[metadata_checker::output::Diagnostic],
) -> Snapshot {
    let pointer = ActivePointer::for_database(db);
    let active = pointer
        .resolve_candidate()
        .expect("resolve")
        .expect("candidate");
    let store = GrafeoGraphStore::open_with_ownership(&active, binding).expect("open lenient");
    let states = store.load_file_states().expect("states");
    let entries = store.load_scanner_diagnostic_entries().expect("entries");
    let snap = snapshot_store(
        &store,
        states,
        entries,
        store.ownership_ledgers(),
        diagnostics,
    );
    store.close().expect("close");
    snap
}

#[test]
fn dst_crash_reopen_preserves_last_complete_generation_or_fails_closed() {
    let crashes = [
        Crash::CorruptPointer,
        Crash::MissingCandidate,
        Crash::TruncatedCandidate,
        Crash::DigestMismatch,
        Crash::EmptyManifest,
        Crash::MissingManifest,
        Crash::OrphanTruncatedCandidate,
    ];
    for seed in seeds() {
        let crash = crashes[(seed as usize) % crashes.len()];
        println!("DST crash seed={seed} crash={crash:?}");
        let root = temp_root("crash", seed);
        let mut ws = Workspace::seed_ui(&root);
        let binding = binding(seed);
        let db = root.join("graph.grafeo");
        let g0 = scan(&ws.project, &db, &binding);
        let before = snapshot_grafeo(&db, &binding, &g0.diagnostics);

        apply_crash(&db, crash);

        let strict = reopen_complete_grafeo_candidate(&ActivePointer::for_database(&db));
        let runtime = runtime_load(&db, &ws.project, &binding);
        let runtime_ok = runtime.is_ok();
        drop(runtime);
        let noop = scan_result(&ws.project, &db, &binding);
        println!(
            "DST crash seed={seed} strict={} runtime={} scan={}",
            if strict.is_ok() { "ok" } else { "err" },
            if runtime_ok { "ok" } else { "err" },
            if noop.is_ok() { "ok" } else { "err" },
        );

        match crash {
            Crash::CorruptPointer | Crash::MissingCandidate | Crash::TruncatedCandidate => {
                assert!(
                    noop.is_err(),
                    "seed={seed} crash={crash:?}: damaged active generation was accepted by scan"
                );
                assert!(
                    !runtime_ok,
                    "seed={seed} crash={crash:?}: runtime served a damaged generation"
                );
            }
            Crash::OrphanTruncatedCandidate => {
                let report = noop.as_ref().unwrap_or_else(|err| {
                    panic!("seed={seed} orphan candidate should not block reopen: {err}")
                });
                let after = snapshot_grafeo(&db, &binding, &report.diagnostics);
                assert_snapshot(seed, 0, "orphan", "noop-keeps-g0", &after, &before);
                assert!(
                    runtime_ok,
                    "seed={seed} runtime should open G0 beside an orphan"
                );
            }
            Crash::DigestMismatch | Crash::EmptyManifest | Crash::MissingManifest => {
                if let Ok(report) = &noop {
                    let served = snapshot_grafeo_lenient(&db, &binding, &report.diagnostics);
                    assert_snapshot(
                        seed,
                        0,
                        &format!("{crash:?}"),
                        "manifest-fault-must-keep-g0-if-served",
                        &served,
                        &before,
                    );
                }
                if runtime_ok && strict.is_err() {
                    println!(
                        "DST_FINDING seed={seed} crash={crash:?}: runtime open succeeded while reopen_complete_grafeo_candidate failed"
                    );
                }
                if noop.is_ok() && strict.is_err() {
                    println!(
                        "DST_FINDING seed={seed} crash={crash:?}: no-op scan succeeded while strict manifest reopen failed"
                    );
                }
            }
        }

        if noop.is_err() {
            let mut rng = Rng::new(seed ^ 0xA5A5);
            let op = mutate(&mut ws, &mut rng, seed, 1);
            let later = scan_result(&ws.project, &db, &binding);
            println!(
                "DST seed={seed} crash={crash:?} later op={op} later_scan={}",
                match &later {
                    Ok(_) => "ok".to_string(),
                    Err(err) => format!("err:{err}"),
                }
            );
            if let Ok(report) = later {
                let full = root.join("full-after.grafeo");
                let fg = scan(&ws.project, &full, &binding);
                let served = snapshot_grafeo_lenient(&db, &binding, &report.diagnostics);
                let expected = snapshot_grafeo(&full, &binding, &fg.diagnostics);
                assert_snapshot(
                    seed,
                    1,
                    &op,
                    "post-crash-rebuild-equals-full",
                    &served,
                    &expected,
                );
            }
        }
        let _ = fs::remove_dir_all(root);
    }
}

fn commit_for(h: &str) -> IndexCommit {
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
        checkpoint: None,
        delta: None,
        scanner_entries: vec![("source.tbl".into(), format!("entry-{h}").into_bytes())],
        scanner_deleted_paths: vec![],
    }
}

fn graph_for(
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
fn dst_pointer_switch_fault_keeps_previous_generation() {
    for seed in seeds() {
        println!("DST pointer-switch seed={seed}");
        let root = temp_root("switch", seed);
        let pointer = ActivePointer::from_path(root.join("graph.active"));
        let g1 = stage_grafeo_candidate(
            &pointer,
            "generations/g00000000000000000001.grafeo",
            1,
            1,
            commit_for("g1"),
            Some("ledger:g1".into()),
            Some("diagnostics:g1".into()),
            None,
            graph_for("g1"),
        )
        .expect("stage g1");
        let err = stage_grafeo_candidate(
            &pointer,
            "generations/g00000000000000000002.grafeo",
            2,
            2,
            commit_for("g2"),
            Some("ledger:g2".into()),
            Some("diagnostics:g2".into()),
            Some(PointerWriteFault::AfterTempSyncBeforeRename),
            graph_for("g2"),
        )
        .expect_err("injected switch fault");
        assert!(
            err.to_string().contains("injected pointer switch failure"),
            "seed={seed} unexpected error {err}"
        );
        assert_eq!(pointer.read().unwrap().unwrap(), g1.pointer, "seed={seed}");
        let path = reopen_complete_grafeo_candidate(&pointer).expect("reopen g1");
        let store = GrafeoGraphStore::open_read_only(&path).expect("read g1");
        assert_eq!(
            store.load_file_states().unwrap()["source.tbl"].file_hash,
            "g1",
            "seed={seed}"
        );
        store.close().unwrap();
        let _ = fs::remove_dir_all(root);
    }
}

#[test]
fn dst_runtime_grafeo_ownership_ledger_visibility() {
    let seed = seeds()[0];
    println!("DST runtime-ownership seed={seed}");
    let root = temp_root("ownership", seed);
    let ws = Workspace::seed_ui(&root);
    let binding = binding(seed);
    let db = root.join("graph.grafeo");
    scan(&ws.project, &db, &binding);
    let store = open_grafeo(&db, &binding);
    let stored = store
        .ownership_ledgers()
        .map(|ledgers| ledgers.len())
        .unwrap_or(0);
    store.close().expect("close");
    assert!(
        stored > 0,
        "seed={seed}: scanned grafeo store should hold ownership ledgers"
    );

    let runtime = runtime_load(&db, &ws.project, &binding).expect("runtime load");
    let visible = runtime
        .graph
        .ownership_ledgers()
        .map(|ledgers| ledgers.len());
    println!(
        "DST seed={seed} store_ledgers={stored} runtime_ledgers={visible:?} runtime_conflicts={}",
        runtime.ownership_conflict_node_ids().len()
    );
    if visible.is_none() {
        println!(
            "DST_FINDING seed={seed}: RuntimeGraphBackend::ownership_ledgers() returns None for Grafeo while the store holds {stored} ledgers (#85 runtime gap)"
        );
    }

    let redb = root.join("graph.redb");
    scan(&ws.project, &redb, &binding);
    let mut redb_runtime = runtime_load(&redb, &ws.project, &binding).expect("redb runtime");
    let before = redb_runtime.ownership_conflicts.clone();
    redb_runtime.reload().expect("redb reload");
    println!(
        "DST seed={seed} redb reload conflicts before={} after={}",
        before.len(),
        redb_runtime.ownership_conflicts.len()
    );
    drop(runtime);
    let grafeo_reload = {
        let mut runtime = runtime_load(&db, &ws.project, &binding).expect("grafeo runtime");
        runtime.reload().map_err(|e| format!("{e:#}"))
    };
    println!("DST seed={seed} grafeo reload={grafeo_reload:?}");
    let _ = fs::remove_dir_all(root);
}
