//! 页面数据源背后的表和列。
//!
//! 数据源要么指向一张表文件，要么把数据流写在页面里。这里一次解析好，建图与诊断用同一份
//! 结果，两边不会对「哪些引用连得上」给出不同的答案。

use super::PageIdentityMode;
use crate::superpage::{SpgSource, SuperPageMetadata};
use crate::ui_sources::flow::{self, FlowLogic};
use crate::ui_sources::{ModelFields, ModelTarget, TableIdentity, flow_inputs};
use anyhow::Result;
use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::Arc;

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

#[derive(Default)]
pub(super) struct PageSources {
    tables: HashMap<String, SourceTable>,
    flows: HashMap<String, EmbeddedFlow>,
    pub(super) unresolved: Vec<UnresolvedTable>,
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
        if matches!(written, "*" | "totalRowCount__") || written.starts_with('$') {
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
