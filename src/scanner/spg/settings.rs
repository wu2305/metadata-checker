//! 组件和动作自己的设置：标题、选项、必填、提示文字，更新动作作用于哪些行……
//!
//! 主流程从固定的属性表取表达式；这里从原文补上不是表达式、但回答「页面上写着什么、按钮会做
//! 什么」离不开的内容。

use super::{PageScope, SubmitFields, add_edge_with_meta, add_own_param, add_page_param};
use crate::graph::EdgeType;
use crate::graph_store::GraphWriteStore;
use crate::superpage::SpgComponent;
use anyhow::Result;
use serde_json::{Map, Value, json};
use std::collections::HashMap;

type Object = Map<String, Value>;

/// 按原样记进 `properties` 的文字属性。
const COMPONENT_TEXTS: [&str; 6] = [
    "defaultPanel",
    "defaultStep",
    "defaultTab",
    "disable",
    "name",
    "validMessage",
];

/// 不进 `settings` 的动作属性：节点的其他键或边已经说明的，以及只管外观的。
const ACTION_KEYS_ELSEWHERE: [&str; 12] = [
    "actionType",
    "condition",
    "conditionExp",
    "data",
    "enabled",
    "height",
    "id",
    "name",
    "triggerType",
    "waitPrev",
    "waitStatus",
    "width",
];

/// 页面原文里的组件，按图里的组件 id 查。
pub(super) struct PageSettings<'v> {
    components: HashMap<&'v str, &'v Object>,
}

impl<'v> PageSettings<'v> {
    pub fn new(page: &'v Value) -> Self {
        Self {
            components: crate::superpage::components_by_id(page),
        }
    }

    /// 只排除字面布尔 false。运行时才有值的表达式仍作为可能的提交路径。
    pub(super) fn blocks_draft(&self, id: &str) -> bool {
        self.components
            .get(id)
            .and_then(|node| node.get("submitCondition"))
            == Some(&Value::Bool(false))
    }

    /// collectInvalidMessage 对字面隐藏的组件和子树不校验。条件表达式可能在运行时为真。
    pub(super) fn hides_from_validation(&self, id: &str) -> bool {
        let visible = self.components.get(id).and_then(|c| c.get("visible"));
        matches!(visible, Some(Value::Bool(false)))
            || visible.and_then(Value::as_str) == Some("false")
    }

    /// SubmitDataActionHandler 默认先校验，明确关闭时才省略。
    pub(super) fn validates_before_submit(&self, component: &str, index: usize) -> bool {
        self.action(component, index)
            .and_then(|a| a.get("validateData"))
            != Some(&Value::Bool(false))
    }

    /// 重算表单时未传组件列表时计算器会选画布。显式空数组或空字符串都不能走这个分支。
    pub(super) fn missing_form_components(&self, component: &str, index: usize) -> bool {
        self.action(component, index)
            .is_some_and(|a| a.get("submitComponent").is_none_or(Value::is_null))
    }

    /// 把组件原文里的设置补进节点的 `meta`。
    pub fn describe_component(&self, id: &str, meta: &mut Value) {
        let Some(component) = self.components.get(id) else {
            return;
        };
        let text = |key: &str| component.get(key).and_then(Value::as_str);
        let texts = COMPONENT_TEXTS.iter().map(|key| (*key, text(key)));
        let title = component.get("title").and_then(|title| title.get("value"));
        for (key, value) in texts.chain([("title", title.and_then(Value::as_str))]) {
            if let Some(value) = value.filter(|value| !value.is_empty()) {
                meta["properties"][key] = json!(value);
            }
        }
        if component.get("notNull") == Some(&Value::Bool(true)) {
            meta["properties"]["notNull"] = json!("true");
        }
        if let Some(parts) = component
            .get("value")
            .and_then(|value| value.get("richtext"))
        {
            let parts = parts.as_array().into_iter().flatten();
            let text: String = parts
                .filter_map(|part| part.get("text")?.as_str())
                .collect();
            if !text.is_empty() {
                meta["properties"]["value"] = json!(text);
            }
        }
        if let Some(options @ Value::Array(items)) = component.get("options")
            && !items.is_empty()
        {
            meta["options"] = options.clone();
        }
    }

    fn action(&self, component: &str, index: usize) -> Option<&'v Object> {
        let component = self.components.get(component)?;
        component.get("actions")?.get(index)?.as_object()
    }

    /// 动作节点的 `settings`，沿用文件里的键名；没有可记的设置时为空。
    pub fn of_action(&self, component: &str, index: usize) -> Option<Value> {
        let action = self.action(component, index)?;
        let kind = action.get("actionType").and_then(Value::as_str);
        let kind = kind.unwrap_or_default();
        let is_elsewhere = |key: &str| match key {
            // 调用接口和脚本时传的值里可能有密钥；设置参数的值已在边上
            "params" => kind != "showDialog",
            "fieldValues" => matches!(kind, "updateData" | "insertData"),
            _ => ACTION_KEYS_ELSEWHERE.contains(&key),
        };
        let mut settings: Object = action
            .iter()
            .filter(|(key, value)| !value.is_null() && !is_elsewhere(key))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        if kind == "webAPI" {
            // 请求头、请求体和未知扩展字段也可能携带凭据，只保存可展示的行为设置。
            settings.retain(|key, _| {
                matches!(
                    key.as_str(),
                    "setResponseToVar"
                        | "responseToVarName"
                        | "showConfirmDialog"
                        | "confirmMsg"
                        | "successMsg"
                        | "errorMsg"
                        | "showSuccessMsg"
                        | "showErrorMsg"
                        | "successCondition"
                        | "closeWhenSuccess"
                )
            });
            // WebAPIActionHandler 在判断成功条件后才按开关显示提示。只过滤展示设置，
            // 不改原始动作，避免把消息表达式的求值与是否显示混为一谈。
            for (switch, message, default) in [
                ("showSuccessMsg", "successMsg", true),
                ("showErrorMsg", "errorMsg", false),
            ] {
                let enabled = match action.get(switch) {
                    Some(Value::Bool(value)) => *value,
                    Some(Value::String(value)) => value == "true",
                    _ => default,
                };
                if !enabled {
                    settings.remove(message);
                }
            }
            // 成功时默认关闭所在弹窗，和是否显示成功提示无关。
            settings.entry("closeWhenSuccess").or_insert(json!(true));
            if let Some(url) = action.get("url").and_then(Value::as_str) {
                settings.insert(
                    "url".to_string(),
                    json!(crate::scripts::public_api_url(url)),
                );
            }
        }
        // 没写时平台用的默认值；不写出来，「改一行」看起来就像没有说明
        let default = match kind {
            "updateData" | "deleteData" => Some(("dataRange", "currentRow")),
            "refreshModels" => Some(("models", "all")),
            _ => None,
        };
        if let Some((key, value)) = default {
            settings.entry(key).or_insert(json!(value));
        }
        (!settings.is_empty()).then_some(Value::Object(settings))
    }

    /// 接口的返回值、识别出的内容写到哪些参数和组件。
    pub fn link_results(
        &self,
        graph: &mut dyn GraphWriteStore,
        (component, index): (&str, usize),
        action_id: &str,
        scope: &PageScope<'_>,
    ) -> Result<()> {
        let Some(action) = self.action(component, index) else {
            return Ok(());
        };
        if let Some(name) = action.get("responseToVarName").and_then(Value::as_str) {
            let place = ("responseToVarName", "response", "response");
            self.link_result(graph, action_id, name, place, scope)?;
        }
        for key in ["responseToVarNames", "compValues"] {
            for target in action
                .get(key)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let text = |key: &str| target.get(key).and_then(Value::as_str);
                let (Some(name), Some(value)) = (text("name"), text("value")) else {
                    continue;
                };
                let source = match text("type") {
                    Some("field") => "recognised field",
                    _ => "expression",
                };
                self.link_result(graph, action_id, name, (key, value, source), scope)?;
            }
        }
        Ok(())
    }

    /// 平台先按组件找名称，再按参数找；都没有时什么也不写，由扫描诊断报告。
    fn link_result(
        &self,
        graph: &mut dyn GraphWriteStore,
        action_id: &str,
        name: &str,
        (key, value, value_source): (&str, &str, &str),
        scope: &PageScope<'_>,
    ) -> Result<()> {
        let mut meta = json!({
            "actor_kind": "action",
            "source_field": key,
            "source_expr": value,
            "value_source": value_source,
        });
        if key != "responseToVarName" && self.components.contains_key(name) {
            meta["operation"] = json!("ActionControlsComponent");
            let target = format!("comp:{}|{name}", scope.page);
            let edge = EdgeType::ActionControlsComponent;
            return add_edge_with_meta(graph, action_id, &target, edge, None, Some(meta));
        }
        let Some(param) = scope.declared_param(name) else {
            return Ok(());
        };
        meta["operation"] = json!("ActionSetsParam");
        meta["target_field"] = json!(param.name);
        let target = add_own_param(graph, scope, &param.id)?;
        let (edge, value) = (EdgeType::ActionSetsParam, Some(value.to_string()));
        add_edge_with_meta(graph, action_id, &target, edge, value, Some(meta))
    }

    /// 内嵌页面时传给它的参数。
    pub fn link_embed_params(
        &self,
        graph: &mut dyn GraphWriteStore,
        (component, component_id): (&str, &str),
        target_page: &str,
    ) -> Result<()> {
        let component = self.components.get(component);
        let params = component.and_then(|component| component.get("params")?.as_array());
        for param in params.into_iter().flatten() {
            let text = |key: &str| param.get(key).and_then(Value::as_str);
            let Some(name) = text("name").filter(|name| !name.is_empty()) else {
                continue;
            };
            let value = text("value").unwrap_or_default();
            let target = add_page_param(graph, target_page, name)?;
            let meta = json!({
                "actor_kind": "component",
                "operation": "PassesParam",
                "target_field": name,
                "source_expr": value,
            });
            let (edge, value) = (EdgeType::PassesParam, Some(value.to_string()));
            add_edge_with_meta(graph, component_id, &target, edge, value, Some(meta))?;
        }
        Ok(())
    }
}

/// `closeDialog` 关掉的对话框：按钮外面最近的一层。
///
/// 按钮不在对话框里时，关掉的是把本页打开成对话框的那一层，本页说不出是哪一个。
pub(super) fn closed_dialog<'a>(
    host: &SpgComponent,
    components: &SubmitFields<'a>,
) -> Option<&'a SpgComponent> {
    let mut around = components.with_ancestors(&host.id);
    around.find(|component| component.component_type == "dialog")
}

/// `refreshModels` 刷新的数据源；没有选时平台刷新全部。
pub(super) fn refreshed_sources<'v>(
    settings: &PageSettings<'v>,
    (component, index): (&str, usize),
    all: impl Iterator<Item = &'v str>,
) -> Vec<&'v str> {
    let models = settings
        .action(component, index)
        .and_then(|action| action.get("models"));
    let chosen: Vec<&str> = match models {
        Some(Value::String(model)) => vec![model],
        Some(Value::Array(models)) => models.iter().filter_map(Value::as_str).collect(),
        // 没写时是默认值「全部」
        _ => vec!["all"],
    };
    if chosen.first() == Some(&"all") {
        return all.collect();
    }
    chosen
}

/// 多个过滤条件之间是「或」的数据源；没有写明时是「且」。
pub(super) fn is_alternative(page: &Value, source: &str) -> bool {
    let sources = page.get("sources").and_then(Value::as_array);
    let source = sources
        .into_iter()
        .flatten()
        .find(|declared| declared.get("id").and_then(Value::as_str) == Some(source));
    let filter = source.and_then(|source| source.get("filter"));
    filter.is_some_and(|filter| {
        let clauses = filter.get("clauses").and_then(Value::as_array);
        filter.get("matchAll") == Some(&Value::Bool(false))
            && clauses.is_some_and(|clauses| clauses.len() > 1)
    })
}
