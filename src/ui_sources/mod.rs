//! 看板（`.dash`）、报表（`.rpt`）与门户（`.tpg` / `.mpg`）的解析。
//!
//! 输出 [`UiDocument`]：页面里有哪些组件、每个组件上写了哪些表达式、表达式用到哪些表和
//! 字段、点击后去哪张页面、门户列出了哪些页面。这里只解析关系，不写图（写图见
//! `scanner/ui.rs`），也不判断哪条表达式算业务指标——那因客户而异。
//!
//! 所有名称都在解析时落到具体对象上：物理列名换成字段业务名，路径换成本次发现的文件。
//! 落不到的一律进 [`UiDocument::unresolved`]，由扫描记成诊断，不猜一个目标。

pub mod expression;
pub mod flow;
mod page;
mod portal;
mod project;

pub(crate) use page::source_clauses;
pub use project::{ModelFields, TableUnresolved, UiProject};

use crate::graph_identity::{self, NodeIdKind, page_local_node_id};
use crate::scripts::ScriptCall;
use crate::superpage::ActionEnabled;
use anyhow::{Context, Result};
use serde_json::{Map, Value};
use std::sync::Arc;

/// 图里能作为导航目标的页面。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageKind {
    /// SuperPage（`.spg`），由 `scanner/spg.rs` 扫描。
    SuperPage,
    Ui(UiKind),
}

impl PageKind {
    pub fn from_path(path: &str) -> Option<Self> {
        if path.ends_with(".spg") {
            Some(Self::SuperPage)
        } else {
            UiKind::from_path(path).map(Self::Ui)
        }
    }

    /// 该页面在图里的节点 id。
    pub fn node_id(self, path: &str) -> String {
        match self {
            Self::SuperPage => format!("page:{path}"),
            Self::Ui(_) => ui_node_id(path),
        }
    }
}

/// 看板、报表、门户四种文件。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiKind {
    Dashboard,
    Report,
    /// PC 门户（`.tpg`）。
    DesktopPortal,
    /// 移动门户（`.mpg`）。
    MobilePortal,
}

impl UiKind {
    /// 与文件发现同一口径：扩展名区分大小写。
    pub fn from_path(path: &str) -> Option<Self> {
        match path.rsplit_once('.')?.1 {
            "dash" => Some(Self::Dashboard),
            "rpt" => Some(Self::Report),
            "tpg" => Some(Self::DesktopPortal),
            "mpg" => Some(Self::MobilePortal),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dashboard => "dashboard",
            Self::Report => "report",
            Self::DesktopPortal | Self::MobilePortal => "portal",
        }
    }

    /// 门户面向的终端。只由门户文件类型决定；页面自己的文件名（例如带不带 `_H5`）
    /// 不说明它是移动端还是 PC 端。
    pub fn device(self) -> Option<&'static str> {
        match self {
            Self::DesktopPortal => Some("desktop"),
            Self::MobilePortal => Some("mobile"),
            Self::Dashboard | Self::Report => None,
        }
    }
}

/// 表和列在图里怎样标识。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TableIdentity {
    /// 表是文件名，列是显示名。只用于没有绑定项目的旧图：不同文件夹里的同名表会混成一张。
    Name,
    /// 表是文件路径，列是数据库列名；两者都取自定义所在的文件，各自唯一。
    File,
}

/// 一个数据模型的身份。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelTarget {
    /// `model:` 之后的部分：物理表见 [`TableIdentity`]，页面内嵌数据流是
    /// `<页面路径>|<来源 id>`。
    pub local: String,
    /// 定义所在的文件。
    pub path: String,
    pub name: String,
    pub identity: TableIdentity,
}

impl ModelTarget {
    /// 表文件定义的模型；`path` 是文件的逻辑路径，表扫描与所有引用者都由这里取得身份。
    pub fn table(path: &str, identity: TableIdentity) -> Result<Self> {
        let path = path.replace('\\', "/");
        let name = file_stem(&path).to_string();
        let local = match identity {
            TableIdentity::Name => name.clone(),
            TableIdentity::File => graph_identity::normalize_project_path(&path)?,
        };
        graph_identity::global_node_id(NodeIdKind::Model, &local)
            .with_context(|| format!("invalid model name for {path}"))?;
        Ok(Self {
            local,
            path,
            name,
            identity,
        })
    }

    /// 页面内嵌的数据流；归属页面，不与别页同名来源混同。
    pub fn embedded(page: &str, source_id: &str, identity: TableIdentity) -> Result<Self> {
        graph_identity::page_local_node_id(NodeIdKind::Model, page, source_id)
            .with_context(|| format!("invalid source id {source_id} in {page}"))?;
        Ok(Self {
            local: format!("{page}|{source_id}"),
            path: page.to_string(),
            name: source_id.to_string(),
            identity,
        })
    }

    pub fn node_id(&self) -> String {
        format!("model:{}", self.local)
    }

    /// 归属这个模型的其他节点的 id：参数、加工步骤、条件。
    pub fn owned_node_id(&self, kind: NodeIdKind, local: &str) -> String {
        // 页面里的模型已经用掉了 `|`
        let separator = if self.local.contains('|') { '.' } else { '|' };
        format!("{}:{}{separator}{local}", kind.as_str(), self.local)
    }

    /// 列的节点 id；`column` 是 [`columns`] 给出的标识。
    pub fn field_node_id(&self, column: &str) -> String {
        graph_identity::field_node_id(&self.local, column)
    }
}

/// 模型定义里的每一列和它的标识。`definition` 的度量须已并入 `dimensions`。
///
/// 按文件标识时取数据库列名：页面和报表引用列时写的就是它。没有写数据库列名，或同一个
/// 数据库列名登记了两次时，用显示名。
pub fn columns(definition: &Value, identity: TableIdentity) -> Vec<(String, &Value)> {
    let mut used = std::collections::HashSet::new();
    project::items(definition, "dimensions")
        .filter_map(|column| {
            let text = |key: &str| column.get(key).and_then(Value::as_str);
            let name = text("name");
            let key = match (identity, text("dbfield")) {
                (TableIdentity::File, Some(dbfield))
                    if !dbfield.is_empty()
                        && !dbfield.contains('|')
                        && used.insert(dbfield.to_lowercase()) =>
                {
                    dbfield
                }
                _ => name?,
            };
            Some((key.to_string(), column))
        })
        .collect()
}

/// 数据流读取的一张表。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlowInput<'v> {
    /// 引用在数据流所在对象里的位置。
    pub json_path: String,
    /// 源文件里的写法。
    pub reference: &'v str,
}

/// 数据流各节点用 `moduleTablePath` 指定的表。
pub fn flow_inputs(definition: &Value) -> Vec<FlowInput<'_>> {
    let nodes = definition
        .pointer("/dataFlow/nodes")
        .and_then(Value::as_object);
    nodes
        .into_iter()
        .flatten()
        .filter_map(|(node_id, node)| {
            Some(FlowInput {
                json_path: format!("dataFlow.nodes.{node_id}.moduleTablePath"),
                reference: node.get("moduleTablePath")?.as_str()?,
            })
        })
        .collect()
}

/// 表达式里的一个名称指向的对象。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Field {
        model: Arc<ModelTarget>,
        /// 列的标识，见 [`columns`]。
        field: String,
        /// 列的显示名；表达式改写成给人看的写法时用它。
        name: String,
    },
    /// 只提到模型，或模型的隐式列（如 `$ROWCOUNT`）。
    Model(Arc<ModelTarget>),
    Component {
        id: String,
        property: Option<String>,
    },
    /// 本页参数，以参数名（不是 `param1` 这类内部 id）标识。
    Param(String),
    /// 本页另一条表达式：被引用的单元格、自定义字段或同组件的数据项。
    Expression(String),
    /// 登录用户的属性，如 `$user.id`。
    User(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reference {
    /// 原文写法，带类别前缀，如 `model:model1.INCOME`、`cell:C5`。
    pub symbol: String,
    pub target: Target,
}

/// 表达式、动作、组件的归属。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Owner {
    Page,
    Component(String),
    /// `(组件 id, 动作 id)`。
    Action(String, String),
}

/// 表达式的用途。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    Value,
    CustomField,
    Filter,
    SourceFilter,
    Having,
    Sort,
    Style,
    Visible,
    ItemFilter,
    DefaultPanel,
    ActionCondition,
    ActionValue,
    /// 文字中的 `${...}`。
    Text,
}

impl Purpose {
    /// `(condition_type, effect_type)`；`.spg` 已有的种类沿用同一写法。
    pub fn labels(self) -> (&'static str, &'static str) {
        match self {
            Self::Value => ("FieldExp", "Compute"),
            Self::CustomField => ("CustomFieldExp", "Compute"),
            Self::Filter => ("ComponentFilter", "Filter"),
            Self::SourceFilter => ("SourceFilterExp", "Filter"),
            Self::Having => ("HavingFilter", "Filter"),
            Self::Sort => ("SortExp", "Sort"),
            Self::Style => ("StyleCondition", "Style"),
            Self::Visible => ("VisibleCondition", "Show"),
            Self::ItemFilter => ("ItemFilter", "Filter"),
            Self::DefaultPanel => ("DefaultPanelCondition", "DefaultPanel"),
            Self::ActionCondition => ("ActionConditionExp", "Execute"),
            Self::ActionValue => ("ActionValueExp", "Execute"),
            Self::Text => ("TextMacro", "Display"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct UiExpression {
    /// 条件节点的局部名，见 `graph_identity::id_shape_problem` 的 `cond` 文法。
    pub local: String,
    pub owner: Owner,
    pub purpose: Purpose,
    pub raw: String,
    /// 来源名换成表名、物理列名换成业务名之后的写法。
    pub normalized: String,
    pub json_path: String,
    /// 源文件里紧挨着表达式的说明性属性（标题、单位、聚合方式、单元格地址等）。
    pub attributes: Map<String, Value>,
    pub references: Vec<Reference>,
}

#[derive(Debug, Clone)]
pub struct UiComponent {
    pub id: String,
    pub component_type: String,
    pub json_path: String,
    pub parent: Option<String>,
    pub properties: Map<String, Value>,
}

#[derive(Debug, Clone)]
pub struct UiAction {
    pub component: String,
    pub id: String,
    pub action_type: String,
    /// 设计者给动作起的名称。
    pub title: Option<String>,
    pub enabled: ActionEnabled,
    /// 在组件动作列表里的位置，从 1 开始。
    pub order: usize,
    pub trigger: String,
    pub condition: Option<String>,
    pub wait_prev: Option<String>,
    pub wait_status: Option<String>,
    /// 动作作用的组件与作用方式。
    pub effects: Vec<(ActionEffect, String)>,
    /// 动作赋值的参数名与所赋的值（源文件写法）。
    pub assignments: Vec<(String, String)>,
    pub script_call: Option<ScriptCall>,
}

/// 动作对组件的作用。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionEffect {
    SwitchesPanel,
    SetsProperty,
    Filters,
    /// 只读取组件当前的数据，不改变它。
    Exports,
}

#[derive(Debug, Clone)]
pub struct UiParam {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
}

/// 页面 `sources` 中的一项。
#[derive(Debug, Clone)]
pub struct UiSource {
    pub id: String,
    pub model: Arc<ModelTarget>,
    pub origin: SourceOrigin,
}

#[derive(Debug, Clone)]
pub enum SourceOrigin {
    /// 引用物理表；内容是源文件里的写法。
    Table(String),
    /// 定义写在页面里的数据流。
    Embedded(EmbeddedModel),
}

#[derive(Debug, Clone)]
pub struct EmbeddedModel {
    pub fields: Vec<Value>,
    /// `(源文件写法, 输入表)`。
    pub inputs: Vec<(String, Arc<ModelTarget>)>,
    /// 加工步骤、公式和列的来源。
    pub logic: flow::FlowLogic,
}

/// 从本页到另一张页面。
#[derive(Debug, Clone)]
pub struct UiLink {
    pub json_path: String,
    pub kind: PageKind,
    pub target: String,
    pub via: LinkVia,
}

#[derive(Debug, Clone)]
pub enum LinkVia {
    /// 点击动作跳转。
    Action {
        component: String,
        action: String,
        /// 文件里写的原始引用，例如 `$ANA:/明细.rpt`。
        reference: String,
        params: Vec<PassedParam>,
    },
    /// 组件内嵌（iframe）。
    Embed {
        component: String,
        params: Vec<PassedParam>,
    },
    /// 门户菜单。
    Menu(MenuEntry),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PassedParam {
    pub name: String,
    pub value: String,
    /// 目标页面是否声明了这个参数；目标是 `.spg` 时未核对。
    pub declared: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuEntry {
    /// 从根到该项的菜单标题。
    pub menu_path: Vec<String>,
    pub visibility: Visibility,
    /// 门户挂载的是整个文件夹时，文件夹的路径。
    pub via_folder: Option<String>,
}

/// 菜单项是否显示，已计入各级上级菜单。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Visibility {
    #[default]
    Visible,
    Hidden,
    /// 满足全部条件时显示。
    Conditional(Vec<String>),
}

/// 没有落到具体对象上的引用。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unresolved {
    pub json_path: String,
    pub detail: String,
}

/// 一个文件的解析结果。
#[derive(Debug, Clone)]
pub struct UiDocument {
    /// 归一化的逻辑路径。
    pub path: String,
    pub name: String,
    pub kind: UiKind,
    pub params: Vec<UiParam>,
    pub sources: Vec<UiSource>,
    pub components: Vec<UiComponent>,
    pub actions: Vec<UiAction>,
    pub expressions: Vec<UiExpression>,
    pub links: Vec<UiLink>,
    pub unresolved: Vec<Unresolved>,
    /// 重复的组件 id 所在位置；后出现的组件改用带序号的 id。
    pub duplicate_components: Vec<String>,
}

impl UiDocument {
    fn new(path: &str, kind: UiKind) -> Self {
        Self {
            path: path.to_string(),
            name: file_stem(path).to_string(),
            kind,
            params: Vec::new(),
            sources: Vec::new(),
            components: Vec::new(),
            actions: Vec::new(),
            expressions: Vec::new(),
            links: Vec::new(),
            unresolved: Vec::new(),
            duplicate_components: Vec::new(),
        }
    }

    pub fn action_node_id(&self, component: &str, action: &str) -> Result<String> {
        let component = page_local_node_id(NodeIdKind::Action, &self.path, component)?;
        Ok(format!("{component}|{action}"))
    }

    fn report(&mut self, json_path: &str, detail: impl Into<String>) {
        self.unresolved.push(Unresolved {
            json_path: json_path.to_string(),
            detail: detail.into(),
        });
    }
}

/// 解析一个看板、报表或门户文件。
///
/// # Errors
///
/// 扩展名不属于这四种、内容不是 JSON 对象，或页面内的 id 无法构成合法的图身份时返回错误；
/// 引用解析不了不算错误，记在 [`UiDocument::unresolved`]。
pub fn parse(project: &UiProject<'_>, path: &str, content: &[u8]) -> Result<UiDocument> {
    let path = graph_identity::normalize_project_path(path)
        .with_context(|| format!("invalid path {path}"))?;
    let kind = UiKind::from_path(&path)
        .with_context(|| format!("{path} is not a dashboard, report or portal"))?;
    let mut value: Value =
        crate::metadata_json::parse(content).with_context(|| format!("invalid JSON in {path}"))?;
    if !value.is_object() {
        anyhow::bail!("{path} must have a JSON object root");
    }
    // 报表单元格的开关由报表自己的代码处理，没有核对过，不按这套规则去掉
    if kind == UiKind::Dashboard {
        crate::superpage::switches::remove_switched_off(&mut value);
    }
    match kind {
        UiKind::Dashboard | UiKind::Report => page::parse(project, &path, kind, &value),
        UiKind::DesktopPortal | UiKind::MobilePortal => {
            Ok(portal::parse(project, &path, kind, &value))
        }
    }
}

pub fn ui_node_id(path: &str) -> String {
    format!("ui:{path}")
}

fn file_stem(path: &str) -> &str {
    let name = path.rsplit_once('/').map_or(path, |(_, name)| name);
    name.rsplit_once('.').map_or(name, |(stem, _)| stem)
}

/// 非空字符串属性。
fn text<'v>(value: &'v Value, key: &str) -> Option<&'v str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
}
