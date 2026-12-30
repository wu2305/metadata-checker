//! 页面里重复的组件、动作和数据源 id。
//!
//! 复制面板、列表列时，平台不会改内部组件的 id，一个页面里因此会有几个 id 相同的组件。
//! 图按 id 建节点，不区分它们就会把几个组件的属性和动作并到一个节点上。

use super::{NON_COMPONENT_CONTAINER_KEYS, is_component_array};
use crate::graph_identity::IdentityError;
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};

const CONTAINER_KEYS: [&str; 4] = ["components", "panels", "steps", "comps"];

/// 存储编号到原始名称。组件与数据源属于不同的命名空间。
#[derive(Default)]
pub(super) struct OriginalIds {
    pub components: HashMap<String, String>,
    pub sources: HashMap<String, String>,
}

/// 让页面里每个组件的 id 唯一：重复的写作 `id@2`、`id@3`，与看板、报表的写法一致。
///
/// 节点编号只管存储，不能决定引用归属。返回改名节点的原始 id，供 PageNames 还原注册顺序。类型带点的组件（`list.column`、
/// `floatpanel.panel`）在平台里的完整 id 是 `<所属组件>.<id>`，不会被单独的 id 引用到，
/// 所以优先留给第一个类型不带点的组件；都带点时留给第一个。
///
/// 页面的数据源、同一组件的动作若有重复 id，同样编号，原 id 留给第一个。
pub(super) fn number_repeated_ids(page: &mut Value) -> OriginalIds {
    let mut originals = OriginalIds::default();
    number_repeated_in(page.get_mut("sources"), |unique, id| {
        originals.sources.insert(unique.to_owned(), id.to_owned());
    });
    let Some(canvas) = page.get_mut("canvas") else {
        return originals;
    };
    let mut occurrences: HashMap<String, Vec<bool>> = HashMap::new();
    visit_components(canvas, &mut |component| {
        number_repeated_in(component.get_mut("actions"), |_, _| {});
        if let Some((id, component_type)) = identity(component) {
            let is_part = component_type.contains('.');
            occurrences.entry(id.to_string()).or_default().push(is_part);
        }
    });
    let taken: HashSet<String> = occurrences.keys().cloned().collect();
    // 每个重复 id：保留原 id 的位置、已遇到几次、下一个可尝试的编号。
    let mut repeated: HashMap<String, (usize, usize, usize)> = occurrences
        .into_iter()
        .filter(|(_, parts)| parts.len() > 1)
        .map(|(id, parts)| {
            let keeper = parts.iter().position(|is_part| !is_part).unwrap_or(0);
            (id, (keeper, 0, 2))
        })
        .collect();
    if repeated.is_empty() {
        return originals;
    }
    visit_components(canvas, &mut |component| {
        let Some((id, _)) = identity(component) else {
            return;
        };
        let Some((keeper, seen, next)) = repeated.get_mut(id) else {
            return;
        };
        *seen += 1;
        if *seen != *keeper + 1 {
            let unique = unused_id(id, &taken, next);
            originals.components.insert(unique.clone(), id.to_owned());
            component.insert("id".to_string(), Value::String(unique));
        }
    });
    originals
}

/// 组件的 id 与类型；缺一个就不是组件。
fn identity(object: &Map<String, Value>) -> Option<(&str, &str)> {
    let text = |key| {
        let value = object.get(key).and_then(Value::as_str);
        value.filter(|text| !text.is_empty())
    };
    Some((text("id")?, text("type")?))
}

/// 最后一个 @ 左侧是原名，右侧是该原名单调递增的编号，所以两个生成的名字绝不会
/// 相同。只要避开原文已用的名字，不必存下新名字，也不必为每次重复从 2 重新试起。
fn unused_id(id: &str, taken: &HashSet<String>, next: &mut usize) -> String {
    loop {
        let candidate = format!("{id}@{next}");
        *next += 1;
        if !taken.contains(&candidate) {
            return candidate;
        }
    }
}

/// 给一个数组里重复的 id 编号，原 id 留给第一个。
fn number_repeated_in(list: Option<&mut Value>, mut renamed: impl FnMut(&str, &str)) {
    let Some(items) = list.and_then(Value::as_array_mut) else {
        return;
    };
    if items.len() < 2 {
        return;
    }
    let ids = items.iter().filter_map(|item| item.get("id")?.as_str());
    let taken: HashSet<String> = ids.map(str::to_string).collect();
    let mut next_numbers = HashMap::new();
    for item in items.iter_mut().filter_map(Value::as_object_mut) {
        let id = item.get("id").and_then(Value::as_str);
        let Some(id) = id.filter(|id| !id.is_empty()) else {
            continue;
        };
        if let Some(next) = next_numbers.get_mut(id) {
            let unique = unused_id(id, &taken, next);
            renamed(&unique, id);
            item.insert("id".to_string(), Value::String(unique));
        } else {
            next_numbers.insert(id.to_owned(), 2);
        }
    }
}

/// 按组件提取的顺序访问画布里的每个对象，组件和装着组件的对象都算。
///
/// 遍历范围与 [`super::extract_components`] 相同，否则编号会落到不建节点的对象上。
fn visit_components(node: &mut Value, visit: &mut impl FnMut(&mut Map<String, Value>)) {
    let Some(object) = node.as_object_mut() else {
        return;
    };
    visit(object);
    for key in CONTAINER_KEYS {
        visit_children(object.get_mut(key), visit);
    }
    for (key, value) in object.iter_mut() {
        if !CONTAINER_KEYS.contains(&key.as_str())
            && !NON_COMPONENT_CONTAINER_KEYS.contains(&key.as_str())
            && is_component_array(value)
        {
            visit_children(Some(value), visit);
        }
    }
}

/// 组件和动作的 id 能否放进节点 id。
///
/// 扫描在写图之前检查：写到一半才发现时，那是一条看不出出处的契约错误。
pub(crate) fn check_ids(page: &Value) -> Result<(), IdentityError> {
    for component in components_by_id(page).values() {
        let id = component.get("id").and_then(Value::as_str);
        let actions = component.get("actions").and_then(Value::as_array);
        let actions = actions.into_iter().flatten();
        let actions = actions.map(|action| action.get("id").and_then(Value::as_str));
        for id in actions.chain([id]) {
            reject_reserved_in_local(id.unwrap_or_default())?;
        }
    }
    Ok(())
}

fn reject_reserved_in_local(id: &str) -> Result<(), IdentityError> {
    if id.is_empty() {
        return Err(IdentityError::EmptySegment { id: id.to_string() });
    }
    if id.contains('|') {
        return Err(IdentityError::ReservedSeparator {
            value: id.to_string(),
        });
    }
    Ok(())
}

/// 画布里的组件，按 id 查；遍历范围与 [`super::extract_components`] 相同，重复的 id 取第一个。
pub(crate) fn components_by_id(page: &Value) -> HashMap<&str, &Map<String, Value>> {
    fn collect<'v>(node: &'v Value, found: &mut HashMap<&'v str, &'v Map<String, Value>>) {
        let Some(object) = node.as_object() else {
            return;
        };
        if let Some((id, _)) = identity(object) {
            found.entry(id).or_insert(object);
        }
        for (key, value) in object {
            let holds_components = CONTAINER_KEYS.contains(&key.as_str())
                || (!NON_COMPONENT_CONTAINER_KEYS.contains(&key.as_str())
                    && is_component_array(value));
            if holds_components {
                for child in value.as_array().into_iter().flatten() {
                    collect(child, found);
                }
            }
        }
    }
    let mut found = HashMap::new();
    if let Some(canvas) = page.get("canvas") {
        collect(canvas, &mut found);
    }
    found
}

fn visit_children(children: Option<&mut Value>, visit: &mut impl FnMut(&mut Map<String, Value>)) {
    for child in children.and_then(Value::as_array_mut).into_iter().flatten() {
        visit_components(child, visit);
    }
}

#[cfg(test)]
mod tests {
    use super::number_repeated_ids;
    use serde_json::json;

    /// 目的：重复的 id 按出现顺序编号，嵌套组件也算在内；已有的 `id@2` 不会被占用。
    #[test]
    fn repeats_are_numbered_in_order() {
        let mut page = json!({"canvas": {"components": [
            {"id": "button1", "type": "button"},
            {"id": "panel1", "type": "panel", "components": [{"id": "button1", "type": "button"}]},
            {"id": "button1@2", "type": "button"},
            {"id": "button1", "type": "button"},
        ]}});
        number_repeated_ids(&mut page);
        assert_eq!(
            page,
            json!({"canvas": {"components": [
                {"id": "button1", "type": "button"},
                {"id": "panel1", "type": "panel", "components": [{"id": "button1@3", "type": "button"}]},
                {"id": "button1@2", "type": "button"},
                {"id": "button1@4", "type": "button"},
            ]}})
        );
    }

    /// 目的：类型带点的部件让出原 id，因为页面里单独写的 id 指的不是它。
    #[test]
    fn a_part_of_another_component_gives_up_the_plain_id() {
        let mut page = json!({"canvas": {"components": [
            {"id": "float1", "type": "floatpanel", "panels": [{"id": "panel1", "type": "floatpanel.panel"}]},
            {"id": "panel1", "type": "panel"},
        ]}});
        number_repeated_ids(&mut page);
        assert_eq!(
            page["canvas"]["components"][0]["panels"][0]["id"],
            "panel1@2"
        );
        assert_eq!(page["canvas"]["components"][1]["id"], "panel1");
    }

    /// 目的：同名的数据源各自保留；动作 id 只要求在所属组件内唯一，不同组件的同名动作不动。
    #[test]
    fn repeated_sources_and_actions_are_numbered() {
        let mut page = json!({
            "sources": [{"id": "model1"}, {"id": "model1"}, {"path": "x.tbl"}],
            "canvas": {"components": [
                {"id": "button1", "type": "button", "actions": [
                    {"id": "action1"}, {"id": "action1@2"}, {"id": "action1"}
                ]},
                {"id": "button2", "type": "button", "actions": [{"id": "action1"}]},
            ]}
        });
        number_repeated_ids(&mut page);
        assert_eq!(
            page,
            json!({
                "sources": [{"id": "model1"}, {"id": "model1@2"}, {"path": "x.tbl"}],
                "canvas": {"components": [
                    {"id": "button1", "type": "button", "actions": [
                        {"id": "action1"}, {"id": "action1@2"}, {"id": "action1@3"}
                    ]},
                    {"id": "button2", "type": "button", "actions": [{"id": "action1"}]},
                ]}
            })
        );
    }

    /// 原文里的数字后缀也可以重复。每个原名独立编号，组件、动作和数据源规则相同。
    #[test]
    fn nested_suffixes_skip_only_reserved_numbers() {
        let ids = ["x", "x", "x@2", "x@2", "x", "x@4", "x@2@2", "x"];
        let items = ids.map(|id| json!({"id":id, "type":"input"}));
        let mut page = json!({"sources":items, "canvas":{"actions":items, "components":items}});
        let originals = number_repeated_ids(&mut page);
        for list in [
            &page["sources"],
            &page["canvas"]["actions"],
            &page["canvas"]["components"],
        ] {
            let numbered: Vec<_> = list
                .as_array()
                .unwrap()
                .iter()
                .map(|item| item["id"].as_str().unwrap())
                .collect();
            assert_eq!(
                numbered,
                ["x", "x@3", "x@2", "x@2@3", "x@5", "x@4", "x@2@2", "x@6"]
            );
        }
        assert_eq!(originals.components["x@2@3"], "x@2");
        assert_eq!(originals.components.len(), 4);
        assert_eq!(originals.sources, originals.components);
    }

    /// 目的：没有重复、没有画布，以及动作等非组件对象同名时都保持原样。
    #[test]
    fn unique_ids_and_other_objects_stay_as_they_are() {
        for original in [
            json!({"params": []}),
            json!({"canvas": {"components": [
                {"id": "a", "type": "button", "actions": [{"id": "a", "type": "x"}]},
                {"id": "b", "type": "button"},
                {"id": "", "type": "button"},
                {"id": "b"},
            ]}}),
        ] {
            let mut page = original.clone();
            number_repeated_ids(&mut page);
            assert_eq!(page, original);
        }
    }
}
