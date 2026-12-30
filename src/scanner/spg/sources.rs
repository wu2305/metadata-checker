//! 页面数据源背后的表和列。
//!
//! 数据源要么指向一张表文件，要么把数据流写在页面里。这里一次解析好，建图与诊断用同一份
//! 结果，两边不会对「哪些引用连得上」给出不同的答案。

use super::PageIdentityMode;
use crate::superpage::references::{PageReferences, ReferenceTarget, source_expressions};
use crate::superpage::{SpgSource, SuperPageMetadata};
use crate::ui_sources::flow::{self, FlowLogic};
use crate::ui_sources::{ModelFields, ModelTarget, TableIdentity, UiProject, flow_inputs};
use anyhow::Result;
use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::Arc;

/// 平台给每个数据源加上的分页取值，不是表里的列；平台比较时不区分大小写。
const PAGING_VALUES: [&str; 7] = [
    "rowCount__",
    "totalRowCount__",
    "totalPageCount__",
    "pageIndex__",
    "pageSize__",
    "hasNextPage__",
    "hasPreviousPage__",
];

/// 数据源指向的表文件。
pub(super) struct SourceTable {
    pub(super) target: ModelTarget,
    /// 表里有哪些列；没有绑定项目，或表文件本身读不出来（由它自己的扫描报告）时为空。
    columns: Option<Arc<ModelFields>>,
}

/// 写在页面里的数据流。
pub(super) struct EmbeddedFlow {
    columns: ModelFields,
    /// 源文件里的写法，与它指向的表。
    pub(super) inputs: Vec<(String, ModelTarget)>,
    /// 加工步骤、公式和列的来源；没有绑定项目时为空。
    pub(super) logic: FlowLogic,
}

/// 没有落到表或列上的引用。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct UnresolvedTable {
    pub(super) source: String,
    pub(super) json_path: String,
    pub(super) detail: String,
}

/// 引用写到的列在表里的情况。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Column<'a> {
    /// 列的标识。
    Known(&'a str),
    /// 平台提供的量（总行数、字段名列表等）或「所有列」，不是表里的某一列。
    Computed,
    /// 表里没有这一列。
    Missing,
    /// 列清单读不到，无从判断。
    Unlisted,
}

/// `(数据源, 字段)` 的选项所在的表，或找不到的原因。
type OptionTables = HashMap<(String, String), Result<Arc<ModelFields>, String>>;

/// 引用经字段取到的维表列，逐级一项：`客户.地区.名称` 先后用到客户表的地区、地区表的名称。
type DimensionColumns = HashMap<ReferenceTarget, Vec<(Arc<ModelFields>, String)>>;

#[derive(Default)]
pub(in crate::scanner) struct PageSources {
    tables: HashMap<String, SourceTable>,
    flows: HashMap<String, EmbeddedFlow>,
    pub(super) unresolved: Vec<UnresolvedTable>,
    option_tables: OptionTables,
    dimension_columns: DimensionColumns,
    /// 解析时查过的表文件，含不存在的：它们出现、消失或改动时要重新解析本页。
    pub(super) consulted: BTreeSet<String>,
}

impl PageSources {
    pub(super) fn resolve(
        page: &str,
        meta: &SuperPageMetadata,
        identity: PageIdentityMode<'_>,
    ) -> Result<Self> {
        let mut found = Self::default();
        for (index, source) in meta.sources.iter().enumerate() {
            let json_path = format!("sources[{index}]");
            if let Some(reference) = &source.path {
                let json_path = format!("{json_path}.path");
                if let Some(target) = found.table(page, source, reference, json_path, identity)? {
                    let columns = identity.columns_of(&target);
                    let table = SourceTable { target, columns };
                    found.tables.insert(source.id.clone(), table);
                }
            } else if let Some(content) = &source.content {
                found.read_flow(page, source, content, &json_path, identity)?;
            }
        }
        Ok(found)
    }

    /// 将表单短名编译为实际列标识。组件和动作共用结果，避免误指同名列。
    /// 外部表未提供清单时保留逻辑绑定；能确定缺列时只留下原位置的诊断。
    pub(super) fn bind_component_fields(
        &self,
        refs: &mut PageReferences,
        custom: &std::collections::HashSet<(&str, &str)>,
    ) {
        use crate::superpage::references::{ReferenceOwner, ReferenceUse, UnresolvedName};
        refs.found.retain_mut(|r| {
            if !matches!(r.owner, ReferenceOwner::Component(_)) || r.usage != ReferenceUse::Write {
                return true;
            }
            let ReferenceTarget::Model { source, field: Some(field) } = &mut r.target else {
                return true;
            };
            let Some(fields) = self.fields_of(source) else {
                return true;
            };
            if let Some(column) = fields.submit_column(field) {
                if field != column {
                    column.clone_into(field);
                }
                return true;
            }
            if custom.contains(&(source.as_str(), field.as_str())) {
                return true;
            }
            let key = &r.key;
            let holder = &fields.target.path;
            let detail = format!(
                "{source} has no column {field} available to {key} (columns are defined in {holder})"
            );
            refs.unresolved.push(UnresolvedName {
                owner: r.owner.clone(),
                json_path: r.json_path.clone(),
                detail,
            });
            false
        });
    }

    /// 先有数据源列清单才能确定 submitField 的归属，再处理引用涉及的选项表和维表。
    pub(super) fn resolve_references(
        &mut self,
        page: &str,
        meta: &SuperPageMetadata,
        references: &PageReferences,
        identity: PageIdentityMode<'_>,
    ) -> Result<()> {
        if let PageIdentityMode::InProject(project) = identity {
            for reference in &references.found {
                if let ReferenceTarget::OptionColumn { source, field, .. } = &reference.target {
                    let key = (source.clone(), field.clone());
                    if !self.option_tables.contains_key(&key) {
                        let table = self.option_table(page, source, field, project)?;
                        self.option_tables.insert(key, table);
                    }
                }
            }
            let of_sources = source_expressions(meta);
            let of_sources = of_sources.iter().flat_map(|found| &found.references);
            // 写入绑定的是整列，不沿列名中的点号访问维表。
            let targets = references
                .found
                .iter()
                .filter(|r| r.usage != crate::superpage::references::ReferenceUse::Write)
                .map(|r| &r.target);
            for target in targets.chain(of_sources.map(|(_, target)| target)) {
                if !self.dimension_columns.contains_key(target) {
                    self.follow_dimensions(page, target, project)?;
                }
            }
        }
        Ok(())
    }

    /// 沿 `字段.维表属性.…` 逐级找到维表的列。
    ///
    /// 日期字段的 `.year`、各种字段的 `.txt` 也写在这个位置：它们不是列，在那一级停下。
    fn follow_dimensions(
        &mut self,
        page: &str,
        target: &ReferenceTarget,
        project: &UiProject<'_>,
    ) -> Result<()> {
        let (start, written, mut from) = match target {
            ReferenceTarget::Model {
                source,
                field: Some(field),
            } if field.contains('.') => {
                let from = self.tables.get(source).map(|table| &table.target.path);
                let from = from.map_or(page, String::as_str).to_string();
                (self.fields_of(source).cloned().map(Arc::new), field, from)
            }
            ReferenceTarget::OptionColumn {
                source,
                field,
                column,
            } if column.contains('.') => {
                let key = (source.clone(), field.clone());
                let Some(Ok(table)) = self.option_tables.get(&key) else {
                    return Ok(());
                };
                (Some(table.clone()), column, table.target.path.clone())
            }
            _ => return Ok(()),
        };
        let Some(mut table) = start else {
            return Ok(());
        };
        let mut columns = Vec::new();
        let mut parts = written.split('.');
        let mut column = parts.next().unwrap_or_default();
        for next in parts {
            let key = table.column_or_display_name(column);
            let Some(reference) = key.and_then(|key| table.dimension_table(key)) else {
                break;
            };
            if let Ok(path) = project.resolve_path(&from, reference) {
                self.consulted.insert(path);
            }
            // 指不到维表的字段由表文件自己的扫描报告
            let Ok(dimension) = project.resolve_table(&from, reference) else {
                break;
            };
            let Ok(dimension) = project.table(&dimension.path) else {
                break;
            };
            let Some(key) = dimension.column_or_display_name(next).map(str::to_string) else {
                break;
            };
            from = dimension.target.path.clone();
            columns.push((dimension.clone(), key));
            (table, column) = (dimension, next);
        }
        self.dimension_columns.insert(target.clone(), columns);
        Ok(())
    }

    /// 引用经字段取到的维表列。
    pub(super) fn dimension_columns(
        &self,
        target: &ReferenceTarget,
    ) -> impl Iterator<Item = (&ModelFields, &str)> {
        let columns = self.dimension_columns.get(target);
        columns
            .into_iter()
            .flatten()
            .map(|(table, key)| (&**table, key.as_str()))
    }

    /// 选项来自字段的维表；字段没有维表时来自字段所在的表。
    fn option_table(
        &mut self,
        page: &str,
        source: &str,
        field: &str,
        project: &UiProject<'_>,
    ) -> Result<Result<Arc<ModelFields>, String>> {
        let Some(fields) = self.fields_of(source) else {
            return Ok(Err(format!("the table of {source} cannot be read")));
        };
        let Some(key) = fields.column_or_display_name(field) else {
            return Ok(Err(format!("{source} has no column {field}")));
        };
        let from = match self.tables.get(source) {
            Some(table) => table.target.path.clone(),
            None => page.to_string(),
        };
        let Some(reference) = fields.dimension_table(key) else {
            return Ok(Ok(Arc::new(fields.clone())));
        };
        let reference = reference.to_string();
        if let Ok(path) = project.resolve_path(&from, &reference) {
            self.consulted.insert(path);
        }
        Ok(match project.resolve_table(&from, &reference) {
            Ok(target) => project
                .table(&target.path)
                .map_err(|problem| format!("{problem:#}")),
            Err(problem) => Err(format!("dimension table of {source}.{field}: {problem}")),
        })
    }

    /// 选项列表的列在哪张表、叫什么：`(表, 列标识, 显示名)`。
    pub(super) fn option_column(
        &self,
        source: &str,
        field: &str,
        column: &str,
    ) -> Result<(&ModelTarget, &str, &str), String> {
        let key = (source.to_string(), field.to_string());
        let table = match self.option_tables.get(&key) {
            Some(Ok(table)) => table,
            Some(Err(problem)) => return Err(problem.clone()),
            None => return Err(format!("the options of {source}.{field} were not read")),
        };
        // `ORG_ID.名称` 是先取选项表的列，再取那一列的维表属性
        let written = column.split('.').next().unwrap_or(column);
        let Some(found) = table.column_or_display_name(written) else {
            let holder = &table.target.path;
            return Err(format!(
                "the options of {source}.{field} have no column {written} (columns are defined in {holder})"
            ));
        };
        Ok((&*table.target, found, table.display_name(found)))
    }

    fn read_flow(
        &mut self,
        page: &str,
        source: &SpgSource,
        content: &serde_json::Value,
        json_path: &str,
        identity: PageIdentityMode<'_>,
    ) -> Result<()> {
        let mut inputs = Vec::new();
        for input in flow_inputs(content) {
            let json_path = format!("{json_path}.content.{}", input.json_path);
            if let Some(target) = self.table(page, source, input.reference, json_path, identity)? {
                inputs.push((input.reference.to_string(), target));
            }
        }
        let target = ModelTarget::embedded(page, &source.id, identity.tables())?;
        let mut logic = FlowLogic::default();
        if let PageIdentityMode::InProject(project) = identity {
            let json_path = format!("{json_path}.content");
            logic = flow::parse(project, page, &target, content, &json_path)?;
            let unresolved = logic.unresolved.iter().map(|problem| UnresolvedTable {
                source: source.id.clone(),
                json_path: problem.json_path.clone(),
                detail: problem.detail.clone(),
            });
            self.unresolved.extend(unresolved);
            self.consulted.extend(logic.consulted.iter().cloned());
        }
        let flow = EmbeddedFlow {
            columns: ModelFields::new(target, content.clone()),
            inputs,
            logic,
        };
        self.flows.insert(source.id.clone(), flow);
        Ok(())
    }

    /// 引用指向的表；指不到时记下原因。
    fn table(
        &mut self,
        page: &str,
        source: &SpgSource,
        reference: &str,
        json_path: String,
        identity: PageIdentityMode<'_>,
    ) -> Result<Option<ModelTarget>> {
        let project = match identity {
            PageIdentityMode::InProject(project) => project,
            PageIdentityMode::LegacyGlobal => {
                let path = reference.trim_end_matches('/');
                let named = Path::new(path).file_stem().is_some();
                return named
                    .then(|| ModelTarget::table(path, TableIdentity::Name))
                    .transpose();
            }
        };
        if let Ok(path) = project.resolve_path(page, reference) {
            self.consulted.insert(path);
        }
        match project.resolve_table(page, reference) {
            Ok(target) => Ok(Some(target)),
            Err(problem) => {
                self.unresolved.push(UnresolvedTable {
                    source: source.id.clone(),
                    json_path,
                    detail: problem.to_string(),
                });
                Ok(None)
            }
        }
    }

    pub(super) fn table_of(&self, source: &str) -> Option<&SourceTable> {
        self.tables.get(source)
    }

    pub(super) fn flow(&self, source: &str) -> Option<&EmbeddedFlow> {
        self.flows.get(source)
    }

    /// 数据源背后的表或数据流；读不到时为空。
    pub(super) fn fields_of(&self, source: &str) -> Option<&ModelFields> {
        match (self.tables.get(source), self.flows.get(source)) {
            (Some(table), _) => table.columns.as_deref(),
            (None, flow) => flow.map(|flow| &flow.columns),
        }
    }

    /// `written` 是引用里写的列名。
    pub(super) fn column(&self, source: &str, written: &str) -> Column<'_> {
        let is_paging = PAGING_VALUES
            .iter()
            .any(|name| name.eq_ignore_ascii_case(written));
        if written == "*" || is_paging || written.starts_with('$') {
            return Column::Computed;
        }
        let Some(columns) = self.fields_of(source) else {
            return Column::Unlisted;
        };
        columns
            .column_or_display_name(written)
            .map_or(Column::Missing, Column::Known)
    }
}
