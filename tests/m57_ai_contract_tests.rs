#![cfg(feature = "cli-local")]
//! M57-0：为后续 Small Language Model 测评固定 diff-refresh 机器契约。
//!
//! 这些测试先于实现提交，用来锁定报告版本、报告类型与 persist 成本报告
//! 必须同时出现在 one-shot/stdio 可消费结果中的边界。

use metadata_checker::diff_refresh::{
    DIFF_REFRESH_REPORT_SCHEMA_VERSION, DiffRefreshReport, DiffRefreshTiming,
};
use metadata_checker::graph_store::{BackendPersistFacts, PersistReport, V2ShadowState};
use metadata_checker::query::PageDependencyIndexCoverage;
use metadata_checker::session::RefreshScope;

/// 报告必须携带稳定版本、类型和真实 PersistReport，不能只靠 change_count 判断刷新是否落盘。
#[test]
fn m57_diff_refresh_report_has_machine_contract_fields() {
    let report = DiffRefreshReport {
        schema_version: DIFF_REFRESH_REPORT_SCHEMA_VERSION.to_string(),
        kind: "DiffRefresh".to_string(),
        scope: RefreshScope::default(),
        change_count: 1,
        invalidated_pages: vec!["page:app/page.spg".to_string()],
        warm_failures: Vec::new(),
        parse_failures: Vec::new(),
        ownership_conflicts: Vec::new(),
        persisted: true,
        pending_dirty_total: 0,
        checkpoint: None,
        last_poll_at: 1000,
        page_dep_index_coverage: PageDependencyIndexCoverage::Full,
        persist_report: Some(PersistReport {
            dirty_nodes: 1,
            dirty_edges: 2,
            changed_file_states: 1,
            commit_ms: 3,
            full_rewrite: false,
            backend_facts: Some(BackendPersistFacts {
                bytes_written: 128,
                v2_shadow_state: V2ShadowState::Stale,
            }),
        }),
        timing: DiffRefreshTiming::default(),
    };

    let value = serde_json::to_value(report).expect("serialize diff refresh report");
    // C-P1-4：`bytes_written` / `v2_shadow_state` 移进 `backend_facts` 是破坏性形状
    // 变更，版本号必须一起跳——否则按 1.0 读顶层字段的调用方会静默拿到 `null`。
    assert_eq!(value["schema_version"].as_str(), Some("1.1"));
    assert_eq!(DIFF_REFRESH_REPORT_SCHEMA_VERSION, "1.1");
    assert_eq!(value["kind"].as_str(), Some("DiffRefresh"));
    assert_eq!(value["persist_report"]["dirty_nodes"].as_u64(), Some(1));
    assert_eq!(value["persisted"].as_bool(), Some(true));
    assert_eq!(value["pending_dirty_total"].as_u64(), Some(0));
    assert_eq!(
        value["persist_report"]["full_rewrite"].as_bool(),
        Some(false)
    );
}

/// `persist_report.backend_facts` 的形状必须能被调用方按后端分流：
/// redb 下是对象（带 `bytes_written` / `v2_shadow_state`），grafeo 下是 `null`。
///
/// 这两条是 1.1 契约的全部意义所在，少了任何一条，版本号跳了就只是个数字。
#[test]
fn m57_persist_report_backend_facts_shape_is_per_backend() {
    let redb = PersistReport::with_redb_facts(
        3,
        4,
        1,
        7,
        false,
        512,
        metadata_checker::graph_store::V2ShadowState::Current,
    );
    let value = serde_json::to_value(&redb).expect("serialize redb persist report");
    assert_eq!(
        value["backend_facts"]["bytes_written"].as_u64(),
        Some(512),
        "redb 下 backend_facts 必须是对象且带 bytes_written"
    );
    assert_eq!(
        value["backend_facts"]["v2_shadow_state"].as_str(),
        Some("current"),
        "redb 下 backend_facts 必须带 v2_shadow_state"
    );
    // 1.0 的顶层字段必须真的搬走了，不能两份并存（并存会让「旧形状还能读」的
    // 错觉延续到下一个版本）。
    assert!(
        value.get("bytes_written").is_none(),
        "1.1 起顶层不得再有 bytes_written：{value}"
    );
    assert!(
        value.get("v2_shadow_state").is_none(),
        "1.1 起顶层不得再有 v2_shadow_state：{value}"
    );

    let grafeo = PersistReport::without_backend_facts(3, 4, 1, 7, true);
    let value = serde_json::to_value(&grafeo).expect("serialize grafeo persist report");
    assert_eq!(
        value["backend_facts"],
        serde_json::Value::Null,
        "grafeo 下 backend_facts 必须是 null（不是 0，也不是空对象）：{value}"
    );
    assert!(
        value.get("bytes_written").is_none(),
        "grafeo 也不得在顶层出现 bytes_written：{value}"
    );
}
