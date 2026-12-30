//! 从页面原始 JSON 里找出组件和动作引用了哪些数据源字段、组件、参数。
//!
//! [`super::extract_components`] 只认识一张固定的属性表，没列进去的属性（例如列表列的
//! `field`、下拉框的 `dimension`、多数动作的参数）里的引用会无声丢失。这里反过来：遍历
//! 组件下的全部文字，按**写法**判断它是不是引用，再用页面自己声明的名称核对。页面新增
//! 一种属性时，只要写法不变就不需要改代码。
//!
//! 认识的写法：
//! - 整个值就是 `<数据源>.<字段>`，数据源必须是本页声明过的；
//! - 以 `=` 开头的表达式、文字里的 `${...}`，以及按键名约定装表达式的属性；
//! - 少数属性的整个值是数据源 id 或组件 id（见 [`SOURCE_KEYS`]、[`component_use`]）。
//!
//! 对不上任何声明的名称不猜测，放进 [`PageReferences::unresolved`]，由扫描诊断如实报告。

use super::page_names::PageNames;
use super::{ActionEnabled, NON_COMPONENT_CONTAINER_KEYS, SuperPageMetadata};
use crate::ui_sources::expression;
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};

/// 整个值是数据源 id 的属性。
const SOURCE_KEYS: [&str; 6] = [
    "dataSet",
    "dimension",
    "models",
    "sourceDataSetId",
    "targetDataSetId",
    "joinDatasetId",
];

/// 装名称、说明或平台内部标识的属性：只有里面的 `${...}` 和 `=` 表达式才是引用，
/// 恰好与某个声明同形的文字不算。
const TEXT_KEYS: [&str; 10] = [
    "id",
    "type",
    "name",
    "caption",
    "desc",
    "actionType",
    "triggerType",
    "waitPrev",
    "inputType",
    "jsFileName",
];

/// 以 `Exp` 结尾，但装的是带 `${...}` 的路径或文件名，不是表达式。
const TEMPLATE_KEYS: [&str; 2] = ["resPathExp", "fileNameExp"];

/// 值可能是表达式，也可能就是一段普通文字的属性：只认带有本页声明的名称，
/// 不按数据上下文解释裸名称，也不报告对不上的名称。
const LOOSE_KEYS: [&str; 4] = ["propertyValue", "comment", "earliest", "latest"];

/// 上传组件（以及富文本的附件）写入的列；`moreFields` 里还可以再列几列。
const UPLOAD_COLUMN_KEYS: [&str; 5] = [
    "fileId",
    "fileName",
    "fileSize",
    "modifyTime",
    "fileContent",
];

/// 签名组件写入的列。
const SIGN_COLUMN_KEYS: [&str; 2] = ["contentField", "modifyTimeField"];

/// `value` 整个是表达式的组件；其他组件的 `value` 是可以带 `${...}` 的文字。
const BAR_TYPES: [&str; 2] = ["dataBar", "iconBar"];

/// 勾选类组件。
const CHECK_TYPES: [&str; 2] = ["checkbox", "switchbox"];

/// 引用写在哪个对象上。
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ReferenceOwner {
    Component(String),
    /// 动作 id 只在所属组件内唯一。
    Action {
        component: String,
        action: String,
    },
}

impl ReferenceOwner {
    /// 所属组件的 id。
    pub fn component(&self) -> &str {
        match self {
            Self::Component(component) | Self::Action { component, .. } => component,
        }
    }

    /// 在 `page` 页面里的节点 id。
    pub fn node_id(&self, page: &str) -> String {
        match self {
            Self::Component(component) => format!("comp:{page}|{component}"),
            Self::Action { component, action } => format!("action:{page}|{component}|{action}"),
        }
    }
}

/// 引用的目标；数据源、组件、参数都是本页声明过的 id。
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ReferenceTarget {
    /// `field` 是数据源后面的完整写法；`客户.名称` 这样再取维表属性的保留多段。
    Model {
        source: String,
        field: Option<String>,
    },
    /// 选项列表的一列，见 [`Items`]：`source.field` 的维表里的 `column`。
    OptionColumn {
        source: String,
        field: String,
        column: String,
    },
    Component {
        id: String,
        property: Option<String>,
    },
    Param(String),
    /// `$user.id` 一类，不含开头的 `$`。
    UserProperty(String),
    /// `$now` 一类，含开头的 `$`。
    SystemVar(String),
}

impl ReferenceTarget {
    /// 不带类别的写法：`<数据源>.<字段>`、列名或 id。
    pub fn written(&self) -> String {
        let symbol = self.symbol();
        match symbol.split_once(':') {
            Some((_, written)) => written.to_string(),
            None => symbol,
        }
    }

    /// 条件节点 `referenced_symbols` 里的写法。
    pub fn symbol(&self) -> String {
        let join = |kind: &str, id: &str, rest: &Option<String>| match rest {
            Some(rest) => format!("{kind}:{id}.{rest}"),
            None => format!("{kind}:{id}"),
        };
        match self {
            Self::Model { source, field } => join("model", source, field),
            Self::OptionColumn { column, .. } => format!("option:{column}"),
            Self::Component { id, property } => join("component", id, property),
            Self::Param(id) => format!("param:{id}"),
            Self::UserProperty(property) => format!("user:{property}"),
            Self::SystemVar(name) => format!("system:{name}"),
        }
    }
}

/// 所属对象对目标做什么。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ReferenceUse {
    Read,
    Write,
    /// 改变目标组件的状态：设置属性、调用方法、滚动到。
    Control,
}

/// 一处引用。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageReference {
    pub owner: ReferenceOwner,
    pub target: ReferenceTarget,
    pub usage: ReferenceUse,
    /// 装着这处引用的属性名。
    pub key: String,
    pub json_path: String,
    /// 属性的原文。
    pub text: String,
    /// 名称没有写数据源，由外层的数据集补全。
    pub from_context: bool,
    /// 组件引用自己的值（例如上传组件的 `value`）：条件要记，组件之间的依赖不算。
    pub to_itself: bool,
}

/// 写成引用、但对不上本页任何声明的名称。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnresolvedName {
    pub owner: ReferenceOwner,
    pub json_path: String,
    pub detail: String,
}

/// 一个页面的全部引用，按原文出现的顺序。
#[derive(Debug, Default)]
pub struct PageReferences {
    pub found: Vec<PageReference>,
    /// 要等表的列清单可用才能展开的同名复制。
    copies: Vec<SameFieldCopy>,
    /// 行组件确定不存在时，平台在取字段和写入前结束。按组件和动作实例分别记录。
    missing_rows: HashMap<String, HashSet<String>>,
    pub unresolved: Vec<UnresolvedName>,
    /// 读过的全部文字的位置。
    read: HashSet<String>,
}

#[derive(Debug)]
struct SameFieldCopy {
    owner: ReferenceOwner,
    path: String,
    from: String,
    to: String,
    overridden: HashSet<String>,
}

impl PageReferences {
    pub(crate) fn missing_rows(&self, host: &str, action: &str) -> bool {
        self.missing_rows
            .get(host)
            .is_some_and(|ids| ids.contains(action))
    }

    pub(crate) fn expand_copies<'a>(
        &mut self,
        fields: impl Fn(&str) -> Option<&'a crate::ui_sources::ModelFields>,
    ) {
        for copy in self.copies.drain(..) {
            let (Some(source), Some(target)) = (fields(&copy.from), fields(&copy.to)) else {
                continue;
            };
            for field in source.column_ids() {
                let Some(dest) = target.column(field) else {
                    continue;
                };
                // 显式设置最后覆盖同名列；保留源行实际读取的列。
                for (model, column, usage) in [
                    (&copy.from, field, ReferenceUse::Read),
                    (&copy.to, dest, ReferenceUse::Write),
                ] {
                    if usage == ReferenceUse::Write
                        && copy.overridden.contains(&dest.to_lowercase())
                    {
                        continue;
                    }
                    self.found.push(PageReference {
                        owner: copy.owner.clone(),
                        target: model_field(model, column),
                        usage,
                        key: "importSameFields".into(),
                        json_path: copy.path.clone(),
                        text: format!("{model}.{column}"),
                        from_context: false,
                        to_itself: false,
                    });
                }
            }
        }
    }
}

impl PageReferences {
    /// 写在 `json_path` 的表达式引用了什么；这个位置没有读过时为空，以区别于「没有引用」。
    pub fn at(&self, json_path: &str) -> Option<impl Iterator<Item = &PageReference>> {
        self.read.contains(json_path).then(|| {
            self.found
                .iter()
                .filter(move |reference| reference.json_path == json_path)
        })
    }
}

impl PageReferences {
    /// 组件写入的 `(组件 id, 数据源, 列)`。
    pub fn component_writes(&self) -> impl Iterator<Item = (&str, &str, &str)> {
        self.found.iter().filter_map(|reference| {
            match (&reference.owner, &reference.target, reference.usage) {
                (
                    ReferenceOwner::Component(owner),
                    ReferenceTarget::Model {
                        source,
                        field: Some(field),
                    },
                    ReferenceUse::Write,
                ) => Some((owner.as_str(), source.as_str(), field.as_str())),
                _ => None,
            }
        })
    }
}

/// 收集一个页面里组件与动作写到的全部引用。
///
/// 数据源自己的过滤条件不在这里：它们是 Condition 节点，见 [`crate::conditions`]。
pub fn page_references(meta: &SuperPageMetadata) -> PageReferences {
    page_references_with_fields(meta, &|_, _| false)
}

/// BI 的 compileSubmitField 优先尝试宿主模型上的完整列名，再按来源与列拆分。
/// 只有项目扫描可以查询外部表的实际列清单。
pub(crate) fn page_references_with_fields(
    meta: &SuperPageMetadata,
    has_field: &dyn Fn(&str, &str) -> bool,
) -> PageReferences {
    let mut collector = Collector {
        names: PageNames::new(meta),
        has_field,
        written: HashSet::new(),
        result: PageReferences::default(),
    };
    if let Some(canvas) = meta.raw.get("canvas") {
        collector.value(canvas, "", "canvas", &Scope::default());
    }
    collector.result
}

/// 数据源上的一条表达式。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceExpression {
    pub source: String,
    pub role: SourceRole,
    pub json_path: String,
    pub raw: String,
    /// `(原文写法, 目标)`。
    pub references: Vec<(String, ReferenceTarget)>,
    /// 对不上本页任何声明的名称。
    pub unresolved: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceRole {
    /// 自定义字段：在数据源上用公式增加的一列。
    CustomField {
        column: String,
        caption: Option<String>,
    },
    /// 传给表或数据流的参数。
    Param(String),
    /// 数据源的过滤条件；它的节点由 [`crate::conditions`] 建立。
    Filter,
    /// 打开「自动过滤」的输入组件：用户填的值过滤数据源的一列，页面里没有写成表达式。
    AutoFilter(String),
    /// 过滤栏里的排序按钮：按数据源的一列排序。
    AutoSort(String),
}

/// 数据源的自定义字段、传出的参数、过滤条件，以及自动过滤它的输入组件。
pub fn source_expressions(meta: &SuperPageMetadata) -> Vec<SourceExpression> {
    let mut found = Vec::new();
    let page_names = PageNames::new(meta);
    let sources = meta.raw.get("sources").and_then(Value::as_array);
    for (index, source) in sources.into_iter().flatten().enumerate() {
        let text = |value: &Value, key: &str| {
            let text = value.get(key).and_then(Value::as_str).unwrap_or_default();
            (!text.trim().is_empty()).then(|| text.to_string())
        };
        let Some(id) = text(source, "id") else {
            continue;
        };
        let entries = |key: &str| {
            let entries = source.get(key).and_then(Value::as_array);
            entries.into_iter().flatten().enumerate()
        };
        let mut read = |role: SourceRole, raw: String, json_path: String| {
            let expressions = match (&role, raw.strip_prefix('=')) {
                (SourceRole::Param(_), Some(expression)) => vec![expression],
                // 其余写法是普通文字，只有 `${...}` 是表达式
                (SourceRole::Param(_), None) => expression::macros(&raw).into_iter().collect(),
                _ => vec![raw.as_str()],
            };
            let mut references = Vec::new();
            let mut unresolved = Vec::new();
            for expression in expressions {
                match expression::names(expression) {
                    Ok(names) => {
                        for name in names {
                            let written = name.chain.join(".");
                            match source_reference(&page_names, &id, &role, &name.chain) {
                                Some(target) => references.push((written, target)),
                                None => unresolved.push(format!(
                                    "'{written}' is not a data source, component or parameter of this page"
                                )),
                            }
                        }
                    }
                    Err(reason) => unresolved.push(reason),
                }
            }
            references.dedup();
            found.push(SourceExpression {
                source: id.clone(),
                role,
                json_path,
                raw,
                references,
                unresolved,
            });
        };
        for (at, field) in entries("customFields") {
            let column = text(field, "dbfield").or_else(|| text(field, "name"));
            if let (Some(column), Some(raw)) = (column, text(field, "exp")) {
                let caption = text(field, "name");
                let role = SourceRole::CustomField { column, caption };
                read(
                    role,
                    raw,
                    format!("sources[{index}].customFields[{at}].exp"),
                );
            }
        }
        for (at, param) in entries("params") {
            // 没有写值的参数用表自己的默认值
            if let (Some(name), Some(raw)) = (text(param, "name"), text(param, "value")) {
                let json_path = format!("sources[{index}].params[{at}].value");
                read(SourceRole::Param(name), raw, json_path);
            }
        }
        for clause in crate::ui_sources::source_clauses(source, index) {
            for (path, raw) in clause.operands {
                read(SourceRole::Filter, raw.to_string(), path);
            }
        }
    }
    if let Some(canvas) = meta.raw.get("canvas") {
        automatic_filters(canvas, "canvas", &page_names, None, &mut found);
    }
    found
}

/// 打开 `autoFilter` 的组件过滤哪个数据源的哪一列。
///
/// 单个输入组件写在 `conditionField`，没写就不过滤；过滤栏、字段过滤器过滤自己的 `dataSet`，
/// 列写在里面每一项的 `field`。
fn automatic_filters(
    value: &Value,
    path: &str,
    names: &PageNames<'_>,
    inherited: Option<&str>,
    found: &mut Vec<SourceExpression>,
) {
    let object = match value {
        Value::Object(object) => object,
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                automatic_filters(item, &format!("{path}[{index}]"), names, inherited, found);
            }
            return;
        }
        _ => return,
    };
    let text = |object: &Map<String, Value>, key: &str| {
        object.get(key).and_then(Value::as_str).map(str::to_string)
    };
    let dataset = object
        .get("dataSet")
        .and_then(Value::as_str)
        .map(|id| names.source(id))
        .unwrap_or(inherited);
    let mut add = |id: &str, role: SourceRole, raw: String, json_path: String, input: bool| {
        // 输入组件走 getFieldByExp，模型 id 必须精确匹配。过滤栏的 field 走另一条编译路径。
        let (source, field) = match raw.trim().split_once('.') {
            Some((model, field)) => {
                let Some(source) = names.source(model).filter(|id| !input || *id == model) else {
                    return;
                };
                (source, field)
            }
            None => {
                let Some(source) = dataset else { return };
                (source, raw.trim())
            }
        };
        if field.is_empty() {
            return;
        }
        let component = ReferenceTarget::Component {
            id: id.to_string(),
            property: None,
        };
        let references = vec![
            (id.to_string(), component),
            (raw.clone(), model_field(source, field)),
        ];
        found.push(SourceExpression {
            source: source.to_string(),
            role,
            json_path,
            references,
            raw,
            unresolved: Vec::new(),
        });
    };
    if object.get("autoFilter") == Some(&Value::Bool(true))
        && let Some(id) = text(object, "id").filter(|_| object.contains_key("type"))
    {
        if let Some(raw) = text(object, "conditionField") {
            let role = SourceRole::AutoFilter(id.clone());
            add(&id, role, raw, format!("{path}.conditionField"), true);
        }
        let parts = object.get("comps").and_then(Value::as_array);
        for (index, part) in parts.into_iter().flatten().enumerate() {
            let Some(part) = part.as_object() else {
                continue;
            };
            if let (Some(id), Some(kind), Some(raw)) =
                (text(part, "id"), text(part, "type"), text(part, "field"))
            {
                let role = match kind.ends_with(".sortButton") {
                    true => SourceRole::AutoSort(id.clone()),
                    false => SourceRole::AutoFilter(id.clone()),
                };
                add(
                    &id,
                    role,
                    raw,
                    format!("{path}.comps[{index}].field"),
                    false,
                );
            }
        }
    }
    for (key, child) in object {
        automatic_filters(child, &format!("{path}.{key}"), names, dataset, found);
    }
}

/// 数据源表达式里的一个名称。自定义字段和过滤条件里的裸名称是数据源自己的列。
fn source_reference(
    names: &PageNames<'_>,
    source: &str,
    role: &SourceRole,
    chain: &[String],
) -> Option<ReferenceTarget> {
    let own_column = || Some(model_field(source, &chain.join(".")));
    names.resolve(chain).or_else(|| match role {
        SourceRole::Param(_) => None,
        _ => own_column(),
    })
}

/// `itemFilter` 过滤的选项来自哪里；其中的裸名称是选项列表的列。
#[derive(Clone, Copy)]
enum Items<'v> {
    /// 整个数据源。
    Source(&'v str),
    /// 数据源某个字段的维表。
    Field { source: &'v str, field: &'v str },
    /// 组件没有写选项来自哪个字段。
    Unknown,
}

/// 遍历到某一处时的上下文。
#[derive(Clone, Default)]
struct Scope<'v> {
    owner: Option<ReferenceOwner>,
    /// 外层最近的、声明了数据集的组件所用的数据源；裸名称是它的字段。
    data_set: Option<&'v str>,
    /// compileSubmitField 只从组件的 dataSet 及其上层继承，不读取 source、dimension。
    submit_model: Option<&'v str>,
    /// 所在的动作；组件属性里为空。
    action: Option<&'v Map<String, Value>>,
    /// 正在读 `itemFilter` 时，选项的来源。
    items: Option<Items<'v>>,
}

impl<'v> Scope<'v> {
    fn action_type(&self) -> &'v str {
        self.action
            .and_then(|action| action.get("actionType"))
            .and_then(Value::as_str)
            .unwrap_or_default()
    }
}

/// 一段文字里名称的解释方式。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reading {
    /// 确定是表达式。
    Expression,
    /// 可能只是普通文字，见 [`LOOSE_KEYS`]。
    Loose,
}

struct Collector<'v> {
    has_field: &'v dyn Fn(&str, &str) -> bool,
    names: PageNames<'v>,
    /// 已经作为写入的列名收集过的位置，不再按读取解释。
    written: HashSet<String>,
    result: PageReferences,
}

impl<'v> Collector<'v> {
    fn value(&mut self, value: &'v Value, key: &str, path: &str, scope: &Scope<'v>) {
        match value {
            Value::Object(object) => self.object(object, key, path, scope),
            Value::Array(items) => {
                for (index, item) in items.iter().enumerate() {
                    self.value(item, key, &format!("{path}[{index}]"), scope);
                }
            }
            Value::String(text) if !text.is_empty() => self.text(text, key, path, scope),
            _ => {}
        }
    }

    fn object(&mut self, object: &'v Map<String, Value>, key: &str, path: &str, outer: &Scope<'v>) {
        let mut scope = outer.clone();
        let text = |name: &str| object.get(name).and_then(Value::as_str);
        if key == "actions" && ActionEnabled::of_action(object.get("enabled")) == ActionEnabled::Off
        {
            return;
        }
        let mut missing_rows = false;
        let mut missing_copy_endpoint = false;
        if key == "actions"
            && let (Some(owner), Some(action)) = (&outer.owner, text("id"))
        {
            scope.owner = Some(ReferenceOwner::Action {
                component: owner.component().to_string(),
                action: action.to_string(),
            });
            scope.action = Some(object);
            if let Some(range) = text("submitRange")
                && super::switches::invalid_form_range(scope.action_type(), range)
            {
                self.unresolved(
                    &format!("{path}.submitRange"),
                    format!(
                        "{} has unsupported submitRange '{range}'",
                        scope.action_type()
                    ),
                    &scope,
                );
            }
            if matches!(
                scope.action_type(),
                "copyDataTo" | "updateData" | "deleteData" | "loadData"
            ) && matches!(text("dataRange"), Some("checked" | "highlight"))
            {
                let id = text("dataComponent").unwrap_or_default();
                // 表达式或非常规配置没有静态结论。未填、空串和已删除组件才是确定的空范围。
                let literal = object
                    .get("dataComponent")
                    .is_none_or(|v| v.is_null() || v.is_string())
                    && !id.starts_with('=')
                    && !id.contains("${");
                // loadData 未填 id 时跳过选行，仍重算表单。非空 id 指向已删除组件时，
                // 平台在读取 checked / selected 时已终止，未进入表单处理。
                missing_rows = literal
                    && if id.is_empty() {
                        scope.action_type() != "loadData"
                    } else {
                        self.names.component(id).is_none()
                    };
                if missing_rows {
                    self.result
                        .missing_rows
                        .entry(owner.component().to_owned())
                        .or_default()
                        .insert(action.to_owned());
                    // 非空 id 会走下面的普通组件诊断。
                    if id.is_empty() {
                        self.unresolved(
                            &format!("{path}.dataComponent"),
                            "a checked or highlighted row needs a dataComponent".into(),
                            &scope,
                        );
                    }
                }
            }
            if scope.action_type() == "copyDataTo" {
                // 先查来源和目标，任一缺失，平台在获取行和计算映射前就返回。
                for key in ["sourceDataSetId", "targetDataSetId"] {
                    let written = text(key).unwrap_or_default();
                    if object.get(key).is_none_or(|v| v.is_null() || v.is_string())
                        && !written.starts_with('=')
                        && !written.contains("${")
                        && self.names.dataset(written).is_none()
                    {
                        missing_copy_endpoint = true;
                        self.unresolved(
                            &format!("{path}.{key}"),
                            format!("data set '{written}' for {key} is not declared on this page"),
                            &scope,
                        );
                    }
                }
            }
            if !missing_rows && !missing_copy_endpoint {
                self.field_writes(object, path, &scope);
                self.key_reads(object, path, &scope);
            }
        } else if !NON_COMPONENT_CONTAINER_KEYS.contains(&key)
            && let (Some(id), Some(_)) = (text("id"), text("type"))
            && self.names.has_instance(id)
        {
            scope.owner = Some(ReferenceOwner::Component(id.to_string()));
            scope.action = None;
            let current = text("dataSet").and_then(|id| self.names.model(id));
            let own_data_set = match object.get("dataSet") {
                Some(sets @ Value::Array(_)) => self.first_source(sets),
                _ => current,
            }
            .or_else(|| {
                object
                    .get("source")
                    .and_then(|value| self.first_source(value))
            });
            scope.data_set = own_data_set.or(outer.data_set).or_else(|| {
                // 输入表达式找不到宿主数据集时，还可以使用 dimension 指向的模型。
                if text("type") == Some("input") {
                    self.names.source(text("dimension")?)
                } else {
                    None
                }
            });
            scope.submit_model = current.or(outer.submit_model);
            if let Some(field) = text("submitField").filter(|f| !f.is_empty())
                && object.get("submitData") != Some(&Value::Bool(false))
            {
                self.submit_field("submitField", field, &format!("{path}.submitField"), &scope);
            }
            self.component_writes(object, path, &scope);
        }
        for (name, child) in object {
            // 目标模型和字段赋值都不能成为写入证据。动作本身、条件及缺失的组件诊断仍保留。
            if missing_copy_endpoint
                && matches!(
                    name.as_str(),
                    "sourceDataSetId"
                        | "targetDataSetId"
                        | "dataComponent"
                        | "fieldValues"
                        | "insertFieldValues"
                )
            {
                continue;
            }
            if missing_rows
                && matches!(
                    name.as_str(),
                    "dataSet"
                        | "targetDataSetId"
                        | "fieldValues"
                        | "insertFieldValues"
                        | "submitComponent"
                )
            {
                continue;
            }
            // `value` 装的是不是表达式由并列的 `valueType` 说明；动作链接的 `data`、条件样式的
            // 规则和条形图标的取值恒为表达式。
            let is_expression = match name.as_str() {
                "value" => {
                    text("valueType") == Some("exp")
                        || (key == "data" && scope.action_type() == "link")
                        || key == "rule"
                        || (scope.action.is_none()
                            && text("type").is_some_and(|kind| BAR_TYPES.contains(&kind)))
                }
                "leftValue" | "rightValue" => key == "rule",
                // 勾选类组件的默认值是表达式，其他组件的要以 `=` 开头才是
                "defaultValue" => {
                    scope.action.is_none()
                        && text("type").is_some_and(|kind| CHECK_TYPES.contains(&kind))
                }
                _ => false,
            };
            let child_path = format!("{path}.{name}");
            // 常量即使写成 src.qty 也不读取这一列；复制源列由 field_writes 单独处理。
            if name == "value"
                && matches!(
                    key,
                    "fieldValues" | "insertFieldValues" | "primaryKeyFieldValues"
                )
                && matches!(text("valueType"), Some("constant" | "sourceDatasetField"))
            {
                self.result.read.insert(child_path);
                continue;
            }
            match child {
                Value::String(filter) if name == "itemFilter" && !filter.is_empty() => {
                    let mut scope = scope.clone();
                    scope.items = Some(self.items_of(object));
                    self.result.read.insert(child_path.clone());
                    let place = (name.as_str(), filter.as_str(), child_path.as_str());
                    self.expression(filter, Reading::Expression, place, &scope);
                }
                Value::String(expression) if is_expression => {
                    self.result.read.insert(child_path.clone());
                    self.expression(
                        expression,
                        Reading::Expression,
                        (name, expression, &child_path),
                        &scope,
                    );
                }
                _ => self.value(child, name, &child_path, &scope),
            }
        }
    }

    /// 选项来自 `dimension`；过滤栏里的组件写在 `field`，表单组件可以只写 `submitField`。
    fn items_of(&self, component: &'v Map<String, Value>) -> Items<'v> {
        let mut bindings = ["dimension", "field", "submitField"]
            .iter()
            .filter_map(|key| component.get(*key)?.as_str());
        let from = bindings.find_map(|binding| match binding.split_once('.') {
            Some((source, field)) => {
                let source = self.names.source(source)?;
                Some(Items::Field { source, field })
            }
            None => self.names.source(binding).map(Items::Source),
        });
        from.unwrap_or(Items::Unknown)
    }

    /// 数据集属性可以是单个 id，也可以是 id 数组。
    fn first_source(&self, value: &'v Value) -> Option<&'v str> {
        let candidates = match value {
            Value::Array(items) => items.as_slice(),
            single => std::slice::from_ref(single),
        };
        candidates
            .iter()
            .filter_map(Value::as_str)
            .find_map(|name| self.names.source(name))
    }

    /// 普通输入、上传和签名都由 compileSubmitField 绑定。先尝试最近模型中的完整短名，
    /// 再按第一个点解析显式来源，显式来源不要求组件另有 dataSet。
    fn submit_field(&mut self, key: &str, written: &str, path: &str, scope: &Scope<'v>) {
        let (source, column) = match written.split_once('.') {
            Some((name, column))
                if !scope
                    .submit_model
                    .is_some_and(|id| (self.has_field)(id, written)) =>
            {
                (self.names.model(name), column)
            }
            _ => (scope.submit_model, written),
        };
        if let Some(source) = source.filter(|_| !column.is_empty()) {
            self.push(
                model_field(source, column),
                ReferenceUse::Write,
                (key, written, path),
                scope,
            );
        } else {
            self.unresolved(
                path,
                format!("no declared data set for {key} '{written}'"),
                scope,
            );
        }
    }

    /// 附件和签名组件只有各自编译的属性参与写入。已关闭或不支持的旧属性也不能被解释为读列。
    fn component_writes(
        &mut self,
        component: &'v Map<String, Value>,
        path: &str,
        scope: &Scope<'v>,
    ) {
        let kind = component.get("type").and_then(Value::as_str);
        let checked = |key: &str| match component.get(key) {
            Some(Value::Bool(on)) => *on,
            Some(Value::String(text)) => text == "true",
            _ => false,
        };
        let keys = match kind {
            Some("upload") => &UPLOAD_COLUMN_KEYS[..],
            Some("richtextinput") => {
                for key in UPLOAD_COLUMN_KEYS {
                    if component.contains_key(key) {
                        self.written.insert(format!("{path}.{key}"));
                    }
                }
                if !checked("attachUploadEnable") {
                    return;
                }
                &["fileId", "fileName", "fileContent"][..]
            }
            Some("signinput") => &SIGN_COLUMN_KEYS[..],
            _ => return,
        };
        let more = component.get("moreFields").and_then(Value::as_array);
        let more = more.filter(|_| kind != Some("signinput"));
        let named = keys
            .iter()
            .map(|key| (*key, format!("{path}.{key}"), component.get(*key)));
        let listed = more
            .into_iter()
            .flatten()
            .enumerate()
            .map(|(index, entry)| {
                let path = format!("{path}.moreFields[{index}].name");
                ("moreFields", path, entry.get("name"))
            });
        for (key, path, column) in named.chain(listed) {
            let Some(written) = column.and_then(Value::as_str) else {
                continue;
            };
            if !written.is_empty() {
                self.submit_field(key, written, &path, scope);
                self.written.insert(path);
            }
        }
    }

    /// 按主键定位行的动作：主键列决定碰到哪些行。开关没有打开的已经去掉，
    /// 见 [`crate::superpage::switches`]。
    fn key_reads(&mut self, action: &'v Map<String, Value>, path: &str, scope: &Scope<'v>) {
        let Some(data) = action.get("dataSet") else {
            return;
        };
        let keys = action
            .get("primaryKeyFieldValues")
            .and_then(Value::as_array);
        let Some(keys) = keys else { return };
        let sets = data
            .as_array()
            .map_or(std::slice::from_ref(data), Vec::as_slice);
        let names = sets.iter().filter_map(Value::as_str);
        let sources = if scope.action_type() == "resetData" {
            self.names.data_sets(names)
        } else {
            names.filter_map(|name| self.names.dataset(name)).collect()
        };
        for source in sources {
            for (index, key) in keys.iter().enumerate() {
                let column = key.get("name").and_then(Value::as_str).unwrap_or_default();
                if !column.trim().is_empty() {
                    let path = format!("{path}.primaryKeyFieldValues[{index}].name");
                    let place = ("primaryKeyFieldValues", column, path.as_str());
                    self.push(
                        model_field(source, column),
                        ReferenceUse::Read,
                        place,
                        scope,
                    );
                }
            }
        }
    }

    /// 导入、复制类动作按字段对应关系写目标数据集；对应关系拆在几个属性里，单看一个值认不出。
    fn field_writes(&mut self, action: &'v Map<String, Value>, path: &str, scope: &Scope<'v>) {
        if !matches!(scope.action_type(), "copyDataTo" | "importData") {
            return;
        }
        let source_of = |key: &str| {
            let value = action.get(key)?;
            if scope.action_type() == "copyDataTo" {
                self.names.dataset(value.as_str()?)
            } else {
                self.first_source(value)
            }
        };
        let (from, to) = (source_of("sourceDataSetId"), source_of("targetDataSetId"));
        let pairs = action.get("fieldValues").and_then(Value::as_array);
        if scope.action_type() == "copyDataTo"
            && action.get("saveDraft") == Some(&Value::Bool(true))
            && action.get("importSameFields") == Some(&Value::Bool(true))
            && let (Some(from), Some(to), Some(owner)) = (from, to, &scope.owner)
        {
            self.result.copies.push(SameFieldCopy {
                owner: owner.clone(),
                path: format!("{path}.importSameFields"),
                from: from.into(),
                to: to.into(),
                overridden: pairs
                    .into_iter()
                    .flatten()
                    .filter_map(|p| Some(p.get("name")?.as_str()?.to_lowercase()))
                    .collect(),
            });
        }
        for (index, pair) in pairs.into_iter().flatten().enumerate() {
            let path = format!("{path}.fieldValues[{index}]");
            let text = |name: &str| pair.get(name).and_then(Value::as_str);
            if let (Some(source), Some(field)) = (to, text("name")) {
                let target = model_field(source, field);
                self.push(target, ReferenceUse::Write, ("name", field, &path), scope);
            }
            if text("valueType") == Some("sourceDatasetField")
                && let (Some(source), Some(field)) = (from, text("value"))
            {
                let target = model_field(source, field);
                self.push(target, ReferenceUse::Read, ("value", field, &path), scope);
            }
        }
    }

    fn text(&mut self, text: &str, key: &str, path: &str, scope: &Scope<'v>) {
        self.result.read.insert(path.to_string());
        if key == "submitField" || self.written.contains(path) {
            return;
        }
        let place = (key, text, path);
        // `operator` 的值是 `=`、`=~` 这样的比较符。
        if let Some(expression) = text.strip_prefix('=')
            && key != "operator"
        {
            return self.expression(expression, Reading::Expression, place, scope);
        }
        if text.contains("${") {
            for expression in expression::macros(text) {
                self.expression(expression, Reading::Expression, place, scope);
            }
            return;
        }
        if TEXT_KEYS.contains(&key) {
            return;
        }
        if holds_expression(key) {
            return self.expression(text, Reading::Expression, place, scope);
        }
        if key == "image" {
            return self.image(place, scope);
        }
        // getDataset 的参数是一个完整名称，Sales.2 不拆成数据源和字段。
        if matches!(
            (key, scope.action_type()),
            (
                "dataSet",
                "submitData" | "resetData" | "insertData" | "updateData" | "deleteData"
            ) | ("sourceDataSetId" | "targetDataSetId", "copyDataTo")
        ) {
            if scope.action_type() == "resetData"
                && scope.action.and_then(|a| a.get(key)).is_some_and(|sets| {
                    sets.as_array()
                        .map_or(Some(sets), |v| v.first())
                        .and_then(Value::as_str)
                        == Some("all")
                })
            {
                // 重置全部时直接访问已加载集合，忽略后续残留选择。
                return;
            }
            let Some(source) = self.names.dataset(text) else {
                return self.unresolved(
                    path,
                    format!("data source of '{text}' is not declared on this page"),
                    scope,
                );
            };
            if let Some(other) = self.names.cold_dataset_alternative(text) {
                let detail = if source == text {
                    format!(
                        "dataset id '{text}' is also the name of '{other}'; before it is loaded the action may use '{other}'"
                    )
                } else {
                    format!(
                        "dataset name '{text}' shares id '{source}' with another source; before it is loaded the action may use '{other}'"
                    )
                };
                self.unresolved(path, detail, scope);
            }
            let target = ReferenceTarget::Model {
                source: source.to_owned(),
                field: None,
            };
            return self.push(target, source_use(key, scope.action_type()), place, scope);
        }
        let missing_model =
            key == "dataSet" && scope.action.is_none() && self.names.model(text).is_none();
        if missing_model || self.names_undeclared_source(key, text) {
            let detail = format!("data source of '{text}' is not declared on this page");
            return self.unresolved(path, detail, scope);
        }
        // 刷新的数据源是加载，由主流程连边。
        if key == "models" && scope.action_type() == "refreshModels" {
            return;
        }
        if key == "responseToVarName" && self.names.param(text).is_none() {
            let detail = format!("parameter '{text}' is not declared on this page");
            return self.unresolved(path, detail, scope);
        }
        if let Some(usage) = component_use(key, scope.action.is_some()) {
            let Some(id) = self.names.component(text) else {
                let detail = format!("component '{text}' does not exist on this page");
                return self.unresolved(path, detail, scope);
            };
            let target = ReferenceTarget::Component {
                id: id.to_string(),
                property: None,
            };
            return self.push(target, usage, place, scope);
        }
        // dataSet 等属性按完整模型名查找。先拆分会把模型 m.a 错连成 m 的 a 列。
        if SOURCE_KEYS.contains(&key)
            && let Some(source) = self.names.source(text)
        {
            let target = ReferenceTarget::Model {
                source: source.to_string(),
                field: None,
            };
            return self.push(target, source_use(key, scope.action_type()), place, scope);
        }
        if let Some((source, field)) = text.trim().split_once('.')
            && let Some(source) = self.names.source(source)
            && is_plain_field(field)
        {
            return self.push(model_field(source, field), ReferenceUse::Read, place, scope);
        }
        if LOOSE_KEYS.contains(&key) {
            self.expression(text, Reading::Loose, place, scope);
        }
    }

    /// 图片写成一段用空格分开的设置：`cover field model1.photo 0 0 100 no-repeat center`；
    /// 第二项是 `field` 时，第三项是装着图片的字段。
    fn image(&mut self, (key, text, path): (&str, &str, &str), scope: &Scope<'v>) {
        let mut settings = text.split_whitespace().skip(1);
        if settings.next() != Some("field") {
            return;
        }
        let Some(written) = settings.next() else {
            return;
        };
        let named = written.split_once('.').and_then(|(source, field)| {
            let source = self.names.source(source)?;
            Some((source, field))
        });
        match named {
            Some((source, field)) => {
                let target = model_field(source, field);
                self.push(target, ReferenceUse::Read, (key, text, path), scope);
            }
            None => {
                let detail = format!("data source of '{written}' is not declared on this page");
                self.unresolved(path, detail, scope);
            }
        }
    }

    /// 必须指向数据源的属性，却写了本页没有声明的 id。
    fn names_undeclared_source(&self, key: &str, text: &str) -> bool {
        let source = match key {
            // `dimension` 也可以装别的内容；刷新动作用 `all` 表示全部数据源
            _ if SOURCE_KEYS.contains(&key) && key != "dimension" && text != "all" => text,
            _ => return false,
        };
        self.names.source(source).is_none()
    }

    fn expression(
        &mut self,
        expression: &str,
        reading: Reading,
        place: (&str, &str, &str),
        scope: &Scope<'v>,
    ) {
        let names = match expression::names(expression) {
            Ok(names) => names,
            Err(reason) => {
                if reading == Reading::Expression {
                    self.unresolved(place.2, reason, scope);
                }
                return;
            }
        };
        for name in names {
            let mut from_context = false;
            let target = if let (true, Some(own)) = (is_self(&name.chain), &scope.owner) {
                // `self` 是条件样式所在的组件
                ReferenceTarget::Component {
                    id: own.component().to_string(),
                    property: None,
                }
            } else if let Some(target) = self.names.resolve(&name.chain) {
                target
            } else if reading == Reading::Loose {
                continue;
            } else if let Some(items) = scope.items {
                let column = name.chain.join(".");
                match items {
                    Items::Source(source) => model_field(source, &column),
                    Items::Field { source, field } => ReferenceTarget::OptionColumn {
                        source: source.to_string(),
                        field: field.to_string(),
                        column,
                    },
                    Items::Unknown => {
                        let detail = format!(
                            "'{column}' is a column of the option list, but the component does \
                             not say which field the options come from"
                        );
                        self.unresolved(place.2, detail, scope);
                        continue;
                    }
                }
            } else if let Some(source) = scope.data_set {
                from_context = true;
                model_field(source, &name.chain.join("."))
            } else if let Some(param) = self.names.param_named(&name.chain[0]) {
                ReferenceTarget::Param(param.to_string())
            } else {
                let written = name.chain.join(".");
                self.unresolved(
                    place.2,
                    format!(
                        "'{written}' is not a data source, component or parameter of this page, \
                         and no data set surrounds it"
                    ),
                    scope,
                );
                continue;
            };
            self.push_with(target, ReferenceUse::Read, place, from_context, scope);
        }
    }

    fn unresolved(&mut self, path: &str, detail: String, scope: &Scope<'v>) {
        if let Some(owner) = &scope.owner {
            self.result.unresolved.push(UnresolvedName {
                owner: owner.clone(),
                json_path: path.to_string(),
                detail,
            });
        }
    }

    fn push(
        &mut self,
        target: ReferenceTarget,
        usage: ReferenceUse,
        place: (&str, &str, &str),
        scope: &Scope<'v>,
    ) {
        self.push_with(target, usage, place, false, scope);
    }

    fn push_with(
        &mut self,
        target: ReferenceTarget,
        usage: ReferenceUse,
        (key, text, json_path): (&str, &str, &str),
        from_context: bool,
        scope: &Scope<'v>,
    ) {
        let Some(owner) = &scope.owner else { return };
        let to_itself = matches!(
            (owner, &target),
            (ReferenceOwner::Component(own), ReferenceTarget::Component { id, .. }) if own == id
        );
        self.result.found.push(PageReference {
            owner: owner.clone(),
            target,
            usage,
            key: key.to_string(),
            json_path: json_path.to_string(),
            text: text.to_string(),
            from_context,
            to_itself,
        });
    }
}

fn model_field(source: &str, field: &str) -> ReferenceTarget {
    ReferenceTarget::Model {
        source: source.to_string(),
        field: Some(field.to_string()),
    }
}

fn is_self(chain: &[String]) -> bool {
    chain
        .first()
        .is_some_and(|name| name.eq_ignore_ascii_case("self"))
}

/// `<数据源>.` 之后是否就是一个字段名，而不是以它开头的表达式。字段业务名可以含空格和括号。
fn is_plain_field(field: &str) -> bool {
    !field.is_empty() && !field.contains(['=', '<', '>', '!', '\'', '"', '&', '|', '+', '*', ','])
}

/// 按键名约定装表达式的属性：`exp`、`calcExp`、`visibleCondition`……
fn holds_expression(key: &str) -> bool {
    !TEMPLATE_KEYS.contains(&key)
        && (["exp", "condition"].contains(&key)
            || key.ends_with("Exp")
            || key.ends_with("Condition"))
}

/// 动作对它指定的数据集是写还是读；组件（`action_type` 为空）只读。
fn source_use(key: &str, action_type: &str) -> ReferenceUse {
    match (key, action_type) {
        ("targetDataSetId", _)
        | ("dataSet", "insertData" | "updateData" | "deleteData" | "submitData") => {
            ReferenceUse::Write
        }
        _ => ReferenceUse::Read,
    }
}

/// 整个值是组件 id 的属性，以及它对那个组件做什么。
fn component_use(key: &str, in_action: bool) -> Option<ReferenceUse> {
    match key {
        "compId" | "scrollComponent" => Some(ReferenceUse::Control),
        "dialog" | "panelbook" | "targetComponent" if in_action => Some(ReferenceUse::Control),
        "submitComponent"
        | "dataComponent"
        | "listComponent"
        | "importFileComponent"
        | "checkboxComp" => Some(ReferenceUse::Read),
        _ => None,
    }
}
