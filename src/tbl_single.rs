//! 单文件 .tbl 解析模块
//!
//! M37 起只承担结构化解析，human/JSON 输出已迁到 output::tbl。
//! 提供不依赖本地文件系统的 core API：parse_tbl_from_value_with_source。
//!
//! 负责在没有项目图数据库时，直接从单个 .tbl JSON 文件提取表/DataFlow 语义。

use crate::source_id::{ProjectRef, SourceId};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::Path;

/// 从 .tbl JSON 提取的字段信息
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct TblField {
    pub name: String,
    pub dbfield: Option<String>,
    pub data_type: Option<String>,
    pub length: Option<i64>,
    pub is_dimension: bool,
    pub input_field: Option<String>,
    pub exp: Option<String>,
    pub original_field: Option<String>,
    pub original_node: Option<String>,
}

/// 单文件 .tbl 元数据
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct TblMetadata {
    pub input_path: Option<String>,
    pub table_id: Option<String>,
    pub table_name: Option<String>,
    pub version: Option<String>,
    pub db_table_name: Option<String>,
    pub is_dataflow: bool,
    /// 数据流显式写了空串 `dbTableName`：未落表（即时取数，没有物理输出表）。
    /// 与「根本没写 dbTableName」区分开——后者才触发 `DATAFLOW_NO_OUTPUT`。
    #[serde(default)]
    pub unlanded: bool,
    pub fields: Vec<TblField>,
    pub dataflow_inputs: Vec<DataFlowInput>,
    pub dataflow_outputs: Vec<DataFlowOutput>,
    pub internal_nodes: Vec<DataFlowNode>,
    pub raw: serde_json::Value,
}

/// DataFlow 输入源
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DataFlowInput {
    pub node_id: String,
    pub node_type: String,
    pub alias: Option<String>,
    pub module_table_path: Option<String>,
}

/// DataFlow 输出目标
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DataFlowOutput {
    pub db_table_name: Option<String>,
    pub field_count: usize,
}

/// DataFlow 内部节点
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DataFlowNode {
    pub node_id: String,
    pub node_type: String,
    pub alias: Option<String>,
    pub input_nodes: Vec<String>,
    pub fields: Vec<TblField>,
}

/// 解析单个 .tbl 文件（native wrapper）。
///
/// M37 降级为 wrapper：创建 SourceId 后调用 core API。
/// M37 native-only：依赖 std::path::Path，不能进入 WASM core。
/// 本地 Path 相关逻辑只存在于本层，不进入 parse_tbl_from_value_with_source。
pub fn parse_tbl(path: &Path, raw: Value) -> Result<TblMetadata> {
    let source = SourceId::from_local_path(ProjectRef::new("default"), path, None)?;
    parse_tbl_from_value_with_source(&source, raw)
}

/// 纯解析入口，不依赖本地文件系统。
///
/// source 提供身份与展示信息；raw 为已反序列化的 JSON。
/// M37 core API，供 WASM/远程/测试直接调用。
pub fn parse_tbl_from_value_with_source(source: &SourceId, raw: Value) -> Result<TblMetadata> {
    let mut meta = TblMetadata {
        input_path: source
            .display_path
            .clone()
            .or_else(|| Some(source.source_path.clone())),
        raw: raw.clone(),
        ..Default::default()
    };

    let obj = raw.as_object();

    meta.version = obj
        .and_then(|o| o.get("version"))
        .and_then(|v| v.as_str())
        .map(String::from);

    let props = obj
        .and_then(|o| o.get("properties"))
        .and_then(|v| v.as_object());
    meta.is_dataflow = raw.get("dataFlow").is_some();
    // 数据流的空串是未落表（没有物理输出表），与项目扫描口径一致，按「没有」处理；
    // 其它表类型不做这个例外。
    let raw_db_table_name = props
        .and_then(|p| p.get("dbTableName"))
        .and_then(|v| v.as_str());
    meta.unlanded = meta.is_dataflow && raw_db_table_name == Some("");
    // 与项目扫描（`validate_table_identities`）同口径：非数据流的空输出表名是格式问题
    if !meta.is_dataflow && raw_db_table_name == Some("") {
        anyhow::bail!("table has an empty properties.dbTableName but is not a DataFlow");
    }
    meta.db_table_name = raw_db_table_name
        .filter(|_| !meta.unlanded)
        .map(String::from);

    // Table name from properties.name or source_path basename
    let basename = std::path::Path::new(&source.source_path)
        .file_stem()
        .map(|s| s.to_string_lossy().to_string());
    meta.table_name = props
        .and_then(|p| p.get("name"))
        .and_then(|v| v.as_str())
        .map(String::from)
        .or_else(|| basename.clone());

    // Table id: use dbTableName if available, else basename
    meta.table_id = meta.db_table_name.clone().or_else(|| basename);

    // Parse dimensions and measures (fields)
    let raw = &with_all_fields(raw.clone());
    if let Some(dims) = raw.get("dimensions").and_then(|d| d.as_array()) {
        for (idx, dim) in dims.iter().enumerate() {
            if let Some(dim_obj) = dim.as_object() {
                let field = parse_dim_field(dim_obj, idx);
                meta.fields.push(field);
            }
        }
    }

    // Parse DataFlow nodes if present
    if meta.is_dataflow {
        if let Some(nodes) = raw
            .get("dataFlow")
            .and_then(|d| d.get("nodes"))
            .and_then(|n| n.as_object())
        {
            for (node_id, node_val) in nodes {
                if let Some(node_obj) = node_val.as_object() {
                    let node_type = node_obj
                        .get("type")
                        .and_then(|v| v.as_str())
                        .unwrap_or("Unknown")
                        .to_string();
                    let alias = node_obj
                        .get("alias")
                        .and_then(|v| v.as_str())
                        .map(String::from);
                    let module_table_path = node_obj
                        .get("moduleTablePath")
                        .and_then(|v| v.as_str())
                        .map(String::from);

                    let input_nodes: Vec<String> = node_obj
                        .get("inputNodes")
                        .and_then(|v| v.as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|v| v.as_str().map(String::from))
                                .collect()
                        })
                        .unwrap_or_default();

                    let mut node_fields = Vec::new();
                    if let Some(fields) = node_obj.get("fields").and_then(|v| v.as_array()) {
                        for (idx, f) in fields.iter().enumerate() {
                            if let Some(fobj) = f.as_object() {
                                node_fields.push(parse_dim_field(fobj, idx));
                            }
                        }
                    }

                    meta.internal_nodes.push(DataFlowNode {
                        node_id: node_id.clone(),
                        node_type: node_type.clone(),
                        alias: alias.clone(),
                        input_nodes,
                        fields: node_fields,
                    });

                    // Input nodes: ModelTable or FileInput
                    if node_type == "ModelTable"
                        || node_type == "modelTable"
                        || node_type == "FileInput"
                    {
                        meta.dataflow_inputs.push(DataFlowInput {
                            node_id: node_id.clone(),
                            node_type,
                            alias,
                            module_table_path,
                        });
                    }
                }
            }
        }

        // Output: physical table (dbTableName)
        if let Some(db_name) = &meta.db_table_name {
            meta.dataflow_outputs.push(DataFlowOutput {
                db_table_name: Some(db_name.clone()),
                field_count: meta.fields.len(),
            });
        }
    }

    Ok(meta)
}

fn parse_dim_field(dim_obj: &serde_json::Map<String, serde_json::Value>, _idx: usize) -> TblField {
    TblField {
        name: dim_obj
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        dbfield: dim_obj
            .get("dbfield")
            .and_then(|v| v.as_str())
            .map(String::from),
        data_type: dim_obj
            .get("dataType")
            .and_then(|v| v.as_str())
            .map(String::from),
        length: dim_obj.get("length").and_then(|v| v.as_i64()),
        is_dimension: dim_obj
            .get("isDimension")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        input_field: dim_obj
            .get("inputField")
            .and_then(|v| v.as_str())
            .map(String::from),
        exp: dim_obj
            .get("exp")
            .and_then(|v| v.as_str())
            .map(String::from),
        original_field: dim_obj
            .get("originalField")
            .and_then(|v| v.as_str())
            .map(String::from),
        original_node: dim_obj
            .get("originalNode")
            .and_then(|v| v.as_str())
            .map(String::from),
    }
}

/// 把度量并入 `dimensions`，使它成为模型的全部字段定义。
///
/// `measures` 与 `dimensions` 是同级数组，条目形状相同；下游只读 `dimensions`，不合并的话
/// 表里所有度量列都会从图中消失。度量条目没有写 `isDimension` 时补上 `false`，读图者
/// 不必知道字段出自哪个数组。同名时以维度为准：字段身份是 `<模型>.<字段名>`，不能让两条
/// 定义争用同一个节点。
///
/// 平台两种写法都接受的 `length`（`32` 与 `"32"`）统一成数字，见 [`plain_definition`]。
pub fn with_all_fields(mut table: serde_json::Value) -> serde_json::Value {
    for key in ["dimensions", "measures"] {
        if let Some(definitions) = table.get_mut(key).and_then(|value| value.as_array_mut()) {
            definitions.iter_mut().for_each(plain_definition);
        }
    }
    // 写成 null 与没写是一回事
    if let Some(object) = table.as_object_mut()
        && object
            .get("dimensions")
            .is_some_and(|value| value.is_null())
    {
        object.remove("dimensions");
    }
    let measures = match table.get("measures").and_then(|value| value.as_array()) {
        Some(measures) if !measures.is_empty() => measures.clone(),
        _ => return table,
    };
    let mut definitions = table
        .get("dimensions")
        .and_then(|value| value.as_array())
        .cloned()
        .unwrap_or_default();
    let dimension_names: std::collections::HashSet<String> = definitions
        .iter()
        .filter_map(|definition| definition.get("name")?.as_str().map(String::from))
        .collect();
    for mut measure in measures {
        let taken = measure
            .get("name")
            .and_then(|name| name.as_str())
            .is_some_and(|name| dimension_names.contains(name));
        if taken {
            continue;
        }
        if let Some(measure) = measure.as_object_mut() {
            measure
                .entry("isDimension")
                .or_insert(serde_json::Value::Bool(false));
        }
        definitions.push(measure);
    }
    if let Some(table) = table.as_object_mut() {
        table.insert("dimensions".to_string(), definitions.into());
    }
    table
}

/// 写成 null 的属性等同没写，去掉；长度写成文字的改成数字。
///
/// 真实 `.tbl` 里有几十个字段把 `length` 写成 `"32"`。图中该属性是数字，照抄字符串会违反
/// 图契约，使整个项目停止扫描。空字符串等同没有长度；其他文字原样保留，由契约检查报告。
fn plain_definition(definition: &mut serde_json::Value) {
    let Some(definition) = definition.as_object_mut() else {
        return;
    };
    definition.retain(|key, value| key == "length" || !value.is_null());
    if let Some(length) = definition.get_mut("length") {
        read_length(length);
    }
}

pub(crate) fn read_length(length: &mut serde_json::Value) {
    let Some(written) = length.as_str().map(str::trim) else {
        return;
    };
    if written.is_empty() {
        *length = serde_json::Value::Null;
    } else if let Ok(number) = written.parse::<u64>() {
        *length = number.into();
    }
}

#[cfg(test)]
mod tests {
    use super::with_all_fields;
    use serde_json::json;

    #[test]
    fn measures_become_fields_and_dimensions_win_on_the_same_name() {
        let table = with_all_fields(json!({
            "dimensions": [{"name": "月份", "isDimension": true}, {"name": "金额", "dbfield": "D"}],
            "measures": [{"name": "金额", "dbfield": "M"}, {"name": "收入", "dbfield": "INCOME"}],
        }));
        assert_eq!(
            table["dimensions"],
            json!([
                {"name": "月份", "isDimension": true},
                {"name": "金额", "dbfield": "D"},
                {"name": "收入", "dbfield": "INCOME", "isDimension": false},
            ])
        );
    }

    #[test]
    fn length_is_a_number_however_it_is_written() {
        let table = with_all_fields(json!({
            "dimensions": [{"length": "32"}, {"length": 8}, {"length": ""}, {"length": "max"}],
            "measures": [{"name": "收入", "length": " 18 "}],
        }));
        let lengths: Vec<_> = table["dimensions"]
            .as_array()
            .expect("fields")
            .iter()
            .map(|field| field["length"].clone())
            .collect();
        assert_eq!(
            lengths,
            vec![json!(32), json!(8), json!(null), json!("max"), json!(18)]
        );
    }

    #[test]
    fn tables_without_fields_are_unchanged() {
        let table = json!({"version": "4.19.0"});
        assert_eq!(with_all_fields(table.clone()), table);
    }
}
