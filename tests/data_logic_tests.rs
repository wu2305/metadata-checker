#![cfg(all(feature = "cli-local", feature = "grafeo-store"))]

//! 表与数据流的数据逻辑进入图谱：步骤、过滤、关联、公式，以及每个输出列的来源。
//!
//! 期望值从夹具内容按平台规则手工推出，不取自扫描结果。

#[path = "support/active_grafeo.rs"]
mod active_grafeo;

use metadata_checker::graph::{Edge, EdgeType, Node, NodeType};
use metadata_checker::graph_store::GraphReadStore;
use metadata_checker::scanner::indexer::IndexScanStore;
use serde_json::{Value, json};
use std::path::PathBuf;

const ORDERS: &str = "data/tables/orders.tbl";
const SHOPS: &str = "data/tables/dim/shops.tbl";
const REPORT: &str = "data/tables/report.tbl";
const PAGE: &str = "app/sales.app/list.spg";

struct Project {
    root: PathBuf,
}

impl Project {
    fn new(tag: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let root = std::env::temp_dir().join(format!("logic-{tag}-{nanos}-{}", std::process::id()));
        let project = Self { root };
        project.write(ORDERS, orders());
        project.write(SHOPS, shops());
        project
    }

    fn write(&self, path: &str, content: Value) {
        let path = self.root.join("project").join(path);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("create dir");
        std::fs::write(path, content.to_string()).expect("write");
    }

    fn scan_into(&self, name: &str) -> Graph {
        let db = self.root.join(name);
        active_grafeo::scan(&self.root.join("project"), &db).expect("scan");
        Graph::read(&active_grafeo::open(&db))
    }

    fn scan(&self) -> Graph {
        self.scan_into("graph.grafeo")
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        // 临时目录，清理失败不影响结果
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

struct Graph {
    nodes: Vec<Node>,
    edges: Vec<Edge>,
    unresolved: Vec<String>,
}

impl Graph {
    fn read(store: &impl IndexScanStore) -> Self {
        let nodes: Vec<Node> = GraphReadStore::iter_nodes(store).expect("nodes").collect();
        let mut edges = Vec::new();
        for node in &nodes {
            let neighbors = store.get_node_edges(&node.id).expect("edges");
            let outgoing = neighbors.map(|views| views.outgoing).unwrap_or_default();
            edges.extend(outgoing.into_iter().map(|view| view.edge));
        }
        let mut unresolved = Vec::new();
        for (_, bytes) in store
            .load_scanner_diagnostic_entries()
            .expect("diagnostics")
        {
            let entry: Value = serde_json::from_slice(&bytes).expect("json");
            for occurrence in entry["occurrences"].as_array().into_iter().flatten() {
                unresolved.push(
                    occurrence["detail"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string(),
                );
            }
        }
        unresolved.sort();
        Self {
            nodes,
            edges,
            unresolved,
        }
    }

    fn node(&self, id: &str) -> &Node {
        let found = self.nodes.iter().find(|node| node.id == id);
        found.unwrap_or_else(|| panic!("no node {id}"))
    }

    fn meta(&self, id: &str) -> &Value {
        self.node(id).meta.as_ref().expect("meta")
    }

    /// `from` 的某类出边：`(field_path, 目标)`，有序。
    fn targets(&self, from: &str, edge_type: EdgeType) -> Vec<(String, String)> {
        let mut found: Vec<(String, String)> = self
            .edges
            .iter()
            .filter(|edge| edge.from == from && edge.edge_type == edge_type)
            .map(|edge| (edge.field_path.clone().unwrap_or_default(), edge.to.clone()))
            .collect();
        found.sort();
        found
    }

    /// 图的全部内容，用于比较两次扫描。
    fn content(&self) -> Vec<String> {
        let nodes = self.nodes.iter().map(|node| format!("{node:?}"));
        let edges = self.edges.iter().map(|edge| format!("{edge:?}"));
        let mut content: Vec<String> = nodes.chain(edges).collect();
        content.sort();
        content
    }
}

fn pairs(expected: &[(&str, &str)]) -> Vec<(String, String)> {
    let owned = |(left, right): &(&str, &str)| (left.to_string(), right.to_string());
    expected.iter().map(owned).collect()
}

fn orders() -> Value {
    json!({
        "properties": {
            "dbTableName": "ORDERS",
            "datasource": "defdw",
            "primaryKeys": ["ID"],
            "extractMethod": "Merge",
            "dataFilter": "[删除]=0",
            "modelDataType": "App"
        },
        "auditRules": [
            {"id": "a", "type": "nonempty", "field": "ID"},
            {"id": "b", "type": "nonempty", "field": "AMOUNT", "deleted": true}
        ],
        "dimensions": [
            {"name": "编号", "dbfield": "ID", "dataType": "C"},
            {"name": "门店", "dbfield": "SHOP", "dataType": "C", "dimensionPath": "dim/shops.tbl"},
            {"name": "状态", "dbfield": "STATE", "dataType": "C", "defaultValueExp": "'1'"},
            {"name": "删除", "dbfield": "DELETED", "dataType": "I"},
            {"name": "创建人", "dbfield": "CREATOR", "dataType": "C", "defaultValueExp": "$user.id"}
        ],
        "measures": [
            {"name": "金额", "dbfield": "AMOUNT", "dataType": "N"},
            {"name": "含税金额", "dbfield": "TAXED", "dataType": "N", "exp": "[金额]*1.13"}
        ]
    })
}

fn shops() -> Value {
    json!({
        "properties": {"dbTableName": "SHOPS", "datasource": "defdw"},
        "dimensions": [
            {"name": "ID", "dbfield": "ID", "dataType": "C"},
            {"name": "店名", "dbfield": "NAME", "dataType": "C"}
        ]
    })
}

fn passed(name: &str) -> Value {
    json!({"name": name, "dbfield": name, "dataType": "C", "inputField": name})
}

fn from(name: &str, input: &str, node: &str) -> Value {
    json!({"name": name, "dbfield": name, "dataType": "C", "inputField": input, "inputNode": node})
}

/// 订单按门店汇总，再关联门店表：读表、列加工、汇总、关联、输出五个步骤。
fn flow(orders: &str, shops: &str) -> Value {
    let shop = json!({
        "name": "门店", "dbfield": "SHOP", "dataType": "C", "inputField": "门店",
        "dimensionPath": "$DATA:/dim/shops.tbl"
    });
    json!({
        "parameters": [{"name": "起始日", "dataType": "C", "defaultValue": "20260101"}],
        "dataFlow": {"nodes": {
            "n1": {
                "id": "n1", "type": "ModelTable", "alias": "订单", "moduleTablePath": orders,
                "fields": [passed("编号"), shop, passed("状态"), passed("金额")],
                "filter": {"enabled": true, "clauses": [
                    {"leftExp": "[状态]", "operator": "=", "rightValue": ["1", "2"]},
                    {"leftExp": "[编号]", "operator": "is not null", "rightValue": ""},
                    {"exp": "[门店].[店名] <> [起始日]"}
                ]}
            },
            // 公式写在改名之前：用的是当时的列名；`编号` 后来给了另一列
            "n2": {
                "id": "n2", "type": "Select", "alias": "列加工", "inputNodes": ["n1"],
                "steps": [
                    {"type": "Refactor", "fields": ["金额"], "refactor": {"rename": "原价"}},
                    {"type": "AddField", "fields": ["折后价"], "addField":
                        {"name": "折后价", "dbfield": "ZHJ", "exp": "[原价]*0.9"}},
                    {"type": "Refactor", "fields": ["原价"], "refactor": {"rename": "单价"}},
                    {"type": "Trim", "fields": ["门店"], "trim": {"trimPosition": "Both"}}
                ],
                "fields": [
                    passed("编号"), passed("门店"), from("单价", "金额", ""),
                    {"name": "折后价", "dbfield": "ZHJ", "dataType": "N", "exp": "[原价]*0.9"}
                ]
            },
            "n3": {
                "id": "n3", "type": "Agg", "alias": "汇总", "inputNodes": ["n2"],
                "groupFields": ["门店"],
                "fields": [
                    passed("门店"),
                    {"name": "总额", "dbfield": "ZE", "inputField": "折后价", "aggType": "sum"}
                ]
            },
            "n4": {
                "id": "n4", "type": "ModelTable", "alias": "门店表", "moduleTablePath": shops,
                "fields": [passed("ID"), passed("店名")]
            },
            "n5": {
                "id": "n5", "type": "Join", "alias": "关联", "inputNodes": ["n3", "n4"],
                "joinConditions": [{
                    "leftTable": "汇总", "rightTable": "门店表", "joinType": "LeftJoin",
                    "clauses": [{"leftExp": "[汇总].[门店]", "operator": "=", "rightExp": "[门店表].[ID]"}]
                }],
                "fields": [
                    from("门店", "门店", "汇总"), from("总额", "总额", "汇总"),
                    from("店名", "店名", "门店表")
                ]
            },
            "n6": {
                "id": "n6", "type": "Output", "alias": "模型输出", "inputNodes": ["n5"],
                "fields": [passed("门店"), passed("总额"), passed("店名")]
            },
            "n7": {
                "id": "n7", "type": "Distinct", "alias": "没用到", "inputNodes": ["n4"],
                "distinctFields": ["ID"], "distinctSorts": [{"exp": "店名", "type": "desc"}],
                "fields": [passed("ID")]
            }
        }},
        "dimensions": [
            {"name": "门店", "dbfield": "SHOP", "dataType": "C"},
            {"name": "店名", "dbfield": "SHOP_NAME", "dataType": "C"}
        ],
        "measures": [{"name": "总额", "dbfield": "TOTAL", "dataType": "N"}]
    })
}

fn report() -> Value {
    let mut report = flow("orders.tbl", "dim/shops.tbl");
    report["properties"] = json!({"dbTableName": "REPORT", "datasource": "defdw"});
    report
}

/// 目的：步骤、它们的次序与输入、各自的设置都在图里；结果用不到的步骤有标记。
#[test]
fn dataflow_steps_say_what_they_do() {
    let project = Project::new("steps");
    project.write(REPORT, report());
    let graph = project.scan();

    let step = |key: &str| format!("step:{REPORT}|{key}");
    let order = |key: &str| graph.meta(&step(key))["order"].as_u64().expect("order");
    assert_eq!(graph.node(&step("n5")).name, "关联");
    assert_eq!(graph.node(&step("n5")).node_type, NodeType::Step);
    assert_eq!(
        graph.meta(&step("n5"))["joins"],
        json!([{"type": "LeftJoin", "left": "汇总", "right": "门店表"}])
    );
    assert_eq!(graph.meta(&step("n3"))["group_by"], json!(["门店"]));
    assert_eq!(
        graph.meta(&step("n7"))["keep_first_by"],
        json!(["店名 desc"])
    );
    assert_eq!(graph.meta(&step("n7"))["unused"], json!(true));
    assert_eq!(graph.meta(&step("n4")).get("unused"), None);
    assert!(order("n1") < order("n2"), "输入排在前面");
    assert!(order("n4") < order("n5"), "输入排在前面");
    // 公式另有节点，这里只留改名和清洗
    let changes = graph.meta(&step("n2"))["changes"]
        .as_array()
        .expect("changes");
    let kinds: Vec<&Value> = changes.iter().map(|change| &change["type"]).collect();
    assert_eq!(
        kinds,
        [&json!("Refactor"), &json!("Refactor"), &json!("Trim")]
    );
    assert_eq!(
        graph.targets(&step("n1"), EdgeType::DataflowInternal),
        pairs(&[("orders.tbl", &format!("model:{ORDERS}"))])
    );
    assert_eq!(
        graph.targets(&step("n5"), EdgeType::DataflowInternal),
        pairs(&[("", &step("n3")), ("", &step("n4"))])
    );
    let model = format!("model:{REPORT}");
    let steps = graph.targets(&model, EdgeType::Contains);
    let steps = steps.iter().filter(|(_, id)| id.starts_with("step:"));
    assert_eq!(steps.count(), 7);
}

/// 目的：过滤、关联、公式、汇总各是一个条件节点，名称跨步骤回溯到表列或算出它的公式。
#[test]
fn dataflow_expressions_reach_the_columns_they_use() {
    let project = Project::new("expressions");
    project.write(REPORT, report());
    let graph = project.scan();

    let cond = |local: &str| format!("cond:{REPORT}|{local}");
    let filter = cond("n1#filter#0");
    assert_eq!(
        graph.meta(&filter)["raw_expr"],
        "([状态] in ('1', '2')) AND ([编号] is not null) AND ([门店].[店名] <> [起始日])"
    );
    assert_eq!(
        graph.meta(&filter)["normalized_expr"],
        "([orders].[状态] in ('1', '2')) AND ([orders].[编号] is not null) AND \
         ([orders].[门店].[店名] <> [起始日])"
    );
    // 一条归属边，其余是引用：门店的店名经维表取得，两列都算
    assert_eq!(
        graph.targets(&filter, EdgeType::DependsOn),
        pairs(&[
            ("dataFlow.nodes.n1.filter", &format!("step:{REPORT}|n1")),
            ("状态", &format!("field:{ORDERS}|STATE")),
            ("编号", &format!("field:{ORDERS}|ID")),
            ("起始日", &format!("param:{REPORT}|起始日")),
            ("门店.店名", &format!("field:{SHOPS}|NAME")),
            ("门店.店名", &format!("field:{ORDERS}|SHOP")),
        ])
    );
    let discounted = cond("n2#column.ZHJ#0");
    assert_eq!(graph.meta(&discounted)["condition_type"], "ComputedColumn");
    assert_eq!(
        graph.targets(&discounted, EdgeType::DependsOn)[1..],
        pairs(&[("原价", &format!("field:{ORDERS}|AMOUNT"))]),
        "公式里的列名是写公式时的名称"
    );
    let total = cond("n3#column.ZE#0");
    assert_eq!(graph.meta(&total)["raw_expr"], "sum([折后价])");
    assert_eq!(
        graph.targets(&total, EdgeType::DependsOn)[1..],
        pairs(&[("折后价", &discounted)])
    );
    let join = cond("n5#join#0");
    assert_eq!(graph.meta(&join)["join_type"], "LeftJoin");
    assert_eq!(
        graph.targets(&join, EdgeType::DependsOn)[1..],
        pairs(&[
            ("汇总.门店", &format!("field:{ORDERS}|SHOP")),
            ("门店表.ID", &format!("field:{SHOPS}|ID")),
        ])
    );
    assert_eq!(graph.unresolved, Vec::<String>::new());
}

/// 目的：输出列跳过中间步骤，直接连到来源表的列或算出它的公式。
#[test]
fn output_columns_lead_to_their_source() {
    let project = Project::new("columns");
    project.write(REPORT, report());
    let graph = project.scan();

    let origins = |column: &str| {
        let field = format!("field:{REPORT}|{column}");
        graph.targets(&field, EdgeType::DerivesFrom)
    };
    assert_eq!(
        origins("SHOP"),
        pairs(&[("订单.门店", &format!("field:{ORDERS}|SHOP"))])
    );
    assert_eq!(
        origins("SHOP_NAME"),
        pairs(&[("门店表.店名", &format!("field:{SHOPS}|NAME"))])
    );
    assert_eq!(
        origins("TOTAL"),
        pairs(&[("汇总.总额", &format!("cond:{REPORT}|n3#column.ZE#0"))])
    );
}

/// 目的：并集的列来自每个分支；分支没有这一列时不算来源。
#[test]
fn a_union_column_has_one_source_per_branch() {
    let project = Project::new("union");
    project.write(
        REPORT,
        json!({
            "properties": {"dbTableName": "", "datasource": "defdw"},
            "dataFlow": {"nodes": {
                "a": {"type": "ModelTable", "alias": "订单", "moduleTablePath": "orders.tbl",
                      "fields": [passed("编号"), passed("状态")]},
                "b": {"type": "ModelTable", "alias": "门店", "moduleTablePath": "dim/shops.tbl",
                      "fields": [passed("ID")]},
                "u": {"type": "Union", "alias": "并集", "inputNodes": ["a", "b"],
                      "unionMapArray": [{"values": ["编号", "ID"]}, {"values": ["状态", null]}],
                      "fields": [from("键", "编号", "订单"), from("状态", "状态", "订单")]},
                "o": {"type": "Output", "alias": "模型输出", "inputNodes": ["u"],
                      "fields": [passed("键"), passed("状态")]}
            }},
            "dimensions": [
                {"name": "键", "dbfield": "K"}, {"name": "状态", "dbfield": "S"}
            ]
        }),
    );
    let graph = project.scan();
    assert_eq!(
        graph.targets(&format!("field:{REPORT}|K"), EdgeType::DerivesFrom),
        pairs(&[
            ("订单.编号", &format!("field:{ORDERS}|ID")),
            ("门店.ID", &format!("field:{SHOPS}|ID")),
        ])
    );
    assert_eq!(
        graph.targets(&format!("field:{REPORT}|S"), EdgeType::DerivesFrom),
        pairs(&[("订单.状态", &format!("field:{ORDERS}|STATE"))])
    );
}

/// 目的：`inputField` 写成最后的列名时，公式和原名从加工步骤里取；
/// 输入里真有这一列时以列清单为准，不看早已作废的步骤。
#[test]
fn columns_that_name_themselves_as_input_follow_the_steps() {
    let project = Project::new("self_input");
    let named =
        |name: &str, dbfield: &str| json!({"name": name, "dbfield": dbfield, "inputField": name});
    let mut doubled = named("金额", "AMOUNT");
    doubled["exp"] = json!("[金额] * 2");
    let added =
        |name: &str, exp: &str| json!({"type": "AddField", "addField": {"name": name, "exp": exp}});
    let columns = [
        doubled,
        named("来源", "ORIGIN"),
        named("订单状态", "STATE"),
        named("含税金额", "TAXED"),
    ];
    project.write(
        REPORT,
        json!({
            "properties": {"dbTableName": "", "datasource": "defdw"},
            "dataFlow": {"nodes": {
                "a": {"type": "ModelTable", "alias": "订单", "moduleTablePath": "orders.tbl",
                      "fields": [passed("金额"), passed("状态"), passed("含税金额")]},
                "s": {"type": "Select", "alias": "加工", "inputNodes": ["a"],
                      "steps": [added("来源", "'A'"), added("含税金额", "0"),
                                {"type": "Refactor", "fields": ["状态"],
                                 "refactor": {"rename": "订单状态"}}],
                      "fields": columns},
                "o": {"type": "Output", "alias": "模型输出", "inputNodes": ["s"]}
            }},
            "dimensions": columns.map(|column| {
                json!({"name": column["name"], "dbfield": column["dbfield"]})
            })
        }),
    );
    let graph = project.scan();
    let double = format!("cond:{REPORT}|s#column.AMOUNT#0");
    let constant = format!("cond:{REPORT}|s#column.ORIGIN#0");
    let from = |column: &str| {
        let origins = graph.targets(&format!("field:{REPORT}|{column}"), EdgeType::DerivesFrom);
        let targets = origins.into_iter().map(|(_, target)| target);
        targets.collect::<Vec<_>>()
    };
    assert_eq!(from("AMOUNT"), [double.clone()]);
    assert_eq!(from("ORIGIN"), [constant.clone()]);
    assert_eq!(graph.meta(&constant)["raw_expr"], "'A'");
    assert_eq!(from("STATE"), [format!("field:{ORDERS}|STATE")]);
    assert_eq!(from("TAXED"), [format!("field:{ORDERS}|TAXED")]);
    assert_eq!(
        graph.targets(&double, EdgeType::DependsOn)[1..],
        pairs(&[("金额", &format!("field:{ORDERS}|AMOUNT"))])
    );
    assert_eq!(graph.unresolved, Vec::<String>::new());
}

/// 目的：行转列、列转行得到的列连到它们取值的列；没有列清单的步骤原样输出它的输入。
#[test]
fn turned_columns_name_the_columns_they_take() {
    let project = Project::new("turned");
    project.write(
        REPORT,
        json!({
            "properties": {"dbTableName": "", "datasource": "defdw"},
            "dataFlow": {"nodes": {
                "a": {"type": "ModelTable", "alias": "订单", "moduleTablePath": "orders.tbl",
                      "dimensions": [{"name": "状态", "dbfield": "STATE"}],
                      "measures": [{"name": "金额", "dbfield": "AMOUNT"},
                                   {"name": "含税金额", "dbfield": "TAXED"}]},
                "p": {"type": "RowToCol", "alias": "行转列", "inputNodes": ["a"],
                      "rowToColInfo": {"caseFields": ["状态"], "valueFields": ["金额"],
                                       "retainFields": ["含税金额"],
                                       "transformArray": [["1", "金额", "有效金额"]]},
                      "fields": [passed("含税金额"), {"name": "有效金额", "dbfield": "VALID"}]},
                "c": {"type": "ColToRow", "alias": "列转行", "inputNodes": ["p"],
                      "colToRowInfo": {"headers": ["种类", "数值"], "valuesArray": [
                          ["税", {"name": "含税金额"}], ["效", {"name": "有效金额"}]]},
                      "fields": [{"name": "种类", "dbfield": "KIND"},
                                 {"name": "数值", "dbfield": "VAL"}]},
                "o": {"type": "Output", "alias": "模型输出", "inputNodes": ["c"]}
            }},
            "dimensions": [
                {"name": "种类", "dbfield": "KIND"}, {"name": "数值", "dbfield": "VAL"}
            ]
        }),
    );
    let graph = project.scan();
    let cond = |local: &str| format!("cond:{REPORT}|{local}");
    let (kind, value, valid) = (
        cond("c#column.KIND#0"),
        cond("c#column.VAL#0"),
        cond("p#column.VALID#0"),
    );
    assert_eq!(
        graph.targets(&format!("field:{REPORT}|VAL"), EdgeType::DerivesFrom),
        pairs(&[("列转行.数值", &value)])
    );
    assert_eq!(graph.meta(&kind)["raw_expr"], "'税', '效'");
    assert_eq!(
        graph.targets(&value, EdgeType::DependsOn)[1..],
        pairs(&[
            ("含税金额", &format!("field:{ORDERS}|TAXED")),
            ("有效金额", &valid),
        ])
    );
    assert_eq!(
        graph.meta(&valid)["raw_expr"],
        "CASE WHEN [状态] = '1' THEN [金额] END"
    );
    assert_eq!(
        graph.targets(&valid, EdgeType::DependsOn)[1..],
        pairs(&[
            ("状态", &format!("field:{ORDERS}|STATE")),
            ("金额", &format!("field:{ORDERS}|AMOUNT")),
        ])
    );
    assert_eq!(graph.unresolved, Vec::<String>::new());
}

/// 目的：表自己的公式、过滤、默认值、装载设置和维表都在图里；删除的检查规则不算。
#[test]
fn a_table_keeps_its_own_logic() {
    let project = Project::new("table");
    let graph = project.scan();

    let cond = |local: &str| format!("cond:{ORDERS}|$table#{local}#0");
    let model = format!("model:{ORDERS}");
    let amount = format!("field:{ORDERS}|AMOUNT");
    assert_eq!(
        graph.targets(&cond("column.TAXED"), EdgeType::DependsOn),
        pairs(&[("measures[1].exp", &model), ("金额", &amount)])
    );
    assert_eq!(
        graph.targets(&format!("field:{ORDERS}|TAXED"), EdgeType::DerivesFrom),
        pairs(&[("含税金额", &cond("column.TAXED"))])
    );
    assert_eq!(graph.targets(&amount, EdgeType::DerivesFrom), pairs(&[]));
    assert_eq!(
        graph.targets(&cond("dataFilter"), EdgeType::DependsOn),
        pairs(&[
            ("properties.dataFilter", &model),
            ("删除", &format!("field:{ORDERS}|DELETED")),
        ])
    );
    assert_eq!(
        graph.targets(&cond("default.CREATOR"), EdgeType::DependsOn),
        pairs(&[
            ("$user.id", "user:user.id"),
            ("dimensions[4].defaultValueExp", &model),
        ])
    );
    assert_eq!(
        graph.targets(&format!("field:{ORDERS}|SHOP"), EdgeType::DimensionTable),
        pairs(&[("dim/shops.tbl", &format!("model:{SHOPS}"))])
    );
    assert_eq!(
        graph.meta(&model)["settings"],
        json!({
            "primaryKeys": ["ID"],
            "extractMethod": "Merge",
            "auditRules": [{"id": "a", "type": "nonempty", "field": "ID"}]
        })
    );
}

fn page() -> Value {
    json!({
        "params": [{"id": "param1", "name": "日期"}],
        "sources": [
            {"id": "model1", "modelType": "dataflow",
             "params": [{"name": "起始日", "value": "${TOSTR(param1,'yyyymmdd')}"},
                        {"name": "没有的参数", "value": "=input1"}],
             "content": flow("$DATA:/orders.tbl", "$DATA:/dim/shops.tbl")},
            {"id": "model2", "modelType": "dwtable", "path": "$DATA:/orders.tbl",
             "customFields": [
                {"name": "半价", "dbfield": "CALC_1", "exp": "model2.AMOUNT/2 + [没有的列]"}]}
        ],
        "canvas": {"id": "canvas1", "type": "canvas", "components": [
            {"id": "input1", "type": "input"},
            {"id": "text1", "type": "text", "value": "=model2.CALC_1"}
        ]}
    })
}

/// 目的：写在页面里的数据流与表文件里的同等对待；页面传给它的参数、数据源的自定义字段
/// 都连到各自用到的对象。
#[test]
fn page_dataflows_and_source_values_are_connected() {
    let project = Project::new("page");
    project.write(PAGE, page());
    let graph = project.scan();

    let total = graph.targets(&format!("field:{PAGE}|model1.TOTAL"), EdgeType::DerivesFrom);
    assert_eq!(
        total,
        pairs(&[("汇总.总额", &format!("cond:{PAGE}|model1.n3#column.ZE#0"))])
    );
    assert_eq!(
        graph.meta(&format!("cond:{PAGE}|model1.n1#filter#0"))["json_path"],
        "sources[0].content.dataFlow.nodes.n1.filter"
    );
    let passed = format!("cond:{PAGE}|model1#params.起始日#0");
    assert_eq!(
        graph.targets(&passed, EdgeType::PassesParam),
        pairs(&[(
            "${TOSTR(param1,'yyyymmdd')}",
            &format!("param:{PAGE}|model1.起始日")
        )])
    );
    assert_eq!(
        graph.targets(&passed, EdgeType::DependsOn),
        pairs(&[
            ("param1", &format!("param:{PAGE}|日期")),
            (
                "sources[0].params[0].value",
                &format!("model:{PAGE}|model1")
            ),
        ])
    );
    let custom = format!("cond:{PAGE}|model2#customFields.CALC_1#0");
    assert_eq!(
        graph.targets(
            &format!("field:{PAGE}|model2.CALC_1"),
            EdgeType::DerivesFrom
        ),
        pairs(&[("CALC_1", &custom)])
    );
    let used = graph.targets(&custom, EdgeType::DependsOn);
    assert!(used.contains(&(
        "model2.AMOUNT".to_string(),
        format!("field:{PAGE}|model2.AMOUNT")
    )));
    assert_eq!(
        graph.unresolved,
        [
            format!("{PAGE} has no parameter 没有的参数"),
            format!("model2 has no column 没有的列 (columns are defined in {ORDERS})"),
        ]
    );
}

/// 目的：断掉的列、不认识的名称、没有的表各报一次，不造节点，也不影响其余内容。
#[test]
fn broken_logic_is_reported_not_guessed() {
    let project = Project::new("broken");
    let mut report = report();
    let nodes = &mut report["dataFlow"]["nodes"];
    nodes["n4"]["moduleTablePath"] = json!("dim/gone.tbl");
    nodes["n2"]["fields"][3]["exp"] = json!("[原价]*[不存在]");
    nodes["n2"]["steps"][1]["addField"]["exp"] = json!("[原价]*[不存在]");
    nodes["n1"]["fields"]
        .as_array_mut()
        .expect("fields")
        .push(passed("旧列"));
    nodes["n1"]["filter"]["clauses"] = json!([{"exp": "[旧列]=1"}]);
    project.write(REPORT, report);
    let graph = project.scan();

    assert_eq!(
        graph.unresolved,
        [
            format!("{ORDERS} has no column 旧列: [旧列]=1"),
            "source table does not exist: data/tables/dim/gone.tbl".to_string(),
            "unknown name 不存在: [原价]*[不存在]".to_string(),
        ]
    );
    assert_eq!(
        graph.targets(&format!("field:{REPORT}|SHOP_NAME"), EdgeType::DerivesFrom),
        pairs(&[])
    );
    assert_eq!(
        graph.targets(&format!("field:{REPORT}|SHOP"), EdgeType::DerivesFrom),
        pairs(&[("订单.门店", &format!("field:{ORDERS}|SHOP"))])
    );
    let gone = graph.nodes.iter().any(|node| node.id.contains("gone.tbl"));
    assert!(!gone);
}

/// 目的：来源表或维表改了列，没有改动的数据流和页面也跟着更新，结果与从零扫描一致。
#[test]
fn changing_a_source_table_updates_the_dataflows_that_use_it() {
    let project = Project::new("refresh");
    project.write(REPORT, report());
    project.write(PAGE, page());
    project.scan();

    let mut shops = shops();
    shops["dimensions"][1]["dbfield"] = json!("SHOP_NAME");
    project.write(SHOPS, shops);
    let graph = project.scan();
    assert_eq!(
        graph.targets(&format!("field:{REPORT}|SHOP_NAME"), EdgeType::DerivesFrom),
        pairs(&[("门店表.店名", &format!("field:{SHOPS}|SHOP_NAME"))])
    );
    assert_eq!(graph.content(), project.scan_into("full.grafeo").content());
}

/// 目的：删掉、再放回任何一个文件，更新出来的图都和从零构建的完全一样。
///
/// 期望值不是写下来的结果，而是「更新与重建必须相同」这条规则，因此不会随扫描器的理解一起出错。
#[test]
fn updating_equals_rebuilding_whichever_file_goes_or_returns() {
    let project = Project::new("update");
    let files = [
        (ORDERS, orders()),
        (SHOPS, shops()),
        (REPORT, report()),
        (PAGE, page()),
    ];
    for (path, content) in &files {
        project.write(path, content.clone());
    }
    let complete = project.scan().content();
    for (index, (path, content)) in files.iter().enumerate() {
        std::fs::remove_file(project.root.join("project").join(path)).expect("remove file");
        let updated = project.scan();
        let rebuilt = project.scan_into(&format!("full-{index}.grafeo"));
        assert_eq!(updated.content(), rebuilt.content(), "删除 {path} 之后");
        assert_eq!(updated.unresolved, rebuilt.unresolved, "删除 {path} 之后");
        assert_ne!(updated.content(), complete, "删除 {path} 应当改变图");

        project.write(path, content.clone());
        assert_eq!(project.scan().content(), complete, "放回 {path} 之后");
    }
}

/// 目的：字段清单分成维度和度量时，表达式的位置必须指回各自数组，序号独立。
#[test]
fn computed_columns_preserve_their_definition_locations() {
    let project = Project::new("split-field-lists");
    project.write(
        REPORT,
        json!({
            "dataFlow":{"nodes":{"n":{
                "type":"Select","alias":"计算",
                "dimensions":[{"name":"dim","dbfield":"D","exp":"1"}],
                "measures":[{"name":"metric","dbfield":"M","exp":"2"}]
            }}},
            "dimensions":[{"name":"dim","dbfield":"D"}],
            "measures":[{"name":"metric","dbfield":"M"}]
        }),
    );
    let graph = project.scan();
    for (key, list) in [("D", "dimensions"), ("M", "measures")] {
        let id = format!("cond:{REPORT}|n#column.{key}#0");
        assert_eq!(
            graph.meta(&id)["json_path"],
            format!("dataFlow.nodes.n.{list}[0]")
        );
    }
}

/// 目的：公式按输入找列时，两个输入同名必须报告，显式指定的别名仍然有效。
#[test]
fn a_formula_never_takes_the_first_matching_join_input() {
    let project = Project::new("join-expression");
    for order in [["a", "b"], ["b", "a"]] {
        project.write(REPORT, json!({
            "dataFlow":{"nodes":{
                "a":{"type":"ModelTable","alias":"A","moduleTablePath":"orders.tbl","fields":[from("id","编号","A")]},
                "b":{"type":"ModelTable","alias":"B","moduleTablePath":"dim/shops.tbl","fields":[passed("ID")]},
                "j":{"type":"Join","alias":"joined","inputNodes":order,"fields":[
                    {"name":"unqualified","dbfield":"U","exp":"[id]+1"},
                    {"name":"qualified","dbfield":"Q","exp":"[B].[ID]+1"}
                ]}
            }},
            "dimensions":[{"name":"unqualified","dbfield":"U"},{"name":"qualified","dbfield":"Q"}]
        }));
        let graph = project.scan();
        let fields = |key| {
            graph
                .targets(
                    &format!("cond:{REPORT}|j#column.{key}#0"),
                    EdgeType::DependsOn,
                )
                .into_iter()
                .map(|(_, id)| id)
                .filter(|id| id.starts_with("field:"))
                .collect::<Vec<_>>()
        };
        assert_eq!(fields("Q"), [format!("field:{SHOPS}|ID")]);
        assert!(fields("U").is_empty());
        assert!(
            graph
                .unresolved
                .iter()
                .any(|detail| detail.contains("multiple inputs") && detail.contains("id")),
            "{:?}",
            graph.unresolved
        );
    }
}

/// 目的：显示名大小写不同且物理列不同，精确引用可以定位，第三种拼法不能随机取一列。
#[test]
fn case_folded_column_lookup_requires_a_unique_display_name() {
    use metadata_checker::ui_sources::{ModelFields, ModelTarget, TableIdentity};
    let target = ModelTarget::table(ORDERS, TableIdentity::File).expect("table");
    let fields = ModelFields::new(
        target,
        json!({"dimensions":[
            {"name":"Code","dbfield":"A"},{"name":"CODE","dbfield":"B"},{"name":"Name","dbfield":"C"}
        ]}),
    );
    assert_eq!(fields.column_named("Code"), Some("A"));
    assert_eq!(fields.column_named("CODE"), Some("B"));
    assert_eq!(fields.column_named("code"), None);
    assert_eq!(fields.column_named("name"), Some("C"));
}
