//! 把 [`crate::superpage::references`] 找到的引用连成边。
//!
//! 主流程按固定的属性表建边，并带上各自的说明；这里补上它没连到的引用，已经连过的不重复写。

use super::{
    PageScope, add_edge_with_meta, add_identified_node, add_node, add_own_param,
    ensure_referenced_nodes, link_model_reference,
};
use crate::conditions::{ConditionRecord, OwnerType};
use crate::graph::{EdgeType, NodeType};
use crate::graph_store::GraphWriteStore;
use crate::graph_write_guard::SchemaGuard;
use crate::superpage::references::{
    PageReference, PageReferences, ReferenceOwner, ReferenceTarget, ReferenceUse, SourceExpression,
};
use crate::ui_sources::ModelTarget;
use anyhow::{Context, Result};
use serde_json::json;
use std::collections::{HashMap, HashSet};

/// 按引用角色补齐页面的依赖边。
pub(super) fn link_references(
    graph: &mut SchemaGuard<'_>,
    references: &PageReferences,
    scope: &PageScope<'_>,
) -> Result<()> {
    let mut linked = Linked::default();
    for reference in references.found.iter().filter(|found| !found.to_itself) {
        link_reference(graph, reference, scope, &mut linked)?;
    }
    Ok(())
}

/// 引用收集连过的边，以及各自来自哪些属性。
#[derive(Default)]
struct Linked(HashMap<(String, String, EdgeType), HashSet<String>>);

impl Linked {
    /// 这处引用是否要连边：主流程已经连过的不再连；同一对象在几个属性里引用同一目标，
    /// 组件属性与动作读取按 source_field 区分。同一列表可以同时提供勾选行并作为表单根。
    /// 写入、控制仍按动作与目标合并，同一个属性重复列出同一目标也只记一次。
    fn is_new(
        &mut self,
        graph: &SchemaGuard<'_>,
        (from, to, edge_type): (&str, &str, &EdgeType),
        reference: &PageReference,
    ) -> bool {
        let link = (from.to_string(), to.to_string(), edge_type.clone());
        let place = match &reference.target {
            target @ ReferenceTarget::Component { .. } => {
                format!("{}:{}", reference.key, target.symbol())
            }
            _ => reference.key.clone(),
        };
        match self.0.get_mut(&link) {
            Some(places) => {
                (matches!(reference.owner, ReferenceOwner::Component(_))
                    || *edge_type == EdgeType::ActionReads)
                    && places.insert(place)
            }
            None if graph.has_edge(from, to, edge_type) => false,
            None => {
                self.0.insert(link, HashSet::from([place]));
                true
            }
        }
    }
}

/// 条件表达式引用的对象，按写下的次序，不重复。
///
/// 条件与组件、动作的引用用同一份解释，图里不会对同一条表达式有两种说法。
///
/// # Errors
///
/// 引用收集没有读过这条表达式时报错：此时说「没有引用」等于丢掉它们。
pub(super) fn condition_targets(
    condition: &ConditionRecord,
    references: &PageReferences,
    sources: &[SourceExpression],
) -> Result<Vec<(ReferenceTarget, String)>> {
    let mut targets: Vec<(ReferenceTarget, String)> = Vec::new();
    if condition.raw_expr.trim().is_empty() {
        return Ok(targets);
    }
    let path = &condition.json_path;
    let not_read = || format!("the expression at {path} was not searched for references");
    let mut add = |target: &ReferenceTarget, location: &str| {
        if !targets.iter().any(|(known, _)| known == target) {
            targets.push((target.clone(), location.to_string()));
        }
    };
    if condition.owner_type == OwnerType::ModelSource {
        // 同一过滤项可能有多个操作数。按完整的项路径归组，不能把相邻过滤项合并。
        let clause = path.strip_suffix(".leftExp");
        let mut read = false;
        for expression in sources {
            let location = &expression.json_path;
            if location == path
                || clause.is_some_and(|base| {
                    location
                        .strip_prefix(base)
                        .is_some_and(|suffix| suffix.starts_with(".right"))
                })
            {
                read |= location == path;
                for (_, target) in &expression.references {
                    add(target, location);
                }
            }
        }
        if !read {
            anyhow::bail!(not_read());
        }
    } else {
        for reference in references.at(path).with_context(not_read)? {
            add(&reference.target, path);
        }
    }
    Ok(targets)
}

/// 为条件引用的每个对象连一条 `DependsOn`。
pub(super) fn link_condition(
    graph: &mut dyn GraphWriteStore,
    condition_id: &str,
    condition: &ConditionRecord,
    targets: &[(ReferenceTarget, String)],
    scope: &PageScope<'_>,
) -> Result<()> {
    for (target, location) in targets {
        let symbol = target.symbol();
        let mut meta = json!({
            "reason": format!(
                "Condition '{}' depends on symbol '{symbol}'",
                condition.condition_id
            ),
            "actor_kind": "condition",
            "actor_id": condition.condition_id,
            "operation": "DependsOn",
            "source_expr": condition.raw_expr,
            "json_path": location,
        });
        let nodes = match target {
            ReferenceTarget::Model { source, field } => {
                let field = field.as_deref().unwrap_or_default();
                let nodes = ensure_referenced_nodes(
                    graph,
                    source,
                    scope.column(source, field, false),
                    scope,
                )?;
                let own = nodes.field_id.into_iter().chain([nodes.model_id]);
                own.chain(dimension_column_nodes(graph, target, scope)?)
                    .collect()
            }
            ReferenceTarget::OptionColumn {
                source,
                field,
                column,
            } => {
                let mut nodes = option_column_nodes(graph, source, field, column, scope)?;
                nodes.extend(dimension_column_nodes(graph, target, scope)?);
                nodes
            }
            other => {
                if let ReferenceTarget::Component {
                    property: Some(property),
                    ..
                } = other
                {
                    meta["target_property"] = json!(property);
                }
                vec![target_symbol(graph, other, scope, false)?.0]
            }
        };
        for node in nodes {
            let (symbol, meta) = (Some(symbol.clone()), Some(meta.clone()));
            add_edge_with_meta(
                graph,
                condition_id,
                &node,
                EdgeType::DependsOn,
                symbol,
                meta,
            )?;
        }
    }
    Ok(())
}

/// 选项列表的列与它所在的表；表或列找不到时为空，由扫描诊断报告。
fn option_column_nodes(
    graph: &mut dyn GraphWriteStore,
    source: &str,
    field: &str,
    column: &str,
    scope: &PageScope<'_>,
) -> Result<Vec<String>> {
    let Ok((table, key, name)) = scope.sources.option_column(source, field, column) else {
        return Ok(Vec::new());
    };
    column_nodes(graph, table, key, name)
}

/// 引用再取维表属性时（`客户.名称`）用到的维表列，以及它们所在的表；其他引用为空。
pub(super) fn dimension_column_nodes(
    graph: &mut dyn GraphWriteStore,
    target: &ReferenceTarget,
    scope: &PageScope<'_>,
) -> Result<Vec<String>> {
    let mut ids = Vec::new();
    for (table, key) in scope.sources.dimension_columns(target) {
        ids.extend(column_nodes(
            graph,
            &table.target,
            key,
            table.display_name(key),
        )?);
    }
    Ok(ids)
}

/// 表的一列和表自己的节点，还没有就先建；它们的内容由表文件自己的扫描补全。
fn column_nodes(
    graph: &mut dyn GraphWriteStore,
    table: &ModelTarget,
    key: &str,
    name: &str,
) -> Result<Vec<String>> {
    let nodes = [
        (table.field_node_id(key), NodeType::Field, name),
        (table.node_id(), NodeType::Model, table.name.as_str()),
    ];
    let mut ids = Vec::new();
    for (id, node_type, name) in nodes {
        if graph.node_type_of(&id)?.is_none() {
            let (path, name) = (table.path.clone(), name.to_string());
            add_identified_node(graph, id.clone(), node_type, path, name, None)?;
        }
        ids.push(id);
    }
    Ok(ids)
}

fn link_reference(
    graph: &mut SchemaGuard<'_>,
    reference: &PageReference,
    scope: &PageScope<'_>,
    linked: &mut Linked,
) -> Result<()> {
    let page = scope.page;
    let from = reference.owner.node_id(page);
    if reference.key == "submitField"
        && let ReferenceOwner::Component(id) = &reference.owner
        && let ReferenceTarget::Model {
            source,
            field: Some(column),
        } = &reference.target
    {
        return super::link_submit_field(graph, &from, id, source, column, scope);
    }
    let is_action = matches!(reference.owner, ReferenceOwner::Action { .. });
    let writes = reference.usage == ReferenceUse::Write;
    let edge_type = match (&reference.target, is_action) {
        (ReferenceTarget::Model { .. }, true) if writes => EdgeType::ActionWrites,
        (ReferenceTarget::Model { .. }, false) if writes => EdgeType::Writes,
        (ReferenceTarget::Component { .. }, true) if reference.usage == ReferenceUse::Control => {
            EdgeType::ActionControlsComponent
        }
        (_, true) => EdgeType::ActionReads,
        (ReferenceTarget::Model { .. } | ReferenceTarget::OptionColumn { .. }, false) => {
            EdgeType::Reads
        }
        (_, false) => EdgeType::DependsOn,
    };
    // 一个页面有上千条这样的边，边的两端、类型和 field_path 已经说明的内容不再重复写。
    let mut edge_meta = json!({
        "source_expr": reference.text,
        "source_field": reference.key,
        "json_path": reference.json_path,
    });
    if writes {
        // FieldWrite 也用于校验和加载，要靠 operation 区分
        edge_meta["operation"] = json!(format!("{edge_type:?}"));
    }

    // 写入的是本表的列，不会写到维表里
    if !writes {
        let columns = dimension_column_nodes(graph, &reference.target, scope)?;
        for node in columns {
            if linked.is_new(graph, (&from, &node, &edge_type), reference) {
                let (written, meta) = (Some(reference.target.written()), Some(edge_meta.clone()));
                add_edge_with_meta(graph, &from, &node, edge_type.clone(), written, meta)?;
            }
        }
    }

    if let ReferenceTarget::Model { source, field } = &reference.target {
        let field = field.as_deref().unwrap_or_default();
        let (target, target_edge) = if field.is_empty() {
            (scope.model_id(source)?, edge_type.clone())
        } else {
            let id = scope.field_id(source, scope.column(source, field, writes))?;
            let on_field = if writes {
                EdgeType::FieldWrite
            } else {
                edge_type.clone()
            };
            (id, on_field)
        };
        if !linked.is_new(graph, (&from, &target, &target_edge), reference) {
            return Ok(());
        }
        edge_meta["target_model"] = json!(source);
        if reference.from_context && !is_action {
            edge_meta["bare_symbol"] = json!(field);
            edge_meta["resolution"] = json!("inherited_container_data_context");
        }
        let field_edge = if writes {
            EdgeType::FieldWrite
        } else {
            edge_type.clone()
        };
        let edge_types = (edge_type, field_edge);
        return link_model_reference(graph, &from, source, field, edge_types, &edge_meta, scope);
    }

    if let ReferenceTarget::OptionColumn {
        source,
        field,
        column,
    } = &reference.target
    {
        for node in option_column_nodes(graph, source, field, column, scope)? {
            if linked.is_new(graph, (&from, &node, &edge_type), reference) {
                let (written, meta) = (Some(column.clone()), Some(edge_meta.clone()));
                add_edge_with_meta(graph, &from, &node, edge_type.clone(), written, meta)?;
            }
        }
        return Ok(());
    }

    let (target, field_path) = target_symbol(graph, &reference.target, scope, is_action)?;
    if !linked.is_new(graph, (&from, &target, &edge_type), reference) {
        return Ok(());
    }
    // 控制类的边只说明动作作用于哪个组件，契约里没有 field_path。
    let field_path = (edge_type != EdgeType::ActionControlsComponent).then_some(field_path);
    add_edge_with_meta(
        graph,
        &from,
        &target,
        edge_type,
        field_path,
        Some(edge_meta),
    )
}

/// 组件、参数、用户属性、系统变量的节点 id 与边上记录的写法；后三种节点在被引用时才建。
pub(super) fn target_symbol(
    graph: &mut dyn GraphWriteStore,
    target: &ReferenceTarget,
    scope: &PageScope<'_>,
    is_action: bool,
) -> Result<(String, String)> {
    let mut system_field = |id: String, name: String, kind: &str| {
        let meta = json!({ "kind": kind });
        add_node(
            graph,
            id.clone(),
            NodeType::Field,
            "system".into(),
            name,
            Some(meta),
        )
        .map(|()| id)
    };
    Ok(match target {
        ReferenceTarget::Component { id, property } => {
            // 动作的边只记组件 id，见契约表 ActionReads 的 field_path 说明。
            let written = match property.as_deref() {
                _ if is_action => id.clone(),
                Some(property) => format!("comp:{id}.{property}"),
                None => format!("comp:{id}.value"),
            };
            (format!("comp:{}|{id}", scope.page), written)
        }
        ReferenceTarget::Param(id) => (add_own_param(graph, scope, id)?, format!("param:{id}")),
        ReferenceTarget::UserProperty(property) => {
            let name = format!("${property}");
            let id = format!("user:{property}");
            (system_field(id, name.clone(), "user_property")?, name)
        }
        ReferenceTarget::SystemVar(name) => {
            let id = format!("system:{name}");
            (
                system_field(id, format!("${name}"), "system_var")?,
                format!("${name}"),
            )
        }
        ReferenceTarget::Model { .. } | ReferenceTarget::OptionColumn { .. } => {
            anyhow::bail!("references to columns have their own edges")
        }
    })
}
