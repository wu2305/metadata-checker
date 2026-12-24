//! 脚本节点与指向脚本的边。

use super::utils::{add_edge_with_meta, add_node};
use crate::graph::NodeType;
use crate::graph_store::GraphWriteStore;
use crate::graph_write_guard::SchemaGuard;
use crate::scripts::{ScriptFile, ScriptKind, ScriptLinks, script_node_id};
use anyhow::Result;
use serde_json::{Value, json};
use std::collections::BTreeSet;

/// 写入一个脚本文件的节点。
pub fn process_script_file(
    graph: &mut dyn GraphWriteStore,
    script: &ScriptFile,
) -> Result<Vec<String>> {
    let mut guard = SchemaGuard::new(graph, &script.path);
    Ok(vec![write_script(&mut guard, script)?])
}

/// 写入 `source_file` 里的脚本调用；调用方节点必须已经在图里。
pub fn process_script_links(
    graph: &mut dyn GraphWriteStore,
    source_file: &str,
    links: &ScriptLinks,
) -> Result<()> {
    let mut guard = SchemaGuard::new(graph, source_file);
    let mut written = BTreeSet::new();
    for link in &links.links {
        // 被调用的脚本归它自己的文件所有；这里写同样的内容，只为让边有端点
        if written.insert(link.script.path.as_str()) {
            write_script(&mut guard, &link.script)?;
        }
        add_edge_with_meta(
            &mut guard,
            &link.from,
            &script_node_id(&link.script.path),
            link.edge_type.clone(),
            link.function.clone(),
            Some(link.meta.clone()),
        )?;
    }
    Ok(())
}

fn write_script(graph: &mut dyn GraphWriteStore, script: &ScriptFile) -> Result<String> {
    let id = script_node_id(&script.path);
    let name = script.path.rsplit('/').next().unwrap_or(&script.path);
    add_node(
        graph,
        id.clone(),
        NodeType::Script,
        script.path.clone(),
        name.to_string(),
        Some(script_meta(script)),
    )?;
    Ok(id)
}

fn script_meta(script: &ScriptFile) -> Value {
    let mut meta = json!({
        "kind": script.kind.as_str(),
        "content_hash": script.content_hash,
    });
    let facts = match &script.facts {
        Ok(facts) => facts,
        Err(reason) => {
            meta["parse_error"] = json!(reason);
            return meta;
        }
    };
    match script.kind {
        ScriptKind::Backend => {
            let names: BTreeSet<_> = facts.exports.union(&facts.dataflow_hooks).collect();
            meta["entry_names"] = json!(names);
            meta["imports"] = json!(facts.imports);
        }
        ScriptKind::Frontend => {
            let bindings = &facts.bindings;
            let names: BTreeSet<_> = bindings
                .values()
                .chain(&facts.fallback)
                .flat_map(|binding| &binding.functions)
                .collect();
            meta["entry_names"] = json!(names);
            meta["bindings"] = bindings
                .iter()
                .map(|(key, binding)| (key.clone(), json!(binding.functions)))
                .collect::<serde_json::Map<_, _>>()
                .into();
        }
    }
    meta
}
