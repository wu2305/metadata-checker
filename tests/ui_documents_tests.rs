#![cfg(all(feature = "cli-local", feature = "grafeo-store"))]

//! 看板（`.dash`）、报表（`.rpt`）与门户（`.tpg` / `.mpg`）进入图谱。
//!
//! 夹具 `tests/fixtures/ui_project` 覆盖真实项目里出现过的写法：物理列名大小写混用、
//! CASE 表达式、自定义字段、维表取列、选项过滤、单元格互引、带参跳转与内嵌。
//! 每个场景都在 grafeo 与 redb 上各跑一遍。

#[path = "support/active_grafeo.rs"]
mod active_grafeo;

use metadata_checker::graph::{Edge, EdgeType, GraphDB, Node};
use metadata_checker::graph_store::GraphReadStore;
use metadata_checker::scanner::indexer::{IndexScanStore, ProjectIndexer};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

const BACKENDS: [&str; 2] = ["graph.grafeo", "graph.graphdb"];
const SALES: &str = "ui:ana/sales.dash";
const DETAIL: &str = "ui:ana/detail.rpt";

/// 夹具的可写副本；目录名必须保留，绝对引用 `/ui_project/...` 靠它认出本项目。
struct Workspace {
    root: PathBuf,
    db: PathBuf,
}

impl Workspace {
    fn new(tag: &str, backend: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let root = std::env::temp_dir().join(format!("ui-{tag}-{nanos}-{}", std::process::id()));
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/ui_project");
        copy_tree(&fixture, &root.join("ui_project"));
        let db = root.join(backend);
        Self { root, db }
    }

    fn project(&self) -> PathBuf {
        self.root.join("ui_project")
    }

    /// 按生产入口扫描；`.grafeo` 必须带项目绑定。
    fn scan_into(&self, db: &Path) -> Graph {
        if metadata_checker::graph_store::is_grafeo_db_path(db) {
            active_grafeo::scan(&self.project(), db).expect("scan");
            Graph::read(&active_grafeo::open(db))
        } else {
            let binding = active_grafeo::binding();
            ProjectIndexer::scan_with_diagnostics_for_project(&self.project(), db, &binding)
                .expect("scan");
            Graph::read(&GraphDB::open_with_ownership(db, &binding).expect("open redb"))
        }
    }

    fn scan(&self) -> Graph {
        self.scan_into(&self.db)
    }

    /// 在新库里从零扫描，作为增量结果的对照。
    fn scan_from_scratch(&self) -> Graph {
        let name = self.db.file_name().expect("name").to_string_lossy();
        self.scan_into(&self.root.join(format!("full-{name}")))
    }

    fn edit(&self, path: &str, change: impl FnOnce(&mut Value)) {
        let path = self.project().join(path);
        let mut content: Value =
            serde_json::from_slice(&std::fs::read(&path).expect("read")).expect("json");
        change(&mut content);
        std::fs::write(&path, content.to_string()).expect("write");
    }

    fn remove(&self, path: &str) {
        std::fs::remove_file(self.project().join(path)).expect("remove");
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        // 临时目录，清理失败不影响结果
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).expect("create dir");
    for entry in std::fs::read_dir(from).expect("read dir") {
        let entry = entry.expect("entry");
        let target = to.join(entry.file_name());
        if entry.path().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).expect("copy");
        }
    }
}

/// 图的内容，以及未解析引用的逐次记录 `(源文件, 说明)`。
struct Graph {
    nodes: Vec<Node>,
    edges: Vec<Edge>,
    unresolved: Vec<(String, String)>,
}

impl Graph {
    fn read(store: &impl IndexScanStore) -> Self {
        let nodes: Vec<Node> = GraphReadStore::iter_nodes(store).expect("nodes").collect();
        let mut edges = Vec::new();
        for node in &nodes {
            let neighbors = store.get_node_edges(&node.id).expect("edges");
            let outgoing = neighbors.expect("node exists").outgoing;
            edges.extend(outgoing.into_iter().map(|view| view.edge));
        }
        let entries = store.load_scanner_diagnostic_entries().expect("entries");
        let mut unresolved: Vec<(String, String)> =
            ProjectIndexer::merge_scanner_occurrence_entries(&entries)
                .expect("merge")
                .occurrences
                .into_iter()
                .map(|record| {
                    (
                        record.location.source_file.unwrap_or_default(),
                        record.detail.unwrap_or_default(),
                    )
                })
                .collect();
        unresolved.sort();
        Self {
            nodes,
            edges,
            unresolved,
        }
    }

    /// 节点的 meta；节点必须存在。
    fn meta(&self, id: &str) -> Value {
        let node = self.nodes.iter().find(|node| node.id == id);
        let node = node.unwrap_or_else(|| panic!("缺少节点 {id}"));
        node.meta.clone().unwrap_or(Value::Null)
    }

    /// `from` 发出的某类边的目标，排序；DependsOn 不含指向归属者的那条。
    fn targets(&self, from: &str, edge_type: EdgeType) -> Vec<&str> {
        let mut targets: Vec<&str> = self
            .edges
            .iter()
            .filter(|edge| edge.from == from && edge.edge_type == edge_type)
            .filter(|edge| operation(edge) != Some("Conditions"))
            .map(|edge| edge.to.as_str())
            .collect();
        targets.sort_unstable();
        targets
    }

    fn edge(&self, from: &str, edge_type: EdgeType, to: &str) -> &Edge {
        self.edges
            .iter()
            .find(|edge| edge.from == from && edge.edge_type == edge_type && edge.to == to)
            .unwrap_or_else(|| panic!("缺少边 {from} -{edge_type:?}-> {to}"))
    }

    /// 与顺序无关的完整内容，用来比较两次扫描。
    fn lines(&self) -> Vec<String> {
        let nodes = self.nodes.iter().map(|node| {
            let meta = serde_json::to_string(&node.meta).expect("meta");
            format!("N {} {} {} {meta}", node.id, node.path, node.name)
        });
        let edges = self.edges.iter().map(|edge| {
            let meta = serde_json::to_string(&edge.meta).expect("meta");
            format!(
                "E {} {:?} {} {:?} {meta}",
                edge.from, edge.edge_type, edge.to, edge.field_path
            )
        });
        let unresolved = self.unresolved.iter().map(|record| format!("U {record:?}"));
        let mut lines: Vec<String> = nodes.chain(edges).chain(unresolved).collect();
        lines.sort();
        lines
    }
}

fn operation(edge: &Edge) -> Option<&str> {
    edge.meta.as_ref()?.get("operation")?.as_str()
}

fn cond(local: &str) -> String {
    format!("cond:ana/sales.dash|{local}")
}

fn assert_incremental_equals_full(workspace: &Workspace, backend: &str) -> Graph {
    let incremental = workspace.scan();
    let full = workspace.scan_from_scratch();
    assert_same_graph(&full.lines(), &incremental.lines(), backend);
    incremental
}

fn assert_same_graph(full: &[String], incremental: &[String], backend: &str) {
    let missing: Vec<_> = full.iter().filter(|l| !incremental.contains(l)).collect();
    let extra: Vec<_> = incremental.iter().filter(|l| !full.contains(l)).collect();
    assert_eq!(
        full, incremental,
        "{backend}：增量与全量不同\n缺少：{missing:#?}\n多出：{extra:#?}"
    );
}

/// 设备只看门户类型：`.mpg` 夹具的文件名故意带 `PC`，它列出的页面仍是移动端。
#[test]
fn portals_publish_pages_and_decide_the_device() {
    for backend in BACKENDS {
        let graph = Workspace::new("portal", backend).scan();
        let desktop = "ui:app/portal.app/index.tpg";
        let mobile = "ui:app/portal.app/index_PC.mpg";
        assert_eq!(
            graph.meta(desktop),
            json!({"kind": "portal", "device": "desktop"})
        );
        assert_eq!(
            graph.meta(mobile),
            json!({"kind": "portal", "device": "mobile"})
        );
        assert_eq!(graph.meta(SALES), json!({"kind": "dashboard"}));

        let opens = |portal: &str, page: &str| {
            let edge = graph.edge(portal, EdgeType::OpensPage, page);
            edge.meta.clone().expect("meta")
        };
        assert_eq!(
            opens(desktop, SALES),
            json!({"device": "desktop", "menu_path": ["经营", "销售"], "visibility": "visible"})
        );
        assert_eq!(opens(desktop, DETAIL)["visibility"], "hidden");
        let note = opens(desktop, "page:app/portal.app/note.spg");
        assert_eq!(note["visibility"], "conditional");
        assert_eq!(note["visible_conditions"], json!(["USER_INGROUP('admin')"]));
        assert_eq!(graph.targets(mobile, EdgeType::OpensPage), vec![SALES]);
        assert_eq!(opens(mobile, SALES)["device"], "mobile");
    }
}

/// 表达式里的物理列名落到业务字段；维度与度量都能解析。
#[test]
fn expressions_reach_the_fields_they_use() {
    for backend in BACKENDS {
        let graph = Workspace::new("fields", backend).scan();
        let depends = |local: &str| graph.targets(&cond(local), EdgeType::DependsOn);

        assert_eq!(
            depends("kpi1#measure#0"),
            vec!["field:data/tables/orders.tbl|INCOME"]
        );
        let kpi = graph.meta(&cond("kpi1#measure#0"));
        assert_eq!(kpi["normalized_expr"], "SUM(orders.收入)/10000");
        assert_eq!(
            (&kpi["caption"], &kpi["unit"], &kpi["display_format"]),
            (&json!("收入"), &json!("万元"), &json!("#,##0.0"))
        );
        // CASE 里的字段不能丢
        assert_eq!(
            depends("bar1#y#0"),
            vec![
                "field:data/tables/orders.tbl|COST",
                "field:data/tables/orders.tbl|STAT_MONTH"
            ]
        );
        // 自定义字段：表达式依赖它，它依赖表字段
        let margin = cond("model1#customFields.MARGIN#0");
        assert_eq!(depends("bar1#y#1"), vec![margin.as_str()]);
        assert_eq!(
            graph.targets(&margin, EdgeType::DependsOn),
            vec![
                "field:data/tables/orders.tbl|COST",
                "field:data/tables/orders.tbl|INCOME"
            ]
        );
        assert_eq!(depends("bar1#x.sorts.sortBy#0"), vec![cond("bar1#x#0")]);
        // 来源过滤经字段取维表的列；选项过滤直接写维表的列名
        assert_eq!(
            depends("model1#filter#1#clause"),
            vec![
                "field:data/tables/dim/stores.tbl|CITY",
                "field:data/tables/orders.tbl|STORE_ID"
            ]
        );
        assert_eq!(
            depends("combobox1#itemFilter#0"),
            vec![
                "field:data/tables/dim/stores.tbl|CITY",
                "field:data/tables/dim/stores.tbl|STORE_NAME",
                "param:ana/sales.dash|ny"
            ]
        );
        assert_eq!(
            depends("kpi1#measure.filters#0"),
            vec![
                "comp:ana/sales.dash|combobox1",
                "field:data/tables/orders.tbl|STORE_ID"
            ]
        );
        // 组件汇总：直接用到的字段加上经自定义字段用到的
        assert_eq!(
            graph.targets("comp:ana/sales.dash|bar1", EdgeType::Reads),
            vec![
                "field:data/tables/orders.tbl|COST",
                "field:data/tables/orders.tbl|INCOME",
                "field:data/tables/orders.tbl|STAT_MONTH",
                "field:data/tables/orders.tbl|STORE_ID"
            ]
        );
    }
}

/// 报表单元格带地址与行列标签；公式里的单元格引用连到对应表达式。
#[test]
fn report_cells_keep_their_address_and_refer_to_each_other() {
    for backend in BACKENDS {
        let graph = Workspace::new("cells", backend).scan();
        let cell = |address: &str| format!("cond:ana/detail.rpt|main#{address}#0");
        let income = graph.meta(&cell("B3"));
        assert_eq!(
            (
                &income["cell"],
                &income["row_label"],
                &income["column_label"]
            ),
            (&json!("B3"), &json!("合计"), &json!("本月 / 收入"))
        );
        assert_eq!(
            graph.targets(&cell("D3"), EdgeType::DependsOn),
            vec![cell("B3"), cell("C3")]
        );
    }
}

#[test]
fn sources_links_and_parameters_connect_pages() {
    for backend in BACKENDS {
        let graph = Workspace::new("links", backend).scan();
        let source = graph.edge(SALES, EdgeType::UiToTable, "model:data/tables/orders.tbl");
        assert_eq!(source.field_path.as_deref(), Some("$DATA:/orders.tbl"));
        assert_eq!(
            source.meta,
            Some(json!({"source_id": "model1", "table_path": "data/tables/orders.tbl"}))
        );
        // 页面内数据流是页面局部的模型，输入仍连到物理表
        let embedded = "model:ana/sales.dash|model2";
        graph.edge(SALES, EdgeType::UiToTable, embedded);
        graph.edge(
            embedded,
            EdgeType::DataflowInput,
            "model:data/tables/orders.tbl",
        );
        assert_eq!(
            graph.targets("comp:ana/sales.dash|list1", EdgeType::Reads),
            vec!["field:ana/sales.dash|model2.QTY"]
        );

        let link = "action:ana/sales.dash|kpi1|action1";
        assert_eq!(graph.targets(link, EdgeType::ActionNavigates), vec![DETAIL]);
        assert_eq!(
            graph.targets(link, EdgeType::PassesParam),
            vec!["param:ana/detail.rpt|ny", "param:ana/detail.rpt|old"]
        );
        assert_eq!(graph.meta("param:ana/detail.rpt|ny")["declared"], true);
        assert_eq!(graph.meta("param:ana/detail.rpt|old")["declared"], false);
        assert_eq!(
            graph.targets(
                "action:ana/sales.dash|list1|action1",
                EdgeType::ActionNavigates
            ),
            vec!["page:app/portal.app/note.spg"]
        );
        assert_eq!(
            graph.targets(
                "action:ana/sales.dash|kpi1|action2",
                EdgeType::ActionSetsParam
            ),
            vec!["param:ana/sales.dash|ny"]
        );
        let iframe = "comp:ana/sales.dash|iframe1";
        assert_eq!(graph.targets(iframe, EdgeType::EmbedsPage), vec![DETAIL]);
        assert_eq!(
            graph.targets(iframe, EdgeType::PassesParam),
            vec!["param:ana/detail.rpt|ny"]
        );
    }
}

/// 表不存在：页面照常入图，缺口留记录，不造没有文件的表节点。
#[test]
fn missing_table_and_undeclared_parameter_are_recorded() {
    for backend in BACKENDS {
        let graph = Workspace::new("missing", backend).scan();
        assert_eq!(graph.meta("ui:ana/draft.dash")["kind"], "dashboard");
        assert_eq!(
            graph.targets("ui:ana/draft.dash", EdgeType::UiToTable),
            Vec::<&str>::new()
        );
        assert_eq!(
            graph.nodes.iter().any(|node| node.id.contains("gone")),
            false,
            "{backend}：不得为缺失的表造节点"
        );
        let files: Vec<&str> = graph
            .unresolved
            .iter()
            .map(|(file, _)| file.as_str())
            .collect();
        assert_eq!(files, vec!["ana/draft.dash", "ana/sales.dash"]);
        assert_eq!(
            graph.unresolved[0].1,
            "source table does not exist: data/tables/gone.tbl"
        );
        assert_eq!(graph.unresolved[1].1.contains("old"), true);
    }
}

/// 每条边只写一次；尤其表到字段的 Contains 不随引用它的页面数增长。
#[test]
fn pages_do_not_repeat_the_edges_of_the_tables_they_use() {
    for backend in BACKENDS {
        let graph = Workspace::new("unique", backend).scan();
        let count = graph
            .edges
            .iter()
            .filter(|edge| {
                edge.from == "model:data/tables/orders.tbl"
                    && edge.to == "field:data/tables/orders.tbl|INCOME"
            })
            .count();
        assert_eq!(count, 1, "{backend}");
    }
}

/// 只改表：没有改动的看板要跟着更新，因为字段业务名来自表。
#[test]
fn renaming_a_table_field_updates_unchanged_pages() {
    for backend in BACKENDS {
        let workspace = Workspace::new("rename", backend);
        workspace.scan();
        workspace.edit("data/tables/orders.tbl", |table| {
            table["measures"][0]["name"] = json!("营业收入");
        });
        let graph = assert_incremental_equals_full(&workspace, backend);
        assert_eq!(
            graph.targets(&cond("kpi1#measure#0"), EdgeType::DependsOn),
            vec!["field:data/tables/orders.tbl|INCOME"]
        );
    }
}

/// 删除被引用的表、被门户列出的页面，再恢复：图随之增减，且始终等于从零扫描。
#[test]
fn deleting_and_restoring_targets_matches_a_full_scan() {
    for backend in BACKENDS {
        let workspace = Workspace::new("delete", backend);
        let before = workspace.scan();

        let table = workspace.project().join("data/tables/dim/stores.tbl");
        let saved_table = std::fs::read(&table).expect("read table");
        workspace.remove("data/tables/dim/stores.tbl");
        workspace.remove("ana/sales.dash");
        let removed = assert_incremental_equals_full(&workspace, backend);
        assert_eq!(removed.nodes.iter().any(|node| node.id == SALES), false);
        assert_eq!(
            removed.targets("ui:app/portal.app/index_PC.mpg", EdgeType::OpensPage),
            Vec::<&str>::new()
        );

        std::fs::write(&table, saved_table).expect("restore table");
        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/ui_project/ana/sales.dash");
        std::fs::copy(fixture, workspace.project().join("ana/sales.dash")).expect("restore page");
        let restored = assert_incremental_equals_full(&workspace, backend);
        assert_same_graph(&before.lines(), &restored.lines(), backend);
    }
}

/// 一个看板不是合法 JSON：报告它，其余文件照常入图。
#[test]
fn a_broken_dashboard_does_not_stop_the_scan() {
    for backend in BACKENDS {
        let workspace = Workspace::new("broken", backend);
        std::fs::write(workspace.project().join("ana/draft.dash"), "{").expect("write");
        let graph = workspace.scan();
        assert_eq!(
            graph
                .nodes
                .iter()
                .any(|node| node.id == "ui:ana/draft.dash"),
            false
        );
        assert_eq!(graph.meta(SALES)["kind"], "dashboard");
    }
}

/// 查询表达式或动作所在的页面时，看板与报表同 `.spg` 页面一样能追溯到。
#[test]
fn components_and_actions_trace_back_to_their_dashboard() {
    let workspace = Workspace::new("parent", BACKENDS[0]);
    workspace.scan();
    let store = active_grafeo::open(&workspace.db);
    for id in [
        "comp:ana/sales.dash|bar1",
        "action:ana/sales.dash|kpi1|action1",
    ] {
        let page = metadata_checker::query::find_parent_page(&store, id).expect("query");
        assert_eq!(page.map(|page| page.id).as_deref(), Some(SALES), "{id}");
    }
}

/// 目的：看板里停用的动作同样只留下节点；动作的顺序和名称也记录下来。
#[test]
fn a_switched_off_dashboard_action_has_no_effects() {
    fn change_action(node: &mut Value, id: &str, change: &dyn Fn(&mut Value)) {
        match node {
            Value::Array(items) => items
                .iter_mut()
                .for_each(|item| change_action(item, id, change)),
            Value::Object(object) => {
                if object.contains_key("actionType") && object.get("id") == Some(&json!(id)) {
                    return change(node);
                }
                object
                    .values_mut()
                    .for_each(|value| change_action(value, id, change));
            }
            _ => {}
        }
    }
    for backend in BACKENDS {
        let workspace = Workspace::new("switched-off", backend);
        let effects = |graph: &Graph| {
            let action = "action:ana/sales.dash|kpi1|action2";
            graph
                .edges
                .iter()
                .filter(|edge| edge.from == action)
                .count()
        };
        assert!(effects(&workspace.scan()) > 0, "{backend}");
        workspace.edit("ana/sales.dash", |document| {
            change_action(document, "action2", &|action| {
                action["enabled"] = json!("false");
                action["name"] = json!("设置月份");
            });
        });
        let graph = workspace.scan();
        assert_eq!(effects(&graph), 0, "{backend}");
        let meta = graph.meta("action:ana/sales.dash|kpi1|action2");
        assert_eq!(meta["enabled"], json!("false"));
        assert_eq!(meta["title"], json!("设置月份"));
        assert_eq!(meta["order"], json!(2));
        let first = graph.meta("action:ana/sales.dash|kpi1|action1");
        assert_eq!(first["enabled"], json!("true"));
    }
}

/// 契约里标题以 `title` 开头的示例查询的结果；`(from, to)` 把示例里的条件换成本用例要查的。
fn example_rows(workspace: &Workspace, title: &str, (from, to): (&str, &str)) -> Vec<Vec<Value>> {
    let gql = metadata_checker::graph_schema::schema()
        .examples
        .iter()
        .find(|example| example.title.starts_with(title))
        .expect("documented example")
        .gql;
    assert!(gql.contains(from), "{gql}");
    active_grafeo::open(&workspace.db)
        .query_gql_read_only(&gql.replace(from, to), 100)
        .expect("query")
        .rows
}

/// 取出若干列的文字并排序，便于逐行比较。
fn columns<const N: usize>(rows: &[Vec<Value>], wanted: [usize; N]) -> Vec<[String; N]> {
    let mut picked: Vec<_> = rows
        .iter()
        .map(|row| wanted.map(|column| row[column].as_str().expect("text").to_string()))
        .collect();
    picked.sort();
    picked
}

fn strings<const N: usize>(values: [&str; N]) -> [String; N] {
    values.map(str::to_string)
}

/// 目的：内嵌与跳转各自成边；同一目标被多个组件引用时逐个留证据；传参表达式、原始引用、
/// 组件及其上级的显示条件都查得到；没有动作的按钮不产生关系。查询用契约里的示例。
#[test]
fn embedded_and_opened_reports_keep_their_own_evidence() {
    let workspace = Workspace::new("embed-and-open", BACKENDS[0]);
    workspace.edit("ana/sales.dash", |document| {
        document["canvas"]["components"]
            .as_array_mut()
            .expect("components")
            .push(json!({
                "id": "panel9", "type": "panel",
                "visible": "condition", "visibleCondition": "combobox1.value='S1'",
                "components": [
                    {"id": "iframe2", "type": "iframe", "visible": "false",
                     "url": "/ui_project/ana/detail.rpt?ny=${combobox1.value}&old=202601"},
                    {"id": "iframe3", "type": "iframe", "url": "/ui_project/ana/gone.rpt?ny=1"},
                    {"id": "button9", "type": "button", "value": "更多"},
                ],
            }));
    });
    let graph = workspace.scan();
    let of_dashboard = ("d.path = 'ana/sales.dash'", "d.path = 'ana/sales.dash'");
    let of_report = ("d.path = 'ana/sales.dash'", "t.path = 'ana/detail.rpt'");

    let embeds = [
        [
            "ana/sales.dash",
            "comp:ana/sales.dash|iframe1",
            "ana/detail.rpt",
        ],
        [
            "ana/sales.dash",
            "comp:ana/sales.dash|iframe2",
            "ana/detail.rpt",
        ],
    ]
    .map(strings);
    for filter in [of_dashboard, of_report] {
        let rows = example_rows(
            &workspace,
            "Which reports or pages does a dashboard",
            filter,
        );
        assert_eq!(columns(&rows, [0, 1, 3]), embeds);
    }

    let opens = strings([
        "ana/sales.dash",
        "comp:ana/sales.dash|kpi1",
        "action:ana/sales.dash|kpi1|action1",
        "ana/detail.rpt",
    ]);
    let rows = example_rows(&workspace, "Which pages open from a dashboard", of_report);
    assert_eq!(columns(&rows, [0, 1, 3, 5]), [opens]);
    let navigation: Value = serde_json::from_str(rows[0][6].as_str().expect("meta")).expect("json");
    assert_eq!(navigation["reference"], json!("$ANA:/detail.rpt"));

    let component = |id| ("comp:ana/sales.dash|iframe1", id);
    let iframe2 = "comp:ana/sales.dash|iframe2";
    let passed = example_rows(&workspace, "Which parameters does", component(iframe2));
    assert_eq!(
        columns(&passed, [0, 1, 2]),
        [
            ["ana/detail.rpt", "ny", "${combobox1.value}"],
            ["ana/detail.rpt", "old", "202601"],
        ]
        .map(strings)
    );
    let around = example_rows(&workspace, "Is a component, or", component(iframe2));
    assert_eq!(
        columns(&around, [0]),
        [
            ["comp:ana/sales.dash|iframe2"],
            ["comp:ana/sales.dash|panel9"]
        ]
        .map(strings)
    );
    let panel = &graph.meta("comp:ana/sales.dash|panel9")["properties"];
    assert_eq!(panel["visibleCondition"], json!("combobox1.value='S1'"));
    assert_eq!(graph.meta(iframe2)["properties"]["visible"], json!("false"));

    // 目标文件不存在：没有边，留诊断；没有动作的按钮：没有动作节点
    let missing = "comp:ana/sales.dash|iframe3";
    assert!(graph.targets(missing, EdgeType::EmbedsPage).is_empty());
    assert!(graph.targets(missing, EdgeType::PassesParam).is_empty());
    let button = "comp:ana/sales.dash|button9";
    assert!(graph.targets(button, EdgeType::Triggers).is_empty());
    let diagnostics = active_grafeo::open(&workspace.db)
        .query_gql_read_only(
            "MATCH (s:IndexState) WHERE s.key = 'scanner_entry:ana/sales.dash' RETURN s.value",
            10,
        )
        .expect("query")
        .rows;
    assert!(
        diagnostics[0][0]
            .as_str()
            .expect("text")
            .contains("ana/gone.rpt")
    );

    // 删掉一个内嵌组件后重扫：只少它那一条
    workspace.edit("ana/sales.dash", |document| {
        component_mut(document, "panel9").expect("panel9")["components"]
            .as_array_mut()
            .expect("components")
            .remove(0);
    });
    workspace.scan();
    let rows = example_rows(
        &workspace,
        "Which reports or pages does a dashboard",
        of_report,
    );
    assert_eq!(columns(&rows, [0, 1, 3]), embeds[..1]);
}

/// 目的：从门户菜单一路查到被打开的页面。隐藏的菜单和组件仍在图里并带着证据，是否算数由使用方决定；
/// 跳转被删、停用、失效后路径消失，只写在 `referenceResources` 里的不算。
#[test]
fn portal_to_opened_page_example_keeps_visibility_as_evidence() {
    // 每行：门户、触发组件、目标页面
    let title = "Which pages open with one click";
    let rows = |workspace: &Workspace| {
        workspace.scan();
        example_rows(workspace, title, ("MATCH", "MATCH"))
    };
    let kpi = |portal| strings([portal, "comp:ana/sales.dash|kpi1", "ana/detail.rpt"]);
    let list = |portal| {
        strings([
            portal,
            "comp:ana/sales.dash|list1",
            "app/portal.app/note.spg",
        ])
    };
    let [tpg, mpg] = ["app/portal.app/index.tpg", "app/portal.app/index_PC.mpg"];
    let workspace = Workspace::new("drill-down", BACKENDS[0]);
    let all = vec![kpi(tpg), list(tpg), kpi(mpg), list(mpg)];
    assert_eq!(columns(&rows(&workspace), [0, 3, 6]), all);

    let dashboard = workspace.project().join("ana/sales.dash");
    let original = std::fs::read(&dashboard).expect("read");
    type Change = fn(&mut Value);
    let changes: [(&str, Change); 3] = [
        ("removed action", |kpi| {
            kpi["actions"].as_array_mut().expect("actions").remove(0);
        }),
        ("switched-off action", |kpi| {
            kpi["actions"][0]["enabled"] = json!(false);
        }),
        ("broken index", |kpi| {
            kpi["actions"][0]["path"] = json!(99);
        }),
    ];
    for (case, change) in changes {
        workspace.edit("ana/sales.dash", |document| {
            change(component_mut(document, "kpi1").expect("kpi1"));
        });
        let left = columns(&rows(&workspace), [0, 3, 6]);
        assert_eq!(left, vec![list(tpg), list(mpg)], "{case}");
        std::fs::write(&dashboard, &original).expect("restore");
    }

    // 组件和上级菜单被隐藏：路径都在，证据在各自的 meta 上
    workspace.edit("ana/sales.dash", |document| {
        component_mut(document, "kpi1").expect("kpi1")["visible"] = json!("false");
    });
    workspace.edit("app/portal.app/index.tpg", |document| {
        document["resourceRoot"]["children"][0]["visible"] = json!(false);
    });
    let hidden = rows(&workspace);
    assert_eq!(columns(&hidden, [0, 3, 6]), all);
    for row in &hidden {
        let has = |column: usize, part: &str| row[column].as_str().expect("text").contains(part);
        assert_eq!(has(1, r#""visibility":"hidden""#), row[0] == json!(tpg));
        assert_eq!(has(4, r#""visible":"false""#), has(3, "kpi1"));
    }
}

/// 按 id 找到页面文件里的一个组件。
fn component_mut<'a>(node: &'a mut Value, id: &str) -> Option<&'a mut Value> {
    if node.get("type").is_some() && node.get("id") == Some(&json!(id)) {
        return Some(node);
    }
    match node {
        Value::Array(items) => items.iter_mut().find_map(|item| component_mut(item, id)),
        Value::Object(object) => object
            .values_mut()
            .find_map(|value| component_mut(value, id)),
        _ => None,
    }
}
