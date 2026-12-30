//! 用原始页面的数组下标表示实例。按用户选择的根逐次递归，分别计算校验、
//! 草稿写入和最后一次赋值，完全不依赖扫描器的编号、区间和范围合并。
//! FORM_SEEDS、FORM_STEPS 扩大覆盖，FORM_SEED 重放单个种子。

use super::{BTreeMap, BTreeSet, GrafeoQueryReader, Path, Rng, Value, Workspace, json, number};

const PAGE: &str = "app/form.spg";

fn panel(rng: &mut Rng, name: &str) -> Value {
    let input = |rng: &mut Rng, id: &str| {
        json!({"id": id, "type":"input", "submitField":rng.pick(&["m.id","m.id","m.amount","n.id"]),
           "submitCondition":!rng.one_in(5), "visible": if rng.one_in(5) {"false"} else {"true"}})
    };
    json!({"id":name,"type":"panel","components":[
        input(rng,"x"),
        {"id":"inner","type":"panel","visible":if rng.one_in(4) {"false"} else {"true"},
        "submitCondition": !rng.one_in(4), "components":[input(rng,"x"),input(rng,"y")]}
    ]})
}

fn page(rng: &mut Rng, panels: &[Value], literal: bool) -> Value {
    let mut parts = panels.to_vec();
    if literal {
        parts.insert(1, json!({"id":"x@2","type":"input","submitField":"m.id"}));
    }
    let random = (0..6)
        .map(|_| *rng.pick(&["r0", "r1", "r2", "INNER", "x", "y", "missing", "canvas"]))
        .collect::<Vec<_>>();
    let actions = [
        json!(["r0","r1","r0"]), json!(["inner"]), json!(["x","X@2","x@3"]),
        json!(["r2","R1","inner","r0","r1"]), json!(["gone"]), json!(["canvas"]), json!(random)
    ].into_iter().enumerate().map(|(i,roots)|json!({"id":format!("a{i}"),"actionType":"submitData","submitRange":"component","submitComponent":roots})).collect::<Vec<_>>();
    parts.push(json!({"id":"button","type":"button","actions":actions}));
    json!({
        "sources":[{"id":"m","modelType":"dwtable","path":"$DATA:/one.tbl"},
                   {"id":"n","modelType":"dwtable","path":"$DATA:/two.tbl"}],
        "canvas":{"id":"canvas","type":"canvas","components":parts}
    })
}

/// 使用有序列表保留重复边。图的 ID 只作中间键，最后一律比较原始 JSON 路径。
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Fact {
    owner: String,
    edge: String,
    to: String,
    inputs: Vec<String>,
    order: Vec<String>,
}

fn link(owner: &str, edge: &str, to: &str) -> Fact {
    Fact {
        owner: owner.into(),
        edge: edge.into(),
        to: to.into(),
        inputs: vec![],
        order: vec![],
    }
}

#[derive(Default)]
struct Tree<'a> {
    nodes: Vec<(&'a Value, String)>,
    lookup: BTreeMap<String, usize>,
    children: Vec<Vec<usize>>,
    facts: Vec<Fact>,
}

impl<'a> Tree<'a> {
    fn add(&mut self, node: &'a Value, path: String) -> usize {
        let index = self.nodes.len();
        self.lookup
            .insert(node["id"].as_str().unwrap().to_ascii_uppercase(), index);
        self.nodes.push((node, path.clone()));
        self.children.push(vec![]);
        if let Some(children) = node["components"].as_array() {
            for (i, child) in children.iter().enumerate() {
                let next = format!("{path}.components[{i}]");
                self.facts.push(link(&path, "Contains", &next));
                let id = self.add(child, next);
                self.children[index].push(id);
            }
        }
        index
    }

    fn visit(&self, i: usize, write: bool, calls: &mut BTreeMap<&'a str, Vec<usize>>) {
        let node = self.nodes[i].0;
        if (write && node["submitCondition"] == false) || (!write && node["visible"] == "false") {
            return;
        }
        for child in &self.children[i] {
            self.visit(*child, write, calls);
        }
        if let Some(col) = node["submitField"].as_str() {
            calls.entry(col).or_default().push(i);
        }
    }

    fn expected(mut self) -> Vec<Fact> {
        let button = self.nodes.last().unwrap().0;
        for act in button["actions"].as_array().unwrap() {
            let actor = act["id"].as_str().unwrap();
            let roots = act["submitComponent"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|s| {
                    self.lookup
                        .get(&s.as_str().unwrap().to_ascii_uppercase())
                        .copied()
                })
                .collect::<Vec<_>>();
            for i in roots.iter().copied().collect::<BTreeSet<_>>() {
                self.facts
                    .push(link(actor, "ActionReads", &self.nodes[i].1));
            }
            for op in ["ActionWrites", "ActionValidates"] {
                let mut calls = BTreeMap::new();
                let write = op == "ActionWrites";
                for &root in &roots {
                    self.visit(root, write, &mut calls);
                }
                for (key, events) in calls {
                    let (model, col) = key.split_once('.').unwrap();
                    let table = if model == "m" { "one" } else { "two" };
                    // 同一控件可能被多个根经过。按最后一次实际访问保留其位置。
                    let mut sequence = Vec::new();
                    for at in events {
                        sequence.retain(|&old| old != at);
                        sequence.push(at);
                    }
                    let paths = |ids: &[usize]| {
                        ids.iter()
                            .map(|&i| self.nodes[i].1.clone())
                            .collect::<Vec<_>>()
                    };
                    let order = if write && sequence.len() > 1 {
                        paths(&sequence)
                    } else {
                        vec![]
                    };
                    sequence.sort_unstable();
                    for (rel, target) in [
                        (op, format!("model:{PAGE}|{model}")),
                        (op, format!("model:data/tables/{table}.tbl")),
                        ("FieldWrite", format!("field:{PAGE}|{key}")),
                        ("FieldWrite", format!("field:data/tables/{table}.tbl|{col}")),
                    ] {
                        self.facts.push(Fact {
                            owner: actor.into(),
                            edge: format!("{rel}/{op}/{model}.{col}"),
                            to: target,
                            inputs: paths(&sequence),
                            order: order.clone(),
                        });
                    }
                }
            }
        }
        self.facts.sort();
        self.facts
    }
}

fn observed(project: &Workspace, db: &Path, tree: &Tree<'_>) -> Vec<Fact> {
    let reader = GrafeoQueryReader::open_active(db, Some(&project.binding)).expect("重开图");
    let mut paths = BTreeMap::new();
    for item in Workspace::rows(
        &reader,
        "MATCH (c:Node) WHERE c.node_type='Component' RETURN c.id, c.meta",
    ) {
        let id = item[0]
            .as_str()
            .unwrap()
            .split_once('|')
            .unwrap()
            .1
            .to_owned();
        let meta: Value = serde_json::from_str(item[1].as_str().unwrap()).unwrap();
        assert!(
            paths
                .insert(id, meta["json_path"].as_str().unwrap().to_owned())
                .is_none()
        );
    }
    let mut actual = paths.values().collect::<Vec<_>>();
    let mut expected = tree.nodes.iter().map(|(_, path)| path).collect::<Vec<_>>();
    actual.sort();
    expected.sort();
    assert_eq!(actual, expected, "原始控件和图节点需要一一对应");
    let path = |key: &str| paths[key.split_once('|').unwrap().1].as_str();
    let mut facts = vec![];
    for row in Workspace::rows(
        &reader,
        "MATCH (a:Node)-[r]->(b:Node) WHERE a.id STARTS WITH 'action:' OR type(r)='Contains' RETURN a.id, type(r), b.id, r.meta",
    ) {
        let text = |i: usize| row[i].as_str().unwrap();
        let (owner, rel, to) = (text(0), text(1), text(2));
        if rel == "Contains" {
            if owner.starts_with("comp:") && to.starts_with("comp:") {
                facts.push(link(path(owner), rel, path(to)));
            }
            continue;
        }
        let actor = owner.rsplit('|').next().unwrap();
        if to.starts_with("comp:") {
            facts.push(link(actor, rel, path(to)));
        } else if to.starts_with("model:") || to.starts_with("field:") {
            let m: Value = serde_json::from_str(text(3)).unwrap();
            let prop = |k: &str| m[k].as_str().unwrap();
            let inputs = |key: &str| {
                m.get(key)
                    .map(|s| {
                        s.as_array()
                            .unwrap()
                            .iter()
                            .map(|v| paths[v.as_str().unwrap()].clone())
                            .collect()
                    })
                    .unwrap_or_default()
            };
            facts.push(Fact {
                owner: actor.into(),
                edge: format!(
                    "{rel}/{}/{}.{}",
                    prop("operation"),
                    prop("target_model"),
                    prop("target_field")
                ),
                to: to.into(),
                inputs: inputs("input_ids"),
                order: inputs("draft_input_order"),
            });
        }
    }
    facts.sort();
    facts
}

fn run(seed: u64, steps: u64) {
    let mut rng = Rng(seed);
    let mut project = Workspace::for_case("form", seed);
    let db = project.root.join("db/live.grafeo");
    let mut parts = vec![
        panel(&mut rng, "r0"),
        panel(&mut rng, "r1"),
        panel(&mut rng, "r2"),
    ];
    let tbl=json!({"dimensions":[{"name":"id","dbfield":"id"},{"name":"amount","dbfield":"amount"}],"properties":{}}).to_string();
    for step in 0..=steps {
        let p = page(&mut rng, &parts, step % 4 < 2);
        project.write(BTreeMap::from([
            (PAGE.to_owned(), p.to_string()),
            ("data/tables/one.tbl".into(), tbl.clone()),
            ("data/tables/two.tbl".into(), tbl.clone()),
        ]));
        let mut tree = Tree::default();
        tree.add(&p["canvas"], "canvas".to_owned());
        project.scan(&db);
        let found = observed(&project, &db, &tree);
        let want = tree.expected();
        if found != want {
            let first = found
                .iter()
                .zip(&want)
                .position(|(a, b)| a != b)
                .unwrap_or(found.len().min(want.len()));
            panic!(
                "FORM_SEED={seed} 第 {step} 步第 {first} 项\n实际 {:?}\n期望 {:?}\n{p}",
                found.get(first),
                want.get(first)
            );
        }
        if step % 5 == 0 || step == steps {
            let fresh = project.root.join(format!("db/rebuild-{step}.grafeo"));
            project.scan(&fresh);
            assert!(
                project.content(&db) == project.content(&fresh),
                "FORM_SEED={seed} 第 {step} 步增量与重建不同"
            );
        }
        // 始终保留至少两个面板。在复制、换序、删除、重新添加之间改条件与字段。
        match step % 6 {
            0 => parts.insert(0, parts[1].clone()),
            1 => parts.reverse(),
            2 => {
                parts.remove(rng.below(parts.len()));
            }
            3 => {
                let i = rng.below(parts.len());
                parts[i] = panel(&mut rng, "r0");
            }
            4 => {
                let i = rng.below(parts.len());
                parts[i]["components"][1]["components"]
                    .as_array_mut()
                    .unwrap()
                    .reverse();
            }
            _ => {
                parts.rotate_left(1);
                parts[0] = panel(&mut rng, "r1");
            }
        }
    }
}

/// 一样的字段集合可能来自错误的两个面板，甚至写入顺序也相反。
#[test]
fn repeated_form_inputs_keep_their_scopes_after_edits() {
    let steps = number("FORM_STEPS").unwrap_or(12);
    if let Some(seed) = number("FORM_SEED") {
        run(seed, steps);
    } else {
        for seed in 1..=number("FORM_SEEDS").unwrap_or(2) {
            run(seed, steps);
        }
    }
}
