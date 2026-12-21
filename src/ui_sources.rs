//! Pure contract for report/dashboard table references.
//!
//! This module intentionally does not discover files or write the production graph.
//! It only turns explicit JSON path properties into typed references. Missing or
//! unsafe targets stay unresolved so a later scanner can fail closed instead of
//! guessing a same-name sibling.

use crate::graph::{EdgeType, NodeType};
use serde_json::Value;
use std::fmt;
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiSourceKind {
    Rpt,
    Dash,
}

impl UiSourceKind {
    pub fn from_path(path: &Path) -> Option<Self> {
        match path.extension().and_then(|ext| ext.to_str()) {
            Some("rpt") => Some(Self::Rpt),
            Some("dash") => Some(Self::Dash),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiReferenceKind {
    RawPath,
    ModuleTablePath,
    DimensionPath,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiTableReference {
    pub edge_type: EdgeType,
    pub raw_path: String,
    pub resolved_path: Option<String>,
    pub kind: UiReferenceKind,
    pub field: Option<String>,
    pub original_node: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiSource {
    pub node_type: NodeType,
    pub source_id: String,
    pub origin_file: String,
    pub kind: UiSourceKind,
    pub references: Vec<UiTableReference>,
}

#[derive(Debug)]
pub enum UiParseError {
    UnsupportedExtension,
    InvalidJson(serde_json::Error),
}

impl fmt::Display for UiParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedExtension => {
                f.write_str("UI source must have .rpt or .dash extension")
            }
            Self::InvalidJson(error) => write!(f, "invalid UI JSON: {error}"),
        }
    }
}

impl std::error::Error for UiParseError {}

/// Parse explicit report/dashboard references without touching discovery or storage.
///
/// rpt recognizes only path; dash recognizes only moduleTablePath and
/// dimensionPath. field and originalNode are carried only when present on
/// the same object. No title, model alias, filename stem, or sibling fallback is
/// consulted.
pub fn parse_ui_source(
    source_path: &Path,
    project_root: &Path,
    contents: &str,
) -> Result<UiSource, UiParseError> {
    let kind = UiSourceKind::from_path(source_path).ok_or(UiParseError::UnsupportedExtension)?;
    let value: Value = serde_json::from_str(contents).map_err(UiParseError::InvalidJson)?;
    let mut references = Vec::new();
    collect_references(
        &value,
        kind,
        project_root,
        None,
        None,
        None,
        &mut references,
    );
    let relative = source_path
        .strip_prefix(project_root)
        .unwrap_or(source_path)
        .to_string_lossy()
        .replace('\\', "/");
    Ok(UiSource {
        node_type: NodeType::Ui,
        source_id: format!("ui:{relative}"),
        origin_file: relative.clone(),
        kind,
        references,
    })
}

fn collect_references(
    value: &Value,
    kind: UiSourceKind,
    project_root: &Path,
    inherited_owner: Option<&str>,
    inherited_field: Option<String>,
    inherited_original_node: Option<String>,
    output: &mut Vec<UiTableReference>,
) {
    let Some(object) = value.as_object() else {
        if let Some(array) = value.as_array() {
            for child in array {
                collect_references(
                    child,
                    kind,
                    project_root,
                    inherited_owner,
                    inherited_field.clone(),
                    inherited_original_node.clone(),
                    output,
                );
            }
        }
        return;
    };

    let field = object
        .get("field")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .or(inherited_field);
    let original_node = object
        .get("originalNode")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .or(inherited_original_node);
    let local_owner = object
        .get("moduleTablePath")
        .and_then(Value::as_str)
        .or(inherited_owner);

    for (key, child) in object {
        let reference_kind = match (kind, key.as_str()) {
            (UiSourceKind::Rpt, "path") => Some(UiReferenceKind::RawPath),
            (UiSourceKind::Dash, "moduleTablePath") => Some(UiReferenceKind::ModuleTablePath),
            (UiSourceKind::Dash, "dimensionPath") => Some(UiReferenceKind::DimensionPath),
            _ => None,
        };
        if let Some(reference_kind) = reference_kind {
            if let Some(raw_path) = child.as_str() {
                let owner = (reference_kind == UiReferenceKind::DimensionPath)
                    .then_some(local_owner)
                    .flatten();
                output.push(UiTableReference {
                    edge_type: EdgeType::UiToTable,
                    raw_path: raw_path.to_owned(),
                    resolved_path: resolve_table_reference(raw_path, project_root, owner),
                    kind: reference_kind,
                    field: field.clone(),
                    original_node: original_node.clone(),
                });
            }
        }
        collect_references(
            child,
            kind,
            project_root,
            local_owner,
            field.clone(),
            original_node.clone(),
            output,
        );
    }
}

/// Resolve only explicit table paths under the project data/tables directory.
///
/// $DATA:/x.tbl is rooted at the project table directory. A relative
/// dimensionPath is accepted only with an explicit owning moduleTablePath
/// and is resolved relative to that table's directory. Absolute paths, escapes,
/// and bare relative paths without an owner are unresolved.
pub fn resolve_table_reference(
    raw_path: &str,
    project_root: &Path,
    owning_table: Option<&str>,
) -> Option<String> {
    let tables_root = project_root.join("data/tables");
    let resolved = if let Some(relative) = raw_path.strip_prefix("$DATA:") {
        let relative = relative.strip_prefix('/').unwrap_or(relative);
        normalize_join(&tables_root, Path::new(relative))?
    } else {
        let owner = owning_table?;
        if owner.starts_with("$DATA:") {
            let owner_path = resolve_table_reference(owner, project_root, None)?;
            let owner_abs = project_root.join(owner_path);
            let base = owner_abs.parent()?;
            normalize_join(base, Path::new(raw_path))?
        } else {
            return None;
        }
    };
    if !resolved.is_file() {
        return None;
    }
    if !resolved.starts_with(&tables_root) {
        return None;
    }
    if resolved.extension().and_then(|ext| ext.to_str()) != Some("tbl") {
        return None;
    }
    Some(
        resolved
            .strip_prefix(project_root)
            .ok()?
            .to_string_lossy()
            .replace('\\', "/"),
    )
}

fn normalize_join(base: &Path, relative: &Path) -> Option<PathBuf> {
    if relative.is_absolute() {
        return None;
    }
    let mut result = base.to_path_buf();
    for component in relative.components() {
        match component {
            Component::Normal(value) => result.push(value),
            Component::CurDir => {}
            Component::ParentDir => {
                if !result.pop() {
                    return None;
                }
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn fixture(name: &str, files: &[&str]) -> std::path::PathBuf {
        let root =
            std::env::temp_dir().join(format!("metadata_checker_ui_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for file in files {
            let path = root.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"fixture").unwrap();
        }
        root
    }

    #[test]
    fn rpt_reads_only_explicit_raw_path_and_metadata() {
        let root = fixture("rpt", &["data/tables/a/orders.tbl"]);
        let source = parse_ui_source(
            Path::new("ana/demo/report.rpt"),
            &root,
            r#"{"title":"orders", "path":"$DATA:/a/orders.tbl", "field":"amount", "originalNode":"orders_amount", "moduleTablePath":"$DATA:/wrong.tbl"}"#,
        )
        .unwrap();
        assert_eq!(source.node_type, NodeType::Ui);
        assert_eq!(source.references.len(), 1);
        let reference = &source.references[0];
        assert_eq!(reference.edge_type, EdgeType::UiToTable);
        assert_eq!(reference.kind, UiReferenceKind::RawPath);
        assert_eq!(
            reference.resolved_path.as_deref(),
            Some("data/tables/a/orders.tbl")
        );
        assert_eq!(reference.field.as_deref(), Some("amount"));
        assert_eq!(reference.original_node.as_deref(), Some("orders_amount"));
    }

    #[test]
    fn dash_reads_module_and_dimension_paths_only() {
        let root = fixture(
            "dash",
            &["data/tables/a/orders.tbl", "data/tables/shared/date.tbl"],
        );
        let source = parse_ui_source(
            Path::new("ana/demo/dashboard.dash"),
            &root,
            r#"{"moduleTablePath":"$DATA:/a/orders.tbl", "dimensionPath":"../shared/date.tbl", "path":"$DATA:/ignored.tbl"}"#,
        )
        .unwrap();
        assert_eq!(source.references.len(), 2);
        let module = source
            .references
            .iter()
            .find(|reference| reference.kind == UiReferenceKind::ModuleTablePath)
            .unwrap();
        let dimension = source
            .references
            .iter()
            .find(|reference| reference.kind == UiReferenceKind::DimensionPath)
            .unwrap();
        assert_eq!(module.kind, UiReferenceKind::ModuleTablePath);
        assert_eq!(dimension.kind, UiReferenceKind::DimensionPath);
        assert_eq!(
            dimension.resolved_path.as_deref(),
            Some("data/tables/shared/date.tbl")
        );
    }

    #[test]
    fn missing_path_is_unresolved_without_same_name_fallback() {
        let root = fixture("missing", &["data/tables/a/orders.tbl"]);
        let source = parse_ui_source(
            Path::new("ana/demo/dashboard.dash"),
            &root,
            r#"{"moduleTablePath":"$DATA:/a/orders.tbl", "dimensionPath":"$DATA:/missing/orders.tbl"}"#,
        )
        .unwrap();
        let dimension = source
            .references
            .iter()
            .find(|reference| reference.kind == UiReferenceKind::DimensionPath)
            .unwrap();
        assert_eq!(dimension.resolved_path, None);
    }

    #[test]
    fn relative_dimension_without_owner_is_unresolved() {
        assert_eq!(
            resolve_table_reference("../shared/date.tbl", Path::new("/project"), None),
            None
        );
    }

    #[test]
    fn traversal_outside_tables_is_unresolved() {
        assert_eq!(
            resolve_table_reference("$DATA:/../../outside.tbl", Path::new("/project"), None),
            None
        );
    }

    #[test]
    fn malformed_json_fails_closed() {
        let result = parse_ui_source(Path::new("report.rpt"), Path::new("/project"), "{");
        assert!(matches!(result, Err(UiParseError::InvalidJson(_))));
    }
}
