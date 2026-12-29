use super::ContentProblem;
use super::spg::PageIdentityMode;
use super::{add_edge_with_meta, add_identified_node};
use crate::graph::{EdgeType, NodeType};
use crate::graph_identity::{NodeIdKind, database_table_id, global_node_id};
use crate::graph_store::GraphWriteStore;
use crate::graph_write_guard::SchemaGuard;
#[cfg(feature = "cli-local")]
use crate::ui_sources::UiProject;
use crate::ui_sources::{FlowInput, ModelTarget, TableIdentity, columns, flow, flow_inputs};
use anyhow::{Context, Result, bail};
use std::collections::HashMap;

/// 只接受对象根。文件读不出来与显式清空字段是两种不同的状态。
pub(super) fn parse_table_metadata(rel_path: &str, content: &str) -> Result<serde_json::Value> {
    if content.trim().is_empty() {
        bail!("Table metadata file {rel_path} is empty (not a valid table definition)");
    }
    let value: serde_json::Value = crate::metadata_json::parse(content.as_bytes())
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
    let identity = PageIdentityMode::LegacyGlobal;
    process_table_file(graph, rel_path, content, identity, schema)
}

/// 按指定身份模式处理一个表文件；写入校验同 [`process_tbl_file_with_schema`]。
pub(super) fn process_table_file(
    graph: &mut dyn GraphWriteStore,
    rel_path: &str,
    content: &str,
    identity: PageIdentityMode<'_>,
    schema: &crate::graph_schema::GraphSchema,
) -> Result<Vec<String>> {
    let mut guard = SchemaGuard::with_schema(graph, schema, rel_path);
    // 遮蔽入参：下面的函数体原样使用 `graph`，写入全部经过守卫
    let graph: &mut dyn GraphWriteStore = &mut guard;
    let mut node_ids = std::collections::HashSet::new();
    // 度量并入 `dimensions`：下文凡是读 `dimensions` 的地方拿到的都是全部字段
    let value = crate::tbl_single::with_all_fields(parse_table_metadata(rel_path, content)?);

    let own = ModelTarget::table(rel_path, identity.tables())?;

    // 在首次写入前校验所有会生成全局身份的输入，避免后续字段失败留下半份图。
    validate_table_identities(&value, &own)?;

    let model_id = own.node_id();
    let model_name = own.name.clone();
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
    let settings = match identity {
        PageIdentityMode::InProject(_) => table_settings(&value),
        PageIdentityMode::LegacyGlobal => serde_json::Map::new(),
    };
    if !settings.is_empty() {
        model_meta["settings"] = serde_json::json!(settings);
    }
    add_identified_node(
        graph,
        model_id.clone(),
        NodeType::Model,
        rel_path.to_string(),
        model_name.clone(),
        Some(model_meta),
    )?;
    node_ids.insert(model_id.clone());

    // Process dimensions (fields)
    for (column, dim) in columns(&value, identity.tables()) {
        let name = dim
            .get("name")
            .and_then(|name| name.as_str())
            .filter(|name| !name.is_empty());
        let field_id = own.field_node_id(&column);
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
        add_identified_node(
            graph,
            field_id.clone(),
            NodeType::Field,
            rel_path.to_string(),
            name.unwrap_or(&column).to_string(),
            Some(field_meta),
        )?;
        node_ids.insert(field_id.clone());
        add_edge_with_meta(graph, &model_id, &field_id, EdgeType::Contains, None, None)?;
    }

    if let (TableIdentity::File, Some(table_name)) = (own.identity, output_table_name(&value)) {
        link_database_table(graph, &value, &model_id, table_name)?;
    }
    // Process output physical table (dbTableName) for both App and DataFlow。
    // 空串表示未落表的数据流：没有输出物理表，所以不建输出边与输出字段
    // （模型节点上有 `landed: false`），而不是让整次建图因 `model:` 身份为空而中止。
    if let (TableIdentity::Name, Some(db_table_name)) = (own.identity, output_table_name(&value)) {
        let output_model_id = format!("model:{}", db_table_name);
        let db_table_path = format!("{}.tbl", db_table_name);
        // 写入端会保留已有 DataFlow/App modelType，避免物理表占位覆盖真实模型。
        let output_meta = Some(serde_json::json!({"modelType": "PhysicalTable"}));
        add_identified_node(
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
                    add_identified_node(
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
        }

        if !nodes.is_empty() {
            // Store all DataFlow metadata for subGraph expansion.
            let mut enriched_meta = serde_json::json!({"modelType": model_type});
            if let Some(obj) = enriched_meta.as_object_mut() {
                if unlanded {
                    obj.insert("landed".to_string(), serde_json::json!(false));
                }
                if !settings.is_empty() {
                    obj.insert("settings".to_string(), serde_json::json!(settings));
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
            add_identified_node(
                graph,
                model_id.clone(),
                NodeType::Model,
                rel_path.to_string(),
                model_name.clone(),
                Some(enriched_meta),
            )?;
        }
    }

    // 数据流读取的表。指不到表文件的不建边，由扫描诊断报告。
    for (input, outcome) in input_tables(rel_path, &value, identity) {
        let Ok(table) = outcome? else {
            continue;
        };
        let table_path = match identity {
            PageIdentityMode::InProject(_) => table.path.clone(),
            PageIdentityMode::LegacyGlobal => input.reference.to_string(),
        };
        let is_dependency = input.json_path.starts_with(DEPENDS);
        add_identified_node(
            graph,
            table.node_id(),
            NodeType::Model,
            table_path,
            table.name.clone(),
            is_dependency.then(|| serde_json::json!({"modelType": "DataFlowDependency"})),
        )?;
        add_edge_with_meta(
            graph,
            &model_id,
            &table.node_id(),
            EdgeType::DataflowInput,
            Some(input.reference.to_string()),
            None,
        )?;
    }

    if let PageIdentityMode::InProject(project) = identity {
        let original = parse_table_metadata(rel_path, content)?;
        let logic = flow::parse(project, &own.path, &own, &original, "")?;
        node_ids.extend(super::flow::write_flow_logic(graph, &own, &logic)?);
    }

    // FileState.node_ids 落库口径要求跨后端字节一致：HashSet 枚举序依赖
    // 随机种子、逐次运行都不同，统一排序后返回。
    let mut node_ids: Vec<String> = node_ids.into_iter().collect();
    node_ids.sort_unstable();
    Ok(node_ids)
}

/// 数据流声明的依赖表所在的位置。
const DEPENDS: &str = "properties.depends";

/// 数据流读取的每张表：`properties.depends` 列出的，和各节点 `moduleTablePath` 指定的。
///
/// 内层的错误是指不到表文件的原因；外层的错误是名称不能作为节点 id。
fn input_tables<'v>(
    rel_path: &str,
    value: &'v serde_json::Value,
    identity: PageIdentityMode<'_>,
) -> Vec<(FlowInput<'v>, Result<Result<ModelTarget, String>>)> {
    if value.get("dataFlow").is_none() {
        return Vec::new();
    }
    let depends = value
        .pointer("/properties/depends")
        .and_then(|depends| depends.as_array());
    let depends = depends.into_iter().flatten().enumerate();
    let depends = depends.filter_map(|(index, reference)| {
        Some(FlowInput {
            json_path: format!("{DEPENDS}[{index}]"),
            reference: reference.as_str()?,
        })
    });
    depends
        .chain(flow_inputs(value))
        .map(|input| {
            let table = match identity {
                PageIdentityMode::InProject(project) => Ok(project
                    .resolve_table(rel_path, input.reference)
                    .map_err(|problem| problem.to_string())),
                PageIdentityMode::LegacyGlobal => {
                    ModelTarget::table(input.reference, TableIdentity::Name).map(Ok)
                }
            };
            (input, table)
        })
        .collect()
}

/// 表怎样装载、按什么更新、有哪些检查规则：文件里的写法原样保留，没有设置的略去。
fn table_settings(value: &serde_json::Value) -> serde_json::Map<String, serde_json::Value> {
    const PROPERTIES: [&str; 20] = [
        "checkErrorStateField",
        "dataReadonly",
        "extractDataEnabled",
        "extractMethod",
        "extractTargetMode",
        "includeFields",
        "incrementSortField",
        "lastUpdateTime",
        "lastUpdateUser",
        "md5Field",
        "mergeData",
        "mergeIgnoreFields",
        "periodFieldEnd",
        "periodFieldStart",
        "periodType",
        "primaryKeys",
        "rollbackEnabled",
        "scriptName",
        "slowChangeMethod",
        "sorts",
    ];
    let property = |key: &'static str| Some((key, value.pointer("/properties")?.get(key)?));
    let is_set = |value: &serde_json::Value| match value {
        serde_json::Value::Null | serde_json::Value::Bool(false) => false,
        serde_json::Value::String(text) => !text.is_empty(),
        serde_json::Value::Array(entries) => !entries.is_empty(),
        _ => true,
    };
    let mut settings: serde_json::Map<_, _> = PROPERTIES
        .into_iter()
        .filter_map(property)
        .filter(|(_, value)| is_set(value))
        .map(|(key, value)| (key.to_string(), value.clone()))
        .collect();
    for key in ["auditRules", "hierarchies"] {
        let entries = value.get(key).and_then(|entries| entries.as_array());
        // 删除的规则仍留在文件里
        let kept = |entry: &&serde_json::Value| entry.get("deleted") != Some(&true.into());
        let entries: Vec<_> = entries.into_iter().flatten().filter(kept).collect();
        if !entries.is_empty() {
            settings.insert(key.to_string(), serde_json::json!(entries));
        }
    }
    settings
}

/// 指不到表文件的输入，以及查过的表文件（含不存在的）。
#[cfg(feature = "cli-local")]
pub(super) fn report_inputs(
    rel_path: &str,
    content: &str,
    project: &UiProject<'_>,
    diags: &mut super::spg::ScanDiagnostics,
) -> Result<()> {
    let value = parse_table_metadata(rel_path, content)?;
    let own = ModelTarget::table(rel_path, project.identity())?;
    for (input, outcome) in input_tables(rel_path, &value, PageIdentityMode::InProject(project)) {
        if let Ok(path) = project.resolve_path(rel_path, input.reference) {
            diags.referenced_files.insert(path);
        }
        if let Err(problem) = outcome? {
            let location = crate::output::Location {
                source_file: Some(rel_path.to_string()),
                node_id: Some(own.node_id()),
                json_path: Some(input.json_path),
            };
            diags.record_unresolved_reference(location, problem);
        }
    }
    let logic = flow::parse(project, &own.path, &own, &value, "")?;
    for unresolved in logic.unresolved {
        let location = crate::output::Location {
            source_file: Some(rel_path.to_string()),
            node_id: Some(own.node_id()),
            json_path: Some(unresolved.json_path),
        };
        diags.record_unresolved_reference(location, unresolved.detail);
    }
    diags.referenced_files.extend(logic.consulted);
    Ok(())
}

/// 表文件的数据所在的数据库表。它是另一个对象：可以同名，也可以由几个表文件共用。
/// 列只记在表文件上，那里有数据库列名。
fn link_database_table(
    graph: &mut dyn GraphWriteStore,
    value: &serde_json::Value,
    model_id: &str,
    table_name: &str,
) -> Result<()> {
    let property = |name: &str| {
        let value = value.get("properties").and_then(|all| all.get(name));
        value.and_then(|value| value.as_str()).unwrap_or_default()
    };
    let (datasource, schema) = (property("datasource"), property("dbSchema"));
    let table_id = database_table_id(datasource, schema, table_name)?;
    let mut meta = serde_json::json!({ "modelType": "DatabaseTable" });
    for (key, text) in [("datasource", datasource), ("dbSchema", schema)] {
        if !text.is_empty() {
            meta[key] = text.into();
        }
    }
    add_identified_node(
        graph,
        table_id.clone(),
        NodeType::Model,
        "database".to_string(),
        table_name.to_string(),
        Some(meta),
    )?;
    add_edge_with_meta(
        graph,
        model_id,
        &table_id,
        EdgeType::OutputsTo,
        Some(table_name.to_string()),
        None,
    )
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

fn validate_table_identities(value: &serde_json::Value, own: &ModelTarget) -> Result<()> {
    let name = &own.name;
    for (column, _) in columns(value, own.identity) {
        global_node_id(NodeIdKind::Field, &format!("{name}.{column}"))?;
    }
    if value.get("dataFlow").is_none() && has_empty_db_table_name(value) {
        // 未落表只是数据流的形态；其它表的空输出表名是真正的格式问题，不静默放行
        return Err(ContentProblem(format!(
            "table {name} has an empty properties.dbTableName but is not a DataFlow"
        ))
        .into());
    }
    if let Some(name) = output_table_name(value) {
        global_node_id(NodeIdKind::Model, name)?;
    }
    if own.identity == TableIdentity::Name {
        for (_, table) in input_tables(&own.path, value, PageIdentityMode::LegacyGlobal) {
            table?.map_err(anyhow::Error::msg)?;
        }
    }
    Ok(())
}
