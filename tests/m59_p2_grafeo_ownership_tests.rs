//! M59 S2 P2-1：Grafeo `ownership` 落盘层验收。
//!
//! 本包只交付**落盘层**——项目绑定 marker 与来源账本的写入、严格校验、
//! 关闭重开恢复。`.grafeo` + ownership 的扫描编排仍 fail-closed（见
//! `m59_c2_grafeo_import_tests::ownership_scan_on_grafeo_path_fails_closed`），
//! 所以这里不假装 ownership 扫描可用，只钉住磁盘契约本身。
//!
//! 与 redb 的差别是**没有事务**（`edge + storage` 特性集下 `begin_transaction`
//! 是 `lpg` 专属），因此原子性换成了「写入顺序」：账本先写、marker 最后写。
//! 本文件的核心用例就是围绕这条顺序和「绝不补写覆盖」两条红线展开的。
//!
//! 命名口径：`G_` 前缀标记「只对 grafeo 后端成立」的断言（无事务、`IndexState`
//! 节点承载），其余是与 redb 同契约的等价断言。

#![cfg(all(feature = "cli-local", feature = "grafeo-store"))]

use metadata_checker::graph::{Edge, Node, NodeType};
use metadata_checker::graph_grafeo::GrafeoGraphStore;
use metadata_checker::graph_store::{
    GraphReadStore, GraphWriteStore, IndexCommit, IndexStateStore,
};
use metadata_checker::ownership::{
    ContributionKind, EdgeContribution, EntityContribution, FileContributionLedger, ProjectBinding,
};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

// ------------------------------------------------------------------ 夹具

/// 每个用例一个独立库路径。扩展名必须是 `.grafeo`（单文件格式）。
fn unique_db_path(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("m59-p2-{tag}-{nanos}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir.join("graph.grafeo")
}

fn binding_of(name: &str) -> ProjectBinding {
    ProjectBinding::new(name).expect("valid binding")
}

fn node_of(id: &str, origin_file: Option<&str>) -> Node {
    Node {
        id: id.to_string(),
        node_type: NodeType::Component,
        path: "app/a.spg".to_string(),
        name: format!("name-{id}"),
        meta: None,
        origin_file: origin_file.map(str::to_string),
    }
}

/// 一个来源文件的账本：一个实体定义 + 一条边事实。
fn ledger_of(origin_file: &str, revision: &str) -> FileContributionLedger {
    FileContributionLedger {
        origin_file: origin_file.to_string(),
        revision: revision.to_string(),
        entities: vec![EntityContribution {
            origin_file: origin_file.to_string(),
            node: node_of(&format!("comp:{origin_file}#root"), Some(origin_file)),
            kind: ContributionKind::Definition,
        }],
        edges: vec![EdgeContribution {
            origin_file: origin_file.to_string(),
            edge: Edge {
                from: format!("comp:{origin_file}#root"),
                to: format!("comp:{origin_file}#child"),
                edge_type: metadata_checker::graph::EdgeType::Contains,
                field_path: None,
                meta: None,
                origin_file: Some(origin_file.to_string()),
            },
        }],
    }
}

fn ledgers_of(paths: &[&str], revision: &str) -> BTreeMap<String, FileContributionLedger> {
    paths
        .iter()
        .map(|path| ((*path).to_string(), ledger_of(path, revision)))
        .collect()
}

/// 一次空提交（图与侧状态都不变），只用于把账本推上盘。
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

fn persist(store: &mut GrafeoGraphStore) {
    IndexStateStore::persist_index(store, empty_commit()).expect("persist empty commit");
}

/// 关闭后重开（同一个绑定），返回新句柄。
fn reopen(path: &Path, binding: &ProjectBinding) -> GrafeoGraphStore {
    GrafeoGraphStore::open_with_ownership(path, binding).expect("reopen with ownership")
}

/// 直接改写磁盘上某条 `IndexState` 记录的 value，用来构造「坏库」现场。
///
/// 走 `GrafeoGraphStore::test_open_raw` 而不是生产入口 `open()`：后者现在对
/// 任何带 ownership marker 的库都报 `GRAPH_PROJECT_BINDING_REQUIRED`（这正是
/// 本文件 `unbound_entries_reject_bound_database` 要钉的行为）。造坏库、读回
/// 磁盘原值这两步都必须绕过那道闸，所以测试统一走 raw 句柄。
fn force_marker_value(path: &Path, key: &str, value: Option<&str>) {
    let mut store = GrafeoGraphStore::test_open_raw(path).expect("open raw store");
    match value {
        Some(text) => store
            .test_force_state_record(key, text)
            .expect("force state record"),
        None => store
            .test_drop_state_record(key)
            .expect("drop state record"),
    }
    store.close().expect("close raw store");
}

/// 打开 raw 句柄读一条 `IndexState` 记录的磁盘原值（绕过未绑定拒载闸）。
fn raw_state_value(path: &Path, key: &str) -> Option<String> {
    let store = GrafeoGraphStore::test_open_raw(path).expect("open raw store");
    let value = store.test_state_record_value(key);
    store.close().expect("close raw store");
    value
}

/// 四个 ownership marker，顺序与 `validate_ownership_markers` 的判定顺序一致。
const MARKER_KEYS: [&str; 4] = [
    "ownership_schema_version",
    "ownership_ledger_version",
    "project_binding_schema_version",
    "project_binding",
];

// ------------------------------------------------------------------ 用例

/// 空库初始化：4 个 marker 落地、句柄自证 ownership 已启用；关闭重开仍可读。
#[test]
fn empty_store_initializes_ownership_markers_and_reopens() {
    let path = unique_db_path("init");
    let binding = binding_of("project-a");

    let store = GrafeoGraphStore::open_with_ownership(&path, &binding).expect("initialize");
    assert_eq!(
        store.ownership_enabled(),
        true,
        "初始化后句柄应自称已启用账本"
    );
    assert_eq!(store.project_binding(), Some(&binding));
    assert_eq!(
        store.ownership_ledgers(),
        Some(&BTreeMap::new()),
        "空库初始化后账本应为空表而不是 None（None 表示未启用 ownership）"
    );
    store.close().expect("close");

    // 重开：走「已有完整 marker」的严格校验分支，不补写、不重建。
    let reopened = reopen(&path, &binding);
    assert_eq!(reopened.ownership_enabled(), true);
    assert_eq!(reopened.ownership_ledgers(), Some(&BTreeMap::new()));
    reopened.close().expect("close reopened");
}

/// 只读入口不能初始化：库不存在时直接拒载，不创建文件。
#[test]
fn read_only_ownership_entry_never_initializes() {
    let path = unique_db_path("readonly-missing");
    let binding = binding_of("project-a");
    let error = match GrafeoGraphStore::open_read_only_with_ownership(&path, &binding) {
        Ok(_) => panic!("只读入口不得初始化库"),
        Err(error) => error,
    };
    assert_eq!(
        path.exists(),
        false,
        "只读入口拒载时不应留下任何文件：{error}"
    );
}

/// **负例**：未绑定入口（`open` / `open_read_only`）不许打开已绑定库。
///
/// 这是 P1-1 的核心：放行的话，普通 `--build-graph` 会往绑定库里写图而不动账本
/// （写污染），未绑定读又能把别人的库当普通图读出来（越权读）。两个入口都要挡。
///
/// 同时断言**拒载不改写磁盘**：4 个 marker 与账本原值一个字节没变——拒载不等于
/// 「顺手把库修一修」。
#[test]
fn unbound_entries_reject_bound_database() {
    let path = unique_db_path("unbound-reject");
    let binding = binding_of("project-a");

    let mut store = GrafeoGraphStore::open_with_ownership(&path, &binding).expect("initialize");
    let ledgers = ledgers_of(&["app/a.spg"], "r1");
    store
        .replace_ownership_ledgers(ledgers.clone())
        .expect("replace ledgers");
    persist(&mut store);
    store.close().expect("close");

    // 拒载前的磁盘快照（marker + 账本记录）。
    let before: Vec<Option<String>> = MARKER_KEYS
        .iter()
        .map(|key| raw_state_value(&path, key))
        .collect();
    let ledger_before = raw_state_value(&path, "origin_file:app/a.spg");

    // 写入入口：拒载。
    let error = match GrafeoGraphStore::open(&path) {
        Ok(_) => panic!("未绑定的写入入口不得打开绑定库"),
        Err(error) => error,
    };
    assert_eq!(
        error.reason_code_is("GRAPH_PROJECT_BINDING_REQUIRED"),
        true,
        "未绑定写入入口应报 GRAPH_PROJECT_BINDING_REQUIRED，实际：{error}"
    );
    assert_eq!(
        error.reason_code_is("GRAPH_PROJECT_BINDING"),
        false,
        "宽码不得命中（错误码按边界比对）：{error}"
    );

    // 只读入口：同样拒载。
    let ro_error = match GrafeoGraphStore::open_read_only(&path) {
        Ok(_) => panic!("未绑定的只读入口不得打开绑定库"),
        Err(error) => error,
    };
    assert_eq!(
        ro_error.reason_code_is("GRAPH_PROJECT_BINDING_REQUIRED"),
        true,
        "未绑定只读入口应报 GRAPH_PROJECT_BINDING_REQUIRED，实际：{ro_error}"
    );

    // 磁盘未被改动：拒载后重新读一遍 marker，与拒载前的快照逐字比对。
    let after: Vec<Option<String>> = MARKER_KEYS
        .iter()
        .map(|key| raw_state_value(&path, key))
        .collect();
    assert_eq!(after, before, "拒载不得改写 marker");
    assert_eq!(
        raw_state_value(&path, "origin_file:app/a.spg"),
        ledger_before,
        "拒载不得改写账本"
    );

    // 带绑定入口照旧能开、账本照旧读得到：拒载拦的是未绑定入口，不是库。
    let reopened = reopen(&path, &binding);
    assert_eq!(reopened.ownership_ledgers(), Some(&ledgers));
    reopened.close().expect("close");
}

/// **正例**：库上没有任何 ownership marker 时，未绑定入口照常可用。
///
/// 普通扫描与 runtime 读侧走的就是这条路，闸门不能把它们一起挡掉。
#[test]
fn unbound_entries_still_open_plain_database() {
    let path = unique_db_path("unbound-plain");

    let mut store = GrafeoGraphStore::open(&path).expect("plain open");
    store
        .upsert_node(node_of("comp:a#root", Some("a.spg")))
        .expect("upsert node");
    persist(&mut store);
    store.close().expect("close");

    let reader = GrafeoGraphStore::open_read_only(&path).expect("plain read-only open");
    assert_eq!(reader.node_count().expect("count"), 1);
    assert_eq!(reader.ownership_enabled(), false);
    assert_eq!(reader.ownership_ledgers(), None, "未启用时账本必须是 None");
    assert_eq!(reader.project_binding(), None);
    reader.close().expect("close reader");

    let reopened = GrafeoGraphStore::open(&path).expect("plain reopen");
    assert_eq!(reopened.node_count().expect("count"), 1);
    reopened.close().expect("close reopened");
}

/// 闸门判据是「任一 marker 存在」，残缺 marker 也在内。
///
/// 残缺 marker 正说明这个库处在 ownership 状态机里，交给未绑定路径「顺手修
/// 一下」只会把可诊断的坏库洗成看不出来的坏库：要么 STALE（要求重建），要么
/// REQUIRED（要求带绑定打开），不能是「打开成功、悄悄当普通库用」。
#[test]
fn unbound_entries_reject_even_partial_markers() {
    for (label, key, remaining) in [
        ("only-ownership-schema", "ownership_schema_version", "2"),
        (
            "only-project-binding-schema",
            "project_binding_schema_version",
            "1",
        ),
    ] {
        let path = unique_db_path(label);
        GrafeoGraphStore::open(&path)
            .expect("create empty")
            .close()
            .expect("close");
        force_marker_value(&path, key, Some(remaining));

        let error = match GrafeoGraphStore::open(&path) {
            Ok(_) => panic!("{label}: 残缺 marker 也必须拒载未绑定入口"),
            Err(error) => error,
        };
        assert_eq!(
            error.reason_code_is("GRAPH_PROJECT_BINDING_REQUIRED"),
            true,
            "{label}: 实际：{error}"
        );
        assert_eq!(
            raw_state_value(&path, key),
            Some(remaining.to_string()),
            "{label}: 拒载不得补写或删除 marker"
        );
    }
}

/// 双 marker 校验：4 个 marker 必须同时是当前版本，改掉任意一个都拒载。
///
/// 这组用例覆盖「错误版本」与「半 marker」两类红线；每次改完都断言**库内容
/// 未被修补**（marker 仍是改坏后的值），钉住「只校验、绝不补写覆盖」。
#[test]
fn every_marker_is_checked_and_never_repaired() {
    // (用例名, marker key, 写入的坏值；None 表示删掉这条 marker, 期望的错误码)
    //
    // 期望错误码逐个列出而不是一律 STALE：缺 `project_binding` 是「用绑定入口
    // 打开一个没有绑定的库」，语义上与 redb 一致地报 `GRAPH_PROJECT_BINDING_REQUIRED`
    // （这不是库坏了，是打开方式不对）；其余 marker 缺失/版本不符都是 STALE。
    let cases: &[(&str, &str, Option<&str>, &str)] = &[
        (
            "ownership-schema-old",
            "ownership_schema_version",
            Some("1"),
            "GRAPH_OWNERSHIP_SCHEMA_STALE",
        ),
        (
            "ownership-schema-unknown",
            "ownership_schema_version",
            Some("999"),
            "GRAPH_OWNERSHIP_SCHEMA_STALE",
        ),
        (
            "ownership-schema-missing",
            "ownership_schema_version",
            None,
            "GRAPH_OWNERSHIP_SCHEMA_STALE",
        ),
        (
            "ledger-version-unknown",
            "ownership_ledger_version",
            Some("999"),
            "GRAPH_OWNERSHIP_SCHEMA_STALE",
        ),
        (
            "ledger-version-missing",
            "ownership_ledger_version",
            None,
            "GRAPH_OWNERSHIP_SCHEMA_STALE",
        ),
        (
            "binding-schema-unknown",
            "project_binding_schema_version",
            Some("999"),
            "GRAPH_OWNERSHIP_SCHEMA_STALE",
        ),
        (
            "binding-schema-missing",
            "project_binding_schema_version",
            None,
            "GRAPH_OWNERSHIP_SCHEMA_STALE",
        ),
        (
            "binding-missing",
            "project_binding",
            None,
            "GRAPH_PROJECT_BINDING_REQUIRED",
        ),
    ];

    for (label, key, bad_value, expected_code) in cases {
        let path = unique_db_path(label);
        let binding = binding_of("project-a");
        GrafeoGraphStore::open_with_ownership(&path, &binding)
            .expect("initialize")
            .close()
            .expect("close");

        // 造坏库：改值或删除，都绕过正常写入流程。
        force_marker_value(&path, key, *bad_value);

        // 写入入口：拒载，且因为 marker 残缺，绝不能「顺手补齐」成健康库。
        let error = match GrafeoGraphStore::open_with_ownership(&path, &binding) {
            Ok(_) => panic!("{label}: 坏 marker 必须拒载"),
            Err(error) => error,
        };
        assert_eq!(
            error.reason_code_is(expected_code),
            true,
            "{label}: 期望 {expected_code} 拒载，实际：{error}"
        );

        // 只读入口：同样拒载（不能因为是只读就放行）。
        let ro_error = match GrafeoGraphStore::open_read_only_with_ownership(&path, &binding) {
            Ok(_) => panic!("{label}: 只读入口也必须拒载坏 marker"),
            Err(error) => error,
        };
        assert_eq!(
            ro_error.reason_code_is(expected_code),
            true,
            "{label}: 只读入口期望 {expected_code}，实际：{ro_error}"
        );

        // 红线断言：库内容保持原样，坏值没被洗成好值。
        let actual = raw_state_value(&path, key);
        let expected = bad_value.map(str::to_string);
        assert_eq!(actual, expected, "{label}: {key} 被补写覆盖了");
    }
}

/// 非空旧库没有任何 marker：拒载并要求从源重建（不得顺手初始化）。
#[test]
fn populated_store_without_markers_is_rejected() {
    let path = unique_db_path("populated-no-marker");
    let binding = binding_of("project-a");

    // 先用普通入口建出一个有内容的库（无任何 ownership marker）。
    let mut store = GrafeoGraphStore::open(&path).expect("open plain");
    store
        .upsert_node(node_of("comp:a#root", Some("a.spg")))
        .expect("upsert node");
    persist(&mut store);
    assert_eq!(store.node_count().expect("count"), 1);
    store.close().expect("close");

    let error = match GrafeoGraphStore::open_with_ownership(&path, &binding) {
        Ok(_) => panic!("非空无 marker 的旧库必须拒载"),
        Err(error) => format!("{error}"),
    };
    assert_eq!(
        error.contains("GRAPH_OWNERSHIP_SCHEMA_STALE") && error.contains("has no source ledger"),
        true,
        "期望「非空旧库无账本」拒载，实际：{error}"
    );

    // 拒载之后库里仍不得出现任何 ownership marker。
    for key in MARKER_KEYS {
        assert_eq!(
            raw_state_value(&path, key),
            None,
            "拒载后不得补写 marker {key}"
        );
    }
    let raw = GrafeoGraphStore::open(&path).expect("plain reopen");
    assert_eq!(raw.node_count().expect("count"), 1, "拒载不得改动已有图");
    raw.close().expect("close plain");
}

/// 只有侧状态（checkpoint / file_states）而没有图的库，同样算「非空」，必须拒载。
///
/// 这是最容易漏的一种：`node_count`/`edge_count` 都是 0，看上去像空库。
#[test]
fn side_state_only_store_counts_as_populated() {
    let path = unique_db_path("side-state-only");
    let binding = binding_of("project-a");

    let mut store = GrafeoGraphStore::open(&path).expect("open plain");
    let mut commit = empty_commit();
    commit.scanner_entries = vec![("a.spg".to_string(), b"{\"parse_failed\":0}".to_vec())];
    IndexStateStore::persist_index(&mut store, commit).expect("persist scanner entry");
    assert_eq!(store.node_count().expect("count"), 0);
    store.close().expect("close");

    let error = match GrafeoGraphStore::open_with_ownership(&path, &binding) {
        Ok(_) => panic!("只写侧状态的库也不是空库"),
        Err(error) => format!("{error}"),
    };
    assert_eq!(
        error.contains("GRAPH_OWNERSHIP_SCHEMA_STALE"),
        true,
        "{error}"
    );
}

/// 跨项目绑定拒载：用另一个绑定打开别人的库报 MISMATCH。
#[test]
fn cross_project_binding_is_rejected() {
    let path = unique_db_path("mismatch");
    let owner = binding_of("project-a");
    let intruder = binding_of("project-b");

    GrafeoGraphStore::open_with_ownership(&path, &owner)
        .expect("initialize")
        .close()
        .expect("close");

    let write_error = match GrafeoGraphStore::open_with_ownership(&path, &intruder) {
        Ok(_) => panic!("写入入口不得跨绑定打开"),
        Err(error) => format!("{error}"),
    };
    assert_eq!(
        write_error.contains("GRAPH_PROJECT_BINDING_MISMATCH"),
        true,
        "{write_error}"
    );

    let read_error = match GrafeoGraphStore::open_read_only_with_ownership(&path, &intruder) {
        Ok(_) => panic!("只读入口不得跨绑定打开"),
        Err(error) => format!("{error}"),
    };
    assert_eq!(
        read_error.contains("GRAPH_PROJECT_BINDING_MISMATCH"),
        true,
        "{read_error}"
    );

    // 原绑定仍可正常打开——跨绑定拒载不影响库本身。
    reopen(&path, &owner).close().expect("close owner");
}

/// 账本写入 / 更新 / 删除，每次关闭重开都要还原成提交时的样子。
///
/// 三个阶段覆盖 `sync_ownership_records` 的三条分支：新增、覆盖更新、删除。
#[test]
fn ledger_write_update_delete_survives_reopen() {
    let path = unique_db_path("ledger-lifecycle");
    let binding = binding_of("project-a");
    let mut store = GrafeoGraphStore::open_with_ownership(&path, &binding).expect("initialize");

    // 阶段 1：写入两条账本。
    let written = ledgers_of(&["app/a.spg", "app/b.spg"], "r1");
    store
        .replace_ownership_ledgers(written.clone())
        .expect("replace ledgers");
    persist(&mut store);
    store.close().expect("close");

    let mut store = reopen(&path, &binding);
    assert_eq!(
        store.ownership_ledgers(),
        Some(&written),
        "重开后账本应逐字还原"
    );

    // 阶段 2：更新 a、删除 b。
    let updated = ledgers_of(&["app/a.spg"], "r2");
    store
        .replace_ownership_ledgers(updated.clone())
        .expect("replace ledgers again");
    persist(&mut store);
    store.close().expect("close");

    let mut store = reopen(&path, &binding);
    assert_eq!(
        store.ownership_ledgers(),
        Some(&updated),
        "重开后应只留下更新后的 a.spg，b.spg 记录必须被删除"
    );
    assert_eq!(
        store
            .ownership_ledgers()
            .expect("ledgers")
            .get("app/a.spg")
            .expect("a.spg ledger")
            .revision,
        "r2",
        "账本内容应是更新后的版本"
    );

    // 阶段 3：清空账本（全删），库仍是健康的 ownership 库。
    store
        .replace_ownership_ledgers(BTreeMap::new())
        .expect("clear ledgers");
    persist(&mut store);
    store.close().expect("close");

    let store = reopen(&path, &binding);
    assert_eq!(
        store.ownership_ledgers(),
        Some(&BTreeMap::new()),
        "空账本 + 完整 marker 是合法状态（初始化的库就是它）"
    );
    store.close().expect("close");
}

/// 账本替换要先校验：key 与 `origin_file` 不一致的输入进不了内存状态。
#[test]
fn replace_validates_snapshot_before_mutating() {
    let path = unique_db_path("replace-invalid");
    let binding = binding_of("project-a");
    let mut store = GrafeoGraphStore::open_with_ownership(&path, &binding).expect("initialize");
    store
        .replace_ownership_ledgers(ledgers_of(&["app/a.spg"], "r1"))
        .expect("seed ledger");

    // key 指向 a.spg，payload 却说自己是 b.spg。
    let mut broken = BTreeMap::new();
    let mut ledger = ledger_of("app/b.spg", "r2");
    ledger.origin_file = "app/b.spg".to_string();
    broken.insert("app/a.spg".to_string(), ledger);

    let error = match store.replace_ownership_ledgers(broken) {
        Ok(_) => panic!("key 与 payload 不一致必须被拒"),
        Err(error) => format!("{error}"),
    };
    assert_eq!(
        error.contains("key does not match origin_file"),
        true,
        "{error}"
    );
    assert_eq!(
        store.ownership_ledgers(),
        Some(&ledgers_of(&["app/a.spg"], "r1")),
        "校验失败的替换不得改动内存账本"
    );
    store.close().expect("close");
}

/// 图改动与账本改动在同一次提交里落盘：两边都要在重开后可见。
///
/// 这条钉的是 `persist_index` 里账本同步的**位置**：它排在侧状态之后，
/// 不能因为图有没有变化而被跳过。
#[test]
fn graph_and_ledger_changes_land_together() {
    let path = unique_db_path("graph-and-ledger");
    let binding = binding_of("project-a");
    let mut store = GrafeoGraphStore::open_with_ownership(&path, &binding).expect("initialize");

    let ledgers = ledgers_of(&["app/a.spg"], "r1");
    store
        .replace_ownership_ledgers(ledgers.clone())
        .expect("replace ledgers");
    store
        .upsert_node(node_of("comp:a#root", Some("app/a.spg")))
        .expect("upsert node");
    persist(&mut store);
    store.close().expect("close");

    let store = reopen(&path, &binding);
    assert_eq!(store.node_count().expect("count"), 1, "图应随提交落盘");
    assert_eq!(
        store.ownership_ledgers(),
        Some(&ledgers),
        "账本应随同一次提交落盘"
    );
    store.close().expect("close");

    // 只读入口也读得到同一份账本（读侧契约与写侧一致）。
    let store = GrafeoGraphStore::open_read_only_with_ownership(&path, &binding).expect("ro open");
    assert_eq!(store.ownership_ledgers(), Some(&ledgers));
    store.close().expect("close ro");
}

/// 未知 `IndexState` key 仍然报 Corrupted（本包新增分支不得放宽这条判定）。
#[test]
fn unknown_state_key_still_reports_corrupted() {
    let path = unique_db_path("unknown-key");
    GrafeoGraphStore::test_open_raw(&path)
        .expect("open raw")
        .close()
        .expect("close raw");

    force_marker_value(&path, "ownership_ledger_v2", Some("whatever"));
    // 判定走 raw 入口：生产 `open()` 在 marker 校验之前就要过未绑定拒载闸，
    // 那条闸会把「未知 key 判 Corrupted」这条断言挡成 REQUIRED，测不到本意。
    let error = match GrafeoGraphStore::test_open_raw(&path) {
        Ok(_) => panic!("未知索引状态 key 必须判 Corrupted"),
        Err(error) => format!("{error}"),
    };
    // `Display` 只输出 reason，不带变体名——用稳定错误码判定，别去搜 "CORRUPTED"
    // 之外的实现细节。
    assert_eq!(error.contains("未知索引状态 key"), true, "{error}");
    match GrafeoGraphStore::test_open_raw(&path) {
        Ok(_) => panic!("未知索引状态 key 必须判 Corrupted"),
        Err(err) => assert_eq!(err.code(), "GRAPH_DB_CORRUPTED"),
    }
}

/// 账本记录的 payload 与 key 分叉时判 Corrupted（不静默择一）。
#[test]
fn ledger_record_key_payload_divergence_reports_corrupted() {
    let path = unique_db_path("ledger-divergence");
    let binding = binding_of("project-a");
    let mut store = GrafeoGraphStore::open_with_ownership(&path, &binding).expect("initialize");
    store
        .replace_ownership_ledgers(ledgers_of(&["app/a.spg"], "r1"))
        .expect("replace");
    persist(&mut store);
    store.close().expect("close");

    // 把 a.spg 的 payload 换成 b.spg：key 还是 a.spg。
    let divergent = serde_json::to_string(&ledger_of("app/b.spg", "r1")).expect("serialize");
    force_marker_value(&path, "origin_file:app/a.spg", Some(&divergent));

    let error = match GrafeoGraphStore::open_with_ownership(&path, &binding) {
        Ok(_) => panic!("key 与 payload 分叉必须判损坏"),
        Err(error) => error,
    };
    assert_eq!(error.code(), "GRAPH_DB_CORRUPTED", "{error}");
}

/// `G_`：**中间态可读性**——marker 健康、账本多出一条记录时，重开照常读到。
///
/// 这里要说清楚本用例**不测什么**：它不验证写入顺序。做法是手工把一条账本记录
/// 塞进已经写完 marker 的库，磁盘上的形态与「账本先写、marker 后写」的中间态
/// 长得一样，但没有任何一个字节是 `initialize_ownership` /
/// `sync_ownership_records` 按那套顺序写出来的——顺序由那两个函数的代码结构
/// 保证（账本 → 删除 → marker），不需要靠这个用例兜。
///
/// 本用例钉的是：收尾方（下一个打开这个库的句柄）必须接受并且**读到**这个中间态。
/// 这是「顺序落盘 + 下一轮全量重放」能收敛的前提——如果中间态被判成坏库，那
/// 顺序再对也没有意义。反过来说，标记已给、账本还没到位的那种崩溃窗口在这里
/// 读不到（marker 完整就算健康，见 `sync_ownership_records` 的文档），那是
/// 已知边界，不在本用例范围内。
#[test]
fn g_ledger_records_precede_markers_on_disk() {
    let path = unique_db_path("write-order");
    let binding = binding_of("project-a");
    GrafeoGraphStore::open_with_ownership(&path, &binding)
        .expect("initialize")
        .close()
        .expect("close");

    // 模拟「账本写完了、marker 还没写」的中间态：marker 是初始化写的旧值，
    // 账本记录是新加进去的。
    let ledger = ledger_of("app/c.spg", "r9");
    let text = serde_json::to_string(&ledger).expect("serialize");
    force_marker_value(&path, "origin_file:app/c.spg", Some(&text));

    let store = reopen(&path, &binding);
    assert_eq!(
        store
            .ownership_ledgers()
            .expect("ledgers")
            .get("app/c.spg")
            .expect("ledger")
            .revision,
        "r9",
        "账本先落盘的中间态必须可读（重放能收敛的前提）"
    );
    store.close().expect("close");
}

/// 同时坏两个 marker：报的是**判定顺序里先命中**的那一条。
///
/// 单点改坏（`every_marker_is_checked_and_never_repaired`）证明不了顺序——四个
/// 判定是四条线性 `ensure_marker`，重排这四行同样能让单点用例全绿，但诊断结论
/// 会变。这里用两组双坏组合把「先版本、后绑定」钉住：
/// - ownership schema + 绑定值同时坏 → 报 STALE（版本那一条先命中）；
/// - 账本版本 + 绑定 schema 同时坏 → 报 STALE（账本版本在前）。
///
/// 同时断言两处磁盘值都没被补写：双坏是最容易被「顺手修一个、留一个」洗掉的形态。
#[test]
fn two_broken_markers_report_the_first_failing_check() {
    // (用例名, 第一个坏 marker 及其坏值, 第二个坏 marker 及其坏值, 期望错误码)
    let cases: &[(&str, &str, &str, &str, &str, &str)] = &[
        (
            "ownership-schema-and-binding",
            "ownership_schema_version",
            "1",
            "project_binding",
            "project-b",
            "GRAPH_OWNERSHIP_SCHEMA_STALE",
        ),
        (
            "ledger-version-and-binding-schema",
            "ownership_ledger_version",
            "999",
            "project_binding_schema_version",
            "999",
            "GRAPH_OWNERSHIP_SCHEMA_STALE",
        ),
        (
            "ownership-schema-and-ledger-version",
            "ownership_schema_version",
            "999",
            "ownership_ledger_version",
            "999",
            "GRAPH_OWNERSHIP_SCHEMA_STALE",
        ),
    ];

    for (label, first_key, first_value, second_key, second_value, expected_code) in cases {
        let path = unique_db_path(label);
        let binding = binding_of("project-a");
        GrafeoGraphStore::open_with_ownership(&path, &binding)
            .expect("initialize")
            .close()
            .expect("close");

        force_marker_value(&path, first_key, Some(first_value));
        force_marker_value(&path, second_key, Some(second_value));

        for (入口, result) in [
            (
                "write",
                GrafeoGraphStore::open_with_ownership(&path, &binding).map(|_| ()),
            ),
            (
                "read-only",
                GrafeoGraphStore::open_read_only_with_ownership(&path, &binding).map(|_| ()),
            ),
        ] {
            let error = match result {
                Ok(()) => panic!("{label}/{入口}: 双坏 marker 必须拒载"),
                Err(error) => error,
            };
            assert_eq!(
                error.reason_code_is(expected_code),
                true,
                "{label}/{入口}: 期望 {expected_code}，实际：{error}"
            );
        }

        // 双坏不得被「修好一半」：两处原值都要原样留在磁盘上。
        assert_eq!(
            raw_state_value(&path, first_key),
            Some((*first_value).to_string()),
            "{label}: {first_key} 被补写覆盖了"
        );
        assert_eq!(
            raw_state_value(&path, second_key),
            Some((*second_value).to_string()),
            "{label}: {second_key} 被补写覆盖了"
        );
    }
}
