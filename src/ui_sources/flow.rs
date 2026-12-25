//! 数据流（`dataFlow.nodes`）与表定义里的数据逻辑：过滤、关联、计算列、汇总、更新，
//! 以及每个输出列的来源。
//!
//! 平台在流程的每个节点上都存了完整的字段清单：不是计算列就有 `inputField`，计算列有 `exp`，
//! 多个输入时 `inputNode` 写明来自哪个输入的别名。因此列的来源可以逐节点精确回溯，不需要
//! 猜测；回溯不下去的一律记进 [`FlowLogic::unresolved`]。
//!
//! 流程内部的列只有显示名，跨节点会改名，所以不给它们建节点：表达式和输出列直接指向最初的
//! 表列，或指向中途算出这一列的那条表达式。

use super::expression::{self, NameUse};
use super::project::items;
use super::{ModelFields, ModelTarget, UiProject, Unresolved, columns, text};
use crate::graph_identity::database_table_id;
use anyhow::Result;
use serde_json::{Map, Value, json};
use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

/// 表达式的用途。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlowPurpose {
    /// 节点的过滤条件，作用在该节点自己的输出列上。
    StepFilter,
    JoinCondition,
    ComputedColumn,
    AggregateColumn,
    SplitColumn,
    /// 行转列：某类行的值成为一列。
    PivotColumn,
    /// 列转行：几列的名称或值排成一列。
    UnpivotColumn,
    UpdateCondition,
    UpdateAssignment,
    /// 表文件自己登记的计算列。
    TableColumn,
    /// 表文件自己登记的过滤条件。
    TableFilter,
    /// 新增数据时列的默认值。
    ColumnDefault,
}

impl FlowPurpose {
    /// `(condition_type, effect_type)`。
    pub fn labels(self) -> (&'static str, &'static str) {
        match self {
            Self::StepFilter => ("StepFilter", "Filter"),
            Self::JoinCondition => ("JoinCondition", "Join"),
            Self::ComputedColumn => ("ComputedColumn", "Compute"),
            Self::AggregateColumn => ("AggregateColumn", "Compute"),
            Self::SplitColumn => ("SplitColumn", "Compute"),
            Self::PivotColumn => ("PivotColumn", "Compute"),
            Self::UnpivotColumn => ("UnpivotColumn", "Compute"),
            Self::UpdateCondition => ("UpdateCondition", "Filter"),
            Self::UpdateAssignment => ("UpdateAssignment", "Write"),
            Self::TableColumn => ("TableColumnExp", "Compute"),
            Self::TableFilter => ("TableFilter", "Filter"),
            Self::ColumnDefault => ("ColumnDefault", "Default"),
        }
    }
}

/// 表达式或列所依赖的对象。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlowTarget {
    Column {
        model: Arc<ModelTarget>,
        /// 列的标识，见 [`super::columns`]。
        column: String,
        /// 列的显示名。
        name: String,
    },
    /// 同一定义里另一条表达式的局部名。
    Expression(String),
    /// 列由整个节点产生，看不到更细的来源：SQL、脚本、文件、直接读的数据库表。
    Step(String),
    /// 数据流自己的参数。
    Param(String),
    /// 登录用户的属性，如 `user.id`。
    User(String),
}

/// 列或引用的一个来源。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Origin {
    pub target: FlowTarget,
    /// 来源在流程里的写法：`<节点别名>.<列显示名>`。同一张表读两次时靠它区分。
    pub via: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepInput {
    /// 另一个节点的 id。
    Step(String),
    /// 表文件，以及源文件里的写法。
    Table(Arc<ModelTarget>, String),
    /// 数据库里的表。
    Database {
        id: String,
        table: String,
        datasource: String,
        schema: String,
    },
}

#[derive(Debug, Clone)]
pub struct FlowStep {
    /// 节点在流程里的 id，由平台生成，不随改名变化。
    pub key: String,
    pub alias: String,
    pub meta: Map<String, Value>,
    pub inputs: Vec<StepInput>,
}

#[derive(Debug, Clone)]
pub struct FlowExpression {
    /// 条件节点局部名（不含页面数据源前缀），见 `graph_identity::id_shape_problem`。
    pub local: String,
    /// 所在的节点；表自己登记的表达式没有。
    pub step: Option<String>,
    pub purpose: FlowPurpose,
    pub raw: String,
    /// 引用换成 `<表名>.<列显示名>` 之后的写法。
    pub normalized: String,
    pub json_path: String,
    pub attributes: Map<String, Value>,
    /// `(源文件写法, 对象)`。
    pub references: Vec<(String, FlowTarget)>,
}

#[derive(Debug, Clone)]
pub struct FlowParam {
    pub name: String,
    pub meta: Map<String, Value>,
}

/// 一个表文件或一个页面内数据流的数据逻辑。
#[derive(Debug, Clone, Default)]
pub struct FlowLogic {
    pub steps: Vec<FlowStep>,
    pub expressions: Vec<FlowExpression>,
    pub params: Vec<FlowParam>,
    /// 输出列的标识与来源；直接存放在数据库里的列没有来源，不在其中。
    pub columns: Vec<(String, Vec<Origin>)>,
    /// 输出列的标识，与它的取值所对应的维表（及源文件写法）。
    pub dimension_tables: Vec<(String, Arc<ModelTarget>, String)>,
    pub unresolved: Vec<Unresolved>,
    /// 查过的表文件，含不存在的：它们变化时要重新解析。
    pub consulted: BTreeSet<String>,
}

/// 读懂的节点类型；其余类型仍建节点，但报告「没有读」。
const KNOWN_STEP_TYPES: [&str; 14] = [
    "Agg",
    "ColToRow",
    "DbTable",
    "Distinct",
    "FileInput",
    "Join",
    "ModelTable",
    "Output",
    "RowToCol",
    "Script",
    "Select",
    "Sql",
    "Union",
    "Update",
];

/// 列加工里只改变列的值或类型、不产生表达式的操作，连同说明一起记在节点上。
const EXPRESSION_ACTIONS: [&str; 5] = [
    "Filter",
    "AddField",
    "TransformToCalculatedField",
    "SplitField",
    "ExcludeEmpty",
];

/// 解析 `definition`（`.tbl` 的内容，或页面数据源的 `content`）。`file` 是它所在的文件，
/// 相对路径由此展开；`json_path` 是定义在文件里的位置，顶层为空。
///
/// # Errors
///
/// 名称不能构成合法的节点 id 时返回错误；引用落空不算错误，记在 [`FlowLogic::unresolved`]。
pub fn parse(
    project: &UiProject<'_>,
    file: &str,
    own: &ModelTarget,
    definition: &Value,
    json_path: &str,
) -> Result<FlowLogic> {
    let prefix = match json_path {
        "" => String::new(),
        path => format!("{path}."),
    };
    let mut locations = HashMap::new();
    for list in ["dimensions", "measures"] {
        for (at, column) in items(definition, list).enumerate() {
            let location = || format!("{prefix}{list}[{at}]");
            if let Some(name) = text(column, "name") {
                locations.entry(name.to_string()).or_insert_with(location);
            }
        }
    }
    let definition = crate::tbl_single::with_all_fields(definition.clone());
    let mut logic = FlowLogic {
        params: params(&definition),
        ..FlowLogic::default()
    };
    let nodes = nodes(&definition);
    let resolver = Resolver {
        project,
        file,
        own: Arc::new(ModelFields::new(own.clone(), definition.clone())),
        params: logic
            .params
            .iter()
            .map(|param| (param.name.to_lowercase(), param.name.clone()))
            .collect(),
        nodes: &nodes,
        locations,
        notes: RefCell::default(),
    };
    for node in &nodes {
        let json_path = format!("{prefix}dataFlow.nodes.{}", node.key);
        logic.steps.push(resolver.step(node, &json_path)?);
        resolver.expressions(node, &json_path, &mut logic.expressions);
    }
    resolver.table_expressions(&definition, &prefix, &mut logic.expressions);
    resolver.outputs(&definition, &mut logic);
    let notes = resolver.notes.into_inner();
    logic.unresolved = notes.unresolved;
    logic.consulted = notes.consulted;
    Ok(logic)
}

fn params(definition: &Value) -> Vec<FlowParam> {
    items(definition, "parameters")
        .filter_map(|param| {
            let name = text(param, "name").filter(|name| !name.contains('|'))?;
            let mut meta = Map::from_iter([("declared".to_string(), json!(true))]);
            for key in ["dataType", "defaultValue", "desc"] {
                if let Some(value) = param.get(key).filter(|value| !is_blank(value)) {
                    meta.insert(key.to_string(), value.clone());
                }
            }
            Some(FlowParam {
                name: name.to_string(),
                meta,
            })
        })
        .collect()
}

/// 流程里的一个节点，以及按显示名找字段的索引。
struct Node<'v> {
    /// 在流程里的次序，从 0 开始。
    at: usize,
    key: &'v str,
    alias: &'v str,
    kind: &'v str,
    value: &'v Value,
    fields: Vec<NodeField<'v>>,
    /// 小写显示名到 `fields` 的下标。
    positions: HashMap<String, usize>,
    /// 列加工逐步执行，改名之前写的公式用的是当时的列名：小写最终列名到写公式时的名称。
    earlier_names: HashMap<String, EarlierNames>,
    /// 输入节点在 `nodes` 里的下标；指向不存在节点的输入为空，位置保留给并集的列对应。
    inputs: Vec<Option<usize>>,
    /// 有输出节点的流程里，结果用不到的节点。
    unused: bool,
}

struct NodeField<'v> {
    value: &'v Value,
    /// 原始数组名与数组内下标，度量和维度分开保存时不能用合并后的下标。
    location: (&'static str, usize),
    /// 列的公式，写在列上或新增它的加工步骤里。
    formula: Option<&'v str>,
    /// 列在输入里的名称。
    input: Option<&'v str>,
    /// 在这个节点里算出来的字段：表达式的局部名。从输入原样带过来的字段为空。
    computed: Option<String>,
}

impl<'v> Node<'v> {
    /// 全部字段均被平台剔除时，不能按“没有提供字段清单”透传上游列。
    fn unlisted(&self) -> bool {
        self.fields.is_empty()
            && ["fields", "dimensions", "measures"]
                .iter()
                .all(|list| items(self.value, list).next().is_none())
    }

    fn field(&self, name: &str) -> Option<&NodeField<'v>> {
        let position = self.positions.get(&name.to_lowercase())?;
        self.fields.get(*position)
    }
}

/// 全部节点，输入在前、输出在后；次序只由文件内容决定。
fn nodes(definition: &Value) -> Vec<Node<'_>> {
    let Some(all) = definition
        .pointer("/dataFlow/nodes")
        .and_then(Value::as_object)
    else {
        return Vec::new();
    };
    let input_keys = |key: &str| -> Vec<&str> {
        let inputs = all.get(key).map(|node| items(node, "inputNodes"));
        inputs
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect()
    };
    let mut order: Vec<&str> = Vec::new();
    let mut seen = HashSet::new();
    // 后序遍历：`(节点, 输入是否已展开)`
    let mut stack: Vec<(&str, bool)> = all.keys().rev().map(|key| (key.as_str(), false)).collect();
    while let Some((key, expanded)) = stack.pop() {
        if expanded {
            order.push(key);
        } else if seen.insert(key) {
            stack.push((key, true));
            let inputs = input_keys(key).into_iter().rev();
            stack.extend(inputs.filter_map(|input| {
                all.get_key_value(input)
                    .map(|(input, _)| (input.as_str(), false))
            }));
        }
    }
    let position: HashMap<&str, usize> = order
        .iter()
        .enumerate()
        .map(|(at, key)| (*key, at))
        .collect();
    let kind = |key: &str| {
        all.get(key)
            .and_then(|node| text(node, "type"))
            .unwrap_or("")
    };

    let mut used: HashSet<&str> = HashSet::new();
    let mut pending: Vec<&str> = order
        .iter()
        .copied()
        .filter(|key| kind(key) == "Output")
        .collect();
    let has_output = !pending.is_empty();
    while let Some(key) = pending.pop() {
        if used.insert(key) {
            pending.extend(
                input_keys(key)
                    .into_iter()
                    .filter(|input| all.contains_key(*input)),
            );
        }
    }
    let mut found: Vec<Node> = Vec::new();
    for (at, key) in order.into_iter().enumerate() {
        let Some(value) = all.get(key) else {
            continue;
        };
        // 遍历依赖时能略过非字符串，记录输入位置时必须保留空位，否则并集会串列。
        let inputs: Vec<Option<usize>> = items(value, "inputNodes")
            .map(|input| position.get(input.as_str()?).copied())
            .collect();
        // 输入排在前面，已经读过；没有列清单的输入说不准有没有这一列，当作有
        let feeds = inputs
            .iter()
            .flatten()
            .filter_map(|input| found.get(*input));
        let feeds: Vec<&Node> = feeds.collect();
        let given = |name: &str| {
            let has = |feed: &&Node| feed.unlisted() || feed.field(name).is_some();
            feeds.is_empty() || feeds.iter().any(has)
        };
        let fields = node_fields(key, kind(key), value, given);
        let mut positions = HashMap::new();
        for (at, field) in fields.iter().enumerate() {
            if let Some(name) = text(field.value, "name") {
                positions.entry(name.to_lowercase()).or_insert(at);
            }
        }
        found.push(Node {
            at,
            key,
            alias: text(value, "alias").unwrap_or(key),
            kind: kind(key),
            value,
            earlier_names: earlier_names(value, &fields),
            fields,
            positions,
            inputs,
            unused: has_output && !used.contains(key),
        });
    }
    found
}

/// 某条公式写下时，与输入列名不同的那些名称；键是小写列名。
type EarlierNames = HashMap<String, EarlierColumn>;

/// 列加工过程中的一列。
#[derive(Debug, Clone, PartialEq, Eq)]
enum EarlierColumn {
    /// 输入里的列，以及它在输入里的名称。
    Input(String),
    /// 这个节点里算出来的列，以及它最后的名称。
    Computed(String),
    /// 名称已经让出：列改了名，或被删除。
    Gone,
}

/// 按次序重放改名、新增、删除，得到每条公式写下时各个名称指哪一列。
///
/// 只收公式与最终字段上一致的列；平台改写过的公式用的是最终列名。
fn earlier_names(node: &Value, fields: &[NodeField]) -> HashMap<String, EarlierNames> {
    // 算出来的列先用序号代替最后的名称，全部重放完才知道
    let mut names: HashMap<String, EarlierColumn> = HashMap::new();
    let mut computed: Vec<(EarlierNames, &str)> = Vec::new();
    for step in items(node, "steps") {
        let columns = || items(step, "fields").filter_map(Value::as_str);
        let added = match text(step, "type") {
            Some("AddField") => step
                .get("addField")
                .and_then(|field| Some((text(field, "name")?, text(field, "exp")?))),
            Some("TransformToCalculatedField") => step
                .get("transformFieldInfo")
                .and_then(|field| Some((columns().next()?, text(field, "exp")?))),
            _ => None,
        };
        if let Some((name, exp)) = added {
            let serial = EarlierColumn::Computed(computed.len().to_string());
            computed.push((names.clone(), exp));
            names.insert(name.to_lowercase(), serial);
        }
        if let Some(split) = step.get("split") {
            let children = items(split, "childFields").filter_map(Value::as_str);
            for child in children.chain(text(split, "resultOrderField")) {
                let serial = EarlierColumn::Computed(computed.len().to_string());
                computed.push((HashMap::new(), ""));
                names.insert(child.to_lowercase(), serial);
            }
        }
        let renamed = step
            .get("refactor")
            .and_then(|change| text(change, "rename"));
        if let (Some(from), Some(to)) = (columns().next(), renamed) {
            let unchanged = || EarlierColumn::Input(from.to_string());
            let column = names.remove(&from.to_lowercase()).unwrap_or_else(unchanged);
            names.insert(from.to_lowercase(), EarlierColumn::Gone);
            names.insert(to.to_lowercase(), column);
        }
        if text(step, "type") == Some("RemoveField") {
            for column in columns() {
                names.insert(column.to_lowercase(), EarlierColumn::Gone);
            }
        }
    }
    let final_names: HashMap<String, String> = names
        .into_iter()
        .filter_map(|(name, column)| match column {
            EarlierColumn::Computed(serial) => Some((serial, name)),
            _ => None,
        })
        .collect();
    let final_exps: HashMap<String, &str> = fields
        .iter()
        .filter_map(|field| Some((text(field.value, "name")?.to_lowercase(), field.formula?)))
        .collect();
    let mut found = HashMap::new();
    for (serial, (mut names, exp)) in computed.into_iter().enumerate() {
        let Some(name) = final_names.get(&serial.to_string()) else {
            continue;
        };
        if final_exps.get(name) != Some(&exp) {
            continue;
        }
        for column in names.values_mut() {
            if let EarlierColumn::Computed(serial) = column {
                *column = match final_names.get(serial) {
                    Some(name) => EarlierColumn::Computed(name.clone()),
                    None => EarlierColumn::Gone,
                };
            }
        }
        found.insert(name.clone(), names);
    }
    found
}

fn node_fields<'v>(
    key: &str,
    kind: &str,
    node: &'v Value,
    given: impl Fn(&str) -> bool,
) -> Vec<NodeField<'v>> {
    let mut used: HashMap<String, usize> = HashMap::new();
    let listed = items(node, "fields").next().is_some();
    // 有的文件只写了 `dimensions` 与 `measures`，内容与 `fields` 相同
    let lists: &[&'static str] = if listed {
        &["fields"]
    } else {
        &["dimensions", "measures"]
    };
    lists
        .iter()
        .flat_map(|&list| {
            items(node, list)
                .enumerate()
                .map(move |(at, field)| ((list, at), field))
        })
        // DataFlowNodeImpl.loadFields 仍加载由原表变化引起的失效字段。
        // 先 enumerate 再过滤，诊断和公式位置继续指向原文件。
        .filter(|(_, field)| {
            !flag(field, "invalid", false) || flag(field, "isOriginalFieldInvalid", false)
        })
        .map(|(location, value)| {
            let mut formula = text(value, "exp");
            let mut input = text(value, "inputField");
            // 有的文件把来源写成最后的列名，输入里没有这一列；怎么来的只写在加工步骤里
            if let (None, Some(name)) = (formula, input)
                && !given(name)
            {
                (formula, input) = before_steps(node, name);
            }
            let column = text(value, "dbfield").or_else(|| text(value, "name"));
            let computed = column
                .filter(|_| formula.is_some() || is_computed(kind, node, value))
                .map(|column| {
                    // `|` 是节点 id 的分隔符
                    let column = column.replace('|', "_");
                    let count = used.entry(column.clone()).or_default();
                    let local = format!("{key}#column.{column}#{count}");
                    *count += 1;
                    local
                });
            NodeField {
                value,
                location,
                formula,
                input,
                computed,
            }
        })
        .collect()
}

#[derive(Default)]
struct Notes {
    unresolved: Vec<Unresolved>,
    consulted: BTreeSet<String>,
}

/// 表达式里的一个名称指向的对象。
#[derive(Default)]
struct Named {
    /// 名称所指的列、参数或用户属性。
    origins: Vec<Origin>,
    /// 名称末尾有几段是列的属性，如 `[客户].[手机号]` 里的 `手机号`。
    attributes: usize,
    /// 属性经维表取得时，维表里的那一列。
    looked_up: Option<Origin>,
}

impl Named {
    fn only(target: FlowTarget, via: String) -> Self {
        Self {
            origins: vec![Origin { target, via }],
            ..Self::default()
        }
    }
}

struct Resolver<'a, 'p> {
    project: &'a UiProject<'p>,
    file: &'a str,
    own: Arc<ModelFields>,
    /// 小写参数名到登记的写法。
    params: HashMap<String, String>,
    nodes: &'a [Node<'a>],
    /// 列的显示名到它在文件里的位置。
    locations: HashMap<String, String>,
    notes: RefCell<Notes>,
}

impl Resolver<'_, '_> {
    fn report(&self, json_path: &str, detail: impl Into<String>) {
        let problem = Unresolved {
            json_path: json_path.to_string(),
            detail: detail.into(),
        };
        let unresolved = &mut self.notes.borrow_mut().unresolved;
        if !unresolved.contains(&problem) {
            unresolved.push(problem);
        }
    }

    fn location(&self, column: &str) -> &str {
        self.locations
            .get(column)
            .map_or("dimensions", String::as_str)
    }

    /// 引用指向的表文件；指不到时给出原因。
    fn table(&self, from: &str, reference: &str) -> Result<Arc<ModelFields>, String> {
        if let Ok(path) = self.project.resolve_path(from, reference) {
            self.notes.borrow_mut().consulted.insert(path);
        }
        let target = self
            .project
            .resolve_table(from, reference)
            .map_err(|problem| problem.to_string())?;
        self.project
            .table(&target.path)
            .map_err(|problem| format!("{problem:#}"))
    }

    fn step(&self, node: &Node<'_>, json_path: &str) -> Result<FlowStep> {
        let mut meta = Map::from_iter([
            ("step_type".to_string(), json!(node.kind)),
            ("order".to_string(), json!(node.at + 1)),
        ]);
        let mut keep = |key: &str, value: Option<Value>| {
            if let Some(value) = value.filter(|value| !is_blank(value)) {
                meta.insert(key.to_string(), value);
            }
        };
        let value = node.value;
        // 该是列表或文字的地方写了别的东西：不写进图，报告这一处
        let written = |pointer: &str, is_expected: fn(&Value) -> bool| {
            let written = value.pointer(pointer).filter(|value| !value.is_null())?;
            if !is_expected(written) {
                let place = pointer.replace('/', ".");
                self.report(
                    &format!("{json_path}{place}"),
                    "setting is not readable: a list or a text was expected".to_string(),
                );
                return None;
            }
            Some(written.clone())
        };
        let comment = text(value, "comment").or_else(|| text(value, "note"));
        keep("comment", comment.map(|comment| json!(comment)));
        match node.kind {
            "Join" => keep("joins", Some(joins(value))),
            "Union" => keep("union_type", value.get("unionType").cloned()),
            "Distinct" => {
                keep("distinct_by", written("/distinctFields", Value::is_array));
                let sorts = items(value, "distinctSorts").filter_map(|sort| {
                    let direction = text(sort, "type").unwrap_or("asc");
                    Some(json!(format!("{} {direction}", text(sort, "exp")?)))
                });
                keep("keep_first_by", Some(sorts.collect()));
            }
            "Agg" => keep("group_by", written("/groupFields", Value::is_array)),
            "RowToCol" => {
                let kept = written("/rowToColInfo/retainFields", Value::is_array);
                keep("group_by", kept);
            }
            "Sql" => {
                keep("sql", written("/sql", Value::is_string));
                keep("datasource", written("/datasource", Value::is_string));
            }
            "FileInput" => keep("file_name", written("/fileName", Value::is_string)),
            "Script" => keep("script_name", written("/scriptName", Value::is_string)),
            _ => {}
        }
        let changes = items(value, "steps").filter(|change| {
            let kind = text(change, "type").unwrap_or("");
            !EXPRESSION_ACTIONS.contains(&kind)
        });
        let changes = changes.map(|change| {
            let mut change = change.clone();
            if let Some(change) = change.as_object_mut() {
                // 修改前的属性只供编辑器撤销
                change.remove("originFieldInfo");
            }
            change
        });
        keep("changes", Some(changes.collect()));
        if node.unused {
            keep("unused", Some(json!(true)));
        }
        if !node.kind.is_empty() && !KNOWN_STEP_TYPES.contains(&node.kind) {
            self.report(
                json_path,
                format!("dataflow step type {} is not read", node.kind),
            );
        }

        let mut inputs: Vec<StepInput> = Vec::new();
        for (at, input) in items(value, "inputNodes").enumerate() {
            match node.inputs.get(at).copied().flatten() {
                Some(input) => inputs.push(StepInput::Step(self.nodes[input].key.to_string())),
                None => self.report(
                    &format!("{json_path}.inputNodes[{at}]"),
                    format!("dataflow step does not exist: {input}"),
                ),
            }
        }
        if let Some(reference) = text(value, "moduleTablePath") {
            // 指不到的表已由数据流的输入表报告
            if let Ok(table) = self.table(self.file, reference) {
                inputs.push(StepInput::Table(
                    table.target.clone(),
                    reference.to_string(),
                ));
            }
        }
        if node.kind == "DbTable"
            && let Some(table) = text(value, "dbTableName")
        {
            let datasource = text(value, "datasource").unwrap_or("");
            let schema = text(value, "dbSchema").unwrap_or("");
            inputs.push(StepInput::Database {
                id: database_table_id(datasource, schema, table)?,
                table: table.to_string(),
                datasource: datasource.to_string(),
                schema: schema.to_string(),
            });
        }
        Ok(FlowStep {
            key: node.key.to_string(),
            alias: node.alias.to_string(),
            meta,
            inputs,
        })
    }

    fn expressions(&self, node: &Node<'_>, json_path: &str, found: &mut Vec<FlowExpression>) {
        let mut add =
            |local: String, purpose, path: String, raw: String, attributes, own_column| {
                let mut expression = FlowExpression {
                    local,
                    step: Some(node.key.to_string()),
                    purpose,
                    normalized: raw.clone(),
                    raw,
                    json_path: format!("{json_path}.{path}"),
                    attributes,
                    references: Vec::new(),
                };
                self.link(node, own_column, &mut expression);
                found.push(expression);
            };
        let named = |local: &str| format!("{}#{local}", node.key);
        let none = Map::new;
        if let Some(raw) = node.value.get("filter").and_then(super::page::filter_text) {
            let purpose = FlowPurpose::StepFilter;
            add(
                named("filter#0"),
                purpose,
                "filter".into(),
                raw,
                none(),
                None,
            );
        }
        let mut excluded = 0;
        for (at, change) in items(node.value, "steps").enumerate() {
            let raw = match text(change, "type") {
                Some("ExcludeEmpty") => {
                    let fields = items(change, "fields").filter_map(Value::as_str);
                    let fields = fields.map(|field| format!("{} is not null", bracketed(field)));
                    Some(fields.collect::<Vec<_>>().join(" AND "))
                }
                _ => text(change, "filter").map(str::to_string),
            };
            if let Some(raw) = raw.filter(|raw| !raw.is_empty()) {
                excluded += 1;
                let local = named(&format!("filter#{excluded}"));
                let path = format!("steps[{at}]");
                add(local, FlowPurpose::StepFilter, path, raw, none(), None);
            }
        }
        for (at, join) in items(node.value, "joinConditions").enumerate() {
            if let Some(raw) = super::page::filter_text(join) {
                let mut attributes = Map::new();
                for (key, source) in [
                    ("join_type", "joinType"),
                    ("left", "leftTable"),
                    ("right", "rightTable"),
                ] {
                    if let Some(value) = text(join, source) {
                        attributes.insert(key.to_string(), json!(value));
                    }
                }
                let path = format!("joinConditions[{at}]");
                let purpose = FlowPurpose::JoinCondition;
                add(
                    named(&format!("join#{at}")),
                    purpose,
                    path,
                    raw,
                    attributes,
                    None,
                );
            }
        }
        for (at, update) in items(node.value, "updateConditions").enumerate() {
            let assignments = json!({"clauses": update.get("updateFields")});
            let conditions = json!({"clauses": update.get("updateClauses")});
            for (key, purpose, clauses) in [
                ("set", FlowPurpose::UpdateAssignment, assignments),
                ("where", FlowPurpose::UpdateCondition, conditions),
            ] {
                if let Some(raw) = super::page::filter_text(&clauses) {
                    let path = format!("updateConditions[{at}]");
                    add(
                        named(&format!("update.{key}#{at}")),
                        purpose,
                        path,
                        raw,
                        none(),
                        None,
                    );
                }
            }
        }
        for field in &node.fields {
            let (list, at) = field.location;
            let (Some(local), Some(name)) = (&field.computed, text(field.value, "name")) else {
                continue;
            };
            let (local, formula) = (local.clone(), field.formula);
            let (input, field) = (field.input, field.value);
            let mut attributes = Map::from_iter([("column".to_string(), json!(name))]);
            let path = format!("{list}[{at}]");
            let own = Some(name);
            if let Some(raw) = formula {
                let purpose = FlowPurpose::ComputedColumn;
                add(local, purpose, path, raw.to_string(), attributes, own);
            } else if let Some(split) = split_of(node.value, name) {
                let source = items(split, "fields").find_map(Value::as_str);
                let raw = source.map(bracketed).unwrap_or_default();
                if let Some(split) = split.get("split") {
                    attributes.insert("split".to_string(), split.clone());
                }
                add(local, FlowPurpose::SplitColumn, path, raw, attributes, own);
            } else if let Some(raw) = pivoted_column(node.value, name) {
                add(local, FlowPurpose::PivotColumn, path, raw, attributes, own);
            } else if let Some(raw) = unpivoted_column(node.value, name) {
                add(
                    local,
                    FlowPurpose::UnpivotColumn,
                    path,
                    raw,
                    attributes,
                    own,
                );
            } else if let (Some(aggregate), Some(input)) = (text(field, "aggType"), input) {
                attributes.insert("aggregation".to_string(), json!(aggregate));
                let raw = format!("{aggregate}({})", bracketed(input));
                add(
                    local,
                    FlowPurpose::AggregateColumn,
                    path,
                    raw,
                    attributes,
                    own,
                );
            }
        }
    }

    /// 把表达式里的名称落到对象上，并改写成带表名的写法。
    ///
    /// `own_column` 是正在计算的列：表达式里出现同名的列时，指的是输入里的那一个。
    fn link(&self, node: &Node<'_>, own_column: Option<&str>, expression: &mut FlowExpression) {
        let scope = |name: &NameUse, sides: bool| self.resolve(node, own_column, sides, name);
        let sides = matches!(
            expression.purpose,
            FlowPurpose::JoinCondition
                | FlowPurpose::UpdateAssignment
                | FlowPurpose::UpdateCondition
        );
        self.link_names(expression, |name| scope(name, sides));
    }

    fn link_names(
        &self,
        expression: &mut FlowExpression,
        resolve: impl Fn(&NameUse) -> Result<Named, String>,
    ) {
        let uses = match expression::names(&expression.raw) {
            Ok(uses) => uses,
            Err(problem) => {
                self.report(
                    &expression.json_path,
                    format!("{problem}: {}", expression.raw),
                );
                return;
            }
        };
        let mut normalized = String::with_capacity(expression.raw.len());
        let mut copied = 0;
        for name in uses {
            let written = name.chain.join(".");
            let found = match resolve(&name) {
                Ok(found) => found,
                Err(problem) => {
                    self.report(
                        &expression.json_path,
                        format!("{problem}: {}", expression.raw),
                    );
                    continue;
                }
            };
            // 只有一个来源时才改写；经维表取的属性跟在列的后面，原样保留
            if let [
                Origin {
                    target:
                        FlowTarget::Column {
                            model,
                            name: column,
                            ..
                        },
                    ..
                },
            ] = found.origins.as_slice()
            {
                normalized.push_str(&expression.raw[copied..name.span.start]);
                normalized.push_str(&format!("{}.{}", bracketed(&model.name), bracketed(column)));
                for attribute in &name.chain[name.chain.len() - found.attributes..] {
                    normalized.push_str(&format!(".{}", bracketed(attribute)));
                }
                copied = name.span.end;
            }
            for origin in found.origins.into_iter().chain(found.looked_up) {
                let reference = (written.clone(), origin.target);
                if !expression.references.contains(&reference) {
                    expression.references.push(reference);
                }
            }
        }
        normalized.push_str(&expression.raw[copied..]);
        expression.normalized = normalized.trim().to_string();
    }

    /// 普通列和公式必须按同一规则选输入。步骤名限定了查找范围，剩下多项就报告歧义。
    fn unique_input(
        &self,
        node: &Node<'_>,
        alias: Option<&str>,
        column: &str,
    ) -> Result<Option<usize>, String> {
        let mut matches = node.inputs.iter().flatten().copied().filter(|at| {
            let source = &self.nodes[*at];
            alias.is_none_or(|name| source.alias.eq_ignore_ascii_case(name))
                && source.field(column).is_some()
        });
        let first = matches.next();
        if matches.next().is_some() {
            return Err(format!(
                "multiple inputs of step {} have column {column}",
                node.alias
            ));
        }
        Ok(first)
    }

    /// 名称的来源。`sides` 表示表达式写在关联或更新条件里，第一段先当作输入的别名。
    fn resolve(
        &self,
        node: &Node<'_>,
        own_column: Option<&str>,
        sides: bool,
        name: &NameUse,
    ) -> Result<Named, String> {
        let head = name.chain[0].as_str();
        if let Some(found) = self.outside_names(name) {
            return Ok(found);
        }
        let side = |allowed: bool| {
            let Some(column) = name.chain.get(1).filter(|_| allowed) else {
                return Ok::<_, String>(None);
            };
            Ok(self
                .unique_input(node, Some(head), column)?
                .map(|at| (at, column.as_str(), &name.chain[2..])))
        };
        let is_own = own_column.is_some_and(|own| own.eq_ignore_ascii_case(head));
        let input_with = |column: &str| self.unique_input(node, None, column);
        let earlier = own_column
            .and_then(|own| node.earlier_names.get(&own.to_lowercase()))
            .map(|names| names.get(&head.to_lowercase()));
        let earlier = match earlier {
            Some(Some(EarlierColumn::Computed(name))) => Some((node.at, name.as_str())),
            Some(Some(EarlierColumn::Input(name))) => {
                input_with(name)?.map(|input| (input, name.as_str()))
            }
            // 当时还没有动过的名称就是输入里的列
            Some(None) => input_with(head)?.map(|input| (input, head)),
            Some(Some(EarlierColumn::Gone)) | None => None,
        };
        let (at, column, attributes) = if let Some(found) = side(sides)? {
            found
        } else if let Some((at, column)) = earlier {
            (at, column, &name.chain[1..])
        } else if !is_own && node.field(head).is_some() {
            (node.at, head, &name.chain[1..])
        } else if let Some(input) = input_with(head)? {
            (input, head, &name.chain[1..])
        } else if let Some(found) = side(true)? {
            found
        } else if let Some(param) = self.params.get(&head.to_lowercase()) {
            let param = FlowTarget::Param(param.clone());
            return Ok(Named::only(param, head.to_string()));
        } else if is_own && node.inputs.is_empty() {
            // 输入节点上给表的列换了算法，列名不变：表达式里的同名列是表里的那一列
            return self.read_table(node, head, &name.chain[1..]);
        } else {
            return Err(format!("unknown name {}", name.chain.join(".")));
        };
        let origins = self.trace(at, column)?;
        let field = self.nodes[at].field(column).map(|field| field.value);
        let mut looked_up = None;
        if let (Some(field), [_, ..]) = (field, attributes) {
            let dimension = text(field, "dimensionPath").map(|path| (self.file, path));
            looked_up = self.attribute(field, dimension, attributes)?;
        }
        Ok(Named {
            origins,
            attributes: attributes.len(),
            looked_up,
        })
    }

    /// 与节点无关的名称：登录用户的属性。
    fn outside_names(&self, name: &NameUse) -> Option<Named> {
        let head = name.chain[0].strip_prefix('$')?;
        if name.chain.len() < 2 {
            return Some(Named::default());
        }
        let property = format!("{}.{}", head.to_lowercase(), name.chain[1..].join("."));
        Some(Named::only(
            FlowTarget::User(property),
            name.chain.join("."),
        ))
    }

    /// 经列的维表取属性，如 `[客户].[手机号]`；逐段下钻，返回最后一段对应的维表列。
    ///
    /// `dimension` 是维表引用所在的文件与写法。日期列的 `.年`、`.月份` 等也写在这个位置，
    /// 由平台计算，没有对应的列。
    fn attribute(
        &self,
        field: &Value,
        dimension: Option<(&str, &str)>,
        attributes: &[String],
    ) -> Result<Option<Origin>, String> {
        let is_date = text(field, "periodType").is_some()
            || matches!(text(field, "dataType"), Some("D" | "P" | "T"));
        let owned = |(from, reference): (&str, &str)| (from.to_string(), reference.to_string());
        let Some(mut dimension) = dimension.map(owned) else {
            return match is_date {
                true => Ok(None),
                false => Err(format!(
                    "column has no dimension table for {}",
                    attributes.join(".")
                )),
            };
        };
        let mut found = None;
        for (depth, attribute) in attributes.iter().enumerate() {
            let table = self.table(&dimension.0, &dimension.1)?;
            let Some(column) = table.column_named(attribute) else {
                return Err(format!("{} has no column {attribute}", table.target.path));
            };
            found = Some(Origin {
                target: column_target(&table, column),
                via: attributes[..=depth].join("."),
            });
            match table.dimension_table(column) {
                Some(next) => dimension = (table.target.path.clone(), next.to_string()),
                // 再往后是日期属性
                None => break,
            }
        }
        Ok(found)
    }

    /// 输入节点直接读的表列。
    fn read_table(
        &self,
        node: &Node<'_>,
        column: &str,
        attributes: &[String],
    ) -> Result<Named, String> {
        let via = format!("{}.{column}", node.alias);
        let Some(reference) = text(node.value, "moduleTablePath") else {
            return Ok(Named::only(FlowTarget::Step(node.key.to_string()), via));
        };
        // 表不存在时整张表已经报告过，不再逐列报告
        let Ok(table) = self.table(self.file, reference) else {
            return Ok(Named::default());
        };
        let field = node.fields.iter().map(|field| field.value);
        let field = field.into_iter().find(|field| {
            text(field, "inputField").or_else(|| text(field, "name")) == Some(column)
        });
        // 表里的列改过显示名时，数据库列名仍说明是哪一列
        let dbfield = || field.and_then(|field| text(field, "dbfield"));
        let found = table.column_named(column);
        let Some(found) = found.or_else(|| table.column(dbfield()?)) else {
            return Err(format!("{} has no column {column}", table.target.path));
        };
        let mut named = Named::only(column_target(&table, found), via);
        if !attributes.is_empty() {
            let field = field.unwrap_or(&Value::Null);
            let dimension = table.dimension_table(found);
            let dimension = dimension.map(|reference| (table.target.path.as_str(), reference));
            named.attributes = attributes.len();
            named.looked_up = self.attribute(field, dimension, attributes)?;
        }
        Ok(named)
    }

    /// 节点 `at` 的列 `column` 最初来自哪里。并集的列在每个分支各有来源。
    fn trace(&self, at: usize, column: &str) -> Result<Vec<Origin>, String> {
        let mut origins = Vec::new();
        self.trace_into(at, column, &mut HashSet::new(), &mut origins)?;
        Ok(origins)
    }

    fn trace_into(
        &self,
        at: usize,
        column: &str,
        visited: &mut HashSet<(usize, String)>,
        origins: &mut Vec<Origin>,
    ) -> Result<(), String> {
        if !visited.insert((at, column.to_lowercase())) {
            return Ok(());
        }
        let node = &self.nodes[at];
        let mut add = |origin: Origin| {
            if !origins.contains(&origin) {
                origins.push(origin);
            }
        };
        let Some(field) = node.field(column) else {
            // 没有列清单的步骤原样输出它的输入
            let mut inputs = node.inputs.iter().flatten();
            return match inputs.next() {
                Some(input) if node.unlisted() && inputs.next().is_none() => {
                    self.trace_into(*input, column, visited, origins)
                }
                _ => Err(format!("step {} has no column {column}", node.alias)),
            };
        };
        if let Some(local) = &field.computed {
            add(Origin {
                target: FlowTarget::Expression(local.clone()),
                via: format!("{}.{column}", node.alias),
            });
            return Ok(());
        }
        let (written, field) = (field.input, field.value);
        let is_input = node.inputs.is_empty();
        // DwUtilDataFlow.createDwTableField 为没有公式和来源的普通列补上列名。
        let Some(input) = written
            .filter(|name| !name.trim().is_empty())
            .or_else(|| text(field, "name"))
        else {
            return Err(format!(
                "step {} does not say where column {column} comes from",
                node.alias
            ));
        };
        if is_input {
            for origin in self.read_table(node, input, &[])?.origins {
                add(origin);
            }
            return Ok(());
        }
        if node.kind == "Script" {
            add(Origin {
                target: FlowTarget::Step(node.key.to_string()),
                via: format!("{}.{column}", node.alias),
            });
            return Ok(());
        }
        let alias = text(field, "inputNode").filter(|name| !name.trim().is_empty());
        // 旧版 Join 把限定名整体写在 inputField 中。只接受完整的两段名称，
        // 不拆已指定 inputNode 的字面列名，也不把表达式中的一段当来源。
        let qualified = if node.kind == "Join" && alias.is_none() && input.contains('.') {
            Some(qualified_input(input)?)
        } else {
            None
        };
        let (alias, input) = match qualified.as_ref() {
            Some((side, column)) => (Some(side.as_str()), column.as_str()),
            None => (alias, input),
        };
        if node.kind == "Union" {
            // compileQuery 不输出隐藏的映射列，计算列已由前面的 computed 分支处理。
            if flag(field, "hidden", false) {
                return Err(format!("hidden output of union {}: {column}", node.alias));
            }
            let row = union_row(node, self.nodes, alias, input)?;
            return self.trace_union(node, input, row, visited, origins);
        }
        // convertInputField 先按「步骤.列」找，步骤名对不上时退回按列名找。
        let named = match alias {
            Some(alias) => {
                let mut matches = node.inputs.iter().enumerate().filter(|(_, input)| {
                    input.is_some_and(|input| self.nodes[input].alias.eq_ignore_ascii_case(alias))
                });
                let first = matches.next();
                if matches.next().is_some() {
                    return Err(format!(
                        "step {} has multiple inputs named {alias}",
                        node.alias
                    ));
                }
                first.map(|(at, _)| at)
            }
            None => None,
        };
        let source = match named {
            Some(named) => node.inputs[named],
            None => self.unique_input(node, None, input)?,
        };
        match source {
            Some(source) => self.trace_into(source, input, visited, origins),
            None => Err(format!(
                "no input of step {} has column {input}",
                node.alias
            )),
        }
    }

    /// 并集的每个分支按原下标取值；旧格式没有映射表，按同名列取值。
    fn trace_union(
        &self,
        node: &Node<'_>,
        input: &str,
        row: Option<&[Value]>,
        visited: &mut HashSet<(usize, String)>,
        origins: &mut Vec<Origin>,
    ) -> Result<(), String> {
        let mut matched = false;
        for (index, branch) in node.inputs.iter().enumerate() {
            let source = match row.map(|values| &values[index]) {
                None => input, // 旧格式：每个输入分别按列名取值
                Some(Value::Null) => continue,
                Some(Value::String(name)) if name.is_empty() => continue,
                Some(Value::String(name)) => name.as_str(),
                Some(_) => {
                    return Err(format!(
                        "invalid mapping of union {} for {input}",
                        node.alias
                    ));
                }
            };
            let Some(branch) = branch else {
                // 缺失的步骤已在 step 中单独报告，其余输入仍可取值。
                continue;
            };
            let upstream = &self.nodes[*branch];
            if !upstream.unlisted() && upstream.field(source).is_none() {
                // sortFields 给缺列的分支补 NULL，不丢掉其它分支的真实来源。
                continue;
            }
            self.trace_into(*branch, source, visited, origins)?;
            matched = true;
        }
        if matched {
            Ok(())
        } else {
            Err(format!(
                "no input of union {} has column {input}",
                node.alias
            ))
        }
    }

    /// 表自己登记的计算列与过滤条件；名称是本表的列。
    fn table_expressions(&self, definition: &Value, prefix: &str, found: &mut Vec<FlowExpression>) {
        let mut add = |local: String, purpose, path: String, raw: &str, attributes| {
            let mut expression = FlowExpression {
                local,
                step: None,
                purpose,
                raw: raw.to_string(),
                normalized: raw.to_string(),
                json_path: path,
                attributes,
                references: Vec::new(),
            };
            self.link_names(&mut expression, |name| self.own_column(name));
            found.push(expression);
        };
        for (column, field) in columns(definition, self.own.target.identity) {
            let name = text(field, "name").unwrap_or(&column);
            let location = self.location(name);
            let attributes = Map::from_iter([("column".to_string(), json!(name))]);
            if self.is_table_expression(field)
                && let Some(raw) = text(field, "exp")
            {
                let path = format!("{location}.exp");
                let local = table_column_local(&column);
                let purpose = FlowPurpose::TableColumn;
                add(local, purpose, path, raw, attributes.clone());
            }
            // 数据流的列上也有默认值，是从来源表抄来的，不起作用
            if self.nodes.is_empty()
                && let Some(raw) = text(field, "defaultValueExp")
            {
                let path = format!("{location}.defaultValueExp");
                let local = format!("$table#default.{column}#0");
                add(local, FlowPurpose::ColumnDefault, path, raw, attributes);
            }
        }
        if let Some(raw) = definition
            .get("properties")
            .and_then(|properties| text(properties, "dataFilter"))
        {
            let path = format!("{prefix}properties.dataFilter");
            let purpose = FlowPurpose::TableFilter;
            add("$table#dataFilter#0".into(), purpose, path, raw, Map::new());
        }
    }

    /// 表的列由自己的公式得出，而不是流程里某个节点算出来的。
    fn is_table_expression(&self, field: &Value) -> bool {
        text(field, "exp").is_some()
            && text(field, "inputField").is_none()
            && text(field, "name").is_none_or(|name| {
                let output = self.output().map(|at| &self.nodes[at]);
                output.is_none_or(|output| output.field(name).is_none())
            })
    }

    fn own_column(&self, name: &NameUse) -> Result<Named, String> {
        if let Some(found) = self.outside_names(name) {
            return Ok(found);
        }
        let head = &name.chain[0];
        // 也可以带上表自己的名称
        let (column, attributes) = match (self.own.column_named(head), name.chain.get(1)) {
            (Some(column), _) => (column, &name.chain[1..]),
            (None, Some(next)) if head.eq_ignore_ascii_case(&self.own.target.name) => {
                match self.own.column_named(next) {
                    Some(column) => (column, &name.chain[2..]),
                    None => return Err(format!("unknown name {}", name.chain.join("."))),
                }
            }
            _ => match self.params.get(&head.to_lowercase()) {
                Some(param) => {
                    let param = FlowTarget::Param(param.clone());
                    return Ok(Named::only(param, head.clone()));
                }
                None => return Err(format!("unknown name {}", name.chain.join("."))),
            },
        };
        let mut named = Named::only(column_target(&self.own, column), head.clone());
        named.attributes = attributes.len();
        if !attributes.is_empty()
            && let Some(dimension) = self.own.dimension_table(column)
        {
            let dimension = Some((self.file, dimension));
            named.looked_up = self.attribute(&Value::Null, dimension, attributes)?;
        }
        Ok(named)
    }

    /// 产生结果的节点：输出节点；没有输出节点时是唯一一个没有下游的节点。
    fn output(&self) -> Option<usize> {
        if let Some(output) = self.nodes.iter().position(|node| node.kind == "Output") {
            return Some(output);
        }
        let consumed: HashSet<usize> = self
            .nodes
            .iter()
            .flat_map(|node| node.inputs.iter().flatten().copied())
            .collect();
        let mut last = (0..self.nodes.len()).filter(|at| !consumed.contains(at));
        match (last.next(), last.next()) {
            (Some(only), None) => Some(only),
            _ => None,
        }
    }

    fn outputs(&self, definition: &Value, logic: &mut FlowLogic) {
        let output = self.output();
        for (column, field) in columns(definition, self.own.target.identity) {
            let name = text(field, "name").unwrap_or(&column);
            let json_path = self.location(name);
            if self.is_table_expression(field) {
                let origin = Origin {
                    target: FlowTarget::Expression(table_column_local(&column)),
                    via: name.to_string(),
                };
                logic.columns.push((column.clone(), vec![origin]));
            } else if let Some(output) = output {
                match self.trace(output, name) {
                    Ok(origins) if origins.is_empty() => {}
                    Ok(origins) => logic.columns.push((column.clone(), origins)),
                    Err(problem) => self.report(json_path, problem),
                }
            }
            if let Some(reference) = text(field, "dimensionPath") {
                match self.table(self.file, reference) {
                    Ok(table) => logic.dimension_tables.push((
                        column,
                        table.target.clone(),
                        reference.to_string(),
                    )),
                    Err(problem) => self.report(
                        &format!("{json_path}.dimensionPath"),
                        format!("dimension table of {name}: {problem}"),
                    ),
                }
            }
        }
    }
}

fn table_column_local(column: &str) -> String {
    format!("$table#column.{column}#0")
}

fn column_target(table: &ModelFields, column: &str) -> FlowTarget {
    FlowTarget::Column {
        model: table.target.clone(),
        column: column.to_string(),
        name: table.display_name(column).to_string(),
    }
}

/// 没有公式的字段是否在这个节点里算出来：没有输入字段，或由汇总节点聚合。
fn is_computed(kind: &str, node: &Value, field: &Value) -> bool {
    if text(field, "inputField").is_none() {
        let name = text(field, "name").unwrap_or("");
        return split_of(node, name).is_some()
            || pivoted_column(node, name).is_some()
            || unpivoted_column(node, name).is_some();
    }
    kind == "Agg"
        && text(field, "aggType").is_some()
        && !items(node, "groupFields").any(|group| group.as_str() == text(field, "name"))
}

/// 倒着重放加工步骤，得到最后叫 `name` 的列的公式，或它在输入里的名称。
fn before_steps<'v>(node: &'v Value, name: &'v str) -> (Option<&'v str>, Option<&'v str>) {
    let mut name = name;
    let steps: Vec<&Value> = items(node, "steps").collect();
    for step in steps.into_iter().rev() {
        let renamed = step
            .get("refactor")
            .and_then(|change| text(change, "rename"));
        let from = items(step, "fields").find_map(Value::as_str);
        if let Some(from) = from.filter(|_| renamed == Some(name)) {
            name = from;
        }
        let added = step
            .get("addField")
            .filter(|added| text(added, "name") == Some(name));
        if let Some(exp) = added.and_then(|added| text(added, "exp")) {
            return (Some(exp), None);
        }
    }
    (None, Some(name))
}

/// 拆分出 `column` 的那个加工步骤。
fn split_of<'v>(node: &'v Value, column: &str) -> Option<&'v Value> {
    items(node, "steps").find(|step| {
        let split = step
            .get("split")
            .filter(|_| text(step, "type") == Some("SplitField"));
        split.is_some_and(|split| {
            items(split, "childFields").any(|child| child.as_str() == Some(column))
                || text(split, "resultOrderField") == Some(column)
        })
    })
}

/// 行转列得到的列：哪些行的哪个字段成为 `column`。`transformArray` 的一项依次是各转换条件
/// 字段的值、取值的字段、新列名。
fn pivoted_column(node: &Value, column: &str) -> Option<String> {
    let info = node.get("rowToColInfo")?;
    let mut rows = items(info, "transformArray").filter_map(Value::as_array);
    let row = rows.find(|row| row.last().and_then(Value::as_str) == Some(column))?;
    let [cases @ .., value, _] = row.as_slice() else {
        return None;
    };
    let fields = items(info, "caseFields").filter_map(Value::as_str);
    let conditions: Vec<String> = fields
        .zip(cases)
        .map(|(field, case)| format!("{} = {}", bracketed(field), super::page::literal(case)))
        .collect();
    let value = bracketed(value.as_str()?);
    let conditions = conditions.join(" AND ");
    Some(format!("CASE WHEN {conditions} THEN {value} END"))
}

/// 列转行得到的列：`column` 依次取哪些列的值或哪些固定的值。
fn unpivoted_column(node: &Value, column: &str) -> Option<String> {
    let info = node.get("colToRowInfo")?;
    let position = items(info, "headers").position(|header| header.as_str() == Some(column))?;
    let mut values: Vec<String> = Vec::new();
    for row in items(info, "valuesArray") {
        let value = match row.get(position) {
            Some(Value::Object(field)) => bracketed(field.get("name")?.as_str()?),
            Some(value) if !value.is_null() => super::page::literal(value),
            _ => continue,
        };
        if !values.contains(&value) {
            values.push(value);
        }
    }
    (!values.is_empty()).then(|| values.join(", "))
}

/// 与服务端 MapUtils 读取元数据布尔开关的方式一致。
fn flag(value: &Value, key: &str, default: bool) -> bool {
    match value.get(key) {
        Some(Value::Bool(enabled)) => *enabled,
        Some(Value::String(enabled)) => enabled.eq_ignore_ascii_case("true"),
        Some(Value::Number(enabled)) => enabled.as_f64() != Some(0.0),
        _ => default,
    }
}

/// 旧 Join 的 inputField 允许 A.B 或 [A].[B]，方括号内可含点。
fn qualified_input(input: &str) -> Result<(String, String), String> {
    let input = input.trim();
    let names = expression::names(input)?;
    if let [name] = names.as_slice()
        && name.span == (0..input.len())
        && let [alias, column] = name.chain.as_slice()
    {
        return Ok((alias.clone(), column.clone()));
    }
    Err(format!("invalid qualified join input {input}"))
}

/// loadUnionMap 用每行首个非空位置的「输入别名.列」作键，后写覆盖前写。
/// 没有映射表的旧文件由 sortFields 在每个分支直接找同名列。
fn union_row<'v>(
    node: &Node<'v>,
    nodes: &[Node<'_>],
    alias: Option<&str>,
    input: &str,
) -> Result<Option<&'v [Value]>, String> {
    let Some(mapping) = node
        .value
        .get("unionMapArray")
        .filter(|value| !value.is_null())
    else {
        return Ok(None);
    };
    let Some(rows) = mapping.as_array() else {
        return Err(format!("invalid mapping of union {}", node.alias));
    };
    let Some(alias) = alias else {
        return Err(format!(
            "missing input alias of union {} for {input}",
            node.alias
        ));
    };
    let key = input.to_uppercase();
    for row in rows.iter().rev().filter(|row| flag(row, "visible", true)) {
        let Some(values) = row.get("values").and_then(Value::as_array) else {
            continue;
        };
        let Some((index, name)) = values.iter().enumerate().find_map(|(index, value)| {
            let name = value.as_str().filter(|name| !name.is_empty())?;
            Some((index, name))
        }) else {
            continue;
        };
        if name.to_uppercase() != key {
            continue;
        }
        let Some(Some(branch)) = node.inputs.get(index) else {
            continue;
        };
        if !nodes[*branch].alias.eq_ignore_ascii_case(alias) {
            continue;
        }
        if values.len() != node.inputs.len() {
            return Err(format!(
                "union {} has {} inputs but {} entries for {input}",
                node.alias,
                node.inputs.len(),
                values.len()
            ));
        }
        return Ok(Some(values));
    }
    Err(format!(
        "no visible mapping of union {} for {alias}.{input}",
        node.alias
    ))
}

fn joins(node: &Value) -> Value {
    items(node, "joinConditions")
        .map(|join| {
            json!({
                "type": text(join, "joinType").unwrap_or("InnerJoin"),
                "left": text(join, "leftTable"),
                "right": text(join, "rightTable"),
            })
        })
        .collect()
}

fn bracketed(name: &str) -> String {
    format!("[{}]", name.replace(']', "]]"))
}

fn is_blank(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::String(text) => text.trim().is_empty(),
        Value::Array(entries) => entries.is_empty(),
        Value::Object(entries) => entries.is_empty(),
        _ => false,
    }
}
