//! 只在开关打开时才起作用的属性。
//!
//! 平台的属性面板用一个开关决定另一个属性是否起作用，例如 `visible` 选「条件」时才读
//! `visibleCondition`。开关拨回去以后，原来填的内容仍留在文件里，但平台不再读它。图只记起作用的
//! 设置，否则「按钮什么时候显示」会得到一个从不执行的条件。
//!
//! 规则取自平台代码：条件类属性由 `compileConditionPropertyExpMacro` 处理，开关的值是
//! `condition` 或 `exp` 时才读表达式；其余属性由各动作、输入组件的处理函数先判断开关。

use serde_json::{Map, Value};

/// 开关的哪些取值算打开。
#[derive(Clone, Copy)]
enum On {
    /// `condition` 或 `exp`；没写开关时用默认值，默认值都不是条件。
    Condition,
    Checked,
    Is(&'static str),
}

/// `(属性, 开关, 打开的取值)`。
const COMPONENT_SWITCHES: [(&str, &str, On); 9] = [
    ("visibleCondition", "visible", On::Condition),
    ("disableCondition", "disable", On::Condition),
    ("defaultPanelCondition", "defaultPanel", On::Condition),
    ("defaultTabCondition", "defaultTab", On::Condition),
    ("defaultStepCondition", "defaultStep", On::Condition),
    ("submitPageCondition", "submitPage", On::Condition),
    ("validExp", "validEnabled", On::Checked),
    ("validMessage", "validEnabled", On::Checked),
    ("maskCondition", "mask", On::Checked),
];

const ACTION_SWITCHES: [(&str, &str, On); 6] = [
    ("conditionExp", "enabled", On::Condition),
    ("confirmMsg", "showConfirmDialog", On::Checked),
    ("insertFieldValues", "insertOrUpdate", On::Checked),
    ("responseToVarName", "setResponseToVar", On::Checked),
    ("responseToVarNames", "setResponseToVar", On::Checked),
    ("compValues", "setCompValue", On::Checked),
];

/// 没有值的组件：平台不编译它们的 `exp` 和 `value`。文件里有时留着，是组件由别的类型改来的。
const WITHOUT_VALUE: [&str; 4] = ["canvas", "panel", "list", "dialog"];

/// 平台动作对范围做严格比较。省略时由属性定义填入默认值；未知枚举不会进入默认分支。
pub(crate) fn invalid_form_range(kind: &str, range: &str) -> bool {
    let form = matches!(
        kind,
        "submitData" | "validateForm" | "resetData" | "newData" | "loadData"
    );
    form && !matches!(range, "default" | "page" | "dialog" | "component")
        && !(range == "dataset" && matches!(kind, "submitData" | "resetData"))
        && !(range == "primaryKey" && kind == "resetData")
}

/// 每种动作只读自己的范围开关。切换动作类型时另一套旧设置可能还在。
fn action_settings(object: &mut Map<String, Value>) {
    let kind = object.get("actionType").and_then(Value::as_str);
    let submit = matches!(
        kind,
        Some("resetData" | "submitData" | "newData" | "loadData" | "validateData" | "validateForm")
    );
    let default_scope = submit && kind != Some("validateData");
    let row_action = matches!(kind, Some("copyDataTo" | "updateData" | "deleteData"));
    let deleting = kind == Some("deleteData");
    let draft_submit = kind == Some("submitData") && On::Checked.matches(object.get("saveDraft"));
    let draft_copy =
        kind == Some("copyDataTo") && object.get("saveDraft") == Some(&Value::Bool(true));
    let range = object.get(if submit { "submitRange" } else { "dataRange" });
    let invalid = range
        .and_then(Value::as_str)
        .is_some_and(|value| invalid_form_range(kind.unwrap_or_default(), value));
    let by_key = !invalid && On::Is("primaryKey").matches(range);
    // loadData 同时使用两个范围，先按 dataRange 选来源行，再按 submitRange 重算表单。
    let unused_selector = if default_scope {
        kind != Some("loadData")
            || !matches!(
                object.get("dataRange").and_then(Value::as_str),
                Some("checked" | "highlight")
            )
    } else {
        row_action
            && matches!(
                range.and_then(Value::as_str),
                None | Some("currentRow" | "resultset" | "primaryKey" | "all")
            )
    };
    if invalid {
        object.remove("submitComponent");
        object.remove("dataSet");
    } else if submit {
        match range.and_then(Value::as_str) {
            // BI 暂存只对选中的组件调用 collectDraft；按数据集提交时组件集合为空。
            Some("dataset") if draft_submit => {
                object.remove("submitComponent");
                object.remove("dataSet");
            }
            Some("dataset" | "primaryKey") => {
                object.remove("submitComponent");
            }
            Some("component") => {
                object.remove("dataSet");
            }
            Some("page" | "dialog" | "default") => {
                object.remove("submitComponent");
                object.remove("dataSet");
            }
            None if default_scope => {
                object.remove("submitComponent");
                object.remove("dataSet");
            }
            _ => {}
        }
    }
    // 脱离勾选/高亮范围后，旧的行组件不再参与取数。删除只针对行，不对列赋值。
    if unused_selector {
        object.remove("dataComponent");
    }
    if deleting {
        object.remove("fieldValues");
        object.remove("insertFieldValues");
    }
    if !by_key {
        object.remove("primaryKeyFieldValues");
    }
    if draft_copy && object.get("moreFields") != Some(&Value::Bool(true)) {
        object.remove("fieldValues");
    }
    retain_switched_on(object, &ACTION_SWITCHES);
}

impl On {
    fn matches(self, switch: Option<&Value>) -> bool {
        match self {
            Self::Condition => {
                matches!(switch.and_then(Value::as_str), Some("condition" | "exp"))
            }
            Self::Checked => match switch {
                Some(Value::Bool(checked)) => *checked,
                Some(Value::String(text)) => text == "true",
                _ => false,
            },
            Self::Is(expected) => switch.and_then(Value::as_str) == Some(expected),
        }
    }
}

/// 从画布里去掉开关没有打开的属性。只删对象的键，数组不变，所以其余内容的位置不变。
pub(crate) fn remove_switched_off(page: &mut Value) {
    if let Some(canvas) = page.get_mut("canvas") {
        visit(canvas, "");
    }
}

fn visit(value: &mut Value, key: &str) {
    match value {
        Value::Array(items) => items.iter_mut().for_each(|item| visit(item, key)),
        Value::Object(object) => {
            if key == "actions" {
                action_settings(object);
            } else if object.get("id").is_some_and(Value::is_string)
                && object.get("type").is_some_and(Value::is_string)
            {
                retain_switched_on(object, &COMPONENT_SWITCHES);
                let kind = object.get("type").and_then(Value::as_str);
                let without_value = kind.is_some_and(|kind| WITHOUT_VALUE.contains(&kind));
                // BI 只给输入组件编译通用提交列。按钮与文本仍能有值，改型后遗留的
                // submitField 却不能让它们参加写入、校验或重算。保留未知扩展的绑定。
                if without_value || matches!(kind, Some("button" | "text")) {
                    object.remove("submitField");
                }
                if without_value {
                    object.remove("exp");
                    object.remove("value");
                }
            }
            for (name, child) in object.iter_mut() {
                visit(child, name);
            }
        }
        _ => {}
    }
}

fn retain_switched_on(object: &mut Map<String, Value>, switches: &[(&str, &str, On)]) {
    for (name, switch, on) in switches {
        if object.contains_key(*name) && !on.matches(object.get(*switch)) {
            object.remove(*name);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::remove_switched_off;
    use serde_json::json;

    fn kept(component: serde_json::Value) -> serde_json::Value {
        let mut page = json!({"canvas": {"components": [component]}});
        remove_switched_off(&mut page);
        page["canvas"]["components"][0].take()
    }

    /// 目的：条件只在开关选「条件」时保留；没写开关等于默认值，条件不起作用。
    #[test]
    fn conditions_need_their_switch() {
        for (switch, expected) in [
            (json!("condition"), true),
            (json!("exp"), true),
            (json!("true"), false),
            (json!("false"), false),
            (json!(null), false),
        ] {
            let component = kept(json!({
                "id": "b", "type": "button", "visible": switch, "visibleCondition": "a=1",
                "disable": switch, "disableCondition": "a=2",
            }));
            assert_eq!(component.get("visibleCondition").is_some(), expected);
            assert_eq!(component.get("disableCondition").is_some(), expected);
        }
        let component = kept(json!({"id": "b", "type": "button", "visibleCondition": "a=1"}));
        assert_eq!(component, json!({"id": "b", "type": "button"}));
    }

    /// 目的：动作里没有启用的确认提示、主键条件、返回值参数不保留。
    #[test]
    fn action_settings_need_their_switch() {
        let action = json!({
            "id": "a", "actionType": "updateData", "conditionExp": "x=1", "confirmMsg": "?",
            "responseToVarName": "param1", "primaryKeyFieldValues": [{"name": "id"}],
        });
        let mut on = action.clone();
        on["enabled"] = json!("condition");
        on["showConfirmDialog"] = json!(true);
        on["setResponseToVar"] = json!(true);
        on["dataRange"] = json!("primaryKey");
        let component = kept(json!({"id": "b", "type": "button", "actions": [action, on]}));
        assert_eq!(
            component["actions"][0],
            json!({"id": "a", "actionType": "updateData"})
        );
        assert_eq!(component["actions"][1], on);

        let by_range = json!({
            "id": "a", "actionType": "submitData", "submitRange": "primaryKey",
            "primaryKeyFieldValues": [{"name": "id"}],
        });
        let mut reset = by_range.clone();
        reset["actionType"] = json!("resetData");
        let component = kept(json!({"id":"b","type":"button","actions":[by_range,reset]}));
        assert_eq!(
            component["actions"][0],
            json!({"id":"a","actionType":"submitData","submitRange":"primaryKey"})
        );
        assert_eq!(component["actions"][1], reset);
    }

    /// 容器自己的旧设置不影响子输入，文本和按钮仍然可以使用值表达式。
    #[test]
    fn stale_submit_fields_do_not_turn_display_widgets_into_inputs() {
        let child = json!({"id":"x","type":"input","submitField":"s.id"});
        for kind in [
            "panel", "canvas", "dialog", "list", "button", "text", "custom",
        ] {
            let widget = kept(json!({
                "id":"p","type":kind,"submitField":"s.id","exp":"a","components":[child]
            }));
            assert_eq!(widget.get("submitField").is_some(), kind == "custom");
            assert_eq!(
                widget.get("exp").is_some(),
                matches!(kind, "button" | "text" | "custom")
            );
            assert_eq!(widget["components"][0], child);
        }
    }

    /// 目的：只有组件和动作按这张表处理，同名的其他内容不动。
    #[test]
    fn other_objects_are_untouched() {
        let style = json!({"visibleCondition": "a=1", "caption": "x"});
        let component = kept(json!({"id": "b", "type": "button", "marks": [style]}));
        assert_eq!(component["marks"][0], style);
    }
}
