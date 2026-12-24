//! 把脚本调用解析到脚本文件。
//!
//! 规则取自 BI 服务端与前端源码。能确定的才建边；确定不了的记成一条诊断，不猜。

use super::{
    DATAFLOW_HOOKS, PageBinding, ScriptCall, ScriptFacts, ScriptFile, ScriptKind, script_node_id,
};
use crate::graph::EdgeType;
use crate::graph_identity::{NodeIdKind, page_local_node_id};
use crate::scanner::{ReferenceUnresolved, has_uri_scheme};
use crate::superpage::{ActionEnabled, SuperPageMetadata};
use crate::ui_sources::{UiDocument, UiProject};
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::Arc;

/// 一条确定的脚本调用。
#[derive(Debug, Clone)]
pub struct ScriptLink {
    /// 调用方的节点 id。
    pub from: String,
    pub script: Arc<ScriptFile>,
    pub edge_type: EdgeType,
    /// 调用的函数；由调用方之外决定，或无从确定时为空。
    pub function: Option<String>,
    pub meta: Value,
}

/// 没有落到脚本文件，或落到了文件却找不到函数的调用。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnresolvedCall {
    pub node_id: String,
    /// 出问题的属性名。
    pub property: &'static str,
    pub detail: String,
}

/// 一个源文件里的全部脚本调用。
#[derive(Debug, Clone, Default)]
pub struct ScriptLinks {
    pub links: Vec<ScriptLink>,
    pub unresolved: Vec<UnresolvedCall>,
    /// 解析时查过的脚本文件，含不存在的：它们出现、消失或改动时要重新解析本文件。
    pub consulted: BTreeSet<String>,
}

impl ScriptLinks {
    fn report(&mut self, node_id: &str, property: &'static str, detail: impl Into<String>) {
        self.unresolved.push(UnresolvedCall {
            node_id: node_id.to_string(),
            property,
            detail: detail.into(),
        });
    }

    fn link(
        &mut self,
        from: &str,
        script: Arc<ScriptFile>,
        edge_type: EdgeType,
        function: Option<String>,
        meta: Value,
    ) {
        self.links.push(ScriptLink {
            from: from.to_string(),
            script,
            edge_type,
            function,
            meta,
        });
    }
}

/// `custom.ts` 的一个键因为什么适用于某个页面；顺序就是平台的优先级。
///
/// 匹配方式先于文件：项目级文件里按路径写的键，优先于应用文件里按类型写的键。
#[derive(Debug, Clone, Copy)]
enum KeyMatch {
    /// 完整路径，没有时用文件名。同一文件里两者不合并。
    Page,
    /// 扩展名，如 `spg`。
    Type,
    Any,
    /// 不在 `CustomJS` 里、由文件直接导出的 `CustomActions`。
    Fallback,
}

impl KeyMatch {
    const BY_PRIORITY: [Self; 4] = [Self::Page, Self::Type, Self::Any, Self::Fallback];
}

/// 解析脚本调用所需的项目上下文；每个脚本只读一次。
pub struct ScriptProject<'a> {
    project: &'a UiProject<'a>,
    scripts: RefCell<HashMap<String, Arc<ScriptFile>>>,
}

impl<'a> ScriptProject<'a> {
    pub fn new(project: &'a UiProject<'a>) -> Self {
        Self {
            project,
            scripts: RefCell::default(),
        }
    }

    /// 脚本文件；不在本次扫描的文件里时返回 `None`。
    fn script(&self, path: &str, links: &mut ScriptLinks) -> Result<Option<Arc<ScriptFile>>> {
        links.consulted.insert(path.to_string());
        if let Some(script) = self.scripts.borrow().get(path) {
            return Ok(Some(script.clone()));
        }
        let Some(kind) = ScriptKind::from_path(path) else {
            return Ok(None);
        };
        if !self.project.contains(path) {
            return Ok(None);
        }
        let content = self.project.read_file(path)?;
        let script = Arc::new(ScriptFile::new(path, kind, &content));
        self.scripts
            .borrow_mut()
            .insert(path.to_string(), script.clone());
        Ok(Some(script))
    }

    pub fn page_links(&self, path: &str, page: &SuperPageMetadata) -> Result<ScriptLinks> {
        let page_path = path.replace('\\', "/");
        let mut links = ScriptLinks::default();
        for component in &page.components {
            for action in &component.actions {
                if action.enabled == ActionEnabled::Off {
                    continue;
                }
                if let Some(call) = &action.script_call {
                    let id = format!("action:{page_path}|{}|{}", component.id, action.id);
                    self.resolve_call(&page_path, &id, call, &mut links)?;
                }
            }
        }
        for source in &page.sources {
            if source.model_type.as_deref() == Some("dataflow")
                && let Some(content) = &source.content
            {
                let id = page_local_node_id(NodeIdKind::Model, &page_path, &source.id)?;
                self.dataflow_calls(&page_path, &id, content, &mut links)?;
            }
        }
        Ok(links)
    }

    pub fn ui_links(&self, document: &UiDocument) -> Result<ScriptLinks> {
        let mut links = ScriptLinks::default();
        for action in &document.actions {
            if action.enabled == ActionEnabled::Off {
                continue;
            }
            if let Some(call) = &action.script_call {
                let id = document.action_node_id(&action.component, &action.id)?;
                self.resolve_call(&document.path, &id, call, &mut links)?;
            }
        }
        Ok(links)
    }

    pub fn table_links(&self, path: &str, content: &str) -> Result<ScriptLinks> {
        let mut links = ScriptLinks::default();
        let table: Value = serde_json::from_str(content)
            .with_context(|| format!("Failed to parse table metadata JSON for {path}"))?;
        // 与 `scanner/tbl.rs` 的模型身份同一口径：取文件名主干
        let name = Path::new(path)
            .file_stem()
            .with_context(|| format!("table path has no file name: {path}"))?
            .to_string_lossy();
        let path = path.replace('\\', "/");
        self.dataflow_calls(&path, &format!("model:{name}"), &table, &mut links)?;
        Ok(links)
    }

    /// 脚本导入的其他后端脚本。
    ///
    /// 相对写法与裸文件名都从导入方所在目录找，不补扩展名。前端脚本导入的是平台模块，不看。
    pub fn import_links(&self, script: &ScriptFile) -> Result<ScriptLinks> {
        let mut links = ScriptLinks::default();
        let id = script_node_id(&script.path);
        let facts = match &script.facts {
            Ok(facts) => facts,
            Err(reason) => {
                let detail = format!(
                    "script could not be parsed, so its functions and imports are unknown: {reason}"
                );
                links.report(&id, "source", detail);
                return Ok(links);
            }
        };
        if script.kind == ScriptKind::Frontend {
            return Ok(links);
        }
        for import in facts.imports.iter().filter(|import| is_project(import)) {
            match self.backend_script(&script.path, import, &mut links)? {
                Ok(target) => links.link(
                    &id,
                    target,
                    EdgeType::LinksScript,
                    None,
                    json!({"call": "import"}),
                ),
                Err(reason) => links.report(&id, "import", reason),
            }
        }
        Ok(links)
    }

    fn resolve_call(
        &self,
        page: &str,
        action: &str,
        call: &ScriptCall,
        links: &mut ScriptLinks,
    ) -> Result<()> {
        match call {
            ScriptCall::WebApi {
                url,
                has_method_param,
            } => self.web_api_call(page, action, url, *has_method_param, links),
            ScriptCall::PageFunction { function } => {
                self.page_function_call(page, action, function, links)
            }
        }
    }

    /// `webAPI` 动作：地址的路径部分是脚本，`method` 参数是函数名，缺省为 `execute`。
    fn web_api_call(
        &self,
        page: &str,
        action: &str,
        url: &str,
        has_method_param: bool,
        links: &mut ScriptLinks,
    ) -> Result<()> {
        // 查询参数里可能有口令，诊断只写路径
        let (path, query) = url.split_once('?').unwrap_or((url, ""));
        let path = path.split('#').next().unwrap_or(path).trim();
        if path.is_empty() {
            links.report(action, "url", "webAPI action has no url");
            return Ok(());
        }
        if path.contains("${") {
            let detail = format!("url path is computed at run time: {}", without_user(path));
            links.report(action, "url", detail);
            return Ok(());
        }
        if has_uri_scheme(path) || path.starts_with("//") {
            let detail = format!(
                "url names a host; whether that host serves this project is not in the metadata: {}",
                without_user(path)
            );
            links.report(action, "url", detail);
            return Ok(());
        }
        if !path.starts_with('/') {
            let detail = format!("url is not an absolute path, so its base is unknown: {path}");
            links.report(action, "url", detail);
            return Ok(());
        }
        // 地址可以省略 `.action`，服务端会补上
        let decoded = match urlencoding::decode(path) {
            Ok(decoded) if decoded.ends_with(".action") => decoded.into_owned(),
            Ok(decoded) => format!("{decoded}.action"),
            Err(error) => {
                links.report(action, "url", format!("malformed url {path}: {error}"));
                return Ok(());
            }
        };
        let script = match self.backend_script(page, &decoded, links)? {
            Ok(script) => script,
            Err(reason) => {
                links.report(action, "url", reason);
                return Ok(());
            }
        };
        let function = match query_method(query) {
            _ if has_method_param => Err(
                "the action also passes a parameter named method; which function runs is unknown"
                    .to_string(),
            ),
            Some(method) if method.contains("${") => {
                Err("the function (method) is computed at run time".to_string())
            }
            Some(method) => Ok(method),
            None => Ok("execute".to_string()),
        };
        let function = match function {
            Ok(function) => {
                if let Ok(facts) = &script.facts
                    && !facts.open_exports
                    && !facts.exports.contains(&function)
                {
                    let detail = format!("{} does not export {function}", script.path);
                    links.report(action, "url", detail);
                }
                Some(function)
            }
            Err(reason) => {
                links.report(action, "url", format!("{}: {reason}", script.path));
                None
            }
        };
        links.link(
            action,
            script,
            EdgeType::LinksScript,
            function,
            json!({"call": "webAPI"}),
        );
        Ok(())
    }

    /// 数据流里的脚本节点：`data/script/<scriptName>.action`；内联了脚本的节点不用文件。
    fn dataflow_calls(
        &self,
        path: &str,
        model: &str,
        content: &Value,
        links: &mut ScriptLinks,
    ) -> Result<()> {
        let entries = &DATAFLOW_HOOKS[..2];

        let Some(nodes) = content
            .pointer("/dataFlow/nodes")
            .and_then(Value::as_object)
        else {
            return Ok(());
        };
        for (key, node) in nodes {
            let text = |name: &str| {
                let value = node.get(name).and_then(Value::as_str);
                value.filter(|text| !text.is_empty())
            };
            if text("type") != Some("Script") || text("scriptES5").is_some() {
                continue;
            }
            let node_id = text("id").unwrap_or(key);
            let name = text("scriptName").unwrap_or(node_id);
            let target = self
                .project
                .file_in_project_of(path, &format!("data/script/{name}.action.ts"));
            let Some(script) = self.script(&target, links)? else {
                let detail =
                    format!("dataflow node {node_id} runs a script without source: {target}");
                links.report(model, "scriptName", detail);
                continue;
            };
            let mut entry = None;
            if let Ok(facts) = &script.facts {
                entry = entries
                    .iter()
                    .find(|name| facts.dataflow_hooks.contains(**name));
                if entry.is_none() {
                    let detail = format!(
                        "dataflow node {node_id}: {target} declares neither {}",
                        entries.join(" nor ")
                    );
                    links.report(model, "scriptName", detail);
                }
            }
            links.link(
                model,
                script,
                EdgeType::LinksScript,
                entry.map(ToString::to_string),
                json!({"call": "dataflow", "node_id": node_id}),
            );
        }
        Ok(())
    }

    /// 后端脚本的源文件；引用写的是编译产物 `x.action`。
    fn backend_script(
        &self,
        from: &str,
        reference: &str,
        links: &mut ScriptLinks,
    ) -> Result<Result<Arc<ScriptFile>, String>> {
        let target = match self.project.resolve_path(from, reference) {
            Ok(target) => target,
            Err(ReferenceUnresolved::AbsolutePath { .. }) => {
                return Ok(Err(format!("script is outside the project: {reference}")));
            }
            Err(reason) => return Ok(Err(reason.to_string())),
        };
        if !target.ends_with(".action") {
            return Ok(Err(format!("not a backend script: {reference}")));
        }
        let source = format!("{target}.ts");
        Ok(self
            .script(&source, links)?
            .ok_or_else(|| format!("script source does not exist: {source}")))
    }

    /// `script` 动作：在页面所属应用与项目级的 `custom.ts` 里找函数。
    fn page_function_call(
        &self,
        page: &str,
        action: &str,
        function: &str,
        links: &mut ScriptLinks,
    ) -> Result<()> {
        if function.is_empty() {
            links.report(action, "scriptFunction", "script action names no function");
            return Ok(());
        }
        // 应用文件优先于项目级文件；平台自带的 sysdata 脚本不在项目里
        let paths: Vec<String> = app_folder(page)
            .map(|app| format!("{app}/custom.ts"))
            .into_iter()
            .chain([self
                .project
                .file_in_project_of(page, "public/hooks/custom.ts")])
            .collect();
        let mut files = Vec::new();
        for path in &paths {
            files.extend(self.script(path, links)?);
        }
        match self.bound_function(page, function, &files) {
            Ok((script, key)) => links.link(
                action,
                script,
                EdgeType::ExecutesScript,
                Some(function.to_string()),
                json!({"page_key": key}),
            ),
            Err(reason) => {
                let detail = format!("script function {function}: {reason}");
                links.report(action, "scriptFunction", detail);
            }
        }
        Ok(())
    }

    /// 平台会执行的那个函数在哪个文件、哪个键下。
    fn bound_function(
        &self,
        page: &str,
        function: &str,
        files: &[Arc<ScriptFile>],
    ) -> Result<(Arc<ScriptFile>, String), String> {
        for matching in KeyMatch::BY_PRIORITY {
            for file in files {
                // 优先级更高的文件读不懂时，后面找到的也未必是平台执行的那个
                let facts = file
                    .facts
                    .as_ref()
                    .map_err(|_| format!("{} could not be parsed", file.path))?;
                let Some((key, binding)) = self.binding_for(page, matching, file, facts) else {
                    if facts.open_bindings {
                        return Err(format!("{} builds its bindings in code", file.path));
                    }
                    continue;
                };
                if binding.functions.contains(function) {
                    return Ok((file.clone(), key.to_string()));
                }
                if binding.open {
                    return Err(format!(
                        "{} builds the functions for {key} in code",
                        file.path
                    ));
                }
            }
        }
        let names: Vec<&str> = files.iter().map(|file| file.path.as_str()).collect();
        Err(match names.as_slice() {
            [] => "the page has no custom.ts".to_string(),
            names => format!("not bound to this page in {}", names.join(" or ")),
        })
    }

    fn binding_for<'f>(
        &self,
        page: &str,
        matching: KeyMatch,
        file: &ScriptFile,
        facts: &'f ScriptFacts,
    ) -> Option<(&'f str, &'f PageBinding)> {
        let name = page.rsplit('/').next().unwrap_or(page);
        let exact = |key: &str| {
            let found = facts.bindings.get_key_value(key);
            found.map(|(key, binding)| (key.as_str(), binding))
        };
        match matching {
            KeyMatch::Page => facts
                .bindings
                .iter()
                .find(|(key, _)| {
                    key.starts_with('/')
                        && self
                            .project
                            .resolve_path(&file.path, key)
                            .is_ok_and(|target| target == page)
                })
                .map(|(key, binding)| (key.as_str(), binding))
                .or_else(|| exact(name)),
            KeyMatch::Type => exact(name.rsplit_once('.')?.1),
            KeyMatch::Any => exact("*"),
            KeyMatch::Fallback => Some(("CustomActions", facts.fallback.as_ref()?)),
        }
    }
}

/// 页面所属的应用目录；平台按路径里最后一个 `.app` 目录切分。
fn app_folder(page: &str) -> Option<&str> {
    let end = page.rfind(".app/")? + ".app".len();
    Some(&page[..end])
}

/// 导入写法指向项目文件，而不是平台内置模块。
fn is_project(import: &str) -> bool {
    !import.contains("svr-api/")
}

/// 查询串里的 `method` 参数。
fn query_method(query: &str) -> Option<String> {
    query
        .split('#')
        .next()?
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(name, value)| *name == "method" && !value.is_empty())
        .map(|(_, value)| value.to_string())
}

/// 去掉地址里的 `用户:口令@`。
fn without_user(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("//") else {
        return url.to_string();
    };
    let (host, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let host = host.rsplit('@').next().unwrap_or(host);
    format!("{scheme}//{host}{path}")
}
