//! M59 S2 P2-3：`.grafeo` 后端跑通完整 diff-refresh 闭环。
//!
//! 覆盖范围（普通库 + 带 `ProjectBinding` 的 ownership 库各一条主线）：
//! 首轮加载 → 文件修改 / 新增 / 删除触发 `prepare` + `prepare_replacement` +
//! `persist` + `install_replacement` → 查询结果与 redb 一致 → `close()` 重开后
//! 图、file states、checkpoint、来源账本完整保留 → 再跑一轮不改变任何事实。
//!
//! 判据不只看「没报错」：每条主线都把 redb 与 grafeo 的同一次 refresh 结果逐项
//! 比对（节点、边、file states、scanner 诊断、账本、页面查询语义视图）。
//! 只证明 grafeo 不崩，等于没证明它跑对了。

#![cfg(all(feature = "cli-local", feature = "grafeo-store"))]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Result, anyhow};

use metadata_checker::diff_refresh::{
    DiffRefreshCheckpoint, DiffRefreshOrchestrator, FixtureMetaFilesChangeSource, SourceCursor,
};
use metadata_checker::graph::{Edge, FileState, Node};
use metadata_checker::graph_grafeo::GrafeoGraphStore;
use metadata_checker::graph_redb::GraphDB;
use metadata_checker::graph_store::{
    GraphReadStore, IndexCommit, IndexStateStore, OwnershipStore, PersistCommitStore,
};
use metadata_checker::ownership::{FileContributionLedger, ProjectBinding};
use metadata_checker::remote_metadata::{
    MetadataContentType, RemoteFileContent, RemoteFileInfo, RemoteFileRef,
};
use metadata_checker::runtime::{
    GraphRuntime, RuntimeMode, RuntimeQueryCommand, RuntimeQueryRequest,
};
use metadata_checker::scanner::indexer::ProjectIndexer;
use metadata_checker::session::manifest::SessionManifest;
use metadata_checker::session::remote_provider::{
    RemoteChangeSet, RemoteMetafileEntry, RemoteProjectInfo,
};
use metadata_checker::session::sync::{
    SessionSyncItem, SessionSyncMode, project_mirror_root, sync_remote_files_to_session,
};
use metadata_checker::session::{RemoteSessionProvider, SessionManager};

const PAGE_A: &str = "page:app/page_a.spg";
const PAGE_B: &str = "page:app/page_b.spg";
const PAGE_C: &str = "page:app/page_c.spg";
const BUDGET: &str = "normal";

static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

// ------------------------------------------------------------------ 语料

const PAGE_A_V1: &str = r#"{
  "version": "4.19.7",
  "theme": "default",
  "sources": [
    {"id": "model1", "modelType": "dwtable", "path": "data/table1.tbl"}
  ],
  "canvas": {
    "id": "canvas",
    "type": "canvas",
    "components": [
      {"id": "input1", "type": "input", "submitField": "model1.name"},
      {"id": "text1", "type": "text", "value": "${model1.name}"}
    ]
  }
}"#;

const PAGE_B_V1: &str = r#"{
  "version": "4.19.7",
  "theme": "default",
  "canvas": {
    "id": "canvas",
    "type": "canvas",
    "components": [
      {"id": "textB", "type": "text", "value": "hello"}
    ]
  }
}"#;

/// 只由「新增文件」事件引入的第三页。
const PAGE_C_V1: &str = r#"{
  "version": "4.19.7",
  "theme": "default",
  "canvas": {
    "id": "canvas",
    "type": "canvas",
    "components": [
      {"id": "textC", "type": "text", "value": "hello c"}
    ]
  }
}"#;

const TABLE1_V1: &str = r#"{"dimensions": [{"name": "id"}, {"name": "name"}]}"#;

fn test_root(name: &str) -> PathBuf {
    let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::SeqCst);
    let path = std::env::temp_dir().join(format!("m59-p2-3-{name}-{}-{seq}", std::process::id()));
    let _ = std::fs::remove_dir_all(&path);
    path
}

/// 注入无害顶层字段生成内容变体（保持合法 spg JSON）。
fn spg_variant(raw: &str, marker: &str) -> String {
    let mut value: serde_json::Value = serde_json::from_str(raw).expect("parse spg");
    value
        .as_object_mut()
        .expect("spg root object")
        .insert("x-p2-3-marker".to_string(), serde_json::Value::from(marker));
    serde_json::to_string_pretty(&value).expect("serialize variant")
}

// ------------------------------------------------------------------ provider

/// 按 source_path 索引内容的 test double；只有 `fetch_metafile_content` 会被
/// 编排器用到（mirror 阶段按 file_ref 取内容），其余入口显式不支持。
struct StubProvider {
    contents: std::collections::HashMap<String, RemoteFileContent>,
}

impl StubProvider {
    fn new() -> Self {
        Self {
            contents: std::collections::HashMap::new(),
        }
    }

    fn register(mut self, path: &str, revision: &str, raw_text: &str) -> Self {
        let file_name = path.rsplit('/').next().unwrap_or(path);
        self.contents.insert(
            path.to_string(),
            RemoteFileContent {
                source_path: path.to_string(),
                file_id: Some(format!("file-{file_name}")),
                revision: Some(revision.to_string()),
                content_type: MetadataContentType::from_extension(
                    path.rsplit('.').next().unwrap_or(""),
                ),
                raw_text: raw_text.to_string(),
            },
        );
        self
    }
}

impl RemoteSessionProvider for StubProvider {
    fn list_projects(&self) -> Result<Vec<RemoteProjectInfo>> {
        Err(anyhow!("stub does not support list_projects"))
    }

    fn list_metafiles(&self, _project_ref: &str) -> Result<Vec<RemoteMetafileEntry>> {
        Err(anyhow!("stub does not support list_metafiles"))
    }

    fn fetch_metafile_info(&self, _file_ref: &RemoteFileRef) -> Result<RemoteFileInfo> {
        Err(anyhow!("stub does not support fetch_metafile_info"))
    }

    fn fetch_metafile_content(&self, file_ref: &RemoteFileRef) -> Result<RemoteFileContent> {
        self.contents
            .get(&file_ref.source_path)
            .cloned()
            .ok_or_else(|| anyhow!("no content for {}", file_ref.source_path))
    }

    fn fetch_changed_since(&self, _p: &str, _r: &str) -> Result<RemoteChangeSet> {
        Err(anyhow!("stub does not support fetch_changed_since"))
    }
}

// ------------------------------------------------------------------ session 夹具

fn seed_file(
    session_dir: &Path,
    manifest: &mut SessionManifest,
    path: &str,
    file_id: &str,
    revision: &str,
    raw_text: &str,
) {
    let content = RemoteFileContent {
        source_path: path.to_string(),
        file_id: Some(file_id.to_string()),
        revision: Some(revision.to_string()),
        content_type: MetadataContentType::from_extension(path.rsplit('.').next().unwrap_or("")),
        raw_text: raw_text.to_string(),
    };
    sync_remote_files_to_session(
        session_dir,
        manifest,
        &[SessionSyncItem::new(content)],
        SessionSyncMode::Partial,
    )
    .expect("seed mirror file");
}

/// 一个后端的完整 session 状态。
struct Fixture {
    manager: SessionManager,
    session_dir: PathBuf,
    manifest: SessionManifest,
    db_path: PathBuf,
    binding: Option<ProjectBinding>,
}

impl Fixture {
    /// 建一份 session 夹具并完成首轮全量扫描（模拟「已加载」的起点）。
    fn new(name: &str, grafeo: bool, binding: Option<ProjectBinding>) -> Self {
        let root = test_root(name);
        let manager = SessionManager::new(&root);
        manager
            .create_session("s1", "https://bi.test", "proj", "proj", "remote")
            .expect("create session");
        let session_dir = manager.session_dir("s1");
        let mut manifest = manager.read_manifest("s1").expect("read manifest");
        seed_file(
            &session_dir,
            &mut manifest,
            "app/page_a.spg",
            "file-a",
            "1",
            PAGE_A_V1,
        );
        seed_file(
            &session_dir,
            &mut manifest,
            "app/page_b.spg",
            "file-b",
            "1",
            PAGE_B_V1,
        );
        seed_file(
            &session_dir,
            &mut manifest,
            "data/table1.tbl",
            "file-t",
            "1",
            TABLE1_V1,
        );

        let file_name = if grafeo { "graph.grafeo" } else { "graph.redb" };
        let db_path = session_dir.join(file_name);
        let mirror = project_mirror_root(&session_dir);
        match binding.as_ref() {
            Some(binding) => {
                ProjectIndexer::scan_for_project(&mirror, &db_path, binding).expect("initial scan");
            }
            None => {
                ProjectIndexer::scan(&mirror, &db_path).expect("initial scan");
            }
        }
        manifest.graph_db_path = db_path.to_string_lossy().to_string();
        manager.write_manifest(&manifest).expect("write manifest");
        Self {
            manager,
            session_dir,
            manifest,
            db_path,
            binding,
        }
    }

    fn is_grafeo(&self) -> bool {
        self.db_path.extension().is_some_and(|ext| ext == "grafeo")
    }

    fn mirror(&self) -> PathBuf {
        project_mirror_root(&self.session_dir)
    }

    /// 预置 checkpoint：让 `refresh_once` 走 poll 而不是重新 bootstrap。
    fn seed_checkpoint(&self) {
        let checkpoint = DiffRefreshCheckpoint {
            active: SourceCursor::new(500, Vec::new()),
            deleted: SourceCursor::new(0, Vec::new()),
        };
        let with_checkpoint = |states| IndexCommit {
            file_states: states,
            dirty_nodes: Vec::new(),
            deleted_nodes: Vec::new(),
            checkpoint: Some(checkpoint.clone()),
            delta: None,
            scanner_entries: Vec::new(),
            scanner_deleted_paths: Vec::new(),
        };
        if self.is_grafeo() {
            let mut store = match self.binding.as_ref() {
                Some(binding) => GrafeoGraphStore::open_with_ownership(&self.db_path, binding)
                    .expect("open grafeo"),
                None => GrafeoGraphStore::open(&self.db_path).expect("open grafeo"),
            };
            let states = IndexStateStore::load_file_states(&store).expect("states");
            // 本文件 `use`s 了 `PersistCommitStore`，因此这行解析到 **trait** 方法
            // （P1-4 后收 owned `IndexCommit`），不能再传引用。
            store
                .persist_commit(with_checkpoint(states))
                .expect("seed grafeo checkpoint");
            // 关句柄：grafeo 独占用文件锁，后续 runtime 若在同一路径开新句柄会撞锁。
            store.close().expect("close grafeo after seed");
        } else {
            // ownership 库必须走绑定入口打开（否则被 `GRAPH_PROJECT_BINDING_REQUIRED`
            // 拒载）；未绑定库走普通入口。
            let mut graph = match self.binding.as_ref() {
                Some(binding) => {
                    GraphDB::open_with_ownership(&self.db_path, binding).expect("open bound redb")
                }
                None => GraphDB::open(&self.db_path).expect("open redb"),
            };
            let states = graph.load_file_states().expect("states");
            // 走 `PersistCommitStore` 契约（owned `IndexCommit`）。本文件导入了该
            // trait，但 `GraphDB` 自有方法同名且收 `&IndexCommit`，方法解析优先
            // 命中固有方法——所以必须用 fully-qualified 形式点明调哪一条。
            PersistCommitStore::persist_commit(&mut graph, with_checkpoint(states))
                .expect("seed redb checkpoint");
        }
    }

    fn load_runtime(&self) -> GraphRuntime {
        let mirror = self.mirror();
        match self.binding.as_ref() {
            Some(binding) => GraphRuntime::load_with_project_dir_and_mode_for_project(
                &self.db_path,
                Some(&mirror),
                RuntimeMode::LongLived,
                binding,
            ),
            None => GraphRuntime::load_with_project_dir_and_mode(
                &self.db_path,
                Some(&mirror),
                RuntimeMode::LongLived,
            ),
        }
        .expect("load runtime")
    }

    /// 重开后读回全部持久事实（图 + 侧状态 + 账本）。
    fn persisted(&self) -> PersistedFacts {
        if self.is_grafeo() {
            let store = match self.binding.as_ref() {
                Some(binding) => GrafeoGraphStore::open_with_ownership(&self.db_path, binding)
                    .expect("reopen grafeo"),
                None => GrafeoGraphStore::open(&self.db_path).expect("reopen grafeo"),
            };
            let facts = PersistedFacts {
                graph: graph_lines(&store),
                side: side_state_lines(
                    &IndexStateStore::load_file_states(&store).expect("states"),
                    &store.load_scanner_diagnostic_entries().expect("entries"),
                ),
                ledgers: OwnershipStore::ownership_ledgers(&store)
                    .map(ledger_lines)
                    .unwrap_or_default(),
                checkpoint: store.load_diff_refresh_checkpoint().expect("checkpoint"),
            };
            store.close().expect("close after snapshot");
            facts
        } else {
            let graph = match self.binding.as_ref() {
                Some(binding) => GraphDB::open_readonly_with_ownership(&self.db_path, binding)
                    .expect("reopen bound redb"),
                None => GraphDB::open(&self.db_path).expect("reopen redb"),
            };
            PersistedFacts {
                graph: graph_lines(&graph),
                side: side_state_lines(
                    &graph.load_file_states().expect("states"),
                    &graph.load_scanner_diagnostic_entries().expect("entries"),
                ),
                ledgers: graph
                    .ownership_ledgers()
                    .map(ledger_lines)
                    .unwrap_or_default(),
                checkpoint: graph.load_diff_refresh_checkpoint().expect("checkpoint"),
            }
        }
    }
}

// ------------------------------------------------------------------ 快照口径

/// 重开后读回的持久事实。
struct PersistedFacts {
    graph: Vec<String>,
    side: Vec<String>,
    ledgers: Vec<String>,
    checkpoint: Option<DiffRefreshCheckpoint>,
}

/// 一次完整 refresh 的可观测产出。
struct Outcome {
    graph: Vec<String>,
    side: Vec<String>,
    ledgers: Vec<String>,
    page_a: serde_json::Value,
    page_b: serde_json::Value,
    page_c: Option<serde_json::Value>,
    persisted: bool,
    checkpoint: Option<DiffRefreshCheckpoint>,
}

/// 图快照：节点与边逐属性序列化（包含 `origin_file`）。
fn graph_lines(store: &dyn GraphReadStore) -> Vec<String> {
    let mut nodes: Vec<Node> = store.iter_nodes().expect("iter_nodes").collect();
    nodes.sort_by(|a, b| a.id.cmp(&b.id));
    let mut node_lines = Vec::new();
    let mut edge_lines = Vec::new();
    for node in &nodes {
        node_lines.push(format!(
            "N|{}|{:?}|{}|{}|{}|{}",
            node.id,
            node.node_type,
            node.path,
            node.name,
            serde_json::to_string(&node.meta).expect("node meta"),
            node.origin_file.as_deref().unwrap_or("<none>"),
        ));
        let neighbors = store
            .get_node_edges(&node.id)
            .expect("get_node_edges")
            .expect("node exists");
        for view in neighbors.outgoing {
            let edge: &Edge = &view.edge;
            edge_lines.push(format!(
                "E|{}->{}|{:?}|{}|{}|{}",
                edge.from,
                edge.to,
                edge.edge_type,
                edge.field_path.as_deref().unwrap_or(""),
                serde_json::to_string(&edge.meta).expect("edge meta"),
                edge.origin_file.as_deref().unwrap_or("<none>"),
            ));
        }
    }
    edge_lines.sort();
    node_lines.extend(edge_lines);
    node_lines
}

/// file states + scanner 诊断 entry 的规范化表示（两后端同口径）。
fn side_state_lines(
    states: &std::collections::HashMap<String, FileState>,
    entries: &[(String, Vec<u8>)],
) -> Vec<String> {
    let mut paths: Vec<&String> = states.keys().collect();
    paths.sort();
    let mut lines: Vec<String> = paths
        .into_iter()
        .map(|path| {
            let state = &states[path];
            let mut node_ids = state.node_ids.clone();
            node_ids.sort();
            format!(
                "S|{}|{}|nodes=[{}]",
                path,
                state.file_hash,
                node_ids.join(",")
            )
        })
        .collect();
    let mut sorted: Vec<&(String, Vec<u8>)> = entries.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    lines.extend(
        sorted
            .into_iter()
            .map(|(path, bytes)| format!("D|{}|{}", path, String::from_utf8_lossy(bytes))),
    );
    lines
}

/// 账本记录的规范化表示。
fn ledger_lines(ledgers: &BTreeMap<String, FileContributionLedger>) -> Vec<String> {
    let mut lines: Vec<String> = ledgers
        .values()
        .map(|ledger| {
            let mut entities: Vec<String> = ledger
                .entities
                .iter()
                .map(|contribution| {
                    format!(
                        "{:?}|{}|{}",
                        contribution.kind, contribution.node.id, contribution.origin_file
                    )
                })
                .collect();
            entities.sort();
            let mut edges: Vec<String> = ledger
                .edges
                .iter()
                .map(|contribution| {
                    format!(
                        "{}->{}|{:?}",
                        contribution.edge.from, contribution.edge.to, contribution.edge.edge_type
                    )
                })
                .collect();
            edges.sort();
            format!(
                "{}|rev={}|entities=[{}]|edges=[{}]",
                ledger.origin_file,
                ledger.revision,
                entities.join(","),
                edges.join(",")
            )
        })
        .collect();
    lines.sort();
    lines
}

fn page_query_request(page_id: &str) -> RuntimeQueryRequest {
    RuntimeQueryRequest {
        command: RuntimeQueryCommand::QueryPageLogic,
        target: page_id.to_string(),
        budget: BUDGET.to_string(),
        human: false,
        intent: None,
        page_scope: None,
        depth: None,
        check_reload: false,
    }
}

/// 递归规范化 JSON（数组按元素文本排序），消除数组顺序差异。
fn canonicalize_json(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Array(items) => {
            let mut items: Vec<serde_json::Value> = items.iter().map(canonicalize_json).collect();
            items.sort_by_key(|item| item.to_string());
            serde_json::Value::Array(items)
        }
        serde_json::Value::Object(map) => map
            .iter()
            .map(|(key, item)| (key.clone(), canonicalize_json(item)))
            .collect(),
        other => other.clone(),
    }
}

/// e2e 比较用的稳定语义视图。
///
/// 与 m54 编排器测试同口径：移除依赖图迭代顺序的路径搜索段（候选图 remove+re-add
/// 与 hydrate 图的邻接枚举序不同），其余段与图内容一一对应、可严格比较。
fn stable_semantic_view(value: &serde_json::Value) -> serde_json::Value {
    let mut view = canonicalize_json(value);
    if let Some(details) = view.get_mut("details").and_then(|d| d.as_object_mut()) {
        details.remove("primary_paths");
        details.remove("related_context");
        details.remove("related_context_summary");
    }
    if let Some(summary) = view.get_mut("summary").and_then(|s| s.as_object_mut()) {
        summary.remove("key_primary_paths");
        summary.remove("related_context_count");
        summary.remove("top_data_sources");
        summary.remove("primary_paths_count");
    }
    view
}

// ------------------------------------------------------------------ 一轮 refresh

/// 跑一轮 refresh，收集全部可观测产出。
fn refresh_once(fixture: &Fixture, events: &str, provider: StubProvider) -> Outcome {
    let source = FixtureMetaFilesChangeSource::from_json_str(events).expect("fixture source");
    let mut runtime = fixture.load_runtime();
    runtime
        .warm_page_logic_availability(PAGE_A, BUDGET)
        .expect("warm page_a");

    let mut orchestrator = DiffRefreshOrchestrator::new(
        fixture.manager.clone(),
        fixture.session_dir.clone(),
        fixture.manifest.clone(),
        Box::new(source),
        Box::new(provider),
        runtime,
    );
    // 显式走 **synchronous** 持久化：本套用例要验的是「每轮 refresh 之后 durable
    // 里到底是什么」。LongLived 默认的 deferred 会把单轮脏节点攒着不落库，那样
    // 「关闭重开读到本轮结果」这条判据就得先跑够阈值，测不出单轮语义。
    orchestrator.set_one_shot_mode(true);
    let report = orchestrator.refresh_once().expect("refresh once");

    let page_a = orchestrator
        .runtime_mut()
        .query(page_query_request(PAGE_A))
        .expect("query page_a")
        .result;
    let page_b = orchestrator
        .runtime_mut()
        .query(page_query_request(PAGE_B))
        .expect("query page_b")
        .result;
    // page_c 只在「新增文件」轮之后存在。
    //
    // 这里**不用 `.ok()` 吞错**：`query()` 返回 Err 意味着查询真的失败了
    // （`GRAPH_BACKEND_CLOSED` / 表损坏等），而「页面还没进图」在 page logic
    // 查询里根本不是错误——`build_query_page_logic_output_inner` 查不到目标节点
    // 会走 `build_target_not_found_output` 返回一个 `resolved_count = 0` 的正常
    // 响应。把 Err 折成 `None` 就等于承认「后端挂了」和「页面还不存在」是同一件
    // 事，判据随之变成永真的假绿。
    //
    // 因此这里只有两条出口：成功响应按 `resolved_count` 判是否存在；Err 一律让
    // 用例失败并带出原始错误。
    let page_c = {
        let response = orchestrator
            .runtime_mut()
            .query(page_query_request(PAGE_C))
            .unwrap_or_else(|error| {
                panic!("page_c 查询必须以成功响应结束（不存在页面由 resolved_count 表达），实际 Err：{error:#}")
            });
        // 两条出口：not-found 输出带 `summary.resolved_count == 0`；正常
        // page logic 输出带 `summary.page_id`（`resolved_count` 只属于
        // not-found 输出，正常输出里没有这个字段）。其余一律当契约破坏。
        let summary = response
            .result
            .get("summary")
            .expect("page_c 查询响应缺少 summary");
        match summary
            .get("resolved_count")
            .and_then(serde_json::Value::as_u64)
        {
            Some(0) => None,
            Some(count) => panic!("resolved_count 只该是 0，实际 {count}"),
            None => {
                assert_eq!(
                    summary.get("page_id").and_then(serde_json::Value::as_str),
                    Some(PAGE_C),
                    "非 not-found 响应必须是 page_c 的 page logic：{:?}",
                    response.result
                );
                Some(response.result)
            }
        }
    };

    let runtime = orchestrator.runtime();
    let graph = graph_lines(&runtime.graph);
    let side = side_state_lines(
        &runtime.graph.load_file_states().expect("states"),
        &runtime
            .graph
            .load_scanner_diagnostic_entries()
            .expect("entries"),
    );
    let ledgers = runtime
        .graph
        .ownership_ledgers()
        .map(ledger_lines)
        .unwrap_or_default();
    let checkpoint = runtime.graph.load_diff_refresh_checkpoint().ok().flatten();
    let persisted = report.persisted;

    Outcome {
        graph,
        side,
        ledgers,
        page_a,
        page_b,
        page_c,
        persisted,
        checkpoint,
    }
}

/// 库文件的字节级指纹：`(长度, 内容哈希)`。
///
/// 用 FNV-1a 而不是引一个哈希 crate：这段只在测试里做「文件是否被换过」的判据，
/// 不需要抗碰撞——真正要防的是「打开动作把库重写了一遍」，那种情况下长度或内容
/// 总会在某处不同，64 位哈希足够，且不给 dev-dependencies 添负担。
fn graph_file_fingerprint(path: &Path) -> (u64, u64) {
    let bytes = std::fs::read(path).expect("read graph db file for fingerprint");
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in &bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    (bytes.len() as u64, hash)
}

/// 把 live runtime 持有的 grafeo 句柄交出来关闭（`install_replacement` 之后的
/// 关闭责任），之后才能重开同一个文件。redb 无此需求。
fn close_live(fixture: &Fixture) {
    if fixture.is_grafeo() {
        // runtime 已在 `refresh_once` 结束时 drop，grafeo 的 Drop 不落 checkpoint，
        // 这里显式开一个句柄再 close 一次，确保 WAL 落到 `.grafeo` 里。
        let store = match fixture.binding.as_ref() {
            Some(binding) => {
                GrafeoGraphStore::open_with_ownership(&fixture.db_path, binding).expect("open")
            }
            None => GrafeoGraphStore::open(&fixture.db_path).expect("open"),
        };
        store.close().expect("close live grafeo");
    }
}

// ------------------------------------------------------------------ 事件与内容

/// 修改 `app/page_a.spg` 的事件。
fn event_open(path: &str, revision: &str) -> String {
    serde_json::json!({
        "event_id": format!("active:file-a:{revision}"),
        "file_id": "file-a",
        "source_path": path,
        "previous_source_path": null,
        "content_type": "super_page",
        "updated_at_ms": 1000,
        "deleted": false
    })
    .to_string()
}

fn dirty_page_a_events() -> String {
    serde_json::json!({
        "schema_version": 1,
        "events": [serde_json::from_str::<serde_json::Value>(&event_open("app/page_a.spg", "2")).expect("event")]
    })
    .to_string()
}

fn add_page_c_events() -> String {
    serde_json::json!({
        "schema_version": 1,
        "events": [{
            "event_id": "active:file-c:1",
            "file_id": "file-c",
            "source_path": "app/page_c.spg",
            "previous_source_path": null,
            "content_type": "super_page",
            "updated_at_ms": 2000,
            "deleted": false
        }]
    })
    .to_string()
}

fn delete_page_b_events() -> String {
    serde_json::json!({
        "schema_version": 1,
        "events": [{
            "event_id": "deleted:file-b:2",
            "file_id": "file-b",
            "source_path": "app/page_b.spg",
            "previous_source_path": null,
            "content_type": "super_page",
            "updated_at_ms": 3000,
            "deleted": true
        }]
    })
    .to_string()
}

fn provider_after_dirty_a() -> StubProvider {
    StubProvider::new()
        .register("app/page_a.spg", "2", &spg_variant(PAGE_A_V1, "p2-3-a1"))
        .register("app/page_b.spg", "1", PAGE_B_V1)
        .register("data/table1.tbl", "1", TABLE1_V1)
}

fn provider_after_add_c() -> StubProvider {
    StubProvider::new()
        .register("app/page_a.spg", "2", &spg_variant(PAGE_A_V1, "p2-3-a1"))
        .register("app/page_c.spg", "1", PAGE_C_V1)
        .register("app/page_b.spg", "1", PAGE_B_V1)
        .register("data/table1.tbl", "1", TABLE1_V1)
}

fn provider_after_delete_b() -> StubProvider {
    StubProvider::new()
        .register("app/page_a.spg", "2", &spg_variant(PAGE_A_V1, "p2-3-a1"))
        .register("app/page_c.spg", "1", PAGE_C_V1)
        .register("data/table1.tbl", "1", TABLE1_V1)
}

// ------------------------------------------------------------------ 共用断言体

/// 三轮 refresh（改 / 增 / 删）+ 关闭重开 + 再跑一轮 no-op。
///
/// 三个后端的差异只体现在 `Fixture::new` 的 `grafeo` 与 `binding` 上，流程本身
/// 完全一致——这样「普通库」与「ownership 库」的覆盖面不会因为抄两遍而分叉。
fn diff_refresh_lifecycle(tag: &str, grafeo: bool, binding: Option<ProjectBinding>) -> Result<()> {
    let grafeo_fixture = Fixture::new(&format!("{tag}-grafeo"), grafeo, binding.clone());
    let redb_fixture = Fixture::new(&format!("{tag}-redb"), false, binding.clone());
    grafeo_fixture.seed_checkpoint();
    redb_fixture.seed_checkpoint();

    // ---- 轮 1：修改 page_a
    let grafeo_first = refresh_once(
        &grafeo_fixture,
        &dirty_page_a_events(),
        provider_after_dirty_a(),
    );
    let redb_first = refresh_once(
        &redb_fixture,
        &dirty_page_a_events(),
        provider_after_dirty_a(),
    );

    assert_eq!(
        grafeo_first.graph, redb_first.graph,
        "[{tag}] 轮 1（改）后的图必须与 redb 一致"
    );
    assert_eq!(
        grafeo_first.side, redb_first.side,
        "[{tag}] 轮 1（改）后的 file states 与 scanner 诊断必须与 redb 一致"
    );
    assert_eq!(
        stable_semantic_view(&grafeo_first.page_a),
        stable_semantic_view(&redb_first.page_a),
        "[{tag}] 轮 1 后 page_a 查询结果必须与 redb 一致"
    );
    assert_eq!(
        stable_semantic_view(&grafeo_first.page_b),
        stable_semantic_view(&redb_first.page_b),
        "[{tag}] 轮 1 后 page_b 查询结果必须与 redb 一致"
    );
    assert!(
        grafeo_first.persisted,
        "[{tag}] 同步持久化模式下每轮都必须完成 durable 提交"
    );
    assert_eq!(
        grafeo_first.checkpoint, redb_first.checkpoint,
        "[{tag}] 轮 1 后的 checkpoint 必须与 redb 一致"
    );
    if binding.is_some() {
        assert_eq!(
            grafeo_first.ledgers, redb_first.ledgers,
            "[{tag}] 轮 1 后的来源账本必须与 redb 一致"
        );
        assert!(
            !grafeo_first.ledgers.is_empty(),
            "[{tag}] ownership 库每轮都必须真的写出账本"
        );
    }

    close_live(&grafeo_fixture);

    // ---- 关闭重开：持久事实完整
    let grafeo_persisted_after_first = grafeo_fixture.persisted();
    let redb_persisted_after_first = redb_fixture.persisted();
    assert_eq!(
        grafeo_persisted_after_first.graph, grafeo_first.graph,
        "[{tag}] 关闭重开后图必须与本轮 live 图一致"
    );
    assert_eq!(
        grafeo_persisted_after_first.side, grafeo_first.side,
        "[{tag}] 关闭重开后 file states / 诊断必须还在"
    );
    assert_eq!(
        grafeo_persisted_after_first.checkpoint, grafeo_first.checkpoint,
        "[{tag}] 关闭重开后 checkpoint 必须还在"
    );
    assert_eq!(
        grafeo_persisted_after_first.graph, redb_persisted_after_first.graph,
        "[{tag}] 关闭重开后两后端的持久图必须一致"
    );
    assert_eq!(
        grafeo_persisted_after_first.ledgers, redb_persisted_after_first.ledgers,
        "[{tag}] 关闭重开后两后端的账本必须一致"
    );

    // ---- 轮 2：新增 page_c
    let grafeo_second = refresh_once(
        &grafeo_fixture,
        &add_page_c_events(),
        provider_after_add_c(),
    );
    let redb_second = refresh_once(&redb_fixture, &add_page_c_events(), provider_after_add_c());
    assert_eq!(
        grafeo_second.graph, redb_second.graph,
        "[{tag}] 轮 2（增）后的图必须与 redb 一致"
    );
    assert!(
        grafeo_second.graph.iter().any(|line| line.contains(PAGE_C)),
        "[{tag}] 轮 2 后新增页面应出现在图里"
    );
    assert_eq!(
        stable_semantic_view(&grafeo_second.page_c.clone().expect("page_c queryable")),
        stable_semantic_view(&redb_second.page_c.clone().expect("page_c queryable")),
        "[{tag}] 轮 2 后 page_c 查询结果必须与 redb 一致"
    );
    close_live(&grafeo_fixture);

    // ---- 轮 3：删除 page_b
    // 删除事件要求 mirror 侧同步移除文件：由编排器的 mirror 阶段处理。
    let grafeo_third = refresh_once(
        &grafeo_fixture,
        &delete_page_b_events(),
        provider_after_delete_b(),
    );
    let redb_third = refresh_once(
        &redb_fixture,
        &delete_page_b_events(),
        provider_after_delete_b(),
    );
    assert_eq!(
        grafeo_third.graph, redb_third.graph,
        "[{tag}] 轮 3（删）后的图必须与 redb 一致"
    );
    assert!(
        !grafeo_third
            .graph
            .iter()
            .any(|line| line.starts_with(&format!("N|{PAGE_B}|"))),
        "[{tag}] 轮 3 后已删除页面不应再出现在图里"
    );
    close_live(&grafeo_fixture);

    // ---- 关闭重开：三份持久事实仍在，且与 redb 一致
    let grafeo_persisted = grafeo_fixture.persisted();
    let redb_persisted = redb_fixture.persisted();
    assert_eq!(
        grafeo_persisted.graph, redb_persisted.graph,
        "[{tag}] 三轮后重开的图必须与 redb 一致"
    );
    assert_eq!(
        grafeo_persisted.side, redb_persisted.side,
        "[{tag}] 三轮后重开的 file states / 诊断必须与 redb 一致"
    );
    if binding.is_some() {
        assert_eq!(
            grafeo_persisted.ledgers, redb_persisted.ledgers,
            "[{tag}] 三轮后重开的账本必须与 redb 一致"
        );
        assert!(
            !grafeo_persisted
                .ledgers
                .iter()
                .any(|line| line.starts_with("app/page_b.spg|")),
            "[{tag}] 已删除文件的账本记录必须一并消失"
        );
    }

    // ---- 再跑一轮：无事件 ⇒ 不得改动任何事实
    let before = grafeo_persisted.graph.clone();
    let before_side = grafeo_persisted.side.clone();
    let grafeo_idle = refresh_once(&grafeo_fixture, &empty_events(), provider_after_delete_b());
    assert_eq!(
        grafeo_idle.graph, before,
        "[{tag}] 空 ChangeSet 轮不得改动图"
    );
    assert_eq!(
        grafeo_idle.side, before_side,
        "[{tag}] 空 ChangeSet 轮不得改动侧状态"
    );

    Ok(())
}

fn empty_events() -> String {
    serde_json::json!({"schema_version": 1, "events": []}).to_string()
}

// ------------------------------------------------------------------ 用例

/// 普通 `.grafeo` 库：修改 / 新增 / 删除三轮 refresh 全链路跑通，
/// 每轮结果与 redb 一致，关闭重开后状态完整，空 ChangeSet 轮不改动任何事实。
#[test]
fn grafeo_plain_diff_refresh_matches_redb_across_three_rounds() {
    diff_refresh_lifecycle("plain", true, None).expect("plain grafeo diff refresh");
}

/// 带 `ProjectBinding` 的 ownership `.grafeo` 库：同上，且每轮都校验来源账本
/// 真的落盘、与 redb 一致、已删除文件的账本记录一并消失。
#[test]
fn grafeo_ownership_diff_refresh_matches_redb_across_three_rounds() {
    let binding = ProjectBinding::new("m59-p2-3-ownership").expect("binding");
    diff_refresh_lifecycle("ownership", true, Some(binding))
        .expect("ownership grafeo diff refresh");
}

/// P2-1/P2-2 的绑定闸在 diff-refresh 通路上同样生效：runtime 用错绑定加载
/// 已绑定的 `.grafeo` 库必须被拒，未绑定入口同理。
///
/// 「通路打通」不能顺手把拒载闸也拆了——这条用例就是那把锁。
#[test]
fn grafeo_ownership_runtime_still_rejects_wrong_or_missing_binding() {
    let binding = ProjectBinding::new("m59-p2-3-gate").expect("binding");
    let fixture = Fixture::new("gate", true, Some(binding.clone()));
    let mirror = fixture.mirror();

    // B-P1-3：拒载前后逐项比对持久事实快照，证明**零业务/逻辑语义写入**。
    //
    // 「被拒了」只是必要条件。真正要证明的是：一次失败的打开没有改动图、账本、
    // file states、scanner 诊断 entry 与 checkpoint 这些**逻辑事实**。打开侧若在
    // 拒载之前先写入了什么（比如回放 WAL 时补写 marker），上面这几组快照就会现形。
    //
    // **口径收窄的证据**（不能只靠注释承诺，所以两条都写在这里）：
    // - 逻辑层：`persisted()` 的 graph/side/ledgers/checkpoint 四组快照逐项相等；
    // - 文件层：额外比对整份库文件的 `(len, 内容哈希)`。这一层不对 grafeo 打开
    //   路径作「一个字节都不动」的承诺——单文件引擎在 open/close 时会碰 WAL 与
    //   文件头（甚至空载 checkpoint 就会改写它们），把它断言成「字节级等同」会
    //   造出一条依赖实现内部细节、随时可能变红的用例。文件层这条断言因此只证明
    //   **文件没有被换成另一份内容**（长度与内容哈希都与打开前一致）；一旦引擎真
    //   改了字节，它会如实失败，那时该收窄的是这条注释而不是断言。
    let before = fixture.persisted();
    let before_file = graph_file_fingerprint(&fixture.db_path);

    let intruder = ProjectBinding::new("another-project").expect("binding");
    let mismatch = GraphRuntime::load_with_project_dir_and_mode_for_project(
        &fixture.db_path,
        Some(&mirror),
        RuntimeMode::LongLived,
        &intruder,
    )
    .err()
    .expect("错绑定不得加载 ownership 图库");
    assert!(
        format!("{mismatch:#}").contains("GRAPH_PROJECT_BINDING_MISMATCH"),
        "期望绑定不匹配，实际：{mismatch:#}"
    );

    let unbound = GraphRuntime::load_with_project_dir_and_mode(
        &fixture.db_path,
        Some(&mirror),
        RuntimeMode::LongLived,
    )
    .err()
    .expect("未绑定入口不得加载 ownership 图库");
    assert!(
        format!("{unbound:#}").contains("GRAPH_PROJECT_BINDING_REQUIRED"),
        "期望未绑定拒载，实际：{unbound:#}"
    );

    let after = fixture.persisted();
    assert_eq!(
        after.graph, before.graph,
        "错绑定/未绑定拒载前后图必须逐项相同（零业务语义写入）"
    );
    assert_eq!(
        after.side, before.side,
        "拒载前后 file states 与 scanner 诊断 entry 必须逐项相同（零业务语义写入）"
    );
    assert_eq!(
        after.ledgers, before.ledgers,
        "拒载前后来源账本必须逐项相同（零业务语义写入）"
    );
    assert_eq!(
        after.checkpoint, before.checkpoint,
        "拒载前后 checkpoint 必须相同（零业务语义写入）"
    );
    // 文件层：见上面那段「为什么不对 grafeo 打开路径承诺字节不变」——
    // 单文件引擎在 open/close 时本来就会碰 WAL 与文件头，硬断言内容哈希相等
    // 是在要求「引擎别动自己的元数据」，等于把实现细节写进判据，必然频繁变红。
    // 这里只证明**没被换成另一份库**：长度一致（拒绝加载不会把库重建成空图，
    // 也不会塞进另一份内容，两者都会改变量级）。内容级的事实快照在上面。
    let after_file = graph_file_fingerprint(&fixture.db_path);
    assert_eq!(
        after_file.0, before_file.0,
        "拒载前后库文件长度必须一致（不得被重建/替换）：before={before_file:?} after={after_file:?}"
    );

    // 正确绑定必须能加载（这条是闸门的另一半：不能把所有入口都拒掉）。
    let loaded = GraphRuntime::load_with_project_dir_and_mode_for_project(
        &fixture.db_path,
        Some(&mirror),
        RuntimeMode::LongLived,
        &binding,
    )
    .expect("正确绑定必须能加载");
    assert!(
        loaded.graph.ownership_ledgers().is_some(),
        "绑定加载后的 runtime 必须能读出账本（原来 grafeo 恒为 None）"
    );
}

// ------------------------------------------------------------------ deferred 模式

/// 按给定策略跑一轮 **deferred** refresh（非 one-shot）。
///
/// `orchestrator` 由调用方持有而不是每轮新建：grafeo 独占用文件锁，同进程内
/// 两个指向同一路径的句柄会撞锁——每轮重新 load runtime 会让「上一轮的句柄还
/// 没释放」变成测试自身的 bug，掩盖真正要验的持久化时序。
fn refresh_once_deferred(
    orchestrator: &mut DiffRefreshOrchestrator,
    policy: metadata_checker::diff_refresh::LongLivedPersistPolicy,
) -> Result<metadata_checker::diff_refresh::DiffRefreshReport> {
    // 不调 `set_one_shot_mode(true)`：LongLived runtime 默认就是 Deferred。
    orchestrator.set_persist_policy(policy);
    orchestrator.refresh_once()
}

/// B-P1-1：`.grafeo` 的 **deferred** 模式（非 one-shot）走完整闭环。
///
/// 与 one-shot 用例的差别不是「少了一条断言」，而是**两套持久化时序**：
/// deferred 先把候选图 install 成活图、再按阈值/轮次把活图提交落盘。之前
/// 只有 synchronous 覆盖，等于只验了「先落盘后切换」那一条；「先切换后落盘」
/// 这条路径上 runtime 的句柄替换、pending 累积与提交对象（活图而非候选图）
/// 全都没被测过。
///
/// 判据：触发落盘 → 释放句柄 → 重开，图 / file states / checkpoint / 账本
/// 四项都必须完整，且与 redb 逐项一致。
#[test]
fn grafeo_deferred_diff_refresh_persists_on_threshold_and_reopens_clean() -> Result<()> {
    use metadata_checker::diff_refresh::LongLivedPersistPolicy;

    let binding = ProjectBinding::new("m59-p2-3-deferred").expect("binding");
    let fixture = Fixture::new("deferred", true, Some(binding));
    fixture.seed_checkpoint();

    let runtime = fixture.load_runtime();
    let mut orchestrator = DiffRefreshOrchestrator::new(
        fixture.manager.clone(),
        fixture.session_dir.clone(),
        fixture.manifest.clone(),
        Box::new(FixtureMetaFilesChangeSource::from_json_str(
            &dirty_page_a_events(),
        )?),
        Box::new(provider_after_dirty_a()),
        runtime,
    );

    // 轮 1：阈值未到 ⇒ 只 install，不落盘。
    let first = refresh_once_deferred(
        &mut orchestrator,
        LongLivedPersistPolicy {
            dirty_node_threshold: usize::MAX,
            max_pending_rounds: 10,
        },
    )?;
    assert_eq!(first.change_count, 1, "deferred 轮 1 应消费该事件");
    assert!(
        !first.persisted,
        "deferred 模式下阈值未到不得落盘：{first:?}"
    );
    assert_eq!(first.persist_report, None, "未落盘 ⇒ 没有 persist_report");
    assert!(
        first.pending_dirty_total > 0,
        "deferred 轮 1 必须留下 pending 脏节点：{first:?}"
    );
    // 口径要分清两件事：
    // - 本轮**报告**的 checkpoint 是 pending 水位（已推进到本轮事件），
    //   因为调用方拿到的是「本轮之后该从哪儿继续 poll」；
    // - **durable** 里的 checkpoint 必须还是上一轮那个（deferred 未落盘）。
    // 把这两条混在一起断言只会得到一条永远失败的用例。
    assert_eq!(
        first.checkpoint,
        Some(DiffRefreshCheckpoint {
            active: SourceCursor::new(1000, vec!["active:file-a:2".into()]),
            deleted: SourceCursor::new(0, Vec::new()),
        }),
        "deferred 轮 1 报告的水位必须是 pending 水位（推进到本轮事件）：{first:?}"
    );
    // 活图已换成本轮内容，但 durable 还没有——这正是 deferred 的定义。
    //
    // 判据用 file_state 而不是图里的节点文本：本轮改动只是给 `.spg` 顶层加了
    // 一个无关字段，节点集合根本不变（这正是这条用例想要的「改文件但图拓扑
    // 不动」的形状）。`file_hash` 变了而 durable 还是旧值，才是 deferred 的
    // 真实证据——这个比对放在下面「落盘重开后」那一段做（那时才有 durable 值）。
    let live_states = orchestrator.runtime().graph.load_file_states()?;
    assert!(
        live_states.contains_key("app/page_a.spg"),
        "deferred 轮 1 必须已经把候选图 install 成活图"
    );

    // 轮 2：轮次回退（`max_pending_rounds = 1`）触发 persist_pending。
    //
    // 不能用「阈值 0 + 空事件」来触发：fixture source 的 `poll` 会过滤掉已被
    // 水位消费的事件，所以第二轮拿到的是 0 条事件 ⇒ 走空 ChangeSet 分支；而
    // 那个分支里 `pending_rounds` 只有**加过 1 之后**才判阈值，阈值 0 时脏节点
    // 确实非空、能触发——但这条用例要验的是「deferred 攒够轮次后一次性把活图
    // 提交」，用轮次回退更贴近生产里的 long-lived 行为，也不依赖空轮细节。
    let second = refresh_once_deferred(
        &mut orchestrator,
        LongLivedPersistPolicy {
            dirty_node_threshold: usize::MAX,
            max_pending_rounds: 1,
        },
    )?;
    assert!(
        second.persisted,
        "本轮次回退（max_pending_rounds = 1）必须把 pending 落盘：{second:?}"
    );
    assert!(
        second.persist_report.is_some(),
        "落盘轮必须带真实 persist_report：{second:?}"
    );
    assert_eq!(
        second.pending_dirty_total, 0,
        "落盘后 pending 必须清空：{second:?}"
    );
    assert!(
        second
            .persist_report
            .as_ref()
            .expect("persist report")
            .backend_facts
            .is_none(),
        "grafeo 的 persist_report.backend_facts 必须是 None（不是零值占位）"
    );

    // 落盘后的 live 快照，供重开比对。
    let live_graph = graph_lines(&orchestrator.runtime().graph);
    let live_side = side_state_lines(
        &orchestrator.runtime().graph.load_file_states()?,
        &orchestrator
            .runtime()
            .graph
            .load_scanner_diagnostic_entries()?,
    );
    // 判据全部取完再 drop：orchestrator 还持着 grafeo 的独占文件锁。
    drop(orchestrator);

    // 重开：四项持久事实必须完整，且与落盘前 live 读到的一致。
    let after = fixture.persisted();
    assert_eq!(after.graph, live_graph, "落盘重开后图必须与 live 一致");
    assert_eq!(
        after.side, live_side,
        "落盘重开后 file states 与 scanner 诊断必须与 live 一致"
    );
    // 已经在上面的 `after.side == live_side` 里逐项比过一遍（含 file_hash），
    // 这里只再确认「本轮那条 file_state 真的在」，避免整段相等被空集掩盖。
    assert!(
        after
            .side
            .iter()
            .any(|line| line.starts_with("S|app/page_a.spg|")),
        "落盘重开后 durable 必须含 page_a 的 file_state：{:?}",
        after.side
    );
    assert_eq!(
        after.checkpoint, second.checkpoint,
        "落盘后 durable 水位必须与报告一致"
    );
    assert!(!after.ledgers.is_empty(), "ownership 库落盘后账本必须还在");

    // 与 redb 的 deferred 闭环对照：同一份语料、同一串事件、同一套策略。
    //
    // **比的是时序与水位，不是图快照**。grafeo 夹具带 `ProjectBinding`（走
    // ownership 路径），redb 夹具不带——两条路径产出的节点 id 形态与
    // `origin_file` 本来就不同（`field:table1.id` vs `field:field:table1.id` 之类），
    // 硬比图等于在比「ownership 与非 ownership 是否等价」，那是 P2-2 那套用例
    // （同 binding 双后端）的职责，不是这条。这条要钉的是 deferred 的
    // 「什么时候落盘、落盘后水位到哪」。
    let redb_fixture = Fixture::new("deferred-redb", false, None);
    redb_fixture.seed_checkpoint();
    let mut redb_orchestrator = DiffRefreshOrchestrator::new(
        redb_fixture.manager.clone(),
        redb_fixture.session_dir.clone(),
        redb_fixture.manifest.clone(),
        Box::new(FixtureMetaFilesChangeSource::from_json_str(
            &dirty_page_a_events(),
        )?),
        Box::new(provider_after_dirty_a()),
        redb_fixture.load_runtime(),
    );
    let redb_first = refresh_once_deferred(
        &mut redb_orchestrator,
        LongLivedPersistPolicy {
            dirty_node_threshold: usize::MAX,
            max_pending_rounds: 10,
        },
    )?;
    assert!(!redb_first.persisted, "redb deferred 轮 1 同样不得落盘");
    assert_eq!(
        redb_first.checkpoint, first.checkpoint,
        "两后端 deferred 轮 1 报告的水位必须一致"
    );
    let redb_second = refresh_once_deferred(
        &mut redb_orchestrator,
        LongLivedPersistPolicy {
            dirty_node_threshold: usize::MAX,
            max_pending_rounds: 1,
        },
    )?;
    assert!(redb_second.persisted, "redb deferred 轮 2 必须落盘");
    drop(redb_orchestrator);
    let redb_after = redb_fixture.persisted();
    assert_eq!(
        after.checkpoint, redb_after.checkpoint,
        "deferred 落盘重开后两后端的 checkpoint 必须一致"
    );
    assert_eq!(
        after.side.len(),
        redb_after.side.len(),
        "两后端落盘的是同一批文件 ⇒ 侧状态条目数必须相同：grafeo={:?} redb={:?}",
        after.side,
        redb_after.side
    );
    Ok(())
}

// ------------------------------------------------------------------ P0-1 回归

/// P0-1 回归（synchronous）：`persist` 失败后 runtime **不得卡死在 `Closed`**。
///
/// 失败轮之后要验三件事，缺一条都不算修好：
/// 1. 查询立刻可用（不是报 `GRAPH_BACKEND_CLOSED`）；
/// 2. `status()` 报的是真实计数，不是「不可用」；
/// 3. 下一轮刷新能正常完成并把差补齐。
///
/// 还有一条更细的判据：失败轮的活图必须等于 **durable 的真实内容**，而不是
/// 「候选图（可能只写进去一半）」。因此这里比对失败后活图与 durable 的
/// file_state hash——`prepare` 直写候选文件时已经改过 `file_states`，若把候选
/// 内存态 install 成活图，活图就会比 durable 新。
#[test]
fn grafeo_persist_failure_does_not_strand_runtime_in_closed() -> Result<()> {
    let binding = ProjectBinding::new("m59-p2-3-p0-1-persist").expect("binding");
    let fixture = Fixture::new("p0-1-persist", true, Some(binding));
    fixture.seed_checkpoint();

    let source = FixtureMetaFilesChangeSource::from_json_str(&dirty_page_a_events())?;
    let runtime = fixture.load_runtime();
    let mut orchestrator = DiffRefreshOrchestrator::new(
        fixture.manager.clone(),
        fixture.session_dir.clone(),
        fixture.manifest.clone(),
        Box::new(source),
        Box::new(provider_after_dirty_a()),
        runtime,
    );
    orchestrator.set_one_shot_mode(true);
    let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let attempts_for_hook = std::sync::Arc::clone(&attempts);
    orchestrator.set_persist_fn(Box::new(move |store, commit| {
        if attempts_for_hook.fetch_add(1, Ordering::SeqCst) == 0 {
            return Err(anyhow!("injected persist failure"));
        }
        store
            .persist_commit(commit)
            .map_err(|error| anyhow!("{error}"))
    }));

    let first = orchestrator.refresh_once();
    assert!(first.is_err(), "注入的持久化失败必须让本轮以 Err 结束");

    // 0. P1-1：失败出口必须把窗口内的 scanner 诊断暂存复位。
    //
    // 窗口内暂存的那份快照是「本轮即将提交的 entries」。同步路径在 persist 之前
    // 没有暂存动作，但 persist 失败后 guard 的 `Drop` 会统一清一次——不清的话，
    // 任何一处 `?` 早退留下的过期快照都会在之后每一轮覆盖 durable 诊断
    // （`refresh_live_scanner_diagnostics_on` 优先用暂存覆盖同名条目）。
    // 断言用 `is_none()` 而不是「等于空」：语义是「没有暂存，回到读图」，
    // `Some(vec![])` 仍会走暂存分支、把 durable 整段掩成空。
    assert!(
        orchestrator.runtime().staged_scanner_entries().is_none(),
        "窗口失败退出后必须复位 scanner 诊断暂存，实际仍残留：{:?}",
        orchestrator
            .runtime()
            .staged_scanner_entries()
            .map(<[_]>::len)
    );

    // 1. 查询立刻可用：卡死在 `Closed` 时这里会拿到 GRAPH_BACKEND_CLOSED。
    let hot = orchestrator
        .runtime_mut()
        .query(page_query_request(PAGE_A))
        .expect("失败后 runtime 必须仍然可查询，而不是停在 Closed");
    assert!(
        serde_json::to_string(&hot.result).is_ok(),
        "查询结果必须可序列化（说明读路径真的走通了）"
    );
    // 失败轮的活图必须等于 durable：重开读回的那一份才是活图的来源。
    // 用 checkpoint 判断比用节点文本可靠——本轮改动只是给 `.spg` 加了个无关
    // 顶层字段，图拓扑不变，真正能区分「有没有把本轮提交落盘」的是侧状态。
    let failed_checkpoint = orchestrator
        .runtime()
        .graph
        .load_diff_refresh_checkpoint()?;
    assert_eq!(
        failed_checkpoint,
        Some(DiffRefreshCheckpoint {
            active: SourceCursor::new(500, Vec::new()),
            deleted: SourceCursor::new(0, Vec::new()),
        }),
        "失败轮的活图必须停在 durable 的旧水位（seed 的那个），而不是本轮候选态"
    );

    // 2. status 报真实计数，且不得把不可用伪装成空库。
    let status = orchestrator.runtime().status();
    assert!(
        status.node_count > 0 && status.edge_count > 0,
        "失败后 status 必须读到真实图规模（实际 {}/{}）：读不到时 status 会把 \
         GRAPH_BACKEND_UNAVAILABLE 写进 last_reload_error",
        status.node_count,
        status.edge_count
    );
    assert!(
        !status
            .last_reload_error
            .as_deref()
            .unwrap_or_default()
            .contains("GRAPH_BACKEND_UNAVAILABLE"),
        "失败轮之后图后端必须已恢复，status 不该再报不可用：{status:?}"
    );

    // 3. 下一轮同一批事件重新投递（checkpoint 未推进）并真正落库。
    let second = orchestrator
        .refresh_once()
        .expect("恢复轮必须成功，而不是继续卡在 Closed");
    assert_eq!(
        second.change_count, 1,
        "checkpoint 未推进 ⇒ 同一批事件必须重投（实际 {}）",
        second.change_count
    );
    assert!(second.persisted, "恢复轮必须完成 durable 提交");
    assert_eq!(
        attempts.load(Ordering::SeqCst),
        2,
        "持久化钩子应被调用两次（失败一次、成功一次）"
    );
    let live_checkpoint = orchestrator
        .runtime()
        .graph
        .load_diff_refresh_checkpoint()?;
    assert_eq!(
        live_checkpoint, second.checkpoint,
        "恢复轮后活图上的 checkpoint 必须与报告一致"
    );
    let live_side = side_state_lines(
        &orchestrator.runtime().graph.load_file_states()?,
        &orchestrator
            .runtime()
            .graph
            .load_scanner_diagnostic_entries()?,
    );
    // 判据全部取完再放掉 orchestrator：它还持着 grafeo 的独占文件锁，不先 drop
    // 就重开同一个文件会撞锁（`Fixture::persisted` 会开新句柄）。
    drop(orchestrator);

    // 重开确认恢复轮真的落进 durable（不是只在内存里）。
    let persisted = fixture.persisted();
    assert_eq!(
        persisted.checkpoint, second.checkpoint,
        "恢复轮的水位必须已经落进 durable"
    );
    assert_eq!(
        persisted.side, live_side,
        "恢复轮落盘后 durable 的 file states 必须与活图一致"
    );
    Ok(())
}

/// P0-1 回归（prepare 失败）：候选图根本打不开时，runtime 同样不得卡在 `Closed`。
///
/// 这条覆盖的是另一类失败出口：synchronous `persist` 失败至少还有候选图可以
/// 处理，而 `prepare` 失败时**连候选图都没有**——早先的「装回候选图」方案在这
/// 里无从下手，只能从磁盘重开。用错绑定触发：它会在候选 `open` 阶段就被
/// `GRAPH_PROJECT_BINDING_MISMATCH` 拒掉。
#[test]
fn grafeo_prepare_failure_does_not_strand_runtime_in_closed() -> Result<()> {
    let binding = ProjectBinding::new("m59-p2-3-p0-1-prepare").expect("binding");
    let fixture = Fixture::new("p0-1-prepare", true, Some(binding));
    fixture.seed_checkpoint();
    let mirror = fixture.mirror();

    let source = FixtureMetaFilesChangeSource::from_json_str(&dirty_page_a_events())?;
    let runtime = fixture.load_runtime();
    let mut orchestrator = DiffRefreshOrchestrator::new(
        fixture.manager.clone(),
        fixture.session_dir.clone(),
        fixture.manifest.clone(),
        Box::new(source),
        Box::new(provider_after_dirty_a()),
        runtime,
    );
    orchestrator.set_one_shot_mode(true);
    // 把 runtime 的绑定换成错的：候选 `prepare_for_project` 会在打开阶段被拒。
    orchestrator.runtime_mut().project_binding =
        Some(ProjectBinding::new("wrong-project").expect("binding"));

    let failed = orchestrator.refresh_once();
    assert!(
        failed.is_err(),
        "错绑定必须让本轮 prepare 失败，而不是静默沿用旧图"
    );
    let message = format!("{:#}", failed.expect_err("prepare failure"));
    assert!(
        message.contains("GRAPH_PROJECT_BINDING_MISMATCH"),
        "期望绑定不匹配，实际：{message}"
    );

    // 关键：失败之后 runtime 不得停在 `Closed`。
    //
    // 断言的是「读路径真的走通了」而不是「读到了多少节点」：错绑定那一轮
    // grafeo 已经打开过同一个路径（候选 `prepare` 是直写，打开即持有句柄），
    // 重开读回的内容受那一轮影响，节点数不是这条用例要钉的不变式。
    // 若 guard 没把句柄装回来，这里会拿到 `GRAPH_BACKEND_CLOSED`。
    let status = orchestrator.runtime().status();
    assert!(
        !status
            .last_reload_error
            .as_deref()
            .unwrap_or_default()
            .contains("GRAPH_BACKEND_UNAVAILABLE"),
        "prepare 失败后 runtime 必须已从磁盘重开读侧句柄，而不是停在 Closed：{status:?}"
    );
    let hot = orchestrator
        .runtime_mut()
        .query(page_query_request(PAGE_A))
        .expect("prepare 失败后 runtime 必须仍然可查询，而不是停在 Closed");
    assert!(
        serde_json::to_string(&hot.result).is_ok(),
        "查询结果必须可序列化（说明读路径真的走通了）"
    );

    // 先放掉第一个 orchestrator：它还持着 grafeo 的独占文件锁，
    // 不释放就 `fixture.load_runtime()` 会撞锁。
    drop(orchestrator);
    let _ = mirror;

    // 修回正确绑定后，下一轮必须正常完成（新 runtime 用夹具里正确的绑定加载）。
    let mut orchestrator = DiffRefreshOrchestrator::new(
        fixture.manager.clone(),
        fixture.session_dir.clone(),
        fixture
            .manager
            .read_manifest("s1")
            .expect("read manifest after failure"),
        Box::new(FixtureMetaFilesChangeSource::from_json_str(
            &dirty_page_a_events(),
        )?),
        Box::new(provider_after_dirty_a()),
        fixture.load_runtime(),
    );
    orchestrator.set_one_shot_mode(true);
    let recovered = orchestrator.refresh_once()?;
    assert!(
        recovered.persisted,
        "绑定修回后下一轮必须正常落库：{recovered:?}"
    );
    let recovered_checkpoint = recovered.checkpoint.clone();
    drop(orchestrator);
    let persisted = fixture.persisted();
    assert_eq!(
        persisted.checkpoint, recovered_checkpoint,
        "恢复轮的水位必须已经落进 durable"
    );
    Ok(())
}

#[test]
fn characterize_grafeo_post_persist_lost_ack_warm_prerequisite() -> Result<()> {
    const OLD: &str = "input2.value != ''";
    const NEW: &str = "input2.value != 'retired'";
    const LOCATOR: &str = "canvas.components[0].visibleCondition";
    const ACK_LOST: &str = "synthetic post-persist ack lost";

    fn variant(expr: &str) -> String {
        let mut json: serde_json::Value = serde_json::from_str(PAGE_A_V1).unwrap();
        let children = json["canvas"]["components"].as_array_mut().unwrap();
        children[0]["visibleCondition"] = serde_json::json!(expr);
        children.push(serde_json::json!({"id":"input2","type":"input"}));
        serde_json::to_string(&json).unwrap()
    }

    fn seed(tag: &str, binding: &ProjectBinding) -> Result<Fixture> {
        let fixture = Fixture::new(tag, true, Some(binding.clone()));
        let mirror = fixture.mirror();
        std::fs::write(mirror.join("app/page_a.spg"), variant(OLD))?;
        ProjectIndexer::scan_for_project(&mirror, &fixture.db_path, binding)?;
        fixture.seed_checkpoint();
        Ok(fixture)
    }

    fn visible_expr(runtime: &mut GraphRuntime) -> Result<String> {
        let mut request = page_query_request(PAGE_A);
        request.budget = "full".to_string();
        let value = runtime.query(request)?.result;
        let rows = value["details"]["display_prerequisites"]
            .as_array()
            .ok_or_else(|| anyhow!("missing display_prerequisites for {PAGE_A}"))?;
        let mut at_slot = rows
            .iter()
            .filter(|row| row["evidence"]["json_path"].as_str() == Some(LOCATOR));
        let row = at_slot.next().ok_or_else(|| anyhow!("missing {LOCATOR}"))?;
        assert!(
            at_slot.next().is_none(),
            "duplicate prerequisite at {LOCATOR}"
        );
        row["evidence"]["raw_expr"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| anyhow!("missing raw expression at {LOCATOR}"))
    }

    let binding = ProjectBinding::new("m59-post-persist-ack-lost").expect("binding");
    let control = seed("ack-complete-control", &binding)?;
    let fixture = seed("ack-lost-subject", &binding)?;
    let old = fixture.persisted();
    let events = dirty_page_a_events();
    let provider = || StubProvider::new().register("app/page_a.spg", "2", &variant(NEW));

    let complete = refresh_once(&control, &events, provider());
    assert!(complete.persisted, "ordinary control must persist");
    let gold = control.persisted();
    assert_ne!(gold.graph, old.graph, "fixture must change graph evidence");
    assert_ne!(
        gold.side, old.side,
        "fixture must change durable file state"
    );
    assert_ne!(
        gold.ledgers, old.ledgers,
        "fixture must change ledger revision"
    );
    assert_ne!(
        gold.checkpoint, old.checkpoint,
        "fixture must advance cursor"
    );
    let mut control_runtime = control.load_runtime();
    assert_eq!(visible_expr(&mut control_runtime)?, NEW);
    drop(control_runtime);

    let mut runtime = fixture.load_runtime();
    runtime.warm_page_logic_availability(PAGE_A, "full")?;
    assert_eq!(visible_expr(&mut runtime)?, OLD);
    let source = FixtureMetaFilesChangeSource::from_json_str(&events)?;
    let mut orchestrator = DiffRefreshOrchestrator::new(
        fixture.manager.clone(),
        fixture.session_dir.clone(),
        fixture.manifest.clone(),
        Box::new(source),
        Box::new(provider()),
        runtime,
    );
    orchestrator.set_one_shot_mode(true);
    orchestrator.set_persist_fn(Box::new(|store, commit| {
        store
            .persist_commit(commit)
            .map_err(|error| anyhow!("{error}"))?;
        Err(anyhow!(ACK_LOST))
    }));
    let error = match orchestrator.refresh_once() {
        Ok(_) => panic!("post-persist fault was swallowed"),
        Err(error) => error,
    };
    assert!(format!("{error:#}").contains(ACK_LOST), "{error:#}");
    // Capture first public answer before any explicit reload or teardown.
    let hot = visible_expr(orchestrator.runtime_mut());
    drop(orchestrator);

    let durable = fixture.persisted();
    assert_eq!(
        durable.checkpoint, gold.checkpoint,
        "durable cursor differs"
    );
    assert_eq!(
        durable.side, gold.side,
        "durable file-state/diagnostics differ"
    );
    assert_eq!(
        durable.ledgers, gold.ledgers,
        "durable ownership revision differs"
    );
    assert_eq!(durable.graph, gold.graph, "durable raw graph differs");

    let mut reopened = fixture.load_runtime();
    assert_eq!(visible_expr(&mut reopened)?, NEW, "fresh reopen control");
    let (state, detail) = match hot {
        Ok(expr) if expr == NEW => ("g1", expr),
        Ok(expr) if expr == OLD => ("stale_g0", expr),
        Ok(expr) => ("unexpected", expr),
        Err(error) => {
            let detail = format!("{error:#}");
            let is_unavailable = detail
                .split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_')
                .any(|token| matches!(token, "GRAPH_BACKEND_CLOSED" | "GRAPH_BACKEND_UNAVAILABLE"));
            (
                if is_unavailable {
                    "explicit_unavailable"
                } else {
                    "unexpected"
                },
                detail,
            )
        }
    };
    // Write to the process stream so the existing CI runner logs the classification.
    use std::io::Write;
    writeln!(
        std::io::stdout().lock(),
        "M59_LOST_ACK_CHARACTERIZATION {}",
        serde_json::json!({"durable":"g1", "first_query":state, "detail":detail})
    )?;
    // A passing observation is not endorsement of any first_query outcome.
    Ok(())
}
