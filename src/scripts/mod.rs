//! 脚本文件（后端 `*.action.ts`、前端 `custom.ts`），以及页面、数据流怎样调用它们。
//!
//! 只记录「有哪些脚本、谁调用哪个函数」，不分析函数体，也不保存脚本原文。

#[cfg(feature = "cli-local")]
mod links;
#[cfg(feature = "cli-local")]
mod source;

#[cfg(feature = "cli-local")]
pub use links::{ScriptLink, ScriptLinks, ScriptProject, UnresolvedCall};
#[cfg(feature = "cli-local")]
pub use source::{DATAFLOW_HOOKS, PageBinding, ScriptFacts, ScriptFile, parse_facts};

/// 脚本运行在哪一侧。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScriptKind {
    /// `<名称>.action.ts`，服务端运行；同名 `.action` 是它的编译产物。
    Backend,
    /// `custom.ts`，浏览器端运行；`custom.js` 是它的编译产物。
    Frontend,
}

impl ScriptKind {
    pub fn from_path(path: &str) -> Option<Self> {
        let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
        if name == "custom.ts" {
            Some(Self::Frontend)
        } else if name.ends_with(".action.ts") {
            Some(Self::Backend)
        } else {
            None
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Backend => "backend",
            Self::Frontend => "frontend",
        }
    }
}

/// 页面动作里写着的脚本调用，尚未解析到文件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScriptCall {
    /// `webAPI` 动作：请求一个地址。
    WebApi {
        url: String,
        /// 动作参数里另有名为 `method` 的一项；它能否决定调用哪个函数，平台源码没有定论。
        has_method_param: bool,
    },
    /// `script` 动作：只写函数名，由平台到页面绑定的 `custom.ts` 里找。
    PageFunction { function: String },
}

impl ScriptCall {
    /// 由动作的原始属性得到；不调用脚本的动作返回 `None`。
    pub fn of_action<'p>(
        action_type: &str,
        url: Option<&str>,
        script_function: Option<&str>,
        mut param_names: impl Iterator<Item = &'p str>,
    ) -> Option<Self> {
        match action_type {
            "webAPI" => Some(Self::WebApi {
                url: url.unwrap_or_default().trim().to_string(),
                has_method_param: param_names.any(|name| name == "method"),
            }),
            "script" => Some(Self::PageFunction {
                function: script_function.unwrap_or_default().trim().to_string(),
            }),
            _ => None,
        }
    }
}

pub fn script_node_id(path: &str) -> String {
    format!("script:{path}")
}

/// 诊断与动作设置共用的地址：去掉查询串、片段和主机前的用户信息。
pub(crate) fn public_api_url(url: &str) -> String {
    let url = url.split(['?', '#']).next().unwrap_or_default().trim();
    let Some((scheme, rest)) = url.split_once("//") else {
        return url.to_string();
    };
    let (host, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let host = host.rsplit('@').next().unwrap_or(host);
    format!("{scheme}//{host}{path}")
}
