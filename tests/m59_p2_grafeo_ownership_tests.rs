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
/// 走的是公开的 `IndexStateStore::persist_index` 之外的路径不重要——重点是构造
/// 出**本实现正常流程不会写出**的组合（半 marker、错误版本等），再看打开入口
/// 怎么处置。这里用正常写入 + 直接改值两步，避免为测试另开后门 API。
fn force_marker_value(path: &Path, key: &str, value: Option<&str>) {
    let mut store = GrafeoGraphStore::open(path).expect("open raw store");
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

/// 普通入口（无绑定）打开已启用 ownership 的库：句柄必须自称禁用账本。
///
/// 语义边界：普通入口读到 marker 不报错（redb 的 `GraphDB::open` 对
/// ownership 库的处理更严，这里是显式差异，原因见 `open_with_ownership` 文档），
/// 但**绝不能**把账本冒充成自己的。
#[test]
fn plain_entry_reports_ownership_disabled() {
    let path = unique_db_path("plain-entry");
    let binding = binding_of("project-a");
    GrafeoGraphStore::open_with_ownership(&path, &binding)
        .expect("initialize")
        .close()
        .expect("close");

    let mut plain = GrafeoGraphStore::open(&path).expect("plain open");
    assert_eq!(plain.ownership_enabled(), false);
    assert_eq!(plain.ownership_ledgers(), None, "未启用时账本必须是 None");
    assert_eq!(plain.project_binding(), None);
    assert_eq!(
        plain
            .replace_ownership_ledgers(ledgers_of(&["a.spg"], "r1"))
            .is_err(),
        true,
        "未启用 ownership 的句柄不得接受账本替换"
    );
    plain.close().expect("close plain");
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
            error.has_code(expected_code),
            true,
            "{label}: 期望 {expected_code} 拒载，实际：{error}"
        );

        // 只读入口：同样拒载（不能因为是只读就放行）。
        let ro_error = match GrafeoGraphStore::open_read_only_with_ownership(&path, &binding) {
            Ok(_) => panic!("{label}: 只读入口也必须拒载坏 marker"),
            Err(error) => error,
        };
        assert_eq!(
            ro_error.has_code(expected_code),
            true,
            "{label}: 只读入口期望 {expected_code}，实际：{ro_error}"
        );

        // 红线断言：库内容保持原样，坏值没被洗成好值。
        let raw = GrafeoGraphStore::open(&path).expect("raw open");
        let actual = raw.test_state_record_value(key);
        let expected = bad_value.map(str::to_string);
        assert_eq!(actual, expected, "{label}: {key} 被补写覆盖了");
        raw.close().expect("close raw");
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
    let raw = GrafeoGraphStore::open(&path).expect("raw open");
    for key in [
        "ownership_schema_version",
        "ownership_ledger_version",
        "project_binding_schema_version",
        "project_binding",
    ] {
        assert_eq!(
            raw.test_state_record_value(key),
            None,
            "拒载后不得补写 marker {key}"
        );
    }
    assert_eq!(raw.node_count().expect("count"), 1, "拒载不得改动已有图");
    raw.close().expect("close raw");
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
    GrafeoGraphStore::open(&path)
        .expect("open")
        .close()
        .expect("close");

    force_marker_value(&path, "ownership_ledger_v2", Some("whatever"));
    let error = match GrafeoGraphStore::open(&path) {
        Ok(_) => panic!("未知索引状态 key 必须判 Corrupted"),
        Err(error) => format!("{error}"),
    };
    // `Display` 只输出 reason，不带变体名——用稳定错误码判定，别去搜 "CORRUPTED"
    // 之外的实现细节。
    assert_eq!(error.contains("未知索引状态 key"), true, "{error}");
    match GrafeoGraphStore::open(&path) {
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

/// `G_`：无事务下 marker 与账本的写入顺序是「账本先、marker 后」。
///
/// 做法：在已经写好账本的库上模拟「提交只完成了账本那一段」——直接把一条账本
/// 记录手工塞进去（marker 保持健康），重开时必须照常读到这条账本。反过来的
/// 顺序（marker 先写）会让中途失败留下「承诺齐了、内容不齐」的库，这类库
/// 无法靠重放收敛，是这条用例要挡住的形态。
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
