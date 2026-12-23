#![cfg(feature = "cli-local")]

//! M59-2 A1 接线回归：旧 target 必须在**生产查询链路**上显式解析。
//!
//! approved plan（2026-09-06-m59-grafeo-implementation-plan.md:25-32）要求
//! 「旧 target 显式解析，歧义诊断」与 A1/A4 配套发布。`resolve_node_target`
//! 已就绪但此前**没有任何生产调用方**：`runtime.rs` 把 `request.target` 原样
//! 交给 `build_query_model_output`，后者 `get_node` 精确查表。
//!
//! 新页面局部身份启用后：
//! - 裸 `model:data/tables/orders.tbl` 在只有页面局部模型时 ⇒ 精确查表落空（missing）；
//! - 图中同时存在物理 `model:data/tables/orders.tbl` 与局部 `model:app/a.spg|orders` 时 ⇒
//!   精确查表**静默命中物理模型**，跨页/跨形态同名的事实被吞掉且不报歧义。
//!
//! 本文件钉住生产入口（`GraphRuntime::query` 的 `QueryModel` 命令）的独立预期，
//! 不直接测 resolver helper。

use metadata_checker::graph::NodeType;
use metadata_checker::graph_store::GraphReadStore;
use metadata_checker::ownership::ProjectBinding;
use metadata_checker::runtime::{GraphRuntime, RuntimeMode, RuntimeQueryRequest};
use metadata_checker::scanner::indexer::ProjectIndexer;
use std::path::{Path, PathBuf};

/// 内嵌 dataflow source：产出页面局部模型 + 其字段（供 field: kind 隔离用例）。
fn page_with_dataflow(source_id: &str, fields: &[&str]) -> String {
    let dims: Vec<_> = fields
        .iter()
        .map(|f| serde_json::json!({"name": f, "dataType": "C"}))
        .collect();
    serde_json::json!({
        "version": "4.19.7",
        "theme": "default",
        "params": [],
        "sources": [{
            "id": source_id,
            "modelType": "dataflow",
            "content": {"dimensions": dims}
        }],
        "canvas": {
            "id": "canvas",
            "type": "canvas",
            "components": [{"id": "label", "type": "text", "value": "v"}]
        }
    })
    .to_string()
}

/// 通过 `--explain` 生产入口执行查询（`field:` target 的入口）。
fn explain(runtime: &mut GraphRuntime, target: &str) -> serde_json::Value {
    let response = runtime
        .query(RuntimeQueryRequest {
            command: metadata_checker::tool_contract::ToolCommand::Explain,
            target: target.to_string(),
            budget: "normal".to_string(),
            human: false,
            intent: None,
            page_scope: None,
            depth: None,
            check_reload: false,
        })
        .expect("explain must not error");
    response.result
}

/// 建一个启用 ownership（页面局部身份）的图。
///
/// 必须用 `scan_for_project`（带 `ProjectBinding`）而不是 legacy `scan`：
/// 页面局部身份在 ownership schema 下才写入，legacy 扫描只产出全局 id。
fn build_bound_graph(tag: &str, files: &[(&str, String)]) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let root =
        std::env::temp_dir().join(format!("m59-2-target-{tag}-{nanos}-{}", std::process::id()));
    let project = root.join("project");
    std::fs::create_dir_all(&project).expect("create project");
    for (rel, content) in files {
        let path = project.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create parent");
        }
        std::fs::write(&path, content).expect("write fixture");
    }
    let db_path = root.join("graph.redb");
    let binding = ProjectBinding::new("proj").expect("valid binding");
    ProjectIndexer::scan_for_project(&project, &db_path, &binding).expect("scan ownership graph");
    let _ = project;
    db_path
}

fn page_with_dwtable(source_id: &str, tbl_path: &str) -> String {
    serde_json::json!({
        "version": "4.19.7",
        "theme": "default",
        "params": [],
        "sources": [{"id": source_id, "modelType": "dwtable", "path": tbl_path}],
        "canvas": {
            "id": "canvas",
            "type": "canvas",
            "components": [{"id": "label", "type": "text", "value": "v"}]
        }
    })
    .to_string()
}

fn table_json(fields: &[&str]) -> String {
    let dims: Vec<_> = fields
        .iter()
        .map(|f| serde_json::json!({"name": f, "dataType": "C"}))
        .collect();
    serde_json::json!({"version": "1.0", "dimensions": dims}).to_string()
}

fn open_runtime(db_path: &Path) -> GraphRuntime {
    let binding = ProjectBinding::new("proj").expect("valid binding");
    GraphRuntime::load_with_project_dir_and_mode_for_project(
        db_path,
        None::<&Path>,
        RuntimeMode::OneShot,
        &binding,
    )
    .expect("load runtime")
}

fn model_ids(runtime: &GraphRuntime, kind: ModelKind) -> Vec<String> {
    let mut ids: Vec<String> = runtime
        .graph
        .iter_nodes()
        .expect("iter_nodes")
        .filter(|node| node.node_type == NodeType::Model)
        .filter(|node| match kind {
            ModelKind::PageLocal => node.id.contains('|'),
            ModelKind::Physical => !node.id.contains('|'),
        })
        .map(|node| node.id)
        .collect();
    ids.sort();
    ids
}

#[derive(Clone, Copy)]
enum ModelKind {
    PageLocal,
    Physical,
}

fn query_model(runtime: &mut GraphRuntime, target: &str) -> serde_json::Value {
    let response = runtime
        .query(RuntimeQueryRequest {
            command: metadata_checker::tool_contract::ToolCommand::QueryModel,
            target: target.to_string(),
            budget: "normal".to_string(),
            human: false,
            intent: None,
            page_scope: None,
            depth: None,
            check_reload: false,
        })
        .expect("query_model must not error");
    response.result
}

/// 通过共享 stdio 入口执行 query_model：验证 stdio 与 CLI/runtime 同一套解析。
fn stdio_query_model(runtime: &mut GraphRuntime, target: &str) -> serde_json::Value {
    let line = serde_json::json!({
        "request_id": "req-1",
        "command": "query_model",
        "target": target,
    })
    .to_string();
    let response = metadata_checker::stdio_server::dispatch_stdio_line(runtime, &line);
    serde_json::to_value(&response).expect("serialize stdio response")
}

/// 通过 `--explain-condition` 生产入口执行查询。
///
/// 这是 `--explain` 路由展开出的**补充调用**（route.rs:122，
/// `merge_key = "condition_facts"`），也是 `--explain-condition` 旧动词的入口。
fn explain_condition(runtime: &mut GraphRuntime, target: &str) -> serde_json::Value {
    let response = runtime
        .query(RuntimeQueryRequest {
            command: metadata_checker::tool_contract::ToolCommand::ExplainCondition,
            target: target.to_string(),
            budget: "normal".to_string(),
            human: false,
            intent: None,
            page_scope: None,
            depth: None,
            check_reload: false,
        })
        .expect("explain_condition must not error");
    response.result
}

/// 通过 `--context` 生产入口执行查询。
fn context(runtime: &mut GraphRuntime, target: &str) -> serde_json::Value {
    let response = runtime
        .query(RuntimeQueryRequest {
            command: metadata_checker::tool_contract::ToolCommand::Context,
            target: target.to_string(),
            budget: "normal".to_string(),
            human: false,
            intent: None,
            page_scope: None,
            depth: Some(1),
            check_reload: false,
        })
        .expect("context must not error");
    response.result
}

fn diagnostic_codes(result: &serde_json::Value) -> Vec<String> {
    result
        .get("diagnostics")
        .and_then(|value| value.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.get("code").and_then(|code| code.as_str()))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// 裸旧 target 在只有页面局部模型时：必须解析到那个唯一局部节点，而不是报 missing。
///
/// source id 取 `ordersView`、物理表叫 `orders`——这样图里只有一个叫
/// `ordersView` 的模型（页面局部），没有任何同名的物理模型，正是「精确
/// get_node 必然落空」的场景。
#[test]
fn bare_target_with_single_page_local_model_resolves() {
    let db_path = build_bound_graph(
        "single-local",
        &[
            (
                "app/a.spg",
                page_with_dwtable("ordersView", "$DATA:/orders.tbl"),
            ),
            ("data/tables/orders.tbl", table_json(&["order_id"])),
        ],
    );
    let mut runtime = open_runtime(&db_path);
    let locals = model_ids(&runtime, ModelKind::PageLocal);
    assert_eq!(
        locals,
        vec!["model:app/a.spg|ordersView".to_string()],
        "前置失败：图中应只有一个页面局部模型"
    );
    assert!(
        !model_ids(&runtime, ModelKind::Physical)
            .iter()
            .any(|id| id == "model:ordersView"),
        "前置失败：不得存在同名物理模型，否则测的不是「只有局部」场景"
    );

    let result = query_model(&mut runtime, "model:ordersView");
    let codes = diagnostic_codes(&result);
    assert!(
        !codes.contains(&"TARGET_NOT_FOUND".to_string()),
        "唯一局部命中时不得报 TARGET_NOT_FOUND：{codes:?}"
    );
    assert_eq!(
        result.get("query_target").and_then(|v| v.as_str()),
        Some("model:app/a.spg|ordersView"),
        "唯一局部命中必须解析到该局部节点并如实回报解析后的 target：{:?}",
        result.get("query_target")
    );
}

/// 跨页同名：两个页面各有一个同名局部模型。裸 target 必须报歧义，
/// 不得静默挑一个（更不能报 missing）。
#[test]
fn bare_target_with_same_local_name_on_two_pages_is_ambiguous() {
    let db_path = build_bound_graph(
        "two-pages",
        &[
            (
                "app/a.spg",
                page_with_dwtable("ordersView", "$DATA:/orders.tbl"),
            ),
            (
                "app/b.spg",
                page_with_dwtable("ordersView", "$DATA:/orders.tbl"),
            ),
            ("data/tables/orders.tbl", table_json(&["order_id"])),
        ],
    );
    let mut runtime = open_runtime(&db_path);
    let locals = model_ids(&runtime, ModelKind::PageLocal);
    assert_eq!(
        locals.len(),
        2,
        "前置失败：需要两个页面局部同名模型，实际 {locals:?}"
    );

    let result = query_model(&mut runtime, "model:ordersView");
    let codes = diagnostic_codes(&result);
    assert!(
        codes.iter().any(|code| code == "AMBIGUOUS_TARGET"),
        "跨页同名必须报 AMBIGUOUS_TARGET 而不是静默挑一个：{codes:?}"
    );
    let candidates = result
        .get("details")
        .and_then(|details| details.get("candidate_targets"))
        .and_then(|value| value.as_array())
        .cloned()
        .unwrap_or_default();
    assert!(
        candidates.len() >= 2,
        "歧义必须交回全部候选（≥2），实际 {}：{candidates:?}",
        candidates.len()
    );
    let ids: Vec<String> = candidates
        .iter()
        .filter_map(|item| item.get("id").and_then(|id| id.as_str()))
        .map(str::to_string)
        .collect();
    for local in &locals {
        assert!(ids.contains(local), "候选中必须包含 {local}：{ids:?}");
    }
}

/// scoped 精确命中：`<kind>:<PAGE>|<local>` 必须直接命中且无歧义诊断。
#[test]
fn scoped_target_hits_exactly_without_ambiguity() {
    let db_path = build_bound_graph(
        "scoped",
        &[
            (
                "app/a.spg",
                page_with_dwtable("orders", "$DATA:/orders.tbl"),
            ),
            (
                "app/b.spg",
                page_with_dwtable("orders", "$DATA:/orders.tbl"),
            ),
            ("data/tables/orders.tbl", table_json(&["order_id"])),
        ],
    );
    let mut runtime = open_runtime(&db_path);
    let scoped = model_ids(&runtime, ModelKind::PageLocal);
    let target = scoped
        .iter()
        .find(|id| id.starts_with("model:app/a.spg|"))
        .cloned()
        .unwrap_or_else(|| panic!("前置失败：需要 app/a.spg 的页面局部模型，实际 {scoped:?}"));

    let result = query_model(&mut runtime, &target);
    let codes = diagnostic_codes(&result);
    assert!(
        !codes.iter().any(|code| code == "AMBIGUOUS_TARGET"),
        "scoped 精确命中不得报歧义：{codes:?}"
    );
    assert!(
        !codes.contains(&"TARGET_NOT_FOUND".to_string()),
        "scoped 精确命中的 id 必须存在：{codes:?}"
    );
    assert_eq!(
        result.get("query_target").and_then(|v| v.as_str()),
        Some(target.as_str())
    );
}

/// 局部与物理同名：图里同时有 Physical `model:data/tables/orders.tbl` 与页面局部
/// `model:app/a.spg|orders`。裸 target 必须报歧义，不得静默命中物理模型。
#[test]
fn bare_target_matching_both_local_and_physical_is_ambiguous() {
    let db_path = build_bound_graph(
        "local-and-physical",
        &[
            (
                "app/a.spg",
                page_with_dwtable("orders", "$DATA:/orders.tbl"),
            ),
            ("data/tables/orders.tbl", table_json(&["order_id"])),
        ],
    );
    let mut runtime = open_runtime(&db_path);
    let physical = model_ids(&runtime, ModelKind::Physical);
    let locals = model_ids(&runtime, ModelKind::PageLocal);

    assert!(
        physical
            .iter()
            .any(|id| id == "model:data/tables/orders.tbl")
            && !locals.is_empty(),
        "前置失败：需要同名的物理模型与页面局部模型同时存在（physical={physical:?}, local={locals:?}）"
    );

    let result = query_model(&mut runtime, "model:orders");
    let codes = diagnostic_codes(&result);
    assert!(
        codes.iter().any(|code| code == "AMBIGUOUS_TARGET"),
        "局部与物理同名必须报 AMBIGUOUS_TARGET，不得静默命中物理模型：{codes:?}"
    );
}

/// field 与 model 的 kind 隔离：同名 `ordersView` 的局部字段与局部模型互不干扰，
/// 裸 `field:` 只匹配 Field 节点，裸 `model:` 只匹配 Model 节点。
///
/// `--explain` 是 `field:` target 的生产入口，与 `--query-model` 共用同一套解析。
#[test]
fn field_and_model_kinds_do_not_cross_match() {
    let db_path = build_bound_graph(
        "kind-isolation",
        &[
            ("app/a.spg", page_with_dataflow("ordersView", &["order_id"])),
            ("data/tables/orders.tbl", table_json(&["order_id"])),
        ],
    );
    let mut runtime = open_runtime(&db_path);

    let model_ids: Vec<String> = runtime
        .graph
        .iter_nodes()
        .expect("iter_nodes")
        .filter(|node| node.node_type == NodeType::Model && node.id.contains('|'))
        .map(|node| node.id)
        .collect();
    let field_ids: Vec<String> = runtime
        .graph
        .iter_nodes()
        .expect("iter_nodes")
        .filter(|node| node.node_type == NodeType::Field && node.id.contains('|'))
        .map(|node| node.id)
        .collect();
    assert!(
        model_ids
            .iter()
            .any(|id| id == "model:app/a.spg|ordersView"),
        "前置失败：需要页面局部模型，实际 {model_ids:?}"
    );
    assert!(
        field_ids
            .iter()
            .any(|id| id == "field:app/a.spg|ordersView.order_id"),
        "前置失败：需要页面局部字段，实际 {field_ids:?}"
    );

    // 裸 `field:ordersView.order_id` 必须解析到 Field 节点，不得被同名 Model 干扰
    let field_result = explain(&mut runtime, "field:ordersView.order_id");
    assert_eq!(
        field_result.get("query_target").and_then(|v| v.as_str()),
        Some("field:app/a.spg|ordersView.order_id"),
        "裸 field: 必须只匹配 Field 节点：{:?}",
        field_result.get("query_target")
    );

    // 裸 `model:ordersView` 必须解析到 Model 节点，不得落到同名字段
    let model_result = query_model(&mut runtime, "model:ordersView");
    assert_eq!(
        model_result.get("query_target").and_then(|v| v.as_str()),
        Some("model:app/a.spg|ordersView"),
        "裸 model: 必须只匹配 Model 节点：{:?}",
        model_result.get("query_target")
    );

    // 反向隔离：用 model 的裸名去问 field 前缀，必须 missing（kind 不匹配）
    let crossed = explain(&mut runtime, "field:ordersView");
    let crossed_codes = diagnostic_codes(&crossed);
    assert!(
        crossed_codes.contains(&"TARGET_NOT_FOUND".to_string()),
        "kind 不匹配时必须报 TARGET_NOT_FOUND，不得跨 kind 命中：{crossed_codes:?}"
    );
}

/// `--explain` 路由展开出的**补充调用** `ExplainCondition` 也必须走同一套旧
/// target 解析。
///
/// 只接线 `build_explain_output` 是不够的：`route_explain` 把 `--explain`
/// 展开成 `Explain`（主）+ `ExplainCondition`（补充，merge_key=condition_facts），
/// 后者此前仍做精确 `get_node`。裸 `field:` 在页面局部身份启用后会在这里
/// 报 TARGET_NOT_FOUND，于是 `--explain` 的补充块静默缺失——主调用有答案，
/// 条件成因却永远是「查不到」。
#[test]
fn explain_condition_supplement_resolves_bare_legacy_target() {
    let db_path = build_bound_graph(
        "explain-condition",
        &[
            ("app/a.spg", page_with_dataflow("ordersView", &["order_id"])),
            ("data/tables/orders.tbl", table_json(&["order_id"])),
        ],
    );
    let mut runtime = open_runtime(&db_path);

    let result = explain_condition(&mut runtime, "field:ordersView.order_id");
    let codes = diagnostic_codes(&result);
    assert!(
        !codes.contains(&"TARGET_NOT_FOUND".to_string()),
        "ExplainCondition 必须解析裸 field: 旧 target，不得报 TARGET_NOT_FOUND：{codes:?}"
    );
    assert_eq!(
        result.get("query_target").and_then(|v| v.as_str()),
        Some("field:app/a.spg|ordersView.order_id"),
        "ExplainCondition 必须解析到唯一的页面局部字段并如实回报：{:?}",
        result.get("query_target")
    );
}

/// `--context`（`--explain --depth N` 展开出的补充调用）同样不得绕过解析。
#[test]
fn context_supplement_resolves_bare_legacy_target() {
    let db_path = build_bound_graph(
        "context-supplement",
        &[
            (
                "app/a.spg",
                page_with_dwtable("ordersView", "$DATA:/orders.tbl"),
            ),
            ("data/tables/orders.tbl", table_json(&["order_id"])),
        ],
    );
    let mut runtime = open_runtime(&db_path);

    let result = context(&mut runtime, "model:ordersView");
    let codes = diagnostic_codes(&result);
    assert!(
        !codes.contains(&"TARGET_NOT_FOUND".to_string()),
        "Context 必须解析裸 model: 旧 target，不得报 TARGET_NOT_FOUND：{codes:?}"
    );
    assert_eq!(
        result.get("query_target").and_then(|v| v.as_str()),
        Some("model:app/a.spg|ordersView"),
        "Context 必须解析到唯一的页面局部模型并如实回报：{:?}",
        result.get("query_target")
    );
}

/// 跨页同名时，补充调用也必须报歧义，而不是静默挑一个或报 missing。
#[test]
fn explain_condition_supplement_reports_ambiguity() {
    let db_path = build_bound_graph(
        "explain-condition-ambiguous",
        &[
            ("app/a.spg", page_with_dataflow("ordersView", &["order_id"])),
            ("app/b.spg", page_with_dataflow("ordersView", &["order_id"])),
            ("data/tables/orders.tbl", table_json(&["order_id"])),
        ],
    );
    let mut runtime = open_runtime(&db_path);

    let result = explain_condition(&mut runtime, "field:ordersView.order_id");
    let codes = diagnostic_codes(&result);
    assert!(
        codes.iter().any(|code| code == "AMBIGUOUS_TARGET"),
        "ExplainCondition 遇到跨页同名必须报 AMBIGUOUS_TARGET：{codes:?}"
    );
}

/// `TARGET_NOT_FOUND` 的补救建议必须是**按 target 种类**、且**真能搜到东西**的命令。
///
/// 此前建议由 `OutputKind` 推出：`--context model:X` 落到 `_ => --find-page`，
/// `--explain field:X` 落到 `--find-component`——都按错误的节点类型去搜。而且关键词
/// 用的是完整 target（`model:ordersView`），而 `find_nodes` 是拿关键词匹配
/// `id`/`name`/`path` 的子串，带前缀的串从不是任何 id 的子串，照抄必然空手。
/// 独立预期：`--context model:<唯一局部名>` 与 `--query-model model:<不存在名>`
/// 都必须给出 `--find-model`，且关键词是去掉前缀的裸名。
#[test]
fn target_not_found_suggests_find_command_matching_target_kind() {
    let db_path = build_bound_graph(
        "not-found-suggestion",
        &[
            (
                "app/a.spg",
                page_with_dwtable("ordersView", "$DATA:/orders.tbl"),
            ),
            ("data/tables/orders.tbl", table_json(&["order_id"])),
        ],
    );
    let mut runtime = open_runtime(&db_path);

    // --context 是 OutputKind::Context（旧代码落 `_ => --find-page`）
    let context_result = context(&mut runtime, "model:definitelyMissing");
    let context_queries: Vec<String> = context_result
        .get("next_queries")
        .and_then(|value| value.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    assert!(
        context_queries.iter().any(|q| q.contains("--find-model")),
        "Context 的 TARGET_NOT_FOUND 必须建议 --find-model（按 model: 前缀），实际 {context_queries:?}"
    );
    assert!(
        !context_queries.iter().any(|q| q.contains("--find-page")),
        "model: target 不得建议 --find-page，实际 {context_queries:?}"
    );
    assert!(
        context_queries
            .iter()
            .any(|q| q.contains("definitelyMissing") && !q.contains("model:definitelyMissing")),
        "建议的关键词必须去掉前缀，否则 --find-model 匹配不到任何 id，实际 {context_queries:?}"
    );

    // --explain 是 OutputKind::Explain（旧代码落 --find-component，对 field: 也是错的）
    let explain_result = explain(&mut runtime, "field:definitelyMissing.col");
    let explain_queries: Vec<String> = explain_result
        .get("next_queries")
        .and_then(|value| value.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    assert!(
        explain_queries.iter().any(|q| q.contains("--find-model")),
        "field: target 必须建议 --find-model（字段按所属模型定位），实际 {explain_queries:?}"
    );
    assert!(
        !explain_queries
            .iter()
            .any(|q| q.contains("--find-component")),
        "field: target 不得建议 --find-component，实际 {explain_queries:?}"
    );
}

/// 路由层在 runtime 之前就把**大多数**裸 target 归一成 scoped id，这决定了
/// 「一次 `--explain` 展开的三条调用各扫一遍整图」的真实暴露面。
///
/// 实测（`normalize_prefixed_target`，候选只放真实节点 id）：
/// - 裸 `model:ordersView` → `Resolved(model:app/a.spg|ordersView)` ⇒ runtime 收到
///   带 `|` 的 id，走精确查表，**零整图扫描**；
/// - 裸 `field:ordersView.order_id` → `Resolved(field:app/a.spg|ordersView.order_id)`，
///   同上；
/// - scoped id 本身 → `Exact`，零扫描。
///
/// 因此 runtime 侧的整图解析只在路由层**没能归一**时发生：target 已是真实物理 id
/// （`Exact` 直通，但 runtime 仍须查「有没有同名局部节点」才能判歧义），或归一落空
/// （`NotFound`）。后者已由 `execute_resolved_target` 的补充调用跳过覆盖。
#[test]
fn route_layer_normalizes_bare_targets_before_runtime() {
    use metadata_checker::route::PrefixedTargetResolution;

    // 只放真实节点 id，不放 target 自身——否则必然自匹配成 Exact，探针失效
    let real_ids = [
        "field:app/a.spg|ordersView.order_id",
        "model:app/a.spg|ordersView",
        "page:app/a.spg",
    ];

    match metadata_checker::route::normalize_prefixed_target(
        "model:ordersView",
        real_ids.iter().copied(),
    ) {
        PrefixedTargetResolution::Resolved { target, .. } => assert_eq!(
            target, "model:app/a.spg|ordersView",
            "裸局部模型名必须被路由层归一到 scoped id（runtime 随后零扫描）"
        ),
        other => panic!("预期 Resolved，实际 {other:?}"),
    }

    match metadata_checker::route::normalize_prefixed_target(
        "field:ordersView.order_id",
        real_ids.iter().copied(),
    ) {
        PrefixedTargetResolution::Resolved { target, .. } => assert_eq!(
            target, "field:app/a.spg|ordersView.order_id",
            "裸局部字段名必须被路由层归一到 scoped id"
        ),
        other => panic!("预期 Resolved，实际 {other:?}"),
    }

    match metadata_checker::route::normalize_prefixed_target(
        "model:app/a.spg|ordersView",
        real_ids.iter().copied(),
    ) {
        PrefixedTargetResolution::Exact => {}
        other => panic!("scoped id 本身就是真实 id，应为 Exact，实际 {other:?}"),
    }
}

/// `--relations model:<裸名>` 的**补充调用** `QueryDataflow` 必须与主调用 `QueryModel`
/// 对同一个 target 给出同一个定位结论。
///
/// 这条钉住一个真实的分歧：`build_query_dataflow_output` 此前直接精确 `get_node`，
/// 不做旧 target 解析。于是当裸 `model:orders` 同时匹配页面局部与物理模型时——
/// 主调用如实报 `AMBIGUOUS_TARGET`，补充调用却**静默命中物理模型**并返回它的
/// DataFlow 子图。同一个 target、同一条命令，两个子调用给出互相矛盾的定位结论，
/// 而且矛盾的那一半恰好是「静默挑一个」——正是 M59-2 A1 要消灭的行为。
#[test]
fn dataflow_supplement_agrees_with_primary_on_ambiguous_target() {
    let db_path = build_bound_graph(
        "dataflow-agreement",
        &[
            (
                "app/a.spg",
                page_with_dwtable("orders", "$DATA:/orders.tbl"),
            ),
            ("data/tables/orders.tbl", table_json(&["order_id"])),
        ],
    );
    let binding = ProjectBinding::new("proj").expect("valid binding");
    let graph =
        metadata_checker::graph_redb::GraphDB::open_readonly_with_ownership(&db_path, &binding)
            .expect("open graph");

    // 前置：裸 `model:orders` 必须同时匹配局部与物理，才是歧义场景
    let local = "model:app/a.spg|orders";
    let physical = "model:data/tables/orders.tbl";
    let bare = "model:orders";
    assert!(
        GraphReadStore::get_node(&graph, local)
            .expect("get")
            .is_some(),
        "前置失败：需要页面局部模型 {local}"
    );
    assert!(
        GraphReadStore::get_node(&graph, physical)
            .expect("get")
            .is_some(),
        "前置失败：需要物理模型 {physical}"
    );

    // 主调用：如实报歧义
    let primary =
        metadata_checker::query::build_query_model_output(&graph, bare, "normal").expect("primary");
    let primary_codes = diagnostic_codes(&primary);
    assert!(
        primary_codes.iter().any(|code| code == "AMBIGUOUS_TARGET"),
        "前置失败：主调用应报 AMBIGUOUS_TARGET，实际 {primary_codes:?}"
    );

    // 补充调用：必须给出同一个结论，不得静默命中物理模型
    let supplement =
        metadata_checker::query::build_query_dataflow_output(&graph, bare).expect("supplement");
    let supplement_codes = diagnostic_codes(&supplement);
    assert!(
        supplement_codes
            .iter()
            .any(|code| code == "AMBIGUOUS_TARGET"),
        "补充调用必须与主调用同样报 AMBIGUOUS_TARGET，而不是静默命中物理模型；实际 {supplement_codes:?}"
    );
}

/// 共享 stdio 入口：query_model 走同一套旧 target 解析，不得因为入口不同而绕过。
#[test]
fn stdio_entry_uses_same_legacy_target_resolution() {
    let db_path = build_bound_graph(
        "stdio-entry",
        &[
            (
                "app/a.spg",
                page_with_dwtable("ordersView", "$DATA:/orders.tbl"),
            ),
            (
                "app/b.spg",
                page_with_dwtable("ordersView", "$DATA:/orders.tbl"),
            ),
            ("data/tables/orders.tbl", table_json(&["order_id"])),
        ],
    );
    let mut runtime = open_runtime(&db_path);

    let response = stdio_query_model(&mut runtime, "model:ordersView");
    let flat = serde_json::to_string(&response).expect("flatten response");
    assert!(
        flat.contains("AMBIGUOUS_TARGET"),
        "stdio 入口也必须报 AMBIGUOUS_TARGET，不得静默挑一个：{flat}"
    );

    let scoped = stdio_query_model(&mut runtime, "model:app/a.spg|ordersView");
    let scoped_flat = serde_json::to_string(&scoped).expect("flatten response");
    assert!(
        !scoped_flat.contains("AMBIGUOUS_TARGET"),
        "scoped 精确命中在 stdio 入口也不得报歧义：{scoped_flat}"
    );
    assert!(
        !scoped_flat.contains("TARGET_NOT_FOUND"),
        "scoped 精确命中的 id 在 stdio 入口必须存在：{scoped_flat}"
    );
}
