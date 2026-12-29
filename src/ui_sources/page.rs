//! 看板（`.dash`）与报表（`.rpt`）：组件、表达式，以及表达式用到的表、字段、参数和组件。
//!
//! 解析分两步：先登记页面里全部可被引用的名称（来源、参数、组件、单元格、数据项），再逐条
//! 解析表达式——引用可以指向写在后面的对象。

mod grid;

use super::expression;
use super::flow;
use super::project::items;
use super::{
    ActionEffect, EmbeddedModel, LinkVia, ModelFields, ModelTarget, Owner, PageKind, PassedParam,
    Purpose, Reference, SourceOrigin, TableIdentity, Target, UiAction, UiComponent, UiDocument,
    UiExpression, UiKind, UiLink, UiParam, UiProject, UiSource, text,
};
use crate::graph_identity::{NodeIdKind, page_local_node_id};
use crate::scanner::ReferenceUnresolved;
use crate::scripts::ScriptCall;
use crate::superpage::ActionEnabled;
use anyhow::{Context, Result};
use grid::Grid;
use serde_json::{Map, Value};
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// 存放子组件的属性名。
const CONTAINER_KEYS: [&str; 6] = [
    "canvas",
    "components",
    "children",
    "panels",
    "panel",
    "layers",
];

/// 根对象上单独处理、或与数据关系无关的部分。`devices` 是同一批组件的移动端布局。
const ROOT_KEYS_HANDLED_ELSEWHERE: [&str; 5] =
    ["canvas", "devices", "paramsPanel", "sheets", "sources"];

/// 值本身就是表达式的属性（不需要 `=` 开头）。
const EXPRESSION_KEYS: [&str; 8] = [
    "conditionExp",
    "defaultPanelCondition",
    "disableCondition",
    "exp",
    "itemFilter",
    "sortBy",
    "visibleCondition",
    "propertyValue",
];

/// 组件属性里保留到图中的部分：标题、绑定和影响数据范围的开关。样式与布局不保留。
const COMPONENT_PROPERTIES: [&str; 12] = [
    "autoFilter",
    "dateType",
    "impactSource",
    "name",
    "optionType",
    "panelName",
    "scope",
    "url",
    "value",
    "visible",
    "visibleCondition",
    "defaultPanel",
];

/// 数据项上与口径、展示有关的属性。
const ITEM_ATTRIBUTES: [(&str, &str); 5] = [
    ("role", "role"),
    ("desc", "caption"),
    ("aggregation", "aggregation"),
    ("unit", "unit"),
    ("displayFormat", "display_format"),
];

/// 页面归属的表达式（不属于任何组件）使用的局部名前缀；不会与组件 id 冲突。
const PAGE_OWNER: &str = "$page";

pub(super) fn parse(
    project: &UiProject<'_>,
    path: &str,
    kind: UiKind,
    content: &Value,
) -> Result<UiDocument> {
    let mut parser = Parser {
        project,
        document: UiDocument::new(path, kind),
        sources: HashMap::new(),
        params: HashMap::new(),
        component_ids: HashMap::new(),
        taken_ids: HashSet::new(),
        formats: read_formats(content),
        references: items(content, "referenceResources")
            .map(|entry| entry.as_str().unwrap_or_default().to_string())
            .collect(),
        cells: HashMap::new(),
        data_items: HashMap::new(),
        option_fields: HashMap::new(),
        pending: Vec::new(),
        occurrences: HashMap::new(),
    };
    parser.read_params(content);
    parser.read_sources(content)?;

    let mut components = Vec::new();
    for key in ["canvas", "paramsPanel"] {
        if let Some(part) = content.get(key) {
            parser.register_components(part, key, None, &mut components)?;
        }
    }
    let mut sheets = Vec::new();
    for (index, sheet) in items(content, "sheets").enumerate() {
        let json_path = format!("sheets[{index}]");
        let id = text(sheet, "id").map_or_else(|| format!("sheet{index}"), str::to_string);
        let id = parser.register_component(sheet, &id, "sheet", &json_path, None)?;
        parser.register_components(sheet, &json_path, Some(&id), &mut components)?;
        sheets.push((id, json_path, sheet));
    }

    if let Some(root) = content.as_object() {
        for (key, value) in root {
            if !ROOT_KEYS_HANDLED_ELSEWHERE.contains(&key.as_str()) {
                parser.collect(&Site::new(Owner::Page, key), value, key);
            }
        }
    }
    for (id, json_path, node) in components {
        parser.read_component(&id, &json_path, node);
    }
    for (id, json_path, sheet) in sheets {
        parser.read_sheet(&id, &json_path, sheet);
    }
    parser.resolve_pending()?;
    Ok(parser.document)
}

/// 页面声明的参数名；别的页面跳转过来时按这个名字传值。
pub(super) fn param_names(content: &Value) -> impl Iterator<Item = String> + '_ {
    items(content, "params").filter_map(|param| {
        text(param, "name")
            .or_else(|| text(param, "id"))
            .map(str::to_string)
    })
}

/// 数据来源在解析表达式时需要的部分。
struct Source {
    /// `None` 表示来源没有解析到模型；问题已经报告过，用到它的表达式不再逐条重复。
    fields: Option<Arc<ModelFields>>,
    /// 小写 `dbfield` 到自定义字段表达式的局部名。
    custom_fields: HashMap<String, String>,
}

/// 收集表达式时的位置信息。
#[derive(Clone)]
struct Site {
    owner: Owner,
    /// 去掉数组下标的属性路径，构成表达式局部名。
    property: String,
    attributes: Map<String, Value>,
}

impl Site {
    fn new(owner: Owner, property: &str) -> Self {
        Self {
            owner,
            property: property.to_string(),
            attributes: Map::new(),
        }
    }

    /// 进入属性 `key`。`dataDefinitions` 只是包装层，不进入属性路径。
    fn enter(&self, key: &str) -> Self {
        let mut site = self.clone();
        if key == "dataDefinitions" {
            return site;
        }
        if !site.property.is_empty() {
            site.property.push('.');
        }
        site.property.push_str(key);
        site
    }

    fn has_segment(&self, segment: &str) -> bool {
        self.property.split('.').any(|part| part == segment)
    }

    /// 表达式的用途由它所在的属性决定；内层属性优先于外层。
    fn purpose(&self, key: &str, is_macro: bool) -> Purpose {
        match key {
            _ if is_macro => return Purpose::Text,
            "visibleCondition" => return Purpose::Visible,
            "conditionExp" => return Purpose::ActionCondition,
            "itemFilter" => return Purpose::ItemFilter,
            "defaultPanelCondition" => return Purpose::DefaultPanel,
            _ => {}
        }
        if self.has_segment("havings") {
            Purpose::Having
        } else if self.has_segment("filters") || self.has_segment("filter") {
            Purpose::Filter
        } else if self.has_segment("sorts") {
            Purpose::Sort
        } else if self.has_segment("conditionStyles") || self.has_segment("effectStyles") {
            Purpose::Style
        } else if matches!(self.owner, Owner::Action(..)) {
            Purpose::ActionValue
        } else {
            Purpose::Value
        }
    }
}

struct Parser<'p, 'f> {
    project: &'p UiProject<'f>,
    document: UiDocument,
    /// 小写来源 id。
    sources: HashMap<String, Source>,
    /// 小写参数 id 与参数名到参数名。
    params: HashMap<String, String>,
    /// 小写的源文件组件 id 到图中组件 id；面板等在各容器内重名，会对应多个。
    component_ids: HashMap<String, Vec<String>>,
    taken_ids: HashSet<String>,
    formats: HashMap<String, String>,
    references: Vec<String>,
    /// `(工作表 id, 单元格地址)` 到单元格公式的局部名；没有公式的单元格是 `None`。
    cells: HashMap<(String, String), Option<String>>,
    /// `(组件 id, 小写的数据项 id)` 到其表达式局部名，数据项如 `compField1`。
    data_items: HashMap<(String, String), String>,
    /// 组件 id 到它的选项字段（`dataDefinitions.field` 的原文）；选项过滤里的裸列名靠它定位。
    option_fields: HashMap<String, Vec<String>>,
    /// 已登记、尚未解析名称的表达式。
    pending: Vec<UiExpression>,
    /// 同一属性下已登记的表达式数。
    occurrences: HashMap<String, usize>,
}

impl Parser<'_, '_> {
    fn read_params(&mut self, content: &Value) {
        for param in items(content, "params") {
            let Some(id) = text(param, "id").or_else(|| text(param, "name")) else {
                continue;
            };
            let name = text(param, "name").unwrap_or(id).to_string();
            self.params.insert(id.to_lowercase(), name.clone());
            self.params.insert(name.to_lowercase(), name.clone());
            self.document.params.push(UiParam {
                id: id.to_string(),
                name,
                description: text(param, "desc").map(str::to_string),
            });
        }
    }

    fn read_sources(&mut self, content: &Value) -> Result<()> {
        // 编号不能占用文件里别处声明的 id，否则写明 `model1@2` 的引用会指到重复的那个
        let declared: HashSet<String> = items(content, "sources")
            .filter_map(|source| Some(text(source, "id")?.to_lowercase()))
            .collect();
        for (index, source) in items(content, "sources").enumerate() {
            let Some(id) = text(source, "id") else {
                continue;
            };
            let json_path = format!("sources[{index}]");
            // 与 `.spg` 页面相同：重复的 id 编号，原 id 留给第一个，引用指的就是它
            let mut unique = id.to_string();
            let mut number = 1;
            let is_taken = |name: &str, number: usize| {
                let name = name.to_lowercase();
                self.sources.contains_key(&name) || (number > 1 && declared.contains(&name))
            };
            while is_taken(&unique, number) {
                number += 1;
                unique = format!("{id}@{number}");
            }
            if number > 1 {
                self.document.report(
                    &json_path,
                    format!("source id {id} is used more than once; references use the first one"),
                );
            }
            let id = unique.as_str();
            let fields = self.read_source_model(id, source, &json_path)?;
            let mut custom_fields: HashMap<String, String> = HashMap::new();
            let mut repeats: HashMap<&str, usize> = HashMap::new();
            for (number, field) in items(source, "customFields").enumerate() {
                let (Some(column), Some(raw)) = (text(field, "dbfield"), text(field, "exp")) else {
                    continue;
                };
                let mut site = Site::new(Owner::Page, "");
                if let Some(name) = text(field, "name") {
                    site.attributes.insert("caption".to_string(), name.into());
                }
                let repeat = repeats.entry(column).or_default();
                let local = format!("{id}#customFields.{column}#{repeat}");
                *repeat += 1;
                let field_path = format!("{json_path}.customFields[{number}].exp");
                // 列名重复时说不清引用指哪一个，取第一个并报告；每个公式仍各有节点
                match custom_fields.entry(column.to_lowercase()) {
                    Entry::Vacant(entry) => {
                        entry.insert(local.clone());
                    }
                    Entry::Occupied(_) => self.document.report(
                        &field_path,
                        format!(
                            "source {id} defines the custom field {column} more than once; references use the first one"
                        ),
                    ),
                }
                self.push(&site, Purpose::CustomField, local, raw, &field_path);
            }
            self.sources.insert(
                id.to_lowercase(),
                Source {
                    fields,
                    custom_fields,
                },
            );
            self.read_source_filter(id, source, &json_path);
        }
        Ok(())
    }

    /// 来源指向的模型：物理表，或写在页面里的数据流。
    fn read_source_model(
        &mut self,
        id: &str,
        source: &Value,
        json_path: &str,
    ) -> Result<Option<Arc<ModelFields>>> {
        if let Some(content) = source.get("content").filter(|content| content.is_object()) {
            let target = ModelTarget::embedded(&self.document.path, id, self.project.identity())?;
            let fields = Arc::new(ModelFields::new(target, content.clone()));
            let embedded = self.read_embedded(&fields.target, content, json_path)?;
            self.document.sources.push(UiSource {
                id: id.to_string(),
                model: fields.target.clone(),
                origin: SourceOrigin::Embedded(embedded),
            });
            return Ok(Some(fields));
        }
        let Some(reference) = text(source, "path") else {
            self.document
                .report(json_path, format!("source {id} has no table path"));
            return Ok(None);
        };
        let fields = self.table(reference, json_path);
        if let Some(fields) = &fields {
            self.document.sources.push(UiSource {
                id: id.to_string(),
                model: fields.target.clone(),
                origin: SourceOrigin::Table(reference.to_string()),
            });
        }
        Ok(fields)
    }

    fn read_embedded(
        &mut self,
        own: &ModelTarget,
        content: &Value,
        json_path: &str,
    ) -> Result<EmbeddedModel> {
        let definition = crate::tbl_single::with_all_fields(content.clone());
        let mut inputs = Vec::new();
        for input in super::flow_inputs(content) {
            let input_path = format!("{json_path}.content.{}", input.json_path);
            if let Some(table) = self.table(input.reference, &input_path) {
                inputs.push((input.reference.to_string(), table.target.clone()));
            }
        }
        let content_path = format!("{json_path}.content");
        let path = &self.document.path;
        // 没有绑定项目的旧图不收数据逻辑
        let mut logic = match own.identity {
            TableIdentity::File => flow::parse(self.project, path, own, content, &content_path)?,
            TableIdentity::Name => flow::FlowLogic::default(),
        };
        self.document.unresolved.append(&mut logic.unresolved);
        Ok(EmbeddedModel {
            fields: items(&definition, "dimensions").cloned().collect(),
            inputs,
            logic,
        })
    }

    /// 解析并读取一张物理表；解析不到或读不出来都报告，不中断整个页面。
    fn table(&mut self, reference: &str, json_path: &str) -> Option<Arc<ModelFields>> {
        let resolved = self.project.resolve_table(&self.document.path, reference);
        let problem = match resolved {
            Ok(target) => match self.project.table(&target.path) {
                Ok(table) => return Some(table),
                Err(problem) => format!("{problem:#}"),
            },
            Err(problem) => problem.to_string(),
        };
        self.document.report(json_path, problem);
        None
    }

    /// 来源过滤作用于该来源的每次查询，局部名沿用 `.spg` 的写法。
    fn read_source_filter(&mut self, id: &str, source: &Value, json_path: &str) {
        let Some(filter) = source.get("filter").filter(|filter| is_enabled(filter)) else {
            return;
        };
        let site = Site::new(Owner::Page, "");
        let path = format!("{json_path}.filter");
        if let Some(raw) = text(filter, "exp") {
            let local = format!("{id}#filter#0#exp");
            let path = format!("{path}.exp");
            self.push(&site, Purpose::SourceFilter, local, raw, &path);
            return;
        }
        // 分开写的几条要同时成立；「满足任一条」是一个整体，不能拆开
        if is_alternative(filter) {
            if let Some(raw) = filter_text(filter) {
                let local = format!("{id}#filter#0#exp");
                self.push(&site, Purpose::SourceFilter, local, &raw, &path);
            }
            return;
        }
        for (index, clause) in items(filter, "clauses").enumerate() {
            if let Some(raw) = filter_text(clause) {
                let local = format!("{id}#filter#{index}#clause");
                let clause_path = format!("{path}.clauses[{index}]");
                self.push(&site, Purpose::SourceFilter, local, &raw, &clause_path);
            }
        }
    }

    /// 登记 `node` 之内的全部组件（不含 `node` 自己，除非它就是组件）。
    fn register_components<'v>(
        &mut self,
        node: &'v Value,
        json_path: &str,
        parent: Option<&str>,
        found: &mut Vec<(String, String, &'v Value)>,
    ) -> Result<()> {
        if let Some((id, component_type)) = component_identity(node) {
            // 面板、地图图层的 id 只在所属组件内唯一，类型写作 `panelbook.panel`
            let id = match parent {
                Some(parent) if component_type.contains('.') => format!("{parent}.{id}"),
                _ => id.to_string(),
            };
            let id = self.register_component(node, &id, component_type, json_path, parent)?;
            found.push((id.clone(), json_path.to_string(), node));
            return self.register_nested(node, json_path, Some(&id), found);
        }
        self.register_nested(node, json_path, parent, found)
    }

    fn register_nested<'v>(
        &mut self,
        node: &'v Value,
        json_path: &str,
        parent: Option<&str>,
        found: &mut Vec<(String, String, &'v Value)>,
    ) -> Result<()> {
        match node {
            Value::Array(entries) => {
                for (index, entry) in entries.iter().enumerate() {
                    self.register_nested(entry, &format!("{json_path}[{index}]"), parent, found)?;
                }
            }
            Value::Object(properties) => {
                for (key, value) in properties {
                    let path = format!("{json_path}.{key}");
                    if !CONTAINER_KEYS.contains(&key.as_str()) {
                        self.register_nested(value, &path, parent, found)?;
                    } else if let Value::Array(entries) = value {
                        for (index, entry) in entries.iter().enumerate() {
                            let path = format!("{path}[{index}]");
                            self.register_components(entry, &path, parent, found)?;
                        }
                    } else {
                        self.register_components(value, &path, parent, found)?;
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// 登记一个组件，返回它在图中的 id。同一 id 再次出现时加序号区分：两个组件并成一个
    /// 节点，会把各自的表达式混在一起。
    fn register_component(
        &mut self,
        node: &Value,
        id: &str,
        component_type: &str,
        json_path: &str,
        parent: Option<&str>,
    ) -> Result<String> {
        let mut unique = id.to_string();
        let mut number = 1;
        while !self.taken_ids.insert(unique.clone()) {
            number += 1;
            unique = format!("{id}@{number}");
        }
        if number > 1 {
            self.document
                .duplicate_components
                .push(json_path.to_string());
        }
        page_local_node_id(NodeIdKind::Comp, &self.document.path, &unique)
            .with_context(|| format!("invalid component id at {json_path}"))?;
        // 源文件里按原 id 引用；限定过的 id 也登记，`panelbook1.panel1` 能直接命中
        let raw = text(node, "id").unwrap_or(id).to_lowercase();
        let qualified = unique.to_lowercase();
        if raw != qualified {
            self.component_ids
                .entry(qualified)
                .or_default()
                .push(unique.clone());
        }
        self.component_ids
            .entry(raw)
            .or_default()
            .push(unique.clone());
        self.document.components.push(UiComponent {
            id: unique.clone(),
            component_type: component_type.to_string(),
            json_path: json_path.to_string(),
            parent: parent.map(str::to_string),
            properties: component_properties(node),
        });
        Ok(unique)
    }

    fn read_component(&mut self, id: &str, json_path: &str, node: &Value) {
        let site = Site::new(Owner::Component(id.to_string()), "");
        self.collect(&site, node, json_path);
        self.read_actions(id, json_path, node);
        if let Some(url) = text(node, "url") {
            self.read_embed(id, url, &format!("{json_path}.url"));
        }
    }

    fn read_sheet(&mut self, id: &str, json_path: &str, sheet: &Value) {
        let site = Site::new(Owner::Component(id.to_string()), "");
        if let Some(properties) = sheet.as_object() {
            for (key, value) in properties.iter().filter(|(key, _)| *key != "rows") {
                self.collect(&site.enter(key), value, &format!("{json_path}.{key}"));
            }
        }
        let grid = Grid::new(sheet);
        for cell in grid.cells() {
            let address = cell.address();
            let cell_path = format!("{json_path}.{}", cell.json_path);
            let mut cell_site = site.enter(&address);
            cell_site
                .attributes
                .insert("cell".to_string(), address.clone().into());
            for (key, value) in [
                ("row_label", grid.row_label(cell)),
                ("column_label", grid.column_label(cell)),
                (
                    "aggregation",
                    text(cell.value, "aggregation").map(Into::into),
                ),
                ("display_format", self.format_of(cell.value)),
            ] {
                if let Some(value) = value {
                    cell_site.attributes.insert(key.to_string(), value.into());
                }
            }
            let formula = text(cell.value, "value").filter(|value| value.starts_with('='));
            let local = formula.map(|raw| {
                let local = format!("{id}#{address}#0");
                let path = format!("{cell_path}.value");
                self.push(&cell_site, Purpose::Value, local.clone(), raw, &path);
                local
            });
            for covered in cell.covered_addresses() {
                self.cells.insert((id.to_string(), covered), local.clone());
            }
            if let Some(properties) = cell.value.as_object() {
                for (key, value) in properties {
                    let is_formula = key == "value" && formula.is_some();
                    if is_formula || key == "actions" || holds_components(key, value) {
                        continue;
                    }
                    self.collect(&cell_site.enter(key), value, &format!("{cell_path}.{key}"));
                }
            }
        }
    }

    /// 显示格式：页面内自定义格式给出格式串，平台内置格式只有名称。
    fn format_of(&self, item: &Value) -> Option<String> {
        let name = text(item, "displayFormat")?;
        Some(
            self.formats
                .get(name)
                .map_or(name, String::as_str)
                .to_string(),
        )
    }

    /// 收集 `value` 之内的全部表达式，不进入子组件与动作（它们另有归属）。
    fn collect(&mut self, site: &Site, value: &Value, json_path: &str) {
        match value {
            Value::Object(properties) => {
                if is_structured_filter(value) {
                    if let Some(raw) = filter_text(value) {
                        self.push_numbered(site, site.purpose("", false), &raw, json_path);
                    }
                    return;
                }
                if !is_enabled(value) {
                    return;
                }
                let mut site = site.clone();
                if let (Some(id), Some(_)) = (text(value, "id"), text(value, "exp")) {
                    site.attributes.insert("item_id".to_string(), id.into());
                }
                for (key, child) in properties {
                    let child_path = format!("{json_path}.{key}");
                    if key == "actions" || holds_components(key, child) {
                        continue;
                    }
                    match child {
                        Value::String(text) => {
                            self.collect_text(&site, value, key, text, &child_path);
                        }
                        _ => self.collect(&site.enter(key), child, &child_path),
                    }
                }
            }
            Value::Array(entries) => {
                for (index, entry) in entries.iter().enumerate() {
                    self.collect(site, entry, &format!("{json_path}[{index}]"));
                }
            }
            Value::String(text) => {
                // 数组里的字符串、或整个属性就是一段文字
                for body in expression::macros(text) {
                    self.push_numbered(site, Purpose::Text, body, json_path);
                }
            }
            _ => {}
        }
    }

    fn collect_text(
        &mut self,
        site: &Site,
        holder: &Value,
        key: &str,
        text: &str,
        json_path: &str,
    ) {
        if key == "exp" && !site.property.is_empty() {
            // 数据项的主体，用所在槽位命名；其余属性带上自己的名字
            let site = self.with_item_attributes(site, holder);
            let local = self.push_numbered(&site, site.purpose(key, false), text, json_path);
            if let (Owner::Component(component), Some(id)) = (&site.owner, holder.get("id"))
                && let Some(id) = id.as_str()
            {
                self.data_items
                    .entry((component.clone(), id.to_lowercase()))
                    .or_insert(local);
                if site.property == "field" {
                    self.option_fields
                        .entry(component.clone())
                        .or_default()
                        .push(text.to_string());
                }
            }
            return;
        }
        let named = site.enter(key);
        let is_rule = key == "value" && holder.get("type").is_some_and(|kind| kind == "exp");
        // 动作参数用 `field` 指定取哪个字段的值
        let is_action_field = key == "field" && matches!(site.owner, Owner::Action(..));
        // 跳转传的参数直接写 `combobox1.value`，不带 `=`
        let is_action_value = key == "value" && matches!(site.owner, Owner::Action(..));
        if is_rule
            || is_action_field
            || text.starts_with('=')
            || EXPRESSION_KEYS.contains(&key)
            || self.starts_with_source(text)
            || (is_action_value && self.starts_with_component(text))
        {
            if !text.trim().is_empty() {
                self.push_numbered(&named, named.purpose(key, false), text, json_path);
            }
            return;
        }
        for body in expression::macros(text) {
            self.push_numbered(&named, Purpose::Text, body, json_path);
        }
    }

    /// 以 `<来源 id>.` 开头的文字是字段引用。绑定类属性（`field`、`legend.display` 等）
    /// 直接写字段，没有统一的属性名，也不带 `=`。
    fn starts_with_source(&self, text: &str) -> bool {
        text.split_once('.')
            .is_some_and(|(head, _)| self.sources.contains_key(&head.to_lowercase()))
    }

    fn starts_with_component(&self, text: &str) -> bool {
        text.split_once('.')
            .is_some_and(|(head, _)| self.component_ids.contains_key(&head.to_lowercase()))
    }

    /// 数据项上说明口径与展示的属性；只属于数据项自己的表达式，不传给其中的排序、文字等。
    fn with_item_attributes(&self, site: &Site, item: &Value) -> Site {
        let mut site = site.clone();
        for (key, attribute) in ITEM_ATTRIBUTES {
            let found = match key {
                "displayFormat" => self.format_of(item),
                _ => text(item, key).map(str::to_string),
            };
            if let Some(found) = found {
                site.attributes.insert(attribute.to_string(), found.into());
            }
        }
        site
    }

    fn read_actions(&mut self, component: &str, json_path: &str, node: &Value) {
        for (index, action) in items(node, "actions").enumerate() {
            let id = text(action, "id").map_or_else(|| format!("action{index}"), str::to_string);
            if id.contains('|') {
                self.document.report(
                    json_path,
                    format!("action id contains a reserved separator: {id}"),
                );
                continue;
            }
            let path = format!("{json_path}.actions[{index}]");
            let action_type = text(action, "actionType").unwrap_or_default();
            let enabled = ActionEnabled::of_action(action.get("enabled"));
            // 停用的动作不会执行，只记录它存在
            let is_off = enabled == ActionEnabled::Off;
            if !is_off {
                let owner = Owner::Action(component.to_string(), id.clone());
                self.collect(&Site::new(owner, ""), action, &path);
            }
            self.document.actions.push(UiAction {
                component: component.to_string(),
                id: id.clone(),
                action_type: action_type.to_string(),
                title: text(action, "name").map(str::to_string),
                enabled,
                order: index + 1,
                trigger: text(action, "triggerType").unwrap_or_default().to_string(),
                condition: text(action, "conditionExp").map(str::to_string),
                wait_prev: text(action, "waitPrev").map(str::to_string),
                wait_status: text(action, "waitStatus").map(str::to_string),
                effects: Vec::new(),
                assignments: Vec::new(),
                script_call: ScriptCall::of_action(
                    action_type,
                    text(action, "url"),
                    text(action, "scriptFunction"),
                    items(action, "params").filter_map(|param| text(param, "name")),
                ),
            });
            if is_off {
                continue;
            }
            let effects = self.action_effects(action, action_type, &path);
            let assignments = match action_type {
                "setParamValue" => self.assignments(action, &path),
                _ => Vec::new(),
            };
            if let Some(action) = self.document.actions.last_mut() {
                action.effects = effects;
                action.assignments = assignments;
            }
            if action_type == "link" {
                self.read_link(component, &id, action, &path);
            }
        }
    }

    /// `setParamValue` 赋值的参数；值取自 `value` 或 `field`。
    fn assignments(&mut self, action: &Value, json_path: &str) -> Vec<(String, String)> {
        let mut assignments = Vec::new();
        for (index, param) in items(action, "params").enumerate() {
            let written = text(param, "name").unwrap_or_default();
            match self.params.get(&written.to_lowercase()) {
                Some(name) => {
                    let value = text(param, "value").or_else(|| text(param, "field"));
                    assignments.push((name.clone(), value.unwrap_or_default().to_string()));
                }
                None => self.document.report(
                    &format!("{json_path}.params[{index}]"),
                    format!("setParamValue action refers to a missing parameter: {written}"),
                ),
            }
        }
        assignments
    }

    /// 动作点名的组件。点名了却找不到的要报告：那是页面里失效的配置。
    fn action_effects(
        &mut self,
        action: &Value,
        action_type: &str,
        json_path: &str,
    ) -> Vec<(ActionEffect, String)> {
        let (effect, keys): (_, &[&str]) = match action_type {
            "switchPanel" => (ActionEffect::SwitchesPanel, &["panelbook"]),
            "setComponentProperty" => (ActionEffect::SetsProperty, &["compId"]),
            "exportData" => (ActionEffect::Exports, &["listComponent", "sheet"]),
            "filter" => (ActionEffect::Filters, &["scope"]),
            _ => return Vec::new(),
        };
        let mut effects = Vec::new();
        for key in keys {
            let names: Vec<&str> = match action.get(key) {
                // `sheet` 取 `all` 时是导出全部工作表，不是组件
                Some(Value::String(name)) if name != "all" && !name.is_empty() => vec![name],
                Some(Value::Array(names)) => names.iter().filter_map(Value::as_str).collect(),
                _ => continue,
            };
            for name in names {
                match self.find_component(&[name.to_string()]) {
                    Ok(Some((id, _))) => effects.push((effect, id)),
                    Ok(None) => self.document.report(
                        json_path,
                        format!("{action_type} action refers to a missing component: {name}"),
                    ),
                    Err(problem) => self.document.report(json_path, problem),
                }
            }
        }
        effects
    }

    fn read_link(&mut self, component: &str, action: &str, node: &Value, json_path: &str) {
        let reference = match node.get("path") {
            Some(Value::Number(index)) => index
                .as_u64()
                .and_then(|index| usize::try_from(index).ok())
                .and_then(|index| self.references.get(index))
                .cloned()
                .ok_or_else(|| format!("referenceResources has no entry {index}")),
            Some(Value::String(path)) if !path.is_empty() => Ok(path.clone()),
            _ => Err(ReferenceUnresolved::MissingIndex.to_string()),
        };
        let values = items(node, "data")
            .filter_map(|entry| {
                let value = entry.get("value")?;
                Some((
                    text(entry, "name")?.to_string(),
                    value
                        .as_str()
                        .map_or_else(|| value.to_string(), str::to_string),
                ))
            })
            .collect();
        let resolved = reference
            .and_then(|reference| self.link_target(&reference).map(|found| (reference, found)));
        match resolved {
            Ok((reference, (kind, target))) => {
                let params = self.passed_params(kind, &target, values, json_path);
                self.document.links.push(UiLink {
                    json_path: json_path.to_string(),
                    kind,
                    target,
                    via: LinkVia::Action {
                        component: component.to_string(),
                        action: action.to_string(),
                        reference,
                        params,
                    },
                });
            }
            Err(problem) => self.document.report(json_path, problem),
        }
    }

    /// iframe 的地址指向项目内页面时是内嵌关系，查询串是传给它的参数。
    fn read_embed(&mut self, component: &str, url: &str, json_path: &str) {
        let (reference, query) = url.split_once('?').unwrap_or((url, ""));
        // 地址本身由宏拼出时，运行前不知道指向哪里
        if reference.contains("${") {
            return self.document.report(
                json_path,
                format!("embedded address is computed at runtime: {url}"),
            );
        }
        let (kind, target) = match self.link_target(reference) {
            Ok(found) => found,
            Err(problem) => return self.document.report(json_path, problem),
        };
        let values = split_query(query)
            .filter_map(|pair| pair.split_once('='))
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect();
        let params = self.passed_params(kind, &target, values, json_path);
        self.document.links.push(UiLink {
            json_path: json_path.to_string(),
            kind,
            target,
            via: LinkVia::Embed {
                component: component.to_string(),
                params,
            },
        });
    }

    fn link_target(&self, reference: &str) -> Result<(PageKind, String), String> {
        self.project
            .resolve_page(&self.document.path, reference)
            .map_err(|problem| problem.to_string())
    }

    /// 核对传参是否落在目标页面声明的参数上；不匹配的参数对目标页面没有作用。
    fn passed_params(
        &mut self,
        kind: PageKind,
        target: &str,
        values: Vec<(String, String)>,
        json_path: &str,
    ) -> Vec<PassedParam> {
        if values.is_empty() {
            return Vec::new();
        }
        let declared = match kind {
            PageKind::SuperPage => None,
            PageKind::Ui(_) => match self.project.declared_params(target) {
                Ok(names) => Some(names),
                Err(problem) => {
                    self.document.report(json_path, format!("{problem:#}"));
                    None
                }
            },
        };
        let mut params = Vec::new();
        for (name, value) in values {
            if name.contains('|') {
                self.document.report(
                    json_path,
                    format!("parameter name contains a reserved separator: {name}"),
                );
                continue;
            }
            let is_declared = declared.as_ref().map(|names| names.contains(&name));
            if is_declared == Some(false) {
                self.document.report(
                    json_path,
                    format!("{target} does not declare the parameter {name}"),
                );
            }
            params.push(PassedParam {
                name,
                value,
                declared: is_declared,
            });
        }
        params
    }

    /// 登记一条表达式，按所在属性内的次序编号；返回它的局部名。
    fn push_numbered(
        &mut self,
        site: &Site,
        purpose: Purpose,
        raw: &str,
        json_path: &str,
    ) -> String {
        let prefix = match &site.owner {
            Owner::Page => format!("{PAGE_OWNER}#{}", site.property),
            Owner::Component(id) => format!("{id}#{}", site.property),
            Owner::Action(component, action) if site.property == "conditionExp" => {
                let local = format!("{component}#{action}#conditionExp");
                self.push(site, purpose, local.clone(), raw, json_path);
                return local;
            }
            Owner::Action(component, action) => {
                format!("{component}#{action}.{}", site.property)
            }
        };
        let number = self.occurrences.entry(prefix.clone()).or_default();
        let local = format!("{prefix}#{number}");
        *number += 1;
        self.push(site, purpose, local.clone(), raw, json_path);
        local
    }

    fn push(&mut self, site: &Site, purpose: Purpose, local: String, raw: &str, json_path: &str) {
        let mut attributes = site.attributes.clone();
        if !site.property.is_empty() {
            attributes.insert("property".to_string(), site.property.clone().into());
        }
        self.pending.push(UiExpression {
            local,
            owner: site.owner.clone(),
            purpose,
            raw: raw.to_string(),
            normalized: String::new(),
            json_path: json_path.to_string(),
            attributes,
            references: Vec::new(),
        });
    }

    /// 第二步：名称都登记完之后，逐条解析表达式。
    fn resolve_pending(&mut self) -> Result<()> {
        for mut expression in std::mem::take(&mut self.pending) {
            page_local_node_id(NodeIdKind::Cond, &self.document.path, &expression.local)
                .with_context(|| format!("invalid expression at {}", expression.json_path))?;
            self.resolve_expression(&mut expression);
            self.document.expressions.push(expression);
        }
        Ok(())
    }

    fn resolve_expression(&mut self, expression: &mut UiExpression) {
        let raw = expression.raw.clone();
        let body = raw.strip_prefix('=').unwrap_or(&raw);
        let uses = match expression::names(body) {
            Ok(uses) => uses,
            Err(problem) => {
                expression.normalized = body.trim().to_string();
                return self
                    .document
                    .report(&expression.json_path, format!("{problem}: {raw}"));
            }
        };
        let mut normalized = String::with_capacity(body.len());
        let mut copied = 0;
        for name in uses {
            let found = self
                .resolve_name(&name, &expression.owner)
                .and_then(|found| match found {
                    Some(found) => Ok(found),
                    None => self.resolve_in_context(&name, expression),
                });
            let (symbol, targets) = match found {
                Ok(found) => found,
                Err(problem) => {
                    self.document
                        .report(&expression.json_path, format!("{problem}: {raw}"));
                    continue;
                }
            };
            let attribute = match self.dimension_attribute(&name, expression, &targets) {
                Ok(attribute) => attribute,
                Err(problem) => {
                    // 字段本身已经认出，只是缺了维表那一侧
                    self.document
                        .report(&expression.json_path, format!("{problem}: {raw}"));
                    None
                }
            };
            for target in targets.into_iter().chain(attribute) {
                // 经维表取的属性（`model1.DEPT_ID.dept_id`）有两个字段目标，只按第一个改写
                if let Target::Field {
                    model,
                    name: field_name,
                    ..
                } = &target
                    && copied <= name.span.start
                {
                    let written_with_source =
                        self.sources.contains_key(&name.chain[0].to_lowercase());
                    normalized.push_str(&body[copied..name.span.start]);
                    normalized.push_str(&format!("{}.{field_name}", model.name));
                    for attribute in &name.chain[if written_with_source { 2 } else { 1 }..] {
                        normalized.push('.');
                        normalized.push_str(attribute);
                    }
                    copied = name.span.end;
                }
                let reference = Reference {
                    symbol: symbol.clone(),
                    target,
                };
                if !expression.references.contains(&reference) {
                    expression.references.push(reference);
                }
            }
        }
        normalized.push_str(&body[copied..]);
        expression.normalized = normalized.trim().to_string();
    }

    /// 名称对应的对象。先后次序与平台一致地从近到远：来源、同组件的数据项、参数、组件、
    /// 单元格。区域引用可以对应多个单元格；引用没有公式的单元格时对象为空。都不是时返回 `None`。
    fn resolve_name(
        &self,
        name: &expression::NameUse,
        owner: &Owner,
    ) -> Result<Option<(String, Vec<Target>)>, String> {
        let written = name.chain.join(".");
        let head = name.chain[0].to_lowercase();
        if let Some(source) = self.sources.get(&head) {
            let symbol = format!("model:{written}");
            return Ok(Some((symbol, self.resolve_field(source, &name.chain)?)));
        }
        let component = match owner {
            Owner::Page => "",
            Owner::Component(component) | Owner::Action(component, _) => component,
        };
        if let Some(local) = self.data_items.get(&(component.to_string(), head.clone())) {
            let target = Target::Expression(local.clone());
            return Ok(Some((format!("item:{written}"), vec![target])));
        }
        if let Some(param) = self.params.get(&head) {
            let target = Target::Param(param.clone());
            return Ok(Some((format!("param:{param}"), vec![target])));
        }
        if let Some((id, property)) = self.find_component(&name.chain)? {
            let target = Target::Component { id, property };
            return Ok(Some((format!("component:{written}"), vec![target])));
        }
        if let Some(cells) = self.resolve_cells(name, component) {
            return Ok(Some((format!("cell:{}", cells.0), cells.1)));
        }
        if let Some(property) = head.strip_prefix('$')
            && name.chain.len() > 1
        {
            let property = format!("{property}.{}", name.chain[1..].join("."));
            let symbol = format!("user:{property}");
            return Ok(Some((symbol, vec![Target::User(property)])));
        }
        Ok(None)
    }

    /// 只在特定属性里成立的写法：来源过滤与自定义字段省略来源 id、选项过滤直接写维表的列名、
    /// 排序用 `self` 指代被排序的数据项。
    fn resolve_in_context(
        &self,
        name: &expression::NameUse,
        expression: &UiExpression,
    ) -> Result<(String, Vec<Target>), String> {
        let written = name.chain.join(".");
        let unknown = || format!("unknown name {written} in expression");
        match (&expression.purpose, &expression.owner) {
            (Purpose::SourceFilter | Purpose::CustomField, _) => {
                let id = expression.local.split('#').next().unwrap_or_default();
                let source = self.sources.get(&id.to_lowercase()).ok_or_else(unknown)?;
                let chain: Vec<String> = std::iter::once(id.to_string())
                    .chain(name.chain.iter().cloned())
                    .collect();
                let symbol = format!("model:{}", chain.join("."));
                Ok((symbol, self.resolve_field(source, &chain)?))
            }
            (Purpose::Sort, Owner::Component(component)) if written == "self" => {
                let item = expression
                    .attributes
                    .get("item_id")
                    .and_then(Value::as_str)
                    .ok_or_else(unknown)?;
                let local = self
                    .data_items
                    .get(&(component.clone(), item.to_lowercase()))
                    .ok_or_else(unknown)?;
                let target = Target::Expression(local.clone());
                Ok((format!("item:{item}"), vec![target]))
            }
            (Purpose::ItemFilter, Owner::Component(component)) => {
                let targets = self.resolve_option_column(component, &name.chain[0])?;
                if targets.is_empty() {
                    return Err(unknown());
                }
                Ok((format!("option:{written}"), targets))
            }
            _ => Err(unknown()),
        }
    }

    /// 选项来自字段的维表；字段没有维表时来自字段所在的表。
    fn resolve_option_column(&self, component: &str, column: &str) -> Result<Vec<Target>, String> {
        let mut targets = Vec::new();
        for field in self.option_fields.get(component).into_iter().flatten() {
            let Some((source, key)) = field.split_once('.') else {
                continue;
            };
            let Some(fields) = self
                .sources
                .get(&source.to_lowercase())
                .and_then(|source| source.fields.as_ref())
            else {
                continue;
            };
            let table = self
                .dimension_of(fields, key)?
                .unwrap_or_else(|| fields.clone());
            targets.extend(field_target(&table, column));
        }
        Ok(targets)
    }

    /// 经字段取维表的列，如 `model1.DEPT_ID.dept_id`：表达式同时用到了维表的那一列。
    ///
    /// 日期字段的 `.year` 等也写在这个位置，它们不是列，没有对应对象。
    fn dimension_attribute(
        &self,
        name: &expression::NameUse,
        expression: &UiExpression,
        targets: &[Target],
    ) -> Result<Option<Target>, String> {
        let [Target::Field { model, .. }] = targets else {
            return Ok(None);
        };
        let columns = match self.sources.get(&name.chain[0].to_lowercase()) {
            Some(source) => (source.fields.as_ref(), &name.chain[1..]),
            None if matches!(
                expression.purpose,
                Purpose::SourceFilter | Purpose::CustomField
            ) =>
            {
                let id = expression.local.split('#').next().unwrap_or_default();
                let source = self.sources.get(&id.to_lowercase());
                (
                    source.and_then(|source| source.fields.as_ref()),
                    &name.chain[..],
                )
            }
            None => return Ok(None),
        };
        let (Some(fields), [column, attribute, ..]) = columns else {
            return Ok(None);
        };
        debug_assert_eq!(&fields.target, model);
        let dimension = self.dimension_of(fields, column)?;
        Ok(dimension.and_then(|table| field_target(&table, attribute)))
    }

    /// 字段关联的维表。
    fn dimension_of(
        &self,
        fields: &ModelFields,
        column: &str,
    ) -> Result<Option<Arc<ModelFields>>, String> {
        let Some(reference) = fields.dimension_table(column) else {
            return Ok(None);
        };
        let path = self
            .project
            .resolve_file(&fields.target.path, reference)
            .map_err(|problem| format!("dimension table of {column}: {problem}"))?;
        self.project
            .table(&path)
            .map(Some)
            .map_err(|problem| format!("{problem:#}"))
    }

    fn resolve_field(&self, source: &Source, chain: &[String]) -> Result<Vec<Target>, String> {
        let Some(fields) = &source.fields else {
            return Ok(Vec::new());
        };
        let Some(column) = chain.get(1) else {
            return Ok(vec![Target::Model(fields.target.clone())]);
        };
        if let Some(local) = source.custom_fields.get(&column.to_lowercase()) {
            return Ok(vec![Target::Expression(local.clone())]);
        }
        if let Some(field) = field_target(fields, column) {
            return Ok(vec![field]);
        }
        if column.starts_with('$') {
            // `$ROWCOUNT` 等由平台提供，不是表里的列
            return Ok(vec![Target::Model(fields.target.clone())]);
        }
        Err(format!("{} has no field {column}", fields.target.path))
    }

    /// 组件及其被引用的属性。`panelbook1.panel1` 这样的两段写法优先当作嵌套组件。
    fn find_component(&self, chain: &[String]) -> Result<Option<(String, Option<String>)>, String> {
        for length in (1..=chain.len().min(2)).rev() {
            let key = chain[..length].join(".").to_lowercase();
            match self.component_ids.get(&key).map(Vec::as_slice) {
                None => {}
                Some([id]) => {
                    let property = (chain.len() > length).then(|| chain[length..].join("."));
                    return Ok(Some((id.clone(), property)));
                }
                Some(several) => {
                    return Err(format!("{key} matches {} components", several.len()));
                }
            }
        }
        Ok(None)
    }

    fn resolve_cells(
        &self,
        name: &expression::NameUse,
        sheet: &str,
    ) -> Option<(String, Vec<Target>)> {
        let [first] = name.chain.as_slice() else {
            return None;
        };
        let last = name.range_end.as_ref().unwrap_or(first);
        let addresses = grid::addresses_between(first, last)?;
        let mut targets = Vec::new();
        let mut exists = false;
        for address in addresses {
            if let Some(local) = self.cells.get(&(sheet.to_string(), address)) {
                exists = true;
                targets.extend(local.clone().map(Target::Expression));
            }
        }
        let written = match &name.range_end {
            Some(end) => format!("{first}:{end}"),
            None => first.clone(),
        };
        exists.then_some((written, targets))
    }
}

/// 同时带 `id` 与 `type` 的是组件。
fn field_target(fields: &ModelFields, column: &str) -> Option<Target> {
    fields.column(column).map(|field| Target::Field {
        model: fields.target.clone(),
        field: field.to_string(),
        name: fields.display_name(field).to_string(),
    })
}

fn component_identity(node: &Value) -> Option<(&str, &str)> {
    Some((text(node, "id")?, text(node, "type")?))
}

/// 属性里放的是不是子组件；同名属性也可能装别的东西（如数据项的 `children`）。
fn holds_components(key: &str, value: &Value) -> bool {
    CONTAINER_KEYS.contains(&key)
        && match value {
            Value::Array(entries) => entries
                .iter()
                .any(|entry| component_identity(entry).is_some()),
            _ => component_identity(value).is_some(),
        }
}

fn component_properties(node: &Value) -> Map<String, Value> {
    let mut properties = Map::new();
    for key in COMPONENT_PROPERTIES {
        if let Some(value) = node.get(key).filter(|value| !value.is_null()) {
            properties.insert(key.to_string(), value.clone());
        }
    }
    if let Some(title) = node.get("title").and_then(|title| text(title, "value")) {
        properties.insert("title".to_string(), title.into());
    }
    // 提示文字里常写着口径说明
    if let Some(tooltip) = node
        .get("tooltip")
        .and_then(|tooltip| text(tooltip, "text"))
    {
        properties.insert("tooltip".to_string(), tooltip.into());
    }
    properties
}

fn read_formats(content: &Value) -> HashMap<String, String> {
    items(content, "displayFormats")
        .filter_map(|format| {
            Some((
                text(format, "name")?.to_string(),
                text(format, "format")?.to_string(),
            ))
        })
        .collect()
}

/// 过滤、条件等可以单独停用；停用的不参与计算。
fn is_enabled(value: &Value) -> bool {
    value.get("enabled") != Some(&Value::Bool(false))
}

/// `leftExp`/`operator`/`rightValue` 与 `clauses` 两种结构化写法。
fn is_structured_filter(value: &Value) -> bool {
    value.get("leftExp").is_some() || value.get("clauses").is_some()
}

/// 条件右边的值在表达式里的写法；以 `=` 开头的文字是表达式。
pub(super) fn literal(value: &Value) -> String {
    match value {
        Value::String(text) => match text.strip_prefix('=') {
            Some(expression) => expression.to_string(),
            None => format!("'{}'", text.replace('\'', "''")),
        },
        other => other.to_string(),
    }
}

/// 几个条件满足任一个即可；没有写明时要同时成立。
fn is_alternative(filter: &Value) -> bool {
    filter.get("matchAll") == Some(&Value::Bool(false))
}

/// 生效的过滤项。条件展示与依赖收集共用操作数，路径指到实际写下表达式的位置。
pub(crate) struct SourceClause<'a> {
    pub index: usize,
    pub text: String,
    pub operands: Vec<(String, &'a str)>,
}

pub(crate) fn source_clauses<'a>(
    source: &'a Value,
    index: usize,
) -> impl Iterator<Item = SourceClause<'a>> {
    let filter = source.get("filter").unwrap_or(&Value::Null);
    items(filter, "clauses")
        .enumerate()
        .filter_map(move |(at, clause)| {
            if !is_enabled(filter) || !is_enabled(clause) {
                return None;
            }
            let base = format!("sources[{index}].filter.clauses[{at}]");
            if let Some(raw) = text(clause, "exp") {
                return Some(SourceClause {
                    index: at,
                    text: raw.to_string(),
                    operands: vec![(format!("{base}.exp"), raw)],
                });
            }
            let left = text(clause, "leftExp")?;
            let mut operands = vec![(format!("{base}.leftExp"), left)];
            let operator = text(clause, "operator").unwrap_or("=").trim();
            if !operator.to_ascii_lowercase().starts_with("is ") {
                let mut value = |path: String, item: &'a Value| {
                    if let Some(raw) = item.as_str().and_then(|s| s.strip_prefix('=')) {
                        operands.push((path, raw));
                    }
                };
                match (text(clause, "rightExp"), clause.get("rightValue")) {
                    (Some(raw), _) => operands.push((format!("{base}.rightExp"), raw)),
                    (None, Some(Value::Array(list))) if !list.is_empty() => {
                        for (i, item) in list.iter().enumerate() {
                            value(format!("{base}.rightValue[{i}]"), item);
                        }
                    }
                    (None, Some(item))
                        if !item.is_null() && !item.is_array() && item.as_str() != Some("") =>
                    {
                        value(format!("{base}.rightValue"), item)
                    }
                    // 没有右值的比较不执行。
                    _ => return None,
                }
            }
            Some(SourceClause {
                index: at,
                text: filter_text(clause)?,
                operands,
            })
        })
}

/// 把一项过滤写成一条表达式；停用或为空时没有内容。`exp` 优先于结构化写法。
pub(super) fn filter_text(filter: &Value) -> Option<String> {
    if !is_enabled(filter) {
        return None;
    }
    if let Some(raw) = text(filter, "exp") {
        return Some(raw.to_string());
    }
    if let Some(left) = text(filter, "leftExp") {
        let operator = text(filter, "operator").unwrap_or("=");
        let operator = operator.trim();
        // `is null`、`is not null` 没有右边的值
        if operator.to_ascii_lowercase().starts_with("is ") {
            return Some(format!("{left} {operator}"));
        }
        let right = match (text(filter, "rightExp"), filter.get("rightValue")) {
            (Some(right), _) => right.to_string(),
            (None, Some(Value::Array(values))) => {
                let operator = match operator {
                    "=" | "==" => "in",
                    "!=" | "!==" | "<>" => "not in",
                    other => other,
                };
                let values: Vec<String> = values.iter().map(literal).collect();
                return Some(format!("{left} {operator} ({})", values.join(", ")));
            }
            (None, Some(right)) if !right.is_null() => literal(right),
            _ => "NULL".to_string(),
        };
        return Some(format!("{left} {operator} {right}"));
    }
    let clauses: Vec<String> = items(filter, "clauses").filter_map(filter_text).collect();
    let joiner = match is_alternative(filter) {
        true => " OR ",
        false => " AND ",
    };
    match clauses.as_slice() {
        [] => None,
        [only] => Some(only.clone()),
        several => Some(
            several
                .iter()
                .map(|clause| format!("({clause})"))
                .collect::<Vec<_>>()
                .join(joiner),
        ),
    }
}

/// 按 `&` 拆开查询串，不拆宏里的 `&`。
fn split_query(query: &str) -> impl Iterator<Item = &str> {
    let mut depth = 0usize;
    query
        .split(move |current| {
            match current {
                '{' => depth += 1,
                '}' => depth = depth.saturating_sub(1),
                _ => {}
            }
            current == '&' && depth == 0
        })
        .filter(|pair| !pair.is_empty())
}
