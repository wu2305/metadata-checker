//! 解析看板 / 报表 / 门户时需要的项目上下文：文件清单、路径引用、模型表字段、页面参数。
//!
//! 这些文件引用字段时写的是物理列名（`dbfield`），图里的字段身份却是业务名，两者的对应
//! 关系只在被引用的 `.tbl` 里；所以解析必须能读到别的文件。

use super::{ModelTarget, PageKind, TableIdentity};
use crate::scanner::{
    ReferenceUnresolved, has_uri_scheme, join_root_sibling, locate_app_dir, locate_project_root,
    split_dollar_prefix,
};
use anyhow::{Context, Result};
use serde_json::Value;
use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

/// BI formatVarName 和 ModelFieldBuilder.getShortId 用于表单的字段键。
/// 首位数字、点号、空格等都需要方括号，右括号写两次。getField 对生成的键转大写。
fn submit_field_key(name: &str) -> String {
    let bare = name.chars().enumerate().all(|(index, c)| {
        c.is_ascii_alphabetic()
            || matches!(c, '_' | '$' | '@' | '一'..='龥')
            || (index != 0 && c.is_ascii_digit())
    });
    let upper = name.to_uppercase();
    if bare {
        upper
    } else {
        format!("[{}]", upper.replace(']', "]]"))
    }
}

/// 一个数据模型：它的身份，以及从引用写法到列的对应。
#[derive(Debug, Clone)]
pub struct ModelFields {
    pub target: Arc<ModelTarget>,
    /// 小写 `dbfield` 到列的标识，见 [`super::columns`]。
    columns: HashMap<String, String>,
    /// 表单按可见列的短 id 查找，不接受任意显示名。
    submit_columns: HashMap<String, String>,
    /// 显示名到列的标识。
    display_names: HashMap<String, String>,
    /// 定义里声明的参数名。
    params: Vec<String>,
    /// 列标识到显示名；没有显示名的列不在其中。
    names: HashMap<String, String>,
    /// 小写 `dbfield` 到维表引用，写法相对模型所在的文件。
    dimension_tables: HashMap<String, String>,
}

impl ModelFields {
    /// 由模型定义（`.tbl` 内容或内嵌数据流的 `content`）建立对应关系。
    pub fn new(target: ModelTarget, definition: Value) -> Self {
        let fields = crate::tbl_single::with_all_fields(definition);
        let mut columns = HashMap::new();
        let mut submit_columns = HashMap::new();
        let mut display_names = HashMap::new();
        let mut names = HashMap::new();
        let mut dimension_tables = HashMap::new();
        for (key, field) in super::columns(&fields, target.identity) {
            let text = |key: &str| field.get(key).and_then(Value::as_str);
            // 与 columns() 分配的身份一致，重复物理名的后续列只占用其显示名。
            let column = text("dbfield")
                .filter(|name| !name.is_empty())
                .unwrap_or(&key);
            let physical = columns
                .entry(column.to_lowercase())
                .or_insert_with(|| key.clone());
            // createField 在登记字段前跳过隐藏列；物理表定义仍要保留。
            if field.get("hidden") != Some(&Value::Bool(true))
                && field.get("isFolder") != Some(&Value::Bool(true))
            {
                submit_columns.insert(submit_field_key(column), physical.clone());
            }
            if let Some(name) = text("name").filter(|name| !name.is_empty()) {
                display_names.insert(name.to_string(), key.clone());
                names.insert(key.clone(), name.to_string());
            }
            if let Some(reference) = field.get("dimensionPath").and_then(Value::as_str)
                && !reference.is_empty()
            {
                dimension_tables.insert(key.to_lowercase(), reference.to_string());
            }
        }
        let params = items(&fields, "parameters")
            .filter_map(|param| Some(param.get("name")?.as_str()?.to_string()))
            .collect();
        Self {
            params,
            target: Arc::new(target),
            columns,
            submit_columns,
            display_names,
            names,
            dimension_tables,
        }
    }

    /// 物理列名对应的列标识；大小写不敏感。
    pub fn column(&self, column: &str) -> Option<&str> {
        self.columns.get(&column.to_lowercase()).map(String::as_str)
    }

    /// 仅处理 compileSubmitField 所用的模型字段短名。
    pub(crate) fn submit_column(&self, written: &str) -> Option<&str> {
        self.submit_columns
            .get(&written.to_uppercase())
            .map(String::as_str)
    }

    /// 同 [`Self::column`]，物理列名对不上时再按显示名找：`.spg` 页面两种写法都有。
    pub fn column_or_display_name(&self, written: &str) -> Option<&str> {
        self.column(written)
            .or_else(|| self.display_names.get(written).map(String::as_str))
    }

    /// 可静态确认的输出列，按稳定顺序枚举，避免散列表顺序影响图。
    pub(crate) fn column_ids(&self) -> BTreeSet<&str> {
        self.columns.values().map(String::as_str).collect()
    }

    pub fn declares_param(&self, name: &str) -> bool {
        self.params.iter().any(|param| param == name)
    }

    /// 按显示名找列，找不到再按物理列名：表自己的公式和数据流里写的是显示名。
    /// 都不区分大小写，只有大小写不同的列以写法完全一致的为准。
    pub fn column_named(&self, name: &str) -> Option<&str> {
        let exact = self.display_names.get(name).map(String::as_str);
        exact.or_else(|| self.column(name)).or_else(|| {
            // 只靠大小写折叠找列时，不能让 HashMap 的遍历顺序决定血缘。
            let folded = name.to_lowercase();
            let mut names = self
                .names
                .iter()
                .filter(|(_, known)| known.to_lowercase() == folded);
            let (key, _) = names.next()?;
            names.next().is_none().then_some(key.as_str())
        })
    }

    /// 列标识对应的显示名；没有登记显示名时就是标识本身。
    pub fn display_name<'c>(&'c self, key: &'c str) -> &'c str {
        self.names.get(key).map_or(key, String::as_str)
    }

    /// 列关联的维表引用；多数列没有维表。
    pub fn dimension_table(&self, column: &str) -> Option<&str> {
        self.dimension_tables
            .get(&column.to_lowercase())
            .map(String::as_str)
    }
}

/// 表引用没有落到表文件上的原因。
#[derive(Debug)]
pub enum TableUnresolved {
    Path(ReferenceUnresolved),
    NotATable {
        target: String,
    },
    /// 路径里有节点 id 的保留字符。
    InvalidPath(anyhow::Error),
}

impl From<ReferenceUnresolved> for TableUnresolved {
    fn from(problem: ReferenceUnresolved) -> Self {
        Self::Path(problem)
    }
}

impl std::fmt::Display for TableUnresolved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Path(ReferenceUnresolved::TargetMissing { target }) => {
                write!(f, "source table does not exist: {target}")
            }
            Self::Path(problem) => problem.fmt(f),
            Self::NotATable { target } => {
                write!(f, "source target is not a .tbl table: {target}")
            }
            Self::InvalidPath(problem) => write!(f, "{problem:#}"),
        }
    }
}

fn path_segments(path: &str) -> Vec<&str> {
    path.split('/').filter(|part| !part.is_empty()).collect()
}

/// 读取项目内文件的函数，参数是逻辑路径。
type ReadFile<'a> = Box<dyn Fn(&str) -> Result<Vec<u8>> + 'a>;

/// 一次扫描共用的项目上下文；读过的表和参数只读一次。
pub struct UiProject<'a> {
    /// 本次发现的文件（正斜杠逻辑路径，有序）。
    files: BTreeSet<String>,
    /// 扫描根的项目名：目录名与绑定名都算。绝对引用 `/<项目名>/...` 靠它认出本项目。
    names: Vec<String>,
    /// 各项目根目录，由 `app/`、`ana/`、`data/` 所在的位置得出。
    roots: BTreeSet<Vec<String>>,
    identity: TableIdentity,
    read: ReadFile<'a>,
    tables: RefCell<HashMap<String, Arc<ModelFields>>>,
    params: RefCell<HashMap<String, Arc<HashSet<String>>>>,
}

impl<'a> UiProject<'a> {
    pub fn new(
        files: impl IntoIterator<Item = String>,
        names: impl IntoIterator<Item = String>,
        identity: TableIdentity,
        read: impl Fn(&str) -> Result<Vec<u8>> + 'a,
    ) -> Self {
        let files: BTreeSet<String> = files
            .into_iter()
            .map(|path| path.replace('\\', "/"))
            .collect();
        let roots = files.iter().filter_map(|path| {
            let segments = path_segments(path);
            let root = locate_project_root(&segments, locate_app_dir(&segments))?;
            Some(root.iter().map(|segment| segment.to_string()).collect())
        });
        Self {
            roots: roots.collect(),
            files,
            names: names.into_iter().collect(),
            identity,
            read: Box::new(read),
            tables: RefCell::default(),
            params: RefCell::default(),
        }
    }

    pub fn identity(&self) -> TableIdentity {
        self.identity
    }

    /// 把引用解析成本次扫描发现的表文件。
    pub fn resolve_table(
        &self,
        from: &str,
        reference: &str,
    ) -> Result<ModelTarget, TableUnresolved> {
        let path = self.resolve_file(from, reference)?;
        if !path.ends_with(".tbl") {
            return Err(TableUnresolved::NotATable { target: path });
        }
        ModelTarget::table(&path, self.identity).map_err(TableUnresolved::InvalidPath)
    }

    /// 把引用解析成本次扫描发现的文件。
    ///
    /// 目标不在清单里一律是错误：图里不留没有文件的节点。
    pub fn resolve_file(&self, from: &str, reference: &str) -> Result<String, ReferenceUnresolved> {
        let target = self.resolve_path(from, reference)?;
        if self.files.contains(&target) {
            Ok(target)
        } else {
            Err(ReferenceUnresolved::TargetMissing { target })
        }
    }

    /// 解析成页面（`.spg`、看板、报表或门户）。
    pub fn resolve_page(
        &self,
        from: &str,
        reference: &str,
    ) -> Result<(PageKind, String), ReferenceUnresolved> {
        let target = self.resolve_path(from, reference)?;
        self.page_at(target)
    }

    pub(super) fn page_at(
        &self,
        target: String,
    ) -> Result<(PageKind, String), ReferenceUnresolved> {
        let Some(kind) = PageKind::from_path(&target) else {
            return Err(ReferenceUnresolved::NotAPage { target });
        };
        if self.files.contains(&target) {
            Ok((kind, target))
        } else {
            Err(ReferenceUnresolved::TargetMissing { target })
        }
    }

    #[cfg(feature = "cli-local")]
    pub(crate) fn contains(&self, path: &str) -> bool {
        self.files.contains(path)
    }

    pub(crate) fn read_file(&self, path: &str) -> Result<Vec<u8>> {
        (self.read)(path).with_context(|| format!("failed to read {path}"))
    }

    /// `from` 所在项目根目录下的 `path`，不检查是否存在。
    #[cfg(feature = "cli-local")]
    pub(crate) fn file_in_project_of(&self, from: &str, path: &str) -> String {
        let segments = path_segments(from);
        join_root_sibling(self.root_of(&segments), path)
    }

    /// 文件所在的项目根。
    ///
    /// `public/`、`settings/` 里的文件自己看不出根在哪，取包含它的最近一个已知项目根；
    /// 一个都没有时以扫描根为准，猜错也只会落到不存在的文件上。
    fn root_of<'s>(&self, segments: &'s [&'s str]) -> &'s [&'s str] {
        if let Some(root) = locate_project_root(segments, locate_app_dir(segments)) {
            return root;
        }
        let folders = segments.len().saturating_sub(1);
        let length = (0..=folders).rev().find(|&length| {
            let folder: Vec<String> = segments[..length].iter().map(ToString::to_string).collect();
            self.roots.contains(&folder)
        });
        &segments[..length.unwrap_or_default()]
    }

    /// 文件夹（含各级子文件夹）下的全部文件，按路径排序。
    pub fn files_under(&self, folder: &str) -> impl Iterator<Item = &str> {
        let prefix = format!("{folder}/");
        self.files
            .range(prefix.clone()..)
            .map(String::as_str)
            .take_while(move |path| path.starts_with(&prefix))
    }

    /// 展开引用写法，得到扫描根下的路径，不检查目标是否存在。
    ///
    /// 写法有四种：`$前缀:/x`、绝对路径 `/<项目名>/x`、相对当前文件的路径、裸文件名。
    /// 前缀对应的目录取自 BI 服务端的定义；没有特别规定的前缀就是同名（小写）目录。
    pub fn resolve_path(&self, from: &str, reference: &str) -> Result<String, ReferenceUnresolved> {
        let reference = reference.trim();
        let segments = path_segments(from);
        let app_dir = locate_app_dir(&segments);
        let root = self.root_of(&segments);
        let joined = if let Some((prefix, rest)) = split_dollar_prefix(reference) {
            let rest = rest.trim_start_matches('/');
            if has_uri_scheme(rest) {
                return Err(ReferenceUnresolved::Uri {
                    reference: reference.to_string(),
                });
            }
            let base = match prefix.to_ascii_lowercase().as_str() {
                "$tapp:" => match app_dir {
                    Some(index) => segments[..=index].join("/"),
                    None => return Err(ReferenceUnresolved::NoAppRoot { prefix: "$TAPP:" }),
                },
                "$data:" => join_root_sibling(root, "data/tables"),
                "$userdata:" => join_root_sibling(root, "data/users"),
                "$projectimg:" => join_root_sibling(root, "settings/attachments/library"),
                "$innerimg:" => join_root_sibling(root, "settings/attachments/private"),
                other => join_root_sibling(root, other.trim_matches(['$', ':'])),
            };
            format!("{base}/{rest}")
        } else if has_uri_scheme(reference) {
            return Err(ReferenceUnresolved::Uri {
                reference: reference.to_string(),
            });
        } else if let Some(absolute) = reference.strip_prefix('/') {
            self.resolve_absolute(root, absolute).ok_or_else(|| {
                ReferenceUnresolved::AbsolutePath {
                    reference: reference.to_string(),
                }
            })?
        } else {
            let folder = &segments[..segments.len().saturating_sub(1)];
            join_root_sibling(folder, reference)
        };
        crate::graph_identity::normalize_project_path(&joined).map_err(|_| {
            ReferenceUnresolved::EscapesRoot {
                reference: reference.to_string(),
            }
        })
    }

    /// 绝对路径的第一段是项目名。扫描根就是项目目录时，只有本项目可达；扫描根更高时，
    /// 并列的其他项目也在清单里。
    fn resolve_absolute(&self, root: &[&str], absolute: &str) -> Option<String> {
        let (project, rest) = absolute.split_once('/')?;
        match root.split_last() {
            None => (self.names.iter().any(|name| name == project)).then(|| rest.to_string()),
            Some((_, parents)) => Some(join_root_sibling(parents, absolute)),
        }
    }

    /// 物理表的字段对应关系。`path` 必须来自 [`Self::resolve_file`]。
    pub fn table(&self, path: &str) -> Result<Arc<ModelFields>> {
        if let Some(table) = self.tables.borrow().get(path) {
            return Ok(table.clone());
        }
        let target = ModelTarget::table(path, self.identity)?;
        let table = Arc::new(ModelFields::new(target, self.read_json(path)?));
        self.tables
            .borrow_mut()
            .insert(path.to_string(), table.clone());
        Ok(table)
    }

    /// 目标页面声明的参数名。`.spg` 的参数由它自己的扫描负责，这里不读。
    pub fn declared_params(&self, path: &str) -> Result<Arc<HashSet<String>>> {
        if let Some(params) = self.params.borrow().get(path) {
            return Ok(params.clone());
        }
        let content = self.read_json(path)?;
        let names = Arc::new(super::page::param_names(&content).collect::<HashSet<_>>());
        self.params
            .borrow_mut()
            .insert(path.to_string(), names.clone());
        Ok(names)
    }

    fn read_json(&self, path: &str) -> Result<Value> {
        let bytes = self.read_file(path)?;
        crate::metadata_json::parse(&bytes).with_context(|| format!("failed to parse {path}"))
    }
}

/// 数组字段的迭代器；字段缺失等同空数组。
pub(super) fn items<'v>(value: &'v Value, key: &str) -> impl Iterator<Item = &'v Value> + use<'v> {
    value
        .get(key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
}
