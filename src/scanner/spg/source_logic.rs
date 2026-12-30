//! 页面数据源自己的逻辑：自定义字段的公式、传给表或数据流的参数，以及自动过滤它的组件。

use super::references::{dimension_column_nodes, target_symbol};
use super::{PageScope, add_edge_with_meta, add_identified_node, ensure_referenced_nodes};
use crate::graph::{EdgeType, NodeType};
use crate::graph_identity::NodeIdKind;
use crate::graph_store::GraphWriteStore;
use crate::superpage::SuperPageMetadata;
use crate::superpage::references::{
    ReferenceTarget, SourceExpression, SourceRole, source_expressions,
};
use anyhow::Result;
use serde_json::json;

/// 每条公式、每个传出的参数一个 `Condition` 节点，返回它们的 id。
pub(super) fn write_source_logic(
    graph: &mut dyn GraphWriteStore,
    meta: &SuperPageMetadata,
    scope: &PageScope<'_>,
) -> Result<Vec<String>> {
    let mut written = Vec::new();
    for expression in source_expressions(meta) {
        written.extend(write_expression(graph, &expression, scope)?);
    }
    Ok(written)
}

fn write_expression(
    graph: &mut dyn GraphWriteStore,
    expression: &SourceExpression,
    scope: &PageScope<'_>,
) -> Result<Option<String>> {
    let source = &expression.source;
    let (condition_type, effect_type, place) = match &expression.role {
        SourceRole::CustomField { column, .. } => (
            "CustomFieldExp",
            "Compute",
            format!("customFields.{column}"),
        ),
        SourceRole::Param(name) => ("SourceParam", "PassParam", format!("params.{name}")),
        // 由主流程和其他条件一起写
        SourceRole::Filter => return Ok(None),
        SourceRole::AutoFilter(component) => {
            ("AutoFilter", "Filter", format!("autoFilter.{component}"))
        }
        SourceRole::AutoSort(component) => ("AutoSort", "Sort", format!("autoSort.{component}")),
    };
    // 只为传参数或自定义字段声明的数据源，此前可能还没有节点
    let owner = ensure_referenced_nodes(graph, source, "", false, scope)?.model_id;
    let local = format!("{source}#{place}#0");
    let id = format!("cond:{}|{local}", scope.page);
    let symbols: Vec<&str> = expression
        .references
        .iter()
        .map(|(written, _)| written.as_str())
        .collect();
    let mut node_meta = json!({
        "condition_type": condition_type,
        "effect_type": effect_type,
        "subject_type": "ModelSource",
        "raw_expr": expression.raw,
        "normalized_expr": expression.raw,
        "json_path": expression.json_path,
        "owner_type": "ModelSource",
        "owner_id": source,
        "referenced_symbols": symbols,
    });
    if let SourceRole::CustomField {
        caption: Some(caption),
        ..
    } = &expression.role
    {
        node_meta["caption"] = json!(caption);
    }
    let page = scope.page.to_string();
    let name = format!("{condition_type}:{local}");
    add_identified_node(
        graph,
        id.clone(),
        NodeType::Condition,
        page.clone(),
        name,
        Some(node_meta),
    )?;
    let owner_meta = json!({
        "actor_kind": "condition",
        "operation": "Conditions",
        "condition_type": condition_type,
    });
    add_edge_with_meta(
        graph,
        &id,
        &owner,
        EdgeType::DependsOn,
        Some(expression.json_path.clone()),
        Some(owner_meta),
    )?;

    match &expression.role {
        SourceRole::CustomField { column, caption } => {
            let field = scope.field_id(source, column)?;
            let caption = caption.clone().unwrap_or_else(|| column.clone());
            let definition = json!({
                "name": caption,
                "dbfield": column,
                "exp": expression.raw,
            });
            add_identified_node(
                graph,
                field.clone(),
                NodeType::Field,
                page,
                caption,
                Some(definition),
            )?;
            add_edge_with_meta(graph, &owner, &field, EdgeType::Contains, None, None)?;
            let via = Some(column.clone());
            add_edge_with_meta(graph, &field, &id, EdgeType::DerivesFrom, via, None)?;
        }
        SourceRole::Param(name) => {
            // 表没有声明的参数由扫描诊断报告
            let fields = scope.sources.fields_of(source);
            if let Some(fields) = fields.filter(|fields| fields.declares_param(name)) {
                let target = &fields.target;
                let param = target.owned_node_id(NodeIdKind::Param, name);
                let path = target.path.clone();
                if graph.node_type_of(&param)?.is_none() {
                    let meta = Some(json!({"kind": "param"}));
                    let field = NodeType::Field;
                    add_identified_node(graph, param.clone(), field, path, name.clone(), meta)?;
                }
                let value = Some(expression.raw.clone());
                add_edge_with_meta(graph, &id, &param, EdgeType::PassesParam, value, None)?;
            }
        }
        SourceRole::Filter | SourceRole::AutoFilter(_) | SourceRole::AutoSort(_) => {}
    }

    for (written, target) in &expression.references {
        let mut nodes = dimension_column_nodes(graph, target, scope)?;
        nodes.push(match target {
            ReferenceTarget::Model { source, field } => match field {
                Some(field) => {
                    let nodes = ensure_referenced_nodes(graph, source, field, false, scope)?;
                    nodes.field_id.unwrap_or(nodes.model_id)
                }
                None => scope.model_id(source)?,
            },
            other => target_symbol(graph, other, scope, false)?.0,
        });
        for node in nodes {
            let meta = json!({"actor_kind": "condition", "operation": "DependsOn"});
            add_edge_with_meta(
                graph,
                &id,
                &node,
                EdgeType::DependsOn,
                Some(written.clone()),
                Some(meta),
            )?;
        }
    }
    Ok(Some(id))
}
