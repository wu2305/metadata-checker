//! 把 [`crate::superpage::references`] 找到的引用连成边。
//!
//! 主流程按固定的属性表建边，并带上各自的说明；这里补上它没连到的引用，已经连过的不重复写。

use super::{PageScope, add_edge_with_meta, add_node, add_own_param, link_model_reference};
use crate::graph::{EdgeType, NodeType};
use crate::graph_store::GraphWriteStore;
use crate::graph_write_guard::SchemaGuard;
use crate::superpage::SuperPageMetadata;
use crate::superpage::references::{
    PageReference, ReferenceOwner, ReferenceTarget, ReferenceUse, page_references,
};
use anyhow::Result;
use serde_json::json;

/// 为页面里的每个「所属对象 -> 目标」补一条边。
pub(super) fn link_references(
    graph: &mut SchemaGuard<'_>,
    meta: &SuperPageMetadata,
    scope: &PageScope<'_>,
) -> Result<()> {
    for reference in &page_references(meta).found {
        link_reference(graph, reference, scope)?;
    }
    Ok(())
}

fn link_reference(
    graph: &mut SchemaGuard<'_>,
    reference: &PageReference,
    scope: &PageScope<'_>,
) -> Result<()> {
    let page = scope.page;
    let from = reference.owner.node_id(page);
    let is_action = matches!(reference.owner, ReferenceOwner::Action { .. });
    let writes = reference.usage == ReferenceUse::Write;
    let edge_type = match (&reference.target, is_action) {
        (ReferenceTarget::Model { .. }, true) if writes => EdgeType::ActionWrites,
        (ReferenceTarget::Model { .. }, false) if writes => EdgeType::Writes,
        (ReferenceTarget::Component { .. }, true) if reference.usage == ReferenceUse::Control => {
            EdgeType::ActionControlsComponent
        }
        (_, true) => EdgeType::ActionReads,
        (ReferenceTarget::Model { .. }, false) => EdgeType::Reads,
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

    if let ReferenceTarget::Model { source, field } = &reference.target {
        let field = field.as_deref().unwrap_or_default();
        let (target, target_edge) = if field.is_empty() {
            (scope.model_id(source)?, edge_type.clone())
        } else {
            let id = scope.field_id(source, scope.column(source, field))?;
            let on_field = if writes {
                EdgeType::FieldWrite
            } else {
                edge_type.clone()
            };
            (id, on_field)
        };
        if graph.has_edge(&from, &target, &target_edge) {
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

    let (target, field_path) = target_symbol(graph, &reference.target, scope, is_action)?;
    if graph.has_edge(&from, &target, &edge_type) {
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
            (
                system_field(id, format!("$user.{property}"), "user_property")?,
                name,
            )
        }
        ReferenceTarget::SystemVar(name) => {
            let id = format!("system:{name}");
            (
                system_field(id, format!("${name}"), "system_var")?,
                format!("${name}"),
            )
        }
        ReferenceTarget::Model { .. } => anyhow::bail!("model references have their own edges"),
    })
}
