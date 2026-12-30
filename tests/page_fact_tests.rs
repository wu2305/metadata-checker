//! 页面上写着什么、按钮会做什么：图里记的每一条都要与平台实际执行的一致。
//!
//! 期望值按平台规则从夹具内容手工推出，不取自扫描结果。
#![cfg(all(feature = "cli-local", feature = "grafeo-store"))]

#[path = "support/active_grafeo.rs"]
mod active_grafeo;

use metadata_checker::graph_grafeo::GrafeoQueryReader;
use metadata_checker::ownership::ProjectBinding;
use metadata_checker::scanner::indexer::ProjectIndexer;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

const PAGE: &str = "app/a.app/page.spg";
const OTHER: &str = "app/a.app/other.spg";

struct Project {
    root: PathBuf,
    /// 源文件所在的文件夹名。
    folder: String,
    binding: ProjectBinding,
}

impl Project {
    fn new(case: &str) -> Self {
        Self::named(case, "project", "grafeo-tests")
    }

    fn named(case: &str, folder: &str, project_ref: &str) -> Self {
        let root = std::env::temp_dir().join(format!("mc-facts-{case}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let project = Self {
            root,
            folder: folder.to_string(),
            binding: ProjectBinding::new(project_ref).expect("binding"),
        };
        for (path, columns) in [
            ("data/tables/orders.tbl", ["id", "amount", "status"]),
            ("data/tables/archive.tbl", ["id", "total", "owner"]),
        ] {
            let columns = columns.map(|name| json!({"name": name, "dbfield": name}));
            project.write(path, &json!({"dimensions": columns, "properties": {}}));
        }
        project
    }

    fn sources(&self) -> PathBuf {
        self.root.join(&self.folder)
    }

    fn db(&self) -> PathBuf {
        self.root.join("db").join("graph.grafeo")
    }

    fn write_text(&self, path: &str, text: &str) {
        let path = self.sources().join(path);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("create folder");
        std::fs::write(path, text).expect("write file");
    }

    fn write(&self, path: &str, content: &Value) {
        self.write_text(path, &content.to_string());
    }

    fn scan_folder(&self, folder: &Path) {
        std::fs::create_dir_all(self.db().parent().expect("parent")).expect("db folder");
        ProjectIndexer::scan_with_diagnostics_for_project(folder, &self.db(), &self.binding)
            .expect("scan project");
    }

    fn scan(&self) {
        self.scan_folder(&self.sources());
    }

    /// 只有一个页面 [`PAGE`] 时的扫描。
    fn with_page(case: &str, components: Value) -> Self {
        let project = Self::new(case);
        project.write(PAGE, &page(components));
        project.scan();
        project
    }

    fn table(&self, query: &str) -> Value {
        let reader =
            GrafeoQueryReader::open_active(&self.db(), Some(&self.binding)).expect("open graph");
        let table = reader.query_gql_read_only(query, 10_000).expect("query");
        table.to_json()
    }

    fn rows(&self, query: &str) -> Vec<Vec<Value>> {
        serde_json::from_value(self.table(query)["rows"].clone()).expect("rows")
    }

    fn meta(&self, id: &str) -> Value {
        let rows = self.rows(&format!("MATCH (n:Node) WHERE n.id = '{id}' RETURN n.meta"));
        assert_eq!(rows.len(), 1, "没有节点 {id}");
        serde_json::from_str(rows[0][0].as_str().expect("meta")).expect("json")
    }

    /// `owner` 出发的全部边，写成 `<边类型> <目标 id>`；省略本页前缀。
    fn links(&self, owner: &str) -> BTreeSet<String> {
        let rows = self.rows(&format!(
            "MATCH (a:Node)-[r]->(b:Node) WHERE a.id = '{owner}' RETURN type(r), b.id"
        ));
        let text = |value: &Value| value.as_str().expect("text").to_string();
        rows.iter()
            .map(|row| {
                let target = text(&row[1]).replace(&format!("{PAGE}|"), "");
                format!("{} {target}", text(&row[0]))
            })
            .collect()
    }

    /// 每个有诊断的文件：`(路径, 诊断原文)`。
    fn diagnostics(&self) -> Vec<(String, String)> {
        let rows = self.rows(
            "MATCH (s:IndexState) WHERE s.key STARTS WITH 'scanner_entry:' \
             RETURN s.key, s.value ORDER BY s.key",
        );
        let text = |value: &Value| value.as_str().expect("text").to_string();
        rows.iter()
            .map(|row| {
                let key = text(&row[0]);
                let path = key.trim_start_matches("scanner_entry:").to_string();
                (path, text(&row[1]))
            })
            .collect()
    }

    /// 同一动作对同一列可以先校验再写入，两条伴随边分别核对。
    fn action_fields(&self, id: &str, operation: &str) -> BTreeSet<String> {
        self.rows(&format!(
            "MATCH (a:Node)-[r:FieldWrite]->(b:Node) WHERE a.id = '{}' RETURN r.meta, b.id",
            action(id)
        ))
        .into_iter()
        .filter_map(|row| {
            let meta: Value = serde_json::from_str(row[0].as_str().unwrap()).unwrap();
            (meta["operation"] == operation)
                .then(|| row[1].as_str().unwrap().replace(&format!("{PAGE}|"), ""))
        })
        .collect()
    }

    /// 读不成而被跳过的文件。
    fn skipped(&self) -> Vec<String> {
        let entries = self.diagnostics().into_iter();
        entries
            .filter(|(_, entry)| entry.contains("SCANNER_FILE_PARSE_FAILED"))
            .map(|(path, _)| path)
            .collect()
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        // 临时目录，清理失败不影响结果
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn page(components: Value) -> Value {
    json!({
        "params": [
            {"id": "param1", "name": "order_id", "value": "42"},
            {"id": "param2", "name": "reply"}
        ],
        "sources": [
            {"id": "model1", "modelType": "dwtable", "path": "$DATA:/orders.tbl"},
            {"id": "model2", "modelType": "dwtable", "path": "$DATA:/archive.tbl"}
        ],
        "canvas": {"id": "canvas", "type": "canvas", "components": components}
    })
}

fn component(id: &str) -> String {
    format!("comp:{PAGE}|{id}")
}

fn action(id: &str) -> String {
    format!("action:{PAGE}|button1|{id}")
}

/// 一个带这些动作的按钮。
fn button(actions: Value) -> Value {
    json!({"id": "button1", "type": "button", "actions": actions})
}

fn set(links: &[&str]) -> BTreeSet<String> {
    links.iter().map(|link| link.to_string()).collect()
}

/// 目的：禁用条件不能读成「可用条件」，意思正好相反；开关没选「条件」的不入图。
#[test]
fn conditions_say_what_they_do_and_only_when_switched_on() {
    let project = Project::with_page(
        "conditions",
        json!([
            {"id": "input1", "type": "input"},
            {"id": "button1", "type": "button",
             "visible": "condition", "visibleCondition": "input1.value='1'",
             "disable": "condition", "disableCondition": "input1.value='2'"},
            {"id": "button2", "type": "button",
             "visible": "true", "visibleCondition": "input1.value='3'",
             "disableCondition": "input1.value='4'"}
        ]),
    );
    let rows = project
        .rows("MATCH (n:Node) WHERE n.node_type = 'Condition' RETURN n.id, n.meta ORDER BY n.id");
    let found: Vec<(String, String, String)> = rows
        .iter()
        .map(|row| {
            let meta: Value = serde_json::from_str(row[1].as_str().expect("meta")).expect("json");
            let text = |value: &Value| value.as_str().expect("text").to_string();
            (
                text(&row[0]).replace(&format!("cond:{PAGE}|"), ""),
                text(&meta["condition_type"]),
                text(&meta["raw_expr"]),
            )
        })
        .collect();
    let expected = [
        (
            "button1#disableCondition#1",
            "DisableCondition",
            "input1.value='2'",
        ),
        (
            "button1#visibleCondition#0",
            "VisibleCondition",
            "input1.value='1'",
        ),
    ];
    let expected = expected.map(|(id, kind, text)| (id.into(), kind.into(), text.into()));
    assert_eq!(found, expected);
}

/// 目的：`matchAll: false` 是「或」；右值是列表、数字时也要看得到；没有填右值的条件平台不执行。
#[test]
fn filters_keep_their_alternatives_and_values() {
    let project = Project::new("filters");
    let mut content = page(json!([]));
    content["sources"][0]["filter"] = json!({"matchAll": false, "clauses": [
        {"leftExp": "model1.status", "operator": "in", "rightValue": ["1", "2"]},
        {"leftExp": "model1.amount", "operator": ">", "rightValue": 100},
        {"leftExp": "model1.id", "operator": "=", "rightValue": ""}
    ]});
    content["sources"][1]["filter"] = json!({"matchAll": true, "clauses": [
        {"leftExp": "model2.owner", "operator": "=", "rightValue": "a"},
        {"leftExp": "model2.total", "operator": "is not null"}
    ]});
    project.write(PAGE, &content);
    project.scan();
    let filters = |source: &str| -> Vec<(String, Value)> {
        let rows = project.rows(&format!(
            "MATCH (n:Node) WHERE n.id STARTS WITH 'cond:{PAGE}|{source}#filter#' \
             RETURN n.meta ORDER BY n.id"
        ));
        let metas = rows.iter().map(|row| {
            serde_json::from_str::<Value>(row[0].as_str().expect("meta")).expect("json")
        });
        metas
            .map(|meta| {
                let text = meta["raw_expr"].as_str().expect("text").to_string();
                (text, meta["combined_with"].clone())
            })
            .collect()
    };
    assert_eq!(
        filters("model1"),
        [
            ("model1.status in ('1', '2')".to_string(), json!("OR")),
            ("model1.amount > 100".to_string(), json!("OR")),
        ]
    );
    assert_eq!(
        filters("model2"),
        [
            ("model2.owner = 'a'".to_string(), Value::Null),
            ("model2.total is not null".to_string(), Value::Null),
        ]
    );
}

/// 目的：关闭弹窗的动作连到它关掉的那一层，不连到按钮自己。
#[test]
fn closing_a_dialog_points_at_the_nearest_dialog() {
    let close = json!([{"id": "a1", "actionType": "closeDialog"}]);
    let project = Project::with_page(
        "dialogs",
        json!([
            {"id": "dialog1", "type": "dialog", "name": "外层", "components": [
                {"id": "dialog2", "type": "dialog", "name": "选择客户", "components": [
                    {"id": "panel1", "type": "panel", "components": [button(close.clone())]}
                ]}
            ]},
            {"id": "button2", "type": "button", "actions": close}
        ]),
    );
    assert_eq!(
        project.links(&action("a1")),
        set(&["ActionControlsComponent comp:dialog2"])
    );
    // 不在弹窗里：关掉的是打开本页的那一层，本页说不出是哪一个
    assert_eq!(
        project.links(&format!("action:{PAGE}|button2|a1")),
        BTreeSet::new()
    );
    assert_eq!(
        project.meta(&component("dialog2"))["properties"]["name"],
        json!("选择客户")
    );
}

/// 目的：更新、删除影响哪些行必须看得出来；没有写明时是当前行，不是全表。
#[test]
fn updates_and_deletes_say_which_rows() {
    let keys = json!([{"name": "id", "value": "param1", "valueType": "exp"}]);
    let project = Project::with_page(
        "rows",
        json!([button(json!([
            {"id": "a1", "actionType": "deleteData", "dataSet": "model2"},
            {"id": "a2", "actionType": "updateData", "dataSet": "model2",
             "dataRange": "primaryKey", "primaryKeyFieldValues": keys,
             "fieldValues": [{"name": "total", "value": "1", "valueType": "const"}]},
            {"id": "a3", "actionType": "deleteData", "dataSet": "model2", "dataRange": "all",
             "primaryKeyFieldValues": keys}
        ]))]),
    );
    let settings = |id: &str| project.meta(&action(id))["settings"].clone();
    assert_eq!(
        settings("a1"),
        json!({"dataSet": "model2", "dataRange": "currentRow"})
    );
    assert_eq!(
        settings("a2"),
        json!({"dataSet": "model2", "dataRange": "primaryKey", "primaryKeyFieldValues": keys})
    );
    // 换回「全部」以后，以前填的主键条件仍在文件里，但不起作用
    assert_eq!(
        settings("a3"),
        json!({"dataSet": "model2", "dataRange": "all"})
    );
}

/// 目的：上传、签名、富文本附件把结果拆开写进几列，「谁写了这一列」必须查得到它们，提交动作
/// 也要包括这些列；写法以 `moreFields` 里的列名和各属性为准，没打开的附件上传不算。
#[test]
fn uploads_and_signatures_write_their_columns() {
    let project = Project::with_page(
        "uploads",
        json!([
            {"id": "input1", "type": "input", "submitField": "model1.status"},
            {"id": "upload1", "type": "upload", "submitData": true, "dataSet": "model2",
             "fileId": "id", "fileContent": "model2.total", "fileName": "",
             "moreFields": [{"name": "owner", "valueType": "exp", "value": "input1.value"}]},
            {"id": "upload2", "type": "upload", "submitData": false, "dataSet": "MODEL1",
             "fileId": "Model1.id", "moreFields": true},
            {"id": "upload3", "type": "upload", "submitData": false, "dataSet": "model1",
             "fileId": "model1.id"},
            {"id": "sign1", "type": "signinput", "dataSet": "model1", "contentField": "amount"},
            {"id": "rich1", "type": "richtextinput", "submitField": "model1.amount",
             "attachUploadEnable": false, "dataSet": "model2", "fileId": "id"},
            button(json!([
                {"id": "a1", "actionType": "submitData"},
                {"id": "a2", "actionType": "submitData", "submitRange": "component",
                 "submitComponent": ["upload1"]}
            ]))
        ]),
    );
    // 页面里的数据源字段与它背后的表列各有一条边，这里看表列
    let writes = |owner: String| -> BTreeSet<String> {
        let links = project.links(&owner).into_iter();
        links
            .filter_map(|link| {
                Some(
                    link.strip_prefix("FieldWrite field:data/tables/")?
                        .to_string(),
                )
            })
            .collect()
    };
    let upload = set(&["archive.tbl|id", "archive.tbl|total", "archive.tbl|owner"]);
    assert_eq!(writes(component("upload1")), upload);
    // getModel 区分大小写，MODEL1 和 Model1 都不能解析成 model1。
    assert!(writes(component("upload2")).is_empty());
    assert_eq!(writes(component("upload3")), set(&["orders.tbl|id"]));
    assert_eq!(writes(component("sign1")), set(&["orders.tbl|amount"]));
    assert_eq!(writes(component("rich1")), set(&["orders.tbl|amount"]));
    // 说明为什么写：组件整体读数据集、依赖输入框，但不「读」它写的列
    let links = project.links(&component("upload1"));
    assert!(links.contains("Writes model:data/tables/archive.tbl"));
    assert!(
        links.contains(
            &format!("DependsOn {}", component("input1")).replace(&format!("{PAGE}|"), "")
        )
    );
    assert!(
        !links.iter().any(|link| link.starts_with("Reads field:")),
        "{links:?}"
    );

    let mut all = upload.clone();
    // `upload3` 有列绑定，但未启用提交
    all.extend(set(&["orders.tbl|status", "orders.tbl|amount"]));
    assert_eq!(writes(action("a1")), all);
    assert_eq!(writes(action("a2")), upload);
    let diagnostics = project.diagnostics();
    let entries: Vec<_> = diagnostics
        .iter()
        .map(|(path, text)| {
            let value: Value = serde_json::from_str(text).unwrap();
            if path != PAGE {
                assert!(
                    value["occurrences"].as_array().is_none_or(Vec::is_empty),
                    "{path} {value}"
                );
            }
            (path, value)
        })
        .collect();
    let entry = &entries.iter().find(|(path, _)| *path == PAGE).unwrap().1;
    let issues = entry["occurrences"].as_array().unwrap();
    assert_eq!(issues.len(), 2, "{issues:?}");
    let paths = issues
        .iter()
        .map(|d| {
            assert_eq!(d["code"], "SCANNER_UNRESOLVED_REFERENCE");
            d["location"]["json_path"].as_str().unwrap().to_owned()
        })
        .collect::<BTreeSet<_>>();
    assert_eq!(
        paths,
        set(&[
            "canvas.components[2].fileId",
            "canvas.components[2].dataSet"
        ])
    );
}

/// 目的：重置几个组件时，不写任何列的那个也要连上，不因为别的组件写列而漏掉。
#[test]
fn resetting_components_keeps_the_ones_without_a_column() {
    let project = Project::with_page(
        "reset",
        json!([
            {"id": "input1", "type": "input"},
            {"id": "upload1", "type": "upload", "dataSet": "model2", "fileId": "id"},
            button(json!([{"id": "a1", "actionType": "resetData", "submitRange": "component",
                           "submitComponent": ["input1", "upload1"]}]))
        ]),
    );
    let links = project.links(&action("a1"));
    assert!(links.contains("ActionLoadsData comp:input1"), "{links:?}");
    let table = "ActionLoadsData model:data/tables/archive.tbl";
    assert!(links.contains(table), "{links:?}");
}

/// 目的：上传组件写了表里没有的列时要报告，不能悄悄漏掉。
#[test]
fn an_upload_column_missing_from_the_table_is_reported() {
    let project = Project::with_page(
        "upload-missing",
        json!([{"id": "upload1", "type": "upload", "dataSet": "model2", "fileId": "gone"}]),
    );
    let entry = &project.diagnostics()[0].1;
    assert!(entry.contains("has no column gone"), "{entry}");
}

/// 目的：按主键更新、删除时，靠哪一列找到行必须能从列查到；没有用上的主键设置不算。
#[test]
fn actions_that_find_rows_by_key_read_the_key_column() {
    let keys = json!([{"name": "id", "value": "param1", "valueType": "exp"}]);
    let project = Project::with_page(
        "key-reads",
        json!([button(json!([
            {"id": "a1", "actionType": "deleteData", "dataSet": "model2",
             "dataRange": "primaryKey", "primaryKeyFieldValues": keys},
            {"id": "a2", "actionType": "deleteData", "dataSet": "model2",
             "dataRange": "checked", "primaryKeyFieldValues": keys}
        ]))]),
    );
    let key = "ActionReads field:data/tables/archive.tbl|id";
    assert!(project.links(&action("a1")).contains(key));
    assert!(!project.links(&action("a2")).contains(key));
}

/// 目的：分页取值由平台提供，不是表里的列；报告它们只会把真正的错误淹没。
#[test]
fn paging_values_are_not_reported_as_missing_columns() {
    let project = Project::with_page(
        "paging",
        json!([{"id": "text1", "type": "text",
                "value": "${model1.rowCount__} ${model1.hasNextPage__} ${model1.gone}"}]),
    );
    let entry = &project.diagnostics()[0].1;
    assert!(entry.contains("no column gone"), "{entry}");
    assert!(!entry.contains("no column rowCount__"), "{entry}");
    assert!(!entry.contains("no column hasNextPage__"), "{entry}");
}

/// 目的：一个名称或内容古怪的文件不能让整个项目建不成图，也不能不声不响地不见了；
/// 修好以后要能照常读到。
#[cfg(unix)]
#[test]
fn odd_files_are_reported_one_by_one_and_do_not_stop_the_scan() {
    let project = Project::new("odd-files");
    let content = page(json!([{"id": "input1", "type": "input", "submitField": "model1.status"}]));
    project.write(PAGE, &content);
    for path in [
        "app/a.app/x|y.spg",
        "app/b|c.app/page.spg",
        "app/a.app/x|y.action.ts",
        "app/a.app/x\\y.spg",
        "app/a.app/LOUD.SPG",
    ] {
        project.write(path, &content);
    }
    project.write_text("app/a.app/list.spg", "[]");
    let link = |target: &str, path: &str| {
        std::os::unix::fs::symlink(target, project.sources().join(path)).expect("link");
    };
    link("/nonexistent", "data/tables/gone.tbl");
    link("..", "app/loop");
    project.scan();
    let mut odd = vec![
        "app/a.app/LOUD.SPG",
        "app/a.app/list.spg",
        "app/a.app/x\\y.spg",
        "app/a.app/x|y.action.ts",
        "app/a.app/x|y.spg",
        "app/b|c.app/page.spg",
        "app/loop",
        "data/tables/gone.tbl",
    ];
    assert_eq!(project.skipped(), odd);
    let pages = "MATCH (n:Node) WHERE n.node_type = 'Page' RETURN n.id";
    assert_eq!(
        project.rows(pages),
        vec![vec![json!(format!("page:{PAGE}"))]]
    );

    // 没有新的变化时，报告仍在
    project.scan();
    assert_eq!(project.skipped(), odd);

    let folder = project.sources().join("app/a.app");
    std::fs::rename(folder.join("LOUD.SPG"), folder.join("loud.spg")).expect("rename");
    std::fs::remove_file(project.sources().join("app/loop")).expect("remove link");
    project.scan();
    odd.retain(|path| !["app/a.app/LOUD.SPG", "app/loop"].contains(path));
    assert_eq!(project.skipped(), odd);
    assert_eq!(project.rows(pages).len(), 2);
}

/// 目的：平台自己读得出来的文件（带 BOM、说明文字里有半个表情符号）不能整个丢掉，表、页面、
/// 看板都一样。
#[test]
fn files_the_platform_can_read_are_read() {
    let project = Project::new("tolerant");
    let table = r#"{"dimensions": [{"name": "id", "dbfield": "id", "desc": "\ud83d"}]}"#;
    project.write_text("data/tables/orders.tbl", &format!("\u{feff}{table}"));
    let content = page(json!([
        {"id": "input1", "type": "input", "submitField": "model1.id", "desc": "half"}
    ]));
    let content = content.to_string().replace("half", "\\ud83d");
    project.write_text(PAGE, &format!("\u{feff}{content}"));
    let dash = json!({
        "sources": [{"id": "model1", "path": "$DATA:/orders.tbl"}],
        "canvas": {"id": "canvas", "type": "canvas", "components": [
            {"id": "kpi1", "type": "kpi",
             "dataDefinitions": {"measure": [{"id": "m1", "exp": "model1.id"}]}}
        ]}
    });
    project.write_text("ana/board.dash", &format!("\u{feff}{dash}"));
    project.scan();
    assert_eq!(project.skipped(), Vec::<String>::new());
    let users = "MATCH (a:Node)-[r]->(b:Node) WHERE b.id = 'field:data/tables/orders.tbl|id' \
                 AND a.node_type IN ['Component', 'Condition'] RETURN a.id";
    let users = json!(project.rows(users)).to_string();
    assert!(
        users.contains("input1") && users.contains("kpi1"),
        "{users}"
    );
}

/// 目的：看板里重复的数据源 id、同一数据源里重名的自定义字段要各有节点并报告，不能让整个项目
/// 建不成图。
#[test]
fn repeated_names_on_a_dashboard_are_reported() {
    let project = Project::new("repeated-names");
    let field = |exp: &str| json!({"name": "rate", "dbfield": "RATE", "exp": exp});
    let source = |exps: [&str; 2]| json!({"id": "model1", "path": "$DATA:/orders.tbl", "customFields": exps.map(field)});
    project.write(
        "ana/board.dash",
        &json!({
            "sources": [source(["amount", "status"]), source(["id", "status"])],
            "canvas": {"id": "canvas", "type": "canvas"}
        }),
    );
    project.scan();
    let entry = &project.diagnostics()[0].1;
    for problem in [
        "source model1 defines the custom field RATE more than once",
        "source id model1 is used more than once",
    ] {
        assert!(entry.contains(problem), "{entry}");
    }
    let nodes = project
        .rows("MATCH (n:Node) WHERE n.id CONTAINS '#customFields.RATE#' RETURN n.id ORDER BY n.id");
    let nodes = nodes.iter().map(|row| row[0].as_str().expect("id"));
    let names: Vec<_> = nodes
        .map(|id| id.rsplit('|').next().expect("name"))
        .collect();
    assert_eq!(
        names,
        [
            "model1#customFields.RATE#0",
            "model1#customFields.RATE#1",
            "model1@2#customFields.RATE#0",
            "model1@2#customFields.RATE#1",
        ]
    );
}

/// 目的：给重复的数据源编号时不能占用文件里声明过的 id，否则写明的引用会连到另一张表。
#[test]
fn numbering_a_repeated_source_keeps_declared_ids() {
    let project = Project::new("declared-ids");
    let source = |id: &str, table: &str| json!({"id": id, "path": format!("$DATA:/{table}.tbl")});
    project.write(
        "ana/board.dash",
        &json!({
            "sources": [source("model1", "orders"), source("model1", "orders"),
                        source("Model1@2", "archive")],
            "canvas": {"id": "canvas", "type": "canvas", "components": [
                {"id": "kpi1", "type": "kpi",
                 "dataDefinitions": {"measure": [{"id": "m1", "exp": "model1@2.total"}]}}
            ]}
        }),
    );
    project.scan();
    let entry = &project.diagnostics()[0].1;
    assert!(entry.contains("used more than once"), "{entry}");
    let sources =
        project.rows("MATCH (u:Node)-[r:UiToTable]->(t:Node) RETURN r.meta, t.id ORDER BY t.id");
    let archive = sources[0][0].as_str().expect("meta");
    assert!(archive.contains("\"Model1@2\""), "{sources:?}");
}

/// 目的：参数由谁赋值要能从图里查到，包括接口返回值、识别结果和内嵌页面。
#[test]
fn every_writer_of_a_parameter_is_linked() {
    let project = Project::new("setters");
    project.write(
        OTHER,
        &json!({
            "params": [{"id": "p1", "name": "customer"}],
            "canvas": {"id": "canvas", "type": "canvas"}
        }),
    );
    let mut content = page(json!([
        {"id": "input1", "type": "input"},
        {"id": "embed1", "type": "embedsuperpage", "resPath": 0,
         "params": [{"name": "customer", "value": "input1.value"}]},
        button(json!([
            {"id": "a1", "actionType": "webAPI", "url": "/api/x?key=hidden",
             "setResponseToVar": true, "responseToVarName": "param2",
             "params": [{"name": "token", "value": "hidden"}]},
            {"id": "a2", "actionType": "webAPI", "url": "/api/x",
             "responseToVarName": "param2"},
            {"id": "a3", "actionType": "ocr", "setCompValue": true, "compValues": [
                {"name": "input1", "value": "number", "type": "field"},
                {"name": "param1", "value": "name", "type": "field"}
            ]}
        ]))
    ]));
    content["referenceResources"] = json!(["other.spg"]);
    project.write(PAGE, &content);
    project.scan();
    let sets = "ActionSetsParam param:order_id";
    let replies = "ActionSetsParam param:reply";
    assert!(project.links(&action("a1")).contains(replies));
    assert!(!project.links(&action("a2")).contains(replies));
    let recognised = project.links(&action("a3"));
    assert!(recognised.contains(sets), "{recognised:#?}");
    assert!(recognised.contains("ActionControlsComponent comp:input1"));
    let embedded = project.links(&component("embed1"));
    let passes = format!("PassesParam param:{OTHER}|customer");
    assert!(embedded.contains(&passes), "{embedded:#?}");

    let everything = project.rows("MATCH (n:Node) RETURN n.meta");
    let edges = project.rows("MATCH (:Node)-[r]->(:Node) RETURN r.meta");
    let stored = format!("{everything:?}{edges:?}");
    assert!(!stored.contains("hidden"), "接口的密钥不得入图");
    assert_eq!(
        project.meta(&format!("param:{PAGE}|order_id"))["defaultValue"],
        json!("42")
    );
}

/// 目的：刷新动作没有选数据源时刷新全部，图里不能是「什么也没刷新」。
#[test]
fn refreshing_without_a_choice_refreshes_every_source() {
    let project = Project::with_page(
        "refresh",
        json!([button(json!([
            {"id": "a1", "actionType": "refreshModels"},
            {"id": "a2", "actionType": "refreshModels", "models": ["model2"]}
        ]))]),
    );
    let loads = |id: &str| -> BTreeSet<String> {
        let links = project.links(&action(id)).into_iter();
        links.filter(|link| link.contains("Loads")).collect()
    };
    assert_eq!(
        loads("a1"),
        set(&[
            "ActionLoadsData model:data/tables/archive.tbl",
            "ActionLoadsData model:data/tables/orders.tbl",
            "ActionLoadsData model:model1",
            "ActionLoadsData model:model2",
        ])
    );
    assert_eq!(
        loads("a2"),
        set(&[
            "ActionLoadsData model:data/tables/archive.tbl",
            "ActionLoadsData model:model2",
        ])
    );
}

/// 目的：使用者看到的文字和输入限制要能查到：标题、必填、禁用、选项、提示。
#[test]
fn what_the_user_sees_is_in_the_graph() {
    let options = json!([["1", "同意"], ["2", "拒绝"]]);
    let project = Project::with_page(
        "texts",
        json!([
            {"id": "input1", "type": "input", "title": {"value": "审批意见"}, "notNull": true,
             "disable": "true", "validEnabled": true, "validExp": "len(input1.value)>3",
             "validMessage": "至少四个字"},
            {"id": "input2", "type": "input", "validMessage": "没有启用", "notNull": false},
            {"id": "radio1", "type": "radio", "options": options},
            button(json!([
                {"id": "a1", "actionType": "showMessage", "message": "已提交"},
                {"id": "a2", "actionType": "setComponentProperty", "targetComponent": "input1",
                 "propertyName": "disable", "propertyValue": "false"},
                {"id": "a3", "actionType": "deleteData", "dataSet": "model1",
                 "confirmMsg": "没有启用"}
            ]))
        ]),
    );
    let shown = project.meta(&component("input1"))["properties"].clone();
    for (key, expected) in [
        ("title", "审批意见"),
        ("notNull", "true"),
        ("disable", "true"),
        ("validMessage", "至少四个字"),
    ] {
        assert_eq!(shown[key], json!(expected), "{key}：{shown}");
    }
    let unset = project.meta(&component("input2"))["properties"].clone();
    assert_eq!(unset.get("validMessage"), None);
    assert_eq!(unset.get("notNull"), None);
    assert_eq!(project.meta(&component("radio1"))["options"], options);
    let settings = |id: &str| project.meta(&action(id))["settings"].clone();
    assert_eq!(settings("a1"), json!({"message": "已提交"}));
    assert_eq!(settings("a2")["propertyName"], json!("disable"));
    assert_eq!(settings("a2")["propertyValue"], json!("false"));
    assert_eq!(settings("a3").get("confirmMsg"), None);
}

/// 目的：接口动作默认开成功提示、关失败提示。切换后只保留实际会显示的文字。
#[test]
fn web_api_messages_follow_the_action_defaults_and_switches() {
    let project = Project::with_page(
        "api-messages",
        json!([button(json!([
            {"id":"a1","actionType":"webAPI","url":"/a","successMsg":"ok","errorMsg":"off"},
            {"id":"a2","actionType":"webAPI","url":"/b","successMsg":"off","errorMsg":"failed",
              "showSuccessMsg":false,"showErrorMsg":true,"successCondition":"1=1","closeWhenSuccess":false}
        ]))]),
    );
    let settings = |id: &str| project.meta(&action(id))["settings"].clone();
    assert_eq!(settings("a1")["closeWhenSuccess"], true);
    assert_eq!(settings("a2")["closeWhenSuccess"], false);
    assert_eq!(settings("a1")["successMsg"], "ok");
    assert_eq!(settings("a1").get("errorMsg"), None);
    assert_eq!(settings("a2").get("successMsg"), None);
    assert_eq!(settings("a2")["errorMsg"], "failed");
    assert_eq!(settings("a2")["successCondition"], "1=1");
    assert_eq!(settings("a2")["showSuccessMsg"], false);
}

/// 目的：`/项目名/…` 按绑定的项目名解析，与检出的文件夹叫什么、从哪一层扫描无关。
#[test]
fn absolute_paths_follow_the_project_name_not_the_folder() {
    let mut content = page(json!([]));
    content["sources"][0]["path"] = json!("/sales/data/tables/orders.tbl");
    let reads = |project: &Project| -> usize {
        let rows = project.rows(
            "MATCH (a:Node)-[r]->(b:Node) WHERE a.path = 'app/a.app/page.spg' \
             AND b.id ENDS WITH 'data/tables/orders.tbl' RETURN b.id",
        );
        assert_eq!(project.skipped(), Vec::<String>::new());
        rows.len()
    };
    let same = Project::named("folder-same", "sales", "sales");
    same.write(PAGE, &content);
    same.scan();
    let expected = reads(&same);
    assert!(expected > 0);

    let renamed = Project::named("folder-renamed", "checkout-1", "customer/sales");
    renamed.write(PAGE, &content);
    renamed.scan();
    assert_eq!(reads(&renamed), expected);
}

/// 目的：写坏的文件只影响自己；每个都在诊断里，其余页面照常入图。
#[test]
fn broken_files_are_skipped_and_named() {
    let project = Project::new("broken");
    project.write(PAGE, &page(json!([button(json!([]))])));
    project.write_text("app/a.app/bad1.spg", "{ not json");
    let broken = [
        (
            "app/a.app/bad2.spg",
            json!([{"id": "a|b", "type": "button"}]),
        ),
        (
            "app/a.app/bad3.spg",
            json!([{"id": ["b"], "type": "button"}]),
        ),
        (
            "app/a.app/bad4.spg",
            json!([{"id": "b", "type": "button", "actions": [{"id": "x"}, "y"]}]),
        ),
    ];
    for (path, components) in &broken {
        project.write(path, &page(components.clone()));
    }
    project.scan();
    let mut expected = vec!["app/a.app/bad1.spg"];
    expected.extend(broken.iter().map(|(path, _)| *path));
    assert_eq!(project.skipped(), expected);
    assert_eq!(
        project.links(&component("canvas")),
        set(&["Contains comp:button1"])
    );
}

/// 目的：列名、动作 id 以 `#` 结尾是合法的（`SERIAL#`），不能使构建中止。
#[test]
fn names_may_end_with_the_separator_of_condition_ids() {
    let project = Project::new("hash");
    project.write(
        "data/tables/serial.tbl",
        &json!({"properties": {}, "dimensions": [
            {"name": "号", "dbfield": "ID"},
            {"name": "序列", "dbfield": "SERIAL#", "exp": "left(号,4)"},
            {"dbfield": "NAMELESS", "exp": "left(号,2)", "desc": null}
        ]}),
    );
    project.write(
        PAGE,
        &page(json!([button(json!([
            {"id": "#", "actionType": "refreshModels", "enabled": "condition",
             "conditionExp": "param1='1'"}
        ]))])),
    );
    project.scan();
    assert_eq!(project.skipped(), Vec::<String>::new());
    let column = "field:data/tables/serial.tbl|SERIAL#";
    assert_eq!(
        project.links(column),
        set(&["DerivesFrom cond:data/tables/serial.tbl|$table#column.SERIAL##0"])
    );
}

/// 目的：查询里写错的名称要说出来，否则「0 行」会被读成「没有」。
#[test]
fn misspelled_names_in_a_query_are_reported() {
    let project = Project::with_page("names", json!([button(json!([]))]));
    let warnings = |query: &str| -> Vec<String> {
        let table = project.table(query);
        let warnings = table.get("warnings").cloned().unwrap_or(json!([]));
        serde_json::from_value(warnings).expect("warnings")
    };
    for query in [
        "MATCH (n:Node) WHERE n.node_type = 'Component' RETURN n.id, n.meta",
        "MATCH (a:Node)-[r:Contains]->(b:Node) RETURN r.meta, b.name",
        "MATCH (s:IndexState) RETURN s.key",
    ] {
        assert_eq!(warnings(query), Vec::<String>::new(), "{query}");
    }
    for (query, expected) in [
        (
            "MATCH (n:Component) RETURN n.id",
            "n.node_type = 'Component'",
        ),
        (
            "MATCH (n:Node)-[:Contain]->(m:Node) RETURN m.id",
            "Contains",
        ),
        (
            "MATCH (n:Node) WHERE n.node_type = 'component' RETURN n.id",
            "did you mean Component?",
        ),
        ("MATCH (n:Node) RETURN n.raw_expr", "a key inside meta"),
        ("MATCH (n:Node) RETURN n.nmae", "its properties are"),
    ] {
        let found = warnings(query);
        assert_eq!(found.len(), 1, "{query}：{found:?}");
        assert!(found[0].contains(expected), "{query}：{found:?}");
    }
}

/// 目的：源文件改过、增删过，图就是旧的；只碰了时间戳的不算。
#[test]
fn a_graph_older_than_its_files_is_recognised() {
    let project = Project::with_page("stale", json!([]));
    let is_current =
        || ProjectIndexer::is_graph_current(&project.sources(), &project.db()).expect("compare");
    assert!(is_current());
    project.write(PAGE, &page(json!([])));
    assert!(is_current(), "内容没变");
    project.write(PAGE, &page(json!([button(json!([]))])));
    assert!(!is_current(), "页面改了");
    project.scan();
    assert!(is_current());
    project.write(OTHER, &page(json!([])));
    assert!(!is_current(), "多了一个页面");
    project.scan();
    std::fs::remove_file(project.sources().join(OTHER)).expect("remove page");
    assert!(!is_current(), "少了一个页面");
}

/// 目的：旧只读句柄的查询结果，不能由刚刚发布的新一代图替它证明有效。
#[test]
fn a_query_is_checked_against_the_generation_it_read() {
    let project = Project::with_page("query-generation", json!([]));
    let reader =
        GrafeoQueryReader::open_active(&project.db(), Some(&project.binding)).expect("open");
    let current = || {
        ProjectIndexer::is_query_current(&project.sources(), &project.db(), &reader)
            .expect("compare")
    };
    assert!(current());
    project.write(OTHER, &page(json!([])));
    project.scan();
    assert!(ProjectIndexer::is_graph_current(&project.sources(), &project.db()).expect("new"));
    assert!(!current());
}

/// 目的：每次构建都整份写一个图库；旧的要删，只留当前和上一代。
#[test]
fn only_the_current_and_the_previous_graph_are_kept() {
    let project = Project::new("generations");
    for number in 0..5 {
        project.write(
            PAGE,
            &page(json!([{"id": format!("input{number}"), "type": "input"}])),
        );
        project.scan();
    }
    let folder = project.db().parent().expect("parent").to_path_buf();
    let names: Vec<String> = std::fs::read_dir(folder)
        .expect("list")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .to_string()
        })
        .collect();
    let graphs = names.iter().filter(|name| name.ends_with(".grafeo"));
    assert_eq!(graphs.count(), 2, "{names:?}");
    assert!(
        project
            .links(&component("canvas"))
            .contains("Contains comp:input4")
    );
}

/// 目的：打开「自动过滤」的输入组件会过滤数据，页面里却没有写成表达式；没写过滤哪一列的不过滤。
#[test]
fn inputs_that_filter_automatically_are_filters_of_the_source() {
    let project = Project::with_page(
        "auto-filter",
        json!([
            {"id": "input1", "type": "input", "autoFilter": true, "conditionField": "model1.status"},
            {"id": "input2", "type": "input", "autoFilter": true},
            {"id": "input3", "type": "input", "autoFilter": false, "conditionField": "model1.status"},
            {"id": "bar1", "type": "filterBar", "autoFilter": true, "dataSet": "model2", "comps": [
                {"id": "comp1", "type": "filterBar.comp", "field": "MODEL2.owner"},
                {"id": "sort1", "type": "filterBar.sortButton", "field": "model2.total"}
            ]}
        ]),
    );
    let rows = project
        .rows("MATCH (n:Node) WHERE n.id CONTAINS '#auto' RETURN n.id, n.meta ORDER BY n.id");
    let found: Vec<String> = rows
        .iter()
        .map(|row| {
            let id = row[0].as_str().expect("id");
            let meta: Value = serde_json::from_str(row[1].as_str().expect("meta")).expect("json");
            assert_eq!(meta["owner_type"], "ModelSource");
            format!(
                "{} {}",
                id.replace(&format!("cond:{PAGE}|"), ""),
                meta["effect_type"]
            )
        })
        .collect();
    assert_eq!(
        found,
        [
            "model1#autoFilter.input1#0 \"Filter\"",
            "model2#autoFilter.comp1#0 \"Filter\"",
            "model2#autoSort.sort1#0 \"Sort\"",
        ]
    );
    assert_eq!(
        project.links(&format!("cond:{PAGE}|model2#autoFilter.comp1#0")),
        set(&[
            "DependsOn comp:comp1",
            "DependsOn field:model2.owner",
            "DependsOn model:model2",
        ])
    );
}

/// 目的：`字段.维表的列` 用到维表那一列；写错的只连字段，日期的 `.year` 不是列。
#[test]
fn a_column_reached_through_a_field_is_the_dimension_tables_column() {
    let project = Project::new("dimension-columns");
    let table = |columns: Value| json!({"dimensions": columns, "properties": {}});
    let column = |name: &str| json!({"name": name, "dbfield": name});
    let keyed =
        |name: &str, path: &str| json!({"name": name, "dbfield": name, "dimensionPath": path});
    project.write(
        "data/tables/orders.tbl",
        &table(json!([
            column("id"),
            column("day"),
            keyed("customer", "$DATA:/customers.tbl")
        ])),
    );
    project.write(
        "data/tables/customers.tbl",
        &table(json!([
            column("id"),
            column("phone"),
            keyed("city", "$DATA:/cities.tbl")
        ])),
    );
    project.write(
        "data/tables/cities.tbl",
        &table(json!([column("id"), column("region")])),
    );
    let content = page(json!([
        {"id": "text1", "type": "text", "value": "${model1.customer.city.region}"},
        {"id": "text2", "type": "text", "value": "${model1.day.year}"},
        {"id": "text3", "type": "text", "value": "${model1.customer.nothing}"}
    ]));
    project.write(PAGE, &content);
    project.scan();
    let of_tables = |id: &str| -> BTreeSet<String> {
        let links = project.links(&component(id)).into_iter();
        links.filter(|link| link.contains("data/tables")).collect()
    };
    let expected = |columns: &[&str]| -> BTreeSet<String> {
        let link = |column: &&str| format!("Reads field:data/tables/{column}");
        columns.iter().map(link).collect()
    };
    let fields = |id: &str| -> BTreeSet<String> {
        let links = of_tables(id).into_iter();
        links.filter(|link| link.contains("field:")).collect()
    };
    assert_eq!(
        fields("text1"),
        expected(&[
            "orders.tbl|customer",
            "customers.tbl|city",
            "cities.tbl|region",
        ])
    );
    assert_eq!(fields("text2"), expected(&["orders.tbl|day"]));
    assert_eq!(fields("text3"), expected(&["orders.tbl|customer"]));

    // 换掉中间那张表的维表，没有改动的页面也要跟着变
    project.write(
        "data/tables/customers.tbl",
        &table(json!([
            column("id"),
            column("phone"),
            keyed("city", "$DATA:/archive.tbl")
        ])),
    );
    project.scan();
    let links = fields("text1");
    assert!(
        !links.contains("Reads field:data/tables/cities.tbl|region"),
        "{links:?}"
    );
}

/// 目的：两个列表各有一个 `column1`，要按 `<列表>.<列>` 找到用的是哪一个；名称不分大小写。
#[test]
fn list_columns_are_found_by_their_list() {
    let list = |id: &str, field: &str| {
        json!({"id": id, "type": "list", "dataSet": "model1", "columns": [
            {"id": "column1", "type": "list.column", "field": field}
        ]})
    };
    let mobile = json!({"id": "mobileList1", "type": "mobileList", "dataSet": "model1",
        "attrFields": [{"id": "attrField1", "type": "attrField", "field": "model1.id"}]});
    let project = Project::with_page(
        "list-columns",
        json!([
            list("list1", "model1.id"),
            list("list2", "model1.status"),
            mobile,
            {"id": "text1", "type": "text", "value": "${LIST2.Column1.value}"},
            button(json!([{"id": "set", "actionType": "setParamValue", "params": [
                {"name": "param2", "value": "=mobileList1.attrField1.value"}
            ]}]))
        ]),
    );
    assert_eq!(
        project.links(&component("text1")),
        set(&["DependsOn comp:column1@2"])
    );
    assert!(
        project
            .links(&action("set"))
            .contains("ActionReads comp:attrField1")
    );
}

/// 目的：文件自己写的 id 里可以有 `@2`，不能当成给重复 id 加的编号。
#[test]
fn a_declared_at_sign_is_part_of_the_column_id() {
    let project = Project::with_page(
        "at-sign",
        json!([
            {"id": "list1", "type": "list", "dataSet": "model1", "columns": [
                {"id": "column1", "type": "list.column", "field": "model1.id"},
                {"id": "column1@2", "type": "list.column", "field": "model1.status"}
            ]},
            {"id": "text1", "type": "text", "value": "${list1.column1@2.value}"},
            {"id": "text2", "type": "text", "value": "${list1.column1.value}"}
        ]),
    );
    let links = |id: &str| project.links(&component(id));
    assert_eq!(links("text1"), set(&["DependsOn comp:column1@2"]));
    assert_eq!(links("text2"), set(&["DependsOn comp:column1"]));
}

/// 目的：图片、条件样式的规则、进度条的值不写成 `=` 表达式，平台照样从中取数。
#[test]
fn display_settings_read_the_fields_they_name() {
    let project = Project::with_page(
        "display-settings",
        json!([
            {"id": "input1", "type": "input"},
            {"id": "image1", "type": "image", "image": "cover field model1.id 0 0 100 no-repeat"},
            {"id": "bar1", "type": "dataBar", "value": "model1.amount"},
            {"id": "text1", "type": "text", "conditionStyles": [
                {"id": "style1", "type": "exp", "rule": {"value": "input1='1' AND param1='2'"}}
            ]},
            {"id": "switch1", "type": "switchbox", "defaultValue": "TOSTR(model1.status)"}
        ]),
    );
    for (id, link) in [
        ("image1", "Reads field:model1.id"),
        ("bar1", "Reads field:model1.amount"),
        ("text1", "DependsOn comp:input1"),
        ("text1", "DependsOn param:order_id"),
        ("switch1", "Reads field:model1.status"),
    ] {
        let links = project.links(&component(id));
        assert!(links.contains(link), "{id}: {links:?}");
    }
}

/// 目的：组件改了类型以后，文件里会留下新类型用不到的表达式，平台不编译它们。
#[test]
fn containers_have_no_value() {
    let project = Project::with_page(
        "container-value",
        json!([
            {"id": "input1", "type": "input"},
            {"id": "panel1", "type": "panel", "calcEnabled": true, "exp": "input1.value",
             "value": "${model1.id}", "components": []}
        ]),
    );
    assert_eq!(project.links(&component("panel1")), set(&[]));
    assert_eq!(
        project.rows(&format!(
            "MATCH (n:Node) WHERE n.id STARTS WITH 'cond:{PAGE}|panel1' RETURN n.id"
        )),
        Vec::<Vec<Value>>::new()
    );
}

/// 目的：表达式里既能写参数的 id，也能写名称；周围有数据集时，同名的列在先。
#[test]
fn parameters_are_found_by_name_after_the_columns_around() {
    let mut content = page(json!([
        {"id": "input1", "type": "input", "calcEnabled": true, "exp": "[Reply]"},
        {"id": "list1", "type": "list", "dataSet": "model1", "columns": [
            {"id": "column1", "type": "list.column", "value": "${status}"}
        ]}
    ]));
    content["params"][0]["name"] = json!("status");
    let project = Project::new("param-names");
    project.write(PAGE, &content);
    project.scan();
    assert_eq!(
        project.links(&component("input1")),
        set(&["DependsOn param:reply"])
    );
    let links = project.links(&component("column1"));
    assert!(links.contains("Reads field:model1.status"), "{links:?}");
    assert!(!links.contains("DependsOn param:status"), "{links:?}");
}

/// 目的：看板跳转传的参数直接写 `combobox1.value`，点按钮时要读这个组件。
#[test]
fn a_dashboard_link_reads_the_components_it_passes_on() {
    let project = Project::new("dashboard-link");
    project.write(
        "ana/a.dash",
        &json!({"canvas": {"id": "canvas", "type": "canvas", "components": [
            {"id": "combobox1", "type": "combobox"},
            {"id": "button1", "type": "button", "actions": [
                {"id": "go", "actionType": "link", "path": 0,
                 "data": [{"name": "shop", "value": "combobox1.value"}, {"name": "note", "value": "v1.5"}]}
            ]}
        ]}, "referenceResources": ["b.dash"]}),
    );
    project.write(
        "ana/b.dash",
        &json!({"params": [{"id": "param1", "name": "shop"}, {"id": "param2", "name": "note"}]}),
    );
    project.scan();
    // 看板上的表达式各是一个节点，从属于用到它的动作
    let rows = project.rows(
        "MATCH (o:Node)<-[:DependsOn]-(c:Node)-[:DependsOn]->(t:Node) \
         WHERE o.id = 'action:ana/a.dash|button1|go' AND t.id <> o.id RETURN t.id",
    );
    assert_eq!(rows, [[json!("comp:ana/a.dash|combobox1")]]);
}

/// 重排和删除会使重复输入重新编号。按容器提交应一直跟随那个容器，删除后不应转投同名输入。
#[test]
fn local_submit_follows_the_selected_instance_across_edits() {
    let project = Project::new("submit-edits");
    let left = json!({"id":"left","type":"panel","components":[
        {"id":"x","type":"input","submitField":"model1.amount"}]});
    let right = json!({"id":"right","type":"panel","components":[
        {"id":"nested","type":"panel","components":[{"id":"x","type":"input","submitField":"model2.total"}]}]});
    let literal = json!({"id":"right.x","type":"input","submitField":"model2.total"});
    for (i, (nodes, selector, target)) in [
        (vec![&left, &right], "RIGHT", Some("right")),
        (vec![&right, &left], "RIGHT", Some("right")),
        (vec![&left], "RIGHT", None),
        (vec![&left, &right], "right.x", None),
        (vec![&left, &literal], "right.x", Some("right.x")),
        (vec![&right], "X", Some("x")),
    ]
    .into_iter()
    .enumerate()
    {
        let mut components: Vec<_> = nodes.into_iter().cloned().collect();
        components.push(button(json!([{"id":"go","actionType":"submitData","submitRange":"component","submitComponent":[selector]}])));
        let content = page(json!(components));
        project.write(PAGE, &content);
        project.scan();
        let fresh = Project::new("submit-edits-fresh");
        fresh.write(PAGE, &content);
        fresh.scan();
        let links = project.links(&action("go"));
        assert_eq!(links, fresh.links(&action("go")), "edit {i}");
        let actual: BTreeSet<_> = links
            .into_iter()
            .filter(|s| s.starts_with("ActionReads comp:") || s.starts_with("FieldWrite field:"))
            .collect();
        let expected = target
            .map(|id| {
                set(&[
                    &format!("ActionReads comp:{id}"),
                    "FieldWrite field:model2.total",
                    "FieldWrite field:data/tables/archive.tbl|total",
                ])
            })
            .unwrap_or_default();
        assert_eq!(actual, expected, "edit {i}");
    }
}

#[test]
fn automatic_filters_inherit_a_dataset_and_match_qualified_model_ids_exactly() {
    let project = Project::with_page(
        "filter-inherit",
        json!([
            {"id":"outer","type":"panel","dataSet":"model1","components":[
                {"id":"inherited","type":"input","conditionField":"status","autoFilter":true},
                {"id":"own","type":"input","dataSet":"model2","conditionField":"owner","autoFilter":true},
                {"id":"unknown","type":"input","conditionField":"MODEL1.status","autoFilter":true}
            ]}
        ]),
    );
    let ids =
        project.rows("MATCH (n:Node) WHERE n.id CONTAINS '#autoFilter.' RETURN n.id ORDER BY n.id");
    assert_eq!(
        ids,
        vec![
            vec![json!(format!("cond:{PAGE}|model1#autoFilter.inherited#0"))],
            vec![json!(format!("cond:{PAGE}|model2#autoFilter.own#0"))]
        ]
    );
}

#[test]
fn simultaneous_action_errors_cannot_cancel_at_page_level() {
    let project = Project::with_page(
        "compensating",
        json!([button(json!([
            {"id":"a","actionType":"updateData","saveDraft":true,"dataSet":"model2","dataRange":"resultset","submitRange":"primaryKey",
             "primaryKeyFieldValues":[{"name":"id"}],"insertOrUpdate":true,
             "fieldValues":[{"name":"total","valueType":"exp","value":"MODEL1.amount"}],
             "insertFieldValues":[{"name":"owner","valueType":"constant","value":"me"}]},
            {"id":"b","actionType":"copyDataTo","saveDraft":true,"sourceDataSetId":"model1","targetDataSetId":"model2",
             "moreFields":false,"importSameFields":false,"fieldValues":[{"name":"owner","valueType":"sourceDatasetField","value":"amount"}]},
            {"id":"c","actionType":"resetData","submitRange":"primaryKey","dataSet":["model1","model2"],"primaryKeyFieldValues":[{"name":"id"}]},
            {"id":"d","actionType":"copyDataTo","saveDraft":true,"sourceDataSetId":"model1","targetDataSetId":"model2","importSameFields":true}
        ]))]),
    );
    let facts = |id: &str| {
        project
            .links(&action(id))
            .into_iter()
            .filter(|s| {
                s.starts_with("FieldWrite field:data/") || s.starts_with("ActionReads field:data/")
            })
            .collect::<BTreeSet<_>>()
    };
    assert_eq!(
        facts("a"),
        set(&[
            "FieldWrite field:data/tables/archive.tbl|total",
            "FieldWrite field:data/tables/archive.tbl|owner",
            "ActionReads field:data/tables/orders.tbl|amount"
        ])
    );
    assert_eq!(facts("b"), set(&[]));
    assert_eq!(
        facts("c"),
        set(&[
            // 重置动作另有两条 operation=ActionLoadsData 的整表边。
            "FieldWrite field:data/tables/orders.tbl|*",
            "FieldWrite field:data/tables/archive.tbl|*",
            "ActionReads field:data/tables/orders.tbl|id",
            "ActionReads field:data/tables/archive.tbl|id"
        ])
    );
    assert_eq!(
        facts("d"),
        set(&[
            "ActionReads field:data/tables/orders.tbl|id",
            "FieldWrite field:data/tables/archive.tbl|id"
        ])
    );
}

#[test]
fn expression_prefers_parameter_then_component_over_a_model() {
    let project = Project::new("shadow-model");
    let mut content = page(json!([
        {"id":"model1","type":"input"},
        {"id":"label","type":"text","exp":"model1"}
    ]));
    content["sources"][0]["id"] = json!("MODEL1");
    content["params"][0]["id"] = json!("model1");
    project.write(PAGE, &content);
    project.scan();
    assert_eq!(
        project.links(&component("label")),
        set(&["DependsOn param:order_id"])
    );
    content["params"] = json!([]);
    project.write(PAGE, &content);
    project.scan();
    assert_eq!(
        project.links(&component("label")),
        set(&["DependsOn comp:model1"])
    );
}

/// 直接加载已保存页面时，注册表中的大写键最后一次登记生效。
/// 组件编号只供图内部使用，不能把原文里的 x@2 误当作自动编号。
#[test]
fn bare_submit_follows_registration_while_literal_suffix_keeps_its_own_input() {
    let project = Project::new("bare-edits");
    let left = json!({"id":"x","type":"input","submitField":"model1.amount"});
    let right = json!({"id":"x","type":"input","submitField":"model2.total"});
    let upper = json!({"id":"X","type":"input","submitField":"model2.total"});
    let literal = json!({"id":"x@2","type":"input","submitField":"model1.status"});
    for (a, b, selector, root, column) in [
        (&left, &right, "x", "x@3", "model2.total"),
        (&right, &left, "X", "x@3", "model1.amount"),
        (&left, &upper, "x", "X", "model2.total"),
        (&left, &right, "x@2", "x@2", "model1.status"),
    ] {
        project.write(PAGE,&page(json!([a,b,literal,button(json!([
            {"id":"save","actionType":"submitData","submitRange":"component","submitComponent":[selector]}
        ]))])));
        project.scan();
        let actual = project
            .links(&action("save"))
            .into_iter()
            .filter(|s| {
                s.starts_with("ActionReads comp:") || s.starts_with("FieldWrite field:model")
            })
            .collect::<BTreeSet<_>>();
        assert_eq!(
            actual,
            set(&[
                &format!("ActionReads comp:{root}"),
                &format!("FieldWrite field:{column}")
            ])
        );
    }
}

/// 同时点名内外层时，内层仍是独立入口。整页字段并集不变也要检查每一个动作。
#[test]
fn draft_conditions_apply_only_between_the_selected_root_and_input() {
    let project = Project::new("draft-roots");
    let mut content = page(json!([
        {"id":"left","type":"panel","components":[
            {"id":"x","type":"input","submitField":"model1.amount"}]},
        {"id":"right","type":"panel","submitCondition":false,"components":[
            {"id":"inner","type":"panel","components":[
                {"id":"x","type":"input","submitField":"model2.total"}]}]},
        button(json!([
            {"id":"page","actionType":"submitData","saveDraft":true,"submitRange":"page"},
            {"id":"outer","actionType":"submitData","saveDraft":true,"submitRange":"component","submitComponent":"RIGHT"},
            {"id":"direct","actionType":"submitData","saveDraft":true,"submitRange":"component","submitComponent":"X"},
            {"id":"both","actionType":"submitData","saveDraft":true,"submitRange":"component","submitComponent":["right","inner"]},
            {"id":"dataset","actionType":"submitData","saveDraft":true,"submitRange":"dataset","dataSet":["model1"],"submitComponent":["left"]}
        ]))
    ]));
    let writes = |id: &str| {
        project
            .action_fields(id, "ActionWrites")
            .into_iter()
            .filter(|s| s.starts_with("field:model"))
            .map(|s| format!("FieldWrite {s}"))
            .collect::<BTreeSet<_>>()
    };
    let amount = set(&["FieldWrite field:model1.amount"]);
    let total = set(&["FieldWrite field:model2.total"]);
    for (gate, leaf) in [(false, true), (true, false), (true, true), (false, true)] {
        let panel = &mut content["canvas"]["components"][1];
        panel["submitCondition"] = json!(gate);
        panel["components"][0]["components"][0]["submitCondition"] = json!(leaf);
        project.write(PAGE, &content);
        project.scan();
        let selected = if gate && leaf {
            total.clone()
        } else {
            set(&[])
        };
        assert_eq!(writes("outer"), selected);
        assert_eq!(writes("page"), amount.union(&selected).cloned().collect());
        for id in ["direct", "both"] {
            assert_eq!(writes(id), if leaf { total.clone() } else { set(&[]) });
        }
        assert_eq!(writes("dataset"), set(&[]));
    }
}

/// 重复 id 只命中一个实例；显式动作和引用补全不能各连一条不同的控制边。
#[test]
fn controlled_components_and_resets_never_fall_back_to_generated_ids() {
    let project = Project::with_page(
        "control-duplicates",
        json!([
            {"type":"input","id":"x","submitField":"model1.amount"},
            {"type":"input","id":"x","submitField":"model2.total"},
            {"type":"dialog","id":"d"},{"type":"dialog","id":"d"},
            {"type":"panelbook","id":"p"},{"type":"panelbook","id":"p"},
            button(json!([
                {"actionType":"showComponent","id":"show","targetComponent":["x"]},
                {"actionType":"hideComponent","id":"hide","targetComponent":"X"},
                {"actionType":"showDialog","id":"dialog","dialog":"d"},
                {"actionType":"switchPanel","id":"panel","panelbook":"p"},
                {"actionType":"showComponent","id":"suffix","targetComponent":"x@2"},
                {"actionType":"resetData","id":"reset","submitRange":"component","submitComponent":"x@2"},
                {"actionType":"resetData","id":"default","submitRange":"default","submitComponent":["x"],"dataSet":"model1"},
                {"actionType":"submitData","id":"submit","submitRange":"default","submitComponent":["x"],"dataSet":"model1"}
            ]))
        ]),
    );
    for (id, target) in [
        ("show", "x@2"),
        ("hide", "x@2"),
        ("dialog", "d@2"),
        ("panel", "p@2"),
    ] {
        let controls = project
            .links(&action(id))
            .into_iter()
            .filter(|s| s.starts_with("ActionControlsComponent "))
            .collect::<BTreeSet<_>>();
        assert_eq!(
            controls,
            set(&[&format!("ActionControlsComponent comp:{target}")]),
            "{id}"
        );
    }
    let resets = project.links(&action("default"));
    assert!(!resets.iter().any(|e| e.starts_with("ActionReads ")));
    assert_eq!(
        resets
            .into_iter()
            .filter(|e| e.starts_with("ActionLoadsData "))
            .collect::<BTreeSet<_>>(),
        set(&[
            "ActionLoadsData model:model1",
            "ActionLoadsData model:model2",
            "ActionLoadsData model:data/tables/orders.tbl",
            "ActionLoadsData model:data/tables/archive.tbl"
        ])
    );
    for id in ["reset", "suffix"] {
        assert_eq!(project.links(&action(id)), set(&[]), "{id}");
    }
    assert!(
        !project
            .links(&action("submit"))
            .iter()
            .any(|s| s.starts_with("ActionReads "))
    );
}

/// 平台先取勾选行或高亮行。即使另一个动作写同一列，也不能替找不到行的动作补写入边。
#[test]
fn row_actions_need_a_real_selector_and_delete_never_assigns_fields() {
    let project = Project::new("row-selector");
    let mut content = page(json!([
        {"id":"grid","type":"list","dataSet":"model1"},
        {"id":"grid","type":"list","dataSet":"model1"},
        button(json!([
            {"id":"update","actionType":"updateData","saveDraft":true,"dataSet":"model2",
             "dataRange":"checked","dataComponent":"GRID","insertOrUpdate":true,
             "fieldValues":[{"name":"total","value":11,"valueType":"constant"}],
             "insertFieldValues":[{"name":"owner","value":22,"valueType":"constant"}]},
            {"id":"copy","actionType":"copyDataTo","saveDraft":true,"sourceDataSetId":"model1",
             "targetDataSetId":"model2","dataRange":"highlight","dataComponent":"GRID",
             "importSameFields":true,"moreFields":true,
             "fieldValues":[{"name":"total","value":"amount","valueType":"sourceDatasetField"}]},
            {"id":"delete","actionType":"deleteData","saveDraft":true,"dataSet":"model2",
             "dataRange":"highlight","dataComponent":"GRID",
             "fieldValues":[{"name":"total","value":"param1","valueType":"exp"}]},
            {"id":"independent","actionType":"updateData","dataSet":"model2",
             "dataComponent":"grid","fieldValues":[{"name":"total","value":1,"valueType":"constant"}]},
            {"id":"absent","actionType":"deleteData","dataSet":"model2","dataRange":"checked"}
        ]))
    ]));
    let active = |id: &str| {
        project
            .links(&action(id))
            .into_iter()
            .filter(|s| {
                s.starts_with("ActionWrites ")
                    || s.starts_with("FieldWrite ")
                    || s.starts_with("ActionReads comp:")
                    || s.starts_with("ActionReads field:")
            })
            .collect::<BTreeSet<_>>()
    };
    for target in ["GRID", "grid@2", "missing", "", "grid", "grid@2"] {
        for a in content["canvas"]["components"][2]["actions"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .take(3)
        {
            a["dataComponent"] = json!(target);
        }
        project.write(PAGE, &content);
        project.scan();
        for id in ["update", "copy", "delete"] {
            let links = active(id);
            if target.eq_ignore_ascii_case("grid") {
                assert!(links.contains("ActionReads comp:grid@2"), "{id} {links:?}");
                assert!(links.contains("ActionWrites model:model2"));
                assert!(links.contains("ActionWrites model:data/tables/archive.tbl"));
                assert_eq!(
                    links.contains("FieldWrite field:model2.total"),
                    id != "delete"
                );
                assert_eq!(
                    links.contains("FieldWrite field:data/tables/archive.tbl|total"),
                    id != "delete"
                );
                assert_eq!(links.contains("FieldWrite field:model2.id"), id == "copy");
                assert_eq!(
                    links.contains("ActionReads field:model1.amount"),
                    id == "copy"
                );
                assert_eq!(
                    links.contains("FieldWrite field:model2.owner"),
                    id == "update"
                );
                assert!(!links.contains("ActionReads field:param1"));
            } else {
                assert!(links.is_empty(), "{id} {target} {links:?}");
                assert!(
                    project
                        .diagnostics()
                        .iter()
                        .any(|(_, d)| d.contains("dataComponent"))
                );
            }
        }
        assert!(active("absent").is_empty());
        assert!(active("independent").contains("FieldWrite field:model2.total"));
        assert!(
            !active("independent")
                .iter()
                .any(|s| s.starts_with("ActionReads comp:"))
        );
    }
}

/// 加载已保存的组件树时，平台按完整 id 登记部件；重复的所属组件只覆盖自己的完整 id。
#[test]
fn qualified_targets_survive_replacing_the_owner_and_literal_collisions() {
    let project = Project::new("qualified-parts");
    let mut content = page(json!([
        {"id":"rows","type":"list","components":[{"type":"list.column","id":"col"}]},
        {"id":"rows","type":"list","components":[{"type":"list.column","id":"other"}]},
        button(json!([{"id":"go","actionType":"showComponent","targetComponent":["ROWS.COL"]}]))
    ]));
    let check = |page: &Value, target: &str| {
        project.write(PAGE, page);
        project.scan();
        assert_eq!(
            project.links(&action("go")),
            set(&[&format!("ActionControlsComponent comp:{target}")])
        );
    };
    check(&content, "col");
    let literal = json!({"id":"rows.col","type":"label"});
    content["canvas"]["components"]
        .as_array_mut()
        .unwrap()
        .push(literal.clone());
    check(&content, "rows.col");
    let items = content["canvas"]["components"].as_array_mut().unwrap();
    items.pop();
    items.insert(0, literal);
    check(&content, "col");
    content["canvas"]["components"][2]["components"][0]["id"] = json!("col");
    check(&content, "col@2");
}

/// 最近的对话框来自按钮所在位置，收集字段前平台用对话框的原 id 再查一次组件表。
#[test]
fn implicit_dialog_uses_the_last_registration_of_its_original_name() {
    let project = Project::new("dialog-reregister");
    let dialog = |name: &str, field: &str, host: &str| {
        json!({
            "id":name,"type":"dialog","components":[
                {"id":"x","type":"input","submitField":field},
                {"type":"button","id":host,"actions":[
                    {"id":"default","actionType":"submitData","saveDraft":true},
                    {"id":"explicit","actionType":"submitData","submitRange":"dialog","saveDraft":true}
                ]}
            ]
        })
    };
    let a = dialog("edit", "model1.amount", "a");
    let b = dialog("EDIT", "model2.total", "b");
    let c = dialog("edit@2", "model1.id", "c");
    for (nodes, expected) in [
        (json!([a, b, c]), "model2.total"),
        (json!([b, a, c]), "model1.amount"),
        (json!([a, a, b, c]), "model2.total"),
    ] {
        project.write(PAGE, &page(nodes));
        project.scan();
        for (host, field) in [("a", expected), ("b", expected), ("c", "model1.id")] {
            for id in ["default", "explicit"] {
                let owner = format!("action:{PAGE}|{host}|{id}");
                let cols: BTreeSet<_> = project
                    .links(&owner)
                    .into_iter()
                    .filter(|s| s.starts_with("FieldWrite field:model"))
                    .collect();
                assert_eq!(cols, set(&[&format!("FieldWrite field:{field}")]));
            }
        }
    }
}

/// 页面局部列必须沿真实的别名到物理列。校验动作也有 FieldWrite，不能混入写入证据。
#[test]
fn writer_paths_follow_real_field_ids_and_skip_validation() {
    use metadata_checker::graph_store::GraphReadStore;
    use metadata_checker::path::{
        AnchorExtractor, BoundedCausalPathFinder, PathFinder,
        build_field_causal_paths_for_data_source,
    };
    let project = Project::new("writer-alias");
    project.write(
        PAGE,
        &page(json!([
            {"id":"view","type":"text","exp":"model1.amount"},
            {"id":"unrelated","type":"text","exp":"model1.status"}
        ])),
    );
    project.write(OTHER,&page(json!([
        {"id":"x","type":"input","submitField":"model1.amount"},
        {"id":"y","type":"input","submitField":"model1.status"},
        button(json!([
            {"id":"write","actionType":"submitData","submitRange":"component","submitComponent":["x"]},
            {"id":"validate","actionType":"validateData","submitRange":"component","submitComponent":["x"]},
            {"id":"elsewhere","actionType":"submitData","submitRange":"component","submitComponent":["y"]}
        ]))
    ])));
    project.scan();
    let graph = active_grafeo::open(&project.db());
    let page = graph.get_node(&format!("page:{PAGE}")).unwrap().unwrap();
    let local = format!("field:{PAGE}|model1.amount");
    let physical = "field:data/tables/orders.tbl|amount";
    let ds = json!({"source_component":component("view"),"target_id":local,
                 "field_path":"model1.amount","raw_expr":"model1.amount"});
    let writer = format!("action:{OTHER}|button1|write");
    let validate = format!("action:{OTHER}|button1|validate");
    let candidates = build_field_causal_paths_for_data_source(&graph, &page, &ds);
    let actual: BTreeSet<_> = candidates
        .iter()
        .map(|p| {
            let parts = &p.segments;
            assert_eq!(parts.len(), 3);
            assert_eq!(parts[0].from.node_id, component("view"));
            assert_eq!(parts[0].to.node_id, local);
            assert_eq!(parts[1].edge.edge_type, "FieldAlias");
            assert_eq!(parts[1].to.node_id, physical);
            assert_eq!(parts[2].edge.edge_type, "FieldWrite");
            assert!(
                p.rank_features.contains_physical_field
                    && p.rank_features.contains_cross_page_writer
            );
            assert_eq!(
                parts[2].to.node_type,
                if parts[2].to.node_id == writer {
                    "Action"
                } else {
                    "Component"
                }
            );
            parts[2].to.node_id.clone()
        })
        .collect();
    assert_eq!(
        actual,
        BTreeSet::from([format!("comp:{OTHER}|x"), writer.clone()])
    );
    let invalid = json!({"source_component":component("unrelated"),"target_id":local,
                      "field_path":"model1.amount","raw_expr":"model1.amount"});
    assert!(build_field_causal_paths_for_data_source(&graph, &page, &invalid).is_empty());
    let query = AnchorExtractor::extract(
        &graph,
        &page.id,
        &page,
        &vec![],
        &vec![],
        &vec![
            ds,
            json!({"source_component":component("view"),"target_id":physical}),
        ],
        &vec![],
        &vec![],
    );
    assert!(query.source_anchors.contains(&local));
    assert!(
        !query
            .source_anchors
            .iter()
            .any(|s| s == "field:model1.amount")
    );
    assert!(query.bridge_anchors.contains(&writer));
    assert!(!query.bridge_anchors.contains(&validate));
    let candidates = BoundedCausalPathFinder::default().find_candidates(&graph, &query);
    assert!(!candidates.is_empty());
    assert!(
        !candidates
            .iter()
            .flat_map(|c| &c.segments)
            .any(|s| s.edge.edge_type == "FieldWrite"
                && (s.to.node_id == validate || s.from.node_id == validate))
    );
}

/// 校验跳过不可见子树和未点名的对话框。提交条件只影响写入，两个操作必须能同时存在。
#[test]
fn form_validation_and_draft_collection_have_independent_gates() {
    let project = Project::with_page(
        "form-gates",
        json!([
            {"id":"hidden","type":"panel","visible":"false","components":[
                {"id":"a","type":"input","submitField":"model1.id"}]},
            {"id":"stopped","type":"panel","submitCondition":false,"components":[
                {"id":"b","type":"input","submitField":"model1.amount"}]},
            {"id":"both","type":"input","submitField":"model2.total"},
            {"id":"d","type":"dialog","components":[
                {"id":"c","type":"input","submitField":"model1.status"},
                {"id":"off","type":"input","visible":false,"submitField":"model2.owner"}]},
            button(json!([
                {"id":"save","actionType":"submitData","saveDraft":true},
                {"id":"only","actionType":"submitData","saveDraft":true,"validateData":false},
                {"id":"page","actionType":"validateForm","submitComponent":["d"]},
                {"id":"nested","actionType":"validateForm","submitRange":"component","submitComponent":["hidden","a","d"]},
                {"id":"off","actionType":"validateForm","submitRange":"component","submitComponent":["off"]},
                {"id":"models","actionType":"submitData","submitRange":"dataset","dataSet":["model1"]},
                {"id":"disabled","actionType":"validateForm","enabled":false}
            ]))
        ]),
    );
    let validated = set(&[
        "field:model1.amount",
        "field:data/tables/orders.tbl|amount",
        "field:model2.total",
        "field:data/tables/archive.tbl|total",
    ]);
    let written = set(&[
        "field:model1.id",
        "field:data/tables/orders.tbl|id",
        "field:model2.total",
        "field:data/tables/archive.tbl|total",
        "field:model1.status",
        "field:data/tables/orders.tbl|status",
        "field:model2.owner",
        "field:data/tables/archive.tbl|owner",
    ]);
    for id in ["save", "only"] {
        assert_eq!(project.action_fields(id, "ActionWrites"), written);
    }
    for id in ["save", "page"] {
        assert_eq!(project.action_fields(id, "ActionValidates"), validated);
    }
    assert_eq!(
        project.action_fields("nested", "ActionValidates"),
        set(&[
            "field:model1.id",
            "field:data/tables/orders.tbl|id",
            "field:model1.status",
            "field:data/tables/orders.tbl|status"
        ])
    );
    assert!(
        !project
            .links(&action("page"))
            .contains("ActionReads comp:d")
    );
    for id in ["only", "off", "models", "disabled"] {
        assert!(
            project.action_fields(id, "ActionValidates").is_empty(),
            "{id}"
        );
    }
    for id in ["page", "nested", "off", "disabled"] {
        assert!(project.action_fields(id, "ActionWrites").is_empty(), "{id}");
    }
}

/// 短列名从自身/最近的已声明数据集编译，列名不分大小写。改动表列也要撤销已经不能编译的绑定。
#[test]
fn short_submit_fields_bind_to_the_closest_dataset_and_follow_column_edits() {
    let project = Project::new("short-submit");
    let mut content = page(json!([
        {"id":"left","type":"panel","dataSet":"model1","components":[
            {"id":"inner","type":"panel","components":[
                {"id":"x","type":"input","submitField":"ID"},
                {"id":"absolute","type":"input","submitField":"model1.AMOUNT"}]}]},
        {"id":"right","type":"panel","dataSet":"model2","components":[
            {"id":"x","type":"input","submitField":"id"}]},
        {"id":"orphan","type":"input","submitField":"id"},
        {"id":"case","type":"input","submitField":"MODEL1.id"},
        {"id":"no","type":"input","submitData":false,"submitField":"model1.status"},
        button(json!([
            {"id":"save","actionType":"submitData","submitRange":"component","submitComponent":["left"]},
            {"id":"other","actionType":"submitData","submitRange":"component","submitComponent":["x"]},
            {"id":"invalid","actionType":"submitData","submitRange":"component","submitComponent":["case","orphan","no"]}
        ]))
    ]));
    let ids = |model: &str, table: &str| {
        set(&[
            &format!("field:{model}.id"),
            &format!("field:data/tables/{table}.tbl|id"),
        ])
    };
    let amount = set(&["field:model1.amount", "field:data/tables/orders.tbl|amount"]);
    let check = |model: &str, table: &str, has_amount: bool| {
        let expected = if has_amount {
            ids(model, table).union(&amount).cloned().collect()
        } else {
            ids(model, table)
        };
        for op in ["ActionWrites", "ActionValidates"] {
            assert_eq!(project.action_fields("save", op), expected, "{op}");
            assert_eq!(project.action_fields("other", op), ids("model2", "archive"));
            assert!(project.action_fields("invalid", op).is_empty());
        }
        assert_eq!(
            project
                .links(&component("x"))
                .into_iter()
                .filter_map(|s| s.strip_prefix("FieldWrite ").map(String::from))
                .collect::<BTreeSet<_>>(),
            ids(model, table)
        );
        assert_eq!(
            project
                .links(&component("absolute"))
                .contains("FieldWrite field:model1.amount"),
            has_amount
        );
        for id in ["case", "orphan", "no"] {
            assert!(
                !project
                    .links(&component(id))
                    .iter()
                    .any(|s| s.starts_with("FieldWrite ")),
                "{id}"
            );
        }
    };
    project.write(PAGE, &content);
    project.scan();
    check("model1", "orders", true);
    content["canvas"]["components"][0]["components"][0]["dataSet"] = json!("model2");
    project.write(PAGE, &content);
    project.scan();
    check("model2", "archive", true);
    for present in [false, true] {
        let mut dimensions = vec![json!({"name":"id","dbfield":"id"})];
        if present {
            dimensions.push(json!({"name":"amount","dbfield":"amount"}));
        }
        project.write(
            "data/tables/orders.tbl",
            &json!({"dimensions":dimensions,"properties":{}}),
        );
        project.scan();
        check("model2", "archive", present);
        assert_eq!(
            project
                .diagnostics()
                .iter()
                .any(|(_, d)| d.contains("has no column AMOUNT")),
            !present
        );
    }
}

/// 数据集提交只收集已有变动；显示名按 getDataset 匹配，不能把它当表达式或未声明模型。
/// 即使删除最后一个输入，数据集仍可带着别处写入的草稿。
#[test]
fn submitting_a_dataset_names_the_model_and_never_guesses_modified_columns() {
    let project = Project::new("submit-dataset");
    let mut data = page(json!([
        {"id":"p","type":"panel","components":[{"id":"x","type":"input","submitField":"model1.id"}]},
        {"id":"q","type":"panel","components":[{"id":"x","type":"input","submitField":"model2.owner"}]},
        button(json!([
            {"id":"save","actionType":"submitData","submitRange":"dataset","dataSet":["Sales","History.2"]},
            {"id":"keep","actionType":"submitData","submitRange":"dataset","dataSet":"model1","saveDraft":true},
            {"id":"all","actionType":"submitData","submitRange":"dataset","dataSet":"all"},
            {"id":"bad","actionType":"submitData","submitRange":"dataset","dataSet":"MODEL1"},
            {"id":"add","actionType":"insertData","dataSet":"Sales","fieldValues":[{"name":"id","value":3}]},
            {"id":"undo","actionType":"resetData","submitRange":"primaryKey","dataSet":["History.2"],
                "primaryKeyFieldValues":[{"name":"id","value":7}]},
            {"id":"copy","actionType":"copyDataTo","dataRange":"resultset","sourceDataSetId":"Sales",
                "targetDataSetId":"History.2","saveDraft":true,"moreFields":true,
                "fieldValues":[{"name":"total","valueType":"sourceDatasetField","value":"amount"}]}
        ]))
    ]));
    data["sources"][0]["name"] = json!("Sales");
    data["sources"][1]["name"] = json!("History.2");
    for drop_inputs in [false, true] {
        if drop_inputs {
            data["canvas"]["components"]
                .as_array_mut()
                .unwrap()
                .drain(0..2);
        }
        project.write(PAGE, &data);
        project.scan();
        assert_eq!(
            project.links(&action("save")),
            set(&[
                "ActionWrites model:model1",
                "ActionWrites model:model2",
                "ActionWrites model:data/tables/orders.tbl",
                "ActionWrites model:data/tables/archive.tbl"
            ])
        );
        for inactive in ["keep", "all", "bad"] {
            assert_eq!(project.links(&action(inactive)), set(&[]));
        }
        assert_eq!(
            project.action_fields("add", "ActionWrites"),
            set(&["field:model1.id", "field:data/tables/orders.tbl|id"])
        );
        let undo = project.links(&action("undo"));
        assert!(undo.contains("ActionLoadsData model:model2"), "{undo:#?}");
        assert!(
            undo.contains("ActionReads field:data/tables/archive.tbl|id"),
            "{undo:#?}"
        );
        assert_eq!(
            project.action_fields("copy", "ActionWrites"),
            set(&["field:model2.total", "field:data/tables/archive.tbl|total"])
        );
        assert!(
            project
                .links(&action("copy"))
                .contains("ActionReads field:model1.amount")
        );
    }
}

/// 复制先查两个数据集。任一确定不存在就直接返回，不会执行字段映射。
#[test]
fn a_missing_copy_endpoint_suppresses_both_sides_of_the_mapping() {
    let project = Project::new("missing-dataset");
    for (source, target) in [
        ("gone", "model2"),
        ("model1", "gone"),
        ("MODEL1", "model2"),
        ("", "model2"),
    ] {
        project.write(PAGE,&page(json!([button(json!([{
            "id":"copy","actionType":"copyDataTo","dataRange":"resultset","sourceDataSetId":source,
            "targetDataSetId":target,"saveDraft":true,"moreFields":true,
            "fieldValues":[{"name":"total","valueType":"sourceDatasetField","value":"amount"}]
        }]))])));
        project.scan();
        let links = project.links(&action("copy"));
        assert!(
            !links
                .iter()
                .any(|link| link.starts_with("ActionWrites ") || link.contains(" field:")),
            "{links:?}"
        );
        assert!(
            project
                .diagnostics()
                .iter()
                .any(|(_, msg)| msg.contains("SCANNER_UNRESOLVED_REFERENCE"))
        );
    }
}

/// 显示名与另一模型 id 相等时，已加载集合按 id 返回；冷缓存还可能经名称取到前者。
/// 静态图要明确报告歧义，改名后诊断清除，不能凭显示名改写组件的 submitField。
#[test]
fn dataset_name_collision_is_reported_without_redirecting_bound_inputs() {
    let project = Project::new("dataset-collision");
    let mut data = page(json!([
        {"id":"x","type":"input","submitField":"model2.id"},
        button(json!([
            {"id":"add","actionType":"insertData","dataSet":"model2","fieldValues":[{"name":"id","value":2}]},
            {"id":"form","actionType":"submitData","submitRange":"page"}
        ]))
    ]));
    for name in ["model2", "Sales", "model2"] {
        data["sources"][0]["name"] = json!(name);
        project.write(PAGE, &data);
        project.scan();
        let expected = set(&["field:model2.id", "field:data/tables/archive.tbl|id"]);
        for id in ["add", "form"] {
            assert_eq!(project.action_fields(id, "ActionWrites"), expected);
        }
        let entries = project.diagnostics();
        assert_eq!(
            entries
                .iter()
                .any(|(_, text)| text.contains("is also the name of 'model1'")),
            name == "model2",
            "{entries:#?}"
        );
    }
}

/// 从重置切到提交或校验后，旧的范围、主键和目标不能触发整页读写。
#[test]
fn invalid_form_ranges_do_not_expand_to_the_page() {
    let project = Project::with_page(
        "invalid-form-range",
        json!([
            {"type":"input","id":"x","submitField":"model1.amount"},
            button(json!([
                {"id":"submit","actionType":"submitData","submitRange":"primaryKey",
                 "dataSet":"model2","primaryKeyFieldValues":[{"name":"id","value":"model1.id","valueType":"exp"}]},
                {"id":"draft","actionType":"submitData","saveDraft":true,"submitRange":"typo","submitComponent":["x"]},
                {"id":"check","actionType":"validateForm","submitRange":"dataset","dataSet":"model1"},
                {"id":"good","actionType":"submitData","submitComponent":["gone"],"dataSet":"model2"}
            ]))
        ]),
    );
    for id in ["submit", "draft", "check"] {
        assert_eq!(project.links(&action(id)), set(&[]), "{id}");
    }
    assert_eq!(
        project.action_fields("good", "ActionWrites"),
        set(&["field:model1.amount", "field:data/tables/orders.tbl|amount"])
    );
    let page = project
        .diagnostics()
        .into_iter()
        .find(|(path, _)| path == PAGE)
        .unwrap()
        .1;
    let entry: Value = serde_json::from_str(&page).unwrap();
    assert_eq!(entry["unresolved_reference"], 3, "{entry}");
    for (i, range) in ["primaryKey", "typo", "dataset"].iter().enumerate() {
        let item = &entry["occurrences"][i];
        assert_eq!(
            item["location"]["json_path"],
            format!("canvas.components[1].actions[{i}].submitRange")
        );
        assert!(item["detail"].as_str().unwrap().contains(range), "{item}");
    }
}

/// 重置沿组件树清除模型行键。隐藏、暂存条件不阻拦重置，嵌套对话框要直接点名。
#[test]
fn reset_walks_the_registered_subtree_and_distinguishes_missing_from_empty() {
    let project = Project::with_page(
        "reset-form",
        json!([
            {"id":"box","type":"panel","components":[{"type":"input","id":"x","submitField":"model1.id"}]},
            {"id":"BOX","type":"panel","submitCondition":false,"visible":false,"components":[
                {"id":"rows","type":"list","components":[
                    {"type":"text","id":"label"},
                    {"type":"list.column","id":"cell","components":[{"type":"input","id":"x","submitField":"model2.total"}]}
                ]},
                {"id":"d","type":"dialog","components":[{"type":"input","id":"y","submitField":"model1.amount"}]}
            ]},
            button(json!([
                {"id":"box","actionType":"resetData","submitRange":"component","submitComponent":"box"},
                {"id":"cell","actionType":"resetData","submitRange":"component","submitComponent":["rows.cell","x"]},
                {"id":"dialog","actionType":"resetData","submitRange":"component","submitComponent":"d"},
                {"id":"default","actionType":"resetData","dataSet":"model2","submitComponent":"d"},
                {"id":"empty","actionType":"resetData","submitRange":"component","submitComponent":[]},
                {"id":"missing","actionType":"resetData","submitRange":"component"},
                {"id":"unknown","actionType":"resetData","submitRange":"typo","submitComponent":"x","dataSet":"model2"}
            ]))
        ]),
    );
    let orders = set(&["model:model1", "model:data/tables/orders.tbl"]);
    let archive = set(&["model:model2", "model:data/tables/archive.tbl"]);
    let both = orders.union(&archive).cloned().collect();
    for (id, expected) in [
        ("box", &archive),
        ("cell", &archive),
        ("dialog", &orders),
        ("default", &both),
        ("missing", &both),
        ("empty", &set(&[])),
        ("unknown", &set(&[])),
    ] {
        let links = project.links(&action(id));
        let actual = links
            .iter()
            .filter_map(|edge| edge.strip_prefix("ActionLoadsData model:"))
            .map(|name| format!("model:{name}"))
            .collect::<BTreeSet<_>>();
        assert_eq!(&actual, expected, "{id} {links:?}");
        assert!(project.action_fields(id, "ActionWrites").is_empty());
        assert!(project.action_fields(id, "ActionValidates").is_empty());
    }
    assert!(
        !project
            .links(&action("default"))
            .iter()
            .any(|e| e.starts_with("ActionReads "))
    );
}

/// 装载先按行来源定位，再对目标表单重新计算。行来源和表单根不能互相代替。
#[test]
fn load_and_new_data_use_form_scope_independently_of_row_selection() {
    let project = Project::with_page(
        "load-form",
        json!([
            {"id":"list","type":"list","dataSet":"model1"},
            {"id":"panel","type":"panel","components":[{"id":"x","type":"input","submitField":"model2.total"}]},
            button(json!([
                {"id":"new","actionType":"newData","dataSet":"model1","dataComponent":"list","submitComponent":"list"},
                {"id":"auto","actionType":"loadData","dataSet":"model1","dataComponent":"list","submitComponent":"list"},
                {"id":"fetchRows","actionType":"loadData","submitRange":"component","submitComponent":["panel"],"dataRange":"checked","dataComponent":"list"},
                {"id":"gone","actionType":"loadData","submitRange":"component","submitComponent":"panel","dataRange":"highlight","dataComponent":"deleted"},
                {"id":"blank","actionType":"loadData","submitRange":"component","submitComponent":"panel","dataRange":"highlight"},
                {"id":"bad","actionType":"newData","submitRange":"dataset","dataSet":"model1"}
            ]))
        ]),
    );
    let loads = set(&[
        "ActionLoadsData model:model2",
        "ActionLoadsData model:data/tables/archive.tbl",
        "FieldWrite field:model2.*",
        "FieldWrite field:data/tables/archive.tbl|*",
    ]);
    for id in ["new", "auto"] {
        assert_eq!(project.links(&action(id)), loads, "{id}");
    }
    let mut panel = loads;
    panel.extend(set(&[
        "ActionReads comp:panel",
        "ActionLoadsData comp:panel",
    ]));
    assert_eq!(project.links(&action("blank")), panel);
    panel.insert("ActionReads comp:list".into());
    assert_eq!(project.links(&action("fetchRows")), panel);
    for id in ["gone", "bad"] {
        assert!(project.links(&action(id)).is_empty(), "{id}");
    }
    assert!(
        project
            .diagnostics()
            .iter()
            .any(|(_, d)| d.contains("deleted"))
    );
}

/// 数字后缀可以由作者显式声明。存储时才分配的同形名称不能让悬空引用意外生效。
#[test]
fn only_declared_source_ids_can_be_selected_and_duplicate_warnings_follow_provenance() {
    let project = Project::new("declared-dataset-id");
    let mut doc = page(json!([
        {"id":"x","type":"input","submitField":"model1@2.total"},
        button(json!([
            {"id":"save","actionType":"submitData","saveDraft":true,"submitRange":"component","submitComponent":"x"},
            {"id":"send","actionType":"submitData","submitRange":"dataset","dataSet":"model1@2"},
            {"id":"undo","actionType":"resetData","submitRange":"dataset","dataSet":"model1@2"}
        ]))
    ]));
    for declared in [false, true, false] {
        doc["sources"][1]["id"] = json!(if declared { "model1@2" } else { "model1" });
        project.write(PAGE, &doc);
        project.scan();
        let field = project.action_fields("save", "ActionWrites");
        let submit = project.links(&action("send"));
        let reset = project.links(&action("undo"));
        let warnings = project.diagnostics();
        let repeated = warnings
            .iter()
            .any(|(_, s)| s.contains("another data source is also called model1"));
        if declared {
            assert_eq!(
                field,
                set(&[
                    "field:model1@2.total",
                    "field:data/tables/archive.tbl|total"
                ])
            );
            assert!(
                submit.contains("ActionWrites model:data/tables/archive.tbl"),
                "{submit:?}"
            );
            assert!(
                reset.contains("ActionLoadsData model:data/tables/archive.tbl"),
                "{reset:?}"
            );
            assert!(!repeated, "{warnings:?}");
        } else {
            assert!(field.is_empty(), "{field:?}");
            assert!(submit.is_empty(), "{submit:?}");
            assert!(reset.is_empty(), "{reset:?}");
            assert!(repeated && warnings.iter().any(|(_, s)| s.contains("model1@2.total")));
        }
    }
}

/// 同一个组件是行来源也是计算根。每种角色各有证据，重复点名同一角色仍只出现一次。
#[test]
fn action_reads_keep_row_and_form_roles_when_the_endpoint_matches() {
    let project = Project::with_page(
        "two-roles",
        json!([
            {"id":"rows","type":"list","dataSet":"model1","components":[{"type":"input","id":"x","submitField":"model1.id"}]},
            {"id":"ROWS","type":"list","dataSet":"model2","components":[{"type":"input","id":"x","submitField":"model2.total"}]},
            button(json!([{"id":"readRows","actionType":"loadData","dataRange":"checked","dataComponent":"rows",
                            "submitRange":"component","submitComponent":["ROWS","rows","ROWS"]}]))
        ]),
    );
    let rows = project.rows(&format!(
        "MATCH (a:Node)-[r:ActionReads]->(b:Node) WHERE a.id = '{}' RETURN b.id, r.meta",
        action("readRows")
    ));
    let mut roles = Vec::new();
    for row in rows {
        assert_eq!(row[0], component("ROWS"));
        let meta: Value = serde_json::from_str(row[1].as_str().unwrap()).unwrap();
        roles.push(meta["source_field"].as_str().unwrap().to_string());
    }
    roles.sort();
    assert_eq!(roles, ["dataComponent", "submitComponent"]);
    assert_eq!(
        project.action_fields("readRows", "ActionLoadsData"),
        set(&["field:model2.*", "field:data/tables/archive.tbl|*"])
    );
}

/// (m.a, id) 和 (m, a.id) 写入的物理列不同。不可把二者都编码为 m.a.id。
#[test]
fn dotted_source_and_dotted_column_remain_distinct_through_form_operations() {
    let project = Project::new("dotted-bindings");
    let mut content = page(json!([
        {"id":"box","type":"panel","dataSet":"m.a","components":[
            {"id":"x","type":"input","submitField":"id"}]},
        {"id":"other","type":"panel","components":[
            {"id":"x","type":"input","submitField":"m.[a.id]"}]},
        button(json!([
            {"id":"one","actionType":"submitData","submitRange":"component","submitComponent":["box"]},
            {"id":"two","actionType":"submitData","submitRange":"component","submitComponent":["x"]},
            {"id":"both","actionType":"validateForm","submitRange":"page"},
            {"id":"clear","actionType":"resetData","submitRange":"component","submitComponent":["box"]}
        ]))
    ]));
    content["sources"][0]["id"] = json!("m");
    content["sources"][1]["id"] = json!("m.a");
    project.write(
        "data/tables/orders.tbl",
        &json!({"dimensions":[
            {"name":"a","dbfield":"a"},{"name":"a.id","dbfield":"a.id"}
        ]}),
    );
    project.write(PAGE, &content);
    project.scan();
    let box_reads = project
        .links(&component("box"))
        .into_iter()
        .filter(|edge| edge.starts_with("Reads "))
        .collect::<BTreeSet<_>>();
    assert_eq!(
        box_reads,
        set(&["Reads model:m.a", "Reads model:data/tables/archive.tbl"])
    );
    let one = set(&["field:m%2Ea.id", "field:data/tables/archive.tbl|id"]);
    let two = set(&["field:m.a.id", "field:data/tables/orders.tbl|a.id"]);
    for op in ["ActionWrites", "ActionValidates"] {
        assert_eq!(project.action_fields("one", op), one);
        assert_eq!(project.action_fields("two", op), two);
    }
    assert_eq!(
        project.action_fields("both", "ActionValidates"),
        one.union(&two).cloned().collect()
    );
    assert_eq!(
        project.action_fields("clear", "ActionLoadsData"),
        set(&["field:m%2Ea.*", "field:data/tables/archive.tbl|*"])
    );
    for (instance, fields) in [("x", one), ("x@2", two)] {
        let links = project.links(&component(instance));
        let got = links
            .iter()
            .filter_map(|s| s.strip_prefix("FieldWrite ").map(String::from))
            .collect::<BTreeSet<_>>();
        assert_eq!(got, fields);
    }
    assert!(
        project
            .diagnostics()
            .iter()
            .all(|(_, d)| !d.contains("has no column"))
    );
}

/// ModelFieldBuilder 用 formatVarName 注册短名。带点列必须加方括号，隐藏列不会注册。
/// 普通 m.ID 即使和宿主物理列的名字相同，也只是 m 的 id。
#[test]
fn literal_submit_columns_require_platform_spelling_and_follow_table_only_edits() {
    let project = Project::with_page(
        "literal-column",
        json!([
            {"id":"box","type":"panel","dataSet":"model2","components":[
                {"id":"x","type":"input","submitField":"model1.ID"},
                {"id":"y","type":"input","submitField":"[model1.ID]"},
                {"id":"escaped","type":"input","submitField":"model2.[a]]b]"},
                {"id":"hidden","type":"input","submitField":"secret"},
                {"id":"bad","type":"input","submitField":"model2.model1.ID"},
                {"id":"label","type":"input","submitField":"标签"}]},
            button(json!([
                {"id":"one","actionType":"submitData","submitRange":"component","submitComponent":["x","label","bad"]},
                {"id":"two","actionType":"submitData","submitRange":"component","submitComponent":["y","hidden","escaped"]}
            ]))
        ]),
    );
    for (present, hidden) in [(true, true), (false, false), (true, false), (true, true)] {
        let mut fields = vec![
            json!({"name":"标签","dbfield":"id"}),
            json!({"name":"secret","dbfield":"secret","hidden":hidden}),
            json!({"name":"a]b","dbfield":"a]b"}),
        ];
        if present {
            fields.push(json!({"name":"model1.id","dbfield":"model1.id"}));
        }
        project.write("data/tables/archive.tbl", &json!({"dimensions":fields}));
        project.scan();
        let one = set(&["field:model1.id", "field:data/tables/orders.tbl|id"]);
        let mut two = set(&["field:model2.a]b", "field:data/tables/archive.tbl|a]b"]);
        if present {
            two.extend(set(&[
                "field:model2.model1.id",
                "field:data/tables/archive.tbl|model1.id",
            ]));
        }
        if !hidden {
            two.extend(set(&[
                "field:model2.secret",
                "field:data/tables/archive.tbl|secret",
            ]));
        }
        for op in ["ActionWrites", "ActionValidates"] {
            assert_eq!(project.action_fields("one", op), one);
            assert_eq!(project.action_fields("two", op), two);
        }
        let diagnostics = project.diagnostics();
        let reported = |i| {
            diagnostics.iter().any(|(_, d)| {
                d.contains(&format!("canvas.components[0].components[{i}].submitField"))
            })
        };
        assert!(!reported(0) && !reported(2), "{diagnostics:?}");
        assert_eq!(reported(1), !present, "{diagnostics:?}");
        assert_eq!(reported(3), hidden, "{diagnostics:?}");
        assert!(reported(4) && reported(5), "{diagnostics:?}");
    }
}

/// 两个输入绑定同一列却分别被可见性与暂存条件拦截。仅比终点看不到两次选错互相抵消。
/// 反转顺序后端点集合仍不变，每条事实的贡献组件却必须跟着换。
#[test]
fn equal_field_endpoints_keep_the_actual_inputs_for_each_operation() {
    let project = Project::new("overlapping-form-fields");
    let mut content = page(json!([
        {"id":"left","type":"panel","components":[
            {"id":"x","type":"input","visible":"false","submitField":"model1.id"}]},
        {"id":"right","type":"panel","components":[
            {"id":"x","type":"input","submitCondition":false,"submitField":"model1.ID"}]},
        button(json!([
            {"id":"save","actionType":"submitData","submitRange":"component",
             "submitComponent":["right","left","right","x"]},
            {"id":"reset","actionType":"resetData","submitRange":"component",
             "submitComponent":["left","right","x","left"]}
        ]))
    ]));
    let inspect = |actor: &str, operation: &str, column: &str, ids: &[&str]| {
        let rows = project.rows(&format!(
            "MATCH (a:Node)-[r]->(b:Node) WHERE a.id = '{}' RETURN type(r), b.id, r.meta",
            action(actor)
        ));
        let mut endpoints = vec![];
        for row in rows {
            let to = row[1].as_str().unwrap();
            if !to.starts_with("field:") && !to.starts_with("model:") {
                continue;
            }
            let meta: Value = serde_json::from_str(row[2].as_str().unwrap()).unwrap();
            if meta["operation"] != operation {
                continue;
            }
            assert_eq!(meta["input_ids"], json!(ids), "{actor} {operation} {to}");
            assert_eq!(
                row[0],
                if to.starts_with("field:") {
                    "FieldWrite"
                } else {
                    operation
                }
            );
            endpoints.push(to.replace(&format!("{PAGE}|"), ""));
        }
        assert_eq!(endpoints.len(), 4, "{endpoints:?}");
        assert_eq!(
            endpoints.into_iter().collect::<BTreeSet<_>>(),
            set(&[
                "model:model1",
                "model:data/tables/orders.tbl",
                &format!("field:model1.{column}"),
                &format!("field:data/tables/orders.tbl|{column}")
            ])
        );
    };
    for (write, check) in [("x", "x@2"), ("x@2", "x")] {
        project.write(PAGE, &content);
        project.scan();
        inspect("save", "ActionWrites", "id", &[write]);
        inspect("save", "ActionValidates", "id", &[check]);
        inspect("reset", "ActionLoadsData", "*", &["x", "x@2"]);
        content["canvas"]["components"]
            .as_array_mut()
            .unwrap()
            .swap(0, 1);
    }
    for panel in content["canvas"]["components"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .take(2)
    {
        let x = panel["components"][0].as_object_mut().unwrap();
        x.remove("visible");
        x.remove("submitCondition");
    }
    project.write(PAGE, &content);
    project.scan();
    for op in ["ActionWrites", "ActionValidates"] {
        inspect("save", op, "id", &["x", "x@2"]);
    }
}

/// 上传、富文本附件和签名列同样走 compileSubmitField。短名可继承，限定名可以改写目标模型。
/// 富文本只编译文件标识、内容、文件名和额外列，不读残留的上传大小与修改时间。
#[test]
fn specialized_inputs_compile_their_columns_in_the_right_model() {
    let project = Project::with_page(
        "specialized",
        json!([
            {"id":"box","type":"panel","dataSet":"model1","components":[
                {"id":"u","type":"upload","fileId":"ID","fileName":"model2.owner",
                 "fileContent":"gone","moreFields":[{"name":"amount","valueType":"constant","value":7}]},
                {"id":"sig","type":"signinput","contentField":"model2.total","modifyTimeField":"status"},
                {"id":"editor","type":"richtextinput","dataSet":"model2","attachUploadEnable":true,
                 "fileId":"owner","fileName":"model1.status","fileSize":"model1.amount","modifyTime":"model2.total"},
                {"id":"wrong","type":"upload","dataSet":"MODEL2","fileContent":"Model2.owner"},
                {"id":"disabled","type":"richtextinput","attachUploadEnable":false,"fileName":"model1.amount"}]},
            {"id":"sig2","type":"signinput","contentField":"model2.total"},
            button(json!([
                {"id":"up","actionType":"submitData","submitRange":"component","submitComponent":["u"]},
                {"id":"sig","actionType":"submitData","submitRange":"component","submitComponent":["sig","sig2"]},
                {"id":"rt","actionType":"submitData","submitRange":"component","submitComponent":["editor"]},
                {"id":"none","actionType":"submitData","submitRange":"component","submitComponent":["wrong","disabled"]}
            ]))
        ]),
    );
    let writes = |id: &str| {
        project
            .links(&component(id))
            .into_iter()
            .filter_map(|s| s.strip_prefix("FieldWrite ").map(String::from))
            .collect::<BTreeSet<_>>()
    };
    let one = set(&[
        "field:model1.id",
        "field:data/tables/orders.tbl|id",
        "field:model1.amount",
        "field:data/tables/orders.tbl|amount",
        "field:model2.owner",
        "field:data/tables/archive.tbl|owner",
    ]);
    let two = set(&[
        "field:model2.total",
        "field:data/tables/archive.tbl|total",
        "field:model1.status",
        "field:data/tables/orders.tbl|status",
    ]);
    let three = set(&[
        "field:model2.owner",
        "field:data/tables/archive.tbl|owner",
        "field:model1.status",
        "field:data/tables/orders.tbl|status",
    ]);
    assert_eq!(writes("u"), one);
    assert_eq!(writes("sig"), two);
    assert_eq!(
        writes("sig2"),
        set(&["field:model2.total", "field:data/tables/archive.tbl|total"])
    );
    assert_eq!(writes("editor"), three);
    for (actor, expect) in [
        ("up", one),
        ("sig", two),
        ("rt", three),
        ("none", BTreeSet::new()),
    ] {
        for op in ["ActionWrites", "ActionValidates"] {
            assert_eq!(project.action_fields(actor, op), expect, "{actor} {op}");
        }
    }
    for id in ["u", "editor", "sig", "sig2", "wrong", "disabled"] {
        let links = project.links(&component(id));
        assert!(
            !links.iter().any(|l| l.starts_with("Reads field:")),
            "{id}: {links:?}"
        );
    }
    let issues = project.diagnostics();
    let at = |k: &str| issues.iter().any(|(_, d)| d.contains(k));
    assert!(
        at("components[0].components[0].fileContent")
            && at("components[0].components[3].fileContent"),
        "{issues:?}"
    );
}

/// BI 只给输入组件编译通用提交字段。改成按钮、文本或容器后，旧设置仍可能留在文件里。
/// 两个输入曾经指向同一列，改型后只看最终字段集合无法发现多算的来源。
#[test]
fn changing_an_input_to_a_container_retracts_only_its_own_binding() {
    let project = Project::new("input-type-change");
    let mut content = page(json!([
        {"id":"wrapper","type":"panel","dataSet":"model1","components":[
            {"id":"x","type":"input","submitField":"id"},
            {"id":"x","type":"input","submitField":"model1.id"}
        ]},
        button(json!([
            {"id":"save","actionType":"submitData","submitRange":"component","submitComponent":["wrapper"]},
            {"id":"reset","actionType":"resetData","submitRange":"component","submitComponent":["wrapper"]}
        ]))
    ]));
    for (kind, ids) in [
        ("input", json!(["x", "x@2"])),
        ("button", json!(["x@2"])),
        ("text", json!(["x@2"])),
        ("panel", json!(["x@2"])),
        ("input", json!(["x", "x@2"])),
    ] {
        content["canvas"]["components"][0]["components"][0]["type"] = json!(kind);
        project.write(PAGE, &content);
        project.scan();
        for (name, op, field) in [
            ("save", "ActionWrites", "id"),
            ("save", "ActionValidates", "id"),
            ("reset", "ActionLoadsData", "*"),
        ] {
            let rows = project.rows(&format!(
                "MATCH (a:Node)-[r:FieldWrite]->(b:Node) WHERE a.id = '{}' AND b.id = 'field:{PAGE}|model1.{field}' RETURN r.meta",
                action(name)
            ));
            let sources: Vec<_> = rows
                .iter()
                .map(|row| serde_json::from_str::<Value>(row[0].as_str().unwrap()).unwrap())
                .filter(|m| m["operation"] == op)
                .map(|m| m["input_ids"].clone())
                .collect();
            assert_eq!(sources, [ids.clone()], "{kind} {op}");
        }
        for (id, active) in [("x", kind == "input"), ("x@2", true)] {
            let links = project.links(&component(id));
            assert_eq!(
                links.contains("FieldWrite field:model1.id"),
                active,
                "{kind} {id}"
            );
            assert_eq!(
                links.contains("Writes model:data/tables/orders.tbl"),
                active,
                "{kind} {id}"
            );
        }
    }
}

/// 同一行同一列，交换根或重复一个根会改变最后覆盖的值。参与者仍按页面顺序展示。
/// 外层根被条件挡住时，不能把内层输入的访问顺序误算到它上面。
#[test]
fn overlapping_submissions_keep_draft_precedence_separate_from_page_order() {
    let project = Project::new("draft-priority");
    let mut content = page(json!([
        {"id":"outer","type":"panel","components":[
            {"id":"left","type":"panel","components":[
                {"id":"x","type":"input","submitField":"model1.id"}
            ]}
        ]},
        {"id":"right","type":"panel","components":[
            {"id":"x","type":"input","submitField":"model1.ID"}
        ]},
        button(json!([{"id":"save","actionType":"submitData","submitRange":"component"}]))
    ]));
    for (roots, blocked, wanted) in [
        (json!(["left", "right"]), false, json!(["x", "x@2"])),
        (json!(["right", "left"]), false, json!(["x@2", "x"])),
        (
            json!(["left", "right", "outer"]),
            false,
            json!(["x@2", "x"]),
        ),
        (json!(["left", "right", "outer"]), true, json!(["x", "x@2"])),
        (json!(["right", "left", "RIGHT"]), true, json!(["x", "x@2"])),
        (
            json!(["right", "left", "right", "left"]),
            true,
            json!(["x@2", "x"]),
        ),
    ] {
        content["canvas"]["components"][0]["submitCondition"] = json!(!blocked);
        content["canvas"]["components"][2]["actions"][0]["submitComponent"] = roots.clone();
        project.write(PAGE, &content);
        project.scan();
        let rows = project.rows(&format!(
            "MATCH (a:Node)-[r]->(b:Node) WHERE a.id = '{}' RETURN r.meta, b.id",
            action("save")
        ));
        let mut counts = (0, 0);
        for row in rows {
            let target = row[1].as_str().unwrap();
            if !target.starts_with("model:") && !target.starts_with("field:") {
                continue;
            }
            let m: Value = serde_json::from_str(row[0].as_str().unwrap()).unwrap();
            assert_eq!(m["input_ids"], json!(["x", "x@2"]));
            if m["operation"] == "ActionWrites" {
                counts.0 += 1;
                assert_eq!(m["draft_input_order"], wanted, "{roots} {blocked} {target}");
            } else {
                counts.1 += 1;
                assert_eq!(m["operation"], "ActionValidates");
                assert!(m.get("draft_input_order").is_none());
            }
        }
        assert_eq!(counts, (4, 4));
    }
}
