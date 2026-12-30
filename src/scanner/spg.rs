mod references;
mod settings;
mod source_logic;
mod sources;

use super::{
    PageCatalog, ReferenceUnresolved, add_edge_with_meta, add_identified_node, add_node,
    resolve_reference_path_in,
};
use crate::graph::{EdgeType, NodeType};
use crate::graph_store::GraphWriteStore;
use crate::graph_write_guard::SchemaGuard;
use crate::superpage::{ActionEnabled, SpgAction, SpgComponent, links_to_resource};
use crate::ui_sources::{ModelFields, ModelTarget, TableIdentity, UiProject, columns};
use anyhow::{Context, Result};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use sources::{Column, PageSources};

#[derive(Debug, Clone, Default)]
struct ComponentContext {
    json_path: String,
    parent_id: Option<String>,
    source: Option<String>,
    data_set: Option<String>,
    inherited_data_context_component_id: Option<String>,
    inherited_data_context_json_path: Option<String>,
    inherited_data_context_source: Option<String>,
    inherited_data_context_data_set: Option<String>,
}

/// 模型和字段怎样标识（M59-1 交接约束：身份编码与 schema 版本切换共同发布）。
///
/// 旧 schema 的库不得写入新形态的 id，也不得新旧形态混写；只有启用来源账本的
/// 索引路径才允许按定义所在的文件标识。
#[derive(Clone, Copy)]
pub enum PageIdentityMode<'a> {
    /// 旧 schema：模型/字段保持全局 id（现状行为，不动）。
    LegacyGlobal,
    /// 来源账本 schema：页面数据源带页面段，表和列带表文件的路径。路径要对照项目才能展开。
    InProject(&'a UiProject<'a>),
}

impl PageIdentityMode<'_> {
    pub(super) fn tables(self) -> TableIdentity {
        match self {
            Self::LegacyGlobal => TableIdentity::Name,
            Self::InProject(project) => project.identity(),
        }
    }

    fn page_local(self) -> bool {
        matches!(self, Self::InProject(_))
    }

    /// 表的列清单。表文件读不出来时没有清单：原因由表文件自己的扫描报告，不让引用它的页面失败。
    fn columns_of(self, table: &ModelTarget) -> Option<Arc<ModelFields>> {
        match self {
            Self::LegacyGlobal => None,
            Self::InProject(project) => project.table(&table.path).ok(),
        }
    }
}

/// 解析页面。旧库的组件节点仍按原 id 建，重复的 id 共用一个节点；
/// 来源账本 schema 下重复的 id 先编号，各建各的节点。
fn parse_page(
    value: serde_json::Value,
    identity_mode: PageIdentityMode<'_>,
) -> Result<crate::superpage::SuperPageMetadata> {
    match identity_mode {
        PageIdentityMode::InProject(_) => crate::superpage::parse_superpage_with_unique_ids(value),
        PageIdentityMode::LegacyGlobal => crate::superpage::parse_superpage_from_value(value),
    }
}

/// 页面局部身份作用域：把**页面局部实体**与**物理实体**在写入前分开。
///
/// M59-2 根因：局部 source 与它引用的物理表同名时，若先按旧全局 id 建临时图，
/// 两类实体会塌成同一个节点（后写覆盖前写的 `path`/`meta`），身份信息在任何
/// 转换之前就已经丢失，事后只能靠猜测恢复。本作用域让 model/field 在建节点时
/// 就带上页面段，物理实体保持全局，二者不再共享 id。
struct PageScope<'a> {
    /// 归一化后的页面路径（id 的页面段）。
    page: &'a str,
    /// 页面局部模型的局部名（source id）集合。
    local_models: &'a HashSet<String>,
    /// 局部模型背后的表文件或内嵌数据流。
    sources: &'a PageSources,
    /// 数据源里写的表路径。
    source_paths: &'a HashMap<String, String>,
    /// 数据源上用表达式定义的字段，只在本页存在。
    custom_fields: HashSet<(&'a str, &'a str)>,
    /// 本页声明的参数，按 id 查。
    params: HashMap<&'a str, &'a crate::superpage::SpgParam>,
    /// 是否启用页面局部身份；false 时所有 model/field 保持全局。
    enabled: bool,
}

impl<'a> PageScope<'a> {
    fn is_local(&self, model: &str) -> bool {
        self.enabled && self.local_models.contains(model)
    }

    /// 该名字是否不可能是模型：页面局部身份下，模型只能是本页声明的 source。
    ///
    /// 语法树解析不看页面声明，会把列表里的裸字段名、组件名猜成模型；这类名字由
    /// [`link_references`] 按声明和数据上下文解释。
    fn rejects(&self, model: &str) -> bool {
        self.enabled && !self.local_models.contains(model)
    }

    /// 模型在哪个文件里声明：数据源在本页里；旧图记的是数据源写的表路径。
    fn model_path(&self, model: &str) -> String {
        if self.is_local(model) {
            return self.page.to_string();
        }
        match self.source_paths.get(model) {
            Some(path) => path.clone(),
            None => format!("{model}.tbl"),
        }
    }

    /// 模型的数据来自哪个文件：表文件；内嵌数据流就在本页里。
    fn table_path(&self, model: &str) -> Result<String> {
        Ok(match self.physical_table(model)? {
            Some(table) if self.enabled => table.path,
            _ => self.model_path(model),
        })
    }

    /// 模型背后的物理表；内嵌数据流没有，指不到表文件的数据源也没有。
    fn physical_table(&self, model: &str) -> Result<Option<ModelTarget>> {
        if self.enabled {
            return Ok(self
                .sources
                .table_of(model)
                .map(|table| table.target.clone()));
        }
        let path = self.model_path(model);
        let path = path.trim_end_matches('/');
        if Path::new(path).file_stem().is_none() {
            return Ok(None);
        }
        ModelTarget::table(path, TableIdentity::Name).map(Some)
    }

    /// 读表达式的 `客户.名称` 先取本表的 `客户`，再取维表列。写入已经绑定到整列，
    /// 不能把列名中的点解释为维表路径。列名统一为表内登记的标识。
    fn column<'f>(&'f self, model: &str, field: &'f str, writing: bool) -> &'f str {
        if !self.enabled || field.is_empty() {
            return field;
        }
        let column = if writing {
            field
        } else {
            field.split_once('.').map_or(field, |(column, _)| column)
        };
        match self.sources.column(model, column) {
            Column::Known(key) if !self.is_custom(model, column) => key,
            _ => column,
        }
    }

    /// 物理表里是否有这一列。自定义字段、平台算出的量和表里没有的名称都只连到表，
    /// 不给表添一个不存在的列。
    fn is_table_column(&self, model: &str, column: &str) -> bool {
        if column.is_empty() || self.is_custom(model, column) {
            return false;
        }
        !self.enabled
            || match self.sources.column(model, column) {
                Column::Known(_) | Column::Unlisted => true,
                Column::Computed => column == "*",
                Column::Missing => false,
            }
    }

    /// 本页声明的参数，先按 id 找，再按名称找。
    fn declared_param(&self, name: &str) -> Option<&'a crate::superpage::SpgParam> {
        let by_id = self.params.get(name).copied();
        by_id.or_else(|| {
            self.params
                .values()
                .copied()
                .find(|param| param.name == name)
        })
    }

    fn is_custom(&self, model: &str, column: &str) -> bool {
        self.custom_fields.contains(&(model, column))
    }

    /// 模型 id：局部 source 带页面段，其余走全局身份。
    fn model_id(&self, model: &str) -> Result<String> {
        if self.is_local(model) {
            crate::graph_identity::page_local_node_id(
                crate::graph_identity::NodeIdKind::Model,
                self.page,
                model,
            )
            .with_context(|| format!("invalid page-local model id {model}"))
        } else {
            crate::graph_identity::global_node_id(crate::graph_identity::NodeIdKind::Model, model)
                .with_context(|| format!("invalid global model id {model}"))
        }
    }

    /// 字段 id：归属判断沿用其模型（`model.field` 的 model 段）。
    fn field_id(&self, model: &str, field: &str) -> Result<String> {
        if self.is_local(model) {
            let local = crate::graph_identity::page_field_local(model, field);
            crate::graph_identity::page_local_node_id(
                crate::graph_identity::NodeIdKind::Field,
                self.page,
                &local,
            )
            .with_context(|| format!("invalid page-local field id {local}"))
        } else {
            let local = format!("{model}.{field}");
            crate::graph_identity::global_node_id(crate::graph_identity::NodeIdKind::Field, &local)
                .with_context(|| format!("invalid global field id {local}"))
        }
    }

    /// 写入已完成身份构造的节点（含页面局部 id，不再经全局 id 转换）。
    fn add_node(
        &self,
        graph: &mut dyn GraphWriteStore,
        id: &str,
        node_type: NodeType,
        path: String,
        name: String,
        meta: Option<serde_json::Value>,
    ) -> Result<()> {
        add_identified_node(graph, id.to_string(), node_type, path, name, meta)
    }
}

fn json_scalar_to_string(value: &serde_json::Value) -> Option<String> {
    match value {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        serde_json::Value::Bool(b) => Some(b.to_string()),
        serde_json::Value::Array(arr) => arr
            .iter()
            .find_map(|item| item.as_str().map(|s| s.to_string())),
        _ => None,
    }
}

fn collect_component_contexts(
    value: &serde_json::Value,
) -> std::collections::HashMap<String, ComponentContext> {
    let mut contexts = std::collections::HashMap::new();
    // 解析路径只消费组件上下文；扫描诊断由 scan_raw_counts 对同一份原始 JSON
    // 单独遍历采集。两条路径共用同一个带形态感知递归的内层遍历函数，规则不漂移。
    let mut diags = ScanDiagnostics::default();
    if let Some(canvas) = value.get("canvas") {
        collect_component_contexts_inner_with_context_and_diagnostics(
            canvas,
            "canvas",
            None,
            None,
            &mut contexts,
            &mut diags,
        );
    }
    contexts
}

/// 对原始 SPG JSON 采集扫描诊断计数（未识别容器键 / 重复组件 id）。
#[cfg(any(test, feature = "cli-local"))]
pub(crate) fn scan_raw_counts(value: &serde_json::Value) -> ScanDiagnostics {
    let mut diags = ScanDiagnostics::collecting();
    if let Some(canvas) = value.get("canvas") {
        collect_component_contexts_inner_with_context_and_diagnostics(
            canvas,
            "canvas",
            None,
            None,
            &mut std::collections::HashMap::new(),
            &mut diags,
        );
    }
    diags
}

/// 对原始 SPG JSON 逐次采集扫描诊断记录；`source_file` 回填为 `logical_path`。
///
/// 与 [`scan_raw_diagnostics`] 同一次遍历、同一套规则，只是不聚合。
#[cfg(any(test, feature = "cli-local"))]
pub fn scan_raw_occurrences(value: &serde_json::Value, logical_path: &str) -> Vec<ScanOccurrence> {
    let mut occurrences = scan_raw_counts(value).occurrences;
    for occurrence in &mut occurrences {
        occurrence.location.source_file = Some(logical_path.to_string());
    }
    occurrences
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FormOperation {
    Submit,
    Validate,
    Recalculate { missing_components: bool },
}

/// 数据源 id 和列名都可能带点。编译后保持这两段独立，避免动作再拆一次时改写归属。
type SubmitField<'a> = (&'a str, &'a str);
type BoundInput<'a> = (&'a str, SubmitField<'a>);

/// 页面里可提交的输入组件，以及它们写入的数据源和列。
struct SubmitFields<'a> {
    names: crate::superpage::page_names::PageNames<'a>,
    blocked: HashSet<&'a str>,
    hidden: HashSet<&'a str>,
    /// 只在从上层递归进入时生效，点名内部根不受影响。
    nested_canvases: HashSet<&'a str>,
    skipped_parts: HashSet<&'a str>,
    /// `(组件 id, submitField)`，按页面顺序；上传、签名一类组件一个写几列，各占一项。
    fields: Vec<BoundInput<'a>>,
    /// 按先序提取组件，因此一个子树的全部字段连续。旧库的重复 id 无法唯一定位子树。
    subtrees: Option<HashMap<&'a str, std::ops::Range<usize>>>,
    components: HashMap<&'a str, &'a SpgComponent>,
}

impl<'a> SubmitFields<'a> {
    fn new(
        meta: &'a crate::superpage::SuperPageMetadata,
        references: &'a crate::superpage::references::PageReferences,
        settings: Option<&settings::PageSettings<'_>>,
    ) -> Self {
        let components = &meta.components;
        let mut blocked = HashSet::new();
        let mut hidden = HashSet::new();
        let mut nested_canvases = HashSet::new();
        let mut skipped_parts = HashSet::new();
        // AnaNodeData.getChildren 有普通子组件时只返回普通子组件，否则才取部件。
        let mut parents_with_children = HashSet::new();
        let mut by_id = HashMap::new();
        for component in components {
            by_id.entry(component.id.as_str()).or_insert(component);
            if let Some(parent) = component.parent_id.as_deref() {
                if !crate::superpage::page_names::is_part(&component.component_type) {
                    parents_with_children.insert(parent);
                }
                if matches!(component.component_type.as_str(), "canvas" | "dialog") {
                    nested_canvases.insert(component.id.as_str());
                }
            }
            if settings.is_some_and(|s| s.hides_from_validation(&component.id)) {
                hidden.insert(component.id.as_str());
            }
            // canSaveDraft 对内部部件跳过提交条件。
            if settings.is_some_and(|s| s.blocks_draft(&component.id))
                && !crate::superpage::page_names::is_part(&component.component_type)
            {
                blocked.insert(component.id.as_str());
            }
        }
        let mut columns: HashMap<&str, Vec<SubmitField<'a>>> = HashMap::new();
        for (owner, source, column) in references.component_writes() {
            columns.entry(owner).or_default().push((source, column));
        }
        let mut fields = Vec::new();
        let mut subtrees =
            (by_id.len() == components.len()).then(|| HashMap::with_capacity(components.len()));
        for component in components {
            let first = fields.len();
            let id = component.id.as_str();
            if crate::superpage::page_names::is_part(&component.component_type)
                && component
                    .parent_id
                    .as_deref()
                    .is_some_and(|p| parents_with_children.contains(p))
            {
                skipped_parts.insert(id);
            }
            if component.submit_data != Some(false) {
                if settings.is_none()
                    && let Some(field) = component.properties.get("submitField")
                {
                    // 未绑定项目的旧图使用原始属性，没有编译后的引用表。
                    fields.push((id, field.split_once('.').unwrap_or((field, ""))));
                }
                if let Some(own) = columns.remove(id) {
                    fields.extend(own.into_iter().map(|field| (id, field)));
                }
            }
            if let Some(spans) = &mut subtrees {
                spans.insert(id, first..fields.len());
            }
        }
        // 逆序合并：更新父节点时，当前组件的后代已经全部并入了它的区间。
        if let Some(spans) = &mut subtrees {
            for component in components.iter().rev() {
                if let Some(parent) = component.parent_id.as_deref() {
                    let end = spans[component.id.as_str()].end;
                    if let Some(span) = spans.get_mut(parent) {
                        span.end = span.end.max(end);
                    }
                }
            }
        }
        Self {
            fields,
            subtrees,
            blocked,
            hidden,
            nested_canvases,
            skipped_parts,
            components: by_id,
            names: crate::superpage::page_names::PageNames::new(meta),
        }
    }

    fn of_component(&self, id: &str) -> Option<SubmitField<'a>> {
        if let Some(spans) = &self.subtrees {
            // 子树可能只有后代有字段，重置单个组件时不能把后代的字段算给它。
            let (owner, field) = self.fields.get(spans.get(id)?.start)?;
            return (*owner == id).then_some(*field);
        }
        self.fields
            .iter()
            .find(|(owner, _)| *owner == id)
            .map(|(_, field)| *field)
    }

    /// 提交、校验和表单重算动作包括的字段。范围的含义与平台执行时一致：点名容器时包括里面的全部输入；
    /// 没设范围时是按钮所在的对话框，不在对话框里才是整页。
    fn of_action(
        &self,
        host: &SpgComponent,
        action: &SpgAction,
        operation: FormOperation,
    ) -> Vec<BoundInput<'a>> {
        if action.submit_range.as_deref().is_some_and(|range| {
            crate::superpage::switches::invalid_form_range(&action.action_type, range)
        }) {
            return Vec::new();
        }
        let dialog = || {
            let mut around = self.with_ancestors(&host.id);
            let found = around.find(|component| component.component_type == "dialog")?;
            self.names.registered_dialog(&found.id)
        };
        let recalculating = matches!(operation, FormOperation::Recalculate { .. });
        let submitting = operation == FormOperation::Submit;
        // 平台按固定的 canvas id 查找整页。若同名组件覆盖了它，按实际登记的子树算。
        let page = || {
            self.names
                .component("canvas")
                .filter(|id| {
                    self.components
                        .get(id)
                        .is_some_and(|c| c.parent_id.is_some())
                })
                .map(|id| vec![id])
        };
        let roots: Option<Vec<&str>> = match action.submit_range.as_deref() {
            Some("page") => page(),
            Some("component")
                if matches!(
                    operation,
                    FormOperation::Recalculate {
                        missing_components: true
                    }
                ) =>
            {
                page()
            }
            // 正式提交按数据集调用 makeDataPackage，只收集已修改的行，不遍历输入。
            // 数据集本身的写入由 dataSet 引用连边。此处保留旧 validateData 的字段语义。
            Some("dataset") if action.action_type != "validateData" => {
                return Vec::new();
            }
            Some("dataset") => {
                let sources = self.names.data_sets(&action.data_sets);
                let in_source = |(_, (source, _)): &BoundInput<'_>| {
                    self.names
                        .source(source)
                        .is_some_and(|id| sources.contains(&id))
                };
                return self.fields.iter().copied().filter(in_source).collect();
            }
            Some("component") => Some(
                action
                    .submit_component
                    .iter()
                    .filter_map(|id| self.names.component(id))
                    .collect(),
            ),
            Some("dialog") => Some(dialog().into_iter().collect()),
            _ => dialog().map(|id| vec![id]).or_else(page),
        };
        // requestCalcFormData 同时遍历普通子组件和部件，不读取可见性或暂存条件。
        let blocked = match operation {
            FormOperation::Submit => Some(&self.blocked),
            FormOperation::Validate => Some(&self.hidden),
            FormOperation::Recalculate { .. } => None,
        };
        let unrestricted = blocked.is_none_or(HashSet::is_empty)
            && (recalculating || self.skipped_parts.is_empty())
            && (submitting || self.nested_canvases.is_empty());
        if roots.is_none() && unrestricted {
            return self.fields.clone();
        }
        let roots = roots.map(|ids| ids.into_iter().collect::<HashSet<_>>());
        let mut ranges = Vec::new();
        if let (Some(roots), Some(spans)) = (&roots, &self.subtrees) {
            ranges.extend(roots.iter().filter_map(|root| spans.get(root).cloned()));
            ranges.sort_unstable_by_key(|range| range.start);
        } else {
            ranges.push(0..self.fields.len());
        }
        let in_scope = |id: &str| {
            if self.subtrees.is_some() && unrestricted {
                return true;
            }
            // BI 从每个被点名的根独立调用 saveDraft0。即使外层根被拦截，也要
            // 保留点名的内层根。合并区间只给出候选，不影响判定时使用的原始根集合。
            for component in self.with_ancestors(id) {
                if blocked.is_some_and(|ids| ids.contains(component.id.as_str())) {
                    return false;
                }
                if roots
                    .as_ref()
                    .is_some_and(|ids| ids.contains(component.id.as_str()))
                {
                    return true;
                }
                // 校验和表单重算不会从外层递归进入对话框或嵌套画布。直接点名时已在上面命中。
                if (!submitting && self.nested_canvases.contains(component.id.as_str()))
                    || (!recalculating && self.skipped_parts.contains(component.id.as_str()))
                {
                    return false;
                }
            }
            roots.is_none()
        };
        let mut result = Vec::new();
        let mut covered = 0;
        for span in ranges {
            if span.end <= covered {
                continue;
            }
            for input in &self.fields[span.start.max(covered)..span.end] {
                if in_scope(input.0) {
                    result.push(*input);
                }
            }
            covered = span.end;
        }
        result
    }

    /// 同一动作对一列（重算时为整个模型）只写一条事实。保留参与的真实组件实例，
    /// 使复制面板写同一列时仍能核对范围。一个组件的多列连续，只需与上一个 id 比较。
    fn contributors<K: Ord>(
        &self,
        host: &SpgComponent,
        action: &SpgAction,
        operation: FormOperation,
        key: impl Fn(SubmitField<'a>) -> K,
    ) -> BTreeMap<K, Vec<&'a str>> {
        let mut groups = BTreeMap::new();
        for (id, field) in self.of_action(host, action, operation) {
            let inputs = groups.entry(key(field)).or_insert_with(Vec::new);
            if inputs.last() != Some(&id) {
                inputs.push(id);
            }
        }
        groups
    }

    /// collectDraft 依次处理点名的根，子组件先于自身。多个输入写同一行的同一列时，
    /// 后值覆盖前值。只记各输入的最后一次访问，避免重叠根把事实数放大。
    fn draft_input_order(
        &self,
        inputs: &[&'a str],
        last_root: &HashMap<&str, usize>,
    ) -> Option<Vec<&'a str>> {
        let spans = self.subtrees.as_ref()?;
        let mut ordered = inputs.to_vec();
        ordered.sort_by_cached_key(|id| {
            let mut last = 0;
            if !last_root.is_empty() {
                for ancestor in self.with_ancestors(id) {
                    let name = ancestor.id.as_str();
                    if self.blocked.contains(name) {
                        break;
                    }
                    if let Some(&index) = last_root.get(name) {
                        last = last.max(index);
                    }
                    // 点名部件本身有效，向上穿过被跳过的部件无效。
                    if self.skipped_parts.contains(name) {
                        break;
                    }
                }
            }
            // 子树结束位置就是后序。若父子同处末尾，较晚开始的子树先写。
            let span = &spans[id];
            (last, span.end, std::cmp::Reverse(span.start))
        });
        Some(ordered)
    }

    /// 组件自己和它外面的各层。旧库里重复的 id 没有编号，父子可能互指，所以限定层数。
    fn with_ancestors(&self, id: &str) -> impl Iterator<Item = &'a SpgComponent> {
        let parent_of = |component: &&'a SpgComponent| {
            let parent = component.parent_id.as_deref()?;
            self.components.get(parent).copied()
        };
        std::iter::successors(self.components.get(id).copied(), parent_of)
            .take(self.components.len())
    }
}

/// 页面里「引用另一个页面」的位置：`embedsuperpage` 的 `resPath` 与 `link`（app）动作的
/// `path`，都应是 `referenceResources` 的下标。建边与诊断共用本函数，保证「哪些引用会建边」
/// 与「哪些引用记诊断」同一口径。返回 `(所属节点 id, 原始下标文本)`，id 为页面局部组件/动作 id；
/// 下标文本不一定能解析为数字，link 动作还可能没有下标（`None`）——这些同样是一处无法解析的引用，由诊断侧记录。
fn page_reference_sites(
    rel_path: &str,
    meta: &crate::superpage::SuperPageMetadata,
) -> Vec<(String, Option<String>)> {
    let page = rel_path.replace('\\', "/");
    let mut sites = Vec::new();
    for comp in &meta.components {
        if comp.component_type == "embedsuperpage" {
            // 没有 resPath 的内嵌页同样没有目标，不建 EmbedsPage 边，要如实记诊断
            sites.push((format!("comp:{page}|{}", comp.id), comp.res_path.clone()));
        }
        for action in &comp.actions {
            if action.enabled == ActionEnabled::Off {
                continue;
            }
            // link(app) 没有下标（`path` 缺失或为 null）同样是一处没有目标的跳转：
            // 语料里有未配置完成的 link 动作，图要能说明这里缺了目标。
            if links_to_resource(&action.action_type, &action.target_type) {
                sites.push((
                    format!("action:{page}|{}|{}", comp.id, action.id),
                    action.path.clone(),
                ));
            }
        }
    }
    sites
}

/// 对一个页面采集「跨页引用解析不到 `.spg` 页面」的诊断。
///
/// 这些引用在建图时被跳过（不建边、不造 Page 节点），这里把每一处如实记下来，
/// 让图能说明自己缺了什么。`referenceResources` 缺失或为空时仍要走：此时任何下标都越界，
/// 建图同样会跳过，必须记诊断。
pub(super) fn scan_page_reference_failures(
    meta: &crate::superpage::SuperPageMetadata,
    logical_path: &str,
    catalog: Option<&PageCatalog>,
    references: &crate::superpage::references::PageReferences,
    tables: Option<(&serde_json::Value, &PageSources, TableIdentity)>,
    diags: &mut ScanDiagnostics,
) -> Result<()> {
    for (node_id, raw_index) in page_reference_sites(logical_path, meta) {
        let (json_path, outcome) = match &raw_index {
            None => (
                "resPath/path".to_string(),
                Err(ReferenceUnresolved::MissingIndex),
            ),
            Some(text) => match text.parse::<usize>() {
                Ok(index) => (
                    format!("referenceResources[{index}]"),
                    resolve_reference_path_in(
                        logical_path,
                        index,
                        &meta.reference_resources,
                        catalog,
                    ),
                ),
                Err(_) => (
                    // 下标本身不是数字：位置只能指向持有它的节点
                    "resPath/path".to_string(),
                    Err(ReferenceUnresolved::MalformedIndex {
                        value: text.clone(),
                    }),
                ),
            },
        };
        // 路径解析正确的引用（不论目标文件在不在）都记下目标：增量扫描靠它找出
        // 「目标页面出现、消失或改动」时需要重解析的引用者。
        match &outcome {
            Ok(target) | Err(ReferenceUnresolved::TargetMissing { target }) => {
                diags.referenced_files.insert(target.clone());
            }
            Err(_) => {}
        }
        if let Err(reason) = outcome {
            diags.record_unresolved_reference(
                crate::output::Location {
                    source_file: Some(logical_path.to_string()),
                    node_id: Some(node_id),
                    json_path: Some(json_path),
                },
                reason.to_string(),
            );
        }
    }
    let page = logical_path.replace('\\', "/");
    if let Some((value, sources, identity)) = tables {
        report_tables(&page, value, meta, references, sources, identity, diags)?;
    }
    for name in &references.unresolved {
        diags.record_unresolved_reference(
            crate::output::Location {
                source_file: Some(logical_path.to_string()),
                node_id: Some(name.owner.node_id(&page)),
                json_path: Some(name.json_path.clone()),
            },
            name.detail.clone(),
        );
    }
    Ok(())
}

/// 记下页面里指不到表文件的数据源，以及表里没有的列；查过的表文件记为依赖。
fn report_tables(
    page: &str,
    value: &serde_json::Value,
    meta: &crate::superpage::SuperPageMetadata,
    references: &crate::superpage::references::PageReferences,
    sources: &PageSources,
    identity: TableIdentity,
    diags: &mut ScanDiagnostics,
) -> Result<()> {
    use crate::superpage::references::{ReferenceTarget, SourceRole};

    let custom_fields = custom_fields(value);
    // 目标列不在表里时的说明
    let missing_column = |target: &ReferenceTarget, writing: bool| match target {
        ReferenceTarget::Model {
            source,
            field: Some(field),
        } => {
            let column = if writing {
                field.as_str()
            } else {
                field.split('.').next().unwrap_or(field)
            };
            let missing = sources.column(source, column) == Column::Missing
                && !custom_fields.contains(&(source.as_str(), column));
            let table = sources.table_of(source);
            let holder = table.map_or(page, |table| &table.target.path);
            missing.then(|| {
                format!("{source} has no column {column} (columns are defined in {holder})")
            })
        }
        ReferenceTarget::OptionColumn {
            source,
            field,
            column,
        } => sources.option_column(source, field, column).err(),
        _ => None,
    };
    let location = |node_id: String, json_path: &str| crate::output::Location {
        source_file: Some(page.to_string()),
        node_id: Some(node_id),
        json_path: Some(json_path.to_string()),
    };
    for (index, source) in meta.sources.iter().enumerate() {
        if let Some(id) = meta.original_source_ids.get(&source.id) {
            let node = ModelTarget::embedded(page, &source.id, identity)?;
            diags.record_unresolved_reference(
                location(node.node_id(), &format!("sources[{index}].id")),
                format!("another data source is also called {id}; names refer to the first one"),
            );
        }
    }
    for problem in &sources.unresolved {
        let source = ModelTarget::embedded(page, &problem.source, identity)?;
        diags.record_unresolved_reference(
            location(source.node_id(), &problem.json_path),
            problem.detail.clone(),
        );
    }
    for expression in crate::superpage::references::source_expressions(meta) {
        let source = ModelTarget::embedded(page, &expression.source, identity)?;
        let location = location(source.node_id(), &expression.json_path);
        let targets = expression.references.iter();
        let missing = targets.filter_map(|(_, target)| missing_column(target, false));
        for detail in expression.unresolved.iter().cloned().chain(missing) {
            diags.record_unresolved_reference(location.clone(), detail);
        }
        if let SourceRole::Param(name) = &expression.role
            && let Some(fields) = sources.fields_of(&expression.source)
            && !fields.declares_param(name)
        {
            let detail = format!("{} has no parameter {name}", fields.target.path);
            diags.record_unresolved_reference(location, detail);
        }
    }
    for reference in &references.found {
        let writing = reference.usage == crate::superpage::references::ReferenceUse::Write;
        if let Some(detail) = missing_column(&reference.target, writing) {
            diags.record_unresolved_reference(
                location(reference.owner.node_id(page), &reference.json_path),
                detail,
            );
        }
    }
    diags
        .referenced_files
        .extend(sources.consulted.iter().cloned());
    Ok(())
}

/// 对原始 SPG JSON 采集扫描诊断（未识别容器键 / 重复组件 id）。
///
/// 生产路径由 indexer 按文件采集计数并持久化到 redb（`per_file_scan_diagnostic_entry` /
/// `merge_scanner_diagnostic_entries`），集成测试亦直接使用本函数。
#[cfg(any(test, feature = "cli-local"))]
pub fn scan_raw_diagnostics(value: &serde_json::Value) -> Vec<crate::output::Diagnostic> {
    scan_raw_counts(value).to_diagnostics()
}

/// 扫描期诊断的一次具体出现（一条记录对应源文件里的一处问题）。
///
/// 计数 + 首个样例只够生成聚合信封；要把诊断挂到具体节点（图内 `Diagnostic`
/// 节点的前置条件），必须逐次保留。`code` 取 `crate::diagnostics::CODE_SCANNER_*`
/// 的取值，用字符串而非枚举，使旧版本读到新 code 时不会解码失败。
/// 本类型是纯数据记录，序列化格式随持久化 entry 一起由 indexer 使用。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ScanOccurrence {
    /// `SCANNER_*` 诊断 code
    pub code: String,
    /// 出现位置：`source_file`（逻辑路径）、`node_id`（已知时）、`json_path`
    pub location: crate::output::Location,
    /// 这一处具体出了什么问题（解析失败时为失败原因原文）
    #[serde(default)]
    pub detail: Option<String>,
}

/// 扫描阶段的轻量诊断计数（PR1 落地，未识别容器键/重复组件 id）。
#[derive(Debug, Default, Clone)]
pub(crate) struct ScanDiagnostics {
    pub(crate) unrecognized_container_key: usize,
    pub(crate) duplicate_component_id: usize,
    /// M59-B3：本文件解析失败、未进候选图（图内容陈旧）。
    /// 不由 `scan_raw_counts` 产出——扫描能跑到这里说明已经解析成功了；
    /// 由 indexer 在解析阶段失败时直接构造。
    pub(crate) parse_failed: usize,
    /// 跨页引用解析不到 `.spg` 页面的次数（只在 `scan_page_reference_failures` 里产出）。
    pub(crate) unresolved_reference: usize,
    /// 本文件的图内容所依赖的页面与脚本（含文件不存在的），供增量扫描反查引用者。
    pub(crate) referenced_files: std::collections::BTreeSet<String>,
    pub(crate) sample_unrecognized_location: Option<crate::output::Location>,
    pub(crate) sample_duplicate_location: Option<crate::output::Location>,
    pub(crate) sample_parse_failed_location: Option<crate::output::Location>,
    pub(crate) sample_unresolved_reference_location: Option<crate::output::Location>,
    /// 解析失败的原因（serde/UTF-8 报错原文），随诊断 message 透出
    pub(crate) parse_failed_reason: Option<String>,
    /// 逐次出现的记录。新产出的诊断里，各 code 的记录数恒等于对应计数
    /// （由 `record_*` 同时维护）；旧库 entry 没有这个字段，反序列化为空。
    pub(crate) occurrences: Vec<ScanOccurrence>,
    /// 是否构造逐次记录。只要组件上下文的遍历（`collect_component_contexts`）
    /// 不消费记录，关掉它避免白分配；`scan_raw_counts` 打开。
    pub(crate) collect_occurrences: bool,
}

impl ScanDiagnostics {
    /// 打开逐次记录的构造；默认关闭，见 `collect_occurrences`。
    #[cfg(any(test, feature = "cli-local"))]
    pub(crate) fn collecting() -> Self {
        Self {
            collect_occurrences: true,
            ..Default::default()
        }
    }

    /// 记一次「未识别容器键 / 对象形态」：同时维护计数、首个样例与逐次记录。
    /// 位置与说明用闭包延迟构造，只在有消费者（样例或记录）时才分配。
    fn record_unrecognized(
        &mut self,
        location: impl FnOnce() -> crate::output::Location,
        detail: impl FnOnce() -> String,
    ) {
        self.unrecognized_container_key += 1;
        let need_sample = self.sample_unrecognized_location.is_none();
        if !need_sample && !self.collect_occurrences {
            return;
        }
        let location = location();
        if need_sample {
            self.sample_unrecognized_location = Some(location.clone());
        }
        if self.collect_occurrences {
            self.occurrences.push(ScanOccurrence {
                code: crate::diagnostics::CODE_SCANNER_UNRECOGNIZED_CONTAINER_KEY.to_string(),
                location,
                detail: Some(detail()),
            });
        }
    }

    /// 记一次「重复组件 id」：同时维护计数、首个样例与逐次记录（延迟构造同上）。
    fn record_duplicate(
        &mut self,
        location: impl FnOnce() -> crate::output::Location,
        detail: impl FnOnce() -> String,
    ) {
        self.duplicate_component_id += 1;
        let need_sample = self.sample_duplicate_location.is_none();
        if !need_sample && !self.collect_occurrences {
            return;
        }
        let location = location();
        if need_sample {
            self.sample_duplicate_location = Some(location.clone());
        }
        if self.collect_occurrences {
            self.occurrences.push(ScanOccurrence {
                code: crate::diagnostics::CODE_SCANNER_DUPLICATE_COMPONENT_ID.to_string(),
                location,
                detail: Some(detail()),
            });
        }
    }

    /// 记一次「跨页引用解析不到页面」：计数、首个样例与逐次记录同上。
    pub(super) fn record_unresolved_reference(
        &mut self,
        location: crate::output::Location,
        detail: String,
    ) {
        self.unresolved_reference += 1;
        if self.sample_unresolved_reference_location.is_none() {
            self.sample_unresolved_reference_location = Some(location.clone());
        }
        if self.collect_occurrences {
            self.occurrences.push(ScanOccurrence {
                code: crate::diagnostics::CODE_SCANNER_UNRESOLVED_REFERENCE.to_string(),
                location,
                detail: Some(detail),
            });
        }
    }

    /// 一个看板、报表或门户的诊断：没有落到具体对象上的引用，以及重复的组件 id。
    #[cfg(feature = "cli-local")]
    pub(crate) fn for_ui_document(document: &crate::ui_sources::UiDocument) -> Self {
        let mut diags = Self::collecting();
        let location = |json_path: &str| crate::output::Location {
            source_file: Some(document.path.clone()),
            node_id: Some(crate::ui_sources::ui_node_id(&document.path)),
            json_path: Some(json_path.to_string()),
        };
        for unresolved in &document.unresolved {
            diags.record_unresolved_reference(
                location(&unresolved.json_path),
                unresolved.detail.clone(),
            );
        }
        for json_path in &document.duplicate_components {
            diags.record_duplicate(
                || location(json_path),
                || "component id is already used on this page".to_string(),
            );
        }
        diags
    }

    /// 并入一个文件的脚本调用：没有落到函数的记诊断，查过的脚本记依赖。
    #[cfg(feature = "cli-local")]
    pub(crate) fn add_script_links(
        &mut self,
        logical_path: &str,
        links: &crate::scripts::ScriptLinks,
    ) {
        for call in &links.unresolved {
            let location = crate::output::Location {
                source_file: Some(logical_path.to_string()),
                node_id: Some(call.node_id.clone()),
                json_path: Some(call.property.to_string()),
            };
            self.record_unresolved_reference(location, call.detail.clone());
        }
        self.referenced_files
            .extend(links.consulted.iter().cloned());
    }

    /// 构造「一个文件解析失败」的诊断（由 indexer 在解析阶段失败时调用）。
    #[cfg(feature = "cli-local")]
    pub(crate) fn parse_failure(logical_path: &str, reason: &str) -> Self {
        let location = crate::output::Location {
            source_file: Some(logical_path.to_string()),
            node_id: None,
            json_path: None,
        };
        let reason = format!("{logical_path}: {reason}");
        Self {
            parse_failed: 1,
            sample_parse_failed_location: Some(location.clone()),
            parse_failed_reason: Some(reason.clone()),
            occurrences: vec![ScanOccurrence {
                code: crate::diagnostics::CODE_SCANNER_FILE_PARSE_FAILED.to_string(),
                location,
                detail: Some(reason),
            }],
            ..Default::default()
        }
    }

    /// 合并另一份计数（跨文件聚合；样本位置保留首个非空）。
    ///
    /// **不合并逐次记录**：聚合信封用不到它们，全库累加会让常驻内存随出现次数增长；
    /// 需要逐次记录的调用方走 `merge_scanner_occurrence_entries`。
    #[cfg(any(test, feature = "cli-local"))]
    pub(crate) fn merge(&mut self, other: &ScanDiagnostics) {
        self.unrecognized_container_key += other.unrecognized_container_key;
        self.duplicate_component_id += other.duplicate_component_id;
        self.parse_failed += other.parse_failed;
        self.unresolved_reference += other.unresolved_reference;
        if self.sample_unresolved_reference_location.is_none() {
            self.sample_unresolved_reference_location =
                other.sample_unresolved_reference_location.clone();
        }
        if self.sample_unrecognized_location.is_none() {
            self.sample_unrecognized_location = other.sample_unrecognized_location.clone();
        }
        if self.sample_duplicate_location.is_none() {
            self.sample_duplicate_location = other.sample_duplicate_location.clone();
        }
        if self.sample_parse_failed_location.is_none() {
            self.sample_parse_failed_location = other.sample_parse_failed_location.clone();
            self.parse_failed_reason = other.parse_failed_reason.clone();
        }
    }

    pub(crate) fn to_diagnostics(&self) -> Vec<crate::output::Diagnostic> {
        let mut out = Vec::new();
        if self.unrecognized_container_key > 0 {
            let loc = self
                .sample_unrecognized_location
                .clone()
                .unwrap_or_default();
            out.push(crate::diagnostics::envelope_diagnostic(
                crate::diagnostics::CODE_SCANNER_UNRECOGNIZED_CONTAINER_KEY,
                self.unrecognized_container_key,
                loc,
                format!(
                    "Scanner encountered {} unrecognized container keys",
                    self.unrecognized_container_key
                ),
            ));
        }
        if self.duplicate_component_id > 0 {
            let loc = self.sample_duplicate_location.clone().unwrap_or_default();
            out.push(crate::diagnostics::envelope_diagnostic(
                crate::diagnostics::CODE_SCANNER_DUPLICATE_COMPONENT_ID,
                self.duplicate_component_id,
                loc,
                format!(
                    "Scanner encountered {} duplicate component ids",
                    self.duplicate_component_id
                ),
            ));
        }
        if self.unresolved_reference > 0 {
            let loc = self
                .sample_unresolved_reference_location
                .clone()
                .unwrap_or_default();
            out.push(crate::diagnostics::envelope_diagnostic(
                crate::diagnostics::CODE_SCANNER_UNRESOLVED_REFERENCE,
                self.unresolved_reference,
                loc,
                format!(
                    "{} reference(s) to another page, table, field, component or script \
                     could not be fully resolved",
                    self.unresolved_reference
                ),
            ));
        }
        if self.parse_failed > 0 {
            let loc = self
                .sample_parse_failed_location
                .clone()
                .unwrap_or_default();
            // 消息里点名「图内容为上一次成功解析的结果」——读到这条的人需要知道
            // 这不是「没有数据」，而是「数据是旧的」。
            let reason = self
                .parse_failed_reason
                .clone()
                .unwrap_or_else(|| "unknown parse error".to_string());
            out.push(crate::diagnostics::envelope_diagnostic(
                crate::diagnostics::CODE_SCANNER_FILE_PARSE_FAILED,
                self.parse_failed,
                loc,
                format!(
                    "{} source file(s) failed to parse and were skipped; \
                     their graph content is the last successfully parsed version (stale). \
                     First failure: {}",
                    self.parse_failed, reason
                ),
            ));
        }
        out
    }
}

fn collect_component_contexts_inner_with_context_and_diagnostics(
    node: &serde_json::Value,
    json_path: &str,
    parent_id: Option<String>,
    inherited_context: Option<ComponentContext>,
    contexts: &mut std::collections::HashMap<String, ComponentContext>,
    diagnostics: &mut ScanDiagnostics,
) {
    let current_id = node
        .get("id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    // M58.3 复核返修 P1-7：组件身份判定对齐 superpage 提取侧口径——id 与 type
    // 同时为非空字符串才是组件。id 有、type 无/空的对象不是组件：不注册组件
    // 上下文（否则 pass2 会向不存在的 comp 节点建 comp→comp Contains，被存储层
    // 静默丢弃，且 SpgComponent.parent_id 与 ctx.parent_id 两个事实源互相矛盾），
    // 其子组件的 parent_id 透传祖父（与 extract_components 的透传一致）；同时按
    // 「对象形态未识别」计入 SCANNER_UNRECOGNIZED_CONTAINER_KEY 安全网（spec 中
    // 该 code 的定义覆盖容器子键/对象形态未识别），不允许继续静默
    let has_type = node
        .get("type")
        .and_then(|v| v.as_str())
        .is_some_and(|s| !s.is_empty());
    let is_component = current_id.is_some() && has_type;
    if current_id.is_some() && !has_type {
        diagnostics.record_unrecognized(
            || crate::output::Location {
                source_file: None,
                node_id: current_id.clone(),
                json_path: Some(json_path.to_string()),
            },
            || "object has an id but no type, so it is not treated as a component".to_string(),
        );
    }

    let source = node.get("source").and_then(json_scalar_to_string);
    let data_set = node.get("dataSet").and_then(json_scalar_to_string);
    let own_context = if source.is_some() || data_set.is_some() {
        current_id.as_ref().map(|id| ComponentContext {
            json_path: json_path.to_string(),
            parent_id: parent_id.clone(),
            source: source.clone(),
            data_set: data_set.clone(),
            inherited_data_context_component_id: Some(id.clone()),
            inherited_data_context_json_path: Some(json_path.to_string()),
            inherited_data_context_source: source.clone(),
            inherited_data_context_data_set: data_set.clone(),
        })
    } else {
        None
    };
    let active_context = own_context.or(inherited_context);

    if is_component && let Some(id) = &current_id {
        if contexts.contains_key(id) {
            diagnostics.record_duplicate(
                || crate::output::Location {
                    source_file: None,
                    node_id: Some(id.clone()),
                    json_path: Some(json_path.to_string()),
                },
                || "component id was already seen earlier on this page".to_string(),
            );
        }
        contexts.insert(
            id.clone(),
            ComponentContext {
                json_path: json_path.to_string(),
                parent_id: parent_id.clone(),
                source: source.clone(),
                data_set: data_set.clone(),
                inherited_data_context_component_id: active_context
                    .as_ref()
                    .and_then(|ctx| ctx.inherited_data_context_component_id.clone()),
                inherited_data_context_json_path: active_context
                    .as_ref()
                    .and_then(|ctx| ctx.inherited_data_context_json_path.clone()),
                inherited_data_context_source: active_context
                    .as_ref()
                    .and_then(|ctx| ctx.inherited_data_context_source.clone()),
                inherited_data_context_data_set: active_context
                    .as_ref()
                    .and_then(|ctx| ctx.inherited_data_context_data_set.clone()),
            },
        );
    }

    // 组件身份成立时子组件的父为当前节点；非组件节点（无 id，或 id 有 type 无）
    // 透传祖父 parent_id——与 superpage 提取侧 extract_components 对 id/type
    // 缺失节点的 parent_id 透传保持同口径，消除两个 parent 事实源的矛盾
    let child_parent = if is_component {
        current_id.clone()
    } else {
        parent_id.clone()
    };
    for child_key in ["components", "panels", "steps", "comps"] {
        if let Some(children) = node.get(child_key).and_then(|v| v.as_array()) {
            for (idx, child) in children.iter().enumerate() {
                let child_path = format!("{}.{}[{}]", json_path, child_key, idx);
                collect_component_contexts_inner_with_context_and_diagnostics(
                    child,
                    &child_path,
                    child_parent.clone(),
                    active_context.clone(),
                    contexts,
                    diagnostics,
                );
            }
        }
    }
    // 白名单路径之外的未知子键（M58.3 F1 形态感知递归）：
    // - 排除列表键：已知非组件，不递归也不计数（排除优先于形态判定）；
    // - 形态吻合（非空数组且每个元素都带字符串 id+type）：子组件数组，递归遍历，不计数；
    // - 混合形态（含对象但不满足组件形态）：整体判非组件，计入 SCANNER_UNRECOGNIZED_CONTAINER_KEY。
    if let Some(obj) = node.as_object() {
        for (key, value) in obj {
            if crate::superpage::NON_COMPONENT_CONTAINER_KEYS.contains(&key.as_str())
                || ["components", "panels", "steps", "comps", "id", "type"].contains(&key.as_str())
                // 传给内嵌页面的参数、上传附带写入的列：都不是组件，由各自的读取代码处理
                || ["params", "moreFields"].contains(&key.as_str())
            {
                continue;
            }
            let Some(arr) = value.as_array() else {
                continue;
            };
            if arr.is_empty() {
                continue;
            }
            if crate::superpage::is_component_array(value) {
                for (idx, child) in arr.iter().enumerate() {
                    let child_path = format!("{}.{}[{}]", json_path, key, idx);
                    collect_component_contexts_inner_with_context_and_diagnostics(
                        child,
                        &child_path,
                        child_parent.clone(),
                        active_context.clone(),
                        contexts,
                        diagnostics,
                    );
                }
                continue;
            }
            let has_object = arr.iter().any(|item| item.is_object());
            if has_object {
                diagnostics.record_unrecognized(
                    || crate::output::Location {
                        source_file: None,
                        node_id: current_id.clone(),
                        json_path: Some(format!("{}.{}", json_path, key)),
                    },
                    || {
                        format!(
                            "array under key '{key}' mixes objects that are not components, so it was skipped"
                        )
                    },
                );
            }
        }
    }
}

/// 识别 `${FIELD}` 这种由数据容器上下文补全的裸字段引用
fn extract_single_bare_symbol(raw_expr: &str) -> Option<String> {
    let trimmed = raw_expr.trim();
    let inner = trimmed
        .strip_prefix("${")
        .and_then(|s| s.strip_suffix('}'))?
        .trim();
    if inner.is_empty() || inner.contains('.') {
        return None;
    }
    if inner.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        Some(inner.to_string())
    } else {
        None
    }
}

/// 确保模型与字段节点存在并建立 Contains 关系；`field` 是字段的 id 与名称。
///
/// 裸 `${modelN}` 只有模型级语义，没有字段，不造 `field:modelN.` 这样的节点。
fn ensure_model_field(
    graph: &mut dyn GraphWriteStore,
    path: &str,
    (model_id, model_name): (&str, &str),
    field: Option<(&str, &str)>,
    contains: bool,
) -> Result<()> {
    add_identified_node(
        graph,
        model_id.to_string(),
        NodeType::Model,
        path.to_string(),
        model_name.to_string(),
        None,
    )?;
    let Some((field_id, field_name)) = field else {
        return Ok(());
    };
    add_identified_node(
        graph,
        field_id.to_string(),
        NodeType::Field,
        path.to_string(),
        field_name.to_string(),
        None,
    )?;
    if contains {
        add_edge_with_meta(graph, model_id, field_id, EdgeType::Contains, None, None)?;
    }
    Ok(())
}

/// 模型字段引用的 field_path 文案：字段名为空时只写模型名，避免 `modelN.` 尾点。
fn model_field_path(model: &str, field: &str) -> String {
    if field.is_empty() {
        model.to_string()
    } else {
        format!("{}.{}", model, field)
    }
}

fn array_items<'v>(
    value: &'v serde_json::Value,
    key: &str,
) -> impl Iterator<Item = &'v serde_json::Value> + use<'v> {
    let items = value.get(key).and_then(|items| items.as_array());
    items.into_iter().flatten()
}

/// 页面数据源的自定义字段；引用时写 `dbfield`，也可以写业务名。
fn custom_fields(page: &serde_json::Value) -> HashSet<(&str, &str)> {
    let mut names = HashSet::new();
    for source in array_items(page, "sources") {
        let Some(id) = source.get("id").and_then(|id| id.as_str()) else {
            continue;
        };
        for field in array_items(source, "customFields") {
            for key in ["dbfield", "name"] {
                if let Some(name) = field.get(key).and_then(|name| name.as_str()) {
                    names.insert((id, name));
                }
            }
        }
    }
    names
}

/// 一处模型引用涉及的节点：页面里的模型，以及它背后的物理表。
struct ReferencedNodes {
    model_id: String,
    /// 只写了模型名、没有字段时为空。
    field_id: Option<String>,
    physical: Option<PhysicalNodes>,
}

struct PhysicalNodes {
    table: String,
    model_id: String,
    field_id: Option<String>,
}

/// 确保一处模型引用涉及的节点都存在，并把局部字段与物理表字段用别名边连起来。
fn ensure_referenced_nodes(
    graph: &mut dyn GraphWriteStore,
    model: &str,
    field: &str,
    writing: bool,
    scope: &PageScope<'_>,
) -> Result<ReferencedNodes> {
    // 自定义公式、参数和筛选条件也从这里入图。统一解析原始写法，避免同时建立
    // 以显示名命名的悬空列和以 dbfield 命名的真实列。
    let column = scope.column(model, field, writing);
    let model_path = scope.model_path(model);
    let model_id = scope.model_id(model)?;
    let field_id = match column {
        "" => None,
        column => Some(scope.field_id(model, column)?),
    };
    let local_field = field_id.as_deref().map(|id| (id, column));
    ensure_model_field(graph, &model_path, (&model_id, model), local_field, true)?;
    let mut nodes = ReferencedNodes {
        model_id,
        field_id,
        physical: None,
    };
    // 即便与局部 source 同名，物理表也是另一个实体，必须各写各的节点。
    let Some(table) = scope.physical_table(model)? else {
        return Ok(nodes);
    };
    let table_id = table.node_id();
    if nodes.model_id == table_id {
        return Ok(nodes);
    }
    let in_table = scope.is_table_column(model, column);
    let table_field = in_table.then(|| table.field_node_id(column));
    let table_path = if scope.enabled {
        &table.path
    } else {
        &model_path
    };
    ensure_model_field(
        graph,
        table_path,
        (&table_id, &table.name),
        table_field.as_deref().map(|id| (id, column)),
        // 列属于哪张表由表文件自己说明；页面再写一遍，同一事实在图里就会重复几十次。
        // `*` 不是表文件里的列，只有页面能说明它。
        !scope.enabled || column == "*",
    )?;
    if let (Some(local), Some(physical)) = (&nodes.field_id, &table_field) {
        add_edge_with_meta(
            graph,
            local,
            physical,
            EdgeType::FieldAlias,
            Some(model_field_path(model, column)),
            None,
        )?;
    }
    nodes.physical = Some(PhysicalNodes {
        table: table.name,
        model_id: table_id,
        field_id: table_field,
    });
    Ok(nodes)
}

/// 从 `from_id` 连到一处模型引用的模型与字段；局部模型和物理表各连一份。
///
/// `edge_type` 用于模型，`field_edge_type` 用于字段。
fn link_model_reference(
    graph: &mut dyn GraphWriteStore,
    from_id: &str,
    model: &str,
    field: &str,
    (edge_type, field_edge_type): (EdgeType, EdgeType),
    edge_meta: &serde_json::Value,
    scope: &PageScope<'_>,
) -> Result<()> {
    if scope.rejects(model) {
        return Ok(());
    }
    let writing = field_edge_type == EdgeType::FieldWrite;
    let nodes = ensure_referenced_nodes(graph, model, field, writing, scope)?;
    let mut link = |to: &str, edge_type: &EdgeType, name: &str| {
        add_edge_with_meta(
            graph,
            from_id,
            to,
            edge_type.clone(),
            Some(model_field_path(name, field)),
            Some(edge_meta.clone()),
        )
    };
    link(&nodes.model_id, &edge_type, model)?;
    if let Some(field_id) = &nodes.field_id {
        link(field_id, &field_edge_type, model)?;
    }
    if let Some(physical) = &nodes.physical {
        link(&physical.model_id, &edge_type, &physical.table)?;
        if let Some(field_id) = &physical.field_id {
            link(field_id, &field_edge_type, &physical.table)?;
        }
    }
    Ok(())
}

/// 添加从 from_id 读取 model.field 的关系边。
fn add_model_read_with_scope(
    graph: &mut dyn GraphWriteStore,
    from_id: &str,
    model: &str,
    field: &str,
    edge_meta: serde_json::Value,
    edge_type: EdgeType,
    scope: &PageScope<'_>,
) -> Result<()> {
    let edge_types = (edge_type.clone(), edge_type);
    link_model_reference(graph, from_id, model, field, edge_types, &edge_meta, scope)
}

/// 普通输入的列绑定和旧全局图沿用相同的元数据契约。
fn link_submit_field(
    graph: &mut dyn GraphWriteStore,
    owner: &str,
    component: &str,
    model: &str,
    field: &str,
    scope: &PageScope<'_>,
) -> Result<()> {
    let meta = serde_json::json!({
        "reason": format!("Component '{component}' binds submitField to model '{model}'"),
        "actor_kind": "component",
        "actor_id": component,
        "operation": "Writes",
        "target_model": model,
        "target_field": field,
        "source_expr": format!("{model}.{field}"),
    });
    add_model_write_with_scope(graph, owner, model, field, EdgeType::Writes, meta, scope)
}

/// 添加从 from_id 写入 model.field 的关系边。
fn add_model_write_with_scope(
    graph: &mut dyn GraphWriteStore,
    from_id: &str,
    model: &str,
    field: &str,
    edge_type: EdgeType,
    edge_meta: serde_json::Value,
    scope: &PageScope<'_>,
) -> Result<()> {
    let edge_types = (edge_type, EdgeType::FieldWrite);
    link_model_reference(graph, from_id, model, field, edge_types, &edge_meta, scope)
}

/// 参数身份取所属页面的完整路径；赋值、读取和跨页传参指向同一节点。
/// 节点只描述使用到的参数，不代表源文件声明了该参数。
fn add_page_param(graph: &mut dyn GraphWriteStore, page_path: &str, name: &str) -> Result<String> {
    let id = crate::graph_identity::page_local_node_id(
        crate::graph_identity::NodeIdKind::Param,
        page_path,
        name,
    )?;
    add_node(
        graph,
        id.clone(),
        NodeType::Field,
        page_path.replace('\\', "/"),
        name.to_string(),
        Some(serde_json::json!({"kind": "param"})),
    )?;
    Ok(id)
}

/// 本页自己用到的参数。表达式和动作按内部 id（`param1`）写，别的页面打开本页时按参数名传值；
/// 节点统一用参数名，两边才能落到同一个节点。内部 id 记在 `param_id`。
fn add_own_param(
    graph: &mut dyn GraphWriteStore,
    scope: &PageScope<'_>,
    id: &str,
) -> Result<String> {
    let declared = scope
        .params
        .get(id)
        .filter(|param| scope.enabled && !param.name.is_empty());
    let Some(param) = declared else {
        return add_page_param(graph, scope.page, id);
    };
    let node_id = crate::graph_identity::page_local_node_id(
        crate::graph_identity::NodeIdKind::Param,
        scope.page,
        &param.name,
    )?;
    let mut meta = serde_json::json!({"kind": "param", "param_id": param.id, "declared": true});
    let texts = [
        ("description", &param.desc),
        ("defaultValue", &param.default_value),
    ];
    for (key, text) in texts {
        if let Some(text) = text.as_ref().filter(|text| !text.is_empty()) {
            meta[key] = serde_json::json!(text);
        }
    }
    add_node(
        graph,
        node_id.clone(),
        NodeType::Field,
        scope.page.to_string(),
        param.name.clone(),
        Some(meta),
    )?;
    Ok(node_id)
}

/// 兼容旧签名：按旧全局身份建图（无页面局部 id），保持既有测试与 CLI 行为。
pub fn process_spg_file_from_value(
    graph: &mut dyn GraphWriteStore,
    rel_path: &str,
    raw_value: serde_json::Value,
) -> Result<Vec<String>> {
    process_spg_file_from_value_with_identity(
        graph,
        rel_path,
        raw_value,
        PageIdentityMode::LegacyGlobal,
    )
}

/// 按指定身份模式处理一个 SPG 文件。
///
/// M59-2：启用页面局部身份时，模型/字段**在建节点之前**就带上页面段，与物理
/// 表区分开。身份必须早于任何有损合并（同一 id 的 upsert 覆盖 path/meta），
/// 否则局部 source 与同名物理表会塌成一个节点，之后再无法分辨。
pub fn process_spg_file_from_value_with_identity(
    graph: &mut dyn GraphWriteStore,
    rel_path: &str,
    raw_value: serde_json::Value,
    identity_mode: PageIdentityMode<'_>,
) -> Result<Vec<String>> {
    process_spg_file_with_schema(
        graph,
        rel_path,
        raw_value,
        identity_mode,
        crate::graph_schema::schema(),
    )
}

/// 同 [`process_spg_file_from_value_with_identity`]，但写入校验对照指定的契约表。
///
/// 生产路径固定用 [`crate::graph_schema::schema`]；这个入口存在是为了让测试能用「少一行 /
/// 多一个必需键」的表对**整条扫描路径**验证每类违规都被拒收，而不是只测守卫本身。
///
/// L0 写入校验：本文件写出的每个节点和边先过 [`SchemaGuard`]，违规即返回错误
/// （含文件、节点或边、原因），不转发给存储。
pub fn process_spg_file_with_schema(
    graph: &mut dyn GraphWriteStore,
    rel_path: &str,
    raw_value: serde_json::Value,
    identity_mode: PageIdentityMode<'_>,
    schema: &crate::graph_schema::GraphSchema,
) -> Result<Vec<String>> {
    process_spg_file_in_catalog(graph, rel_path, raw_value, identity_mode, schema, None)
}

/// 同 [`process_spg_file_with_schema`]，另给出本次扫描发现的页面集合 `catalog`。
///
/// 给了集合时，路径解析正确但目标文件不在集合里的跨页引用不建边、不造 Page 节点
/// （诊断见 [`scan_page_reference_failures`]）；`None` 表示调用方没有文件集合（单文件处理），
/// 不检查目标存在性。项目扫描一律传集合。
pub fn process_spg_file_in_catalog(
    graph: &mut dyn GraphWriteStore,
    rel_path: &str,
    raw_value: serde_json::Value,
    identity_mode: PageIdentityMode<'_>,
    schema: &crate::graph_schema::GraphSchema,
    catalog: Option<&PageCatalog>,
) -> Result<Vec<String>> {
    let meta = parse_page(raw_value, identity_mode)?;
    process_parsed_page(graph, rel_path, meta, identity_mode, schema, catalog, None)
}

/// 脚本、诊断和写图共用编号后的同一页。诊断另取编号前的原文核对自定义字段。
pub(super) fn process_parsed_page(
    graph: &mut dyn GraphWriteStore,
    rel_path: &str,
    meta: crate::superpage::SuperPageMetadata,
    identity_mode: PageIdentityMode<'_>,
    schema: &crate::graph_schema::GraphSchema,
    catalog: Option<&PageCatalog>,
    diagnostics: Option<(&serde_json::Value, &mut ScanDiagnostics)>,
) -> Result<Vec<String>> {
    let mut guard = SchemaGuard::with_schema(graph, schema, rel_path);
    let graph: &mut dyn GraphWriteStore = &mut guard;
    let component_contexts = collect_component_contexts(&meta.raw);
    let mut node_ids = std::collections::HashSet::new();

    // Build model_id -> path mapping from page sources for accurate model references
    let source_path_map: std::collections::HashMap<String, String> = meta
        .sources
        .iter()
        .filter_map(|s| {
            let path = s.path.clone()?;
            Some((s.id.clone(), path))
        })
        .collect();

    let page_name = Path::new(rel_path)
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "unknown".to_string());

    // M59-2：在建任何 model/field 之前先定作用域。局部模型集合 = 页面 sources
    // 里声明的 source id（dataflow/dwtable/filter 等页面局部实体）；物理表由
    // source.path 指向的文件标识，即便与某个 source id 同名也是另一个实体。
    let page_key = crate::graph_identity::normalize_project_path(&rel_path.replace('\\', "/"))
        .with_context(|| format!("invalid page path for {rel_path}"))?;
    let local_models: HashSet<String> = meta
        .sources
        .iter()
        .map(|source| source.id.clone())
        .collect();
    let mut sources = PageSources::resolve(&page_key, &meta, identity_mode)?;
    let custom_fields = custom_fields(&meta.raw);
    let mut references = if identity_mode.page_local() {
        crate::superpage::references::page_references_with_fields(&meta, &|source, field| {
            sources
                .fields_of(source)
                .is_some_and(|fields| fields.submit_column(field).is_some())
                || custom_fields.contains(&(source, field))
        })
    } else {
        Default::default()
    };
    sources.bind_component_fields(&mut references, &custom_fields);
    sources.resolve_references(&page_key, &meta, &references, identity_mode)?;
    // 按原始引用位置报告，随后才为复制同名列的动作展开隐式列。
    if let Some((raw, counts)) = diagnostics {
        scan_page_reference_failures(
            &meta,
            rel_path,
            catalog,
            &references,
            Some((raw, &sources, identity_mode.tables())),
            counts,
        )?;
    }
    references.expand_copies(|id| sources.fields_of(id));
    let scope = PageScope {
        page: &page_key,
        local_models: &local_models,
        sources: &sources,
        source_paths: &source_path_map,
        custom_fields,
        params: meta.params.iter().map(|p| (p.id.as_str(), p)).collect(),
        enabled: identity_mode.page_local(),
    };

    // Use normalized relative path for unique page_id to avoid collisions
    let page_id = format!("page:{}", rel_path.replace("\\", "/"));
    add_node(
        graph,
        page_id.clone(),
        NodeType::Page,
        rel_path.to_string(),
        page_name.clone(),
        None,
    )?;
    node_ids.insert(page_id.clone());

    // Process embedded DataFlow models in sources
    for source in &meta.sources {
        if source.model_type.as_deref() != Some("dataflow") {
            continue;
        }
        let Some(content) = &source.content else {
            continue;
        };
        let model_name = &source.id;
        // 页面局部实体：身份在建节点前确定，不能先按全局 id 写再事后转换
        let model_id = scope.model_id(model_name)?;

        scope.add_node(
            graph,
            &model_id,
            NodeType::Model,
            rel_path.to_string(),
            model_name.clone(),
            Some(serde_json::json!({"modelType": "DataFlow", "embeddedIn": page_name})),
        )?;
        if !node_ids.contains(&model_id) {
            node_ids.insert(model_id.clone());
        }

        // Extract dimensions and measures as fields
        let content = &crate::tbl_single::with_all_fields(content.clone());
        for (column, definition) in columns(content, identity_mode.tables()) {
            let name = definition
                .get("name")
                .and_then(|name| name.as_str())
                .filter(|name| !name.is_empty());
            let field_id = scope.field_id(model_name, &column)?;
            scope.add_node(
                graph,
                &field_id,
                NodeType::Field,
                rel_path.to_string(),
                name.unwrap_or(&column).to_string(),
                Some(definition.clone()),
            )?;
            add_edge_with_meta(graph, &model_id, &field_id, EdgeType::Contains, None, None)?;
            node_ids.insert(field_id);
        }

        // Extract dataFlow input sources (external tables referenced by ModelTable nodes)
        for (reference, table) in sources
            .flow(model_name)
            .iter()
            .flat_map(|flow| &flow.inputs)
        {
            let table_id = table.node_id();
            let table_path = match identity_mode {
                PageIdentityMode::InProject(_) => &table.path,
                PageIdentityMode::LegacyGlobal => reference,
            };
            scope.add_node(
                graph,
                &table_id,
                NodeType::Model,
                table_path.clone(),
                table.name.clone(),
                None,
            )?;
            add_edge_with_meta(
                graph,
                &model_id,
                &table_id,
                EdgeType::DataflowInput,
                Some(reference.clone()),
                None,
            )?;
        }
        if let (true, Some(flow)) = (scope.enabled, sources.flow(model_name)) {
            let own = ModelTarget::embedded(&page_key, model_name, identity_mode.tables())?;
            node_ids.extend(super::flow::write_flow_logic(graph, &own, &flow.logic)?);
        }
    }

    // 旧图保持原来的内容
    let settings = scope
        .enabled
        .then(|| settings::PageSettings::new(&meta.raw));
    let submit_fields = SubmitFields::new(&meta, &references, settings.as_ref());

    let mut expr_map: std::collections::HashMap<&str, Vec<&crate::superpage::ComponentExpr>> =
        std::collections::HashMap::new();
    for expr in &meta.expressions {
        expr_map.entry(&expr.component_id).or_default().push(expr);
    }
    let page_names = &submit_fields.names;
    // 显式动作与引用收集必须落在同一个实例。编号只用于存储，不能反向当作声明。
    let action_target = |text| {
        let id = String::as_str(text);
        if scope.enabled {
            page_names.component(id)
        } else {
            Some(id)
        }
    };
    let is_part = |id: &str, property: &str| {
        let part = property.split('.').next().unwrap_or(property);
        let owner = page_names.component(id);
        owner.is_some_and(|owner| page_names.part(owner, part).is_some())
    };
    // 页面 param 集合（M58.3 复核返修 P1-6）：裸 `${paramN}` 是参数引用而非数据
    // 上下文字段，不得落入下方「裸字段 + 继承 dataSet」的 Reads 建边分支
    let param_id_set: std::collections::HashSet<&str> =
        meta.params.iter().map(|p| p.id.as_str()).collect();
    // 组件处理拆成两遍：第一遍先为 meta.components 中所有组件注册节点，
    // 第二遍再建边。原因：GraphWriteStore 在边任一端点节点尚不存在时会静默
    // 丢弃该边（见 graph_redb.rs / memory_graph_store.rs 的 add_edge 实现）；
    // 若表达式引用的目标组件在数组中排在引用方之后（前向引用），单遍顺序
    // 处理会让 comp→comp DependsOn / Contains 边被无声丢失。先全量注册节点
    // 可消除这一顺序依赖。
    //
    // 第一遍：注册全部组件节点（节点 meta 内容与拆分前完全一致）。
    for comp in &meta.components {
        let comp_id = format!("comp:{}|{}", rel_path.replace("\\", "/"), comp.id);
        let ctx = component_contexts.get(&comp.id);
        let mut comp_meta = serde_json::json!({
            "component_type": comp.component_type,
            "properties": comp.properties,
        });
        if let Some(ctx) = ctx
            && let Some(obj) = comp_meta.as_object_mut()
        {
            obj.insert("json_path".to_string(), serde_json::json!(ctx.json_path));
            if let Some(parent_id) = &ctx.parent_id {
                obj.insert("parent_id".to_string(), serde_json::json!(parent_id));
            }
            if let Some(source) = &ctx.source {
                obj.insert("source".to_string(), serde_json::json!(source));
            }
            if let Some(data_set) = &ctx.data_set {
                obj.insert("dataSet".to_string(), serde_json::json!(data_set));
            }
            if let Some(context_component_id) = &ctx.inherited_data_context_component_id {
                obj.insert(
                    "data_context_component_id".to_string(),
                    serde_json::json!(context_component_id),
                );
            }
            if let Some(context_json_path) = &ctx.inherited_data_context_json_path {
                obj.insert(
                    "data_context_json_path".to_string(),
                    serde_json::json!(context_json_path),
                );
            }
            if let Some(context_source) = &ctx.inherited_data_context_source {
                obj.insert(
                    "data_context_source".to_string(),
                    serde_json::json!(context_source),
                );
            }
            if let Some(context_data_set) = &ctx.inherited_data_context_data_set {
                obj.insert(
                    "data_context_dataSet".to_string(),
                    serde_json::json!(context_data_set),
                );
            }
        }
        if let Some(settings) = &settings {
            settings.describe_component(&comp.id, &mut comp_meta);
        }
        add_node(
            graph,
            comp_id.clone(),
            NodeType::Component,
            rel_path.to_string(),
            comp.id.clone(),
            Some(comp_meta),
        )?;
        node_ids.insert(comp_id.clone());
    }

    // 第二遍：建 page→comp / comp→comp Contains 边，并处理表达式引用建边。
    // 此时所有组件节点均已注册，前向引用的目标节点必定存在，不会再丢边。
    for comp in &meta.components {
        let comp_id = format!("comp:{}|{}", rel_path.replace("\\", "/"), comp.id);
        let ctx = component_contexts.get(&comp.id);
        add_edge_with_meta(graph, &page_id, &comp_id, EdgeType::Contains, None, None)?;
        // comp→comp Contains：父组件取自组件上下文（说明 A：每个嵌套组件恰好一个
        // Component 父；page→comp 边保留）。白名单嵌套与形态感知递归新发现的组件
        // 走同一条建边路径。
        if let Some(ctx) = ctx
            && let Some(parent_id) = &ctx.parent_id
        {
            let parent_comp_id = format!("comp:{}|{}", rel_path.replace("\\", "/"), parent_id);
            add_edge_with_meta(
                graph,
                &parent_comp_id,
                &comp_id,
                EdgeType::Contains,
                None,
                None,
            )?;
        }

        // 项目图里组件表达式的引用全部由 `link_references` 解释；这里只服务旧图
        if !scope.enabled
            && let Some(exprs) = expr_map.get(comp.id.as_str())
        {
            for expr in exprs {
                if expr.field == "value"
                    && let Some(bare_symbol) = extract_single_bare_symbol(&expr.raw_expr)
                    && !source_path_map.contains_key(bare_symbol.as_str())
                    && !page_names.has_instance(bare_symbol.as_str())
                    && !param_id_set.contains(bare_symbol.as_str())
                    && let Some(ctx) = ctx
                    && let Some(data_set) = &ctx.inherited_data_context_data_set
                {
                    let edge_meta = serde_json::json!({
                        "reason": format!(
                            "Component '{}' reads bare field '{}' from inherited dataSet '{}'",
                            comp.id, bare_symbol, data_set
                        ),
                        "actor_kind": "component",
                        "actor_id": comp.id,
                        "operation": "Reads",
                        "source_expr": expr.raw_expr,
                        "source_field": expr.field,
                        "json_path": format!("{}.{}", ctx.json_path, expr.field),
                        "bare_symbol": bare_symbol,
                        "resolution": "inherited_container_data_context",
                        "target_model": data_set,
                        "target_field": bare_symbol,
                        "target_model_path": scope.table_path(data_set)?,
                        "data_context_component_id": ctx.inherited_data_context_component_id.as_deref(),
                        "data_context_json_path": ctx.inherited_data_context_json_path.as_deref(),
                        "data_context_source": ctx.inherited_data_context_source.as_deref(),
                        "data_context_dataSet": data_set,
                    });
                    add_model_read_with_scope(
                        graph,
                        &comp_id,
                        data_set,
                        &bare_symbol,
                        edge_meta,
                        EdgeType::Reads,
                        &scope,
                    )?;
                }
                for ref_type in &expr.refs {
                    match ref_type {
                        crate::superpage::RefType::ModelField(model, field) => {
                            let edge_meta = serde_json::json!({
                                "reason": format!("Component '{}' reads from model '{}'", comp.id, model),
                                "actor_kind": "component",
                                "actor_id": comp.id,
                                "operation": "Reads",
                                "target_model": model,
                                "target_field": field,
                                "source_expr": expr.raw_expr,
                                "source_field": expr.field,
                                "json_path": ctx.map(|c| format!("{}.{}", c.json_path, expr.field)),
                            });
                            add_model_read_with_scope(
                                graph,
                                &comp_id,
                                model,
                                field,
                                edge_meta,
                                EdgeType::Reads,
                                &scope,
                            )?;
                        }
                        crate::superpage::RefType::ComponentValue(target_id, _) => {
                            let target_comp_id =
                                format!("comp:{}|{}", rel_path.replace(r"\", "/"), target_id);
                            let edge_meta = serde_json::json!({
                                "reason": format!(
                                    "Component '{}' depends on component '{}' via field '{}'",
                                    comp.id, target_id, expr.field
                                ),
                                "actor_kind": "component",
                                "actor_id": comp.id,
                                "operation": "DependsOn",
                                "target_component": target_id,
                                "source_expr": expr.raw_expr,
                                "source_field": expr.field,
                                "source_file": rel_path,
                                "json_path": ctx.map(|context| format!("{}.{}", context.json_path, expr.field)),
                            });
                            add_edge_with_meta(
                                graph,
                                &comp_id,
                                &target_comp_id,
                                EdgeType::DependsOn,
                                Some(format!("comp:{}.value", target_id)),
                                Some(edge_meta),
                            )?;
                        }
                        crate::superpage::RefType::ComponentProperty(target_id, property) => {
                            // `list1.column1.value` 指的是列，由 link_references 连到列上
                            if scope.enabled && is_part(target_id, property) {
                                continue;
                            }
                            // 说明 D：与 dependency.rs 的语义对齐——ComponentProperty 与
                            // ComponentValue 一样建 comp→comp DependsOn 边，并带属性名。
                            // 不变式：parse 层（superpage/mod.rs resolve_ref_type /
                            // resolve_ref_token）保证 ComponentProperty 的 property 永不为空；
                            // 裸 `${id}` 全组件引用已归一为 ComponentValue（见上方分支），
                            // 此处直接按 comp:id.prop 生成 field_path。
                            let target_comp_id =
                                format!("comp:{}|{}", rel_path.replace(r"\", "/"), target_id);
                            let field_path = format!("comp:{}.{}", target_id, property);
                            let edge_meta = serde_json::json!({
                                "reason": format!(
                                    "Component '{}' depends on component '{}' property '{}' via field '{}'",
                                    comp.id, target_id, property, expr.field
                                ),
                                "actor_kind": "component",
                                "actor_id": comp.id,
                                "operation": "DependsOn",
                                "target_component": target_id,
                                "target_property": property,
                                "source_expr": expr.raw_expr,
                                "source_field": expr.field,
                                "source_file": rel_path,
                                "json_path": ctx.map(|context| format!("{}.{}", context.json_path, expr.field)),
                            });
                            add_edge_with_meta(
                                graph,
                                &comp_id,
                                &target_comp_id,
                                EdgeType::DependsOn,
                                Some(field_path),
                                Some(edge_meta),
                            )?;
                        }
                        crate::superpage::RefType::Param(param_name) => {
                            let param_id = add_own_param(graph, &scope, param_name)?;
                            let edge_meta = serde_json::json!({
                                "reason": format!(
                                    "Component '{}' depends on param '{}' via field '{}'",
                                    comp.id, param_name, expr.field
                                ),
                                "actor_kind": "component",
                                "actor_id": comp.id,
                                "operation": "DependsOn",
                                "target_param": param_name,
                                "source_expr": expr.raw_expr,
                                "source_field": expr.field,
                            });
                            add_edge_with_meta(
                                graph,
                                &comp_id,
                                &param_id,
                                EdgeType::DependsOn,
                                Some(format!("param:{}", param_name)),
                                Some(edge_meta),
                            )?;
                        }
                        crate::superpage::RefType::UserProperty(prop) => {
                            let user_id = format!("user:{}", prop);
                            add_node(
                                graph,
                                user_id.clone(),
                                NodeType::Field,
                                "system".to_string(),
                                format!("$user.{}", prop),
                                Some(serde_json::json!({"kind": "user_property"})),
                            )?;
                            let edge_meta = serde_json::json!({
                                "reason": format!(
                                    "Component '{}' depends on user property '$user.{}' via field '{}'",
                                    comp.id, prop, expr.field
                                ),
                                "actor_kind": "component",
                                "actor_id": comp.id,
                                "operation": "DependsOn",
                                "target_user_property": prop,
                                "source_expr": expr.raw_expr,
                                "source_field": expr.field,
                            });
                            add_edge_with_meta(
                                graph,
                                &comp_id,
                                &user_id,
                                EdgeType::DependsOn,
                                Some(format!("$user.{}", prop)),
                                Some(edge_meta),
                            )?;
                        }
                        crate::superpage::RefType::SystemVar(var_name) => {
                            let sys_id = format!("system:{}", var_name);
                            add_node(
                                graph,
                                sys_id.clone(),
                                NodeType::Field,
                                "system".to_string(),
                                format!("${}", var_name),
                                Some(serde_json::json!({"kind": "system_var"})),
                            )?;
                            let edge_meta = serde_json::json!({
                                "reason": format!(
                                    "Component '{}' depends on system variable '${}' via field '{}'",
                                    comp.id, var_name, expr.field
                                ),
                                "actor_kind": "component",
                                "actor_id": comp.id,
                                "operation": "DependsOn",
                                "target_system_var": var_name,
                                "source_expr": expr.raw_expr,
                                "source_field": expr.field,
                            });
                            add_edge_with_meta(
                                graph,
                                &comp_id,
                                &sys_id,
                                EdgeType::DependsOn,
                                Some(format!("${}", var_name)),
                                Some(edge_meta),
                            )?;
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    // 项目图的表单绑定和其他组件写入统一从引用表取。旧全局图仍读取原有完整字段名。
    if !scope.enabled {
        for comp in &meta.components {
            if let Some(field) = comp.properties.get("submitField")
                && let Some((model, column)) = field.split_once('.')
            {
                let id = format!("comp:{}|{}", scope.page, comp.id);
                link_submit_field(graph, &id, &comp.id, model, column, &scope)?;
            }
        }
    }

    // Process embedsuperpage components (page embedding)
    for comp in &meta.components {
        if comp.component_type != "embedsuperpage" {
            continue;
        }
        let comp_id = format!("comp:{}|{}", rel_path.replace("\\", "/"), comp.id);

        // Try to resolve resPath as integer index into referenceResources
        if let Some(ref res_path_str) = comp.res_path
            && let Ok(ref_idx) = res_path_str.parse::<usize>()
            && let Ok(target_rel) =
                resolve_reference_path_in(rel_path, ref_idx, &meta.reference_resources, catalog)
        {
            let target_name = Path::new(&target_rel)
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| target_rel.clone());
            let target_page_id = format!("page:{}", target_rel.replace(r"\", "/"));
            add_node(
                graph,
                target_page_id.clone(),
                NodeType::Page,
                target_rel.clone(),
                target_name.clone(),
                None,
            )?;
            add_edge_with_meta(
                graph,
                &comp_id,
                &target_page_id,
                EdgeType::EmbedsPage,
                Some(target_rel.clone()),
                None,
            )?;
            if let Some(settings) = &settings {
                settings.link_embed_params(graph, (&comp.id, &comp_id), &target_rel)?;
            }
        }
    }

    // Process actions (explicit writes from interactions)
    for comp in &meta.components {
        let comp_id = format!("comp:{}|{}", rel_path.replace("\\", "/"), comp.id);
        for (index, action) in comp.actions.iter().enumerate() {
            let action_id = format!(
                "action:{}|{}|{}",
                rel_path.replace("\\", "/"),
                comp.id,
                action.id
            );
            let mut action_meta = serde_json::json!({
                "waitPrev": action.wait_prev,
                "condition": action.condition,
                "conditionExp": action.condition_exp,
                "triggerType": action.trigger_type,
                "enabled": action.enabled.as_str(),
                "order": index + 1,
            });
            for (key, value) in [("title", &action.name), ("waitStatus", &action.wait_status)] {
                if let Some(text) = value {
                    action_meta[key] = serde_json::json!(text);
                }
            }
            if let Some(settings) = &settings
                && let Some(values) = settings.of_action(&comp.id, index)
            {
                action_meta["settings"] = values;
            }
            add_node(
                graph,
                action_id.clone(),
                NodeType::Action,
                rel_path.to_string(),
                format!("{}:{}", action.action_type, action.id),
                Some(action_meta),
            )?;
            node_ids.insert(action_id.clone());
            add_edge_with_meta(graph, &comp_id, &action_id, EdgeType::Triggers, None, None)?;
            if action.enabled == ActionEnabled::Off {
                // 停用的动作不会执行：节点说明它存在，但不连它本来会写、会打开的对象
                continue;
            }
            if let Some(settings) = &settings {
                settings.link_results(graph, (&comp.id, index), &action_id, &scope)?;
            }

            match action.action_type.as_str() {
                "submitData" | "validateData" | "validateForm" => {
                    let submits = action.action_type == "submitData";
                    let validates = !submits
                        || settings
                            .as_ref()
                            .is_some_and(|s| s.validates_before_submit(&comp.id, index));
                    for (enabled, operation, edge, verb) in [
                        (
                            validates,
                            FormOperation::Validate,
                            EdgeType::ActionValidates,
                            "validates",
                        ),
                        (
                            submits,
                            FormOperation::Submit,
                            EdgeType::ActionWrites,
                            "writes to",
                        ),
                    ] {
                        if !enabled {
                            continue;
                        }
                        let groups =
                            submit_fields.contributors(comp, action, operation, |field| field);
                        let draft = scope.enabled && operation == FormOperation::Submit;
                        let mut last_root = HashMap::new();
                        if draft
                            && action.submit_range.as_deref() == Some("component")
                            && groups.values().any(|inputs| inputs.len() > 1)
                        {
                            for (index, root) in action.submit_component.iter().enumerate() {
                                if let Some(id) = submit_fields.names.component(root) {
                                    last_root.insert(id, index);
                                }
                            }
                        }
                        for ((model, field), inputs) in groups {
                            if field.is_empty() {
                                continue;
                            }
                            let mut action_meta = serde_json::json!({
                                "reason": format!("Action '{}' {verb} field '{field}'", action.action_type),
                                "actor_kind": "action",
                                "actor_id": action_id,
                                "operation": format!("{edge:?}"),
                                "trigger": action.trigger_type,
                                "target_model": model,
                                "target_field": field,
                                "source_expr": format!("{model}.{field}"),
                            });
                            if draft
                                && inputs.len() > 1
                                && let Some(order) =
                                    submit_fields.draft_input_order(&inputs, &last_root)
                            {
                                action_meta["draft_input_order"] = serde_json::json!(order);
                            }
                            if scope.enabled {
                                action_meta["input_ids"] = serde_json::json!(inputs);
                            }
                            add_model_write_with_scope(
                                graph,
                                &action_id,
                                model,
                                field,
                                edge.clone(),
                                action_meta,
                                &scope,
                            )?;
                        }
                    }
                }
                "updateData" | "insertData" | "deleteData" => {
                    if references.missing_rows(&comp.id, &action.id) {
                        continue;
                    }
                    if let Some(data_set) = action.data_set.as_deref().and_then(|id| {
                        if scope.enabled {
                            submit_fields.names.dataset(id)
                        } else {
                            Some(id)
                        }
                    }) {
                        for (field_name, field_value, value_type) in &action.field_values {
                            let ud_meta = serde_json::json!({
                                "reason": format!("Action '{}' writes to field '{}'", action.action_type, field_name),
                                "actor_kind": "action",
                                "actor_id": action_id,
                                "operation": "ActionWrites",
                                "trigger": action.trigger_type,
                                "target_model": data_set,
                                "target_field": field_name,
                                "source_expr": field_value,
                            });
                            add_model_write_with_scope(
                                graph,
                                &action_id,
                                data_set,
                                field_name,
                                EdgeType::ActionWrites,
                                ud_meta,
                                &scope,
                            )?;
                            // If value_type is "exp", parse expression refs for dependency analysis
                            if !scope.enabled && value_type == "exp" {
                                let refs = crate::superpage::parse_expression_refs(field_value);
                                for ref_type in refs {
                                    if let crate::superpage::RefType::ModelField(model, field) =
                                        ref_type
                                    {
                                        let read_meta = serde_json::json!({
                                                "actor_kind": "action",
                                                "actor_id": action_id,
                                                "operation": "Reads",
                                                "trigger": action.trigger_type,
                                                "target_model": model,
                                                "target_field": field,
                                        "source_expr": format!("{}.{}", model, field),
                                                "reason": format!("Action '{}' reads from model '{}'", action.action_type, model),
                                            });
                                        add_model_read_with_scope(
                                            graph,
                                            &action_id,
                                            &model,
                                            &field,
                                            read_meta,
                                            EdgeType::ActionReads,
                                            &scope,
                                        )?;
                                    }
                                }
                            }
                        }
                    }
                }
                "link" if links_to_resource(&action.action_type, &action.target_type) => {
                    // path 是 referenceResources 的下标；解析不了时没有目标页面可连，
                    // 但参数表达式里的模型读取与目标无关，仍要入图（诊断由
                    // `scan_page_reference_failures` 记录）。
                    // path 缺失（或为 null）与解析失败同样处理：没有目标，但读取照常提取。
                    {
                        let resolved_target = action
                            .path
                            .as_deref()
                            .and_then(|path_str| path_str.parse::<usize>().ok())
                            .and_then(|ref_idx| {
                                resolve_reference_path_in(
                                    rel_path,
                                    ref_idx,
                                    &meta.reference_resources,
                                    catalog,
                                )
                                .ok()
                            });
                        let target_name = resolved_target.as_ref().map(|target_rel| {
                            Path::new(target_rel)
                                .file_stem()
                                .map(|s| s.to_string_lossy().to_string())
                                .unwrap_or_else(|| target_rel.clone())
                        });
                        if let (Some(target_rel), Some(target_name)) =
                            (&resolved_target, &target_name)
                        {
                            let target_page_id = format!("page:{}", target_rel.replace(r"\", "/"));
                            add_node(
                                graph,
                                target_page_id.clone(),
                                NodeType::Page,
                                target_rel.clone(),
                                target_name.clone(),
                                None,
                            )?;
                            let opens_meta = serde_json::json!({
                                "reason": format!("Link action opens page '{}'", target_name),
                                "actor_kind": "action",
                                "actor_id": action_id,
                                "operation": "ActionNavigates",
                                "trigger": action.trigger_type,
                                "target_model": target_name,
                            });
                            add_edge_with_meta(
                                graph,
                                &action_id,
                                &target_page_id,
                                EdgeType::ActionNavigates,
                                Some(target_rel.clone()),
                                Some(opens_meta),
                            )?;
                        }

                        // Process parameter passing via data array
                        for (param_name, param_value) in &action.data {
                            // 目标解析不了就不建传参边；有目标时与其页内参数共用身份。
                            if let Some(target_rel) = &resolved_target {
                                let param_id = add_page_param(graph, target_rel, param_name)?;
                                let pass_meta = serde_json::json!({
                                    "reason": format!("Link action passes param '{}'", param_name),
                                    "actor_kind": "action",
                                    "actor_id": action_id,
                                    "operation": "PassesParam",
                                    "trigger": action.trigger_type,
                                    "target_field": param_name,
                                    "source_expr": param_value,
                                });
                                add_edge_with_meta(
                                    graph,
                                    &action_id,
                                    &param_id,
                                    EdgeType::PassesParam,
                                    Some(param_value.clone()),
                                    Some(pass_meta),
                                )?;
                            }
                            // Parse expression refs from param_value for dependency analysis
                            let refs = crate::superpage::parse_expression_refs(param_value);
                            for ref_type in refs {
                                if let crate::superpage::RefType::ModelField(model, field) =
                                    ref_type
                                {
                                    let read_meta = serde_json::json!({
                                        "actor_kind": "action",
                                        "actor_id": action_id,
                                        "operation": "Reads",
                                        "trigger": action.trigger_type,
                                        "target_model": model,
                                        "target_field": field,
                                    "source_expr": format!("{}.{}", model, field),
                                        "reason": format!("Action '{}' reads from model '{}'", action.action_type, model),
                                    });
                                    add_model_read_with_scope(
                                        graph,
                                        &action_id,
                                        &model,
                                        &field,
                                        read_meta,
                                        EdgeType::ActionReads,
                                        &scope,
                                    )?;
                                }
                            }
                        }
                    }
                }
                "setParamValue" => {
                    for (param_name, param_value) in &action.params {
                        let param_id = add_own_param(graph, &scope, param_name)?;
                        let sets_meta = serde_json::json!({
                            "reason": format!("setParamValue sets param '{}'", param_name),
                            "actor_kind": "action",
                            "actor_id": action_id,
                            "operation": "ActionSetsParam",
                            "trigger": action.trigger_type,
                            "target_field": param_name,
                            "source_expr": param_value,
                        });
                        add_edge_with_meta(
                            graph,
                            &action_id,
                            &param_id,
                            EdgeType::ActionSetsParam,
                            Some(param_value.clone()),
                            Some(sets_meta),
                        )?;
                        // Parse expression refs from param_value for dependency analysis
                        let refs = crate::superpage::parse_expression_refs(param_value);
                        for ref_type in refs {
                            if let crate::superpage::RefType::ModelField(model, field) = ref_type {
                                let read_meta = serde_json::json!({
                                    "actor_kind": "action",
                                    "actor_id": action_id,
                                    "operation": "Reads",
                                    "trigger": action.trigger_type,
                                    "target_model": model,
                                    "target_field": field,
                                    "source_expr": format!("{}.{}", model, field),
                                    "reason": format!("Action '{}' reads from model '{}'", action.action_type, model),
                                });
                                add_model_read_with_scope(
                                    graph,
                                    &action_id,
                                    &model,
                                    &field,
                                    read_meta,
                                    EdgeType::ActionReads,
                                    &scope,
                                )?;
                            }
                        }
                    }
                }
                "showComponent" | "hideComponent" => {
                    let targets = action.target_component.iter();
                    for target_comp in targets.filter_map(action_target) {
                        let target_comp_id =
                            format!("comp:{}|{}", rel_path.replace(r"\", "/"), target_comp);
                        let ctrl_meta = serde_json::json!({
                            "reason": format!("Action '{}' controls component '{}'", action.action_type, target_comp),
                            "actor_kind": "action",
                            "actor_id": action_id,
                            "operation": "ActionControlsComponent",
                            "trigger": action.trigger_type,
                            "target_component": target_comp,
                        });
                        add_edge_with_meta(
                            graph,
                            &action_id,
                            &target_comp_id,
                            EdgeType::ActionControlsComponent,
                            None,
                            Some(ctrl_meta),
                        )?;
                    }
                }
                "showDialog" => {
                    if let Some(dialog_id) = action.dialog.as_ref().and_then(action_target) {
                        let dialog_comp_id =
                            format!("comp:{}|{}", rel_path.replace(r"\", "/"), dialog_id);
                        // 通过 upsert 确保目标节点存在；None meta 不覆盖已有节点 meta。
                        add_node(
                            graph,
                            dialog_comp_id.clone(),
                            NodeType::Component,
                            rel_path.to_string(),
                            dialog_id.to_string(),
                            None,
                        )?;
                        let dialog_meta = serde_json::json!({
                            "reason": format!("Action 'showDialog' opens dialog '{}'", dialog_id),
                            "actor_kind": "action",
                            "actor_id": action_id,
                            "operation": "ActionControlsComponent",
                            "trigger": action.trigger_type,
                            "dialog": dialog_id,
                        });
                        add_edge_with_meta(
                            graph,
                            &action_id,
                            &dialog_comp_id,
                            EdgeType::ActionControlsComponent,
                            None,
                            Some(dialog_meta),
                        )?;
                    }
                }
                "closeDialog" => {
                    let Some(dialog) = settings::closed_dialog(comp, &submit_fields) else {
                        continue;
                    };
                    let dialog_id = format!("comp:{}|{}", rel_path.replace('\\', "/"), dialog.id);
                    let close_meta = serde_json::json!({
                        "reason": format!("Action 'closeDialog' closes dialog '{}'", dialog.id),
                        "actor_kind": "action",
                        "actor_id": action_id,
                        "operation": "ActionControlsComponent",
                        "trigger": action.trigger_type,
                        "dialog": dialog.id,
                    });
                    add_edge_with_meta(
                        graph,
                        &action_id,
                        &dialog_id,
                        EdgeType::ActionControlsComponent,
                        None,
                        Some(close_meta),
                    )?;
                }
                "switchPanel" => {
                    if let Some(pb) = action.panelbook.as_ref().and_then(action_target) {
                        let panelbook_id = format!("comp:{}|{}", rel_path.replace(r"\", "/"), pb);
                        // 通过 upsert 确保目标节点存在；None meta 不覆盖已有节点 meta。
                        add_node(
                            graph,
                            panelbook_id.clone(),
                            NodeType::Component,
                            rel_path.to_string(),
                            pb.to_string(),
                            None,
                        )?;
                        let ctrl_meta = serde_json::json!({
                            "reason": format!("Action 'switchPanel' controls panelbook '{}'", pb),
                            "actor_kind": "action",
                            "actor_id": action_id,
                            "operation": "ActionControlsComponent",
                            "trigger": action.trigger_type,
                            "panelbook": pb,
                            "panel": action.panel,
                        });
                        add_edge_with_meta(
                            graph,
                            &action_id,
                            &panelbook_id,
                            EdgeType::ActionControlsComponent,
                            None,
                            Some(ctrl_meta),
                        )?;
                    }
                }
                "refreshModels" if let Some(settings) = &settings => {
                    let all = meta.sources.iter().map(|source| source.id.as_str());
                    let sources =
                        settings::refreshed_sources(settings, (comp.id.as_str(), index), all);
                    for source in sources {
                        if meta.original_source_ids.contains_key(source) {
                            continue;
                        }
                        let load_meta = serde_json::json!({
                            "reason": format!("Action 'refreshModels' loads model '{source}' again"),
                            "actor_kind": "action",
                            "actor_id": action_id,
                            "operation": "ActionLoadsData",
                            "trigger": action.trigger_type,
                            "target_model": source,
                        });
                        // 重新查询只涉及数据源整体，不逐列连边
                        add_model_write_with_scope(
                            graph,
                            &action_id,
                            source,
                            "",
                            EdgeType::ActionLoadsData,
                            load_meta,
                            &scope,
                        )?;
                    }
                }
                "resetData" | "newData" | "refreshModels" | "refreshData" | "loadData" => {
                    let selected = action.submit_component.iter().filter_map(action_target);
                    let mut targets = std::collections::BTreeSet::new();
                    let mut contributors = BTreeMap::new();
                    if scope.enabled
                        && matches!(
                            action.action_type.as_str(),
                            "newData" | "loadData" | "resetData"
                        )
                    {
                        if references.missing_rows(&comp.id, &action.id) {
                            continue;
                        }
                        if matches!(
                            action.submit_range.as_deref(),
                            Some("dataset" | "primaryKey")
                        ) {
                            targets.extend(submit_fields.names.data_sets(&action.data_sets));
                        } else {
                            let operation = FormOperation::Recalculate {
                                missing_components: settings
                                    .as_ref()
                                    .is_some_and(|s| s.missing_form_components(&comp.id, index)),
                            };
                            // 行键按模型清除。重叠的根及多个同源输入只贡献一条模型关系。
                            contributors = submit_fields.contributors(
                                comp,
                                action,
                                operation,
                                |(model, _)| model,
                            );
                            targets.extend(contributors.keys().copied());
                        }
                    } else {
                        targets.extend(action.data_set.as_deref());
                        for sc in selected.clone() {
                            if let Some((model, _)) = submit_fields.of_component(sc) {
                                targets.insert(model);
                            }
                        }
                    }
                    if action.data_set.is_none() {
                        // 不写任何列的组件没有数据源可连，直接连到组件；同一动作里其余组件写列与否不影响它
                        let without_field =
                            selected.filter(|id| submit_fields.of_component(id).is_none());
                        for sc in without_field {
                            let comp_full_id =
                                format!("comp:{}|{}", rel_path.replace(r"\", "/"), sc);
                            let load_meta = serde_json::json!({
                                "reason": format!("Action '{}' loads/resets component '{}'", action.action_type, sc),
                                "actor_kind": "action",
                                "actor_id": action_id,
                                "operation": "ActionLoadsData",
                                "trigger": action.trigger_type,
                                "target_component": sc,
                            });
                            add_edge_with_meta(
                                graph,
                                &action_id,
                                &comp_full_id,
                                EdgeType::ActionLoadsData,
                                None,
                                Some(load_meta),
                            )?;
                        }
                    }
                    for model in targets {
                        let mut load_meta = serde_json::json!({
                            "reason": format!("Action '{}' loads/resets model '{}'", action.action_type, model),
                            "actor_kind": "action",
                            "actor_id": action_id,
                            "operation": "ActionLoadsData",
                            "trigger": action.trigger_type,
                            "target_model": model,
                        });
                        if let Some(inputs) = contributors.get(model) {
                            load_meta["input_ids"] = serde_json::json!(inputs);
                        }
                        add_model_write_with_scope(
                            graph,
                            &action_id,
                            model,
                            "*",
                            EdgeType::ActionLoadsData,
                            load_meta,
                            &scope,
                        )?;
                    }
                }
                _ => {}
            }
        }
    }

    // 先注册 dwtable 来源；条件可能是该局部模型在页面上的唯一引用。
    for source in &meta.sources {
        // 没写类型时按绑定的表处理，模板里的来源就是这样
        let is_table = matches!(source.model_type.as_deref(), None | Some("dwtable"));
        let Some(path) = source.path.as_ref().filter(|_| is_table) else {
            // 工作流等来源没有表文件，但过滤和组件照样会引用它
            if scope.enabled && source.model_type.as_deref() != Some("dataflow") {
                let model_id = scope.model_id(&source.id)?;
                let kind = source.model_type.as_deref().unwrap_or("dwtable");
                scope.add_node(
                    graph,
                    &model_id,
                    NodeType::Model,
                    rel_path.replace('\\', "/"),
                    source.id.clone(),
                    Some(serde_json::json!({"modelType": kind})),
                )?;
                node_ids.insert(model_id);
            }
            continue;
        };

        // 局部实体与物理实体分别构造身份：二者同名时也不得塌成一个节点，
        // 否则边会退化成自环（source id == 物理表名 的典型场景）。
        let model_id = scope.model_id(&source.id)?;
        let node_path = match identity_mode {
            PageIdentityMode::InProject(_) => rel_path.replace('\\', "/"),
            PageIdentityMode::LegacyGlobal => path.clone(),
        };
        scope.add_node(
            graph,
            &model_id,
            NodeType::Model,
            node_path,
            source.id.clone(),
            Some(serde_json::json!({
                "modelType": "dwtable",
                "sourcePath": path,
            })),
        )?;
        node_ids.insert(model_id.clone());
        // 指不到表文件的来源没有物理表，原因由扫描诊断报告
        let Some(table) = scope.physical_table(&source.id)? else {
            continue;
        };
        let table_id = table.node_id();
        // 写入端会保留已有 DataFlow/App modelType，避免物理表占位覆盖真实模型。
        scope.add_node(
            graph,
            &table_id,
            NodeType::Model,
            scope.table_path(&source.id)?,
            table.name.clone(),
            Some(serde_json::json!({"modelType": "PhysicalTable", "sourcePath": path})),
        )?;
        // 同名时局部与物理仍是两个节点，边是有向的两个方向、不是自环
        add_edge_with_meta(
            graph,
            &model_id,
            &table_id,
            EdgeType::DataflowInput,
            Some(path.clone()),
            None,
        )?;
        // 建立反向边，使 BFS 能从物理表回溯到局部模型
        add_edge_with_meta(
            graph,
            &table_id,
            &model_id,
            EdgeType::DataflowOutput,
            Some(path.clone()),
            None,
        )?;
    }

    // 写入 condition 节点和依赖边
    let conditions = crate::conditions::scan_conditions(&meta, Some(rel_path));
    let source_expressions = if scope.enabled {
        crate::superpage::references::source_expressions(&meta)
    } else {
        Vec::new()
    };
    for cond in &conditions {
        // 旧图没有统一的引用收集，沿用条件自己解析出的符号
        let targets = scope
            .enabled
            .then(|| references::condition_targets(cond, &references, &source_expressions))
            .transpose()
            .with_context(|| format!("{page_key}: condition {}", cond.condition_id))?;
        let symbols: Vec<String> = match &targets {
            Some(targets) => targets.iter().map(|(target, _)| target.symbol()).collect(),
            None => cond.referenced_symbols.clone(),
        };
        let cond_node_id = format!("cond:{}|{}", rel_path.replace(r"\", "/"), cond.condition_id);
        let cond_name = format!("{:?}:{}", cond.condition_type, cond.condition_id);
        let mut cond_meta = serde_json::json!({
            "condition_type": format!("{:?}", cond.condition_type),
            "effect_type": format!("{:?}", cond.effect_type),
            "subject_type": format!("{:?}", cond.subject_type),
            "raw_expr": cond.raw_expr,
            "normalized_expr": cond.normalized_expr,
            "json_path": cond.json_path,
            "owner_type": format!("{:?}", cond.owner_type),
            "owner_id": cond.owner_id,
            "referenced_symbols": symbols,
        });
        if cond.owner_type == crate::conditions::OwnerType::ModelSource
            && settings::is_alternative(&meta.raw, &cond.owner_id)
        {
            cond_meta["combined_with"] = serde_json::json!("OR");
        }
        add_node(
            graph,
            cond_node_id.clone(),
            NodeType::Condition,
            cond.source_file.as_deref().unwrap_or(rel_path).to_string(),
            cond_name,
            Some(cond_meta),
        )?;
        if !node_ids.contains(&cond_node_id) {
            node_ids.insert(cond_node_id.clone());
        }

        // condition -> owner 边
        let owner_node_id = match cond.owner_type {
            crate::conditions::OwnerType::Component => {
                format!("comp:{}|{}", rel_path.replace(r"\", "/"), cond.owner_id)
            }
            crate::conditions::OwnerType::Action => {
                let parts: Vec<&str> = cond.owner_id.split(':').collect();
                if parts.len() >= 2 {
                    format!(
                        "action:{}|{}|{}",
                        rel_path.replace(r"\", "/"),
                        parts[0],
                        parts[1]
                    )
                } else {
                    continue;
                }
            }
            crate::conditions::OwnerType::ModelSource => scope.model_id(&cond.owner_id)?,
            crate::conditions::OwnerType::FieldDefault => {
                format!("comp:{}|{}", rel_path.replace(r"\", "/"), cond.owner_id)
            }
            crate::conditions::OwnerType::Page => page_id.clone(),
        };
        let owner_edge_meta = serde_json::json!({
            "reason": format!("Condition '{}' belongs to owner '{}'", cond.condition_id, cond.owner_id),
            "actor_kind": "condition",
            "actor_id": cond.condition_id,
            "operation": "Conditions",
            "json_path": cond.json_path,
            "condition_type": format!("{:?}", cond.condition_type),
        });
        add_edge_with_meta(
            graph,
            &cond_node_id,
            &owner_node_id,
            EdgeType::DependsOn,
            Some(cond.json_path.clone()),
            Some(owner_edge_meta),
        )?;

        // condition -> upstream dependency 边
        if let Some(targets) = &targets {
            references::link_condition(graph, &cond_node_id, cond, targets, &scope)?;
            continue;
        }
        for sym in &cond.referenced_symbols {
            let sym_parts: Vec<&str> = sym.splitn(2, ':').collect();
            if sym_parts.len() < 2 {
                continue;
            }
            let (kind, target_id) = (sym_parts[0], sym_parts[1]);
            // M58.3 复核返修 P1-4：component 臂与 model 臂对齐剥掉 `.后缀`——
            // 符号 `component:{id}.{prop}` 的节点 id 只到组件 id（真实节点是
            // `comp:<page>|{id}`，带后缀的 id 不存在，边会被两端存储静默丢弃）；
            // 属性名不丢弃，保留在边 meta 的 target_property（field_path 仍携带
            // 完整符号串），与上方 ComponentProperty 建边路径同口径
            // M58.3 相邻缺口修复：param / user / system 三类目标节点此前只在
            // **组件表达式**那条路径上创建（见上方 RefType::Param/UserProperty/
            // SystemVar 分支）。只出现在条件里的符号没有对应节点，边被两端存储
            // 静默丢弃——整整三个类别的 cond→依赖边悬挂。这里按与组件表达式路径
            // 完全一致的 id / NodeType / meta 补建节点（add_node 幂等），符号本身
            // 就是事实，不存在凭空造节点的问题。
            let (target_node_id, target_property) = match kind {
                "param" => {
                    let param_id = add_own_param(graph, &scope, target_id)?;
                    (param_id, None)
                }
                "model" => {
                    let (model_name, field) = target_id.split_once('.').unwrap_or((target_id, ""));
                    let owner = cond.owner_id.split(':').next().unwrap_or_default();
                    let data_set = match cond.owner_type {
                        crate::conditions::OwnerType::ModelSource => Some(owner),
                        _ => component_contexts
                            .get(owner)
                            .and_then(|ctx| ctx.inherited_data_context_data_set.as_deref()),
                    };
                    let (model_name, _) = match data_set {
                        _ if !scope.rejects(model_name) => (model_name, field),
                        // 没写数据源的名称是外层数据集的字段
                        Some(data_set) if !scope.rejects(data_set) => (data_set, target_id),
                        // 对不上任何声明：不造模型节点，由扫描诊断报告
                        _ => continue,
                    };
                    (scope.model_id(model_name)?, None)
                }
                "component" => {
                    let mut segments = target_id.splitn(2, '.');
                    let comp_name = segments.next().unwrap_or(target_id);
                    (
                        format!("comp:{}|{}", rel_path.replace(r"\", "/"), comp_name),
                        segments.next().filter(|prop| !prop.is_empty()),
                    )
                }
                "user" => {
                    let user_id = format!("user:{}", target_id);
                    add_node(
                        graph,
                        user_id.clone(),
                        NodeType::Field,
                        "system".to_string(),
                        format!("$user.{}", target_id),
                        Some(serde_json::json!({"kind": "user_property"})),
                    )?;
                    (user_id, None)
                }
                "system" => {
                    let sys_id = format!("system:{}", target_id);
                    add_node(
                        graph,
                        sys_id.clone(),
                        NodeType::Field,
                        "system".to_string(),
                        format!("${}", target_id),
                        Some(serde_json::json!({"kind": "system_var"})),
                    )?;
                    (sys_id, None)
                }
                _ => continue,
            };
            let mut dep_edge_meta = serde_json::json!({
                "reason": format!("Condition '{}' depends on symbol '{}'", cond.condition_id, sym),
                "actor_kind": "condition",
                "actor_id": cond.condition_id,
                "operation": "DependsOn",
                "source_expr": cond.raw_expr,
                "json_path": cond.json_path,
            });
            if let Some(prop) = target_property
                && let Some(obj) = dep_edge_meta.as_object_mut()
            {
                obj.insert("target_property".to_string(), serde_json::json!(prop));
            }
            add_edge_with_meta(
                graph,
                &cond_node_id,
                &target_node_id,
                EdgeType::DependsOn,
                Some(sym.clone()),
                Some(dep_edge_meta),
            )?;
        }
    }

    // 建立 model.filter 与 model.totalRowCount__ 的隐式关系
    for cond in &conditions {
        if matches!(
            cond.condition_type,
            crate::conditions::ConditionType::SourceFilterExp
        ) && matches!(cond.owner_type, crate::conditions::OwnerType::ModelSource)
        {
            let model_name = &cond.owner_id;
            let trc_field_id = scope.field_id(model_name, "totalRowCount__")?;
            let trc_model_id = scope.model_id(model_name)?;
            scope.add_node(
                graph,
                &trc_field_id,
                NodeType::Field,
                rel_path.to_string(),
                "totalRowCount__".to_string(),
                Some(serde_json::json!({
                    "kind": "implicit",
                    "description": "模型过滤后的隐式行数字段",
                })),
            )?;
            add_edge_with_meta(
                graph,
                &trc_model_id,
                &trc_field_id,
                EdgeType::Contains,
                None,
                None,
            )?;

            let cond_node_id =
                format!("cond:{}|{}", rel_path.replace(r"\", "/"), cond.condition_id);
            let trc_edge_meta = serde_json::json!({
                "reason": format!("Filter condition determines {}.totalRowCount__", model_name),
                "actor_kind": "condition",
                "actor_id": cond.condition_id.clone(),
                "operation": "DependsOn",
                "source_expr": cond.raw_expr.clone(),
                "json_path": cond.json_path.clone(),
            });
            add_edge_with_meta(
                graph,
                &cond_node_id,
                &trc_field_id,
                EdgeType::DependsOn,
                Some(format!("{}.totalRowCount__", model_name)),
                Some(trc_edge_meta),
            )?;
        }
    }

    if scope.enabled {
        for param in &meta.params {
            add_own_param(&mut guard, &scope, &param.id)?;
        }
        references::link_references(&mut guard, &references, &scope)?;
        node_ids.extend(source_logic::write_source_logic(&mut guard, &meta, &scope)?);
    }

    // FileState.node_ids 落库口径要求跨后端字节一致：HashSet 枚举序依赖
    // 随机种子、逐次运行都不同，统一排序后返回。
    let mut node_ids: Vec<String> = node_ids.into_iter().collect();
    node_ids.sort_unstable();
    Ok(node_ids)
}

#[cfg(test)]
mod occurrence_tests {
    use super::*;

    fn page_with_problems() -> serde_json::Value {
        serde_json::json!({
            "canvas": {"components": [
                {"id": "loose"},
                {"id": "dup1", "type": "button"},
                {"id": "dup1", "type": "input"}
            ]}
        })
    }

    /// 只构造组件上下文的遍历不构造逐次记录，但计数照常（避免白分配）。
    #[test]
    fn context_only_pass_counts_without_building_records() {
        let mut diags = ScanDiagnostics::default();
        let mut contexts = std::collections::HashMap::new();
        collect_component_contexts_inner_with_context_and_diagnostics(
            &page_with_problems()["canvas"],
            "canvas",
            None,
            None,
            &mut contexts,
            &mut diags,
        );
        assert_eq!(diags.unrecognized_container_key, 1);
        assert_eq!(diags.duplicate_component_id, 1);
        assert_eq!(diags.occurrences.len(), 0);
    }

    /// 跨文件聚合只累加计数与样例，不搬运逐次记录（全库常驻内存不随出现次数增长）。
    #[test]
    fn merge_does_not_carry_records() {
        let one_file = scan_raw_counts(&page_with_problems());
        assert_eq!(one_file.occurrences.len(), 2);
        let mut acc = ScanDiagnostics::default();
        acc.merge(&one_file);
        acc.merge(&one_file);
        assert_eq!(acc.unrecognized_container_key, 2);
        assert_eq!(acc.duplicate_component_id, 2);
        assert_eq!(acc.occurrences.len(), 0);
    }
}

#[cfg(test)]
mod submit_scope_tests {
    use super::*;
    use serde_json::json;

    /// 8 种选择位、4 个阻断条件的全部组合。按面板结构逐列写期望，不从扫描器取祖先或区间。
    #[test]
    fn overlapping_roots_match_the_nested_form_for_every_gate_and_selection() {
        let names = [
            "canvas", "left", "right", "inner", "x", "x@2", "missing", "empty",
        ];
        for gates in 0..16 {
            let open = |gate| gates & gate == 0;
            let meta = crate::superpage::parse_superpage_with_unique_ids(json!({
                "sources":[{"id":"s"}],
                "canvas":{"id":"canvas","type":"canvas","components":[
                    {"id":"left","type":"panel","submitCondition":open(1),"components":[
                        {"id":"x","type":"input","submitField":"s.left"}]},
                    {"id":"right","type":"panel","submitCondition":open(2),"components":[
                        {"id":"inner","type":"panel","submitCondition":open(4),"components":[
                            {"id":"x","type":"input","submitField":"s.right","submitCondition":open(8)},
                            {"id":"off","type":"input","submitField":"s.off","submitData":false}
                        ]}]},
                    {"id":"empty","type":"panel"},
                    {"id":"x@2","type":"input","submitField":"s.literal"},
                    {"id":"go","type":"button","actions":[{"id":"a","actionType":"submitData","submitRange":"component"}]}
                ]}
            })).unwrap();
            let settings = settings::PageSettings::new(&meta.raw);
            let references = crate::superpage::references::page_references(&meta);
            let fields = SubmitFields::new(&meta, &references, Some(&settings));
            assert_eq!(fields.of_component("left"), None);
            assert_eq!(fields.of_component("empty"), None);
            assert_eq!(fields.of_component("x@3"), Some(("s", "right")));
            let host = meta.components.last().unwrap();
            let mut action = host.actions[0].clone();
            for mask in 0..256 {
                let chosen = |bit| mask & (1 << bit) != 0;
                let all = chosen(0);
                action.submit_component = names
                    .iter()
                    .enumerate()
                    .rev()
                    .filter(|(i, _)| chosen(*i))
                    .map(|(_, id)| id.to_string())
                    .collect();
                if chosen(3) {
                    action.submit_component.push("inner".into());
                }
                for submitting in [true, false] {
                    action.action_type = if submitting {
                        "submitData"
                    } else {
                        "validateData"
                    }
                    .into();
                    let allowed = |gate| !submitting || open(gate);
                    let left = (all || chosen(1)) && allowed(1);
                    let right = (all || chosen(2)) && allowed(2);
                    let inner = (right || chosen(3)) && allowed(4);
                    let mut wanted = Vec::new();
                    if left {
                        wanted.push(("x", ("s", "left")));
                    }
                    if (inner || chosen(4)) && allowed(8) {
                        wanted.push(("x@3", ("s", "right")));
                    }
                    if all || chosen(5) {
                        wanted.push(("x@2", ("s", "literal")));
                    }
                    assert_eq!(
                        fields.of_action(
                            host,
                            &action,
                            if submitting {
                                FormOperation::Submit
                            } else {
                                FormOperation::Validate
                            }
                        ),
                        wanted,
                        "mask={mask} gates={gates} submit={submitting}"
                    );
                }
            }
        }
    }
}
