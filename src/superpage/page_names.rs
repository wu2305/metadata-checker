//! 页面表达式里的名称指向本页声明的哪个数据源、组件或参数。
//!
//! 平台比较这些名称时不区分大小写。列表列、弹出面板的页等「组件的一部分」（如列表列
//! `list.column`）在平台里的完整 id 是 `<所属组件>.<id>`，表达式写 `list1.column1.value`；
//! 不同列表可以各有一个 `column1`，只有连同所属组件才认得出是哪一个。

use super::{SuperPageMetadata, references::ReferenceTarget};
use std::collections::{HashMap, HashSet};

/// 类型不带点的部分：移动列表的字段与按钮、宫格的格子。
const PART_TYPES: [&str; 5] = [
    "attrField",
    "labelField",
    "stateField",
    "operateButton",
    "griditem",
];

pub(crate) fn is_part(component_type: &str) -> bool {
    component_type.contains('.') || PART_TYPES.contains(&component_type)
}

pub(crate) struct PageNames<'v> {
    sources: Declared<'v>,
    components: HashMap<String, &'v str>,
    instances: HashSet<&'v str>,
    params: Declared<'v>,
    /// 参数的名称到它的 id。
    param_names: Declared<'v>,
    /// 所属组件的 id、部分自己的 id（小写，不含重复编号）到节点所用的 id。
    parts: HashMap<(&'v str, String), &'v str>,
}

/// 一类声明的 id。
#[derive(Default)]
struct Declared<'v> {
    exact: HashMap<&'v str, &'v str>,
    /// 小写的 id；只有大小写不同的几个 id 以先声明的为准。
    folded: HashMap<String, &'v str>,
}

impl<'v> FromIterator<&'v str> for Declared<'v> {
    fn from_iter<T: IntoIterator<Item = &'v str>>(ids: T) -> Self {
        let mut declared = Self::default();
        for id in ids {
            declared.add(id, id);
        }
        declared
    }
}

impl<'v> Declared<'v> {
    /// 同一个写法已经指向别的声明时保留先登记的。
    fn add(&mut self, written: &'v str, id: &'v str) {
        self.exact.entry(written).or_insert(id);
        self.folded.entry(written.to_lowercase()).or_insert(id);
    }

    fn find(&self, name: &str) -> Option<&'v str> {
        let exact = self.exact.get(name);
        exact
            .or_else(|| self.folded.get(&name.to_lowercase()))
            .copied()
    }
}

impl<'v> PageNames<'v> {
    pub(crate) fn new(meta: &'v SuperPageMetadata) -> Self {
        let mut parts = HashMap::new();
        let mut components = HashMap::new();
        let mut instances = HashSet::new();
        // 加载已保存页面走 addToComponentsMap(canvas)，不传设计器复制时的 checkId。
        // 普通组件按大写 id 后登记者覆盖前者；部件只在所属组件下解析。
        for component in &meta.components {
            let id = component.id.as_str();
            instances.insert(id);
            let written = meta
                .original_component_ids
                .get(id)
                .map_or(id, String::as_str);
            if let Some(owner) = &component.parent_id
                && is_part(&component.component_type)
            {
                parts.insert((owner.as_str(), written.to_lowercase()), id);
            } else {
                components.insert(written.to_uppercase(), id);
            }
        }
        let mut param_names = Declared::default();
        for param in meta.params.iter().filter(|param| !param.name.is_empty()) {
            param_names.add(&param.name, &param.id);
        }
        Self {
            sources: meta.sources.iter().map(|s| s.id.as_str()).collect(),
            components,
            instances,
            params: meta.params.iter().map(|p| p.id.as_str()).collect(),
            param_names,
            parts,
        }
    }

    pub(crate) fn source(&self, name: &str) -> Option<&'v str> {
        self.sources.find(name)
    }

    /// resetData 和 submitData 可以同时选多个数据集，all 代表已声明的集合。
    pub(crate) fn data_sets(
        &self,
        names: impl IntoIterator<Item = impl AsRef<str>>,
    ) -> Vec<&'v str> {
        let mut ids = std::collections::BTreeSet::new();
        for name in names {
            if name.as_ref() == "all" {
                ids.extend(self.sources.exact.values().copied());
            } else if let Some(id) = self.source(name.as_ref()) {
                ids.insert(id);
            }
        }
        ids.into_iter().collect()
    }

    pub(crate) fn param(&self, name: &str) -> Option<&'v str> {
        self.params.find(name)
    }

    /// 按参数的名称找。周围有数据集时，平台先把裸名称当作它的列，最后才当作参数的名称。
    pub(crate) fn param_named(&self, name: &str) -> Option<&'v str> {
        self.param_names.find(name)
    }

    /// 树上的节点已经有唯一 id，绝不能按引用规则重定向它的属性和动作。
    pub(crate) fn has_instance(&self, id: &str) -> bool {
        self.instances.contains(id)
    }

    /// 整个文字是一个组件的 id，可以带上所属组件。
    pub(crate) fn component(&self, written: &str) -> Option<&'v str> {
        // 动作属性存的是完整 id。文件中确实有带点的 id 时不再拆成部件路径。
        if let Some(id) = self.components.get(&written.to_uppercase()).copied() {
            return Some(id);
        }
        let chain: Vec<&str> = written.split('.').collect();
        let (id, rest) = self.component_of(&chain)?;
        rest.is_empty().then_some(id)
    }

    /// `owner` 里名为 `part` 的部分。
    pub(crate) fn part(&self, owner: &'v str, part: &str) -> Option<&'v str> {
        self.parts.get(&(owner, part.to_lowercase())).copied()
    }

    /// 名称指向的组件，以及组件之后剩下的各段。
    fn component_of<'c, S: AsRef<str>>(&self, chain: &'c [S]) -> Option<(&'v str, &'c [S])> {
        let (first, mut rest) = chain.split_first()?;
        let mut id = self
            .components
            .get(&first.as_ref().to_uppercase())
            .copied()?;
        while let Some((next, after)) = rest.split_first() {
            let Some(part) = self.part(id, next.as_ref()) else {
                break;
            };
            (id, rest) = (part, after);
        }
        Some((id, rest))
    }

    /// 名称指向的对象；对不上任何声明时为空，由调用处按上下文解释。
    pub(crate) fn resolve(&self, chain: &[String]) -> Option<ReferenceTarget> {
        let (first, rest) = chain.split_first()?;
        let join = |rest: &[String]| (!rest.is_empty()).then(|| rest.join("."));
        // BI 的 getVarByParent 先取保留变量、参数和组件，最后才找页面模型。
        if !matches!(first.to_ascii_lowercase().as_str(), "$event" | "$error") {
            if let Some(param) = self.param(first) {
                return Some(ReferenceTarget::Param(param.to_string()));
            }
            if let Some((id, rest)) = self.component_of(chain) {
                return Some(ReferenceTarget::Component {
                    id: id.to_string(),
                    property: join(rest),
                });
            }
            if let Some(source) = self.source(first) {
                return Some(ReferenceTarget::Model {
                    source: source.to_string(),
                    field: join(rest),
                });
            }
        }
        let root = first.strip_prefix('$')?;
        Some(match join(rest) {
            Some(rest) => ReferenceTarget::UserProperty(format!("{root}.{rest}")),
            None => ReferenceTarget::SystemVar(first.clone()),
        })
    }
}
