use serde::{Deserialize, Deserializer};
use serde_json::{self, Value};

// 平台读页面时不检查类型：手改过或由脚本生成的文件里，文字属性可能是数字，开关可能是
// "true"，空列表可能是 null。这些写法意思明确，照平台的读法接受；对象写进文字属性之类
// 说不清意思的仍然报错。

fn optional_text<'de, D: Deserializer<'de>>(source: D) -> Result<Option<String>, D::Error> {
    match Value::deserialize(source)? {
        Value::Null => Ok(None),
        Value::String(text) => Ok(Some(text)),
        value @ (Value::Bool(_) | Value::Number(_)) => Ok(Some(value.to_string())),
        value => Err(unexpected("text", &value)),
    }
}

fn text<'de, D: Deserializer<'de>>(source: D) -> Result<String, D::Error> {
    optional_text(source).map(Option::unwrap_or_default)
}

fn texts<'de, D: Deserializer<'de>>(source: D) -> Result<Vec<String>, D::Error> {
    match Value::deserialize(source)? {
        Value::Null => Ok(Vec::new()),
        Value::String(text) if text.is_empty() => Ok(Vec::new()),
        Value::String(text) => Ok(vec![text]),
        Value::Array(items) => {
            let items = items.into_iter().map(|item| match item {
                Value::Array(_) | Value::Object(_) => Err(unexpected("text", &item)),
                item => text(item).map_err(serde::de::Error::custom),
            });
            items.collect()
        }
        value => Err(unexpected("a list of texts", &value)),
    }
}

fn optional_flag<'de, D: Deserializer<'de>>(source: D) -> Result<Option<bool>, D::Error> {
    match Value::deserialize(source)? {
        Value::Null => Ok(None),
        Value::Bool(flag) => Ok(Some(flag)),
        Value::String(text) if text == "true" => Ok(Some(true)),
        Value::String(text) if text == "false" || text.is_empty() => Ok(Some(false)),
        value => Err(unexpected("true or false", &value)),
    }
}

fn list<'de, D: Deserializer<'de>, T: Deserialize<'de>>(source: D) -> Result<Vec<T>, D::Error> {
    Option::deserialize(source).map(Option::unwrap_or_default)
}

fn unexpected<E: serde::de::Error>(expected: &str, found: &Value) -> E {
    let kind = match found {
        Value::Null => "null",
        Value::Bool(_) => "true or false",
        Value::Number(_) => "a number",
        Value::String(_) => "text",
        Value::Array(_) => "a list",
        Value::Object(_) => "an object",
    };
    E::custom(format!("expected {expected}, found {kind}"))
}

// ============================================================
// JSON 反序列化结构体
// ============================================================

#[derive(Debug, Deserialize)]
pub struct RawSuperPage {
    #[serde(default, deserialize_with = "optional_text")]
    pub version: Option<String>,
    #[serde(default, deserialize_with = "optional_text")]
    pub theme: Option<String>,
    #[serde(default, deserialize_with = "list")]
    pub params: Vec<RawParam>,
    #[serde(default, deserialize_with = "list")]
    pub sources: Vec<RawSource>,
    #[serde(rename = "referenceResources", default, deserialize_with = "texts")]
    pub reference_resources: Vec<String>,
    #[serde(default)]
    pub canvas: Option<RawComponent>,
}

#[derive(Debug, Deserialize)]
pub struct RawParam {
    #[serde(default, deserialize_with = "text")]
    pub id: String,
    #[serde(default, deserialize_with = "text")]
    pub name: String,
    #[serde(default, deserialize_with = "optional_text")]
    pub desc: Option<String>,
    #[serde(default, deserialize_with = "optional_text")]
    pub value: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct RawSource {
    #[serde(default, deserialize_with = "text")]
    pub id: String,
    #[serde(rename = "modelType", default, deserialize_with = "optional_text")]
    pub model_type: Option<String>,
    #[serde(default, deserialize_with = "optional_text")]
    pub path: Option<String>,
    #[serde(default)]
    pub content: Option<Value>,
}

#[derive(Debug, Deserialize, Default)]
pub struct RawAction {
    #[serde(default, deserialize_with = "text")]
    pub id: String,
    #[serde(rename = "actionType", default, deserialize_with = "text")]
    pub action_type: String,
    #[serde(rename = "triggerType", default, deserialize_with = "text")]
    pub trigger_type: String,
    /// 设计者给动作起的名称。
    #[serde(default, deserialize_with = "optional_text")]
    pub name: Option<String>,
    #[serde(default)]
    pub enabled: Option<Value>,
    #[serde(rename = "waitStatus", default, deserialize_with = "optional_text")]
    pub wait_status: Option<String>,
    #[serde(rename = "submitRange", default, deserialize_with = "optional_text")]
    pub submit_range: Option<String>,
    #[serde(rename = "submitComponent", default, deserialize_with = "texts")]
    pub submit_component: Vec<String>,
    #[serde(rename = "dataSet", default)]
    pub data_set: Option<Value>,
    #[serde(rename = "dataRange", default, deserialize_with = "optional_text")]
    pub data_range: Option<String>,
    #[serde(rename = "fieldValues", default, deserialize_with = "list")]
    pub field_values: Vec<RawFieldValue>,
    #[serde(rename = "insertFieldValues", default, deserialize_with = "list")]
    pub insert_field_values: Vec<RawFieldValue>,
    #[serde(default)]
    pub path: Option<Value>,
    #[serde(rename = "shortUrl", default, deserialize_with = "optional_text")]
    pub short_url: Option<String>,
    #[serde(default, deserialize_with = "list")]
    pub data: Vec<RawLinkParam>,
    #[serde(default, deserialize_with = "list")]
    pub params: Vec<RawSetParam>,
    #[serde(rename = "targetType", default, deserialize_with = "text")]
    pub target_type: String,
    #[serde(rename = "waitPrev", default, deserialize_with = "optional_text")]
    pub wait_prev: Option<String>,
    #[serde(default, deserialize_with = "optional_text")]
    pub condition: Option<String>,
    #[serde(rename = "conditionExp", default, deserialize_with = "optional_text")]
    pub condition_exp: Option<String>,
    #[serde(rename = "targetComponent", default, deserialize_with = "texts")]
    pub target_component: Vec<String>,
    #[serde(default, deserialize_with = "optional_text")]
    pub panelbook: Option<String>,
    #[serde(default, deserialize_with = "optional_text")]
    pub panel: Option<String>,
    #[serde(default, deserialize_with = "optional_text")]
    pub dialog: Option<String>,
    #[serde(default)]
    pub url: Option<Value>,
    #[serde(rename = "scriptFunction", default)]
    pub script_function: Option<Value>,
}

#[derive(Debug, Deserialize, Default)]
pub struct RawFieldValue {
    #[serde(default, deserialize_with = "text")]
    pub name: String,
    #[serde(rename = "valueType", default, deserialize_with = "text")]
    pub value_type: String,
    #[serde(default)]
    pub value: Value,
}

#[derive(Debug, Deserialize, Default)]
pub struct RawLinkParam {
    #[serde(default, deserialize_with = "text")]
    pub name: String,
    #[serde(default, deserialize_with = "text")]
    pub value: String,
}

#[derive(Debug, Deserialize, Default)]
pub struct RawSetParam {
    #[serde(default, deserialize_with = "text")]
    pub name: String,
    #[serde(default, deserialize_with = "text")]
    pub value: String,
}

#[derive(Debug, Deserialize, Default)]
pub struct RawComponent {
    #[serde(default, deserialize_with = "text")]
    pub id: String,
    #[serde(rename = "type", default, deserialize_with = "text")]
    pub component_type: String,
    #[serde(rename = "resPath", default)]
    pub res_path: Option<Value>,
    #[serde(default)]
    pub source: Option<Value>,
    #[serde(rename = "dataSet", default)]
    pub data_set: Option<Value>,
    #[serde(default)]
    pub value: Option<Value>,
    #[serde(rename = "defaultValue", default)]
    pub default_value: Option<Value>,
    #[serde(rename = "defaultValueExp", default)]
    pub default_value_exp: Option<Value>,
    #[serde(default)]
    pub visible: Option<Value>,
    #[serde(default)]
    pub exp: Option<Value>,
    #[serde(default)]
    pub enable: Option<Value>,
    #[serde(rename = "disableCondition", default)]
    pub disable_condition: Option<Value>,
    #[serde(default)]
    pub text: Option<Value>,
    #[serde(default)]
    pub formula: Option<Value>,
    #[serde(default)]
    pub html: Option<Value>,
    #[serde(rename = "calcCondition", default)]
    pub calc_condition: Option<Value>,
    #[serde(rename = "itemFilter", default)]
    pub item_filter: Option<Value>,
    #[serde(rename = "validExp", default)]
    pub valid_exp: Option<Value>,
    #[serde(rename = "calcExp", default)]
    pub calc_exp: Option<Value>,
    #[serde(rename = "maskCondition", default)]
    pub mask_condition: Option<Value>,
    #[serde(rename = "submitCondition", default)]
    pub submit_condition: Option<Value>,
    #[serde(rename = "visibleCondition", default)]
    pub visible_condition: Option<Value>,
    #[serde(rename = "submitPageCondition", default)]
    pub submit_page_condition: Option<Value>,
    #[serde(rename = "defaultPanelCondition", default)]
    pub default_panel_condition: Option<Value>,
    #[serde(default)]
    pub desc: Option<Value>,
    #[serde(default)]
    pub placeholder: Option<Value>,
    #[serde(default)]
    pub url: Option<Value>,
    #[serde(rename = "documentTitle", default)]
    pub document_title: Option<Value>,
    #[serde(rename = "inputTitle", default)]
    pub input_title: Option<Value>,
    #[serde(rename = "labelValue", default)]
    pub label_value: Option<Value>,
    #[serde(rename = "panelName", default)]
    pub panel_name: Option<Value>,
    #[serde(rename = "rootPath", default)]
    pub root_path: Option<Value>,
    #[serde(rename = "selectedCaption", default)]
    pub selected_caption: Option<Value>,
    #[serde(rename = "confirmCaption", default)]
    pub confirm_caption: Option<Value>,
    #[serde(default)]
    pub tip: Option<Value>,
    #[serde(default)]
    pub badge: Option<Value>,
    #[serde(default)]
    pub count: Option<Value>,
    #[serde(rename = "attrCaption", default)]
    pub attr_caption: Option<Value>,
    #[serde(default)]
    pub caption: Option<Value>,
    #[serde(rename = "defaultSelect", default)]
    pub default_select: Option<Value>,
    #[serde(rename = "defaultCheck", default)]
    pub default_check: Option<Value>,
    #[serde(rename = "maxLevel", default)]
    pub max_level: Option<Value>,
    #[serde(rename = "submitField", default, deserialize_with = "optional_text")]
    pub submit_field: Option<String>,
    #[serde(rename = "submitData", default, deserialize_with = "optional_flag")]
    pub submit_data: Option<bool>,
    #[serde(default, deserialize_with = "list")]
    pub actions: Vec<RawAction>,
    #[serde(default, deserialize_with = "list")]
    pub components: Vec<RawComponent>,
    #[serde(default, deserialize_with = "list")]
    pub panels: Vec<RawComponent>,
    #[serde(default, deserialize_with = "list")]
    pub steps: Vec<RawComponent>,
    #[serde(default, deserialize_with = "list")]
    pub comps: Vec<RawComponent>,
    /// 其余未识别子键（M58.3 F1 形态感知递归的候选来源）。
    ///
    /// 本结构体无 `deny_unknown_fields`，未知键原本被静默丢弃；flatten 捕获后
    /// 由 `extract_components` 按形态判定是否为子组件数组。
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

// ============================================================
// 对外暴露的公共类型
// ============================================================
