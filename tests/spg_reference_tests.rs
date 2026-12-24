//! `.spg` 页面里的引用：按写法识别，按本页声明解释，对不上的如实报告。
#![cfg(feature = "grafeo-store")]

#[path = "support/active_grafeo.rs"]
mod active_grafeo;

use metadata_checker::graph_grafeo::GrafeoQueryReader;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::PathBuf;

/// 两个页面和两张表；`list.spg` 带着参数打开 `detail.spg`。
struct Project {
    dir: PathBuf,
    db: PathBuf,
}

impl Project {
    fn new(case: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("mc-spg-refs-{case}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let project = Self {
            db: dir.join("graph.grafeo"),
            dir,
        };
        project.write(
            "data/tables/orders.tbl",
            &table(&["amount", "customer", "status"]),
        );
        project.write("data/tables/archive.tbl", &table(&["total", "owner"]));
        project
    }

    fn write(&self, path: &str, content: &Value) {
        let path = self.dir.join("project").join(path);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("create folder");
        std::fs::write(path, content.to_string()).expect("write file");
    }

    fn scan(&self) {
        active_grafeo::scan(&self.dir.join("project"), &self.db).expect("scan project");
    }

    fn rows(&self, query: &str) -> Vec<Vec<Value>> {
        let reader = GrafeoQueryReader::open_active(&self.db, Some(&active_grafeo::binding()))
            .expect("open graph");
        let table = reader
            .query_gql_read_only(query, 10_000)
            .expect("query")
            .to_json();
        serde_json::from_value(table["rows"].clone()).expect("rows")
    }

    /// `owner` 出发的全部边，写成 `<边类型> <目标 id>`；省略页面前缀。
    fn links(&self, owner: &str) -> BTreeSet<String> {
        let rows = self.rows(&format!(
            "MATCH (a:Node)-[r]->(b:Node) WHERE a.id = '{owner}' RETURN type(r), b.id"
        ));
        rows.iter()
            .map(|row| {
                let target = row[1].as_str().expect("target id");
                let target = target.replace("app/a.app/detail.spg|", "");
                format!("{} {target}", row[0].as_str().expect("edge type"))
            })
            .collect()
    }

    fn node_ids(&self, prefix: &str) -> BTreeSet<String> {
        self.rows(&format!(
            "MATCH (n:Node) WHERE n.id STARTS WITH '{prefix}' RETURN n.id"
        ))
        .iter()
        .map(|row| row[0].as_str().expect("id").to_string())
        .collect()
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn table(columns: &[&str]) -> Value {
    let dimensions: Vec<Value> = columns
        .iter()
        .map(|name| json!({"name": name, "dbfield": name.to_uppercase(), "isDimension": true}))
        .collect();
    json!({"dimensions": dimensions, "properties": {"modelDataType": "Table"}})
}

const DETAIL: &str = "app/a.app/detail.spg";

fn detail_page(components: Value) -> Value {
    json!({
        "params": [{"id": "param1", "name": "order_id", "desc": "订单号"}],
        "sources": [
            {
                "id": "model1", "modelType": "dwtable", "path": "$DATA:/orders.tbl",
                "customFields": [{"name": "大单", "dbfield": "CALC_1", "exp": "model1.amount>10"}],
                "filter": {"clauses": [
                    {"leftExp": "model1.status", "operator": "==", "rightValue": "1"},
                    {"exp": "model1.customer = param1"}
                ]}
            },
            {"id": "model2", "modelType": "dwtable", "path": "$DATA:/archive.tbl"},
            {"id": "model3", "modelType": "dataflow", "content": {
                "dimensions": [{"name": "month", "isDimension": true}], "dataFlow": {"nodes": {}}
            }}
        ],
        "canvas": {"id": "canvas", "type": "canvas", "components": components}
    })
}

fn has(links: &BTreeSet<String>, expected: &[&str]) {
    for link in expected {
        assert!(links.contains(*link), "缺少 {link}：{links:#?}");
    }
}

fn component(id: &str) -> String {
    format!("comp:{DETAIL}|{id}")
}

#[test]
fn component_properties_link_to_the_fields_they_name() {
    let project = Project::new("components");
    project.write(
        DETAIL,
        &detail_page(json!([
            {"id": "list1", "type": "list", "dataSet": "model1", "columns": [
                {"id": "column1", "type": "list.column", "field": "model1.amount"},
                {"id": "column2", "type": "list.column", "value": "客户：${customer.name}"}
            ]},
            {"id": "combobox1", "type": "combobox", "dimension": "model2.owner"},
            {"id": "text1", "type": "text", "value": "共 ${model3.month} 月，${param1}"},
            {"id": "text2", "type": "text", "exp": "model1.CALC_1 //+model2.total"},
            {"id": "text3", "type": "text",
             "exp": "CASE WHEN combobox1.value='model2.total' THEN model1.status END"},
            {"id": "input1", "type": "input", "submitField": "model1.amount"}
        ])),
    );
    project.scan();

    has(
        &project.links(&component("list1")),
        &["Reads model:model1", "Reads model:orders"],
    );
    has(
        &project.links(&component("column1")),
        &["Reads field:model1.amount", "Reads field:orders.amount"],
    );
    // 没写数据源的名称是外层数据集的字段；`.name` 是维表属性，列是 `customer`
    has(
        &project.links(&component("column2")),
        &["Reads field:model1.customer", "Reads field:orders.customer"],
    );
    has(
        &project.links(&component("combobox1")),
        &["Reads field:model2.owner", "Reads field:archive.owner"],
    );
    has(
        &project.links(&component("text1")),
        &["Reads field:model3.month", "DependsOn param:order_id"],
    );
    let custom = project.links(&component("text2"));
    has(
        &custom,
        &["Reads field:model1.CALC_1", "Reads model:orders"],
    );
    assert!(
        !custom.iter().any(|link| link.contains("total")),
        "注释掉的引用不算：{custom:#?}"
    );
    let expression = project.links(&component("text3"));
    has(
        &expression,
        &["Reads field:orders.status", "DependsOn comp:combobox1"],
    );
    assert!(
        !expression.iter().any(|link| link.contains("total")),
        "字符串里的文字不是引用：{expression:#?}"
    );

    let form = project.links(&component("input1"));
    has(&form, &["FieldWrite field:orders.amount"]);
    assert!(
        !form.iter().any(|link| link.starts_with("Reads")),
        "只提交、不显示的字段不算读取：{form:#?}"
    );

    // 图里不出现没有依据的模型，也不给表添不存在的列
    let global_models: Vec<String> = project
        .node_ids("model:")
        .into_iter()
        .filter(|id| !id.contains('|'))
        .collect();
    assert_eq!(global_models, ["model:archive", "model:orders"]);
    assert!(!project.node_ids("field:").contains("field:orders.CALC_1"));
}

#[test]
fn filter_conditions_link_to_fields() {
    let project = Project::new("filters");
    project.write(DETAIL, &detail_page(json!([])));
    project.scan();

    let rows = project.rows(
        "MATCH (c:Node)-[r:DependsOn]->(f:Node) \
         WHERE c.node_type = 'Condition' AND f.node_type = 'Field' RETURN f.id",
    );
    let fields: BTreeSet<&str> = rows
        .iter()
        .map(|row| row[0].as_str().expect("id"))
        .collect();
    for field in ["model1.status", "model1.customer"] {
        let id = format!("field:{DETAIL}|{field}");
        assert!(fields.contains(id.as_str()), "缺少 {id}：{fields:?}");
    }
    assert!(fields.contains(format!("param:{DETAIL}|order_id").as_str()));
}

#[test]
fn actions_link_to_everything_they_use() {
    let project = Project::new("actions");
    project.write(
        DETAIL,
        &detail_page(json!([
            {"id": "input1", "type": "input", "exp": "model1.amount"},
            {"id": "button1", "type": "button", "actions": [
                {"id": "a1", "actionType": "webAPI", "params": [
                    {"name": "who", "value": "${model1.customer}"},
                    {"name": "order", "value": "=param1"},
                    {"name": "text", "value": "input1"}
                ]},
                {"id": "a2", "actionType": "copyDataTo",
                 "sourceDataSetId": "model1", "targetDataSetId": "model2", "fieldValues": [
                    {"name": "total", "value": "amount", "valueType": "sourceDatasetField"},
                    {"name": "owner", "value": "$user.id", "valueType": "exp"}
                ]},
                {"id": "a3", "actionType": "setComponentProperty", "compId": "input1",
                 "propertyValue": "plain words"},
                {"id": "a4", "actionType": "deleteData", "dataSet": "model2"},
                {"id": "a5", "actionType": "updateData", "dataSet": "model2", "fieldValues": [
                    {"name": "total", "value": "input1.value", "valueType": "exp"}
                ]}
            ]}
        ])),
    );
    project.scan();
    let links = |action: &str| project.links(&format!("action:{DETAIL}|button1|{action}"));

    let web = links("a1");
    has(
        &web,
        &[
            "ActionReads field:orders.customer",
            "ActionReads param:order_id",
        ],
    );
    assert!(
        !web.contains("ActionReads comp:input1"),
        "没有 `=` 或 `${{}}` 的参数值是普通文字：{web:#?}"
    );
    has(
        &links("a2"),
        &[
            "ActionReads field:orders.amount",
            "ActionReads user:user.id",
            "ActionWrites model:archive",
            "FieldWrite field:archive.total",
            "FieldWrite field:archive.owner",
        ],
    );
    assert_eq!(
        links("a3"),
        BTreeSet::from(["ActionControlsComponent comp:input1".to_string()])
    );
    has(&links("a4"), &["ActionWrites model:archive"]);
    has(
        &links("a5"),
        &["FieldWrite field:archive.total", "ActionReads comp:input1"],
    );
}

/// 链接按参数名传值，页面内按 id 使用；两边必须是同一个节点，与哪个页面先扫描、
/// 后来只重扫哪一个都无关。
#[test]
fn a_passed_parameter_is_the_one_the_target_page_uses() {
    let project = Project::new("params");
    project.write(
        DETAIL,
        &detail_page(json!([{"id": "text1", "type": "text", "value": "${param1}"}])),
    );
    let opener = |text: &str| {
        json!({
            "referenceResources": ["detail.spg"],
            "canvas": {"id": "canvas", "type": "canvas", "components": [
                {"id": "button1", "type": "button", "value": text, "actions": [
                    {"id": "a1", "actionType": "link", "targetType": "app", "path": 0,
                     "data": [{"name": "order_id", "value": "'7'"}]}
                ]}
            ]}
        })
    };
    let check = |stage: &str| {
        let rows = project.rows(
            "MATCH (a:Node)-[:PassesParam]->(p:Node)<-[:DependsOn]-(c:Node) \
             WHERE c.node_type = 'Component' RETURN a.id, p.id, c.id, p.meta",
        );
        assert_eq!(rows.len(), 1, "{stage}：{rows:?}");
        assert_eq!(rows[0][1], format!("param:{DETAIL}|order_id"), "{stage}");
        assert_eq!(rows[0][2], component("text1"), "{stage}");
        let meta: Value = serde_json::from_str(rows[0][3].as_str().expect("meta")).expect("json");
        assert_eq!(meta["param_id"], "param1", "{stage}");
        assert_eq!(meta["description"], "订单号", "{stage}");
    };
    // `a_list` 在 `detail` 之前扫描，`z_list` 在它之后
    for name in ["a_list", "z_list"] {
        let path = format!("app/a.app/{name}.spg");
        project.write(&path, &opener("打开"));
        project.scan();
        check(name);
        project.write(&path, &opener("再打开"));
        project.scan();
        check(&format!("{name} 重扫"));
        std::fs::remove_file(project.dir.join("project").join(&path)).expect("remove page");
    }
}

#[test]
fn names_that_match_nothing_are_reported_once_per_place() {
    let project = Project::new("unresolved");
    project.write(
        DETAIL,
        &detail_page(json!([
            {"id": "text1", "type": "text", "visibleCondition": "gone1.value = 1"},
            {"id": "input1", "type": "input", "submitField": "model9.amount"}
        ])),
    );
    project.scan();

    let rows = project.rows(&format!(
        "MATCH (s:IndexState) WHERE s.key = 'scanner_entry:{DETAIL}' RETURN s.value"
    ));
    let entry: Value = serde_json::from_str(rows[0][0].as_str().expect("value")).expect("json");
    let found: Vec<(&str, &str)> = entry["occurrences"]
        .as_array()
        .expect("occurrences")
        .iter()
        .map(|item| {
            let location = &item["location"];
            (
                location["node_id"].as_str().expect("node id"),
                location["json_path"].as_str().expect("json path"),
            )
        })
        .collect();
    assert_eq!(
        found,
        [
            (
                component("text1").as_str(),
                "canvas.components[0].visibleCondition"
            ),
            (
                component("input1").as_str(),
                "canvas.components[1].submitField"
            ),
        ]
    );
    assert!(
        !project
            .node_ids("model:")
            .iter()
            .any(|id| id.contains("model9"))
    );
}

/// 同一处引用已由主流程连过时不重复建边。
#[test]
fn a_reference_is_linked_once() {
    let project = Project::new("once");
    project.write(
        DETAIL,
        &detail_page(json!([
            {"id": "input1", "type": "input", "exp": "model1.amount", "value": "${model1.amount}"}
        ])),
    );
    project.scan();
    let rows = project.rows(&format!(
        "MATCH (a:Node)-[r:Reads]->(b:Node) WHERE a.id = '{}' AND b.id = 'field:orders.amount' \
         RETURN r.meta",
        component("input1")
    ));
    let fields: Vec<Value> = rows
        .iter()
        .map(|row| serde_json::from_str::<Value>(row[0].as_str().expect("meta")).expect("json"))
        .map(|meta| meta["source_field"].clone())
        .collect();
    // 主流程按属性各记一条；补充的引用不再添第三条
    assert_eq!(fields.len(), 2, "{fields:?}");
}

/// 目的：停用的动作只留下节点；其余动作带着顺序、名称和等待条件，步骤可以从图里排出来。
#[test]
fn switched_off_actions_touch_nothing_and_steps_keep_their_order() {
    let project = Project::new("steps");
    project.write(
        DETAIL,
        &detail_page(json!([{"id": "button1", "type": "button", "actions": [
            {"id": "a9", "actionType": "updateData", "triggerType": "click", "dataSet": "model2",
             "name": "写入归档", "enabled": "condition", "conditionExp": "param1='1'",
             "waitStatus": "end", "fieldValues": [
                {"name": "total", "value": "1", "valueType": "const"}
            ]},
            {"id": "a1", "actionType": "updateData", "triggerType": "click", "dataSet": "model2",
             "enabled": "false", "conditionExp": "model1.status='1'", "fieldValues": [
                {"name": "owner", "value": "model1.customer", "valueType": "exp"}
            ]},
            {"id": "a5", "actionType": "submitData", "triggerType": "click", "enabled": false},
            {"id": "a2", "actionType": "deleteData", "triggerType": "click", "dataSet": "model2"}
        ]}])),
    );
    project.scan();
    let action = |id: &str| format!("action:{DETAIL}|button1|{id}");
    let meta = |id: &str| -> Value {
        let rows = project.rows(&format!(
            "MATCH (a:Node) WHERE a.id = '{}' RETURN a.meta",
            action(id)
        ));
        serde_json::from_str(rows[0][0].as_str().expect("meta")).expect("json")
    };

    assert_eq!(project.links(&action("a1")), BTreeSet::new());
    assert_eq!(project.links(&action("a5")), BTreeSet::new());
    assert_eq!(
        project.node_ids(&format!("cond:{DETAIL}|button1#")),
        BTreeSet::from([format!("cond:{DETAIL}|button1#a9#conditionExp")])
    );
    has(
        &project.links(&action("a9")),
        &["FieldWrite field:archive.total"],
    );
    has(
        &project.links(&action("a2")),
        &["ActionWrites model:archive"],
    );
    let expected = json!({
        "enabled": "condition", "order": 1, "title": "写入归档", "waitStatus": "end",
        "conditionExp": "param1='1'", "waitPrev": null, "condition": null, "triggerType": "click",
    });
    assert_eq!(meta("a9"), expected);
    assert_eq!(meta("a1")["enabled"], json!("false"));
    let last = json!({
        "enabled": "true", "order": 4,
        "conditionExp": null, "waitPrev": null, "condition": null, "triggerType": "click",
    });
    assert_eq!(meta("a2"), last);
}

/// 目的：两个按钮 id 相同时各有节点，动作、条件和所属面板都不混在一起；
/// 按 id 的引用连到保留原 id 的那个。
#[test]
fn components_with_the_same_id_stay_apart() {
    let project = Project::new("same-id");
    let button = |data_set: &str, condition: &str| {
        json!({"id": "button1", "type": "button", "visibleCondition": condition, "actions": [
            {"id": "a1", "actionType": "deleteData", "dataSet": data_set}
        ]})
    };
    project.write(
        DETAIL,
        &detail_page(json!([
            {"id": "panel1", "type": "panel", "components": [button("model1", "param1='1'")]},
            {"id": "panel2", "type": "panel", "components": [button("model2", "param1='2'")]},
            {"id": "text1", "type": "text", "exp": "button1.value"}
        ])),
    );
    project.scan();
    assert_eq!(
        project.node_ids(&component("button1")),
        BTreeSet::from([component("button1"), component("button1@2")])
    );
    has(
        &project.links(&component("panel1")),
        &["Contains comp:button1"],
    );
    has(
        &project.links(&component("panel2")),
        &["Contains comp:button1@2"],
    );
    for (id, model, other, condition) in [
        ("button1", "model:orders", "model:archive", "param1='1'"),
        ("button1@2", "model:archive", "model:orders", "param1='2'"),
    ] {
        let links = project.links(&format!("action:{DETAIL}|{id}|a1"));
        has(&links, &[&format!("ActionWrites {model}")]);
        assert!(
            !links.contains(&format!("ActionWrites {other}")),
            "{id} 混进了另一个按钮的动作：{links:#?}"
        );
        let meta = project.rows(&format!(
            "MATCH (c:Node) WHERE c.id STARTS WITH 'cond:{DETAIL}|{id}#visibleCondition#' RETURN c.meta"
        ));
        let meta: Value = serde_json::from_str(meta[0][0].as_str().expect("meta")).expect("json");
        assert_eq!(meta["raw_expr"], json!(condition));
    }
    has(
        &project.links(&component("text1")),
        &["DependsOn comp:button1"],
    );
}

/// 目的：页面用数据库列名，能沿一条边找到中文名和定义；说不清指哪一列时不连。
#[test]
fn a_database_column_leads_to_its_definition() {
    let project = Project::new("columns");
    let column =
        |name: &str, dbfield: &str| json!({"name": name, "dbfield": dbfield, "dataType": "C"});
    let columns = json!([
        column("审批状态", "approvalStatus"),
        column("same", "same"),
        column("code", "id"),
        column("编号", "code"),
        column("开始", "period"),
        column("结束", "period"),
        column("无列名", "")
    ]);
    project.write(
        "data/tables/orders.tbl",
        &json!({"dimensions": columns, "properties": {"modelDataType": "Table"}}),
    );
    let mut page = detail_page(json!([
        {"id": "text1", "type": "text", "exp": "model1.approvalStatus"},
        {"id": "text2", "type": "text", "exp": "model3.month_id"}
    ]));
    page["sources"][2]["content"]["dimensions"] = json!([column("月份", "month_id")]);
    project.write(DETAIL, &page);
    project.scan();

    let aliases = |prefix: &str| -> BTreeSet<String> {
        project
            .rows(&format!(
                "MATCH (a:Node)-[r:FieldAlias]->(b:Node) WHERE a.id STARTS WITH '{prefix}' \
                 RETURN a.id, b.id, r.field_path"
            ))
            .iter()
            .map(|row| {
                row.iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect()
    };
    assert_eq!(
        aliases("field:orders."),
        BTreeSet::from([
            "field:orders.approvalStatus field:orders.审批状态 orders.approvalStatus".to_string(),
            "field:orders.id field:orders.code orders.id".to_string(),
        ])
    );
    assert_eq!(
        aliases(&format!("field:{DETAIL}|model3.")),
        BTreeSet::from([format!(
            "field:{DETAIL}|model3.month_id field:{DETAIL}|model3.月份 model3.month_id"
        )])
    );
    let used = project.rows(
        "MATCH (f:Node) WHERE f.id = 'field:orders.approvalStatus' RETURN f.name, f.meta, f.path",
    );
    let meta: Value = serde_json::from_str(used[0][1].as_str().expect("meta")).expect("json");
    assert_eq!(used[0][0], json!("approvalStatus"));
    assert_eq!(
        meta,
        json!({"name": "审批状态", "dbfield": "approvalStatus"})
    );
    assert_eq!(used[0][2], json!("data/tables/orders.tbl"));
}

/// 目的：提交动作写入的正是提交范围里的输入：点名面板时包括面板里各层的输入，
/// 没设范围时只到所在对话框，不会把整页的输入都算进来。
#[test]
fn a_submit_writes_the_inputs_in_its_range() {
    let project = Project::new("submit");
    let input = |id: &str, field: &str| json!({"id": id, "type": "input", "submitField": field});
    let submits = json!([
        {"id": "named", "actionType": "submitData", "submitRange": "component",
         "submitComponent": ["panel1"]},
        {"id": "page", "actionType": "submitData", "submitRange": "page"},
        {"id": "data", "actionType": "submitData", "submitRange": "dataset", "dataSet": ["model2"]},
        {"id": "unset", "actionType": "submitData"},
        {"id": "dialog", "actionType": "submitData", "submitRange": "dialog"}
    ]);
    project.write(
        DETAIL,
        &detail_page(json!([
            {"id": "panel1", "type": "panel", "components": [
                {"id": "panel2", "type": "panel", "components": [input("input1", "model1.amount")]}
            ]},
            {"id": "dialog1", "type": "dialog", "components": [
                input("input2", "model1.status"),
                {"id": "button2", "type": "button", "actions": submits.clone()}
            ]},
            input("input3", "model2.total"),
            {"id": "button1", "type": "button", "actions": submits}
        ])),
    );
    project.scan();
    let written = |button: &str, action: &str| -> Vec<String> {
        project
            .links(&format!("action:{DETAIL}|{button}|{action}"))
            .iter()
            .filter_map(|link| link.strip_prefix("FieldWrite field:"))
            .filter(|field| !field.starts_with("model"))
            .map(str::to_string)
            .collect()
    };
    let everything = vec!["archive.total", "orders.amount", "orders.status"];
    for button in ["button1", "button2"] {
        assert_eq!(written(button, "named"), vec!["orders.amount"]);
        assert_eq!(written(button, "page"), everything);
        assert_eq!(written(button, "data"), vec!["archive.total"]);
    }
    assert_eq!(written("button1", "unset"), everything);
    assert_eq!(written("button1", "dialog"), Vec::<String>::new());
    assert_eq!(written("button2", "unset"), vec!["orders.status"]);
    assert_eq!(written("button2", "dialog"), vec!["orders.status"]);
}

/// 目的：两种「打开资源」的链接都连到目标页；打开网址的链接不看残留的下标。
#[test]
fn both_kinds_of_resource_links_reach_their_page() {
    let project = Project::new("links");
    let link = |id: &str, target_type: &str| json!({"id": id, "actionType": "link", "targetType": target_type, "path": 0});
    let mut page = detail_page(json!([{"id": "button1", "type": "button", "actions": [
        link("a1", "app"), link("a2", "ana"), link("a3", "url")
    ]}]));
    page["referenceResources"] = json!(["list.spg"]);
    project.write(DETAIL, &page);
    project.write(
        "app/a.app/list.spg",
        &json!({"canvas": {"id": "canvas", "type": "canvas"}}),
    );
    project.scan();
    let links = |action: &str| project.links(&format!("action:{DETAIL}|button1|{action}"));
    let opens = BTreeSet::from(["ActionNavigates page:app/a.app/list.spg".to_string()]);
    assert_eq!(links("a1"), opens);
    assert_eq!(links("a2"), opens);
    assert_eq!(links("a3"), BTreeSet::new());
}
