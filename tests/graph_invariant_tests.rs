//! 每次构建都检查的规则（`graph_invariants`）：合规的图放行，每条规则被违反时都报错并点名。

use metadata_checker::graph::{Edge, EdgeType, Node, NodeType};
use metadata_checker::graph_invariants::{StrictFileGraph, check_ledgers, check_stored};
use metadata_checker::graph_store::{GraphReadStore, GraphWriteStore};
use metadata_checker::ownership::{
    ContributionKind, EdgeContribution, EntityContribution, FileContributionLedger,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;

const PAGE: &str = "app/a.spg";
const OTHER: &str = "app/b.spg";
const TABLE: &str = "data/t.tbl";

fn node(id: &str, node_type: NodeType, meta: Option<Value>) -> Node {
    Node {
        id: id.to_string(),
        node_type,
        path: PAGE.to_string(),
        name: id.to_string(),
        meta,
        origin_file: None,
    }
}

fn edge(from: &str, to: &str, edge_type: EdgeType) -> Edge {
    Edge {
        from: from.to_string(),
        to: to.to_string(),
        edge_type,
        field_path: None,
        meta: None,
        origin_file: None,
    }
}

/// 一个文件：它定义的对象、它提到的别处的对象、它陈述的关系。
fn file(
    path: &str,
    defines: &[(&str, NodeType)],
    names: &[(&str, NodeType)],
    links: &[(&str, &str, EdgeType)],
) -> (String, FileContributionLedger) {
    let mut ledger = FileContributionLedger::new(path, "r1");
    let kinds = [
        (defines, ContributionKind::Definition),
        (names, ContributionKind::Reference),
    ];
    for (entities, kind) in kinds {
        for (id, node_type) in entities {
            ledger.entities.push(EntityContribution {
                origin_file: path.to_string(),
                node: node(id, node_type.clone(), None),
                kind: kind.clone(),
            });
        }
    }
    for (from, to, edge_type) in links {
        ledger.edges.push(EdgeContribution {
            origin_file: path.to_string(),
            edge: edge(from, to, edge_type.clone()),
        });
    }
    (path.to_string(), ledger)
}

fn table() -> (String, FileContributionLedger) {
    file(
        TABLE,
        &[
            ("model:data/t.tbl", NodeType::Model),
            ("field:data/t.tbl|A", NodeType::Field),
        ],
        &[("model:db:main/T", NodeType::Model)],
        &[
            ("model:data/t.tbl", "field:data/t.tbl|A", EdgeType::Contains),
            ("model:data/t.tbl", "model:db:main/T", EdgeType::OutputsTo),
        ],
    )
}

fn problem_of(files: Vec<(String, FileContributionLedger)>) -> String {
    let ledgers: BTreeMap<_, _> = files.into_iter().collect();
    let problem = check_ledgers(&ledgers, &[]).expect_err("应当报错");
    problem.to_string()
}

/// 目的：合规的图放行，包括本来就没有文件定义的对象：数据库里的表、当前用户、
/// 传给页面但页面没有声明的参数、「所有列」。
#[test]
fn a_consistent_graph_passes() {
    let page = file(
        PAGE,
        &[
            ("page:app/a.spg", NodeType::Page),
            ("comp:app/a.spg|panel1", NodeType::Component),
            ("comp:app/a.spg|text1", NodeType::Component),
        ],
        &[
            ("field:data/t.tbl|A", NodeType::Field),
            ("field:data/t.tbl|*", NodeType::Field),
            ("model:data/t.tbl", NodeType::Model),
            ("user:user.id", NodeType::Field),
            ("param:app/b.spg|unknown", NodeType::Field),
        ],
        &[
            (
                "page:app/a.spg",
                "comp:app/a.spg|panel1",
                EdgeType::Contains,
            ),
            ("page:app/a.spg", "comp:app/a.spg|text1", EdgeType::Contains),
            (
                "comp:app/a.spg|panel1",
                "comp:app/a.spg|text1",
                EdgeType::Contains,
            ),
            (
                "comp:app/a.spg|text1",
                "field:data/t.tbl|A",
                EdgeType::Reads,
            ),
            ("comp:app/a.spg|text1", "user:user.id", EdgeType::DependsOn),
            ("model:data/t.tbl", "field:data/t.tbl|*", EdgeType::Contains),
        ],
    );
    let other = file(OTHER, &[("page:app/b.spg", NodeType::Page)], &[], &[]);
    let ledgers: BTreeMap<_, _> = [table(), page, other].into_iter().collect();
    check_ledgers(&ledgers, &[]).expect("合规");
    check_ledgers(&BTreeMap::new(), &[]).expect("空项目");
}

/// 目的：整图的每条规则被违反时都报错，并点出规则和对象。
#[test]
fn every_rule_reports_what_breaks_it() {
    let page = ("page:app/a.spg", NodeType::Page);
    let one = ("comp:app/a.spg|c1", NodeType::Component);
    let two = ("comp:app/a.spg|c2", NodeType::Component);
    let cases = [
        // 列在表里已不存在，引用它的页面却没有更新
        (
            file(
                PAGE,
                &[page.clone()],
                &[("field:data/t.tbl|GONE", NodeType::Field)],
                &[],
            ),
            "no file defines the object (1): field:data/t.tbl|GONE, named by app/a.spg",
        ),
        (
            file(
                PAGE,
                &[page.clone(), ("comp:app/b.spg|c1", NodeType::Component)],
                &[],
                &[],
            ),
            "a file defines an object of another file (1): app/a.spg defines comp:app/b.spg|c1",
        ),
        (
            file(
                PAGE,
                &[page.clone()],
                &[],
                &[(page.0, "comp:app/a.spg|c9", EdgeType::Contains)],
            ),
            "one end of a link does not exist (1): Contains from page:app/a.spg to comp:app/a.spg|c9",
        ),
        // 页面重复陈述表文件已经说过的事
        (
            file(
                PAGE,
                &[page.clone()],
                &[
                    ("model:data/t.tbl", NodeType::Model),
                    ("field:data/t.tbl|A", NodeType::Field),
                ],
                &[("model:data/t.tbl", "field:data/t.tbl|A", EdgeType::Contains)],
            ),
            "a file states a fact about other files only (1): app/a.spg: Contains",
        ),
        (
            file(PAGE, &[page.clone(), one.clone()], &[], &[]),
            "an object is in no container (1): comp:app/a.spg|c1",
        ),
        (
            file(
                PAGE,
                &[
                    page.clone(),
                    one.clone(),
                    two.clone(),
                    ("comp:app/a.spg|c3", NodeType::Component),
                ],
                &[],
                &[
                    (page.0, one.0, EdgeType::Contains),
                    (page.0, two.0, EdgeType::Contains),
                    (page.0, "comp:app/a.spg|c3", EdgeType::Contains),
                    (one.0, "comp:app/a.spg|c3", EdgeType::Contains),
                    (two.0, "comp:app/a.spg|c3", EdgeType::Contains),
                ],
            ),
            "an object is in two containers (1): comp:app/a.spg|c3",
        ),
        (
            file(
                PAGE,
                &[page.clone(), one.clone(), two.clone()],
                &[],
                &[
                    (page.0, one.0, EdgeType::Contains),
                    (page.0, two.0, EdgeType::Contains),
                    (one.0, two.0, EdgeType::Contains),
                    (two.0, one.0, EdgeType::Contains),
                ],
            ),
            "an object contains itself (2): comp:app/a.spg|c1; comp:app/a.spg|c2",
        ),
    ];
    for (broken, expected) in cases {
        let problem = problem_of(vec![table(), broken]);
        assert!(problem.contains(expected), "应含「{expected}」：{problem}");
    }
}

/// 目的：文件在项目里但读不出来时，提到它的页面照常入图；别的文件不受这条放行影响。
#[test]
fn a_file_that_cannot_be_read_does_not_stop_the_build() {
    let names = [("model:data/t.tbl", NodeType::Model)];
    let ledgers = BTreeMap::from([file(PAGE, &[], &names, &[])]);
    check_ledgers(&ledgers, &[TABLE]).expect("表文件读不出来");
    check_ledgers(&ledgers, &["data/other.tbl"]).expect_err("读不出来的是另一个文件");
}

/// 目的：违反很多时给出总数，只列前几处。
#[test]
fn many_violations_are_counted_not_listed() {
    let ids: Vec<String> = (0..25).map(|at| format!("comp:app/a.spg|c{at}")).collect();
    let loose: Vec<(&str, NodeType)> = ids
        .iter()
        .map(|id| (id.as_str(), NodeType::Component))
        .collect();
    let problem = problem_of(vec![file(PAGE, &loose, &[], &[])]);
    assert!(problem.contains("(25)"), "{problem}");
    assert_eq!(problem.matches("comp:").count(), 10);
}

/// 目的：写入时缺一端的边报错，而不是像普通存储那样丢掉。
#[test]
fn a_link_with_a_missing_end_is_an_error() {
    let mut graph = StrictFileGraph::new(PAGE);
    graph
        .upsert_node(node("comp:app/a.spg|c1", NodeType::Component, None))
        .expect("node");
    for (from, to) in [
        ("comp:app/a.spg|c1", "comp:app/a.spg|x"),
        ("comp:app/a.spg|x", "comp:app/a.spg|c1"),
    ] {
        let problem = graph
            .add_edge(edge(from, to, EdgeType::DependsOn))
            .expect_err("缺一端");
        assert_eq!(problem.code(), "GRAPH_INVARIANT_VIOLATION");
        let text = problem.to_string();
        assert!(text.contains("comp:app/a.spg|x does not exist"), "{text}");
    }
}

/// 目的：同一 id 的第二份定义可以补充，不能改掉或漏掉已有内容；没有 `meta` 的写入只是引用。
#[test]
fn a_second_definition_must_agree_with_the_first() {
    let id = "comp:app/a.spg|c1";
    let write = |later: Node| {
        let mut graph = StrictFileGraph::new(PAGE);
        graph
            .upsert_node(node(
                id,
                NodeType::Component,
                Some(json!({"json_path": "x"})),
            ))
            .expect("first");
        graph.upsert_node(later).map(|()| graph.into_graph())
    };
    let component = |meta| node(id, NodeType::Component, meta);
    let graph = write(component(None)).expect("引用");
    let kept = graph.get_node(id).expect("read").expect("node").meta;
    assert_eq!(kept, Some(json!({"json_path": "x"})));
    write(component(Some(json!({"json_path": "x", "order": 1})))).expect("补充");

    let renamed = Node {
        name: "another".to_string(),
        ..component(Some(json!({"json_path": "x"})))
    };
    for conflicting in [
        component(Some(json!({"json_path": "y"}))),
        component(Some(json!({"order": 1}))),
        renamed,
        node(id, NodeType::Action, None),
    ] {
        let problem = write(conflicting).expect_err("两份不同的定义").to_string();
        assert!(problem.contains(id), "{problem}");
    }
}

/// 目的：写入图库后数量对不上时报错。
#[test]
fn a_store_that_loses_something_is_caught() {
    check_stored((3, 2), (3, 2)).expect("一致");
    let problem = check_stored((3, 2), (3, 1)).expect_err("少一条边");
    assert!(
        problem
            .to_string()
            .contains("3 objects and 2 links, but the graph holds 3 and 1"),
        "{problem}"
    );
}
