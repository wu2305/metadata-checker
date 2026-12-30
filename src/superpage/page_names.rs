//! 页面表达式里的名称指向本页声明的哪个数据源、组件或参数。
//!
//! 表达式通常忽略大小写，动作直接取得数据集时按原文匹配。列表列、弹出面板的页等「组件的一部分」（如列表列
//! `list.column`）在平台里的完整 id 是 `<所属组件>.<id>`，表达式写 `list1.column1.value`；
//! 不同列表可以各有一个 `column1`，只有连同所属组件才认得出是哪一个。

use super::{SpgComponent, SuperPageMetadata, references::ReferenceTarget};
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

/// addToComponentsMap 先递归普通子组件，再递归部件。同一层两类混排时，
/// 直接按 JSON 顺序登记会让相同的完整名称指向错误实例。
fn register<'a>(
    components: &'a [SpgComponent],
    unique: bool,
    mut visit: impl FnMut(&'a SpgComponent),
) {
    // 未编号的旧页面可能出现父子同名，不能按这个 id 反查后代。
    if !unique || !components.iter().any(|c| is_part(&c.component_type)) {
        components.iter().for_each(visit);
        return;
    }
    let mut stack = Vec::new();
    let mut children = HashMap::<&str, Vec<&SpgComponent>>::new();
    for component in components.iter().rev() {
        if let Some(owner) = component.parent_id.as_deref() {
            children.entry(owner).or_default().push(component);
        } else {
            stack.push(component);
        }
    }
    while let Some(component) = stack.pop() {
        visit(component);
        if let Some(kids) = children.remove(component.id.as_str()) {
            for part in [true, false] {
                stack.extend(
                    kids.iter()
                        .copied()
                        .filter(|c| is_part(&c.component_type) == part),
                );
            }
        }
    }
}

pub(crate) struct PageNames<'v> {
    originals: &'v HashMap<String, String>,
    sources: Declared<'v>,
    original_sources: &'v HashMap<String, String>,
    /// 直接调用 getDataset 的动作可以写模型显示名；不加入表达式或 submitField 的名称表。
    dataset_names: HashMap<&'v str, &'v str>,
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
        let instances: HashSet<_> = meta.components.iter().map(|c| c.id.as_str()).collect();
        let originals = &meta.original_component_ids;
        let raw = |id: &'v str| originals.get(id).map_or(id, String::as_str);
        // 加载已保存页面不传设计器的 checkId。相同的完整 id 后登记覆盖前者。
        // 所属组件同名时，先前登记的其他列仍在表中；表达式逐层取部件则看实际所属实例。
        let mut qualified = HashMap::<&str, String>::new();
        register(
            &meta.components,
            instances.len() == meta.components.len(),
            |component| {
                let id = component.id.as_str();
                let written = raw(id);
                let full = if let Some(owner) = component.parent_id.as_deref()
                    && is_part(&component.component_type)
                {
                    parts.insert((owner, written.to_lowercase()), id);
                    let parent = qualified
                        .get(owner)
                        .map_or_else(|| raw(owner), String::as_str);
                    let path = format!("{parent}.{written}");
                    let upper = path.to_uppercase();
                    qualified.insert(id, path);
                    upper
                } else {
                    written.to_uppercase()
                };
                components.insert(full, id);
            },
        );
        let mut param_names = Declared::default();
        for param in meta.params.iter().filter(|param| !param.name.is_empty()) {
            param_names.add(&param.name, &param.id);
        }
        let mut dataset_names = HashMap::new();
        if let Some(sources) = meta.raw.get("sources").and_then(|v| v.as_array()) {
            for source in sources {
                if let (Some(id), Some(name)) = (
                    source.get("id").and_then(|v| v.as_str()),
                    source.get("name").and_then(|v| v.as_str()),
                ) && !name.is_empty()
                {
                    // getModels().find 取先声明的那个。
                    dataset_names.entry(name).or_insert(id);
                }
            }
        }
        Self {
            originals,
            dataset_names,
            sources: meta
                .sources
                .iter()
                .filter(|s| !meta.original_source_ids.contains_key(&s.id))
                .map(|s| s.id.as_str())
                .collect(),
            original_sources: &meta.original_source_ids,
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

    /// 组件的 getCurrentDataSet 和 getFieldById 都调用 getModel，按声明 id 精确匹配。
    pub(crate) fn model(&self, id: &str) -> Option<&'v str> {
        self.sources.exact.get(id).copied()
    }

    /// 运行时 getDataset 先查已加载的 id，再按显示名找首个模型，最后按 id 创建。
    /// 名称撞 id 时静态图保留声明的 id，由引用收集同时报告另一种可能。
    pub(crate) fn dataset(&self, name: &str) -> Option<&'v str> {
        self.model(name).or_else(|| {
            let declared = *self.dataset_names.get(name)?;
            // 同 id 的多个模型共用一个缓存槽。按声明 id 预加载后，槽中是第一个。
            Some(
                self.original_sources
                    .get(declared)
                    .map_or(declared, String::as_str),
            )
        })
    }

    pub(crate) fn cold_dataset_alternative(&self, name: &str) -> Option<&'v str> {
        let id = self.dataset(name)?;
        self.dataset_names
            .get(name)
            .copied()
            .filter(|other| *other != id)
    }

    /// 重置动作仅在首项是 all 时取全部已加载数据集。加载状态未知时保留静态范围。
    pub(crate) fn data_sets(
        &self,
        names: impl IntoIterator<Item = impl AsRef<str>>,
    ) -> Vec<&'v str> {
        let mut ids = std::collections::BTreeSet::new();
        for (i, name) in names.into_iter().enumerate() {
            if i == 0 && name.as_ref() == "all" {
                ids.extend(self.sources.exact.values().copied());
                break;
            } else if let Some(id) = self.dataset(name.as_ref()) {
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
        self.components.get(&written.to_uppercase()).copied()
    }

    /// 提交和校验会把最近对话框的原始 id 再交给 builder.getComponent。
    pub(crate) fn registered_dialog(&self, id: &str) -> Option<&'v str> {
        self.component(self.originals.get(id).map_or(id, String::as_str))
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
