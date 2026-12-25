//! 「从已知一端查起」的改写：哪些写法会改、哪些不改，以及改写前后答案一致。
//!
//! 一致性用两把尺子量：引擎执行原查询的结果，和这里逐条枚举走法算出的结果。后者不经过
//! 引擎，两种写法就算在引擎里错得一样也能发现。
#![cfg(feature = "grafeo-store")]

use grafeo::{GrafeoDB, NodeId, QueryResult, Value};
use metadata_checker::gql_known_end::{execute, start_at_known_end};

#[test]
fn a_path_whose_known_node_is_last_is_written_from_that_node() {
    for (query, expected) in [
        (
            "MATCH (u:Node)-[r]->(m:Node) WHERE m.id = 'model:a.tbl' RETURN u.id, type(r)",
            "MATCH (m:Node)<-[r]-(u:Node) WHERE m.id = 'model:a.tbl' RETURN u.id, type(r)",
        ),
        (
            "MATCH (u)-[:Reads|DependsOn*1..3]->(m {id: 'a'}) RETURN DISTINCT u.id LIMIT 5",
            "MATCH (m {id: 'a'})<-[:Reads|DependsOn*1..3]-(u) RETURN DISTINCT u.id LIMIT 5",
        ),
        (
            "MATCH (p:Node)-[:Contains]->(:Node)<-[w:Writes]-(a)-[]-(m:Node)\n\
             WHERE p.node_type = 'Page' AND 'orders' = m.name RETURN count(DISTINCT p.id)",
            "MATCH (m:Node)-[]-(a)-[w:Writes]->(:Node)<-[:Contains]-(p:Node)\n\
             WHERE p.node_type = 'Page' AND 'orders' = m.name RETURN count(DISTINCT p.id)",
        ),
    ] {
        let turned = start_at_known_end(query).map(|turned| turned.text);
        assert_eq!(turned.as_deref(), Some(expected));
    }
}

#[test]
fn queries_that_gain_nothing_or_could_show_the_direction_are_left_alone() {
    let known = "WHERE m.id = 'a'";
    for query in [
        // 已经从已知一端写起，或两端都已知、都未知。
        "MATCH (m)-[r]->(u) WHERE m.id = 'a' RETURN u.id".to_string(),
        "MATCH (u)-[r]->(m) WHERE m.id = 'a' AND u.path = 'b' RETURN u.id".to_string(),
        "MATCH (u)-[r]->(m) RETURN u.id".to_string(),
        "MATCH (u)-[r]->(m) WHERE m.node_type = 'Model' RETURN u.id".to_string(),
        "MATCH (u)-[r]->(m) WHERE m.id = 'a' OR u.id = 'b' RETURN u.id".to_string(),
        // 结果里带着读取方向。
        format!("MATCH p = (u)-[r]->(m) {known} RETURN p"),
        format!("MATCH (u)-[r*1..2]->(m) {known} RETURN r"),
        format!("MATCH (u)-[r]->(m) {known} RETURN *"),
        format!("MATCH ANY SHORTEST (u)-[*1..3]->(m) {known} RETURN u.id"),
        // 结果取决于行的先后。
        format!("MATCH (u)-[r]->(m) {known} RETURN collect(u.id)"),
        format!("MATCH (u)-[r]->(m) {known} RETURN min(u.value)"),
        format!("MATCH (u)-[r]->(m) {known} WITH u LIMIT 1 RETURN count(u)"),
        // 另一端由别处决定，或者有第二个模式。
        format!("MATCH (u)-[r]->(m) {known} OPTIONAL MATCH (u)-->(x) RETURN x.id"),
        format!("MATCH (u)-[r]->(m), (u)-->(x) {known} RETURN x.id"),
        "MATCH (u) MATCH (u)-->(m) WHERE m.id = 'a' RETURN u.id".to_string(),
        "MATCH (u)-->(u) WHERE u.id = 'a' RETURN u.id".to_string(),
        // 求值的先后会决定报不报错。
        format!("MATCH (u)-[r]->(m) {known} AND u.name =~ '(' RETURN u.id"),
        // 需要转义的文本。
        r"MATCH (u)-[r]->(m {id: 'it\'s'}) RETURN u.id".to_string(),
        // 引擎自己会报错的查询。
        format!("MATCH (u)-[*1..]->(m) {known} RETURN u.id"),
        "MATCH (u)-[r]->(m WHERE".to_string(),
    ] {
        assert!(start_at_known_end(&query).is_none(), "{query}");
    }
}

struct Random(u64);

impl Random {
    fn below(&mut self, limit: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        ((self.0 >> 33) % limit as u64) as usize
    }
}

/// 一张小图：节点的 `id` 可以重复、`name` 可以缺，边可以平行、自环、成环。
struct Graph {
    ids: Vec<&'static str>,
    names: Vec<Option<&'static str>>,
    /// （起点，终点，类型）
    edges: Vec<(usize, usize, &'static str)>,
}

impl Graph {
    fn random(random: &mut Random) -> Self {
        let nodes = 1 + random.below(5);
        Self {
            ids: (0..nodes)
                .map(|_| ["a", "b", "c"][random.below(3)])
                .collect(),
            names: (0..nodes)
                .map(|_| [Some("x"), Some("y"), None][random.below(3)])
                .collect(),
            edges: (0..random.below(9))
                .map(|_| {
                    let types = ["Reads", "Writes"];
                    (
                        random.below(nodes),
                        random.below(nodes),
                        types[random.below(2)],
                    )
                })
                .collect(),
        }
    }

    fn database(&self) -> GrafeoDB {
        let db = GrafeoDB::new_in_memory();
        let session = db.session();
        let nodes: Vec<NodeId> = (0..self.ids.len())
            .map(|index| {
                let mut properties = vec![
                    ("id", Value::from(self.ids[index])),
                    ("key", Value::from(index.to_string().as_str())),
                ];
                properties.extend(self.names[index].map(|name| ("name", Value::from(name))));
                session
                    .create_node_with_props(&["Node"], properties)
                    .expect("node")
            })
            .collect();
        for (from, to, kind) in &self.edges {
            session
                .create_edge(nodes[*from], nodes[*to], kind)
                .expect("edge");
        }
        db
    }

    /// 从 `start` 出发走完 `steps` 的每条走法的终点；同一条边可以重复走（GQL 默认的 WALK）。
    fn ends(&self, start: usize, steps: &[Step], found: &mut Vec<usize>) {
        let Some((step, later)) = steps.split_first() else {
            found.push(start);
            return;
        };
        self.walk(start, step, 0, later, found);
    }

    fn walk(&self, at: usize, step: &Step, taken: usize, later: &[Step], found: &mut Vec<usize>) {
        if taken >= step.min {
            self.ends(at, later, found);
        }
        if taken == step.max {
            return;
        }
        for (from, to, kind) in &self.edges {
            if step.kind.is_some_and(|wanted| wanted != *kind) {
                continue;
            }
            let forward = (step.forward && *from == at).then_some(*to);
            // 不分方向的自环只算一次。
            let backward =
                (step.backward && *to == at && !(step.forward && from == to)).then_some(*from);
            for next in forward.into_iter().chain(backward) {
                self.walk(next, step, taken + 1, later, found);
            }
        }
    }
}

#[derive(Clone, Copy)]
struct Step {
    forward: bool,
    backward: bool,
    kind: Option<&'static str>,
    min: usize,
    max: usize,
}

impl Step {
    fn random(random: &mut Random) -> Self {
        let (forward, backward) = [(true, false), (false, true), (true, true)][random.below(3)];
        let (min, max) = [(1, 1), (1, 1), (1, 2), (1, 3), (2, 3), (0, 2)][random.below(6)];
        Self {
            forward,
            backward,
            kind: [None, Some("Reads"), Some("Writes")][random.below(3)],
            min,
            max,
        }
    }

    fn gql(&self) -> String {
        let kind = self.kind.map(|kind| format!(":{kind}")).unwrap_or_default();
        let hops = if (self.min, self.max) == (1, 1) {
            String::new()
        } else {
            format!("*{}..{}", self.min, self.max)
        };
        let (left, right) = match (self.forward, self.backward) {
            (true, false) => ("-", "->"),
            (false, true) => ("<-", "-"),
            _ => ("-", "-"),
        };
        format!("{left}[{kind}{hops}]{right}")
    }
}

fn rows(result: grafeo::Result<QueryResult>) -> Vec<String> {
    let result = result.expect("query runs");
    let mut rows: Vec<String> = result.rows().iter().map(|row| format!("{row:?}")).collect();
    rows.sort();
    rows
}

#[test]
fn small_random_graphs_give_the_same_rows_either_way() {
    let mut random = Random(20_261_225);
    let mut matched = 0;
    for round in 0..3_000 {
        let graph = Graph::random(&mut random);
        let db = graph.database();
        let steps: Vec<Step> = (0..=random.below(2))
            .map(|_| Step::random(&mut random))
            .collect();
        let middle = ["(:Node)", "()"][random.below(2)];
        let path: Vec<String> = steps.iter().map(Step::gql).collect();
        let condition = [
            "",
            " AND u.name = null",
            " AND u.name IS NULL",
            " AND NOT u.id = 'b'",
        ][random.below(4)];
        let pattern = format!(
            "MATCH (u:Node){}(m:Node) WHERE m.id = 'a'{condition}",
            path.join(middle)
        );

        let mut expected = Vec::new();
        for start in 0..graph.ids.len() {
            let kept = match condition {
                "" => true,
                " AND u.name = null" => false,
                " AND u.name IS NULL" => graph.names[start].is_none(),
                _ => graph.ids[start] != "b",
            };
            let mut ends = Vec::new();
            if kept {
                graph.ends(start, &steps, &mut ends);
            }
            ends.retain(|end| graph.ids[*end] == "a");
            expected.extend(ends.into_iter().map(|end| {
                format!(
                    "{:?}",
                    [
                        Value::from(start.to_string().as_str()),
                        Value::from(end.to_string().as_str())
                    ]
                )
            }));
        }
        expected.sort();
        matched += expected.len();

        for returned in [
            "u.key, m.key",
            "DISTINCT u.key",
            "count(u.key), count(DISTINCT u.name)",
            "u.name, count(m.key)",
        ] {
            let query = format!("{pattern} RETURN {returned}");
            let turned = start_at_known_end(&query).expect("known end is last").text;
            let answer = rows(db.session().execute(&turned));
            assert_eq!(
                answer,
                rows(db.session().execute(&query)),
                "round {round}: {query}\n{turned}\n{:?}",
                graph.edges
            );
            if returned == "u.key, m.key" {
                assert_eq!(
                    answer, expected,
                    "round {round}: {turned}\n{:?}",
                    graph.edges
                );
            }
        }
    }
    assert!(matched > 3_000, "随机图里匹配太少，测不出问题：{matched}");
}

/// 引擎去重时把 `1` 和 `1.0` 算作同一个值，显示先遇到的那个：改写会换掉先遇到的，
/// 所以这类答案必须来自原查询。
#[test]
fn an_answer_that_could_show_either_form_of_a_number_comes_from_the_original_query() {
    let mut turned_differs = false;
    let mut random = Random(7);
    for _ in 0..200 {
        let db = GrafeoDB::new_in_memory();
        let session = db.session();
        let known = session
            .create_node_with_props(&["Node"], [("id", Value::from("a"))])
            .expect("node");
        let nodes: Vec<NodeId> = (0..4)
            .map(|_| {
                let value = [Value::Int64(1), Value::Float64(1.0)][random.below(2)].clone();
                session
                    .create_node_with_props(&["Node"], [("value", value)])
                    .expect("node")
            })
            .collect();
        for _ in 0..4 {
            let from = nodes[random.below(4)];
            session.create_edge(from, known, "Reads").expect("edge");
        }
        for returned in ["DISTINCT u.value", "u.value, count(m.id)"] {
            let query = format!("MATCH (u)-->(m) WHERE m.id = 'a' RETURN {returned}");
            let plain = rows(session.execute(&query));
            assert_eq!(rows(execute(&session, &query)), plain, "{query}");
            let turned = start_at_known_end(&query).expect("known end is last");
            turned_differs |= rows(session.execute(&turned.text)) != plain;
        }
    }
    assert!(turned_differs, "样例没有触发先后不同，测不出问题");
}
