//! 源文件里不成形的内容：该是文字的地方放了列表，组件没有 id，等等。
//!
//! 平台保存的文件不会这样，手改或由脚本生成的会。扫描器写出违反契约的图时，用它判断是谁的
//! 问题：文件本身不成形，就只跳过这个文件并报告；文件没有毛病，那是扫描器的错误，必须中止。

use crate::graph::NodeType;
use crate::graph_schema::{MetaKeySchema, schema};
use crate::superpage::NON_COMPONENT_CONTAINER_KEYS;
use serde_json::{Map, Value};
use std::collections::HashSet;

/// 值必须是文字的属性。
const TEXTS: [&str; 23] = [
    "actionType",
    "alias",
    "conditionExp",
    "dbTableName",
    "dbfield",
    "defaultDatasource",
    "dimensionPath",
    "disableCondition",
    "exp",
    "id",
    "inputField",
    "joinType",
    "leftExp",
    "modelType",
    "originalField",
    "originalNode",
    "responseToVarName",
    "submitField",
    "triggerType",
    "type",
    "validExp",
    "visibleCondition",
    "waitPrev",
];

/// 值必须是对象列表的属性；第二项说明其中每个对象是否必须有 `id`。
const LISTS: [(&str, bool); 13] = [
    ("actions", true),
    ("clauses", false),
    ("comps", true),
    ("components", true),
    ("customFields", false),
    ("dimensions", false),
    ("fieldValues", false),
    ("measures", false),
    ("panels", true),
    ("parameters", false),
    ("params", false),
    ("sources", true),
    ("steps", false),
];

/// 第一处不成形的内容，形如 `canvas.components[2].id: expected text, found a list`。
pub(super) fn first_problem(content: &Value) -> Option<String> {
    let definition_keys = schema().node_row(&NodeType::Field)?.meta_keys;
    find("", content, definition_keys)
}

fn find(path: &str, value: &Value, definition_keys: &[MetaKeySchema]) -> Option<String> {
    match value {
        Value::Object(object) => {
            let own = object
                .iter()
                .find_map(|(key, value)| wrong_value(path, key, value, definition_keys));
            own.or_else(|| {
                object
                    .iter()
                    .find_map(|(key, value)| find(&join(path, key), value, definition_keys))
            })
        }
        Value::Array(items) => {
            let mut inside = items.iter().enumerate();
            inside
                .find_map(|(index, item)| find(&format!("{path}[{index}]"), item, definition_keys))
                .or_else(|| nameless_component(path, items))
        }
        _ => None,
    }
}

fn wrong_value(
    path: &str,
    key: &str,
    value: &Value,
    definition_keys: &[MetaKeySchema],
) -> Option<String> {
    // 数据流节点以使用者起的名称为键，名称可以恰好叫 `dimensions`
    if path.ends_with(".nodes") {
        return None;
    }
    let place = join(path, key);
    let is_text = |value: &Value| value.is_string() || value.is_null();
    if TEXTS.contains(&key) && !is_text(value) {
        return Some(format!("{place}: expected text, found {}", kind(value)));
    }
    if let Some((_, needs_id)) = LISTS.iter().find(|(name, _)| *name == key) {
        let items = match value {
            Value::Array(items) => items,
            Value::Null => return None,
            other => return Some(format!("{place}: expected a list, found {}", kind(other))),
        };
        let named_twice = match key {
            "actions" => repeated_action(&place, items),
            "customFields" => repeated_column(&place, items),
            _ => None,
        };
        if named_twice.is_some() {
            return named_twice;
        }
        return items.iter().enumerate().find_map(|(index, item)| {
            let place = format!("{place}[{index}]");
            let Value::Object(item) = item else {
                return Some(format!("{place}: expected an object, found {}", kind(item)));
            };
            if *needs_id && !has_id(item) {
                return Some(format!("{place}: has no usable id"));
            }
            is_column_list(key)
                .then(|| wrong_definition(&place, item, definition_keys))
                .flatten()
        });
    }
    None
}

/// 一列组件里有一个没有 id 或类型。整列都会因此不被当成组件，里面的动作找不到主人。
fn nameless_component(path: &str, items: &[Value]) -> Option<String> {
    let is_component = |item: &Value| {
        let is_text = |key| {
            let text = item.get(key).and_then(Value::as_str);
            text.is_some_and(|text| !text.is_empty())
        };
        is_text("id") && is_text("type")
    };
    let key = path.rsplit('.').next().unwrap_or(path);
    if NON_COMPONENT_CONTAINER_KEYS.contains(&key) || !items.iter().any(is_component) {
        return None;
    }
    let index = items.iter().position(|item| !is_component(item))?;
    Some(format!(
        "{path}[{index}]: a component without an id or a type"
    ))
}

fn has_id(item: &Map<String, Value>) -> bool {
    let id = item.get("id").and_then(Value::as_str).unwrap_or_default();
    !id.trim().is_empty() && !id.contains('|')
}

/// 一个组件的动作以 id 为身份。
fn repeated_action(path: &str, actions: &[Value]) -> Option<String> {
    let mut ids = HashSet::new();
    let is_repeated = |action: &Value| {
        let id = action.get("id").and_then(Value::as_str);
        id.is_some_and(|id| !ids.insert(id.to_string()))
    };
    let index = actions.iter().position(is_repeated)?;
    Some(format!("{path}[{index}]: its id is used twice"))
}

/// 数据源的自定义字段以列名为身份：重名，或名称里有保留字符时，说不清指的是哪一个。
fn repeated_column(path: &str, fields: &[Value]) -> Option<String> {
    let mut names = HashSet::new();
    fields.iter().enumerate().find_map(|(index, field)| {
        let text = |key: &str| field.get(key)?.as_str().filter(|text| !text.is_empty());
        let name = text("dbfield").or_else(|| text("name"))?;
        let is_usable = names.insert(name) && !name.contains('|');
        (!is_usable).then(|| format!("{path}[{index}]: {name} is used twice or holds a '|'"))
    })
}

fn is_column_list(key: &str) -> bool {
    matches!(key, "dimensions" | "measures" | "parameters")
}

fn wrong_definition(
    path: &str,
    column: &Map<String, Value>,
    definition_keys: &[MetaKeySchema],
) -> Option<String> {
    definition_keys.iter().find_map(|declared| {
        let mut value = column.get(declared.name)?.clone();
        if declared.name == "length" {
            crate::tbl_single::read_length(&mut value);
        }
        let value = &value;
        let is_allowed =
            declared.value_type.accepts(value) || (declared.nullable && value.is_null());
        (!is_allowed).then(|| {
            format!(
                "{}: expected {}, found {}",
                join(path, declared.name),
                declared.value_type.as_str(),
                kind(value)
            )
        })
    })
}

fn join(path: &str, key: &str) -> String {
    match path.is_empty() {
        true => key.to_string(),
        false => format!("{path}.{key}"),
    }
}

fn kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "true or false",
        Value::Number(_) => "a number",
        Value::String(_) => "text",
        Value::Array(_) => "a list",
        Value::Object(_) => "an object",
    }
}

#[cfg(test)]
mod tests {
    use super::first_problem;
    use serde_json::{Value, json};

    fn page(button: Value) -> Value {
        json!({"canvas": {"components": [{"id": "input1", "type": "input"}, button]}})
    }

    #[test]
    fn a_page_as_the_platform_saves_it_has_no_problem() {
        let button = json!({
            "id": "button1", "type": "button", "visible": "condition", "visibleCondition": null,
            "actions": [{"id": "action1", "params": null}, {"id": "action2"}],
        });
        assert_eq!(first_problem(&page(button)), None);
    }

    #[test]
    fn a_table_as_the_platform_saves_it_has_no_problem() {
        let table = json!({
            "measures": null,
            "dimensions": [{"name": "金额", "length": "32"}, {"name": "备注", "length": null}],
            "dataFlow": {"nodes": {"dimensions": {"type": "Table"}}},
        });
        assert_eq!(first_problem(&table), None);
    }

    #[test]
    fn the_place_of_a_problem_is_named() {
        let place = "canvas.components[1]";
        let cases = [
            (
                json!({"type": "button"}),
                format!("{place}: has no usable id"),
            ),
            (
                json!({"id": "a|b", "type": "button"}),
                format!("{place}: has no usable id"),
            ),
            (
                json!({"id": "button1", "type": ["button"]}),
                format!("{place}.type: expected text, found a list"),
            ),
            (
                json!({"id": "button1", "type": ""}),
                "canvas.components[1]: a component without an id or a type".to_string(),
            ),
            (
                json!({"id": "button1", "type": "button", "actions": {"id": "action1"}}),
                format!("{place}.actions: expected a list, found an object"),
            ),
            (
                json!({"id": "button1", "type": "button", "actions": [{"id": "x"}, {"id": "x"}]}),
                format!("{place}.actions[1]: its id is used twice"),
            ),
        ];
        for (button, expected) in cases {
            assert_eq!(first_problem(&page(button)), Some(expected));
        }
    }

    #[test]
    fn column_definitions_follow_the_contract_of_the_graph() {
        let table = json!({"dimensions": [{"name": "金额", "hidden": "yes"}]});
        let problem = first_problem(&table).expect("hidden is true or false");
        assert!(
            problem.starts_with("dimensions[0].hidden: expected"),
            "{problem}"
        );

        let fields = json!([{"name": "合计"}, {"name": "合计"}]);
        let page = json!({"sources": [{"id": "model1", "customFields": fields}]});
        let problem = first_problem(&page).expect("two fields share a name");
        assert!(
            problem.starts_with("sources[0].customFields[1]"),
            "{problem}"
        );
    }
}
