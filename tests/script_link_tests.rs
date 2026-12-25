//! 动作、数据流、脚本导入连到脚本文件；确定不了的记诊断，不建边。

#![cfg(all(feature = "cli-local", feature = "grafeo-store"))]

#[path = "support/active_grafeo.rs"]
mod active_grafeo;

use active_grafeo::{open, scan};
use metadata_checker::graph::{EdgeType, NodeType};
use metadata_checker::graph_store::GraphReadStore;
use metadata_checker::scanner::indexer::ProjectIndexer;
use metadata_checker::scripts::{ScriptKind, parse_facts};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

const PAGE: &str = "app/shop.app/order/p.spg";
const APP_SCRIPT: &str = "app/shop.app/custom.ts";
const PROJECT_SCRIPT: &str = "public/hooks/custom.ts";
const API: &str = "app/shop.app/API/save.action.ts";

/// 目录名就是项目名：绝对地址 `/demo/...` 靠它认出本项目。
struct Project {
    dir: PathBuf,
}

impl Project {
    fn new(case: &str, files: &[(&str, &str)]) -> Self {
        let dir = std::env::temp_dir().join(format!("script-links-{case}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("db")).expect("create dir");
        let project = Self { dir };
        for (path, content) in files {
            project.write(path, content);
        }
        project
    }

    fn root(&self) -> PathBuf {
        self.dir.join("demo")
    }

    fn write(&self, path: &str, content: &str) {
        let path = self.root().join(path);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
        std::fs::write(path, content).expect("write source");
    }

    fn remove(&self, path: &str) {
        std::fs::remove_file(self.root().join(path)).expect("remove source");
    }

    fn build(&self) -> Graph {
        self.build_into("main")
    }

    fn build_into(&self, name: &str) -> Graph {
        let db = self.dir.join("db").join(format!("{name}.grafeo"));
        scan(&self.root(), &db).expect("scan");
        Graph::read(&db)
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// 脚本节点、指向脚本的边、未落实的调用；都已排序。
#[derive(Debug, PartialEq)]
struct Graph {
    scripts: Vec<(String, Value)>,
    /// `调用方 -边-> 脚本 函数`
    calls: Vec<String>,
    /// `(节点 id, 说明)`
    unresolved: Vec<(String, String)>,
}

impl Graph {
    fn read(db: &Path) -> Self {
        let store = open(db);
        let mut scripts = Vec::new();
        let mut calls = Vec::new();
        for node in store.iter_nodes().expect("nodes") {
            let neighbors = store.get_node_edges(&node.id).expect("edges");
            for view in neighbors.expect("node exists").outgoing {
                let edge = view.edge;
                let kind = match edge.edge_type {
                    EdgeType::ExecutesScript => "executes",
                    EdgeType::LinksScript => "links",
                    _ => continue,
                };
                let function = edge.field_path.unwrap_or_default();
                let call = format!("{} -{kind}-> {} {function}", edge.from, edge.to);
                calls.push(call.trim_end().to_string());
            }
            if node.node_type == NodeType::Script {
                scripts.push((node.path, node.meta.expect("script meta")));
            }
        }
        scripts.sort_by(|a, b| a.0.cmp(&b.0));
        calls.sort();
        let entries = store.load_scanner_diagnostic_entries().expect("entries");
        let report = ProjectIndexer::merge_scanner_occurrence_entries(&entries).expect("merge");
        let mut unresolved: Vec<_> = report
            .occurrences
            .into_iter()
            .map(|record| {
                (
                    record.location.node_id.unwrap_or_default(),
                    record.detail.unwrap_or_default(),
                )
            })
            .collect();
        unresolved.sort();
        Self {
            scripts,
            calls,
            unresolved,
        }
    }

    fn assert_calls(&self, expected: &[String]) {
        assert_eq!(self.calls, expected, "unresolved: {:?}", self.unresolved);
    }

    fn assert_only_unresolved(&self, node: &str, detail: &str) {
        let [(at, found)] = self.unresolved.as_slice() else {
            panic!("expected one unresolved call: {:?}", self.unresolved);
        };
        assert_eq!(at, node);
        assert!(found.contains(detail), "{found}");
    }

    fn meta(&self, path: &str) -> &Value {
        let script = self.scripts.iter().find(|(found, _)| found == path);
        &script.unwrap_or_else(|| panic!("no script {path}")).1
    }
}

fn page(actions: &[Value]) -> String {
    json!({
        "version": "4.19.7",
        "params": [{"id": "p", "name": "p"}],
        "canvas": {"id": "canvas", "type": "canvas", "components": [
            {"id": "button", "type": "button", "actions": actions}
        ]}
    })
    .to_string()
}

fn runs(function: &str) -> String {
    page(&[json!({"id": "a", "actionType": "script", "scriptFunction": function})])
}

fn requests(url: &str) -> String {
    page(&[json!({"id": "a", "actionType": "webAPI", "url": url})])
}

fn action(page: &str) -> String {
    format!("action:{page}|button|a")
}

fn executes(page: &str, script: &str, function: &str) -> String {
    format!("{} -executes-> script:{script} {function}", action(page))
}

fn links(script: &str, function: &str) -> String {
    let call = format!("{} -links-> script:{script} {function}", action(PAGE));
    call.trim_end().to_string()
}

fn custom_js(entries: &str) -> String {
    format!("export const CustomJS: {{ [key: string]: IHooks }} = {{{entries}}};")
}

#[test]
fn bare_file_name_applies_to_every_page_with_that_name() {
    let other = "app/shop.app/archive/p.spg";
    let bindings = custom_js(r#""p.spg": { CustomActions: { pay: () => {} } }"#);
    let project = Project::new(
        "bare-name",
        &[
            (PAGE, &runs("pay")),
            (other, &runs("pay")),
            (APP_SCRIPT, &bindings),
        ],
    );
    let graph = project.build();
    graph.assert_calls(&[
        executes(other, APP_SCRIPT, "pay"),
        executes(PAGE, APP_SCRIPT, "pay"),
    ]);
    assert!(graph.unresolved.is_empty(), "{:?}", graph.unresolved);
}

#[test]
fn a_path_key_hides_the_file_name_key_of_the_same_file() {
    let bindings = custom_js(
        r#""/demo/app/shop.app/order/p.spg": { onRender() {} },
           "p.spg": { CustomActions: { pay: () => {} } }"#,
    );
    let project = Project::new(
        "path-first",
        &[(PAGE, &runs("pay")), (APP_SCRIPT, &bindings)],
    );
    let graph = project.build();
    graph.assert_calls(&[]);
    graph.assert_only_unresolved(&action(PAGE), "script function pay: not bound to this page");
}

#[test]
fn a_page_key_in_the_project_file_wins_over_a_type_key_in_the_app_file() {
    let app = custom_js(r#""spg": { CustomActions: { pay() {}, print() {} } }"#);
    let hooks = custom_js(r#""/demo/app/shop.app/order/p.spg": { CustomActions: { pay() {} } }"#);
    let project = Project::new(
        "key-kind-first",
        &[
            (PAGE, &runs("pay")),
            ("app/shop.app/q.spg", &runs("print")),
            (APP_SCRIPT, &app),
            (PROJECT_SCRIPT, &hooks),
        ],
    );
    project.build().assert_calls(&[
        executes(PAGE, PROJECT_SCRIPT, "pay"),
        executes("app/shop.app/q.spg", APP_SCRIPT, "print"),
    ]);
}

#[test]
fn directly_exported_functions_are_the_last_fallback() {
    let own = "export const CustomActions = { pay() {}, print() {} };";
    let hooks = custom_js(r#""*": { CustomActions: { pay() {} } }"#);
    let other = "app/shop.app/q.spg";
    let project = Project::new(
        "fallback",
        &[
            (PAGE, &runs("pay")),
            (other, &runs("print")),
            (APP_SCRIPT, own),
            (PROJECT_SCRIPT, &hooks),
        ],
    );
    let graph = project.build();
    graph.assert_calls(&[
        executes(PAGE, PROJECT_SCRIPT, "pay"),
        executes(other, APP_SCRIPT, "print"),
    ]);
    assert_eq!(
        graph.meta(APP_SCRIPT)["entry_names"],
        json!(["pay", "print"])
    );
}

#[test]
fn another_apps_file_does_not_bind_the_page() {
    let bindings = custom_js(r#""p.spg": { CustomActions: { pay() {} } }"#);
    let project = Project::new(
        "other-app",
        &[(PAGE, &runs("pay")), ("app/other.app/custom.ts", &bindings)],
    );
    let graph = project.build();
    graph.assert_calls(&[]);
    graph.assert_only_unresolved(&action(PAGE), "the page has no custom.ts");
}

#[test]
fn shared_constants_and_merges_are_expanded() {
    let facts = parse_facts(
        ScriptKind::Frontend,
        r#"
        const Shared = { login: () => {} };
        const hooks = <IHooks>{ CustomActions: { send() {} } };
        export const CustomJS = {
            "a.spg": { CustomActions: Shared },
            "b.spg": { CustomActions: Object.assign(Shared, { pay() {} }) },
            "c.spg": hooks,
            "d.spg": { CustomActions: { ...Shared, extra() {} } as any },
            "e.spg": { CustomActions: imported },
            "/demo/app/shop.app": { onRenderApp() {} },
        };
        CustomJS["f.spg"] = { CustomActions: { late() {} } };
        "#,
    )
    .expect("parse");
    assert!(!facts.open_bindings);
    let functions = |key: &str| {
        let binding = &facts.bindings[key];
        let names: Vec<&str> = binding.functions.iter().map(String::as_str).collect();
        (names, binding.open)
    };
    // `Object.assign` 改的是共用对象本身，a 页也因此多出 pay
    assert_eq!(functions("a.spg"), (vec!["login", "pay"], false));
    assert_eq!(functions("b.spg"), (vec!["login", "pay"], false));
    assert_eq!(functions("c.spg"), (vec!["send"], false));
    assert_eq!(functions("d.spg"), (vec!["extra", "login", "pay"], false));
    assert_eq!(functions("e.spg"), (vec![], true));
    assert_eq!(functions("/demo/app/shop.app"), (vec![], false));
    assert_eq!(functions("f.spg"), (vec!["late"], false));
}

#[test]
fn assignment_through_an_optional_chain_still_parses() {
    let text = custom_js(r#""p.spg": { CustomActions: { pay(e) { e?.params!.ok = true; } } }"#);
    let facts = parse_facts(ScriptKind::Frontend, &text).expect("parse");
    assert!(facts.bindings["p.spg"].functions.contains("pay"));
}

#[test]
fn bindings_that_cannot_be_read_are_reported_instead_of_guessed() {
    let bound = custom_js(r#""p.spg": { CustomActions: { pay() {} } }"#);
    // 应用文件优先：它读不懂时，项目级文件里同名的函数不一定是平台执行的那个
    for (case, app, reason) in [
        (
            "syntax",
            "export const CustomJS = {{",
            "could not be parsed",
        ),
        ("moved", "export { CustomJS } from './x';", "in code"),
        (
            "computed",
            "export const CustomJS = { 'p.spg': { CustomActions: make() } };",
            "in code",
        ),
    ] {
        let project = Project::new(
            &format!("binding-{case}"),
            &[
                (PAGE, &runs("pay")),
                (APP_SCRIPT, app),
                (PROJECT_SCRIPT, &bound),
            ],
        );
        let graph = project.build();
        graph.assert_calls(&[]);
        let noted = graph
            .unresolved
            .iter()
            .any(|(node, detail)| *node == action(PAGE) && detail.contains(reason));
        assert!(noted, "{case}: {:?}", graph.unresolved);
    }
}

#[test]
fn web_api_calls_link_to_the_script_and_function() {
    let code = "export function execute() {}\nexport const list = () => {};";
    let encoded = "/demo/app/shop.app/%41PI/save.action";
    for (case, url, function) in [
        ("default", "/demo/app/shop.app/API/save.action\n", "execute"),
        (
            "method",
            "/demo/app/shop.app/API/save.action?x=${p}&method=list",
            "list",
        ),
        (
            "fragment",
            "/demo/app/shop.app/API/save.action#tab?method=list",
            "execute",
        ),
        (
            "query-fragment",
            "/demo/app/shop.app/API/save.action?method=list#tab",
            "list",
        ),
        ("no-extension", "/demo/app/shop.app/API/save", "execute"),
        ("encoded", encoded, "execute"),
    ] {
        let project = Project::new(case, &[(PAGE, &requests(url)), (API, code)]);
        let graph = project.build();
        graph.assert_calls(&[links(API, function)]);
        assert!(
            graph.unresolved.is_empty(),
            "{case}: {:?}",
            graph.unresolved
        );
    }
}

#[test]
fn web_api_calls_without_a_certain_target_are_reported() {
    for (case, url, reason) in [
        (
            "host",
            "https://me:pw@demo.com/demo/a.action?token=t0k",
            "names a host",
        ),
        ("computed", "/demo/app/${p}.action", "computed at run time"),
        ("relative", "API/save.action", "its base is unknown"),
        (
            "outside",
            "/sysdata/public/users.action",
            "outside the project",
        ),
        (
            "missing",
            "/demo/app/shop.app/API/none.action",
            "does not exist",
        ),
        ("empty", "", "has no url"),
    ] {
        let project = Project::new(&format!("url-{case}"), &[(PAGE, &requests(url)), (API, "")]);
        let graph = project.build();
        graph.assert_calls(&[]);
        graph.assert_only_unresolved(&action(PAGE), reason);
        // 地址里的口令不进图
        let detail = &graph.unresolved[0].1;
        assert!(
            !detail.contains("pw") && !detail.contains("t0k"),
            "{detail}"
        );
    }
}

#[test]
fn a_function_the_script_does_not_export_keeps_the_link_and_is_reported() {
    let url = "/demo/app/shop.app/API/save.action?method=gone";
    let code = "function gone() {}\nexport function execute() {}";
    let project = Project::new("not-exported", &[(PAGE, &requests(url)), (API, code)]);
    let graph = project.build();
    graph.assert_calls(&[links(API, "gone")]);
    graph.assert_only_unresolved(&action(PAGE), "does not export gone");
}

#[test]
fn a_method_known_only_at_run_time_leaves_the_function_out() {
    let url = "/demo/app/shop.app/API/save.action?method=${p}";
    let code = "export function execute() {}";
    let project = Project::new("method-computed", &[(PAGE, &requests(url)), (API, code)]);
    let graph = project.build();
    graph.assert_calls(&[links(API, "")]);
    graph.assert_only_unresolved(&action(PAGE), "computed at run time");
}

#[test]
fn dataflow_nodes_link_to_their_script_unless_it_is_inline() {
    let table = json!({
        "name": "t",
        "dimensions": [{"name": "id", "dataType": "C"}],
        "dataFlow": {"nodes": {
            "script": {"id": "script", "type": "Script", "scriptName": "s1"},
            "s2": {"id": "s2", "type": "Script"},
            "s3": {"id": "s3", "type": "Script", "scriptES5": "function onProcessData(){}"}
        }}
    });
    let project = Project::new(
        "dataflow",
        &[
            ("data/tables/t.tbl", &table.to_string()),
            // 平台按名称调用这些函数，不要求导出
            (
                "data/script/s1.action.ts",
                "function onProcessData(context) {}",
            ),
        ],
    );
    let graph = project.build();
    graph.assert_calls(&[
        "model:data/tables/t.tbl -links-> script:data/script/s1.action.ts onProcessData"
            .to_string(),
    ]);
    graph.assert_only_unresolved("model:data/tables/t.tbl", "data/script/s2.action.ts");
}

#[test]
fn script_imports_resolve_from_the_importing_folder() {
    let code = r#"
        import db from "svr-api/db";
        import { a } from "./lib.action";
        import { b } from "lib.action";
        import { c } from "../root.action";
        import { d } from "/demo/app/shop.app/root.action";
        import type { E } from "./types.action";
        import { f } from "./gone.action";
        import { g } from "./lib";
        export function execute() {}
    "#;
    let library = "app/shop.app/API/lib.action.ts";
    let root = "app/shop.app/root.action.ts";
    let project = Project::new("imports", &[(API, code), (library, ""), (root, "")]);
    let graph = project.build();
    graph.assert_calls(&[
        format!("script:{API} -links-> script:{library}"),
        format!("script:{API} -links-> script:{root}"),
    ]);
    let details: Vec<&str> = graph.unresolved.iter().map(|(_, d)| d.as_str()).collect();
    assert_eq!(
        details,
        [
            "not a backend script: ./lib",
            "script source does not exist: app/shop.app/API/gone.action.ts",
        ]
    );
}

#[test]
fn script_nodes_carry_names_but_no_code() {
    let bindings = custom_js(r#""p.spg": { CustomActions: { pay() { const key = "s3cret"; } } }"#);
    let code = r#"import db from "svr-api/db"; export function execute() { return "s3cret"; }"#;
    let project = Project::new(
        "meta",
        &[
            (API, code),
            (APP_SCRIPT, &bindings),
            ("app/shop.app/API/broken.action.ts", "export function {"),
            ("app/shop.app/API/save.action", "compiled"),
            ("app/shop.app/clientscript.ts", "export const x = 1;"),
        ],
    );
    let graph = project.build();
    let paths: Vec<&str> = graph
        .scripts
        .iter()
        .map(|(path, _)| path.as_str())
        .collect();
    assert_eq!(
        paths,
        ["app/shop.app/API/broken.action.ts", API, APP_SCRIPT]
    );
    let backend = graph.meta(API);
    assert_eq!(backend["kind"], "backend");
    assert_eq!(backend["entry_names"], json!(["execute"]));
    assert_eq!(backend["imports"], json!(["svr-api/db"]));
    let frontend = graph.meta(APP_SCRIPT);
    assert_eq!(frontend["kind"], "frontend");
    assert_eq!(frontend["bindings"], json!({"p.spg": ["pay"]}));
    let broken = graph.meta("app/shop.app/API/broken.action.ts");
    assert!(broken["parse_error"].is_string());
    assert!(broken.get("entry_names").is_none());
    graph.assert_only_unresolved(
        "script:app/shop.app/API/broken.action.ts",
        "could not be parsed",
    );
    assert!(!format!("{:?}", graph.scripts).contains("s3cret"));
}

#[test]
fn unchanged_pages_follow_scripts_that_appear_change_or_disappear() {
    let bound = custom_js(r#""p.spg": { CustomActions: { pay() {} } }"#);
    let renamed = custom_js(r#""p.spg": { CustomActions: { print() {} } }"#);
    let importer = "app/shop.app/API/first.action.ts";
    let actions = page(&[
        json!({"id": "a", "actionType": "script", "scriptFunction": "pay"}),
        json!({"id": "b", "actionType": "webAPI", "url": "/demo/app/shop.app/API/save.action"}),
    ]);
    let project = Project::new(
        "incremental",
        &[(PAGE, &actions), (importer, r#"import "./save.action";"#)],
    );
    let mut calls = vec![project.build().calls.len()];
    type Step<'a> = (&'a str, &'a dyn Fn(&Project));
    let steps: [Step<'_>; 5] = [
        ("custom-added", &|p| p.write(APP_SCRIPT, &bound)),
        ("api-added", &|p| {
            p.write(API, "export function execute() {}")
        }),
        ("custom-renamed", &|p| p.write(APP_SCRIPT, &renamed)),
        ("api-changed", &|p| {
            p.write(API, "export function other() {}")
        }),
        ("api-removed", &|p| p.remove(API)),
    ];
    for (name, change) in steps {
        change(&project);
        let updated = project.build();
        assert_eq!(updated, project.build_into(name), "{name}");
        calls.push(updated.calls.len());
    }
    assert_eq!(calls, [0, 1, 3, 2, 2, 0]);
}
