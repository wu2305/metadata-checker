//! 图 Schema 契约：项目图的全部合法形状，及读图者可以（不可以）据此下的结论。
//!
//! 这张表是**唯一真源**（设计见 `docs/specs/2026-10-02-graph-schema-contract-design.md`）：
//! - LLM 侧：`--graph-schema` 与 `--gql` 的 long help 都从这里生成；
//! - 测试侧：`tests/graph_schema_tests.rs` 在扫描出的真实图上逐元素核对；
//!   `docs/reference/graph-schema.md` 由 [`to_markdown`] 生成并比对漂移。
//!
//! S1 只**记录现状**，不改图结构。表里的端点组合与 `meta` 键来自夹具图实测加 `scanner/`
//! 写入点核对；`required = true` 仅用于写入点无条件构造的键（Action、Condition 的 `meta`）。
//!
//! S2（计划步 L0）把表接到写入路径上：[`node_violations`] / [`edge_violations`] 是**唯一**的
//! 判定实现，写入守卫（`graph_write_guard.rs`）在每次写入前调用，整图一致性测试
//! （`tests/graph_schema_tests.rs`）对已落库的图逐元素调用同一对函数，两处不会各抄一份规则。
//!
//! 表的形状：每个节点类型有 id 文法、`meta` 键（名 + JSON 类型 + 是否可空 + 含义，`meta_open`
//! 的行允许出现未列出的键）；每种边有端点组合、`field_path` 语义、`meta` 键、**产生它的写入路径与规则**
//! （`producers`，测试核对引用的文件与函数还在）以及「缺席不代表没有」的情形。示例查询、标签与固有属性
//! 也在表里，`--graph-schema` 的 JSON / Markdown 与 `--gql` help 都从同一份数据渲染。
//!
//! 核对范围：夹具图逐元素核对；设置了 `METADATA_CHECKER_REAL_PROJECT_DIR` 时对真实语料同样核对
//! （夹具覆盖不到的分支只有真实语料能暴露）。页面局部 id（`model:<PAGE>|<local>`）只出现在
//! ownership 绑定的 redb 图里，`.grafeo` 图（`--gql` 读的那张）目前看不到，所以那几种 id 形态
//! 只按 `graph_identity.rs` 记录，没有被一致性测试核对。
//!
//! 与存储层版本无关：[`GRAPH_SCHEMA_CONTRACT_VERSION`] 描述本契约，不是 redb 的
//! `fact_schema_version`；S3 引入图内新事实时才会递增。

use crate::graph::{Edge, EdgeType, Node, NodeType};
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::fmt::Write as _;

/// 契约版本。S3（字段级血缘边）与 S4（诊断入图）会让它变成 2。
pub const GRAPH_SCHEMA_CONTRACT_VERSION: u32 = 1;

/// `meta` 值的 JSON 类型。`Any` 只用于确实多态的键（见各键描述）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MetaValueType {
    String,
    Bool,
    Number,
    Array,
    Object,
    Any,
}

/// `meta` 里的一个键。
#[derive(Debug, Clone, Copy, Serialize)]
pub struct MetaKeySchema {
    pub name: &'static str,
    pub value_type: MetaValueType,
    /// 值是否可以为 JSON `null`（键本身存在，值为空）。
    pub nullable: bool,
    /// 写入点是否无条件写出该键。
    pub required: bool,
    pub description: &'static str,
}

impl MetaKeySchema {
    /// 同一个键允许 `null` 值。
    const fn nullable(self) -> Self {
        Self {
            nullable: true,
            ..self
        }
    }
}

/// 边的起止节点类型组合。
#[derive(Debug, Clone, Serialize)]
pub struct EndpointPair {
    pub from: NodeType,
    pub to: NodeType,
}

/// 边的 `field_path` 属性是否出现。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldPathUse {
    /// 从不设置。
    Never,
    /// 总是设置。
    Always,
    /// 取决于端点组合或写入分支，见 `field_path_meaning`。
    Sometimes,
}

/// 节点类型的契约行。
#[derive(Debug, Clone, Serialize)]
pub struct NodeTypeSchema {
    pub node_type: NodeType,
    pub summary: &'static str,
    /// 允许的 id 前缀（冒号之前的部分）。
    pub id_prefixes: &'static [&'static str],
    pub id_formats: &'static [&'static str],
    /// `path` 属性的含义。
    pub path_meaning: &'static str,
    pub meta_keys: &'static [MetaKeySchema],
    /// `meta` 是否开放：`true` 表示除已列出的键外还会出现别的键（例如表字段的 `meta` 是
    /// `.tbl` 维度定义的原样拷贝），写入校验不得据此拒绝未列出的键。
    pub meta_open: bool,
    pub notes: &'static str,
}

/// 产生某种边的一条写入路径。
#[derive(Debug, Clone, Copy, Serialize)]
pub struct Producer {
    /// `src/` 之下的文件与函数，形如 `scanner/spg.rs::process_spg_file_from_value_with_identity`
    /// （不写行号：行号会漂移；测试核对文件与函数名都还在）。
    pub path: &'static str,
    /// 该路径在什么条件下写出这种边。
    pub rule: &'static str,
}

/// 边类型的契约行。
#[derive(Debug, Clone, Serialize)]
pub struct EdgeTypeSchema {
    pub edge_type: EdgeType,
    pub summary: &'static str,
    /// 扫描器当前是否会写出这种边。`false` 表示枚举里有、但没有任何写入点。
    pub emitted: bool,
    pub endpoints: &'static [EndpointPair],
    pub field_path: FieldPathUse,
    pub field_path_meaning: &'static str,
    pub meta_keys: &'static [MetaKeySchema],
    /// 产生这种边的写入路径与规则。会产生的边必须至少有一条。
    pub producers: &'static [Producer],
    /// 这种边缺席时，「没有该关系」是否成立；不成立时写明原因。
    pub absent_when: &'static str,
}

/// 解释规则：由图里的事实能下什么结论、不能下什么。
#[derive(Debug, Clone, Copy, Serialize)]
pub struct InterpretationRule {
    pub id: &'static str,
    pub rule: &'static str,
}

/// 图库里的标签与固有属性（节点 / 边本身的列，不是 `meta` 里的键）。
#[derive(Debug, Clone, Copy, Serialize)]
pub struct GraphLabels {
    /// 项目节点的标签。
    pub project_node: &'static str,
    pub node_properties: &'static [&'static str],
    pub edge_properties: &'static [&'static str],
    /// 图库里同时存在的索引记录标签（不是项目节点，用 `(s:IndexState)` 单独匹配）。
    pub internal_label: &'static str,
    /// 索引记录的固有属性（`value` 是 JSON 文本）。
    pub internal_properties: &'static [&'static str],
    /// 对回答问题有用的索引记录；其余 key 是内部实现，不要依赖。
    pub internal_records: &'static [IndexStateRecord],
}

/// 一类可查询的索引记录（`IndexState` 标签，`key` 以固定前缀区分）。
#[derive(Debug, Clone, Copy, Serialize)]
pub struct IndexStateRecord {
    /// key 的形态，如 `file_state:<file path>`。
    pub key_form: &'static str,
    /// 这类记录说明什么、能拿它下什么结论。
    pub meaning: &'static str,
    /// `value`（JSON 文本）里有哪些字段。
    pub value_shape: &'static str,
}

/// 一条示例查询。每条都由测试在夹具图上真实执行，保证示例不会过期。
#[derive(Debug, Clone, Copy, Serialize)]
pub struct QueryExample {
    pub title: &'static str,
    pub gql: &'static str,
}

/// 完整契约。
#[derive(Debug, Clone, Copy, Serialize)]
pub struct GraphSchema {
    pub contract_version: u32,
    pub labels: GraphLabels,
    pub node_types: &'static [NodeTypeSchema],
    pub edge_types: &'static [EdgeTypeSchema],
    pub interpretation_rules: &'static [InterpretationRule],
    pub examples: &'static [QueryExample],
    pub dialect_notes: &'static [&'static str],
}

/// 可选键（写入点有条件地写出）。
const fn opt(
    name: &'static str,
    value_type: MetaValueType,
    description: &'static str,
) -> MetaKeySchema {
    MetaKeySchema {
        name,
        value_type,
        nullable: false,
        required: false,
        description,
    }
}

/// 必需键（写入点无条件写出）。
const fn req(
    name: &'static str,
    value_type: MetaValueType,
    description: &'static str,
) -> MetaKeySchema {
    MetaKeySchema {
        name,
        value_type,
        nullable: false,
        required: true,
        description,
    }
}

const fn pair(from: NodeType, to: NodeType) -> EndpointPair {
    EndpointPair { from, to }
}

const fn producer(path: &'static str, rule: &'static str) -> Producer {
    Producer { path, rule }
}

use MetaValueType::{Any, Array, Bool, Number, Object, String as Str};

// ---------------------------------------------------------------- 节点

const NODE_TYPES: &[NodeTypeSchema] = &[
    NodeTypeSchema {
        node_type: NodeType::Page,
        summary: "A SuperPage file (.spg), or a page that another page refers to.",
        id_prefixes: &["page"],
        id_formats: &["page:<project-relative path>"],
        path_meaning: "The .spg path. In a project scan every Page node has a scanned file behind it: a link or embed whose target file does not exist produces no Page node (see absent_when of ActionNavigates and EmbedsPage). A graph built by an older scanner version may still hold a dangling Page until its next scan. A missing Contains edge alone does not tell whether the page was scanned, since a scanned page with no canvas has none.",
        meta_keys: &[],
        meta_open: false,
        notes: "No meta.",
    },
    NodeTypeSchema {
        node_type: NodeType::Ui,
        summary: "A dashboard (.dash), a report (.rpt) or a portal (.tpg, .mpg).",
        id_prefixes: &["ui"],
        id_formats: &["ui:<project-relative path>"],
        path_meaning: "The project-relative file path. Every Ui node has a scanned file behind it.",
        meta_keys: &[
            req("kind", Str, "dashboard | report | portal."),
            opt(
                "device",
                Str,
                "Portals only: desktop (.tpg) or mobile (.mpg). A dashboard or report has no device of its own; it takes the device of the portals that list it (see OpensPage).",
            ),
        ],
        meta_open: false,
        notes: "Portals list dashboards, reports and pages through OpensPage edges. See the rule portals-list-pages-and-decide-the-device for what a missing one means. Do not read the device from the file name.",
    },
    NodeTypeSchema {
        node_type: NodeType::Component,
        summary: "A component inside a page, dashboard or report (including the canvas root, dialogs and the sheets of a report).",
        id_prefixes: &["comp"],
        id_formats: &[
            "comp:<page path>|<component id>",
            "comp:<dashboard path>|<parent id>.<component id> (panels and map layers, whose ids are only unique inside their parent)",
            "comp:<page path>|<component id>@<n> (another component with an id that is already used on that page; see notes)",
        ],
        path_meaning: "The page path the component lives in.",
        meta_keys: &[
            opt("component_type", Str, "The component's type string."),
            opt(
                "json_path",
                Str,
                "Location of the component inside the page JSON.",
            ),
            opt(
                "parent_id",
                Str,
                "Id of the enclosing component; absent on the root.",
            ),
            opt(
                "properties",
                Object,
                "Object with the extracted properties (exp, value, visibleCondition, disableCondition, submitField, ...). On pages also what the user sees and must do: title (the label), name (for example the title of a dialog), notNull (\"true\": the input must be filled in), disable (\"true\": always locked; \"condition\": locked while disableCondition holds), validMessage (shown when validExp fails), defaultPanel, defaultStep, defaultTab. On dashboards and reports: title, name, value, tooltip, url, visible, visibleCondition, and the settings of a filter control (scope, autoFilter, impactSource, optionType, dateType).",
            ),
            opt(
                "options",
                Array,
                "Pages: the choices written on the component itself (a select, radio or checkbox list), as authored. Choices that come from a data source are Reads and DependsOn edges instead.",
            ),
            opt("dataSet", Str, "Bound data set, on data-bound components."),
            opt(
                "source",
                Str,
                "Data source reference, on data-bound components.",
            ),
            opt(
                "data_context_component_id",
                Str,
                "Component that supplies the data context.",
            ),
            opt(
                "data_context_dataSet",
                Str,
                "Data set of that data context.",
            ),
            opt(
                "data_context_json_path",
                Str,
                "JSON path of that data context.",
            ),
            opt("data_context_source", Str, "Source of that data context."),
        ],
        meta_open: false,
        notes: "A condition property that is switched off in the page (see the rule switched-off-settings-are-left-out) is not in properties and has no Condition node. Copying a panel or list column keeps the ids inside it, so one page can hold several components with the same id. One of them keeps the plain id, the others are <id>@2, <id>@3, ... in page order; parent_id and json_path tell them apart. An expression or action that names the id is linked to the one with the plain id, which is a choice the page itself does not make explicit. Some components (for example the canvas root, or a dialog that is only the target of a showDialog action) have no meta. A filter control's scope lists the component ids it is configured for; no edge is written for it. The controls that a filter expression actually refers to are DependsOn edges.",
    },
    NodeTypeSchema {
        node_type: NodeType::Model,
        summary: "A data model: a table file (.tbl, which may hold a dataflow), a source of one page, or a table in a database.",
        id_prefixes: &["model"],
        id_formats: &[
            "model:<path of the .tbl file> (for example model:data/tables/sales/orders.tbl; name holds the file name, orders)",
            "model:<page path>|<source id> (a source of one page)",
            "model:db:<datasource>/<schema>.<table> (a table in a database; the schema is left out when the file names none)",
            "model:<name> (only in a redb graph scanned without a project binding, see notes)",
        ],
        path_meaning: "The .tbl file for a table file, the page for a source of a page, and 'database' for a table in a database. In a redb graph scanned without a project binding it can also be a path as written by a referring file, or a placeholder.",
        meta_keys: &[
            opt(
                "modelType",
                Str,
                "Model kind: App or DataFlow (a scanned .tbl), DatabaseTable (a table in a database), dwtable (a page source bound to a table file), workflow (a page source that lists workflow tasks). PhysicalTable and DataFlowDependency mark a table that was only referred to because its own file could not be read, or was not scanned.",
            ),
            opt("sourcePath", Str, "Table path as the page source writes it."),
            opt("datasource", Str, "DatabaseTable: the data source that holds the table."),
            opt("dbSchema", Str, "DatabaseTable: schema inside the data source."),
            opt(
                "landed",
                Bool,
                "Only present, and false, on an un-landed dataflow: a .tbl dataflow with an empty dbTableName, which fetches data on the fly and has no stored table (and no OutputsTo edge).",
            ),
            opt(
                "dimensions",
                Array,
                "Array of all field definitions, dimensions first and then measures (name, dbfield, dataType, isDimension, length).",
            ),
            opt(
                "embeddedIn",
                Str,
                "Page name, on a dataflow embedded in a page.",
            ),
            opt(
                "settings",
                Object,
                "Table file: how the table is loaded, updated and checked, with the file's own names: primaryKeys, extractDataEnabled, extractMethod (Merge, ...), mergeData, mergeIgnoreFields, incrementSortField, periodType, slowChangeMethod, lastUpdateTime and lastUpdateUser (columns filled on every change), sorts, hierarchies, auditRules, ...",
            ),
            opt("aliasMap", Object, "Dataflow: alias to table mapping."),
            opt(
                "internalDeps",
                Object,
                "Dataflow: dependencies between internal nodes.",
            ),
            opt("nodeFields", Object, "Dataflow: fields per internal node."),
            opt("nodeFilters", Object, "Dataflow: filters per internal node."),
            opt(
                "nodeJoinConditions",
                Object,
                "Dataflow: join conditions per internal node.",
            ),
            opt(
                "nodeTablePaths",
                Object,
                "Dataflow: table path per internal node.",
            ),
            opt("nodeTypes", Object, "Dataflow: type per internal node."),
            opt(
                "nodeUnionMaps",
                Object,
                "Dataflow: union mappings per internal node.",
            ),
        ],
        meta_open: false,
        notes: "A table is identified by its file, because several folders can hold a file with the same name and different content. To find a table by name, match n.name (one row per file with that name) and read the path. The table in the database is another node: the file points at it with OutputsTo, and several files can point at the same one; its columns are on the files. A source declared on a .spg page is a page-local model. On dashboards and reports a source bound to a table is not a node of its own: expressions point straight at the table and its columns, and the source id is kept on the UiToTable edge; only a dataflow defined inside the dashboard or report is a page-local model. In a redb graph scanned without a project binding, tables and page sources are model:<name>, so tables with the same file name collapse into one node, and so do page sources with the same id.",
    },
    NodeTypeSchema {
        node_type: NodeType::Field,
        summary: "A table field, or a non-table symbol: a page parameter, a user property or a system variable.",
        id_prefixes: &["field", "param", "user", "system"],
        id_formats: &[
            "field:<path of the .tbl file>|<dbfield> (a column of a table; name holds the display name)",
            "field:<page path>|<source id>.<dbfield> (in the source segment of page field ids, encode % as %25 and . as %2E. Keep the column and path verbatim)",
            "field:<path of the .tbl file>|* and field:<page path>|<source id>.* (stand for all columns; target of loadData-style writes)",
            "field:<model>.<display name> (only in a redb graph scanned without a project binding; see the Model notes)",
            "param:<page path>|<param name>",
            "param:<path of the .tbl file>|<param name> (a parameter a table or dataflow declares)",
            "param:<page path>|<source id>.<param name> (a parameter of a dataflow defined in a page)",
            "param:<page name>/<param name> (legacy link parameter; not emitted by the current scanner)",
            "user:<namespace>.<name> (the part after $; the namespace is usually user, but =$project.name gives user:project.name)",
            "system:<name>",
        ],
        path_meaning: "The path of the model the field belongs to (the .tbl path for field:, or the .spg path for a field of a dataflow embedded in a page), the page path for param:, and 'system' for user: and system:.",
        meta_keys: &[
            opt(
                "kind",
                Str,
                "param | user_property | system_var on non-table symbols; implicit on the model's totalRowCount__ field.",
            ),
            opt(
                "name",
                Str,
                "Display name of the column, usually Chinese.",
            ),
            opt("dataType", Str, "Field data type."),
            opt("dbfield", Str, "Physical column name."),
            opt(
                "isDimension",
                Bool,
                "Whether the field is a dimension; false on a measure.",
            ),
            opt(
                "param_id",
                Str,
                "On a declared page parameter: the internal id (param1) that expressions on the page use for it. The node is named by the parameter's name, which is what other pages pass.",
            ),
            opt(
                "declared",
                Bool,
                "On a page parameter: true when the page declares it. False means another page passes this parameter but the page does not declare it, so the page cannot use the value.",
            ),
            opt(
                "defaultValue",
                Any,
                "On a declared parameter of a page, table or dataflow: the value used when none is passed; may hold an expression.",
            ),
            opt("desc", Any, "Description, as written in the file."),
            opt("length", Number, "Declared length; null on some dimensions copied from a page-embedded dataflow.").nullable(),
            opt("description", Str, "Field description."),
            opt("inputField", Str, "Dataflow: upstream input field."),
            opt(
                "source_input_field",
                Str,
                "Dataflow: upstream input field (source form).",
            ),
            opt(
                "originalField",
                Str,
                "Dataflow: original field behind an alias.",
            ),
            opt(
                "originalNode",
                Str,
                "Dataflow: node the original field belongs to.",
            ),
            opt("exp", Str, "Dataflow: computed-field expression."),
            opt(
                "source_expr",
                Str,
                "Dataflow: expression text the field came from.",
            ),
            opt(
                "source_expr_models",
                Array,
                "Names of the models the expression refers to (strings), when it refers to any.",
            ),
            opt("dimensionPath", Str, "Dataflow: dimension path."),
            opt(
                "businessDesc",
                Str,
                "Business description written on the field definition.",
            ),
            opt("fieldRole", Str, "Role of the field as authored."),
            opt("hidden", Bool, "Field is hidden, as authored."),
            opt("isPrimaryKey", Bool, "Field is a primary key, as authored."),
            opt("defaultValueExp", Str, "Default-value expression, as authored."),
            opt("aggType", Str, "Aggregation type, as authored."),
            opt("isAggFun", Bool, "Whether the field is an aggregate, as authored."),
            opt("periodType", Str, "Period type, as authored."),
            opt("dateFormat", Str, "Date format, as authored."),
            opt("dateKeyValueFormat", Str, "Date key/value format, as authored."),
            opt("displayFormat", Str, "Display format, as authored."),
            opt("displayDimension", Str, "Display dimension, as authored."),
            opt("textField", Str, "Text field, as authored."),
            opt("decimal", Number, "Decimal places, as authored."),
            opt("precision", Number, "Precision, as authored."),
            opt("geoType", Str, "Geo type, as authored."),
            opt("extractable", Bool, "Extractable flag, as authored."),
            opt("isAutoInc", Bool, "Auto-increment flag, as authored."),
            opt("newborn", Bool, "Newborn flag, as authored."),
            opt(
                "isOriginalFieldInvalid",
                Bool,
                "Whether the original field is invalid, as authored.",
            ),
            opt("fileModifyTimeField", Str, "File modify-time field, as authored."),
            opt(
                "fieldStorageInfo",
                Object,
                "Storage details of the field, as authored.",
            ),
            opt(
                "modifiedInfo",
                Object,
                "Modification details of the field, as authored.",
            ),
            opt("labels", Array, "Labels on the field, as authored."),
        ],
        meta_open: true,
        notes: "For a table field, meta is a copy of the field's dimension or measure definition in the .tbl, plus the source_* keys the scanner adds, so keys other than the ones listed can occur: the platform adds dimension properties over time. A column has one node, identified by its database name (dbfield), which is what pages, dashboards and reports write; its display name is the node's name. The display name is used in the id only when the file gives no dbfield. A page source bound to a table has its own field nodes for the columns the page uses, each with a FieldAlias edge to the table's column.",
    },
    NodeTypeSchema {
        node_type: NodeType::Action,
        summary: "An action configured on a component (click handler and similar).",
        id_prefixes: &["action"],
        id_formats: &["action:<page path>|<component id>|<action id>"],
        path_meaning: "The page path the action lives in.",
        meta_keys: &[
            req(
                "triggerType",
                Str,
                "Event that fires the action, for example click; may be an empty string.",
            ),
            req(
                "condition",
                Any,
                "Raw condition value as authored, or null (null on every action seen so far).",
            )
            .nullable(),
            req(
                "conditionExp",
                Str,
                "Condition expression, or null. The platform evaluates it only when enabled is \"condition\".",
            )
            .nullable(),
            req(
                "enabled",
                Str,
                "\"true\" (always runs), \"condition\" (runs when conditionExp holds) or \"false\" (switched off, never runs).",
            ),
            req(
                "order",
                Number,
                "Position in the component's action list, from 1. See the rule actions-run-in-order.",
            ),
            opt(
                "title",
                Str,
                "Name the author gave the action, often what the step is for. Absent on most actions.",
            ),
            opt(
                "waitStatus",
                Str,
                "Result of the earlier action this one waits for: success, fail or end (either). Absent means success.",
            ),
            req(
                "waitPrev",
                Str,
                "Which earlier action this one waits for: 'nowait' or a '<component>.<action>' reference; null means the one before it.",
            )
            .nullable(),
            opt(
                "settings",
                Object,
                "Pages: the action's other settings with the file's own key names, for example dataRange (which rows an updateData / deleteData touches, see the rule row-scope-of-updates), primaryKeyFieldValues, confirmMsg, successMsg, errorMsg, closeWhenSuccess, content (showMessage), compId / propertyName / propertyValue (setComponentProperty), models (refreshModels), url (webAPI, without its query string). Values passed to webAPI and script actions are left out, because they can hold credentials; those of link and setParamValue are on their PassesParam / ActionSetsParam edges.",
            ),
        ],
        meta_open: false,
        notes: "A setting that is switched off, such as a confirmMsg without showConfirmDialog, is not in settings. The action's own type (submitData, link, ...) is not stored in meta; it shows in the edges the action has (see each Action* edge type) and in the node name (<actionType>:<action id>). A switched-off action (enabled \"false\") has only its incoming Triggers edge: what it would write, open or call is left out, because it never happens.",
    },
    NodeTypeSchema {
        node_type: NodeType::Condition,
        summary: "An expression with a semantic role: a component's exp / visibleCondition / disableCondition, an action's condition or conditionExp, or a model filter clause. On dashboards and reports every expression is one: data items, report cells, filters, sorts, style rules, ${...} text macros and custom fields.",
        id_prefixes: &["cond"],
        id_formats: &[
            "cond:<page path>|<component id>#<property>#<n> (component expression; n is the occurrence index)",
            "cond:<page path>|<component id>#<action id>#conditionExp (action conditionExp)",
            "cond:<page path>|<component id>#<action id>#condition (action condition)",
            "cond:<page path>|<source id>#filter#<n>#exp (model filter expression)",
            "cond:<page path>|<source id>#filter#<n>#clause (model filter clause)",
            "cond:<report path>|<sheet id>#<cell address>#0 (formula of a report cell, for example main#C5#0)",
            "cond:<dashboard or report path>|<component id>#<property path>#<n> (any other expression on a component, for example kpi1#measure#0, or main#C5.filters#1 on a cell)",
            "cond:<dashboard or report path>|<component id>#<action id>.<property path>#<n> (expression inside an action)",
            "cond:<dashboard or report path>|<source id>#customFields.<column>#0 (custom field defined on a source)",
            "cond:<path of the .tbl file>|<step id>#<filter, join, update.set, update.where or column.<dbfield>>#<n> (expression in a dataflow step; n counts from 0)",
            "cond:<path of the .tbl file>|$table#<column.<dbfield>, default.<dbfield> or dataFilter>#0 (expression of the table itself)",
            "cond:<page path>|<source id>.<step id>#... (the same in a dataflow defined in a page, dashboard or report)",
            "cond:<page path>|<source id>#<customFields.<column> or params.<param>>#0 (custom field, or value passed to a parameter, of a page source)",
            "cond:<dashboard or report path>|$page#<property path>#<n> (expression that belongs to no component)",
        ],
        path_meaning: "The page or table file the condition lives in.",
        meta_keys: &[
            req(
                "condition_type",
                Str,
                "What kind of expression this is: FieldExp, VisibleCondition (shown while it holds), DisableCondition (locked while it holds), SourceFilterExp, ... On dashboards and reports also CustomFieldExp, ComponentFilter, HavingFilter, SortExp, StyleCondition, ActionValueExp and TextMacro. In tables and dataflows: StepFilter, JoinCondition, ComputedColumn, AggregateColumn, SplitColumn, PivotColumn, UnpivotColumn (the columns or fixed values it takes, one per new row), UpdateAssignment, UpdateCondition, TableColumnExp, TableFilter and ColumnDefault. On page sources: CustomFieldExp, SourceParam, and AutoFilter / AutoSort (an input component that filters or sorts the source by what the user enters, see the rule model-filters-are-conditions; raw_expr is only the filtered column).",
            ),
            req(
                "effect_type",
                Str,
                "What the expression controls (for example Compute, Show, Disable, Filter, Join, Write, Default, Sort, Style, Display).",
            ),
            req("subject_type", Str, "Type of the owner."),
            req("raw_expr", Str, "The expression as written."),
            req(
                "normalized_expr",
                Str,
                "The expression after symbol normalisation. On dashboards and reports: source ids replaced by table names and column names by field names. In tables and dataflows: names replaced by [table].[column] when they stand for one table column.",
            ),
            req("json_path", Str, "Location inside the page or table JSON."),
            req("owner_type", Str, "Type of the owner."),
            req("owner_id", Str, "Id of the owner within the page or table."),
            opt(
                "combined_with",
                Str,
                "Filter of a page source: OR when a row needs to match only one of the source's filter conditions. Absent means a row must match all of them. Dashboards, reports and dataflows write such a filter as one expression joined with OR.",
            ),
            opt("step", Str, "Dataflow: alias of the step the expression is in."),
            opt(
                "column",
                Str,
                "Tables and dataflows: display name of the column the expression computes or fills.",
            ),
            opt("join_type", Str, "JoinCondition: LeftJoin, InnerJoin, AntiJoin (rows of the left input without a match), SemiJoin, FullJoin."),
            opt("left", Str, "JoinCondition: alias of the left input."),
            opt("right", Str, "JoinCondition: alias of the right input."),
            opt("split", Object, "SplitColumn: how the source column is cut into parts."),
            req(
                "referenced_symbols",
                Array,
                "Array of symbols (model:..., component:..., param:..., option:<column of the option list's table>, user:<property>, system:<name>) the expression references. On dashboards and reports also cell:<address or range> and item:<data item id>.",
            ),
            opt(
                "property",
                Str,
                "Dashboards and reports: the property path that holds the expression (measure, title.value, C5.filters, ...).",
            ),
            opt("item_id", Str, "Id of the data item (compField1, ...) the expression is on."),
            opt(
                "role",
                Str,
                "Role of the data item as authored: dimension, measure or dimensionOrMeasure.",
            ),
            opt("caption", Str, "Caption of the data item or custom field; may hold ${...} macros."),
            opt(
                "aggregation",
                Str,
                "Aggregation set next to the expression; absent when the expression aggregates itself or the field's default applies.",
            ),
            opt("unit", Str, "Unit shown after the value."),
            opt(
                "display_format",
                Str,
                "Number or date format: the format string when the page defines it, otherwise the platform's format name.",
            ),
            opt("cell", Str, "Address of the report cell the expression is on."),
            opt("row_label", Str, "Nearest static text to the left of the cell."),
            opt(
                "column_label",
                Str,
                "Static header texts above the cell, top to bottom, joined with ' / '.",
            ),
        ],
        meta_open: false,
        notes: "Model filter clauses are Condition nodes owned by the model (json_path starts with sources[...].filter); read raw_expr for the filter fields. On dashboards and reports they are owned by the page, because the table is shared; owner_id is the source id, and the filter applies to every expression that uses that source. Whether an expression is a business metric is not recorded: that differs per customer. Cell addresses and occurrence numbers change when cells or items are inserted, so ids are stable within one graph, not across edits.",
    },
    NodeTypeSchema {
        node_type: NodeType::Script,
        summary: "A script file: a backend Nashorn script (<name>.action.ts) or a project's frontend custom.ts. The <name>.action file next to a backend script is its compiled copy and has no node.",
        id_prefixes: &["script"],
        id_formats: &["script:<project-relative path of the script source file>"],
        path_meaning: "The script source file path (<name>.action.ts or custom.ts), the same project-relative path the id carries. Scripts are listed from files that were scanned, so a Script node is backed by a file (unlike a Page node created from a link target).",
        meta_keys: &[
            req(
                "kind",
                Str,
                "backend (<name>.action.ts, Nashorn) or frontend (custom.ts).",
            ),
            req(
                "content_hash",
                Str,
                "Hash of the script text (xxh64, hex). A later analysis pins itself to this value; it changes whenever the script text changes.",
            ),
            opt(
                "entry_names",
                Array,
                "Sorted names that can be called from outside. Backend: the exported names, and the functions a dataflow calls by name (onProcessData, ...). Frontend: every function in a CustomActions map, inside CustomJS or exported directly. Names only, no code.",
            ),
            opt(
                "bindings",
                Object,
                "Frontend only: the file's CustomJS map as { key: [names in its CustomActions] }, keys as written. A key is an absolute path, a bare file name (every page with that name), a file extension such as spg, or *. An empty list means the entry only has other hooks. Whether a binding takes effect also depends on where the file is; follow ExecutesScript for that.",
            ),
            opt(
                "imports",
                Array,
                "Backend only: every import specifier as written, in source order. svr-api/... is a platform module; the others are project scripts (see LinksScript).",
            ),
            opt(
                "parse_error",
                Str,
                "Set when the script has a syntax error; entry_names, bindings and imports are then unknown and absent.",
            ),
        ],
        meta_open: false,
        notes: "Written only for a graph bound to a project (--project-ref). The scan lists scripts and who calls them, but does not read what a script does; a script with no further edges is not known to be free of side effects.",
    },
    NodeTypeSchema {
        node_type: NodeType::Step,
        summary: "One step of a dataflow: it reads a table, or joins, filters, computes, groups, stacks or updates what its inputs deliver.",
        id_prefixes: &["step"],
        id_formats: &[
            "step:<path of the .tbl file>|<step id>",
            "step:<page path>|<source id>.<step id> (a dataflow defined in a page, dashboard or report)",
        ],
        path_meaning: "The file that defines the dataflow.",
        meta_keys: &[
            req(
                "step_type",
                Str,
                "ModelTable (reads a table file), DbTable (reads a database table), Sql, FileInput, Script, Select (computes and cleans columns), Join, Union, Agg (groups), Distinct (keeps one row per key), RowToCol (turns kinds of rows into columns), ColToRow (turns columns into rows), Update, Output (the result).",
            ),
            req(
                "order",
                Number,
                "Position in the dataflow, from 1; every input comes before the step that uses it.",
            ),
            opt("comment", Str, "Comment the author wrote on the step."),
            opt(
                "joins",
                Array,
                "Join: array of {type, left, right}, in order; left and right are step names. The conditions are the JoinCondition nodes.",
            ),
            opt("union_type", Any, "Union: how the branches are combined, as written."),
            opt("group_by", Array, "Agg and RowToCol: names of the grouping columns."),
            opt("distinct_by", Array, "Distinct: columns that must differ between rows."),
            opt(
                "keep_first_by",
                Array,
                "Distinct: sort order (column and asc or desc) that decides which of the duplicate rows stays: the first one.",
            ),
            opt("sql", Str, "Sql: the statement."),
            opt("datasource", Str, "Sql: data source the statement runs on."),
            opt("file_name", Str, "FileInput: name of the file."),
            opt("script_name", Str, "Script: name of the script; see LinksScript on the model."),
            opt(
                "changes",
                Array,
                "Changes to columns that are not formulas, in the file's own form: Refactor (rename, type), Trim, DeleteSpechars, SubString, RemoveField, ...",
            ),
            opt(
                "unused",
                Bool,
                "Only present, and true, on a step the Output does not use; it has no effect on the result.",
            ),
        ],
        meta_open: false,
        notes: "The node's name is the step's alias, which expressions use as [alias].[column]. To read a dataflow: MATCH (m)-[:Contains]->(s) for the steps, sort by order in meta, and follow (c)-[:DependsOn]->(s) back to the filters, joins and formulas (Condition nodes) of a step. The filter of a step applies to its output. For one column, start from DerivesFrom instead. The columns inside a dataflow are not nodes, only its output columns are. Written only for a graph bound to a project (--project-ref).",
    },
];

// ---------------------------------------------------------------- 边

/// SPG 页面写图的总入口：几乎所有页面侧的边都从这里产生。
const SPG: &str = "scanner/spg.rs::process_spg_file_from_value_with_identity";
/// 表达式里的模型字段读取最终经由这个函数落边。
const SPG_READ: &str = "scanner/spg.rs::add_model_read_with_scope";
/// 模型字段写入（含 action 的 validate / load）最终经由这个函数落边。
const SPG_WRITE: &str = "scanner/spg.rs::add_model_write_with_scope";
/// 按写法找到的引用（不依赖属性表）经由这个函数落边。
const SPG_REFERENCES: &str = "scanner/spg/references.rs::link_references";
const TBL: &str = "scanner/tbl.rs::process_tbl_file_from_string";

/// 脚本调用写图的总入口。
const SCRIPT: &str = "scanner/script.rs::process_script_links";
/// 看板、报表、门户写图的总入口。
const UI: &str = "scanner/ui.rs::process_ui_document";
/// 表与数据流的数据逻辑写图的总入口。
const FLOW: &str = "scanner/flow.rs::write_flow_logic";

/// 由组件产生的边共有的来源键。
const ACTOR_KEYS_COMPONENT: &[MetaKeySchema] = &[
    opt("actor_kind", Str, "component."),
    opt("actor_id", Str, "Id of the component within its page."),
    opt("operation", Str, "The edge type name."),
    opt(
        "reason",
        Str,
        "Human-readable sentence describing why the edge exists.",
    ),
    opt(
        "source_expr",
        Str,
        "Expression text the edge was derived from.",
    ),
    opt("target_model", Str, "Model the edge refers to."),
    opt("target_field", Str, "Field the edge refers to."),
    opt(
        "source_field",
        Str,
        "The property that names the column, on the columns of upload, signature and rich-text components.",
    ),
    opt("json_path", Str, "Where in the page JSON that property is."),
];

const NO_META: &[MetaKeySchema] = &[];

const EDGE_TYPES: &[EdgeTypeSchema] = &[
    EdgeTypeSchema {
        edge_type: EdgeType::UiToTable,
        summary: "A dashboard or report has a data source: a table, or a dataflow defined inside the page.",
        emitted: true,
        endpoints: &[pair(NodeType::Ui, NodeType::Model)],
        field_path: FieldPathUse::Always,
        field_path_meaning: "The table path as written in the source; the source id for a dataflow defined inside the page.",
        meta_keys: &[
            req(
                "source_id",
                Str,
                "Source id (model1, ...) that the page's raw expressions use.",
            ),
            opt(
                "table_path",
                Str,
                "Project-relative path of the table; absent for a dataflow defined inside the page. Tables with the same file name share one Model node, and this path tells which of them the page uses.",
            ),
        ],
        producers: &[producer(
            UI,
            "One edge per entry of sources whose table file was scanned, or that carries its own dataflow.",
        )],
        absent_when: "A source whose table file does not exist or cannot be read has no edge; the gap is a SCANNER_UNRESOLVED_REFERENCE occurrence in the IndexState record scanner_entry:<path>. The edge says that the source is declared, not that anything uses it: see Reads.",
    },
    EdgeTypeSchema {
        edge_type: EdgeType::Contains,
        summary: "Structural containment: page contains component, component contains component, model contains field, dataflow contains step.",
        emitted: true,
        endpoints: &[
            pair(NodeType::Page, NodeType::Component),
            pair(NodeType::Ui, NodeType::Component),
            pair(NodeType::Component, NodeType::Component),
            pair(NodeType::Model, NodeType::Field),
            pair(NodeType::Model, NodeType::Step),
        ],
        field_path: FieldPathUse::Never,
        field_path_meaning: "Not set.",
        meta_keys: NO_META,
        producers: &[
            producer(
                FLOW,
                "A table file, or a dataflow defined in a page, dashboard or report: model -> each parameter it declares, and each step of its dataflow.",
            ),
            producer(
                SPG,
                "Second pass over the page's components: page -> every component, and parent component -> nested component (one Component parent each).",
            ),
            producer(
                SPG,
                "A dataflow embedded in the page: model -> each of its dimension fields; a model with a filter also contains the implicit field totalRowCount__ (the totalRowCount__ edge is missing when the model node does not exist yet at that point, see DependsOn).",
            ),
            producer(
                "scanner/spg.rs::ensure_model_field",
                "Every model.field a page expression touches: page source -> field, and table -> column when the table has that column.",
            ),
            producer(TBL, "A .tbl: model -> each dimension and measure field."),
            producer(
                UI,
                "Dashboard or report -> every component (report sheets included), and parent component -> nested component; a dataflow defined inside the page -> each of its fields.",
            ),
        ],
        absent_when: "Complete for what the scanner parsed.",
    },
    EdgeTypeSchema {
        edge_type: EdgeType::Triggers,
        summary: "A component owns an action (the action fires from that component).",
        emitted: true,
        endpoints: &[pair(NodeType::Component, NodeType::Action)],
        field_path: FieldPathUse::Never,
        field_path_meaning: "Not set.",
        meta_keys: NO_META,
        producers: &[
            producer(
                SPG,
                "Actions pass: every action of every component gets component -> action.",
            ),
            producer(UI, "The same for actions on dashboards and reports."),
        ],
        absent_when: "Complete for what the scanner parsed.",
    },
    EdgeTypeSchema {
        edge_type: EdgeType::Reads,
        summary: "A component's expression reads a model field.",
        emitted: true,
        endpoints: &[
            pair(NodeType::Component, NodeType::Field),
            pair(NodeType::Component, NodeType::Model),
        ],
        field_path: FieldPathUse::Always,
        field_path_meaning: "<model>.<field> that is read; just <model> when the expression names the model without a field (a bare ${model1}), which goes with a Model target.",
        meta_keys: &[
            opt("actor_kind", Str, "component."),
            opt("actor_id", Str, "Component id."),
            opt("operation", Str, "Reads."),
            opt("reason", Str, "Why the edge exists."),
            opt(
                "json_path",
                Str,
                "Where in the page JSON the expression is.",
            ),
            opt("source_expr", Str, "The expression text."),
            opt(
                "source_field",
                Str,
                "The property holding the expression (exp, value, ...).",
            ),
            opt("target_model", Str, "Model read."),
            opt("target_field", Str, "Field read."),
            opt(
                "bare_symbol",
                Str,
                "Set when the reference had no model prefix and was resolved through the data context.",
            ),
            opt("resolution", Str, "How a bare symbol was resolved."),
            opt("target_model_path", Str, "Path of the resolved model."),
            opt(
                "data_context_component_id",
                Str,
                "Data-context component used for resolution.",
            ),
            opt("data_context_dataSet", Str, "Data set used for resolution."),
            opt(
                "data_context_json_path",
                Str,
                "JSON path used for resolution.",
            ),
            opt("data_context_source", Str, "Source used for resolution.").nullable(),
        ],
        producers: &[
            producer(
                SPG,
                "A component expression (exp, value, visibleCondition, ...) that references model.field, through add_model_read_with_scope.",
            ),
            producer(
                SPG_READ,
                "Writes the Component -> Model edge and, when the field name is known, the Component -> Field edge; a local model whose source maps to a physical table gets the same pair again on the physical table.",
            ),
            producer(
                SPG,
                "A bare symbol in a component's value that is not a model, component or parameter, inside an inherited data context: resolved against the context's data set.",
            ),
            producer(
                UI,
                "Dashboards and reports: one edge per component and field, over all expressions of the component (filters, sorts and text included), and through custom fields to the fields they use. The expressions themselves are the Condition nodes that depend on the same field.",
            ),
            producer(
                SPG_REFERENCES,
                "Every other place in a component that names a declared page source: a property whose whole value is <source>.<field> (a list column's field, a combobox's dimension), ${...} inside text, an = expression, and a property whose value is a source id (dataSet). A name with no source in front is a field of the surrounding data set. The meta holds only source_expr, source_field, json_path and target_model.",
            ),
        ],
        absent_when: "A component whose expressions reference no model or field has no Reads edge. A component bound through a data context may only show a Reads edge with a bare_symbol resolution. On dashboards and reports the fields used by a source filter are not on the components: they are on the filter's Condition node.",
    },
    EdgeTypeSchema {
        edge_type: EdgeType::Writes,
        summary: "A component writes a model field: the one its submitField names, or one of the columns an upload, signature or rich-text component stores its result in.",
        emitted: true,
        endpoints: &[pair(NodeType::Component, NodeType::Model)],
        field_path: FieldPathUse::Always,
        field_path_meaning: "<model>.<field> that is written.",
        meta_keys: ACTOR_KEYS_COMPONENT,
        producers: &[
            producer(
                SPG,
                "A submitField names a column of the nearest dataSet or a qualified model.field. The model id is case sensitive. BI looks up a visible field short id before splitting the first dot. Use brackets for a literal dotted column, as in model.[a.b]. A disabled or unresolved binding produces no write. A valid binding also adds a FieldWrite edge.",
            ),
            producer(
                SPG_REFERENCES,
                "The columns of its dataSet that an upload component writes (fileId, fileName, fileSize, modifyTime, fileContent and each moreFields[].name), a richtextinput with attachUploadEnable (the same properties, for its attachments) or a signinput (contentField, modifyTimeField): one edge per property. source_field says which property names the column.",
            ),
        ],
        absent_when: "Only components with a submitField, and upload, richtextinput and signinput components with a dataSet, produce it.",
    },
    EdgeTypeSchema {
        edge_type: EdgeType::FieldWrite,
        summary: "Field-level edge written next to a model-level one by the same actor: a component's submitField or one of its upload columns (see Writes), or an action. Despite the name it is not always a write: meta.operation says which (Writes, ActionWrites, ActionValidates, ActionLoadsData).",
        emitted: true,
        endpoints: &[
            pair(NodeType::Action, NodeType::Field),
            pair(NodeType::Component, NodeType::Field),
        ],
        field_path: FieldPathUse::Always,
        field_path_meaning: "<model>.<field> that is written, validated or loaded; <model>.* for ActionLoadsData.",
        meta_keys: &[
            opt(
                "draft_input_order",
                Array,
                "On a submitData field with multiple contributors, instance ids in order of last possible draft assignment. Selected roots run in selector order, children before parents. For ordinary inputs assigning one row and column, the last active value wins. Actual rows and dynamic conditions depend on runtime state.",
            ),
            opt(
                "input_ids",
                Array,
                "For project form operations, page-local component instance ids that contribute this field or model, in page order. Resolve each as comp:<page>|<id> to inspect its json_path. Overlapping selections include each instance once.",
            ),
            opt("actor_kind", Str, "component | action."),
            opt("actor_id", Str, "Id of the actor."),
            opt(
                "operation",
                Str,
                "Writes (component), ActionWrites, ActionValidates or ActionLoadsData: the model-level edge type written next to this one. Filter on it before calling the edge a write.",
            ),
            opt("reason", Str, "Why the edge exists."),
            opt("trigger", Str, "Action trigger, on action actors."),
            opt(
                "source_expr",
                Str,
                "Value expression, when the write has one.",
            ),
            opt("target_model", Str, "Model written."),
            opt(
                "target_field",
                Str,
                "Field written; absent on ActionLoadsData.",
            ),
            opt("source_field", Str, "The property holding the reference."),
            opt("json_path", Str, "Where in the page JSON the reference is."),
        ],
        producers: &[producer(
            SPG_WRITE,
            "Called for every model-level Writes / ActionWrites / ActionValidates / ActionLoadsData edge; when the field name is non-empty it adds Actor -> Field with the same meta, on the local model and again on the physical table.",
        )],
        absent_when: "A write whose field cannot be resolved has only the model-level edge.",
    },
    EdgeTypeSchema {
        edge_type: EdgeType::ActionWrites,
        summary: "An action writes to a model (submitData, insertData, updateData, deleteData, ...).",
        emitted: true,
        endpoints: &[pair(NodeType::Action, NodeType::Model)],
        field_path: FieldPathUse::Always,
        field_path_meaning: "<model>.<field> that is written.",
        meta_keys: &[
            opt(
                "draft_input_order",
                Array,
                "On a submitData field with multiple contributors, instance ids in order of last possible draft assignment. Selected roots run in selector order, children before parents. For ordinary inputs assigning one row and column, the last active value wins. Actual rows and dynamic conditions depend on runtime state.",
            ),
            opt(
                "input_ids",
                Array,
                "For project form operations, page-local component instance ids that contribute this field or model, in page order. Resolve each as comp:<page>|<id> to inspect its json_path. Overlapping selections include each instance once.",
            ),
            opt("actor_kind", Str, "action."),
            opt("actor_id", Str, "Action id."),
            opt("operation", Str, "ActionWrites."),
            opt("trigger", Str, "Event that fires the action."),
            opt("reason", Str, "Why the edge exists."),
            opt("source_expr", Str, "Value expression."),
            opt("target_model", Str, "Model written."),
            opt("target_field", Str, "Field written."),
            opt("source_field", Str, "The property holding the reference."),
            opt("json_path", Str, "Where in the page JSON the reference is."),
        ],
        producers: &[
            producer(
                SPG,
                "submitData links to bound input fields in the selected form. Default scope is the nearest dialog or the page. An explicit dataset submission links to selected models only, because the modified rows are known at runtime. A draft restricted to datasets has no component roots. An unsupported range produces a diagnostic and no write edges.",
            ),
            producer(
                SPG,
                "updateData and insertData link to their assigned columns. deleteData acts on rows. When checked or highlighted row selection requires a component that cannot be found, the action produces no writes.",
            ),
            producer(
                SPG_REFERENCES,
                "copyDataTo / importData: one edge per mapped field of the target data set. insertData / updateData / deleteData without field values, and any other target data set: one model-level edge.",
            ),
        ],
        absent_when: "Action types that write nothing have no such edge.",
    },
    EdgeTypeSchema {
        edge_type: EdgeType::ActionReads,
        summary: "An action reads a component, a field, a model or another symbol.",
        emitted: true,
        endpoints: &[
            pair(NodeType::Action, NodeType::Field),
            pair(NodeType::Action, NodeType::Model),
            pair(NodeType::Action, NodeType::Component),
        ],
        field_path: FieldPathUse::Always,
        field_path_meaning: "<model>.<field> that is read; just <model> when the expression names the model without a field (a bare ${model1}), which goes with a Model target; the component id for a Component target; param:<id>, $user.<property> or $<variable> for the other symbols, as written on the page.",
        meta_keys: &[
            opt("actor_kind", Str, "action."),
            opt("actor_id", Str, "Action id."),
            opt(
                "operation",
                Str,
                "Reads or ActionReads; ActionReads on a Component, parameter, user property or system variable target.",
            ),
            opt("trigger", Str, "Event that fires the action."),
            opt("reason", Str, "Why the edge exists."),
            opt("source_expr", Str, "Expression text."),
            opt("target_model", Str, "Model read."),
            opt("target_field", Str, "Field read."),
            opt("source_field", Str, "The property holding the reference."),
            opt("json_path", Str, "Where in the page JSON the reference is."),
            opt(
                "target_component",
                Str,
                "Component id, on a Component target.",
            ),
        ],
        producers: &[
            producer(
                SPG,
                "An expression-valued field of an insertData / updateData / deleteData action that references model.field.",
            ),
            producer(
                SPG,
                "A link action's data entries: expressions in parameter values.",
            ),
            producer(
                SPG,
                "A setParamValue action's params: expressions in parameter values.",
            ),
            producer(
                UI,
                "Any expression inside an action on a dashboard or report; and exportData, which reads the component or sheet it exports.",
            ),
            producer(
                SPG_REFERENCES,
                "Every other place in an action that names a page source, a component, a parameter, a user property or a system variable, for all action types: the target is that field, model, component or symbol. An action that finds its rows by key also reads the key columns (source_field primaryKeyFieldValues). Distinct properties such as dataComponent and submitComponent retain separate read edges even when both target the same component.",
            ),
        ],
        absent_when: "No action read is emitted for a disabled selector or a missing target.",
    },
    EdgeTypeSchema {
        edge_type: EdgeType::ActionNavigates,
        summary: "A link action opens another page.",
        emitted: true,
        endpoints: &[
            pair(NodeType::Action, NodeType::Page),
            pair(NodeType::Action, NodeType::Ui),
        ],
        field_path: FieldPathUse::Always,
        field_path_meaning: "Project-relative path of the target page.",
        meta_keys: &[
            opt("actor_kind", Str, "action."),
            opt("actor_id", Str, "Action id."),
            opt("operation", Str, "ActionNavigates."),
            opt("trigger", Str, "Event that fires the action."),
            opt("reason", Str, "Why the edge exists."),
            opt("target_model", Str, "Target page name."),
            opt(
                "reference",
                Str,
                "Dashboards and reports only: the target as the file writes it, for example $ANA:/sales/detail.rpt. field_path is what it resolves to.",
            ),
        ],
        producers: &[
            producer(
                SPG,
                "A link action with targetType app whose path is an index into referenceResources that resolves to a .spg page path: the target Page node is upserted, then Action -> Page.",
            ),
            producer(
                UI,
                "A link action on a dashboard or report whose path resolves to a scanned page, dashboard, report or portal.",
            ),
        ],
        absent_when: "A link from a .spg page to a dashboard or report produces no edge yet; it is recorded like the cases below. A link whose target cannot be resolved to a page path (index out of range, an absolute path, a URI, an unknown $-prefix, a target that is not .spg) produces no edge and no Page node; the gap is recorded as a SCANNER_UNRESOLVED_REFERENCE occurrence in the IndexState record scanner_entry:<page path> (a link with no path at all is recorded too, as a missing index). A link whose path resolves but whose file is not among the scanned files is treated the same way: no edge, no Page node, no param node under the missing target, and the occurrence's detail names the resolved path. Absence is not proof there is no navigation. The query-time diagnostic UNRESOLVED_PAGE_NAVIGATION only fires for a target node that is missing from the graph, which this scanner never leaves, so it does not cover any of these cases; use the scanner_entry record.",
    },
    EdgeTypeSchema {
        edge_type: EdgeType::PassesParam,
        summary: "A value is passed into a parameter: by a link action to the target page, or by a page source to the table or dataflow it reads.",
        emitted: true,
        endpoints: &[
            pair(NodeType::Action, NodeType::Field),
            pair(NodeType::Component, NodeType::Field),
            pair(NodeType::Condition, NodeType::Field),
        ],
        field_path: FieldPathUse::Always,
        field_path_meaning: "The value expression being passed (for example =model1.fieldA), not a model.field path.",
        meta_keys: &[
            opt(
                "actor_kind",
                Str,
                "action | component (an embedding component).",
            ),
            opt("actor_id", Str, "Action id."),
            opt("operation", Str, "PassesParam."),
            opt("trigger", Str, "Event that fires the action."),
            opt("reason", Str, "Why the edge exists."),
            opt("target_field", Str, "Parameter name."),
            opt("source_expr", Str, "Value expression."),
        ],
        producers: &[
            producer(
                SPG,
                "A link action with a resolved target page: one Action -> param:<page path>|<param> edge per data entry. The endpoint shares identity with reads and assignments of that parameter on the target page.",
            ),
            producer(
                "scanner/spg/settings.rs::link_embed_params",
                "An embedsuperpage component with a resolved target page: one Component -> param:<page path>|<param> edge per entry of its params.",
            ),
            producer(
                UI,
                "The same for a link action on a dashboard or report, and for the query string of an iframe that embeds a scanned page.",
            ),
            producer(
                "scanner/spg/source_logic.rs::write_source_logic",
                "A page source that sets a parameter of its table or dataflow: Condition (condition_type SourceParam, the value) -> param:<table path>|<param> or param:<page path>|<source id>.<param>. The Condition's DependsOn edges name the components and page parameters the value comes from.",
            ),
        ],
        absent_when: "Only link actions and embedded pages that carry parameters and whose target resolves produce it. A parameter the table does not declare is a SCANNER_UNRESOLVED_REFERENCE occurrence. On dashboards and reports the parameters of a source are not read.",
    },
    EdgeTypeSchema {
        edge_type: EdgeType::ActionSetsParam,
        summary: "An action sets a page parameter: setParamValue, or an action that stores its result there (webAPI, importData, ocr).",
        emitted: true,
        endpoints: &[pair(NodeType::Action, NodeType::Field)],
        field_path: FieldPathUse::Always,
        field_path_meaning: "The value expression being assigned (for example =model1.fieldB); response when the parameter receives the reply of a webAPI or importData action.",
        meta_keys: &[
            opt("actor_kind", Str, "action."),
            opt("actor_id", Str, "Action id."),
            opt("operation", Str, "ActionSetsParam."),
            opt("trigger", Str, "Event that fires the action."),
            opt("reason", Str, "Why the edge exists."),
            opt("target_field", Str, "Parameter name."),
            opt(
                "source_expr",
                Str,
                "Value expression, or the name of the recognised field.",
            ),
            opt(
                "source_field",
                Str,
                "The setting that names the parameter: responseToVarName, responseToVarNames or compValues. Absent on setParamValue.",
            ),
            opt(
                "value_source",
                Str,
                "With source_field: response, recognised field or expression.",
            ),
        ],
        producers: &[
            producer(
                SPG,
                "A setParamValue action: one Action -> param:<page path>|<param> edge per entry of the action's params.",
            ),
            producer(
                "scanner/spg/settings.rs::link_result",
                "webAPI / importData with responseToVarName; ocr with responseToVarNames or compValues whose name is a parameter and not a component.",
            ),
            producer(
                UI,
                "The same on dashboards and reports, for parameters the page declares.",
            ),
        ],
        absent_when: "Only the action types above produce it. Scripts can set parameters too, and that is not recorded.",
    },
    EdgeTypeSchema {
        edge_type: EdgeType::ActionControlsComponent,
        summary: "An action controls a UI component: opens or closes a dialog, shows or hides a component, switches a panel, sets a property or a value.",
        emitted: true,
        endpoints: &[pair(NodeType::Action, NodeType::Component)],
        field_path: FieldPathUse::Never,
        field_path_meaning: "Not set.",
        meta_keys: &[
            opt("actor_kind", Str, "action."),
            opt("actor_id", Str, "Action id."),
            opt("operation", Str, "ActionControlsComponent."),
            opt("trigger", Str, "Event that fires the action."),
            opt(
                "reason",
                Str,
                "Says whether it opens, closes, shows, hides or switches.",
            ),
            opt(
                "target_component",
                Str,
                "Id of the component shown or hidden, on showComponent / hideComponent.",
            ),
            opt("dialog", Str, "Dialog id, for showDialog and closeDialog."),
            opt("panel", Str, "Panel id, for switchPanel; null when unset.").nullable(),
            opt("panelbook", Str, "Panel book id, for switchPanel."),
            opt("source_field", Str, "The property holding the reference."),
            opt("json_path", Str, "Where in the page JSON the reference is."),
            opt(
                "source_expr",
                Str,
                "The property's value, on edges found by property name.",
            ),
            opt(
                "value_source",
                Str,
                "On ocr edges: recognised field or expression.",
            ),
        ],
        producers: &[
            producer(
                SPG,
                "showComponent / hideComponent: one edge per entry of the action's target components.",
            ),
            producer(SPG, "showDialog: the dialog component named by the action."),
            producer(
                SPG,
                "closeDialog: the nearest dialog around the component the action sits on.",
            ),
            producer(SPG, "switchPanel: the action's panel book."),
            producer(
                "scanner/spg/settings.rs::link_result",
                "ocr: each component that receives a recognised value.",
            ),
            producer(
                UI,
                "Dashboards and reports: switchPanel (the panel book), setComponentProperty (the component) and filter (each component in its scope).",
            ),
            producer(
                SPG_REFERENCES,
                "setComponentProperty / invokeComponentMethod (the component they act on) and scroll (the component scrolled to).",
            ),
        ],
        absent_when: "Only UI-control action types produce it. A closeDialog outside any dialog has no edge: it closes the dialog in which another page opened this one, and the page does not say which. A showComponent / hideComponent whose target id is not a component of the page produces no edge (the scanner does not create the target, and the store drops an edge to a missing node), and nothing in the graph marks the gap.",
    },
    EdgeTypeSchema {
        edge_type: EdgeType::ActionValidates,
        summary: "A form validation action or the validation step of submitData checks a model field.",
        emitted: true,
        endpoints: &[pair(NodeType::Action, NodeType::Model)],
        field_path: FieldPathUse::Always,
        field_path_meaning: "<model>.<field> that is validated.",
        meta_keys: &[
            opt(
                "input_ids",
                Array,
                "For project form operations, page-local component instance ids that contribute this field or model, in page order. Resolve each as comp:<page>|<id> to inspect its json_path. Overlapping selections include each instance once.",
            ),
            opt("actor_kind", Str, "action."),
            opt("actor_id", Str, "Action id."),
            opt("operation", Str, "ActionValidates."),
            opt("trigger", Str, "Event that fires the action."),
            opt("reason", Str, "Why the edge exists."),
            opt("source_expr", Str, "Expression text."),
            opt("target_model", Str, "Model validated."),
            opt("target_field", Str, "Field validated."),
        ],
        producers: &[producer(
            SPG,
            "validateForm, legacy validateData, and project submitData with validation enabled (default). Each selected, visible bound input contributes a model edge and a FieldWrite with operation ActionValidates. A nested dialog or canvas requires selection as a root. The draft submitCondition does not suppress validation.",
        )],
        absent_when: "No selected bound inputs, disabled action, or validation explicitly disabled for a submission.",
    },
    EdgeTypeSchema {
        edge_type: EdgeType::ActionLoadsData,
        summary: "A loadData / resetData style action loads or resets a model, or the components it names.",
        emitted: true,
        endpoints: &[
            pair(NodeType::Action, NodeType::Model),
            pair(NodeType::Action, NodeType::Component),
        ],
        field_path: FieldPathUse::Sometimes,
        field_path_meaning: "Action -> Model: <model>.* (the whole model), or just <model> for refreshModels. Action -> Component: not set.",
        meta_keys: &[
            opt(
                "input_ids",
                Array,
                "For project form operations, page-local component instance ids that contribute this field or model, in page order. Resolve each as comp:<page>|<id> to inspect its json_path. Overlapping selections include each instance once.",
            ),
            opt("actor_kind", Str, "action."),
            opt("actor_id", Str, "Action id."),
            opt("operation", Str, "ActionLoadsData."),
            opt("trigger", Str, "Event that fires the action."),
            opt("reason", Str, "Why the edge exists."),
            opt(
                "target_model",
                Str,
                "Model loaded, on Action -> Model edges.",
            ),
            opt(
                "target_component",
                Str,
                "Component loaded or reset, on Action -> Component edges.",
            ),
        ],
        producers: &[
            producer(
                SPG,
                "Project resetData uses the selected datasets for dataset and primaryKey. Form recalculation by resetData, newData and loadData clears model keys under each selected root, including hidden children and parts. Nested dialogs and canvases require direct selection. A missing component list defaults to the canvas, an empty list selects nothing.",
            ),
            producer(
                SPG,
                "resetData, newData, refreshData and loadData link to each selected model with field <model>.* and a companion FieldWrite to field:<model>.* with operation ActionLoadsData.",
            ),
            producer(
                SPG,
                "refreshModels: the model node of every source it names, or of every source of the page when it names none or 'all', and of the table behind it. field_path is the source id; no FieldWrite edge.",
            ),
            producer(
                SPG,
                "Each named component without its own submitField also receives a direct edge without field_path when no dataset is selected.",
            ),
        ],
        absent_when: "Only load, reset or refresh actions produce this edge. A missing target component produces no Component edge. An unsupported form range produces a diagnostic and no load edges. With checked or highlighted rows, loadData stops on a deleted source component. An omitted row selector still permits form recalculation.",
    },
    EdgeTypeSchema {
        edge_type: EdgeType::EmbedsPage,
        summary: "A component embeds another page (composition, not a user navigation).",
        emitted: true,
        endpoints: &[
            pair(NodeType::Component, NodeType::Page),
            pair(NodeType::Component, NodeType::Ui),
        ],
        field_path: FieldPathUse::Always,
        field_path_meaning: "Project-relative path of the embedded page.",
        meta_keys: NO_META,
        producers: &[
            producer(
                SPG,
                "An embedsuperpage component whose resPath is an index into referenceResources that resolves to a .spg page path: the target Page node is upserted, then Component -> Page.",
            ),
            producer(
                UI,
                "An iframe on a dashboard or report whose url is the path of a scanned page, dashboard or report.",
            ),
        ],
        absent_when: "An embed whose target cannot be resolved (or has no resPath) produces no edge; the gap is recorded as a SCANNER_UNRESOLVED_REFERENCE occurrence in the IndexState record scanner_entry:<page path>. One whose path resolves but whose file is not among the scanned files is treated the same way: no edge and no Page node, and the occurrence's detail names the resolved path.",
    },
    EdgeTypeSchema {
        edge_type: EdgeType::DependsOn,
        summary: "Overloaded edge. operation = DependsOn: an expression depends on an upstream symbol (component value or property, parameter, user property, system variable, model field). operation = Conditions: a Condition node points at the owner it belongs to (Condition -> owner).",
        emitted: true,
        endpoints: &[
            pair(NodeType::Component, NodeType::Component),
            pair(NodeType::Component, NodeType::Field),
            pair(NodeType::Condition, NodeType::Action),
            pair(NodeType::Condition, NodeType::Component),
            pair(NodeType::Condition, NodeType::Condition),
            pair(NodeType::Condition, NodeType::Field),
            pair(NodeType::Condition, NodeType::Model),
            pair(NodeType::Condition, NodeType::Step),
            pair(NodeType::Condition, NodeType::Ui),
        ],
        field_path: FieldPathUse::Always,
        field_path_meaning: "For operation = DependsOn: the referenced symbol (for example comp:input2.value, param:param1, $user.id; model:model1.INCOME on a dashboard expression, as written there). On an expression of a table or dataflow the symbol is the name as written there ([alias].[column], joined with dots). For operation = Conditions: the json_path of the condition.",
        meta_keys: &[
            opt("actor_kind", Str, "component | condition."),
            opt("actor_id", Str, "Component id or condition id."),
            opt("operation", Str, "DependsOn or Conditions."),
            opt(
                "reason",
                Str,
                "Says whether the condition belongs to its owner or depends on a symbol.",
            ),
            opt("json_path", Str, "Location inside the page JSON."),
            opt("source_expr", Str, "Expression text."),
            opt(
                "source_field",
                Str,
                "Property holding the expression (visibleCondition, exp, ...), on component edges.",
            ),
            opt(
                "source_file",
                Str,
                "Page of the referring component, on component -> component edges.",
            ),
            opt("target_component", Str, "Referenced component id."),
            opt(
                "target_property",
                Str,
                "Property of the referenced component, when the reference names one.",
            ),
            opt("target_param", Str, "Referenced parameter name."),
            opt(
                "target_user_property",
                Str,
                "Referenced user property name, on component -> user: edges.",
            ),
            opt(
                "target_system_var",
                Str,
                "Referenced system variable name, on component -> system: edges.",
            ),
            opt(
                "condition_type",
                Str,
                "On condition -> owner edges: the condition kind.",
            ),
        ],
        producers: &[
            producer(
                SPG,
                "A component expression that references another component (value or property), a parameter, a user property or a system variable: Component -> that symbol, operation DependsOn.",
            ),
            producer(
                SPG,
                "Every Condition node: Condition -> its owner (component, action or model source), operation Conditions.",
            ),
            producer(
                FLOW,
                "Every filter, join and formula of a table or dataflow: Condition -> the step or table it belongs to (operation Conditions), and -> what each name in it stands for (operation DependsOn). A name is followed back through the steps: to the table column it was read from, or to the Condition that computed it on the way, or to a step whose content is not visible column by column (Sql, Script, FileInput, DbTable).",
            ),
            producer(
                SPG,
                "Every symbol a Condition references (component, param, model, user, system): Condition -> that symbol, operation DependsOn.",
            ),
            producer(
                SPG,
                "A model source filter: Condition -> the model's implicit field totalRowCount__, operation DependsOn.",
            ),
            producer(
                UI,
                "Every expression on a dashboard or report: Condition -> its owner (component, action, or the page for source filters and custom fields), operation Conditions; and Condition -> every field, model, component, parameter and user property it names, operation DependsOn. Condition -> Condition is a report cell that uses another cell, or an expression that uses a custom field or a data item of the same component.",
            ),
            producer(
                UI,
                "One Component -> Component, Component -> parameter or user property edge per pair, over all expressions of the component.",
            ),
            producer(
                SPG_REFERENCES,
                "A component property outside the expression list above that names a component, a parameter, a user property or a system variable.",
            ),
        ],
        absent_when: "Only symbols the expression parser recognises (component, param, user, system, model field) produce edges; other text is not tracked.",
    },
    EdgeTypeSchema {
        edge_type: EdgeType::DataflowInput,
        summary: "Dataflow lineage: a model takes another model as input (Model -> its input model). Also the local-model-to-table link of a page source.",
        emitted: true,
        endpoints: &[pair(NodeType::Model, NodeType::Model)],
        field_path: FieldPathUse::Always,
        field_path_meaning: "Path of the input table as written in the referring metadata.",
        meta_keys: NO_META,
        producers: &[
            producer(
                TBL,
                "A dataflow .tbl: each node's moduleTablePath, and each entry of properties.depends, becomes DataflowInput to that table file.",
            ),
            producer(
                SPG,
                "A dataflow embedded in a page: each node's moduleTablePath. A dwtable page source: local model -> the physical table it is bound to.",
            ),
            producer(
                UI,
                "A dataflow defined inside a dashboard or report: each node's moduleTablePath whose table file was scanned.",
            ),
        ],
        absent_when: "A path that leads to no scanned .tbl file produces no edge; the scan records it as SCANNER_UNRESOLVED_REFERENCE. Model-level only; for columns see DerivesFrom, for the steps in between see DataflowInternal.",
    },
    EdgeTypeSchema {
        edge_type: EdgeType::DataflowOutput,
        summary: "Reverse of the page-source binding: a physical table points back at the local model bound to it.",
        emitted: true,
        endpoints: &[pair(NodeType::Model, NodeType::Model)],
        field_path: FieldPathUse::Always,
        field_path_meaning: "Path of the table as declared by the page source.",
        meta_keys: NO_META,
        producers: &[producer(
            SPG,
            "A dwtable page source: physical table -> local model, written next to the DataflowInput in the other direction so a walk can go from the table back to the page source.",
        )],
        absent_when: "Only dwtable page sources produce it; a dataflow's own output is OutputsTo.",
    },
    EdgeTypeSchema {
        edge_type: EdgeType::OutputsTo,
        summary: "A table file names the database table that holds its data (dbTableName).",
        emitted: true,
        endpoints: &[pair(NodeType::Model, NodeType::Model)],
        field_path: FieldPathUse::Always,
        field_path_meaning: "Name of the table in the database.",
        meta_keys: NO_META,
        producers: &[producer(
            TBL,
            "A .tbl with a non-empty properties.dbTableName (App or DataFlow): table file -> model:db:<datasource>/<schema>.<dbTableName>. Files that name the same database table point at the same node. For a DataFlow this is the table it writes; for an App it is the table it describes.",
        )],
        absent_when: "A table without a dbTableName has no output table, and so no OutputsTo edge.",
    },
    EdgeTypeSchema {
        edge_type: EdgeType::FieldAlias,
        summary: "From a column of a page source to the same column of the table file behind it (field:app/order.spg|model1.order_no -> field:data/tables/sales/orders.tbl|order_no).",
        emitted: true,
        endpoints: &[pair(NodeType::Field, NodeType::Field)],
        field_path: FieldPathUse::Always,
        field_path_meaning: "<source id>.<dbfield> on the from side.",
        meta_keys: NO_META,
        producers: &[
            producer(
                SPG_READ,
                "A read through a local model whose source maps to a physical table: local field -> physical field, written next to the read edge.",
            ),
            producer(
                SPG_WRITE,
                "The same for writes, validations and loads through a local model.",
            ),
        ],
        absent_when: "The page source is a dataflow defined in the page, its table path leads to no scanned file, or the table has no such column: a custom field of the page, a platform value such as totalRowCount__, or a leftover name, which the scan records as SCANNER_UNRESOLVED_REFERENCE. This is the only stored field-to-field relation; multi-hop field lineage is computed at query time, not stored.",
    },
    EdgeTypeSchema {
        edge_type: EdgeType::OpensPage,
        summary: "A portal lists a page in its menu. The portal's type decides the device. Navigation from inside a page is ActionNavigates.",
        emitted: true,
        endpoints: &[
            pair(NodeType::Ui, NodeType::Ui),
            pair(NodeType::Ui, NodeType::Page),
        ],
        field_path: FieldPathUse::Always,
        field_path_meaning: "Project-relative path of the listed page.",
        meta_keys: &[
            req(
                "device",
                Str,
                "desktop when the portal is a .tpg, mobile when it is a .mpg. The page's own file name says nothing about the device.",
            ),
            req(
                "menu_path",
                Array,
                "Menu captions from the top of the portal down to the page.",
            ),
            req(
                "visibility",
                Str,
                "visible, hidden (the entry or a menu above it is switched off) or conditional.",
            ),
            opt(
                "visible_conditions",
                Array,
                "When conditional: the expressions that must all hold, outermost menu first.",
            ),
            opt(
                "via_folder",
                Str,
                "Folder path, when the portal mounts a whole folder rather than this page.",
            ),
        ],
        producers: &[producer(
            UI,
            "Every resPath in the portal's resourceRoot tree that is a scanned page; a folder gives one edge per scanned page in it. A page listed twice has two edges.",
        )],
        absent_when: "A menu entry whose file was not scanned, or is not a page (.html, .fapp, ...), has no edge; it is a SCANNER_UNRESOLVED_REFERENCE occurrence in scanner_entry:<portal path>. In a mounted folder, only scanned page types are listed.",
    },
    EdgeTypeSchema {
        edge_type: EdgeType::SetsParam,
        summary: "Declared in the enum, never written by the scanner. Parameter assignment is stored as ActionSetsParam; parameter passing as PassesParam.",
        emitted: false,
        endpoints: &[],
        field_path: FieldPathUse::Never,
        field_path_meaning: "Not applicable.",
        meta_keys: NO_META,
        producers: &[],
        absent_when: "Always absent; do not query it.",
    },
    EdgeTypeSchema {
        edge_type: EdgeType::DataflowInternal,
        summary: "What a dataflow step takes as input: another step of the same dataflow, a table file, or a table in a database (Step -> its input).",
        emitted: true,
        endpoints: &[
            pair(NodeType::Step, NodeType::Step),
            pair(NodeType::Step, NodeType::Model),
        ],
        field_path: FieldPathUse::Sometimes,
        field_path_meaning: "For a table: its path or name as written. Absent between steps.",
        meta_keys: &[req(
            "position",
            Number,
            "Position among the inputs, from 1. A LeftJoin keeps all rows of its left input; read which one that is from joins on the Step.",
        )],
        producers: &[producer(FLOW, "Every step of every dataflow.")],
        absent_when: "A step that reads nothing from the project (Sql, FileInput) has none. A table path that leads to no scanned file gives no edge; it is a SCANNER_UNRESOLVED_REFERENCE occurrence.",
    },
    EdgeTypeSchema {
        edge_type: EdgeType::DerivesFrom,
        summary: "Where the value of a dataflow's output column comes from (output column -> source). It skips the steps in between.",
        emitted: true,
        endpoints: &[
            pair(NodeType::Field, NodeType::Field),
            pair(NodeType::Field, NodeType::Condition),
            pair(NodeType::Field, NodeType::Step),
        ],
        field_path: FieldPathUse::Always,
        field_path_meaning: "<step alias>.<column> at which the value enters the dataflow or is computed. It tells two reads of the same table apart. For a table's own formula: the column name.",
        meta_keys: NO_META,
        producers: &[
            producer(
                FLOW,
                "Column -> table column: the value is passed on unchanged (it may be renamed, cleaned or converted on the way, see changes on the Step). Column -> Condition: a formula, aggregation, split or pivot computes it; the Condition's DependsOn edges lead on. Column -> Step: it comes out of an Sql, Script, FileInput or DbTable step.",
            ),
            producer(
                "scanner/spg/source_logic.rs::write_source_logic",
                "A custom field of a page source -> the Condition that computes it.",
            ),
        ],
        absent_when: "A column stored in a database table without a dataflow has none. A column with several edges is filled from several places: the branches of a Union, or joined inputs. A broken column gives none and is a SCANNER_UNRESOLVED_REFERENCE occurrence.",
    },
    EdgeTypeSchema {
        edge_type: EdgeType::DimensionTable,
        summary: "The column holds keys of this dimension table (column -> table). An expression such as [customer].[phone] looks the phone up there.",
        emitted: true,
        endpoints: &[pair(NodeType::Field, NodeType::Model)],
        field_path: FieldPathUse::Always,
        field_path_meaning: "Path of the dimension table as written.",
        meta_keys: NO_META,
        producers: &[producer(
            FLOW,
            "Every column of a table file or dataflow with a dimensionPath whose table file was scanned.",
        )],
        absent_when: "The column names no dimension table, or its path leads to no scanned file (a SCANNER_UNRESOLVED_REFERENCE occurrence).",
    },
    EdgeTypeSchema {
        edge_type: EdgeType::ExecutesScript,
        summary: "A page's script action runs a function that a custom.ts binds to the page.",
        emitted: true,
        endpoints: &[pair(NodeType::Action, NodeType::Script)],
        field_path: FieldPathUse::Always,
        field_path_meaning: "Name of the function.",
        meta_keys: &[opt(
            "page_key",
            Str,
            "The key in the script's CustomJS map that applies to the page: its absolute path, its file name, its extension or *. CustomActions when the file exports the function directly, outside that map.",
        )],
        producers: &[producer(
            SCRIPT,
            "An action of type script. Looks in the custom.ts of the page's own app and in public/hooks/custom.ts. A key for the page itself (path, else file name) wins over its extension, which wins over *, which wins over a CustomActions exported outside the CustomJS map; for equal keys the app's file wins.",
        )],
        absent_when: "A function that neither file binds to the page, or a file whose bindings cannot be read, gives no edge; it is a SCANNER_UNRESOLVED_REFERENCE occurrence in scanner_entry:<page path>. A page embedded in a page of another app runs with that app's custom.ts instead; the edge describes the page opened on its own. The platform's own sysdata scripts are not scanned.",
    },
    EdgeTypeSchema {
        edge_type: EdgeType::LinksScript,
        summary: "A webAPI action, a dataflow Script node or a script import points at a backend script.",
        emitted: true,
        endpoints: &[
            pair(NodeType::Action, NodeType::Script),
            pair(NodeType::Model, NodeType::Script),
            pair(NodeType::Script, NodeType::Script),
        ],
        field_path: FieldPathUse::Sometimes,
        field_path_meaning: "Name of the function that runs: the url's method parameter or execute for webAPI; onProcessScriptNode or onProcessData for a dataflow. Absent for an import, and when the name is only known at run time.",
        meta_keys: &[
            opt("call", Str, "webAPI, dataflow or import."),
            opt(
                "node_id",
                Str,
                "For a dataflow: id of the Script node in it.",
            ),
        ],
        producers: &[producer(
            SCRIPT,
            "webAPI: the url's path is a script of this project. Dataflow: data/script/<scriptName>.action.ts, unless the node holds its script inline. Import: resolved from the importing script's folder.",
        )],
        absent_when: "A url that names a host, is computed at run time or points outside the project gives no edge, nor does a script without source; each is a SCANNER_UNRESOLVED_REFERENCE occurrence in scanner_entry:<file path>. An edge can also come with such an occurrence, when the script exists but does not export the function. Calls made inside script code (fetch, require) are not read.",
    },
];

// ---------------------------------------------------------------- 解释规则与方言

const INTERPRETATION_RULES: &[InterpretationRule] = &[
    InterpretationRule {
        id: "static-only",
        rule: "The graph holds static metadata only. Runtime facts (whether a parameter is actually passed, whether a table has rows, what a user sees right now) cannot be read from it. Say 'cannot be determined from the graph' instead of guessing.",
    },
    InterpretationRule {
        id: "hidden-is-configuration",
        rule: "A component with a visibleCondition is shown only while that expression holds; one with a disableCondition is locked while that expression holds. That is intended behaviour, not a rendering fault; do not report it as a defect.",
    },
    InterpretationRule {
        id: "absent-edge-is-not-absent-relation",
        rule: "A missing edge does not always mean the relation does not exist. Check the edge type's absent_when: unresolved navigation or embed targets (recorded in the page's scanner_entry record) and unrecognised expression text produce no edge.",
    },
    InterpretationRule {
        id: "tables-are-found-by-name",
        rule: "Questions name a table by its file name or by its database table. Match m.name for the file name, and expect several rows: files in different folders can share a name and hold different columns, so say which path you answer about. For a database table, match the node with modelType DatabaseTable and follow OutputsTo backwards to the files.",
    },
    InterpretationRule {
        id: "dangling-page",
        rule: "A Page node with no Contains edge is not necessarily a reference to a missing file: a scanned page with no canvas has none either. In a project scan every Page node is backed by a scanned file, which has an IndexState record with key 'file_state:<path>'; a link or embed to a page that does not exist produces no Page node (see absent_when of ActionNavigates and EmbedsPage). A graph built by an older scanner version may still hold Page nodes without that record until its next scan, which removes them.",
    },
    InterpretationRule {
        id: "depends-on-is-overloaded",
        rule: "DependsOn has two meanings, told apart by meta.operation: 'Conditions' means the Condition node belongs to its owner (Condition -> owner); 'DependsOn' means the source depends on the target symbol.",
    },
    InterpretationRule {
        id: "field-write-is-not-always-a-write",
        rule: "FieldWrite edges are written next to Writes, ActionWrites, ActionValidates and ActionLoadsData. Read meta.operation before calling one a write: ActionValidates is a validation, ActionLoadsData (target field:<model>.*) is a load or reset.",
    },
    InterpretationRule {
        id: "field-nodes-include-symbols",
        rule: "Field nodes include page parameters (param:), user properties (user:) and system variables (system:), not only table fields (field:). The id prefix tells them apart and is authoritative; Newly scanned parameter nodes have meta.kind = param; the node alone does not prove a parameter declaration.",
    },
    InterpretationRule {
        id: "field-path-varies",
        rule: "r.field_path does not mean the same thing on every edge type: usually <model>.<field>, but an expression on PassesParam / ActionSetsParam, a page path on ActionNavigates / EmbedsPage, a table path on DataflowInput / DataflowOutput. See each edge type's field_path_meaning.",
    },
    InterpretationRule {
        id: "actions-run-in-order",
        rule: "When an event fires, the component's actions with that triggerType run in meta.order, each after the previous one succeeded. Only an action with enabled \"condition\" can change this, through waitPrev and waitStatus. Actions with enabled \"false\" are skipped and take no part in the order. Read order, enabled, conditionExp, waitPrev, waitStatus and title together before describing the steps of a button.",
    },
    InterpretationRule {
        id: "row-scope-of-updates",
        rule: "updateData and deleteData touch only the rows that settings.dataRange names: currentRow (also the default, filled in when the page leaves it out), checked, highlight, primaryKey (the rows whose key equals settings.primaryKeyFieldValues) or resultset (every row of the data set after its filters). Always state it when you describe such an action.",
    },
    InterpretationRule {
        id: "switched-off-settings-are-left-out",
        rule: "On .spg pages and dashboards the platform ignores a condition whose switch is not on: visibleCondition needs visible = condition, disableCondition needs disable = condition, conditionExp needs enabled = condition, validExp needs validEnabled. The editor keeps the unused text in the file; the graph leaves it out, so every condition you find is in force.",
    },
    InterpretationRule {
        id: "model-filters-are-conditions",
        rule: "Filters configured on a model are Condition nodes owned by that model (DependsOn edge with meta.operation = Conditions, json_path starting with sources[...].filter). Read their raw_expr for the filter fields and values. A row must match all filters of a source, unless their meta has combined_with OR: then one match is enough. Filters with condition_type AutoFilter are not written as an expression in the page: the input component they depend on filters the column by its value, in addition to the other filters, and does nothing while it is empty or hidden.",
    },
    InterpretationRule {
        id: "portals-list-pages-and-decide-the-device",
        rule: "An incoming OpensPage edge with meta.visibility other than hidden means a portal menu lists the page; meta.device on that edge says desktop or mobile, and a page listed by both kinds of portal is on both. File names and suffixes such as _H5 say nothing about the device. A page without such an edge is not unpublished or unused: business systems built from .spg pages leave many pages out of the portal on purpose and open them from another page (ActionNavigates, EmbedsPage) or by a direct link. Treating 'listed by a portal' as 'published' is a convention of some projects, for example a search over dashboards; do not assume it.",
    },
    InterpretationRule {
        id: "embedded-and-opened-pages",
        rule: "EmbedsPage and ActionNavigates are different facts. An embedded page is part of the page that shows it; an opened page is one the user goes to by an action. Never report one as the other, and never derive either from a similar file name or from an entry in referenceResources: a removed or switched-off action and a target that does not resolve have no edge. A page that a portal does not list can still open from a listed one (portal -OpensPage-> page -Contains-> component -Triggers-> action -ActionNavigates-> target); report that separately from being listed. The graph keeps these edges when the menu or the component is hidden, and keeps the evidence beside them: visibility and visible_conditions on OpensPage, properties.visible (\"true\", \"false\" or \"condition\") and visibleCondition on the component and on every component that contains it. Whether a hidden one counts is for the reader to decide. In an embedded address ${...} marks an expression and anything else is literal text; a value passed by an action is an expression.",
    },
    InterpretationRule {
        id: "expressions-are-not-metrics",
        rule: "A dashboard or report expression is a fact about that page: what it computes, from which fields, under which filters. The graph does not say which expressions are business metrics or whether two expressions mean the same metric. For the full calculation, combine the expression's own Condition node, the ComponentFilter and HavingFilter conditions next to it, the SourceFilterExp conditions of its source, and the filter controls that reach it.",
    },
    InterpretationRule {
        id: "scripts-are-listed-not-read",
        rule: "Script nodes and their ExecutesScript / LinksScript edges say that a script exists and who points at it. Nothing in the scan says what a script reads, writes or changes: a script without further edges is not known to be harmless, and a page whose script action is bound may still have its components changed at run time.",
    },
];

const EXAMPLES: &[QueryExample] = &[
    QueryExample {
        title: "Which model fields do components read",
        gql: "MATCH (a:Node)-[r:Reads]->(b:Node) RETURN a.id, b.id, r.field_path",
    },
    QueryExample {
        title: "Which nodes carry a visibleCondition",
        gql: "MATCH (n:Node) WHERE n.meta CONTAINS 'visibleCondition' RETURN n.id",
    },
    QueryExample {
        title: "Which actions write which fields (filter FieldWrite by operation)",
        gql: "MATCH (a:Node)-[r:FieldWrite]->(f:Node) WHERE r.meta CONTAINS '\"operation\":\"ActionWrites\"' RETURN a.id, f.id",
    },
    QueryExample {
        title: "Which page does each link action open",
        gql: "MATCH (a:Node)-[r:ActionNavigates]->(p:Node) RETURN a.id, p.id",
    },
    QueryExample {
        title: "What does a button do: its actions, then what each one touches (replace the id; sort the rows by order in meta)",
        gql: "MATCH (c:Node)-[:Triggers]->(a:Node)-[r]->(t:Node) WHERE c.id = 'comp:app/order.spg|button1' RETURN a.name, a.meta, type(r), t.id, r.field_path",
    },
    QueryExample {
        title: "Which inputs must the user fill in, with their labels",
        gql: "MATCH (c:Node) WHERE c.node_type = 'Component' AND c.meta CONTAINS '\"notNull\":\"true\"' RETURN c.id, c.meta",
    },
    QueryExample {
        title: "Which actions are switched off",
        gql: "MATCH (c:Node)-[:Triggers]->(a:Node) WHERE a.meta CONTAINS '\"enabled\":\"false\"' RETURN c.id, a.id, a.meta",
    },
    QueryExample {
        title: "What is a column that a page uses called, and how is it defined (replace the id)",
        gql: "MATCH (u:Node)-[:FieldAlias]->(d:Node) WHERE u.id = 'field:app/order.spg|model1.order_no' RETURN d.id, d.name, d.meta",
    },
    QueryExample {
        title: "Which script function does each page action call",
        gql: "MATCH (a:Node)-[r:LinksScript|ExecutesScript]->(s:Node) WHERE a.node_type = 'Action' RETURN a.id, s.path, r.field_path",
    },
    QueryExample {
        title: "Which tables does each dataflow read from",
        gql: "MATCH (m:Node)-[r:DataflowInput]->(t:Node) RETURN m.id, t.id, r.field_path",
    },
    QueryExample {
        title: "Which files define a table, by name (replace the name)",
        gql: "MATCH (m:Node) WHERE m.node_type = 'Model' AND m.name = 'orders' RETURN m.id, m.path",
    },
    QueryExample {
        title: "Which files keep their data in the same database table",
        gql: "MATCH (m:Node)-[:OutputsTo]->(d:Node) RETURN d.id, m.id",
    },
    QueryExample {
        title: "Which dashboards and reports use a table (replace the name)",
        gql: "MATCH (u:Node)-[r:UiToTable]->(m:Node) WHERE m.name = 'orders' RETURN u.id, m.path, r.field_path",
    },
    QueryExample {
        title: "Which expressions use a field, and where (replace the id)",
        gql: "MATCH (c:Node)-[:DependsOn]->(f:Node) WHERE c.node_type = 'Condition' AND f.id = 'field:data/tables/sales/orders.tbl|amount' RETURN c.id, c.meta",
    },
    QueryExample {
        title: "Which pages do portals list, and on which device",
        gql: "MATCH (p:Node)-[r:OpensPage]->(t:Node) RETURN p.id, t.id, r.meta",
    },
    QueryExample {
        title: "Which reports or pages does a dashboard embed, through which component (for the reverse, filter on t.path instead)",
        gql: "MATCH (d:Node)-[:Contains]->{1,30}(c:Node)-[:EmbedsPage]->(t:Node) WHERE d.node_type IN ['Ui', 'Page'] AND d.path = 'ana/sales.dash' RETURN DISTINCT d.path, c.id, c.meta, t.path",
    },
    QueryExample {
        title: "Which pages open from a dashboard by an action (for the reverse, filter on t.path instead)",
        gql: "MATCH (d:Node)-[:Contains]->{1,30}(c:Node)-[:Triggers]->(a:Node)-[n:ActionNavigates]->(t:Node) WHERE d.node_type IN ['Ui', 'Page'] AND d.path = 'ana/sales.dash' RETURN DISTINCT d.path, c.id, c.meta, a.id, a.meta, t.path, n.meta",
    },
    QueryExample {
        title: "Which parameters does an action or an embedding component pass, and with which values",
        gql: "MATCH (s:Node)-[r:PassesParam]->(f:Node) WHERE s.id = 'comp:ana/sales.dash|iframe1' RETURN f.path, f.name, r.field_path",
    },
    QueryExample {
        title: "Is a component, or anything around it, hidden or shown on a condition",
        gql: "MATCH (h:Node)-[:Contains]->{0,30}(c:Node) WHERE c.id = 'comp:ana/sales.dash|iframe1' AND h.meta CONTAINS '\"visible\":' RETURN DISTINCT h.id, h.meta",
    },
    QueryExample {
        title: "Which pages open with one click from a page that a portal lists, with the visibility of the menu (o.meta) and the component (c.meta)",
        gql: "MATCH (p:Node)-[o:OpensPage]->(d:Node)-[:Contains]->{1,30}(c:Node)-[:Triggers]->(a:Node)-[:ActionNavigates]->(t:Node) RETURN DISTINCT p.path, o.meta, d.path, c.id, c.meta, a.id, t.path",
    },
    QueryExample {
        title: "Which filters are configured on models",
        gql: "MATCH (c:Node) WHERE c.node_type = 'Condition' AND c.id CONTAINS '#filter#' RETURN c.id, c.meta",
    },
];

const DIALECT_NOTES: &[&str] = &[
    "Several edge types are written [:Reads|Triggers] (no colon before the second name).",
    "Use the CONTAINS / STARTS WITH operators or =~ (the regex must match the whole value); there is no CONTAINS() function.",
    "Pattern predicates such as NOT (n)--() are not supported; write NOT EXISTS { MATCH (n)--() }.",
    "A path of several steps needs an upper bound: -[:DataflowInput*1..5]->. Without one the query is rejected.",
    "Write a path from the node you know: MATCH (m:Node)<-[:Reads*1..3]-(u:Node) WHERE m.id = '...'. The same path written towards that node gives the same rows; a simple query is turned around for you, one with OPTIONAL MATCH, WITH, collect() or a path variable is not and can take seconds.",
    "meta is JSON text, not a map: return it to read it, filter it with CONTAINS; n.meta.exp is a syntax error.",
    "Match project nodes as (n:Node). The graph also holds IndexState records; match those as (s:IndexState) with s.key and s.value (JSON text), see the index records in the schema.",
];

const LABELS: GraphLabels = GraphLabels {
    project_node: "Node",
    node_properties: &["id", "node_type", "path", "name", "meta", "origin_file"],
    edge_properties: &["field_path", "meta", "origin_file"],
    internal_label: "IndexState",
    internal_properties: &["key", "value"],
    internal_records: &[
        IndexStateRecord {
            key_form: "file_state:<file path>",
            meaning: "One per scanned file, including a page with no canvas. Its presence is the evidence that the file was scanned; a Page node without it was left by an older scanner version, which created Page nodes for link or embed targets whose files do not exist.",
            value_shape: "JSON: file_path, file_hash, mtime, size, node_ids (the node ids the file produced).",
        },
        IndexStateRecord {
            key_form: "scanner_entry:<file path>",
            meaning: "Scan diagnostics of one file: what the scanner could not use. This is where an unresolved link or embed target, a duplicate component id or a parse failure is recorded.",
            value_shape: "JSON: counts unrecognized_container_key, duplicate_component_id, parse_failed, unresolved_reference, and occurrences, an array with one item per problem: code (SCANNER_UNRESOLVED_REFERENCE, ...), location {source_file, node_id, json_path}, detail (the reason).",
        },
        IndexStateRecord {
            key_form: "origin_file:<file path>",
            meaning: "Source contribution ledger of one file, on an ownership-bound graph (.grafeo opened with a project binding). It completes what the origin_file property of nodes and edges already says: which nodes the file only mentions, because another file owns them. The file's own nodes and edges are not repeated here; read them from the graph. Its presence is what makes a source revocation possible without touching other files' facts; a graph without these records has no provable provenance, so an empty one plus ownership markers is the normal state of a fresh ownership database.",
            value_shape: "JSON: origin_file (equal to the key suffix), revision, graph_nodes and graph_edges (how many nodes and edges carry this origin_file), references (ids of this file's nodes that no file defines), shared (array of {origin_file, kind: Definition|Reference, node}: this file's version of nodes the graph holds from another file, or holds as a placeholder). In a graph from an older version, or for a file whose ledger does not match the graph: origin_file, revision, entities, edges in full.",
        },
        IndexStateRecord {
            key_form: "ownership_schema_version",
            meaning: "Single record: the ownership schema marker of an ownership-bound graph. Present means this database claims to carry source ledgers. A graph with figures but neither this nor the other ownership markers is rejected as having no source ledger; an ownership database opened without the markers is rejected too. These markers are written last, after the ledgers, because there are no transactions here.",
            value_shape: "Plain text holding an integer (currently 2), not JSON.",
        },
        IndexStateRecord {
            key_form: "ownership_ledger_version",
            meaning: "Single record: the payload version of the source ledgers above. Version 1 holds every ledger in full; version 2 leaves out what the graph already says. A missing or newer version was written by another version of the code, so the ledgers cannot be read.",
            value_shape: "Plain text holding an integer (currently 2; 1 is still readable), not JSON.",
        },
        IndexStateRecord {
            key_form: "project_binding_schema_version",
            meaning: "Single record: the version of the project binding record below. It says the binding itself can be interpreted.",
            value_shape: "Plain text holding an integer (currently 1), not JSON.",
        },
        IndexStateRecord {
            key_form: "project_binding",
            meaning: "Single record: which project this graph belongs to. Opening an ownership database with a different binding is rejected rather than silently reading another project's facts.",
            value_shape: "Plain text: the project binding string, not JSON.",
        },
    ],
};

const SCHEMA: GraphSchema = GraphSchema {
    contract_version: GRAPH_SCHEMA_CONTRACT_VERSION,
    labels: LABELS,
    node_types: NODE_TYPES,
    edge_types: EDGE_TYPES,
    interpretation_rules: INTERPRETATION_RULES,
    examples: EXAMPLES,
    dialect_notes: DIALECT_NOTES,
};

/// 返回完整契约。
pub fn schema() -> &'static GraphSchema {
    &SCHEMA
}

impl GraphSchema {
    /// 按节点类型取契约行。
    pub fn node_row(&self, node_type: &NodeType) -> Option<&'static NodeTypeSchema> {
        self.node_types
            .iter()
            .find(|row| &row.node_type == node_type)
    }

    /// 按边类型取契约行。
    pub fn edge_row(&self, edge_type: &EdgeType) -> Option<&'static EdgeTypeSchema> {
        self.edge_types
            .iter()
            .find(|row| &row.edge_type == edge_type)
    }
}

impl MetaValueType {
    /// 契约里的类型名（与 JSON 输出同写法）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::String => "string",
            Self::Bool => "bool",
            Self::Number => "number",
            Self::Array => "array",
            Self::Object => "object",
            Self::Any => "any",
        }
    }

    /// 一个 JSON 值是否符合该类型（`null` 由 `nullable` 单独决定，不在这里判）。
    pub fn accepts(self, value: &Value) -> bool {
        match self {
            Self::String => value.is_string(),
            Self::Bool => value.is_boolean(),
            Self::Number => value.is_number(),
            Self::Array => value.is_array(),
            Self::Object => value.is_object(),
            Self::Any => true,
        }
    }
}

/// 边 / 节点类型在图里的名字（即枚举变体名）。
pub fn variant_name(value: &impl std::fmt::Debug) -> String {
    format!("{value:?}")
}

// ---------------------------------------------------------------- 写入校验的判定规则

/// 一组 `meta` 键值相对契约键表的违规：未声明的键（开放 meta 除外）、值类型不符、
/// 不允许 null 的键为 null。`owner` 是违规信息里指代该元素的文字。
pub fn meta_violations(
    owner: &str,
    declared: &[MetaKeySchema],
    open: bool,
    actual: &Map<String, Value>,
) -> Vec<String> {
    meta_violations_with(&|| owner.to_string(), declared, open, actual)
}

/// 同 [`meta_violations`]，但 `owner` 只在真的有违规时才拼出来：写入校验每次扫描都会
/// 对几十万个元素调用，合规的常见情形不该为一条没人读的文字分配内存。
fn meta_violations_with(
    owner: &dyn Fn() -> String,
    declared: &[MetaKeySchema],
    open: bool,
    actual: &Map<String, Value>,
) -> Vec<String> {
    let mut violations = Vec::new();
    for (name, value) in actual {
        let Some(key) = declared.iter().find(|candidate| candidate.name == name) else {
            if !open {
                violations.push(format!("{} 的 meta 键未声明：{name}", owner()));
            }
            continue;
        };
        if value.is_null() {
            if !key.nullable {
                violations.push(format!("{} 的 meta 键 {name} 为 null，契约不允许", owner()));
            }
        } else if !key.value_type.accepts(value) {
            violations.push(format!(
                "{} 的 meta 键 {name} 类型不符：契约 {}，实际 {value}",
                owner(),
                key.value_type.as_str()
            ));
        }
    }
    violations
}

/// `meta` 整体相对契约键表的违规：不是 JSON 对象、键与值类型不符、缺必需键。
///
/// `skip_required` 为真时不核必需键（写入方没带 meta 而节点已存在，存储会沿用既有 meta）。
fn meta_shape_violations(
    owner: &dyn Fn() -> String,
    declared: &[MetaKeySchema],
    open: bool,
    meta: Option<&Value>,
    skip_required: bool,
) -> Vec<String> {
    static EMPTY: std::sync::OnceLock<Map<String, Value>> = std::sync::OnceLock::new();
    let (object, mut violations) = match meta {
        // JSON null 与「没有 meta」同义（Grafeo 把缺省 meta 存成 null）
        None | Some(Value::Null) => (EMPTY.get_or_init(Map::new), Vec::new()),
        Some(Value::Object(object)) => (object, Vec::new()),
        // 不是对象的 meta 没有键可言：先报形态，再按「空对象」核必需键
        Some(other) => (
            EMPTY.get_or_init(Map::new),
            vec![format!("{} 的 meta 不是 JSON 对象：{other}", owner())],
        ),
    };
    violations.extend(meta_violations_with(owner, declared, open, object));
    if !skip_required {
        for key in declared.iter().filter(|key| key.required) {
            if !object.contains_key(key.name) {
                violations.push(format!("{} 缺少必需 meta 键：{}", owner(), key.name));
            }
        }
    }
    violations
}

/// 一个节点相对契约表的违规（空表示合规）：类型未登记、id 前缀不在契约内、`meta` 键与
/// 值类型不符、缺必需 `meta` 键。
///
/// `inherits_meta`：写入方没带 `meta`、而该节点已在图里时，存储沿用既有 `meta`
/// （`graph_store::merge_upsert_meta` 规则 1），这种写入不核必需键；其余情形一律核。
pub fn node_violations(schema: &GraphSchema, node: &Node, inherits_meta: bool) -> Vec<String> {
    let Some(row) = schema.node_row(&node.node_type) else {
        return vec![format!(
            "节点类型未登记：{}（{}）",
            variant_name(&node.node_type),
            node.id
        )];
    };
    let owner = || format!("{} 节点 {}", variant_name(&node.node_type), node.id);
    let mut violations = Vec::new();
    let prefix = node.id.split(':').next().unwrap_or_default();
    if !row.id_prefixes.contains(&prefix) {
        violations.push(format!(
            "{} 节点的 id 前缀不在契约内：{}",
            variant_name(&node.node_type),
            node.id
        ));
    } else if let Some(problem) = crate::graph_identity::id_shape_problem(&node.id) {
        // 前缀对了再核文法：缺 id 的组件会拼出 `comp:page.spg|`，前缀合法但违反 id_formats
        violations.push(format!(
            "{} 节点的 id 不符合契约文法（{problem}）：{}",
            variant_name(&node.node_type),
            node.id
        ));
    }
    violations.extend(meta_shape_violations(
        &owner,
        row.meta_keys,
        row.meta_open,
        node.meta.as_ref(),
        inherits_meta && node.meta.is_none(),
    ));
    violations
}

/// 一条边相对契约表的违规（空表示合规）：边类型未登记、契约声明不会产生的边、端点类型
/// 组合不在契约内、`field_path` 与约定不符、`meta` 键与值类型不符、缺必需 `meta` 键。
///
/// `from_type` / `to_type` 是两端节点的类型；某一端解析不到（`None`）时跳过端点组合核对
/// ——写入路径上端点不存在的边本来就会被存储丢弃，没有东西落盘；整图核对时两端必然都在。
pub fn edge_violations(
    schema: &GraphSchema,
    edge: &Edge,
    from_type: Option<&NodeType>,
    to_type: Option<&NodeType>,
) -> Vec<String> {
    let Some(row) = schema.edge_row(&edge.edge_type) else {
        return vec![format!(
            "边类型未登记：{}（{} -> {}）",
            variant_name(&edge.edge_type),
            edge.from,
            edge.to
        )];
    };
    let owner = || {
        format!(
            "{}（{} -> {}）",
            variant_name(&edge.edge_type),
            edge.from,
            edge.to
        )
    };
    if !row.emitted {
        return vec![format!("契约声明不会产生的边出现了：{}", owner())];
    }
    let mut violations = Vec::new();
    if let (Some(from), Some(to)) = (from_type, to_type)
        && !row
            .endpoints
            .iter()
            .any(|pair| &pair.from == from && &pair.to == to)
    {
        violations.push(format!(
            "{} 的端点组合不在契约内：{} -> {}",
            owner(),
            variant_name(from),
            variant_name(to)
        ));
    }
    match (row.field_path, edge.field_path.is_some()) {
        (FieldPathUse::Never, true) => violations.push(format!("{} 不该有 field_path", owner())),
        (FieldPathUse::Always, false) => violations.push(format!("{} 缺少 field_path", owner())),
        // Sometimes：取决于端点组合，行内说明；不逐边判
        _ => {}
    }
    violations.extend(meta_shape_violations(
        &owner,
        row.meta_keys,
        false,
        edge.meta.as_ref(),
        false,
    ));
    violations
}

/// `--graph-schema` 的 JSON 输出：契约表本身的序列化，没有手写副本。
pub fn to_json() -> Value {
    serde_json::to_value(SCHEMA).unwrap_or_else(|error| {
        // 契约全是静态数据，序列化不会失败；万一失败要让输出自己说明，而不是静默给空对象
        json!({ "error": format!("failed to serialize the graph schema: {error}") })
    })
}

fn push_meta_keys(out: &mut String, keys: &[MetaKeySchema], indent: &str) {
    for meta_key in keys {
        let marker = if meta_key.required {
            ", always present"
        } else {
            ""
        };
        let null_marker = if meta_key.nullable { " or null" } else { "" };
        let _ = writeln!(
            out,
            "{indent}- `{}` ({}{null_marker}{marker}): {}",
            meta_key.name,
            meta_key.value_type.as_str(),
            meta_key.description
        );
    }
}

/// `--graph-schema --human` 与 `docs/reference/graph-schema.md` 共用的 Markdown。
pub fn to_markdown() -> String {
    let labels = &SCHEMA.labels;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "# Graph schema (contract version {})",
        SCHEMA.contract_version
    );
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "Generated from `src/graph_schema.rs` by `metadata-checker --graph-schema --human`. Do not edit by hand."
    );
    let _ = writeln!(out);
    let _ = writeln!(out, "## Elements");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "- Project nodes have label `{}` with properties {}.",
        labels.project_node,
        quoted_list(labels.node_properties)
    );
    let _ = writeln!(
        out,
        "- Edges are typed by edge-type name and carry {}.",
        quoted_list(labels.edge_properties)
    );
    let _ = writeln!(
        out,
        "- The graph also holds `{}` records (not project nodes) with properties {}; match them as `(s:{})`, never as `(n:{})`.",
        labels.internal_label,
        quoted_list(labels.internal_properties),
        labels.internal_label,
        labels.project_node
    );
    for record in labels.internal_records {
        let _ = writeln!(
            out,
            "  - `{}`: {} Value: {}",
            record.key_form, record.meaning, record.value_shape
        );
    }
    let _ = writeln!(out, "- `meta` is JSON text, not a map.");
    let _ = writeln!(out);
    let _ = writeln!(out, "## Node types");
    for row in SCHEMA.node_types {
        let _ = writeln!(out);
        let _ = writeln!(out, "### {}", variant_name(&row.node_type));
        let _ = writeln!(out);
        let _ = writeln!(out, "{}", row.summary);
        let _ = writeln!(out);
        let _ = writeln!(out, "- id: {}", row.id_formats.join(" | "));
        let _ = writeln!(out, "- path: {}", row.path_meaning);
        if row.meta_keys.is_empty() {
            let _ = writeln!(out, "- meta: none");
        } else {
            let open = if row.meta_open {
                " (open: other keys can occur)"
            } else {
                ""
            };
            let _ = writeln!(out, "- meta keys{open}:");
            push_meta_keys(&mut out, row.meta_keys, "  ");
        }
        let _ = writeln!(out, "- notes: {}", row.notes);
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "## Edge types");
    for row in SCHEMA.edge_types {
        let _ = writeln!(out);
        let _ = writeln!(out, "### {}", variant_name(&row.edge_type));
        let _ = writeln!(out);
        let _ = writeln!(out, "{}", row.summary);
        let _ = writeln!(out);
        if !row.emitted {
            let _ = writeln!(out, "- emitted by the scanner: no");
            continue;
        }
        let endpoints: Vec<String> = row
            .endpoints
            .iter()
            .map(|p| format!("{} -> {}", variant_name(&p.from), variant_name(&p.to)))
            .collect();
        let _ = writeln!(out, "- endpoints: {}", endpoints.join("; "));
        let _ = writeln!(
            out,
            "- field_path: {} ({})",
            match row.field_path {
                FieldPathUse::Never => "never set",
                FieldPathUse::Always => "always set",
                FieldPathUse::Sometimes => "set on some edges",
            },
            row.field_path_meaning
        );
        if row.meta_keys.is_empty() {
            let _ = writeln!(out, "- meta: none");
        } else {
            let _ = writeln!(out, "- meta keys:");
            push_meta_keys(&mut out, row.meta_keys, "  ");
        }
        let _ = writeln!(out, "- produced by:");
        for source in row.producers {
            let _ = writeln!(out, "  - `{}`: {}", source.path, source.rule);
        }
        let _ = writeln!(out, "- when absent: {}", row.absent_when);
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "## Interpretation rules");
    let _ = writeln!(out);
    for rule in SCHEMA.interpretation_rules {
        let _ = writeln!(out, "- **{}**: {}", rule.id, rule.rule);
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "## Example queries");
    let _ = writeln!(out);
    for example in SCHEMA.examples {
        let _ = writeln!(out, "- {}:", example.title);
        let _ = writeln!(out, "  `{}`", example.gql);
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "## GQL dialect notes");
    let _ = writeln!(out);
    for note in SCHEMA.dialect_notes {
        let _ = writeln!(out, "- {note}");
    }
    out
}

/// `` `a`, `b`, `c` `` 形式的列表。
fn quoted_list(items: &[&str]) -> String {
    items
        .iter()
        .map(|item| format!("`{item}`"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// `--gql` 的 long help：紧凑版，完整内容走 `--graph-schema`。
pub fn gql_long_help() -> String {
    let labels = &SCHEMA.labels;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "Run a read-only GQL query on a .grafeo graph (--graph-db-path)."
    );
    let _ = writeln!(out);
    let _ = writeln!(out, "Schema (full version: --graph-schema):");
    let _ = writeln!(
        out,
        "  - Every project node has label {} with properties {}.",
        labels.project_node,
        labels.node_properties.join(", ")
    );
    let node_types: Vec<String> = SCHEMA
        .node_types
        .iter()
        .map(|r| variant_name(&r.node_type))
        .collect();
    let _ = writeln!(out, "    node_type is one of {}.", node_types.join(", "));
    let _ = writeln!(out, "  - id formats:");
    for row in SCHEMA.node_types {
        for format in row.id_formats {
            let _ = writeln!(out, "      {format}");
        }
    }
    let _ = writeln!(
        out,
        "  - Edges are typed by edge-type name and carry {}. List the types with:",
        labels.edge_properties.join(", ")
    );
    let _ = writeln!(out, "      MATCH ()-[r]->() RETURN DISTINCT type(r)");
    let _ = writeln!(out, "  - Edge types the scanner writes:");
    for row in SCHEMA.edge_types.iter().filter(|row| row.emitted) {
        let endpoints: Vec<String> = row
            .endpoints
            .iter()
            .map(|p| format!("{}>{}", variant_name(&p.from), variant_name(&p.to)))
            .collect();
        let _ = writeln!(
            out,
            "      {}  ({})",
            variant_name(&row.edge_type),
            endpoints.join(", ")
        );
    }
    let _ = writeln!(
        out,
        "  - {} records (match as (s:{}), properties {}):",
        labels.internal_label,
        labels.internal_label,
        labels.internal_properties.join(", ")
    );
    for record in labels.internal_records {
        let _ = writeln!(
            out,
            "      {}: {} Value: {}",
            record.key_form, record.meaning, record.value_shape
        );
    }
    let _ = writeln!(out, "  - meta keys by node_type:");
    for row in SCHEMA
        .node_types
        .iter()
        .filter(|row| !row.meta_keys.is_empty())
    {
        let names: Vec<&str> = row.meta_keys.iter().map(|k| k.name).collect();
        let _ = writeln!(
            out,
            "      {}: {}",
            variant_name(&row.node_type),
            names.join(", ")
        );
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "Examples:");
    for example in SCHEMA.examples {
        let _ = writeln!(out, "  {}", example.gql);
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "Dialect notes:");
    for note in SCHEMA.dialect_notes {
        let _ = writeln!(out, "  - {note}");
    }
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "Read the interpretation rules (--graph-schema) before drawing conclusions from the results."
    );
    let _ = write!(
        out,
        "Only MATCH/OPTIONAL/UNWIND/FOR/RETURN statements are accepted; writes, DDL and LOAD are rejected."
    );
    out
}
