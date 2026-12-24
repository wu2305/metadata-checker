use super::utils::add_column_aliases;
use super::{add_edge_with_meta, add_node};
use crate::graph::{EdgeType, NodeType};
use crate::graph_identity::{NodeIdKind, global_node_id};
use crate::graph_store::GraphWriteStore;
use crate::graph_write_guard::SchemaGuard;
use anyhow::{Context, Result, bail};
use std::collections::HashMap;
use std::path::Path;

/// 只接受对象根。文件读不出来与显式清空字段是两种不同的状态。
pub(super) fn parse_table_metadata(rel_path: &str, content: &str) -> Result<serde_json::Value> {
    if content.trim().is_empty() {
        bail!("Table metadata file {rel_path} is empty (not a valid table definition)");
    }
    let value: serde_json::Value = serde_json::from_str(content)
        .with_context(|| format!("Failed to parse table metadata JSON for {rel_path}"))?;
    if !value.is_object() {
        bail!("Table metadata file {rel_path} must have a JSON object root");
    }
    Ok(value)
}

pub fn process_tbl_file_from_string(
    graph: &mut dyn GraphWriteStore,
    rel_path: &str,
    content: &str,
) -> Result<Vec<String>> {
    process_tbl_file_with_schema(graph, rel_path, content, crate::graph_schema::schema())
}

/// 同 [`process_tbl_file_from_string`]，但写入校验对照指定的契约表（用途同
/// `process_spg_file_with_schema`：让测试能对整条扫描路径验证违规被拒收）。
///
/// L0 写入校验：本文件写出的每个节点和边先过 [`SchemaGuard`]，违规即返回错误
/// （含文件、节点或边、原因），不转发给存储。
pub fn process_tbl_file_with_schema(
    graph: &mut dyn GraphWriteStore,
    rel_path: &str,
    content: &str,
    schema: &crate::graph_schema::GraphSchema,
) -> Result<Vec<String>> {
    let mut guard = SchemaGuard::with_schema(graph, schema, rel_path);
    // 遮蔽入参：下面的函数体原样使用 `graph`，写入全部经过守卫
    let graph: &mut dyn GraphWriteStore = &mut guard;
    let mut node_ids = std::collections::HashSet::new();
    // 度量并入 `dimensions`：下文凡是读 `dimensions` 的地方拿到的都是全部字段
    let value = crate::tbl_single::with_all_fields(parse_table_metadata(rel_path, content)?);

    // Use file stem as model identifier
    let model_name = Path::new(rel_path)
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "unknown".to_string());

    // 在首次写入前校验所有会生成全局身份的输入，避免后续字段失败留下半份图。
    validate_table_identities(&value, &model_name)?;

    let model_id = format!("model:{}", model_name);
    let is_dataflow = value.get("dataFlow").is_some();
    let model_type = if is_dataflow { "DataFlow" } else { "App" };

    let mut model_meta = serde_json::json!({"modelType": model_type});
    // 显式空串 = 未落表数据流；缺省键是另一回事（语义未确认），不在此断言。
    // 后面的 DataFlow 元数据增强会重建 meta 再 upsert，必须把这个标记带过去。
    let unlanded = is_dataflow && has_empty_db_table_name(&value);
    if unlanded && let Some(obj) = model_meta.as_object_mut() {
        obj.insert("landed".to_string(), serde_json::json!(false));
    }
    // Store dimensions in model meta so chain lineage can resolve field mappings
    if let Some(dims) = value.get("dimensions")
        && let Some(obj) = model_meta.as_object_mut()
    {
        obj.insert("dimensions".to_string(), dims.clone());
    }
    add_node(
        graph,
        model_id.clone(),
        NodeType::Model,
        rel_path.to_string(),
        model_name.clone(),
        Some(model_meta),
    )?;
    node_ids.insert(model_id.clone());

    // Process dimensions (fields)
    if let Some(dimensions) = value.get("dimensions").and_then(|d| d.as_array()) {
        for dim in dimensions {
            if let Some(name) = dim.get("name").and_then(|n| n.as_str()) {
                let field_id = format!("field:{}.{}", model_name, name);
                let mut field_meta = dim.clone();
                // 添加字段来源信息到 meta
                if let Some(input_field) = dim.get("inputField").and_then(|v| v.as_str())
                    && let Some(obj) = field_meta.as_object_mut()
                {
                    obj.insert(
                        "source_input_field".to_string(),
                        serde_json::json!(input_field),
                    );
                }
                if let Some(exp) = dim.get("exp").and_then(|v| v.as_str())
                    && let Some(obj) = field_meta.as_object_mut()
                {
                    obj.insert("source_expr".to_string(), serde_json::json!(exp));
                    // 粗粒度解析表达式中的字段引用
                    let refs = crate::superpage::parse_expression_refs(exp);
                    let ref_models: Vec<String> = refs
                        .iter()
                        .filter_map(|r| match r {
                            crate::superpage::RefType::ModelField(m, _) => Some(m.clone()),
                            _ => None,
                        })
                        .collect();
                    if !ref_models.is_empty() {
                        obj.insert(
                            "source_expr_models".to_string(),
                            serde_json::json!(ref_models),
                        );
                    }
                }
                add_node(
                    graph,
                    field_id.clone(),
                    NodeType::Field,
                    rel_path.to_string(),
                    name.to_string(),
                    Some(field_meta),
                )?;
                node_ids.insert(field_id.clone());
                add_edge_with_meta(graph, &model_id, &field_id, EdgeType::Contains, None, None)?;
            }
        }
    }

    add_column_aliases(
        graph,
        rel_path,
        &model_name,
        value.get("dimensions"),
        |field| {
            let local = format!("{model_name}.{field}");
            Ok(global_node_id(NodeIdKind::Field, &local)?)
        },
    )?;

    // Process output physical table (dbTableName) for both App and DataFlow。
    // 空串表示未落表的数据流：没有输出物理表，所以不建输出边与输出字段
    // （模型节点上有 `landed: false`），而不是让整次建图因 `model:` 身份为空而中止。
    if let Some(db_table_name) = output_table_name(&value) {
        let output_model_id = format!("model:{}", db_table_name);
        let db_table_path = format!("{}.tbl", db_table_name);
        // 写入端会保留已有 DataFlow/App modelType，避免物理表占位覆盖真实模型。
        let output_meta = Some(serde_json::json!({"modelType": "PhysicalTable"}));
        add_node(
            graph,
            output_model_id.clone(),
            NodeType::Model,
            db_table_path.clone(),
            db_table_name.to_string(),
            output_meta,
        )?;
        add_edge_with_meta(
            graph,
            &model_id,
            &output_model_id,
            EdgeType::OutputsTo,
            Some(db_table_name.to_string()),
            None,
        )?;
        // Also create field nodes for the output physical table so field-level lineage works
        if let Some(dims) = value.get("dimensions").and_then(|d| d.as_array()) {
            for dim in dims {
                if let Some(name) = dim.get("name").and_then(|n| n.as_str()) {
                    let field_id = format!("field:{}.{}", db_table_name, name);
                    let mut field_meta = dim.clone();
                    // 粗粒度解析表达式中的字段引用（如果有exp）
                    if let Some(exp) = dim.get("exp").and_then(|v| v.as_str()) {
                        let refs = crate::superpage::parse_expression_refs(exp);
                        let ref_models: Vec<String> = refs
                            .iter()
                            .filter_map(|r| match r {
                                crate::superpage::RefType::ModelField(m, _) => Some(m.clone()),
                                _ => None,
                            })
                            .collect();
                        if let Some(obj) = field_meta.as_object_mut() {
                            obj.insert("source_expr".to_string(), serde_json::json!(exp));
                            if !ref_models.is_empty() {
                                obj.insert(
                                    "source_expr_models".to_string(),
                                    serde_json::json!(ref_models),
                                );
                            }
                        }
                    }
                    if let Some(input_field) = dim.get("inputField").and_then(|v| v.as_str())
                        && let Some(obj) = field_meta.as_object_mut()
                    {
                        obj.insert(
                            "source_input_field".to_string(),
                            serde_json::json!(input_field),
                        );
                    }
                    add_node(
                        graph,
                        field_id.clone(),
                        NodeType::Field,
                        db_table_path.clone(),
                        name.to_string(),
                        Some(field_meta),
                    )?;
                    add_edge_with_meta(
                        graph,
                        &output_model_id,
                        &field_id,
                        EdgeType::Contains,
                        None,
                        None,
                    )?;
                }
            }
        }
    }

    // For DataFlow type: process explicit depends (dependencies on other .tbl files)
    if is_dataflow
        && let Some(depends) = value
            .get("properties")
            .and_then(|p| p.get("depends"))
            .and_then(|v| v.as_array())
    {
        for dep in depends {
            if let Some(dep_path) = dep.as_str() {
                let dep_model = Path::new(dep_path)
                    .file_stem()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_else(|| dep_path.to_string());
                let dep_model_id = format!("model:{}", dep_model);
                add_node(
                    graph,
                    dep_model_id.clone(),
                    NodeType::Model,
                    dep_path.to_string(),
                    dep_model.clone(),
                    Some(serde_json::json!({"modelType": "DataFlowDependency"})),
                )?;
                add_edge_with_meta(
                    graph,
                    &model_id,
                    &dep_model_id,
                    EdgeType::DataflowInput,
                    Some(dep_path.to_string()),
                    None,
                )?;
            }
        }
    }

    // For DataFlow type: process input sources (nodes referencing external tables)
    if is_dataflow
        && let Some(nodes) = value
            .get("dataFlow")
            .and_then(|d| d.get("nodes"))
            .and_then(|n| n.as_object())
    {
        // First pass: build alias map, field mappings, and internal deps
        let mut internal_deps: HashMap<String, Vec<String>> = HashMap::new();
        let mut alias_map: HashMap<String, String> = HashMap::new();
        let mut node_fields: HashMap<String, Vec<serde_json::Value>> = HashMap::new();
        let mut node_types: HashMap<String, String> = HashMap::new();
        let mut node_filters: HashMap<String, Vec<serde_json::Value>> = HashMap::new();
        let mut node_join_conditions: HashMap<String, Vec<serde_json::Value>> = HashMap::new();
        let mut node_union_maps: HashMap<String, Vec<serde_json::Value>> = HashMap::new();
        let mut node_table_paths: HashMap<String, String> = HashMap::new();

        for (node_id, node) in nodes {
            // Record alias -> node_id mapping
            if let Some(alias) = node.get("alias").and_then(|v| v.as_str()) {
                alias_map.insert(alias.to_string(), node_id.clone());
            }
            // Record node type
            if let Some(node_type) = node.get("type").and_then(|v| v.as_str()) {
                node_types.insert(node_id.clone(), node_type.to_string());
            }
            if let Some(module_table_path) = node.get("moduleTablePath").and_then(|v| v.as_str()) {
                node_table_paths.insert(node_id.clone(), module_table_path.to_string());
            }
            // Record inputNodes dependencies
            if let Some(input_nodes) = node.get("inputNodes").and_then(|v| v.as_array()) {
                let deps: Vec<String> = input_nodes
                    .iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect();
                if !deps.is_empty() {
                    internal_deps.insert(node_id.clone(), deps);
                }
                // Record field mappings for each node
                if let Some(fields) = node.get("fields").and_then(|v| v.as_array()) {
                    let mut field_records: Vec<serde_json::Value> = Vec::new();
                    for field in fields {
                        let name = field.get("name").and_then(|v| v.as_str()).unwrap_or("");
                        let dbfield = field.get("dbfield").and_then(|v| v.as_str()).unwrap_or("");
                        let original_field = field.get("originalField").and_then(|v| v.as_str());
                        let original_node = field.get("originalNode").and_then(|v| v.as_str());
                        let exp = field.get("exp").and_then(|v| v.as_str());

                        // Include steps-based AddField expressions
                        let mut step_exp: Option<String> = None;
                        if let Some(steps) = node.get("steps").and_then(|v| v.as_array()) {
                            for step in steps {
                                if step.get("type").and_then(|v| v.as_str()) == Some("AddField")
                                    && let Some(add_field) = step.get("addField")
                                    && add_field.get("name").and_then(|v| v.as_str()) == Some(name)
                                    && let Some(e) = add_field.get("exp").and_then(|v| v.as_str())
                                {
                                    step_exp = Some(e.to_string());
                                }
                            }
                        }

                        let input_field = field.get("inputField").and_then(|v| v.as_str());
                        let mut record = serde_json::json!({
                            "name": name,
                            "dbfield": dbfield,
                        });
                        if let Some(of) = original_field {
                            record["originalField"] = serde_json::Value::String(of.to_string());
                        }
                        if let Some(on) = original_node {
                            record["originalNode"] = serde_json::Value::String(on.to_string());
                        }
                        if let Some(e) = exp {
                            record["exp"] = serde_json::Value::String(e.to_string());
                        } else if let Some(e) = step_exp {
                            record["exp"] = serde_json::Value::String(e.to_string());
                        }
                        if let Some(input) = input_field {
                            record["inputField"] = serde_json::Value::String(input.to_string());
                        }
                        field_records.push(record);
                    }
                    if !field_records.is_empty() {
                        node_fields.insert(node_id.clone(), field_records);
                    }
                }
            }

            if let Some(filter) = node.get("filter").and_then(|v| v.as_object()) {
                if let Some(clauses) = filter.get("clauses").and_then(|v| v.as_array()) {
                    let has_filter = !clauses.is_empty();
                    if has_filter {
                        node_filters
                            .insert(node_id.clone(), clauses.iter().cloned().collect::<Vec<_>>());
                    }
                }
            }

            if let Some(join_conditions) = node.get("joinConditions").and_then(|v| v.as_array()) {
                if !join_conditions.is_empty() {
                    node_join_conditions.insert(
                        node_id.clone(),
                        join_conditions.iter().cloned().collect::<Vec<_>>(),
                    );
                }
            }

            if let Some(union_map_array) = node.get("unionMapArray").and_then(|v| v.as_array()) {
                if !union_map_array.is_empty() {
                    node_union_maps.insert(
                        node_id.clone(),
                        union_map_array.iter().cloned().collect::<Vec<_>>(),
                    );
                }
            }

            // Store all DataFlow metadata for subGraph expansion.
            let mut enriched_meta = serde_json::json!({"modelType": model_type});
            if let Some(obj) = enriched_meta.as_object_mut() {
                if unlanded {
                    obj.insert("landed".to_string(), serde_json::json!(false));
                }
                obj.insert(
                    "internalDeps".to_string(),
                    serde_json::to_value(&internal_deps).unwrap_or(serde_json::Value::Null),
                );
                obj.insert(
                    "aliasMap".to_string(),
                    serde_json::to_value(&alias_map).unwrap_or(serde_json::Value::Null),
                );
                obj.insert(
                    "nodeFields".to_string(),
                    serde_json::to_value(&node_fields).unwrap_or(serde_json::Value::Null),
                );
                obj.insert(
                    "nodeTypes".to_string(),
                    serde_json::to_value(&node_types).unwrap_or(serde_json::Value::Null),
                );
                obj.insert(
                    "nodeTablePaths".to_string(),
                    serde_json::to_value(&node_table_paths).unwrap_or(serde_json::Value::Null),
                );
                obj.insert(
                    "nodeFilters".to_string(),
                    serde_json::to_value(&node_filters).unwrap_or(serde_json::Value::Null),
                );
                obj.insert(
                    "nodeJoinConditions".to_string(),
                    serde_json::to_value(&node_join_conditions).unwrap_or(serde_json::Value::Null),
                );
                obj.insert(
                    "nodeUnionMaps".to_string(),
                    serde_json::to_value(&node_union_maps).unwrap_or(serde_json::Value::Null),
                );
                // Store dimensions for fallback when nodeFields is absent.
                if let Some(dims) = value.get("dimensions") {
                    obj.insert(
                        "dimensions".to_string(),
                        serde_json::to_value(dims).unwrap_or(serde_json::Value::Null),
                    );
                }
            }
            add_node(
                graph,
                model_id.clone(),
                NodeType::Model,
                rel_path.to_string(),
                model_name.clone(),
                Some(enriched_meta),
            )?;
            // Second pass: create DataflowInput edges for ModelTable nodes
            for (_, node) in nodes {
                if let Some(module_table_path) =
                    node.get("moduleTablePath").and_then(|p| p.as_str())
                {
                    // Extract referenced model name from path like "$DATA:/售后/fact_serviceappointments.tbl"
                    let ref_model = Path::new(module_table_path)
                        .file_stem()
                        .map(|s| s.to_string_lossy().to_string())
                        .unwrap_or_else(|| module_table_path.to_string());
                    let ref_model_id = format!("model:{}", ref_model);
                    add_node(
                        graph,
                        ref_model_id.clone(),
                        NodeType::Model,
                        module_table_path.to_string(),
                        ref_model.clone(),
                        None,
                    )?;
                    // DataflowInput edge: this DataFlow reads from ref_model
                    add_edge_with_meta(
                        graph,
                        &model_id,
                        &ref_model_id,
                        EdgeType::DataflowInput,
                        Some(module_table_path.to_string()),
                        None,
                    )?;
                }
            }
        }
    }

    // FileState.node_ids 落库口径要求跨后端字节一致：HashSet 枚举序依赖
    // 随机种子、逐次运行都不同，统一排序后返回。
    let mut node_ids: Vec<String> = node_ids.into_iter().collect();
    node_ids.sort_unstable();
    Ok(node_ids)
}

/// 校验 TBL 的全部身份来源；表达式与展示属性不属于节点身份。
/// 输出物理表名：`properties.dbTableName` 为非空字符串时才有。
///
/// 空串是合法形态，不是错误：它表示**未落表**的数据流（即时取数的逻辑，没有物理输出表）。
/// 语料里 38 张表如此（均为 dataFlow，维护者 2026-10-03 确认）。
fn output_table_name(value: &serde_json::Value) -> Option<&str> {
    let name = value
        .pointer("/properties/dbTableName")
        .and_then(|v| v.as_str())?;
    // 空串只对数据流合法；其它表的空名不放行（由 `validate_table_identities` 报错）。
    if name.is_empty() && value.get("dataFlow").is_some() {
        return None;
    }
    Some(name)
}

/// `properties.dbTableName` 是显式空串。
fn has_empty_db_table_name(value: &serde_json::Value) -> bool {
    value
        .pointer("/properties/dbTableName")
        .and_then(|v| v.as_str())
        .is_some_and(str::is_empty)
}

fn validate_table_identities(value: &serde_json::Value, model_name: &str) -> Result<()> {
    global_node_id(NodeIdKind::Model, model_name)?;
    if let Some(dimensions) = value.get("dimensions").and_then(|v| v.as_array()) {
        for name in dimensions
            .iter()
            .filter_map(|dim| dim.get("name").and_then(|v| v.as_str()))
        {
            global_node_id(NodeIdKind::Field, &format!("{model_name}.{name}"))?;
        }
    }
    if value.get("dataFlow").is_none() && has_empty_db_table_name(value) {
        // 未落表只是数据流的形态；其它表的空输出表名是真正的格式问题，不静默放行
        bail!("table {model_name} has an empty properties.dbTableName but is not a DataFlow");
    }
    if let Some(name) = output_table_name(value) {
        global_node_id(NodeIdKind::Model, name)?;
    }
    if value.get("dataFlow").is_some() {
        let depends = value
            .pointer("/properties/depends")
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str());
        let inputs = value
            .pointer("/dataFlow/nodes")
            .and_then(|v| v.as_object())
            .into_iter()
            .flat_map(|nodes| nodes.values())
            .filter_map(|node| node.get("moduleTablePath").and_then(|v| v.as_str()));
        for path in depends.chain(inputs) {
            let model = Path::new(path)
                .file_stem()
                .map(|stem| stem.to_string_lossy())
                .unwrap_or_else(|| path.into());
            global_node_id(NodeIdKind::Model, &model)?;
        }
    }
    Ok(())
}
