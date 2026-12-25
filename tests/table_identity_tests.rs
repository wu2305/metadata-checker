//! 表和列按定义它们的文件标识：同名的表各是各的，一列只有一个节点，指不到的引用如实报告。
#![cfg(feature = "grafeo-store")]

#[path = "support/active_grafeo.rs"]
mod active_grafeo;

use metadata_checker::graph_grafeo::GrafeoQueryReader;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::PathBuf;

const PAGE: &str = "app/a.app/page.spg";
const SALES: &str = "data/tables/sales/orders.tbl";
const ARCHIVE: &str = "data/tables/archive/orders.tbl";

struct Project {
    dir: PathBuf,
    db: PathBuf,
}

impl Project {
    fn new(case: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("mc-table-id-{case}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Self {
            db: dir.join("graph.grafeo"),
            dir,
        }
    }

    fn write(&self, path: &str, content: &Value) {
        let path = self.dir.join("project").join(path);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("create folder");
        std::fs::write(path, content.to_string()).expect("write file");
    }

    fn remove(&self, path: &str) {
        std::fs::remove_file(self.dir.join("project").join(path)).expect("remove file");
    }

    fn scan(&self) {
        active_grafeo::scan(&self.dir.join("project"), &self.db).expect("scan project");
    }

    /// 查询结果，每行拼成一段文字。
    fn rows(&self, query: &str) -> BTreeSet<String> {
        let reader = GrafeoQueryReader::open_active(&self.db, Some(&active_grafeo::binding()))
            .expect("open graph");
        let table = reader
            .query_gql_read_only(query, 10_000)
            .expect("query")
            .to_json();
        let rows: Vec<Vec<Value>> = serde_json::from_value(table["rows"].clone()).expect("rows");
        let text = |value: &Value| match value.as_str() {
            Some(text) => text.to_string(),
            None => value.to_string(),
        };
        rows.iter()
            .map(|row| row.iter().map(text).collect::<Vec<_>>().join(" "))
            .collect()
    }

    /// 页面数据源的列连到了表的哪一列。
    fn column_links(&self) -> BTreeSet<String> {
        self.rows("MATCH (a:Node)-[:FieldAlias]->(b:Node) RETURN a.id, b.id, b.name")
    }

    /// `path` 里没有落到对象上的引用：位置与原因。
    fn unresolved(&self, path: &str) -> Vec<String> {
        let entries = self.rows(&format!(
            "MATCH (s:IndexState) WHERE s.key = 'scanner_entry:{path}' RETURN s.value"
        ));
        let entry = entries.first().expect("scanner entry");
        let entry: Value = serde_json::from_str(entry).expect("json");
        let occurrences = entry["occurrences"].as_array().expect("occurrences");
        occurrences
            .iter()
            .map(|occurrence| {
                assert_eq!(occurrence["code"], "SCANNER_UNRESOLVED_REFERENCE");
                format!(
                    "{}: {}",
                    occurrence["location"]["json_path"].as_str().expect("path"),
                    occurrence["detail"].as_str().expect("detail")
                )
            })
            .collect()
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn column(name: &str, dbfield: &str) -> Value {
    json!({"name": name, "dbfield": dbfield, "dataType": "C", "isDimension": true})
}

fn table(columns: Value, database_table: &str) -> Value {
    json!({
        "dimensions": columns,
        "properties": {"datasource": "defdw", "dbTableName": database_table}
    })
}

fn source(id: &str, path: &str) -> Value {
    json!({"id": id, "modelType": "dwtable", "path": path})
}

/// 每个数据源配一个读取 `fields` 之一的文本组件。
fn page(sources: Value, fields: &[&str]) -> Value {
    let components: Vec<Value> = fields
        .iter()
        .enumerate()
        .map(|(index, field)| json!({"id": format!("text{index}"), "type": "text", "exp": field}))
        .collect();
    json!({
        "sources": sources,
        "canvas": {"id": "canvas", "type": "canvas", "components": components}
    })
}

fn set<const N: usize>(rows: [String; N]) -> BTreeSet<String> {
    BTreeSet::from(rows)
}

/// 目的：不同文件夹里的同名表是两张表，页面连到自己写的那一张；按名字查能同时看到两张。
#[test]
fn tables_with_the_same_file_name_stay_apart() {
    let project = Project::new("same-name");
    project.write(SALES, &table(json!([column("金额", "amount")]), "orders"));
    project.write(
        ARCHIVE,
        &table(json!([column("旧金额", "amount")]), "old_orders"),
    );
    project.write(
        PAGE,
        &page(
            json!([
                source("model1", "$DATA:/sales/orders.tbl"),
                source("model2", "../../data/tables/archive/orders.tbl")
            ]),
            &["model1.amount", "model2.amount"],
        ),
    );
    project.scan();
    assert_eq!(
        project.rows("MATCH (m:Node) WHERE m.name = 'orders' AND m.path <> 'database' RETURN m.id"),
        set([format!("model:{ARCHIVE}"), format!("model:{SALES}")])
    );
    assert_eq!(
        project.column_links(),
        set([
            format!("field:{PAGE}|model1.amount field:{SALES}|amount 金额"),
            format!("field:{PAGE}|model2.amount field:{ARCHIVE}|amount 旧金额"),
        ])
    );
}

/// 目的：一列只有一个节点。页面写数据库列名（大小写不限）或显示名，都落到同一个节点上；
/// 没写数据库列名、或与前一列重复登记的列，用显示名标识。
#[test]
fn a_column_has_one_node_however_it_is_written() {
    let project = Project::new("columns");
    let columns = json!([
        column("审批状态", "approvalStatus"),
        column("code", "id"),
        column("编号", "code"),
        column("开始", "period"),
        column("结束", "PERIOD"),
        column("无列名", "")
    ]);
    project.write(SALES, &table(columns, "orders"));
    let mut content = page(
        json!([source("model1", "$DATA:/sales/orders.tbl"), {
            "id": "flow1", "modelType": "dataflow",
            "content": {"dimensions": [column("月份", "month_id")], "dataFlow": {"nodes": {}}}
        }]),
        &[
            "model1.approvalStatus",
            "model1.APPROVALSTATUS",
            "model1.审批状态",
            "model1.code",
            "flow1.MONTH_ID",
        ],
    );
    content["sources"][0]["customFields"] = json!([{"name": "ID", "dbfield": "ID", "exp": "1"}]);
    project.write(PAGE, &content);
    project.scan();
    let columns = |path: &str| {
        project.rows(&format!(
            "MATCH (f:Node) WHERE f.id STARTS WITH 'field:{path}|' RETURN f.id, f.name"
        ))
    };
    assert_eq!(
        columns(SALES),
        set([
            format!("field:{SALES}|approvalStatus 审批状态"),
            format!("field:{SALES}|code 编号"),
            format!("field:{SALES}|id code"),
            format!("field:{SALES}|period 开始"),
            format!("field:{SALES}|无列名 无列名"),
            format!("field:{SALES}|结束 结束"),
        ])
    );
    assert_eq!(
        project.column_links(),
        set([
            format!("field:{PAGE}|model1.approvalStatus field:{SALES}|approvalStatus 审批状态"),
            format!("field:{PAGE}|model1.code field:{SALES}|code 编号"),
        ])
    );
    let readers = |id: String| {
        project.rows(&format!(
            "MATCH (c:Node)-[:Reads]->(f:Node) WHERE f.id = '{id}' RETURN c.name"
        ))
    };
    assert_eq!(readers(format!("field:{SALES}|approvalStatus")).len(), 3);
    assert_eq!(readers(format!("field:{PAGE}|flow1.month_id")).len(), 1);
}

/// 目的：指不到表文件的路径和表里没有的列不留节点，而是记下位置与原因；
/// 平台算出的量（总行数）和页面自定义字段不算错。
#[test]
fn references_that_lead_nowhere_are_reported() {
    let project = Project::new("unresolved");
    project.write(SALES, &table(json!([column("金额", "amount")]), "orders"));
    let mut content = page(
        json!([
            source("model1", "$DATA:/sales/orders.tbl"),
            source("model2", "$DATA:/sales/gone.tbl")
        ]),
        &[
            "model1.removed",
            "model1.totalRowCount__",
            "model1.CALC_1",
            "model2.amount",
        ],
    );
    content["sources"][0]["customFields"] =
        json!([{"name": "大单", "dbfield": "CALC_1", "exp": "1"}]);
    project.write(PAGE, &content);
    let flow = "data/tables/sales/flow.tbl";
    project.write(
        flow,
        &json!({
            "dimensions": [],
            "properties": {"depends": ["orders.tbl", "gone.tbl"]},
            "dataFlow": {"nodes": {"n1": {"moduleTablePath": "$DATA:/sales/orders.tbl"}}}
        }),
    );
    project.scan();
    assert_eq!(
        project.unresolved(PAGE),
        [
            "sources[1].path: source table does not exist: data/tables/sales/gone.tbl".to_string(),
            format!(
                "canvas.components[0].exp: model1 has no column removed (columns are defined in {SALES})"
            ),
        ]
    );
    assert_eq!(
        project.unresolved(flow),
        ["properties.depends[1]: source table does not exist: data/tables/sales/gone.tbl"]
    );
    assert_eq!(
        project.rows("MATCH (m:Node) WHERE m.id CONTAINS '.tbl' RETURN m.id"),
        set([
            format!("field:{SALES}|amount"),
            format!("model:{SALES}"),
            format!("model:{flow}"),
            format!("step:{flow}|n1"),
        ])
    );
    assert_eq!(
        project.rows("MATCH (a:Node)-[:DataflowInput]->(b:Node) RETURN a.id, b.id"),
        set([
            format!("model:{PAGE}|model1 model:{SALES}"),
            format!("model:{flow} model:{SALES}"),
        ])
    );
}

/// 目的：数据库里的表与登记它的文件是两个对象，同名也不会连到自己；
/// 两个文件登记同一张数据库表时共用一个节点，数据源不同则不共用。
#[test]
fn a_database_table_is_not_its_file() {
    let project = Project::new("database");
    let columns = json!([column("金额", "amount")]);
    project.write(SALES, &table(columns.clone(), "orders"));
    project.write(ARCHIVE, &table(columns.clone(), "orders"));
    let other = "data/tables/other.tbl";
    let mut content = table(columns, "orders");
    content["properties"]["datasource"] = json!("crm");
    content["properties"]["dbSchema"] = json!("dbo");
    project.write(other, &content);
    project.scan();
    assert_eq!(
        project.rows("MATCH (a:Node)-[:OutputsTo]->(b:Node) RETURN a.id, b.id, b.name, b.path"),
        set([
            format!("model:{ARCHIVE} model:db:defdw/orders orders database"),
            format!("model:{SALES} model:db:defdw/orders orders database"),
            format!("model:{other} model:db:crm/dbo.orders orders database"),
        ])
    );
}

/// 目的：表文件改了列名、消失或重新出现时，没有改动的页面也重新对照，不留旧结论。
#[test]
fn a_page_follows_changes_in_the_tables_it_uses() {
    let project = Project::new("incremental");
    let old = table(json!([column("金额", "amount")]), "orders");
    project.write(SALES, &old);
    project.write(
        PAGE,
        &page(
            json!([source("model1", "$DATA:/sales/orders.tbl")]),
            &["model1.amount"],
        ),
    );
    project.scan();
    let linked = set([format!(
        "field:{PAGE}|model1.amount field:{SALES}|amount 金额"
    )]);
    assert_eq!(project.column_links(), linked);

    project.write(SALES, &table(json!([column("数量", "quantity")]), "orders"));
    project.scan();
    assert_eq!(project.column_links(), BTreeSet::new());
    assert_eq!(project.unresolved(PAGE).len(), 1);

    project.remove(SALES);
    project.scan();
    assert_eq!(
        project.unresolved(PAGE),
        [format!(
            "sources[0].path: source table does not exist: {SALES}"
        )]
    );

    project.write(SALES, &old);
    project.scan();
    assert_eq!(project.column_links(), linked);
    assert_eq!(project.unresolved(PAGE), Vec::<String>::new());
}
