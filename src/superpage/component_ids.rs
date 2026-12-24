//! 页面里重复的组件 id。
//!
//! 复制面板、列表列时，平台不会改内部组件的 id，一个页面里因此会有几个 id 相同的组件。
//! 图按 id 建节点，不区分它们就会把几个组件的属性和动作并到一个节点上。

use super::{NON_COMPONENT_CONTAINER_KEYS, is_component_array};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};

const CONTAINER_KEYS: [&str; 4] = ["components", "panels", "steps", "comps"];

/// 让页面里每个组件的 id 唯一：重复的写作 `id@2`、`id@3`，与看板、报表的写法一致。
///
/// 原 id 留给页面里按 id 引用时指的那一个。类型带点的组件（`list.column`、
/// `floatpanel.panel`）在平台里的完整 id 是 `<所属组件>.<id>`，不会被单独的 id 引用到，
/// 所以优先留给第一个类型不带点的组件；都带点时留给第一个。
pub(super) fn number_repeated_ids(page: &mut Value) {
    let Some(canvas) = page.get_mut("canvas") else {
        return;
    };
    let mut occurrences: HashMap<String, Vec<bool>> = HashMap::new();
    visit_components(canvas, &mut |id, component_type| {
        let is_part = component_type.contains('.');
        occurrences.entry(id.to_string()).or_default().push(is_part);
        None
    });
    let mut taken: HashSet<String> = occurrences.keys().cloned().collect();
    // 每个重复 id：保留原 id 的是第几次出现，以及已经遇到几次
    let mut repeated: HashMap<String, (usize, usize)> = occurrences
        .into_iter()
        .filter(|(_, parts)| parts.len() > 1)
        .map(|(id, parts)| {
            let keeper = parts.iter().position(|is_part| !is_part).unwrap_or(0);
            (id, (keeper, 0))
        })
        .collect();
    if repeated.is_empty() {
        return;
    }
    visit_components(canvas, &mut |id, _| {
        let (keeper, seen) = repeated.get_mut(id)?;
        *seen += 1;
        if *seen == *keeper + 1 {
            return None;
        }
        (2..)
            .map(|number| format!("{id}@{number}"))
            .find(|unique| taken.insert(unique.clone()))
    });
}

/// 按组件提取的顺序访问每个组件；`rename` 返回新 id 时写回。
///
/// 遍历范围与 [`super::extract_components`] 相同，否则编号会落到不建节点的对象上。
fn visit_components(node: &mut Value, rename: &mut impl FnMut(&str, &str) -> Option<String>) {
    let Some(object) = node.as_object_mut() else {
        return;
    };
    let text = |object: &Map<String, Value>, key: &str| {
        let value = object.get(key).and_then(Value::as_str);
        value.filter(|text| !text.is_empty()).map(str::to_string)
    };
    if let (Some(id), Some(component_type)) = (text(object, "id"), text(object, "type"))
        && let Some(unique) = rename(&id, &component_type)
    {
        object.insert("id".to_string(), Value::String(unique));
    }
    for key in CONTAINER_KEYS {
        visit_children(object.get_mut(key), rename);
    }
    for (key, value) in object.iter_mut() {
        if !CONTAINER_KEYS.contains(&key.as_str())
            && !NON_COMPONENT_CONTAINER_KEYS.contains(&key.as_str())
            && is_component_array(value)
        {
            visit_children(Some(value), rename);
        }
    }
}

fn visit_children(
    children: Option<&mut Value>,
    rename: &mut impl FnMut(&str, &str) -> Option<String>,
) {
    for child in children.and_then(Value::as_array_mut).into_iter().flatten() {
        visit_components(child, rename);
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
