//! 把数据流与表的数据逻辑（[`FlowLogic`]）写进图。表文件、页面内的数据流、看板和报表里的
//! 数据流共用这一份写法。
//!
//! 每个加工步骤一个 `Step` 节点，每条过滤、关联、公式一个 `Condition` 节点，每个输出列用
//! `DerivesFrom` 连到它最初的来源。

use super::{add_edge_with_meta, add_identified_node};
use crate::graph::{EdgeType, NodeType};
use crate::graph_identity::NodeIdKind;
use crate::graph_store::GraphWriteStore;
use crate::ui_sources::ModelTarget;
use crate::ui_sources::flow::{FlowExpression, FlowLogic, FlowStep, FlowTarget, StepInput};
use anyhow::Result;
use serde_json::{Value, json};

/// 写入 `own` 的数据逻辑，返回新写的、归属定义所在文件的节点 id。`own` 与它的列须已在图里。
pub(super) fn write_flow_logic(
    graph: &mut dyn GraphWriteStore,
    own: &ModelTarget,
    logic: &FlowLogic,
) -> Result<Vec<String>> {
    let mut writer = Writer {
        graph,
        own,
        owned: Vec::new(),
    };
    writer.write_params(logic)?;
    // 先登记全部步骤和表达式再连边：它们互相引用
    for step in &logic.steps {
        let id = own.owned_node_id(NodeIdKind::Step, &step.key);
        let meta = Value::Object(step.meta.clone());
        writer.own(id, NodeType::Step, &step.alias, meta)?;
    }
    for expression in &logic.expressions {
        let id = own.owned_node_id(NodeIdKind::Cond, &expression.local);
        let name = format!("{}:{}", expression.purpose.labels().0, expression.local);
        let meta = condition_meta(own, expression, &logic.steps);
        writer.own(id, NodeType::Condition, &name, meta)?;
    }
    for step in &logic.steps {
        writer.link_step(step)?;
    }
    for expression in &logic.expressions {
        writer.link_expression(expression)?;
    }
    for (column, origins) in &logic.columns {
        let field = own.field_node_id(column);
        for origin in origins {
            let target = writer.target(&origin.target)?;
            let via = Some(origin.via.clone());
            writer.edge(&field, &target, EdgeType::DerivesFrom, via, None)?;
        }
    }
    for (column, table, reference) in &logic.dimension_tables {
        writer.refer_model(table)?;
        let (field, table) = (own.field_node_id(column), table.node_id());
        let reference = Some(reference.clone());
        writer.edge(&field, &table, EdgeType::DimensionTable, reference, None)?;
    }
    Ok(writer.owned)
}

struct Writer<'g, 'd> {
    graph: &'g mut dyn GraphWriteStore,
    own: &'d ModelTarget,
    owned: Vec<String>,
}

impl Writer<'_, '_> {
    fn own(&mut self, id: String, node_type: NodeType, name: &str, meta: Value) -> Result<()> {
        let path = self.own.path.clone();
        let name = name.to_string();
        add_identified_node(self.graph, id.clone(), node_type, path, name, Some(meta))?;
        self.owned.push(id);
        Ok(())
    }

    fn edge(
        &mut self,
        from: &str,
        to: &str,
        edge_type: EdgeType,
        field_path: Option<String>,
        meta: Option<Value>,
    ) -> Result<()> {
        add_edge_with_meta(self.graph, from, to, edge_type, field_path, meta)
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
        if self.graph.node_type_of(id)?.is_none() {
            let (path, name) = (path.to_string(), name.to_string());
            add_identified_node(self.graph, id.to_string(), node_type, path, name, meta)?;
        }
        Ok(())
    }

    fn refer_model(&mut self, model: &ModelTarget) -> Result<()> {
        let id = model.node_id();
        self.refer(&id, NodeType::Model, &model.path, &model.name, None)
    }

    fn write_params(&mut self, logic: &FlowLogic) -> Result<()> {
        let model = self.own.node_id();
        for param in &logic.params {
            let id = self.own.owned_node_id(NodeIdKind::Param, &param.name);
            let mut meta = param.meta.clone();
            meta.insert("kind".to_string(), json!("param"));
            let meta = Value::Object(meta);
            self.own(id.clone(), NodeType::Field, &param.name, meta)?;
            self.edge(&model, &id, EdgeType::Contains, None, None)?;
        }
        Ok(())
    }

    fn link_step(&mut self, step: &FlowStep) -> Result<()> {
        let id = self.own.owned_node_id(NodeIdKind::Step, &step.key);
        let model = self.own.node_id();
        self.edge(&model, &id, EdgeType::Contains, None, None)?;
        for (position, input) in step.inputs.iter().enumerate() {
            let (target, reference) = match input {
                StepInput::Step(key) => (self.own.owned_node_id(NodeIdKind::Step, key), None),
                StepInput::Table(table, reference) => {
                    self.refer_model(table)?;
                    (table.node_id(), Some(reference.clone()))
                }
                StepInput::Database {
                    id,
                    table,
                    datasource,
                    schema,
                } => {
                    let mut meta = json!({ "modelType": "DatabaseTable" });
                    for (key, text) in [("datasource", datasource), ("dbSchema", schema)] {
                        if !text.is_empty() {
                            meta[key] = json!(text);
                        }
                    }
                    self.refer(id, NodeType::Model, "database", table, Some(meta))?;
                    (id.clone(), Some(table.clone()))
                }
            };
            let meta = Some(json!({ "position": position + 1 }));
            self.edge(&id, &target, EdgeType::DataflowInternal, reference, meta)?;
        }
        Ok(())
    }

    fn link_expression(&mut self, expression: &FlowExpression) -> Result<()> {
        let id = self.own.owned_node_id(NodeIdKind::Cond, &expression.local);
        let owner = match &expression.step {
            Some(step) => self.own.owned_node_id(NodeIdKind::Step, step),
            None => self.own.node_id(),
        };
        let meta = json!({
            "actor_kind": "condition",
            "operation": "Conditions",
            "condition_type": expression.purpose.labels().0,
        });
        let json_path = Some(expression.json_path.clone());
        self.edge(&id, &owner, EdgeType::DependsOn, json_path, Some(meta))?;
        for (written, target) in &expression.references {
            let target = self.target(target)?;
            let meta = json!({"actor_kind": "condition", "operation": "DependsOn"});
            let written = Some(written.clone());
            self.edge(&id, &target, EdgeType::DependsOn, written, Some(meta))?;
        }
        Ok(())
    }

    /// 被引用对象的节点 id；归属别的文件的对象先确保节点存在。
    fn target(&mut self, target: &FlowTarget) -> Result<String> {
        Ok(match target {
            FlowTarget::Column {
                model,
                column,
                name,
            } => {
                let id = model.field_node_id(column);
                self.refer_model(model)?;
                self.refer(&id, NodeType::Field, &model.path, name, None)?;
                id
            }
            FlowTarget::Expression(local) => self.own.owned_node_id(NodeIdKind::Cond, local),
            FlowTarget::Step(key) => self.own.owned_node_id(NodeIdKind::Step, key),
            FlowTarget::Param(name) => self.own.owned_node_id(NodeIdKind::Param, name),
            FlowTarget::User(property) => {
                let id = format!("user:{property}");
                let meta = json!({"kind": "user_property"});
                let name = format!("${property}");
                self.refer(&id, NodeType::Field, "system", &name, Some(meta))?;
                id
            }
        })
    }
}

fn condition_meta(own: &ModelTarget, expression: &FlowExpression, steps: &[FlowStep]) -> Value {
    let (condition_type, effect_type) = expression.purpose.labels();
    let (owner_type, owner_id) = match &expression.step {
        Some(step) => ("Step", step.as_str()),
        None => ("Model", own.name.as_str()),
    };
    let mut symbols: Vec<&str> = Vec::new();
    for (written, _) in &expression.references {
        if !symbols.contains(&written.as_str()) {
            symbols.push(written);
        }
    }
    let mut meta = expression.attributes.clone();
    let step = steps
        .iter()
        .find(|step| Some(&step.key) == expression.step.as_ref());
    if let Some(step) = step {
        meta.insert("step".to_string(), json!(step.alias));
    }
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
