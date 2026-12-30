//! M59-1（A1/A2）：页面局部节点 id 文法与统一路径归一化。
//!
//! # 身份文法（A1）
//!
//! - 页面局部节点：`<kind>:<PAGE>|<local>`，`<PAGE>` 是归一化后的源文件相对路径，
//!   `<local>` 是页面局部 id（如 `model1`、`model1.fieldName`、`sourceId`）。
//!   **竖线即判据**：kind 前缀后带 `|` 的是页面局部节点，不带的是全局节点。
//! - 表文件与列：`model:<表文件路径>` / `field:<表文件路径>|<数据库列名>`。路径以 `.tbl`
//!   结尾，与页面路径不会混淆。数据库里的表是另一个对象：`model:db:<数据源>/<表名>`。
//! - 没有绑定项目的旧图：`model:<文件名>` / `field:<文件名>.<显示名>`，不归属单一页面。
//! - 页面局部模型通过 DataflowInput/DataflowOutput/FieldAlias 边与表关联。
//! - 页面局部模型：页面 sources 里的 dataflow / dwtable / filter 作用域模型，
//!   归属所在页面；同一局部名在两个页面是两个节点，互不塌陷。
//! - `cond` / `comp` / `action` / `param` 的既有文法已带页面段，与本模块同一解析。
//!
//! # 旧 target 显式解析（A1）
//!
//! 裸 `model:<local>` 不再默认绑定全局节点：唯一命中直达；多页同名（含旧全局
//! 节点与新局部节点混存的过渡期图）交回全部候选，由调用方生成歧义诊断，
//! 不得静默挑选——与 m58_3 裸 target「逐个候选作答」契约同口径。
//!
//! # 共享目标归属（A3，M59-2 落地）
//!
//! 页面局部节点归属其页面文件；全局物理节点不归属单一页，删除页面不得牵连
//! 其它页仍在引用的物理节点。origin_file 与删除按 origin 牵连在 M59-2 实现。
//!
//! # 路径归一化（A2）
//!
//! `<PAGE>` 与引用解析都先过 [`normalize_project_path`]：分隔符统一 `/`、
//! 消解 `.` 与 `..`、越界报错。M59-2 起扫描写入已按 schema 开关接入本模块：
//! 仅来源账本路径（`PageIdentityMode::OwnershipPageLocal`）写入页面局部 id，
//! 旧 schema（`LegacyGlobal`）保持全局编码，不混写。查询侧旧 target 解析
//! [`resolve_node_target`] 自 M59-2 起由 `query::resolve_legacy_model_target`
//! 接入生产查询链路（`src/query/model.rs` 的 query_model/explain 入口）。

use crate::graph::NodeType;
use crate::graph_store::{GraphReadStore, GraphStoreResult};
use std::fmt;

/// 图节点 id 的 kind 段。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeIdKind {
    Model,
    Field,
    Cond,
    Comp,
    Action,
    Param,
    Page,
    /// 数据流里的一个加工步骤。
    Step,
}

impl NodeIdKind {
    pub fn as_str(self) -> &'static str {
        match self {
            NodeIdKind::Model => "model",
            NodeIdKind::Field => "field",
            NodeIdKind::Cond => "cond",
            NodeIdKind::Comp => "comp",
            NodeIdKind::Action => "action",
            NodeIdKind::Param => "param",
            NodeIdKind::Page => "page",
            NodeIdKind::Step => "step",
        }
    }

    pub fn from_str(kind: &str) -> Option<Self> {
        match kind {
            "model" => Some(NodeIdKind::Model),
            "field" => Some(NodeIdKind::Field),
            "cond" => Some(NodeIdKind::Cond),
            "comp" => Some(NodeIdKind::Comp),
            "action" => Some(NodeIdKind::Action),
            "param" => Some(NodeIdKind::Param),
            "page" => Some(NodeIdKind::Page),
            "step" => Some(NodeIdKind::Step),
            _ => None,
        }
    }
}

/// 身份构造/归一化的稳定错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdentityError {
    /// `..` 越出项目根：引用解析不得静默截断，必须报给调用方。
    EscapeBeyondRoot { path: String },
    /// kind / 页面段 / 局部名为空，无法构成合法 id。
    EmptySegment { id: String },
    /// 保留分隔符不能出现在身份段中。
    ReservedSeparator { value: String },
    /// 项目内路径不得携带根或 Windows 盘符。
    AbsolutePath { path: String },
    /// 此类节点必须携带页面作用域。
    ScopeRequired { kind: NodeIdKind },
}

impl fmt::Display for IdentityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            IdentityError::ScopeRequired { kind } => {
                write!(f, "node kind {} requires page scope", kind.as_str())
            }
            IdentityError::EscapeBeyondRoot { path } => {
                write!(f, "path escapes the project root: {}", path)
            }
            IdentityError::AbsolutePath { path } => {
                write!(
                    f,
                    "expected project-relative path, got absolute or drive path: {}",
                    path
                )
            }
            IdentityError::ReservedSeparator { value } => {
                write!(f, "identity segment contains reserved separator: {}", value)
            }
            IdentityError::EmptySegment { id } => {
                write!(f, "node id has an empty kind/page/local segment: {}", id)
            }
        }
    }
}

impl std::error::Error for IdentityError {}

/// A2：项目内相对路径归一化（扫描与引用解析共用的唯一实现）。
///
/// 输入必须是**根锚定**的项目内相对路径（扫描产出的页面路径天然满足；
/// 引用侧由调用方先与所在文件目录拼接，见 [`resolve_relative_reference`]）。
/// `\` 统一为 `/`；`.` 段与中间/末尾空段直接消解；绝对路径和盘符路径拒绝；
/// `..` 在根锚定语义下越出根时返回 [`IdentityError::EscapeBeyondRoot`]——
/// 这是「引用逃出项目范围」的稳定诊断；调用方不得用未锚定的输入绕过它。
/// 中文段原样保留。
pub fn normalize_project_path(path: &str) -> Result<String, IdentityError> {
    reject_absolute_path(path)?;
    let unified = path.replace('\\', "/");
    let mut segments: Vec<&str> = Vec::new();
    for segment in unified.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                segments
                    .pop()
                    .ok_or_else(|| IdentityError::EscapeBeyondRoot {
                        path: path.to_string(),
                    })?;
            }
            other => segments.push(other),
        }
    }
    Ok(segments.join("/"))
}

/// A2：从 `current_file` 所在目录解析相对引用，结果与扫描产出的页面路径同口径。
///
/// 引用本身是项目内相对路径（`$TAPP:` / `$DATA:` 前缀的展开由调用方先行处理）。
pub fn resolve_relative_reference(
    current_file: &str,
    reference: &str,
) -> Result<String, IdentityError> {
    reject_absolute_path(reference)?;
    let normalized_current = normalize_project_path(current_file)?;
    let current_dir = match normalized_current.rsplit_once('/') {
        Some((dir, _)) => dir,
        None => "",
    };
    if current_dir.is_empty() {
        normalize_project_path(reference)
    } else {
        normalize_project_path(&format!("{}/{}", current_dir, reference))
    }
}

/// 拼接前拒绝根路径和盘符路径，避免拼接掩盖绝对引用。
fn reject_absolute_path(path: &str) -> Result<(), IdentityError> {
    if path.starts_with(['/', '\\']) || path.as_bytes().get(1) == Some(&b':') {
        return Err(IdentityError::AbsolutePath {
            path: path.to_string(),
        });
    }
    Ok(())
}

/// 校验身份段不含保留分隔符。
///
/// 供写入边界复用：扫描侧在 upsert 前调用，避免「先按局部形态拼好、再被全局
/// 转换吃掉页面段」这类身份二次转换。
pub fn reject_reserved_separator(segment: &str, id: &str) -> Result<(), IdentityError> {
    // 第一个竖线是作用域分隔符；其后不允许再出现竖线，两侧段也都不得为空。
    let parts: Vec<&str> = segment.split('|').collect();
    if parts.iter().any(|part| part.is_empty()) {
        return Err(IdentityError::EmptySegment { id: id.to_string() });
    }
    if parts.len() > 2 {
        return Err(IdentityError::ReservedSeparator {
            value: id.to_string(),
        });
    }
    Ok(())
}

/// 构造全局身份；物理模型不能借保留分隔符伪装为局部身份。
pub fn global_node_id(kind: NodeIdKind, local: &str) -> Result<String, IdentityError> {
    if !matches!(kind, NodeIdKind::Model | NodeIdKind::Field) {
        return Err(IdentityError::ScopeRequired { kind });
    }
    if local.is_empty() {
        return Err(IdentityError::EmptySegment {
            id: kind.as_str().to_string(),
        });
    }
    if local.contains('|') {
        return Err(IdentityError::ReservedSeparator {
            value: local.to_string(),
        });
    }
    Ok(format!("{}:{}", kind.as_str(), local))
}

/// 数据库里一张表的节点 id：`model:db:<数据源>/<库内 schema>.<表名>`，没有写明的部分略去。
///
/// 它与登记这张表的 `.tbl` 文件是两个对象，`db:` 使两者的 id 不会相同。
pub fn database_table_id(
    datasource: &str,
    schema: &str,
    table: &str,
) -> Result<String, IdentityError> {
    let mut local = "db:".to_string();
    for (part, separator) in [(datasource, '/'), (schema, '.')] {
        if !part.is_empty() {
            local.push_str(part);
            local.push(separator);
        }
    }
    if table.is_empty() {
        return Err(IdentityError::EmptySegment {
            id: format!("model:{local}"),
        });
    }
    local.push_str(table);
    global_node_id(NodeIdKind::Model, &local)
}

/// 模型 id（`model:` 之后的部分）是不是表文件的路径。旧图的表是文件名，不带扩展名。
fn is_table_file(local: &str) -> bool {
    local.ends_with(".tbl") && !local.contains('|')
}

/// 表文件的列：`<表文件路径>|<列>`（`field:` 之后的部分）拆成两段。
fn table_file_of(local: &str) -> Option<(&str, &str)> {
    let (path, column) = local.split_once('|')?;
    is_table_file(path).then_some((path, column))
}

/// 物理表列由表路径和列标识共同确定。局部模型和普通业务字段名不能充当物理表证据。
pub(crate) fn is_table_field_id(id: &str) -> bool {
    id.strip_prefix("field:").and_then(table_file_of).is_some()
}

/// 只转义页面字段 id 里的来源段。路径和列允许原有点号，不参与转义。
/// 先转义字面百分号，保证 `m.a`、`m%2Ea` 与 `m` 的 `a.id` 列不会相互覆盖。
pub(crate) fn page_field_local(source: &str, column: &str) -> String {
    if source.contains(['.', '%']) {
        let escaped = source.replace('%', "%25").replace('.', "%2E");
        format!("{escaped}.{column}")
    } else {
        format!("{source}.{column}")
    }
}

/// 与 [`page_field_local`] 相反。禁止在页面路径、普通模型节点或物理字段上反转义。
fn field_source(encoded: &str) -> String {
    encoded.replace("%2E", ".").replace("%25", "%")
}

/// 模型 `model_id` 的列 `column` 的节点 id：表文件的列用 `|` 隔开，其余用 `.`。
pub fn field_node_id(model_id: &str, column: &str) -> String {
    let local = model_id.strip_prefix("model:").unwrap_or(model_id);
    if let Some((page, source)) = local.split_once('|') {
        return format!("field:{page}|{}", page_field_local(source, column));
    }
    let separator = if is_table_file(local) { '|' } else { '.' };
    format!("field:{local}{separator}{column}")
}

/// 解释整张模型时，按扫描器实际分配的列标识查找，避免重复物理名覆盖首列。
pub(crate) fn defined_fields(model: &crate::graph::Node) -> Vec<(String, &serde_json::Value)> {
    use crate::ui_sources::TableIdentity;
    let Some(meta) = model.meta.as_ref() else {
        return Vec::new();
    };
    let local = model.id.strip_prefix("model:").unwrap_or(&model.id);
    let identity = if is_table_file(local) || local.contains('|') {
        TableIdentity::File
    } else {
        TableIdentity::Name
    };
    crate::ui_sources::columns(meta, identity)
        .into_iter()
        .map(|(column, dim)| (field_node_id(&model.id, &column), dim))
        .collect()
}

/// 模型 `model_id` 中由 `definition`（`dimensions` 的一项）定义的列的节点 id。
///
/// 表文件和页面里的数据流以数据库列名标识列，旧图以显示名标识。
pub fn defined_field_id(model_id: &str, definition: &serde_json::Value) -> Option<String> {
    let text = |key: &str| {
        let text = definition.get(key).and_then(serde_json::Value::as_str);
        text.filter(|text| !text.is_empty())
    };
    let local = model_id.strip_prefix("model:").unwrap_or(model_id);
    let by_file = is_table_file(local) || local.contains('|');
    let column = match text("dbfield") {
        Some(dbfield) if by_file => dbfield,
        _ => text("name")?,
    };
    Some(field_node_id(model_id, column))
}

/// 列所属的模型 id 与列；[`field_node_id`] 的逆运算。
pub fn split_field_id(field_id: &str) -> Option<(String, &str)> {
    let local = field_id.strip_prefix("field:")?;
    if let Some((table, column)) = table_file_of(local) {
        return Some((format!("model:{table}"), column));
    }
    if let Some((page, field)) = local.split_once('|') {
        let (source, column) = field.split_once('.')?;
        let model = if source.contains('%') {
            format!("model:{page}|{}", field_source(source))
        } else {
            format!("model:{page}|{source}")
        };
        return Some((model, column));
    }
    let (model, column) = local.split_once('.')?;
    Some((format!("model:{model}"), column))
}

/// 人输入的字段短名按数据源原名匹配。边界不同而拼写相同的两个目标都要交给调用方。
fn matches_short_name(kind: NodeIdKind, local: &str, target: &str) -> bool {
    let short = short_name(local);
    if kind == NodeIdKind::Field
        && table_file_of(local).is_none()
        && local.contains('|')
        && let Some((source, column)) = short.split_once('.')
        && source.contains('%')
    {
        return format!("{}.{column}", field_source(source)) == target;
    }
    short == target
}

/// 人写目标时用的短名，`local` 是 id 里 kind 之后的部分：表文件取文件名，页面局部名去掉页面段，字段再接 `.列`。
pub fn short_name(local: &str) -> std::borrow::Cow<'_, str> {
    let (path, column) = match table_file_of(local) {
        Some((path, column)) => (path, Some(column)),
        None if is_table_file(local) => (local, None),
        None => return local.split_once('|').map_or(local, |(_, name)| name).into(),
    };
    let file = path.rsplit('/').next().unwrap_or(path);
    let stem = file.strip_suffix(".tbl").unwrap_or(file);
    match column {
        Some(column) => format!("{stem}.{column}").into(),
        None => stem.into(),
    }
}

/// 解析出的节点 id 三段。
///
/// **文法不变式**：kind 段、页面段、局部名都不得含 `|`——竖线是「页面局部 vs
/// 全局」的唯一判据，取 kind 前缀后第一个 `|` 切分；含 `|` 的全局名（物理表名、
/// 物理字段名可能来自允许竖线的文件系统，必须在写入边界验证）在文法之外，不受支持。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedNodeId {
    pub kind: NodeIdKind,
    /// 页面段；`None` 表示全局/物理节点（kind 前缀后不带 `|`）。
    pub page: Option<String>,
    /// 局部名。页面局部 field 的 local 形如 `model1.fieldName`（含字段后缀）。
    pub local: String,
}

/// A1：解析节点 id。竖线即判据：kind 前缀后第一个 `|` 之前是页面段。
///
/// 页面路径与局部名都不含 `|`（构造函数拒绝含竖线的页面路径和局部 id），因此取第一个 `|` 即可无歧义切分。
pub fn parse_node_id(id: &str) -> Option<ParsedNodeId> {
    let (kind_str, rest) = id.split_once(':')?;
    let kind = NodeIdKind::from_str(kind_str)?;
    match rest.split_once('|') {
        Some((page, local)) if !page.is_empty() && !local.is_empty() && !local.contains('|') => {
            Some(ParsedNodeId {
                kind,
                page: Some(page.to_string()),
                local: local.to_string(),
            })
        }
        None if !rest.is_empty() => Some(ParsedNodeId {
            kind,
            page: None,
            local: rest.to_string(),
        }),
        _ => None,
    }
}

/// 写入校验用的完整 id 文法检查：id 形如 `<kind>:<段>[|<段>…]`，返回 `None` 表示合规，
/// 否则返回问题的稳定描述（合规路径不分配）。
///
/// 与上面的构造 / 解析函数同一份约定（竖线分隔作用域、各段非空），再按 kind 补上各自要求的
/// 段数：`page` / `ui` / `user` / `system` 无竖线；`comp` / `cond` 恰好 `<页面>|<局部名>` 两段；
/// `action` 恰好 `<页面>|<组件>|<动作>` 三段；`model` / `field` / `param` 是全局名（一段）或页面
/// 局部名（两段）。`cond` 的局部名再按 `#` 切分，同样不得有空段。任何一段为空——例如
/// SPG 里缺 id 的组件或动作拼出的 `comp:page.spg|`——都不合规：空段会让多个缺 id 的元素塌成同一个节点。
pub fn id_shape_problem(id: &str) -> Option<&'static str> {
    let Some((kind, rest)) = id.split_once(':') else {
        return Some("缺少 kind 前缀");
    };
    if rest.split('|').any(str::is_empty) {
        return Some("含空段（kind 之后、`|` 两侧都不得为空）");
    }
    let pipes = rest.bytes().filter(|byte| *byte == b'|').count();
    match kind {
        "page" | "ui" | "user" | "system" | "script" if pipes != 0 => {
            Some("该类型的 id 不应含 `|`")
        }
        "step" if pipes != 1 => {
            Some("应为 `<表文件路径>|<步骤 id>` 或 `<页面>|<数据源 id>.<步骤 id>`")
        }
        "comp" if pipes != 1 => Some("应为 `<页面>|<组件 id>` 两段"),
        "action" if pipes != 2 => Some("应为 `<页面>|<组件 id>|<动作 id>` 三段"),
        "cond" if pipes != 1 => Some("应为 `<页面>|<条件局部名>` 两段"),
        "cond" => cond_local_problem(rest.split_once('|').map_or("", |(_, local)| local)),
        "model" | "field" | "param" if pipes > 1 => {
            Some("至多一个 `|`（全局名或 `<页面>|<局部名>`）")
        }
        // 局部名（`|` 之后的部分；没有 `|` 时就是 kind 之后的全部）还要有各自的内部结构，
        // 否则 `field:orders.`（`.tbl` 里 name 为空的维度）会让所有无名维度塌成同一个节点
        "field" if table_file_of(rest).is_some() => {
            let path = table_file_of(rest).map_or(rest, |(path, _)| path);
            normalized_path_problem(path)
        }
        "model" if is_table_file(rest) => normalized_path_problem(rest),
        "field" => {
            let local = rest.split_once('|').map_or(rest, |(_, local)| local);
            if has_inner_separator(local, b'.') {
                None
            } else {
                Some("应为 `<模型>.<字段>`（`.` 两侧都非空；字段可为 `*`）")
            }
        }
        // 登记的两种形态：`param:<页面路径>|<参数名>`（上面已核两段非空）与
        // `param:<页面名>/<参数名>`（旧图上的 link 参数，`/` 两侧非空）。没有 `|` 也没有 `/` 的
        // 裸 `param:name` 不在 id_formats 里，扫描器也不产生
        "param" if pipes == 0 && !has_inner_separator(rest, b'/') => {
            Some("应为 `<页面路径>|<参数名>` 或 `<页面名>/<参数名>`")
        }
        // `user:<命名空间>.<名字>`（`$` 之后的部分，如 `user:project.name`）
        "user" if !has_inner_separator(rest, b'.') => {
            Some("应为 `<命名空间>.<名字>`（`.` 两侧都非空）")
        }
        // `script:<项目相对路径>`：归一化的相对路径，且是脚本源文件（`<名>.action.ts` 或
        // `custom.ts`），编译副本 `<名>.action` 不是节点；否则按路径做的链接匹配不上
        "script" => script_path_problem(rest),
        "ui" => ui_path_problem(rest),
        "page" | "user" | "system" | "comp" | "action" | "model" | "param" | "step" => None,
        _ => Some("未知的 kind 前缀"),
    }
}

/// 路径类 id 要求归一化的相对路径，否则同一文件会有多个 id。
fn normalized_path_problem(path: &str) -> Option<&'static str> {
    match normalize_project_path(path) {
        Ok(normalized) if normalized == path => None,
        _ => Some("应为归一化的项目相对路径（不含 `..`、`.`、空段、前导 `/`）"),
    }
}

fn ui_path_problem(path: &str) -> Option<&'static str> {
    if crate::ui_sources::UiKind::from_path(path).is_none() {
        return Some("应为 `.dash`、`.rpt`、`.tpg` 或 `.mpg` 文件的路径");
    }
    normalized_path_problem(path)
}

fn script_path_problem(path: &str) -> Option<&'static str> {
    if let Some(problem) = normalized_path_problem(path) {
        return Some(problem);
    }
    let name = path.rsplit('/').next().unwrap_or(path);
    let is_source =
        name == "custom.ts" || (name.len() > ".action.ts".len() && name.ends_with(".action.ts"));
    if !is_source {
        return Some("应为脚本源文件路径（`<名>.action.ts` 或 `custom.ts`）");
    }
    None
}

/// 条件 id 的局部名（`|` 之后的部分）。**从右往左**认固定后缀，属主部分不设限：
/// SPG 里的 source id / 组件 id / 动作 id 本身可以含 `#`，按 `#` 切成固定段数会把这种合法页面拒掉。
///
/// 三种后缀形态（见 `conditions.rs` 的 `condition_id` 构造）：
/// - `<属主>#filter#<n>#exp` / `…#clause`：模型过滤条件，`<n>` 是数字，`<属主>`（source id）非空；
/// - `<组件>#<动作>#conditionExp` / `…#condition`：动作条件，组件与动作都非空；
/// - `<组件>#<属性>#<序号>`：组件表达式，序号是数字，组件与属性都非空。
fn cond_local_problem(local: &str) -> Option<&'static str> {
    const SHAPE: Option<&str> = Some(
        "条件局部名应为 `<source>#filter#<n>#exp|clause`、`<组件>#<动作>#conditionExp|condition` 或 `<组件>#<属性>#<序号>`，各部分非空",
    );
    let is_number = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    let Some((head, tail)) = local.rsplit_once('#') else {
        return SHAPE;
    };
    let valid = match tail {
        "exp" | "clause" => head.rsplit_once('#').is_some_and(|(owner_filter, number)| {
            is_number(number)
                && owner_filter
                    .rsplit_once('#')
                    .is_some_and(|(owner, marker)| marker == "filter" && !owner.is_empty())
        }),
        // 动作 id 和数据库列名本身可以以 `#` 结尾（`SERIAL#`），不能只看最后一个 `#`
        "conditionExp" | "condition" => has_inner_separator(head, b'#'),
        number if is_number(number) => has_inner_separator(head, b'#'),
        _ => false,
    };
    if valid { None } else { SHAPE }
}

/// `text` 里是否存在一个不在首尾的分隔字节（它两侧都至少还有一个字符）。
fn has_inner_separator(text: &str, separator: u8) -> bool {
    let bytes = text.as_bytes();
    bytes.len() > 2 && bytes[1..bytes.len() - 1].contains(&separator)
}

/// A1：判断 id 是否页面局部节点（kind 前缀后带 `|`）。
pub fn is_page_scoped_id(id: &str) -> bool {
    parse_node_id(id).is_some_and(|parsed| parsed.page.is_some())
}

/// A1：构造页面局部节点 id `<kind>:<PAGE>|<local>`。
///
/// 页面路径先过 [`normalize_project_path`]，保证 `app/./a.spg` 与 `app\a.spg`
/// 编码出同一个 id；局部名原样使用（field 的 local 已含 `.字段` 后缀）。
pub fn page_local_node_id(
    kind: NodeIdKind,
    page_path: &str,
    local: &str,
) -> Result<String, IdentityError> {
    for value in [page_path, local] {
        if value.contains('|') {
            return Err(IdentityError::ReservedSeparator {
                value: value.to_string(),
            });
        }
    }
    if local.is_empty() {
        return Err(IdentityError::EmptySegment {
            id: format!("{}:{}", kind.as_str(), local),
        });
    }
    let page = normalize_project_path(page_path)?;
    if page.is_empty() {
        return Err(IdentityError::EmptySegment {
            id: format!("{}:|{}", kind.as_str(), local),
        });
    }
    Ok(format!("{}:{}|{}", kind.as_str(), page, local))
}

/// A1：旧 target 解析结果。歧义时交回全部候选，不静默挑选。
#[derive(Debug, Clone, PartialEq)]
pub enum TargetResolution {
    /// 唯一命中：scoped 精确 id，或裸名在图中只有一个同局部名节点。
    Unique(crate::graph::Node),
    /// 多个同局部名候选（跨页同名 / 旧全局节点与新局部节点混存）。
    /// 按 id 升序排序保证诊断顺序确定。
    Ambiguous(Vec<crate::graph::Node>),
    /// 无候选，或 target 前缀与 kind 不匹配。
    Missing,
}

/// A1：旧 target 显式解析，覆盖 model 与 field 两类页面局部身份。
///
/// `<kind>:<PAGE>|<local>` 精确查表（任意 kind 均可）；裸 `<kind>:<local>`
/// 收集全部短名相同、同 node_type 的节点（短名见 [`short_name`]）：表取文件名，
/// scoped 节点取 `|` 后的局部名，旧全局节点取 `<kind>:` 后的整体。
/// 跨 kind 同名互不干扰；cond/comp/action/param 的文法恒为 scoped，
/// 裸名解析对它们未定义，返回 Missing。
pub fn resolve_node_target(
    graph: &dyn GraphReadStore,
    kind: NodeIdKind,
    target: &str,
) -> GraphStoreResult<TargetResolution> {
    let prefix = format!("{}:", kind.as_str());
    let Some(rest) = target.strip_prefix(&prefix) else {
        return Ok(TargetResolution::Missing);
    };
    if rest.is_empty() {
        return Ok(TargetResolution::Missing);
    }
    if rest.contains('|') {
        return Ok(match graph.get_node(target)? {
            Some(node) => TargetResolution::Unique(node),
            None => TargetResolution::Missing,
        });
    }

    let node_type = match kind {
        NodeIdKind::Model => NodeType::Model,
        NodeIdKind::Field => NodeType::Field,
        // 裸名解析只为 model / field 定义；其余 kind 文法恒为 scoped
        _ => return Ok(TargetResolution::Missing),
    };

    let mut exact = None;
    let mut candidates: Vec<crate::graph::Node> = Vec::new();
    for node in graph.iter_nodes()? {
        if node.node_type != node_type {
            continue;
        }
        let Some(node_rest) = node.id.strip_prefix(&prefix) else {
            continue;
        };
        if node.id == target {
            exact = Some(node);
        } else if matches_short_name(kind, node_rest, rest) {
            candidates.push(node);
        }
    }
    // 完整的表文件路径只指一张表；旧的裸名即使与某个节点的 id 相同，也可能另有同名的局部节点
    if is_table_file(rest) {
        return Ok(exact.map_or(TargetResolution::Missing, TargetResolution::Unique));
    }
    candidates.extend(exact);
    candidates.sort_by(|a, b| a.id.cmp(&b.id));
    match candidates.pop() {
        None => Ok(TargetResolution::Missing),
        Some(only) if candidates.is_empty() => Ok(TargetResolution::Unique(only)),
        Some(last) => {
            candidates.push(last);
            Ok(TargetResolution::Ambiguous(candidates))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 页面数据源可以自带点号、百分号及看似转义的字面量。列名和路径必须原样保留。
    #[test]
    fn page_fields_are_injective_and_invertible_across_dotted_model_boundaries() {
        assert!(matches_short_name(
            NodeIdKind::Field,
            "p.spg|m%2Ea.id",
            "m.a.id"
        ));
        assert!(matches_short_name(
            NodeIdKind::Field,
            "p.spg|m.a.id",
            "m.a.id"
        ));
        assert!(matches_short_name(
            NodeIdKind::Field,
            "p.spg|m%252Ea.id",
            "m%2Ea.id"
        ));
        assert!(!matches_short_name(
            NodeIdKind::Field,
            "p.spg|m%252Ea.id",
            "m.a.id"
        ));
        assert!(matches_short_name(
            NodeIdKind::Model,
            "p.spg|m%2Ea",
            "m%2Ea"
        ));
        let mut ids = std::collections::BTreeSet::new();
        for source in [
            "m",
            "m.a",
            "m%2Ea",
            "m%2ea",
            "m%252Ea",
            "%",
            ".",
            "门.店%号",
            "m.a.b",
        ] {
            for column in ["id", "a.id", "b.id", "a.b.id", "*", "%2E", "客户.姓名"] {
                let model = format!("model:app/a%2Eb.app/p.spg|{source}");
                let field = field_node_id(&model, column);
                assert_eq!(split_field_id(&field), Some((model, column)), "{field}");
                assert_eq!(id_shape_problem(&field), None);
                assert!(ids.insert(field.clone()), "{field}");
            }
        }
        assert_eq!(
            field_node_id("model:p.spg|m.a", "id"),
            "field:p.spg|m%2Ea.id"
        );
        assert_eq!(
            field_node_id("model:p.spg|m%2Ea", "id"),
            "field:p.spg|m%252Ea.id"
        );
        assert_eq!(field_node_id("model:m.a.tbl", "a.id"), "field:m.a.tbl|a.id");
    }

    /// 目的：列的 id 能拆回所属模型和列，不受路径里的点影响；短名是人写目标时的写法。
    #[test]
    fn a_field_id_splits_back_into_its_model_and_column() {
        let cases = [
            (
                "model:data/a.b/orders.tbl",
                "field:data/a.b/orders.tbl|order.no",
                "orders.order.no",
            ),
            (
                "model:app/a.app/p.spg|model1",
                "field:app/a.app/p.spg|model1.order.no",
                "model1.order.no",
            ),
            ("model:orders", "field:orders.order.no", "orders.order.no"),
        ];
        for (model, field, name) in cases {
            assert_eq!(field_node_id(model, "order.no"), field);
            assert_eq!(split_field_id(field), Some((model.to_string(), "order.no")));
            assert_eq!(short_name(&field["field:".len()..]), name);
            assert_eq!(id_shape_problem(field), None);
        }
        assert_eq!(short_name("data/a.b/orders.tbl"), "orders");
        assert_eq!(split_field_id("param:page|p"), None);
        assert!(id_shape_problem("field:data/../orders.tbl|id").is_some());
        assert!(id_shape_problem("model:/data/orders.tbl").is_some());
    }

    /// 目的：数据库表的 id 只含文件写明的部分；没有表名时报错。
    #[test]
    fn a_database_table_id_names_its_source() {
        let id = |datasource, schema, table| database_table_id(datasource, schema, table);
        assert_eq!(id("dw", "dbo", "t").unwrap(), "model:db:dw/dbo.t");
        assert_eq!(id("dw", "", "t").unwrap(), "model:db:dw/t");
        assert_eq!(id("", "", "t").unwrap(), "model:db:t");
        assert!(id("dw", "dbo", "").is_err());
        assert!(id("dw", "", "a|b").is_err());
    }

    #[test]
    fn normalize_unifies_separators_and_dot_segments() {
        assert_eq!(normalize_project_path("app/./a.spg").unwrap(), "app/a.spg");
        assert_eq!(
            normalize_project_path("app\\子目录\\a.spg").unwrap(),
            "app/子目录/a.spg"
        );
        assert_eq!(normalize_project_path("app/../b.spg").unwrap(), "b.spg");
        assert_eq!(
            normalize_project_path("页面/销售/合同协议.spg").unwrap(),
            "页面/销售/合同协议.spg"
        );
        assert_eq!(normalize_project_path("a//b.spg").unwrap(), "a/b.spg");
    }

    #[test]
    fn normalize_rejects_escape_beyond_root() {
        assert_eq!(
            normalize_project_path("../escape.spg"),
            Err(IdentityError::EscapeBeyondRoot {
                path: "../escape.spg".to_string()
            })
        );
        assert_eq!(
            normalize_project_path("app/../../escape.spg"),
            Err(IdentityError::EscapeBeyondRoot {
                path: "app/../../escape.spg".to_string()
            })
        );
    }

    #[test]
    fn resolve_relative_reference_collapses_parent_segments() {
        assert_eq!(
            resolve_relative_reference("app/a.spg", "../b.spg").unwrap(),
            "b.spg"
        );
        assert_eq!(
            resolve_relative_reference("页面/销售/合同协议.spg", "./子页.spg").unwrap(),
            "页面/销售/子页.spg"
        );
        assert_eq!(
            resolve_relative_reference("a.spg", "b.spg").unwrap(),
            "b.spg"
        );
    }

    #[test]
    fn page_local_ids_isolate_same_local_name_across_pages() {
        let first = page_local_node_id(NodeIdKind::Model, "app/页面一.spg", "model1").unwrap();
        let second = page_local_node_id(NodeIdKind::Model, "app/页面二.spg", "model1").unwrap();
        assert_ne!(first, second, "跨页同名局部模型必须得到不同节点 id");
        assert_eq!(first, "model:app/页面一.spg|model1");

        // 分隔符与点段不改变编码：同一页面的不同写法收敛到同一 id
        let alternate = page_local_node_id(NodeIdKind::Model, "app\\页面一.spg", "model1").unwrap();
        assert_eq!(alternate, first, "页面路径归一化必须先于编码");
    }

    #[test]
    fn field_local_name_keeps_field_suffix_and_round_trips() {
        let id = page_local_node_id(NodeIdKind::Field, "app/页面一.spg", "model1.金额").unwrap();
        assert_eq!(id, "field:app/页面一.spg|model1.金额");
        let parsed = parse_node_id(&id).unwrap();
        assert_eq!(parsed.kind, NodeIdKind::Field);
        assert_eq!(parsed.page.as_deref(), Some("app/页面一.spg"));
        assert_eq!(parsed.local, "model1.金额");
    }

    #[test]
    fn parse_distinguishes_scoped_and_global_ids() {
        let scoped = parse_node_id("model:app/a.spg|model1").unwrap();
        assert!(scoped.page.is_some());
        assert_eq!(scoped.local, "model1");

        let physical = parse_node_id("model:fact_testDrive").unwrap();
        assert!(physical.page.is_none(), "物理表模型必须保持全局语义");
        assert_eq!(physical.local, "fact_testDrive");

        let legacy = parse_node_id("field:model1.x").unwrap();
        assert!(legacy.page.is_none(), "旧全局 field id 不带页面段");
        assert_eq!(legacy.local, "model1.x");

        assert!(is_page_scoped_id("cond:app/a.spg|cond1"));
        assert!(!is_page_scoped_id("model:fact_testDrive"));
        assert!(parse_node_id("model:|model1").is_none(), "空页面段非法");
        assert!(parse_node_id("unknown:model1").is_none(), "未知 kind 拒绝");
    }

    #[test]
    fn page_local_node_id_rejects_empty_segments() {
        assert!(page_local_node_id(NodeIdKind::Model, "app/a.spg", "").is_err());
        assert!(page_local_node_id(NodeIdKind::Model, "../escape.spg", "model1").is_err());
    }
}
