//! 把看板 / 报表 / 门户的解析结果（[`UiDocument`]）写进图。
//!
//! 解析时名称已经全部落到具体对象上，这里只做形状转换：一条表达式一个 `Condition` 节点，
//! 组件对字段的读取再汇总成去重的 `Reads` 边，使「谁用了这个字段」一步可查。

use super::{add_edge_with_meta, add_identified_node};
use crate::graph::{EdgeType, NodeType};
use crate::graph_identity::{NodeIdKind, page_local_node_id};
use crate::graph_store::GraphWriteStore;
use crate::graph_write_guard::SchemaGuard;
use crate::ui_sources::{
    ActionEffect, EmbeddedModel, LinkVia, MenuEntry, ModelTarget, Owner, PageKind, PassedParam,
    Purpose, Reference, SourceOrigin, Target, UiDocument, UiExpression, UiKind, UiLink, Visibility,
    columns,
};
use anyhow::Result;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// 写入一个看板、报表或门户，返回归属该文件的节点 id（排序后）。
///
/// 每次写入都经 [`SchemaGuard`] 核对契约表。
pub fn process_ui_document(
    graph: &mut dyn GraphWriteStore,
    document: &UiDocument,
) -> Result<Vec<String>> {
    let mut guard = SchemaGuard::new(graph, &document.path);
    let mut writer = Writer {
        graph: &mut guard,
        document,
        id: crate::ui_sources::ui_node_id(&document.path),
        owned: BTreeSet::new(),
        referenced: HashSet::new(),
    };
    writer.write()?;
    Ok(writer.owned.into_iter().collect())
}

struct Writer<'g, 'd> {
    graph: &'g mut dyn GraphWriteStore,
    document: &'d UiDocument,
    id: String,
    /// 归属本文件的节点。
    owned: BTreeSet<String>,
    /// 本次已确保存在的、归属别的文件的节点。
    referenced: HashSet<String>,
}

/// 发出边的动作或组件。
struct Actor {
    node_id: String,
    kind: &'static str,
    id: String,
    trigger: Option<String>,
}

impl Actor {
    fn meta(&self, operation: &str, reason: String) -> Map<String, Value> {
        let mut meta = Map::from_iter([
            ("actor_kind".to_string(), json!(self.kind)),
            ("actor_id".to_string(), json!(self.id)),
            ("operation".to_string(), json!(operation)),
            ("reason".to_string(), json!(reason)),
        ]);
        if let Some(trigger) = &self.trigger {
            meta.insert("trigger".to_string(), json!(trigger));
        }
        meta
    }
}

impl Writer<'_, '_> {
    fn write(&mut self) -> Result<()> {
        let document = self.document;
        self.own(
            self.id.clone(),
            NodeType::Ui,
            document.name.clone(),
            Some(ui_meta(document.kind)),
        )?;
        self.write_params()?;
        self.write_sources()?;
        self.write_components()?;
        self.write_actions()?;
        self.write_expressions()?;
        self.write_summaries()?;
        for link in &document.links {
            self.write_link(link)?;
        }
        Ok(())
    }

    /// 写入归属本文件的节点。
    fn own(
        &mut self,
        id: String,
        node_type: NodeType,
        name: String,
        meta: Option<Value>,
    ) -> Result<()> {
        let path = self.document.path.clone();
        add_identified_node(self.graph, id.clone(), node_type, path, name, meta)?;
        self.owned.insert(id);
        Ok(())
    }

    /// 确保归属别的文件的节点存在，供边指向；已经在图里的不动它。
    fn refer(
        &mut self,
        id: &str,
        node_type: NodeType,
        path: &str,
        name: &str,
        meta: Option<Value>,
    ) -> Result<()> {
        if self.owned.contains(id) || !self.referenced.insert(id.to_string()) {
            return Ok(());
        }
        if self.graph.node_type_of(id)?.is_none() {
            let (path, name) = (path.to_string(), name.to_string());
            add_identified_node(self.graph, id.to_string(), node_type, path, name, meta)?;
        }
        Ok(())
    }

    fn edge(
        &mut self,
        from: &str,
        to: &str,
        edge_type: EdgeType,
        field_path: Option<String>,
        meta: Option<Map<String, Value>>,
    ) -> Result<()> {
        let meta = meta.map(Value::Object);
        add_edge_with_meta(self.graph, from, to, edge_type, field_path, meta)
    }

    fn local_id(&self, kind: NodeIdKind, local: &str) -> Result<String> {
        Ok(page_local_node_id(kind, &self.document.path, local)?)
    }

    fn component_id(&self, component: &str) -> Result<String> {
        self.local_id(NodeIdKind::Comp, component)
    }

    fn action_id(&self, component: &str, action: &str) -> Result<String> {
        self.document.action_node_id(component, action)
    }

    fn write_params(&mut self) -> Result<()> {
        for param in &self.document.params {
            let mut meta = json!({"kind": "param", "param_id": param.id, "declared": true});
            if let Some(description) = &param.description {
                meta["description"] = json!(description);
            }
            let id = self.local_id(NodeIdKind::Param, &param.name)?;
            self.own(id, NodeType::Field, param.name.clone(), Some(meta))?;
        }
        Ok(())
    }

    fn write_sources(&mut self) -> Result<()> {
        for source in &self.document.sources {
            let declared = match &source.origin {
                SourceOrigin::Table(reference) => {
                    self.refer_model(&source.model)?;
                    reference.clone()
                }
                SourceOrigin::Embedded(embedded) => {
                    self.write_embedded(&source.model, embedded)?;
                    source.id.clone()
                }
            };
            let page = self.id.clone();
            let mut meta = Map::from_iter([("source_id".to_string(), json!(source.id))]);
            if matches!(source.origin, SourceOrigin::Table(_)) {
                meta.insert("table_path".to_string(), json!(source.model.path));
            }
            let model = source.model.node_id();
            self.edge(
                &page,
                &model,
                EdgeType::UiToTable,
                Some(declared),
                Some(meta),
            )?;
        }
        Ok(())
    }

    fn write_embedded(&mut self, model: &ModelTarget, embedded: &EmbeddedModel) -> Result<()> {
        let model_id = model.node_id();
        let meta = json!({
            "modelType": "DataFlow",
            "embeddedIn": self.document.name,
            "dimensions": embedded.fields,
        });
        self.own(
            model_id.clone(),
            NodeType::Model,
            model.name.clone(),
            Some(meta),
        )?;
        let definition = json!({ "dimensions": embedded.fields });
        for (column, field) in columns(&definition, model.identity) {
            let name = field
                .get("name")
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty());
            let field_id = model.field_node_id(&column);
            self.own(
                field_id.clone(),
                NodeType::Field,
                name.unwrap_or(&column).to_string(),
                Some(field.clone()),
            )?;
            self.edge(&model_id, &field_id, EdgeType::Contains, None, None)?;
        }
        for (reference, input) in &embedded.inputs {
            self.refer_model(input)?;
            let reference = Some(reference.clone());
            self.edge(
                &model_id,
                &input.node_id(),
                EdgeType::DataflowInput,
                reference,
                None,
            )?;
        }
        let written = super::flow::write_flow_logic(self.graph, model, &embedded.logic)?;
        self.owned.extend(written);
        Ok(())
    }

    fn refer_model(&mut self, model: &ModelTarget) -> Result<()> {
        self.refer(
            &model.node_id(),
            NodeType::Model,
            &model.path,
            &model.name,
            None,
        )
    }

    fn write_components(&mut self) -> Result<()> {
        // 先登记全部组件再连边：父组件与被引用组件可能写在后面
        for component in &self.document.components {
            let mut meta = json!({
                "component_type": component.component_type,
                "json_path": component.json_path,
                "properties": component.properties,
            });
            if let Some(parent) = &component.parent {
                meta["parent_id"] = json!(parent);
            }
            let id = self.component_id(&component.id)?;
            self.own(id, NodeType::Component, component.id.clone(), Some(meta))?;
        }
        for component in &self.document.components {
            let id = self.component_id(&component.id)?;
            let page = self.id.clone();
            self.edge(&page, &id, EdgeType::Contains, None, None)?;
            if let Some(parent) = &component.parent {
                let parent = self.component_id(parent)?;
                self.edge(&parent, &id, EdgeType::Contains, None, None)?;
            }
        }
        Ok(())
    }

    fn write_actions(&mut self) -> Result<()> {
        for action in &self.document.actions {
            let id = self.action_id(&action.component, &action.id)?;
            let mut meta = json!({
                "enabled": action.enabled.as_str(),
                "order": action.order,
                "triggerType": action.trigger,
                "condition": null,
                "conditionExp": action.condition,
                "waitPrev": action.wait_prev,
            });
            for (key, value) in [
                ("title", &action.title),
                ("waitStatus", &action.wait_status),
            ] {
                if let Some(text) = value {
                    meta[key] = json!(text);
                }
            }
            let name = format!("{}:{}", action.action_type, action.id);
            self.own(id.clone(), NodeType::Action, name, Some(meta))?;
            let component = self.component_id(&action.component)?;
            self.edge(&component, &id, EdgeType::Triggers, None, None)?;
            let actor = self.action_actor(&action.component, &action.id)?;
            for (effect, target) in &action.effects {
                self.write_effect(&actor, *effect, target)?;
            }
            for (param, value) in &action.assignments {
                let reason = format!("Action sets parameter '{param}'");
                let mut meta = actor.meta("ActionSetsParam", reason);
                meta.insert("target_field".to_string(), json!(param));
                meta.insert("source_expr".to_string(), json!(value));
                let param_id = self.local_id(NodeIdKind::Param, param)?;
                self.edge(
                    &actor.node_id,
                    &param_id,
                    EdgeType::ActionSetsParam,
                    Some(value.clone()),
                    Some(meta),
                )?;
            }
        }
        Ok(())
    }

    fn action_actor(&self, component: &str, action: &str) -> Result<Actor> {
        let node_id = self.action_id(component, action)?;
        let trigger = self
            .document
            .actions
            .iter()
            .find(|candidate| candidate.component == component && candidate.id == action)
            .map(|found| found.trigger.clone());
        Ok(Actor {
            id: node_id.clone(),
            node_id,
            kind: "action",
            trigger,
        })
    }

    fn write_effect(&mut self, actor: &Actor, effect: ActionEffect, target: &str) -> Result<()> {
        let target_id = self.component_id(target)?;
        let (edge_type, operation, verb) = match effect {
            ActionEffect::SwitchesPanel => (
                EdgeType::ActionControlsComponent,
                "ActionControlsComponent",
                "switches panels of",
            ),
            ActionEffect::SetsProperty => (
                EdgeType::ActionControlsComponent,
                "ActionControlsComponent",
                "sets a property of",
            ),
            ActionEffect::Filters => (
                EdgeType::ActionControlsComponent,
                "ActionControlsComponent",
                "filters",
            ),
            ActionEffect::Exports => (EdgeType::ActionReads, "ActionReads", "exports the data of"),
        };
        let mut meta = actor.meta(operation, format!("Action {verb} component '{target}'"));
        let field_path = match effect {
            ActionEffect::Exports => Some(target.to_string()),
            _ => {
                meta.insert("target_component".to_string(), json!(target));
                None
            }
        };
        self.edge(
            &actor.node_id,
            &target_id,
            edge_type,
            field_path,
            Some(meta),
        )
    }

    fn write_expressions(&mut self) -> Result<()> {
        for expression in &self.document.expressions {
            let id = self.local_id(NodeIdKind::Cond, &expression.local)?;
            let name = format!("{}:{}", expression.purpose.labels().0, expression.local);
            let meta = condition_meta(expression);
            self.own(id, NodeType::Condition, name, Some(meta))?;
        }
        for expression in &self.document.expressions {
            let id = self.local_id(NodeIdKind::Cond, &expression.local)?;
            let owner = match &expression.owner {
                Owner::Page => self.id.clone(),
                Owner::Component(component) => self.component_id(component)?,
                Owner::Action(component, action) => self.action_id(component, action)?,
            };
            let (condition_type, _) = expression.purpose.labels();
            let json_path = Some(expression.json_path.clone());
            let meta = Map::from_iter([
                ("actor_kind".to_string(), json!("condition")),
                ("operation".to_string(), json!("Conditions")),
                ("condition_type".to_string(), json!(condition_type)),
            ]);
            self.edge(&id, &owner, EdgeType::DependsOn, json_path, Some(meta))?;
            for reference in &expression.references {
                let target = self.write_target(&reference.target)?;
                let mut meta = Map::from_iter([
                    ("actor_kind".to_string(), json!("condition")),
                    ("operation".to_string(), json!("DependsOn")),
                ]);
                if let Target::Component {
                    property: Some(property),
                    ..
                } = &reference.target
                {
                    meta.insert("target_property".to_string(), json!(property));
                }
                let symbol = Some(reference.symbol.clone());
                self.edge(&id, &target, EdgeType::DependsOn, symbol, Some(meta))?;
            }
        }
        Ok(())
    }

    /// 被引用对象的节点 id；归属别的文件的对象先确保节点存在。
    fn write_target(&mut self, target: &Target) -> Result<String> {
        match target {
            Target::Field { model, field, .. } => {
                let id = model.field_node_id(field);
                if !self.owned.contains(&id) && !self.referenced.contains(&id) {
                    self.refer_model(model)?;
                    // 表到字段的 Contains 由表自己的扫描写入；解析时已确认字段在表里
                    self.refer(&id, NodeType::Field, &model.path, field, None)?;
                }
                Ok(id)
            }
            Target::Model(model) => {
                self.refer_model(model)?;
                Ok(model.node_id())
            }
            Target::Component { id, .. } => self.component_id(id),
            Target::Param(name) => self.local_id(NodeIdKind::Param, name),
            Target::Expression(local) => self.local_id(NodeIdKind::Cond, local),
            Target::User(property) => {
                let id = format!("user:{property}");
                let meta = json!({"kind": "user_property"});
                let name = format!("${property}");
                self.refer(&id, NodeType::Field, "system", &name, Some(meta))?;
                Ok(id)
            }
        }
    }

    /// 组件、动作层面的汇总边：每个「谁 → 用到什么」只留一条，明细在各表达式上。
    fn write_summaries(&mut self) -> Result<()> {
        let custom_fields: HashMap<&str, &UiExpression> = self
            .document
            .expressions
            .iter()
            .filter(|expression| expression.purpose == Purpose::CustomField)
            .map(|expression| (expression.local.as_str(), expression))
            .collect();
        // 键为 (发出者, 目标节点 id)；有序，保证写入顺序确定
        let mut summaries: BTreeMap<(usize, String), (&Owner, Target)> = BTreeMap::new();
        let mut owners: Vec<&Owner> = Vec::new();
        for expression in &self.document.expressions {
            if expression.owner == Owner::Page {
                continue;
            }
            let owner = owners
                .iter()
                .position(|owner| **owner == expression.owner)
                .unwrap_or_else(|| {
                    owners.push(&expression.owner);
                    owners.len() - 1
                });
            for reference in expand_custom_fields(&expression.references, &custom_fields) {
                let node_id = self.write_target(&reference.target)?;
                // 同一对象被多次引用时，不带属性名的那份就够了
                let target = match &reference.target {
                    Target::Component { id, .. } => Target::Component {
                        id: id.clone(),
                        property: None,
                    },
                    other => other.clone(),
                };
                summaries
                    .entry((owner, node_id))
                    .or_insert((&expression.owner, target));
            }
        }
        for ((_, node_id), (owner, target)) in summaries {
            match owner {
                Owner::Page => {}
                Owner::Component(component) => {
                    self.write_component_summary(component, &node_id, &target)?;
                }
                Owner::Action(component, action) => {
                    let actor = self.action_actor(component, action)?;
                    self.write_reads(&actor, EdgeType::ActionReads, &node_id, &target)?;
                }
            }
        }
        Ok(())
    }

    fn write_component_summary(
        &mut self,
        component: &str,
        node_id: &str,
        target: &Target,
    ) -> Result<()> {
        let actor = self.component_actor(component)?;
        let (symbol, key, value) = match target {
            Target::Component { id, .. } if id != component => {
                (format!("comp:{id}"), "target_component", id)
            }
            Target::Param(name) => (format!("param:{name}"), "target_param", name),
            Target::User(property) => (format!("${property}"), "target_user_property", property),
            // 表达式之间的引用只留在表达式上；组件引用自己不算依赖
            Target::Expression(_) | Target::Component { .. } => return Ok(()),
            Target::Field { .. } | Target::Model(_) => {
                return self.write_reads(&actor, EdgeType::Reads, node_id, target);
            }
        };
        let reason = format!("Component '{component}' depends on '{symbol}'");
        let mut meta = actor.meta("DependsOn", reason);
        meta.insert(key.to_string(), json!(value));
        self.edge(
            &actor.node_id,
            node_id,
            EdgeType::DependsOn,
            Some(symbol),
            Some(meta),
        )
    }

    fn component_actor(&self, component: &str) -> Result<Actor> {
        Ok(Actor {
            node_id: self.component_id(component)?,
            kind: "component",
            id: component.to_string(),
            trigger: None,
        })
    }

    fn write_reads(
        &mut self,
        actor: &Actor,
        edge_type: EdgeType,
        node_id: &str,
        target: &Target,
    ) -> Result<()> {
        let (model, field) = match target {
            Target::Field { model, field, .. } => (model, Some(field)),
            Target::Model(model) => (model, None),
            _ => return Ok(()),
        };
        let path = match field {
            Some(field) => format!("{}.{field}", model.name),
            None => model.name.clone(),
        };
        let reason = format!("{} '{}' reads '{path}'", capitalized(actor.kind), actor.id);
        let mut meta = actor.meta("Reads", reason);
        meta.insert("target_model".to_string(), json!(model.name));
        if let Some(field) = field {
            meta.insert("target_field".to_string(), json!(field));
        }
        self.edge(&actor.node_id, node_id, edge_type, Some(path), Some(meta))
    }

    fn write_link(&mut self, link: &UiLink) -> Result<()> {
        let target_id = link.kind.node_id(&link.target);
        let name = std::path::Path::new(&link.target)
            .file_stem()
            .map(|stem| stem.to_string_lossy().to_string())
            .unwrap_or_default();
        let (node_type, meta) = match link.kind {
            PageKind::SuperPage => (NodeType::Page, None),
            PageKind::Ui(kind) => (NodeType::Ui, Some(ui_meta(kind))),
        };
        self.refer(&target_id, node_type, &link.target, &name, meta)?;
        let target = Some(link.target.clone());
        match &link.via {
            LinkVia::Menu(entry) => {
                let page = self.id.clone();
                let meta = self.menu_meta(entry);
                self.edge(&page, &target_id, EdgeType::OpensPage, target, Some(meta))
            }
            LinkVia::Action {
                component,
                action,
                reference,
                params,
            } => {
                let actor = self.action_actor(component, action)?;
                let mut meta = actor.meta("ActionNavigates", format!("Action opens '{name}'"));
                meta.insert("target_model".to_string(), json!(name));
                meta.insert("reference".to_string(), json!(reference));
                let from = &actor.node_id;
                self.edge(
                    from,
                    &target_id,
                    EdgeType::ActionNavigates,
                    target,
                    Some(meta),
                )?;
                self.write_passed_params(&actor, link, params)
            }
            LinkVia::Embed { component, params } => {
                let actor = self.component_actor(component)?;
                let from = &actor.node_id;
                self.edge(from, &target_id, EdgeType::EmbedsPage, target, None)?;
                self.write_passed_params(&actor, link, params)
            }
        }
    }

    fn menu_meta(&self, entry: &MenuEntry) -> Map<String, Value> {
        let visibility = match entry.visibility {
            Visibility::Visible => "visible",
            Visibility::Hidden => "hidden",
            Visibility::Conditional(_) => "conditional",
        };
        let mut meta = Map::from_iter([
            ("device".to_string(), json!(self.document.kind.device())),
            ("menu_path".to_string(), json!(entry.menu_path)),
            ("visibility".to_string(), json!(visibility)),
        ]);
        if let Visibility::Conditional(conditions) = &entry.visibility {
            meta.insert("visible_conditions".to_string(), json!(conditions));
        }
        if let Some(folder) = &entry.via_folder {
            meta.insert("via_folder".to_string(), json!(folder));
        }
        meta
    }

    fn write_passed_params(
        &mut self,
        actor: &Actor,
        link: &UiLink,
        params: &[PassedParam],
    ) -> Result<()> {
        for param in params {
            let id = page_local_node_id(NodeIdKind::Param, &link.target, &param.name)?;
            let meta = match param.declared {
                // 目标页面自己的扫描会写出完整的参数节点
                Some(true) => None,
                Some(false) => Some(json!({"kind": "param", "declared": false})),
                None => Some(json!({"kind": "param"})),
            };
            self.refer(&id, NodeType::Field, &link.target, &param.name, meta)?;
            // 没有声明的参数不归目标页面所有，由传它的页面负责清理
            if param.declared == Some(false) {
                self.owned.insert(id.clone());
            }
            let reason = format!(
                "{} passes parameter '{}'",
                capitalized(actor.kind),
                param.name
            );
            let mut meta = actor.meta("PassesParam", reason);
            meta.insert("target_field".to_string(), json!(param.name));
            meta.insert("source_expr".to_string(), json!(param.value));
            let value = Some(param.value.clone());
            self.edge(
                &actor.node_id,
                &id,
                EdgeType::PassesParam,
                value,
                Some(meta),
            )?;
        }
        Ok(())
    }
}

fn ui_meta(kind: UiKind) -> Value {
    match kind.device() {
        Some(device) => json!({"kind": kind.as_str(), "device": device}),
        None => json!({"kind": kind.as_str()}),
    }
}

fn condition_meta(expression: &UiExpression) -> Value {
    let (condition_type, effect_type) = expression.purpose.labels();
    let is_source_level = matches!(
        expression.purpose,
        Purpose::SourceFilter | Purpose::CustomField
    );
    let (owner_type, owner_id) = match &expression.owner {
        Owner::Page if is_source_level => {
            let source = expression.local.split('#').next().unwrap_or_default();
            ("ModelSource", source.to_string())
        }
        Owner::Page => ("Page", String::new()),
        Owner::Component(component) => ("Component", component.clone()),
        Owner::Action(component, action) => ("Action", format!("{component}:{action}")),
    };
    let mut symbols: Vec<&str> = Vec::new();
    for reference in &expression.references {
        if !symbols.contains(&reference.symbol.as_str()) {
            symbols.push(&reference.symbol);
        }
    }
    let mut meta = expression.attributes.clone();
    for (key, value) in [
        ("condition_type", json!(condition_type)),
        ("effect_type", json!(effect_type)),
        ("subject_type", json!(owner_type)),
        ("raw_expr", json!(expression.raw)),
        ("normalized_expr", json!(expression.normalized)),
        ("json_path", json!(expression.json_path)),
        ("owner_type", json!(owner_type)),
        ("owner_id", json!(owner_id)),
        ("referenced_symbols", json!(symbols)),
    ] {
        meta.insert(key.to_string(), value);
    }
    Value::Object(meta)
}

/// 把对自定义字段的引用展开成它最终用到的对象；自定义字段可以引用自定义字段，循环处停下。
fn expand_custom_fields<'d>(
    references: &'d [Reference],
    custom_fields: &HashMap<&str, &'d UiExpression>,
) -> Vec<&'d Reference> {
    let mut expanded = Vec::new();
    let mut visited: HashSet<&str> = HashSet::new();
    let mut pending: Vec<&Reference> = references.iter().rev().collect();
    while let Some(reference) = pending.pop() {
        match &reference.target {
            Target::Expression(local) => {
                if let Some(custom) = custom_fields.get(local.as_str())
                    && visited.insert(local)
                {
                    pending.extend(custom.references.iter().rev());
                }
            }
            _ => expanded.push(reference),
        }
    }
    expanded
}

fn capitalized(kind: &str) -> &'static str {
    match kind {
        "action" => "Action",
        _ => "Component",
    }
}
