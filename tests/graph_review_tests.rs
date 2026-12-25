//! 跨扫描、发布、GQL 与解释器的回归。只在每个用例独占的临时目录构建合成项目。
#![cfg(all(feature = "cli-local", feature = "grafeo-store"))]

use serde_json::{Value, json};
use std::path::PathBuf;
use std::process::Command;

const PARSE: &str = "SCANNER_FILE_PARSE_FAILED";
const UNRESOLVED: &str = "SCANNER_UNRESOLVED_REFERENCE";
const ORIGINS: &str = "MATCH (a:Node)-[:DerivesFrom]->(b:Node) RETURN a.id, b.id ORDER BY b.id";

struct Project(PathBuf);

impl Project {
    fn new(tag: &str) -> Self {
        let time = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock");
        let root = std::env::temp_dir().join(format!(
            "mc-review-{tag}-{}-{}",
            std::process::id(),
            time.as_nanos()
        ));
        std::fs::create_dir(&root).expect("unique folder");
        Self(root)
    }

    fn write(&self, file: &str, content: Value) {
        let path = self.0.join("project").join(file);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("project folder");
        std::fs::write(path, content.to_string()).expect("fixture");
    }

    fn run(&self, db: &str, args: &[&str]) -> Value {
        let output = Command::new(env!("CARGO_BIN_EXE_metadata-checker"))
            .current_dir(&self.0)
            .args(["--graph-db-path", db, "--project-ref", "audit"])
            .args(args)
            .output()
            .expect("CLI");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let answer: Value = serde_json::from_slice(&output.stdout).expect("JSON");
        assert_ne!(answer.get("ok"), Some(&Value::Bool(false)), "{answer}");
        answer
    }

    fn build(&self, db: &str) -> String {
        self.run(db, &["--project-dir", "project", "--build-graph"])
            .to_string()
    }

    fn rows(&self, db: &str, query: &str) -> Value {
        let answer = self.run(db, &["--gql", query]);
        assert_eq!(answer["truncated"], false);
        answer["rows"].clone()
    }

    /// 只查当前生效的图，不触发扫描。
    fn warns_before_rebuild(&self, dir: &str) -> bool {
        let result = self.run(DB, &["--project-dir", dir, "--gql", ORIGINS]);
        result["warnings"].to_string().contains("--build-graph")
    }

    fn broken_source(&self) {
        self.write("src.tbl", json!({}));
        std::fs::write(self.0.join("project/src.tbl"), "{").expect("broken source");
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const DB: &str = "sales.grafeo";

fn table(name: &str) -> Value {
    json!({"dimensions":[{"name":name,"dbfield":"ID","dataType":"C"}]})
}

fn feed(file: &str, alias: &str, name: &str) -> Value {
    json!({"type":"ModelTable","moduleTablePath":file,"alias":alias,
           "fields":[{"name":name,"dbfield":name,"inputField":name}]})
}

fn page(source: Value, component: Value) -> Value {
    json!({"sources":[source],"canvas":{"id":"canvas","type":"canvas","components":[component]}})
}

fn reads(column: &str) -> Value {
    page(
        json!({"id":"model1","modelType":"dwtable","path":"src.tbl"}),
        json!({"id":"text1","type":"text","exp":format!("model1.{column}")}),
    )
}

/// M1：按原字节复原，增量图的来源必须跟重建一致。
#[test]
fn restoring_the_original_bytes_restores_downstream_lineage() {
    let p = Project::new("restore");
    p.write("src.tbl", table("id"));
    let mut out = table("id");
    out["dataFlow"] = json!({"nodes":{"n":feed("src.tbl","source","id")}});
    p.write("out.tbl", out);
    p.build(DB);
    let expected = json!([["field:out.tbl|ID", "field:src.tbl|ID"]]);
    assert_eq!(p.rows(DB, ORIGINS), expected);
    p.broken_source();
    assert!(p.build(DB).contains(PARSE));
    p.write("src.tbl", table("id"));
    assert!(p.warns_before_rebuild("project"), "上次失败时已重算引用者");
    assert!(!p.build(DB).contains(PARSE));
    assert!(!p.warns_before_rebuild("project"));
    p.build("fresh.grafeo");
    assert_eq!(p.rows("fresh.grafeo", ORIGINS), expected);
    assert_eq!(p.rows(DB, ORIGINS), expected);
    p.build(DB);
    assert_eq!(p.rows(DB, ORIGINS), expected);
}

/// M2：从未成功解析的被引用文件也能删除。
#[test]
fn deleting_an_initially_broken_table_invalidates_dependents() {
    let p = Project::new("delete");
    p.broken_source();
    p.write(
        "out.tbl",
        json!({"dataFlow":{"nodes":{}},"dimensions":[],"properties":{"depends":["src.tbl"]}}),
    );
    assert!(p.build(DB).contains(PARSE));
    std::fs::remove_file(p.0.join("project/src.tbl")).expect("remove fixture");
    assert!(
        p.warns_before_rebuild("project"),
        "首次解析失败的文件没有成功指纹"
    );
    assert!(p.build("fresh.grafeo").contains(UNRESOLVED));
    let report = p.build(DB);
    assert!(report.contains(UNRESOLVED) && !report.contains(PARSE));
    assert_eq!(
        p.rows(
            DB,
            "MATCH (n:Node) WHERE n.id = 'model:src.tbl' RETURN n.id"
        ),
        json!([])
    );
}

/// 项目绑定不变、字节完全相同，扫描根目录的旧别名不应让绝对路径继续命中。
#[test]
fn changing_the_project_folder_invalidates_absolute_references() {
    let p = Project::new("relocate");
    p.write("src.tbl", table("id"));
    let mut out = table("id");
    out["dataFlow"] = json!({"nodes":{"n":feed("/project/src.tbl","source","id")}});
    p.write("out.tbl", out);
    p.build(DB);
    assert_eq!(
        p.rows(DB, ORIGINS),
        json!([["field:out.tbl|ID", "field:src.tbl|ID"]])
    );
    std::fs::rename(p.0.join("project"), p.0.join("other")).expect("rename");
    let args = ["--project-dir", "other", "--build-graph"];
    p.run("fresh.grafeo", &args);
    assert_eq!(p.rows("fresh.grafeo", ORIGINS), json!([]));
    assert!(p.warns_before_rebuild("other"));
    let report = p.run(DB, &args);
    assert!(report.to_string().contains(UNRESOLVED), "{report}");
    assert_eq!(p.rows(DB, ORIGINS), p.rows("fresh.grafeo", ORIGINS));
    assert!(!p.warns_before_rebuild("other"));
}

/// M3：失效的输入别名不能被第一个同名列替代。
#[test]
fn a_missing_join_alias_is_not_a_column_match() {
    let p = Project::new("alias");
    p.write("a.tbl", table("id"));
    p.write("b.tbl", table("id"));
    for (alias, order) in [
        ("B", ["a", "b"]),
        ("Gone", ["a", "b"]),
        ("Gone", ["b", "a"]),
    ] {
        p.write(
            "out.tbl",
            json!({"dimensions":[{"name":"key","dbfield":"K"}],"dataFlow":{"nodes":{
              "a":feed("a.tbl","A","id"), "b":feed("b.tbl","B","id"),
              "j":{"type":"Join","alias":"joined","inputNodes":order,
                   "fields":[{"name":"key","dbfield":"K","inputField":"id","inputNode":alias}]}
            }}}),
        );
        let report = p.build(DB);
        if alias == "B" {
            assert_eq!(
                p.rows(DB, ORIGINS),
                json!([["field:out.tbl|K", "field:b.tbl|ID"]])
            );
        } else {
            assert_eq!(p.rows(DB, ORIGINS), json!([]));
            assert!(report.contains(UNRESOLVED));
        }
    }
}

/// 平台按「步骤.列」找不到时退回按列名找，写着更上游步骤名的列照样能取到。
#[test]
fn a_column_naming_an_earlier_step_still_reaches_its_source() {
    let p = Project::new("earlier");
    p.write("a.tbl", table("id"));
    p.write(
        "out.tbl",
        json!({"dimensions":[{"name":"key","dbfield":"K"}],"dataFlow":{"nodes":{
          "a":feed("a.tbl","A","id"),
          "s":{"type":"Select","alias":"middle","inputNodes":["a"],
               "fields":[{"name":"id","dbfield":"id","inputField":"id","inputNode":"A"}]},
          "o":{"type":"Select","alias":"last","inputNodes":["s"],
               "fields":[{"name":"key","dbfield":"K","inputField":"id","inputNode":"A"}]}
        }}}),
    );
    assert!(!p.build(DB).contains(UNRESOLVED));
    assert_eq!(
        p.rows(DB, ORIGINS),
        json!([["field:out.tbl|K", "field:a.tbl|ID"]])
    );
}

/// 扫描器已经拒绝的失效别名，解释器也不能按相同的列名重新推出血缘。
#[test]
fn explain_does_not_guess_a_rejected_input() {
    let p = Project::new("unresolved");
    p.write("a.tbl", table("id"));
    p.write("b.tbl", table("id"));
    let mut out = table("id");
    out["dataFlow"] = json!({"nodes":{
        "a":feed("a.tbl","A","id"),"b":feed("b.tbl","B","id"),
        "j":{"type":"Join","alias":"joined","inputNodes":["a","b"],
        "fields":[{"name":"id","dbfield":"ID","inputField":"id","inputNode":"gone"}]}
    }});
    p.write("out.tbl", out);
    assert!(p.build(DB).contains(UNRESOLVED));
    let result = p.run(DB, &["--explain", "field:out.tbl|ID"]);
    assert_eq!(result["details"]["lineage"], json!([]));
    assert!(
        result["diagnostics"]
            .to_string()
            .contains("LINEAGE_SOURCE_MISSING")
    );
}

/// M4：改名后并集的两条来源，解释和 GQL 要一致。
#[test]
fn explain_sees_both_renamed_union_inputs() {
    let p = Project::new("union");
    p.write("a.tbl", table("编号"));
    p.write("b.tbl", table("ID"));
    p.write("out.tbl",json!({"dimensions":[{"name":"键","dbfield":"K"}],"dataFlow":{"nodes":{
        "a":feed("a.tbl","订单","编号"),"b":feed("b.tbl","门店","ID"),
        "u":{"type":"Union","alias":"并集","inputNodes":["a","b"],"unionMapArray":[{"values":["编号","ID"]}],
             "fields":[{"name":"键","dbfield":"键","inputNode":"订单","inputField":"编号"}]},
        "o":{"type":"Output","alias":"输出","inputNodes":["u"],"fields":[{"name":"键","dbfield":"键","inputField":"键"}]}
    }}}));
    p.build(DB);
    let field = "field:out.tbl|K";
    assert_eq!(
        p.rows(DB, ORIGINS),
        json!([[field, "field:a.tbl|ID"], [field, "field:b.tbl|ID"]])
    );
    let answer = p.run(DB, &["--explain", field]);
    assert!(
        !answer["diagnostics"]
            .to_string()
            .contains("LINEAGE_SOURCE_MISSING"),
        "{answer}"
    );
    let mut sources: Vec<_> = answer["details"]["lineage"]
        .as_array()
        .expect("lineage")
        .iter()
        .flat_map(|item| item["source_fields"].as_array().expect("sources"))
        .map(|v| v.as_str().expect("field"))
        .collect();
    sources.sort_unstable();
    assert_eq!(sources, ["field:a.tbl|ID", "field:b.tbl|ID"]);
}

/// 并集只认首个非空输入的限定名，大小写不敏感；隐藏行不入表，同键由后写入的行覆盖。
#[test]
fn union_rows_use_visible_case_insensitive_unambiguous_mappings() {
    let p = Project::new("union-map");
    for (file, fields) in [("a.tbl", ["id", "amount"]), ("b.tbl", ["code", "id"])] {
        p.write(
            file,
            json!({"dimensions":fields.map(|name|json!({"name":name,"dbfield":name}))}),
        );
    }
    let branch = |file: &str, alias: &str, fields: [&str; 2]| {
        json!({
            "type":"ModelTable","moduleTablePath":file,"alias":alias,
            "fields":fields.map(|name|json!({"name":name,"dbfield":name,"inputField":name}))
        })
    };
    let scan = |alias: &str, rows: Value| {
        p.write(
            "out.tbl",
            json!({"dimensions":[{"name":"key","dbfield":"K"}],"dataFlow":{"nodes":{
                "a":branch("a.tbl","A",["id","amount"]),
                "b":branch("b.tbl","B",["code","id"]),
                "u":{"type":"Union","alias":"U","inputNodes":["a","b"],"unionMapArray":rows,
                     "fields":[{"name":"key","dbfield":"K","inputNode":alias,"inputField":"id"}]}
            }}}),
        );
        p.build(DB)
    };
    let first = json!({"values":["ID","CODE"],"visible":true});
    let second = json!({"values":["AMOUNT","ID"],"visible":true});
    let hidden = json!({"values":["amount","id"],"visible":false});
    let expected = json!([
        ["field:out.tbl|K", "field:a.tbl|id"],
        ["field:out.tbl|K", "field:b.tbl|code"]
    ]);
    for (alias, rows) in [
        ("A", json!([second, first])),
        ("a", json!([hidden, first])),
        ("A", json!([{"values":["id","id"]}, first])),
    ] {
        let report = scan(alias, rows);
        assert_eq!(p.rows(DB, ORIGINS), expected, "{report}");
    }
    let right_only = json!({"values":[null,"id"]});
    let report = scan("B", json!([second, right_only]));
    assert_eq!(
        p.rows(DB, ORIGINS),
        json!([["field:out.tbl|K", "field:b.tbl|id"]]),
        "{report}"
    );
    for (alias, rows) in [
        ("earlier", json!([first])),
        ("B", json!([second])),
        ("A", json!([{"visible":false,"values":["id","code"]}])),
        ("A", json!([{"values":["id"]}])),
    ] {
        let report = scan(alias, rows);
        assert_eq!(p.rows(DB, ORIGINS), json!([]), "{report}");
        assert!(report.contains(UNRESOLVED), "{report}");
    }
}

/// 映射本身可见时，隐藏的输出列仍然不参与取数。空输入只影响自己的位置。
#[test]
fn union_mapping_preserves_empty_slots_and_obeys_the_output_switch() {
    let p = Project::new("union-slots");
    p.write("a.tbl", table("id"));
    p.write("b.tbl", table("code"));
    for (inputs, values, hidden) in [
        (json!(["a", null, "b"]), json!(["id", null, "code"]), false),
        (json!(["a", "b"]), json!(["id", "code"]), true),
        (json!(["a", "b"]), json!(["id", "missing"]), false),
    ] {
        let gap = inputs[1].is_null();
        p.write("out.tbl", json!({"dimensions":[{"name":"key","dbfield":"K"}],"dataFlow":{"nodes":{
            "a":feed("a.tbl","A","id"),"b":feed("b.tbl","B","code"),
            "u":{"type":"Union","alias":"U","inputNodes":inputs,
                 "unionMapArray":[{"visible":true,"values":values}],
                 "fields":[{"name":"key","dbfield":"K","inputNode":"A","inputField":"id","hidden":hidden}]}
        }}}));
        let report = p.build(DB);
        let expected = if hidden {
            json!([])
        } else if gap {
            json!([
                ["field:out.tbl|K", "field:a.tbl|ID"],
                ["field:out.tbl|K", "field:b.tbl|ID"]
            ])
        } else {
            json!([["field:out.tbl|K", "field:a.tbl|ID"]])
        };
        assert_eq!(p.rows(DB, ORIGINS), expected, "{report}");
        assert_eq!(report.contains(UNRESOLVED), hidden || gap, "{report}");
    }
}

/// 旧格式没有映射表，每个输入独立按名称取列；缺少此列的输入补空值。
#[test]
fn legacy_union_reads_every_matching_branch() {
    let p = Project::new("legacy-union");
    for (file, name) in [("a.tbl", "id"), ("b.tbl", "ID"), ("c.tbl", "other")] {
        p.write(file, table(name));
    }
    for order in [["a", "b", "c"], ["c", "b", "a"]] {
        p.write(
            "out.tbl",
            json!({"dimensions":[{"name":"key","dbfield":"K"}],"dataFlow":{"nodes":{
                "a":feed("a.tbl","A","id"),"b":feed("b.tbl","B","ID"),"c":feed("c.tbl","C","other"),
                "u":{"type":"Union","alias":"U","inputNodes":order,
                     "fields":[{"name":"key","dbfield":"K","inputNode":"A","inputField":"id"}]}
            }}}),
        );
        let report = p.build(DB);
        assert_eq!(
            p.rows(DB, ORIGINS),
            json!([
                ["field:out.tbl|K", "field:a.tbl|ID"],
                ["field:out.tbl|K", "field:b.tbl|ID"]
            ]),
            "{report}"
        );
        assert!(!report.contains(UNRESOLVED), "{report}");
    }
}

/// Join 的旧格式把步骤写在 inputField 里，方括号内的点不能再拆开。
#[test]
fn legacy_join_uses_the_qualified_input_field() {
    let p = Project::new("legacy-join");
    p.write("a.tbl", table("id"));
    p.write("b.tbl", table("id"));
    for (alias, input, separate) in [
        ("B", "B.id", None),
        ("B.side", "[B.side].[id]", None),
        ("B", "id", Some("b")),
    ] {
        p.write("out.tbl",json!({"dimensions":[{"name":"key","dbfield":"K"}],"dataFlow":{"nodes":{
            "a":feed("a.tbl","A","id"),"b":feed("b.tbl",alias,"id"),
            "j":{"type":"Join","alias":"joined","inputNodes":["a","b"],
                 "fields":[{"name":"key","dbfield":"K","inputField":input,"inputNode":separate}]}
        }}}));
        let report = p.build(DB);
        assert_eq!(
            p.rows(DB, ORIGINS),
            json!([["field:out.tbl|K", "field:b.tbl|ID"]]),
            "{report}"
        );
    }
}

/// 没有写 inputField 的普通字段沿用列名。明确失效的字段不能借空字段清单被透传。
#[test]
fn omitted_input_names_and_rejected_fields_are_distinct() {
    let p = Project::new("invalid-field");
    p.write("a.tbl", table("id"));
    for (invalid, original, present) in [
        (false, false, true),
        (true, false, false),
        (true, true, true),
    ] {
        let mut out = table("id");
        out["dataFlow"] = json!({"nodes":{
            "a":feed("a.tbl","A","id"),
            "s":{"type":"Select","alias":"S","inputNodes":["a"],
                 "fields":[{"name":"id","dbfield":"ID","invalid":invalid,"isOriginalFieldInvalid":original}]}
        }});
        p.write("out.tbl", out);
        let report = p.build(DB);
        let expected = if present {
            json!([["field:out.tbl|ID", "field:a.tbl|ID"]])
        } else {
            json!([])
        };
        assert_eq!(p.rows(DB, ORIGINS), expected, "{report}");
        assert_eq!(report.contains(UNRESOLVED), !present, "{report}");
    }
}

/// M5：使用本机分隔符发现子目录时，账本和对象 id 也必须对应。
#[test]
fn nested_table_ids_use_project_paths() {
    let p = Project::new("nested");
    p.write("data/tables/orders.tbl", table("id"));
    p.build(DB);
    assert_eq!(
        p.rows(
            DB,
            "MATCH (n:Node) WHERE n.id = 'model:data/tables/orders.tbl' RETURN n.id"
        ),
        json!([["model:data/tables/orders.tbl"]])
    );
}

/// M6：第二次登记同一物理名的列已分配显示名，不得抢走第一列的 id。
#[test]
fn repeated_column_names_keep_the_original_physical_key() {
    let p = Project::new("period");
    p.write("src.tbl",json!({"dimensions":[{"name":"开始","dbfield":"period"},{"name":"结束","dbfield":"PERIOD"}]}));
    p.write("page.spg", reads("period"));
    p.build(DB);
    assert_eq!(
        p.rows(
            DB,
            "MATCH (a:Node)-[:FieldAlias]->(b:Node) RETURN a.id, b.id"
        ),
        json!([["field:page.spg|model1.period", "field:src.tbl|period"]])
    );
}

/// M7：坏表不影响正常页。
#[test]
fn a_page_can_reference_an_unreadable_table() {
    let p = Project::new("unreadable");
    p.broken_source();
    p.write("page.spg", reads("id"));
    assert!(p.build(DB).contains(PARSE));
    assert_eq!(
        p.rows(
            DB,
            "MATCH (n:Node) WHERE n.id = 'page:page.spg' RETURN n.id"
        ),
        json!([["page:page.spg"]])
    );
}

/// B1：清理旧代不得删除相似库名的活动代。
#[test]
fn generation_cleanup_is_private_to_its_database() {
    let p = Project::new("cleanup");
    let other = "sales.grafeo.candidate-copy.grafeo";
    // 文件名完全符合候选格式，且超过一天，但无归属记录。
    let backup = p.0.join("sales.grafeo.candidate-1-2.grafeo");
    let file = std::fs::File::create(&backup).expect("backup");
    file.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(172800))
        .expect("old backup");
    drop(file);
    p.write("src.tbl", table("id"));
    p.build(other);
    let query = "MATCH (n:Node) RETURN n.id ORDER BY n.id";
    let before = p.rows(other, query);
    for name in ["one", "two", "three"] {
        p.write("src.tbl", table(name));
        p.build(DB);
    }
    assert_eq!(p.rows(other, query), before);
    assert!(backup.is_file());
    // 反向也要成立：清理包含分隔串的库时，只删除它自己的历史代。
    let original = p.rows(DB, query);
    for name in ["four", "five", "six", "seven"] {
        p.write("src.tbl", table(name));
        p.build(other);
    }
    assert_eq!(p.rows(DB, query), original);
}

/// B2：只有合成标记，查询图时不能留下任何 URL 凭据或参数。
#[test]
fn web_api_settings_do_not_persist_credentials() {
    let p = Project::new("url");
    p.write("src.tbl", table("id"));
    p.write("page.spg",page(json!({"id":"model1","modelType":"dwtable","path":"src.tbl"}),json!({
        "id":"button1","type":"button","actions":[
            {"id":"a1","actionType":"webAPI","url":"https://user:DummySecret@example.invalid/a?key=DummyQuery",
             "showSuccessMsg":false,"showErrorMsg":true,"successCondition":"response.ok",
             "params":[{"name":"key","value":"DummyParam"}],
             "headers":{"Authorization":"DummyHeader"}},
            {"id":"a2","actionType":"webAPI","url":"https://example.invalid/b#DummyFragment","enabled":"false"}
        ]})));
    let report = p.build(DB);
    let rows = p.rows(
        DB,
        "MATCH (n:Node) WHERE n.id STARTS WITH 'action:page.spg|' RETURN n.meta",
    );
    assert_eq!(rows.as_array().expect("actions").len(), 2);
    assert!(rows.to_string().contains("https://example.invalid/a"));
    // 提示与成功条件是行为设置，不是凭据，照常留在图里
    for kept in ["showSuccessMsg", "showErrorMsg", "successCondition"] {
        assert!(rows.to_string().contains(kept), "{kept}");
    }
    for text in [
        report,
        rows.to_string(),
        p.rows(DB, "MATCH (:Node)-[r]->(:Node) RETURN r.meta")
            .to_string(),
    ] {
        assert!(!text.contains("Dummy"));
    }
}

/// B3：过滤右侧的表达式参与依赖，普通文字不参与。
#[test]
fn filter_dependencies_include_expressions_on_the_right() {
    let p = Project::new("rhs");
    p.write("src.tbl",json!({"dimensions":[{"name":"amount","dbfield":"amount"},{"name":"threshold","dbfield":"threshold"}]}));
    p.write(
        "page.spg",
        page(
            json!({"id":"model1","modelType":"dwtable","path":"src.tbl","filter":{"clauses":[
                {"leftExp":"model1.amount","operator":">","rightExp":"model1.threshold"},
                {"leftExp":"model1.amount","operator":">","rightValue":"=model1.threshold"},
                {"leftExp":"model1.amount","operator":">","rightValue":"model1.threshold"},
                {"leftExp":"model1.amount","operator":"in","rightValue":[42,"=model1.threshold"]},
                {"leftExp":"model1.amount","operator":"is null","rightExp":"model1.threshold"},
                {"enabled":false,"leftExp":"model1.amount","operator":">","rightExp":"model1.threshold"}
            ]}}),
            json!({"id":"text1","type":"text"}),
        ),
    );
    p.build(DB);
    let rows = p.rows(DB,"MATCH (a:Node)-[:DependsOn]->(b:Node) WHERE b.id = 'field:page.spg|model1.threshold' RETURN a.id ORDER BY a.id");
    assert_eq!(
        rows,
        json!([
            ["cond:page.spg|model1#filter#0#clause"],
            ["cond:page.spg|model1#filter#1#clause"],
            ["cond:page.spg|model1#filter#3#clause"]
        ])
    );
}

/// B4：两个工作树的时间戳都早于建图，同一组路径无法证明文件内容相同。
#[test]
fn different_checkouts_with_old_files_get_a_warning() {
    let p = Project::new("checkout");
    p.write("src.tbl", table("alpha"));
    std::fs::create_dir(p.0.join("other")).expect("other tree");
    std::fs::write(p.0.join("other/src.tbl"), table("beta").to_string()).expect("other table");
    std::thread::sleep(std::time::Duration::from_millis(1500));
    p.build(DB);
    let result = p.run(
        DB,
        &[
            "--project-dir",
            "other",
            "--gql",
            "MATCH (n:Node) RETURN n.id",
        ],
    );
    assert!(result["warnings"].to_string().contains("--build-graph"));
}

/// 用仓库里的两个独立检查器在样例项目副本上核对随机增量与损坏。原生 CLI 测试不依赖 Python。
#[cfg(target_os = "linux")]
#[test]
fn sample_project_survives_updates_and_corruption() {
    if let Err(err) = Command::new("python3").arg("--version").output() {
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
        eprintln!("未安装 python3，跳过仓库脚本");
        return;
    }
    for script in ["tools/graph-update-check.py", "tools/graph-damage-check.py"] {
        let output = Command::new("python3")
            .args([
                script,
                "--binary",
                env!("CARGO_BIN_EXE_metadata-checker"),
                "--project-dir",
                "tests/fixtures/test_project",
                "--rounds",
                "3",
                "--seed",
                "1",
            ])
            .output()
            .expect("run graph checks");
        assert!(
            output.status.success(),
            "{script}\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
