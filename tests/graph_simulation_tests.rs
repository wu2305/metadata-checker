//! 模拟一个项目被长期修改：每一步随机改动，然后核对图里的引用正好是此刻应有的那些。
//!
//! 期望值来自一份抽象的项目（[`Model`]），不来自扫描器：同一个引用随机用一种写法写进文件，
//! 图里必须出现、也只能出现抽象项目里的那条关系。因此它能同时发现读错写法、更新时漏改、
//! 改名后指向旧对象这几类错误。
//!
//! 默认跑几个固定种子。要跑得更久：`SIM_SEEDS=100 SIM_STEPS=300 cargo test --release
//! --test graph_simulation_tests`。失败信息给出种子和步数，`SIM_SEED=<种子>` 只重放那一个。
#![cfg(all(feature = "cli-local", feature = "grafeo-store"))]

use metadata_checker::grafeo_generation::{ActivePointer, reopen_complete_grafeo_candidate};
use metadata_checker::graph_grafeo::GrafeoQueryReader;
use metadata_checker::ownership::ProjectBinding;
use metadata_checker::scanner::indexer::ProjectIndexer;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

#[path = "support/form_simulation.rs"]
mod form_simulation;

/// SplitMix64：同一个种子在任何机器上给出同样的序列。
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut value = self.0;
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        value ^ (value >> 31)
    }

    fn below(&mut self, limit: usize) -> usize {
        usize::try_from(self.next() % limit as u64).expect("small number")
    }

    fn one_in(&mut self, chances: usize) -> bool {
        self.below(chances) == 0
    }

    fn pick<'v, T>(&mut self, items: &'v [T]) -> &'v T {
        &items[self.below(items.len())]
    }
}

/// 表的编号。改名、移动后编号不变，引用它的页面和列跟着改。
type TableId = usize;

#[derive(Clone)]
struct Column {
    db: String,
    /// 显示名称；引用可以写它，也可以写列名。
    name: String,
    dimension: Option<TableId>,
}

#[derive(Clone)]
struct Table {
    path: String,
    columns: Vec<Column>,
    deleted: bool,
}

/// 组件用到的一样东西。
#[derive(Clone)]
enum Use {
    /// 数据源的一列，后面可以再经维表取几列；存的是列名。
    Field(usize, Vec<String>),
    Param(usize),
    Component(String),
    /// 列表里的一列：`(列表, 列)`。
    Part(String, String),
}

#[derive(Clone)]
struct Component {
    id: String,
    /// 非空时是列表，值是各列的 id。
    columns: Vec<String>,
    uses: Vec<Use>,
}

#[derive(Clone)]
struct Page {
    path: String,
    sources: Vec<TableId>,
    /// `(id, 名称)`
    params: Vec<(String, String)>,
    components: Vec<Component>,
}

struct Model {
    tables: Vec<Table>,
    pages: Vec<Page>,
    /// 只增不减，保证新名称不与旧的相同。
    serial: usize,
}

const FOLDERS: [&str; 4] = ["", "sales/", "sales/2024/", "公共/"];

impl Model {
    fn new(rng: &mut Rng) -> Self {
        let mut model = Self {
            tables: Vec::new(),
            pages: Vec::new(),
            serial: 0,
        };
        for _ in 0..5 {
            model.add_table(rng);
        }
        for _ in 0..3 {
            model.add_page(rng);
        }
        model
    }

    fn fresh(&mut self, prefix: &str) -> String {
        self.serial += 1;
        format!("{prefix}{}", self.serial)
    }

    fn column(&mut self, rng: &mut Rng) -> Column {
        let db = self.fresh("COL_");
        let name = self.fresh("列 ");
        let live = self.live_tables();
        let dimension = (!live.is_empty() && rng.one_in(3)).then(|| *rng.pick(&live));
        Column {
            db,
            name,
            dimension,
        }
    }

    fn live_tables(&self) -> Vec<TableId> {
        (0..self.tables.len())
            .filter(|&id| !self.tables[id].deleted)
            .collect()
    }

    fn table_path(&mut self, rng: &mut Rng) -> String {
        let name = self.fresh("t");
        format!("data/tables/{}{name}.tbl", rng.pick(&FOLDERS))
    }

    fn add_table(&mut self, rng: &mut Rng) {
        let path = self.table_path(rng);
        let columns = (0..4).map(|_| self.column(rng)).collect();
        self.tables.push(Table {
            path,
            columns,
            deleted: false,
        });
    }

    fn add_page(&mut self, rng: &mut Rng) {
        let name = self.fresh("p");
        let live = self.live_tables();
        let sources = (0..3).map(|_| *rng.pick(&live)).collect();
        // 名称与某个组件、数据源的 id 都不同
        let params = (0..2)
            .map(|number| (format!("param{}", number + 1), self.fresh("arg")))
            .collect();
        self.pages.push(Page {
            path: format!("app/a.app/{}{name}.spg", rng.pick(&FOLDERS)),
            sources,
            params,
            components: Vec::new(),
        });
        let page = self.pages.len() - 1;
        for _ in 0..5 {
            self.add_component(rng, page);
        }
    }

    fn add_component(&mut self, rng: &mut Rng, page: usize) {
        let id = self.fresh("comp");
        // 不同列表的列可以重名
        let columns = match rng.one_in(3) {
            true => vec!["column1".to_string(), "column2".to_string()],
            false => Vec::new(),
        };
        let uses = (0..rng.below(4))
            .filter_map(|_| self.a_use(rng, page))
            .collect();
        self.pages[page]
            .components
            .push(Component { id, columns, uses });
    }

    /// 随机一样此刻存在的东西。
    fn a_use(&self, rng: &mut Rng, page: usize) -> Option<Use> {
        let page = &self.pages[page];
        match rng.below(6) {
            0..=2 => {
                let source = rng.below(page.sources.len());
                let mut table = &self.tables[page.sources[source]];
                let mut chain = Vec::new();
                loop {
                    if table.columns.is_empty() {
                        break;
                    }
                    let column = rng.pick(&table.columns);
                    chain.push(column.db.clone());
                    match column.dimension {
                        Some(next) if !rng.one_in(4) && chain.len() < 4 => {
                            table = &self.tables[next];
                        }
                        _ => break,
                    }
                }
                (!chain.is_empty()).then_some(Use::Field(source, chain))
            }
            3 => Some(Use::Param(rng.below(page.params.len()))),
            _ => {
                let others = &page.components;
                if others.is_empty() {
                    return None;
                }
                let other = rng.pick(others);
                Some(match other.columns.is_empty() {
                    true => Use::Component(other.id.clone()),
                    false => Use::Part(other.id.clone(), rng.pick(&other.columns).clone()),
                })
            }
        }
    }

    /// 随机一种改动，返回说明。
    fn change(&mut self, rng: &mut Rng) -> String {
        let table = rng.below(self.tables.len());
        let page = rng.below(self.pages.len());
        match rng.below(14) {
            0 => {
                self.add_table(rng);
                "新增一张表".to_string()
            }
            1 => {
                self.add_page(rng);
                "新增一个页面".to_string()
            }
            2 if self.pages.len() > 1 => format!("删除页面 {}", self.pages.remove(page).path),
            3 => {
                let table = &mut self.tables[table];
                table.deleted = !table.deleted;
                format!("删除或恢复表 {}", table.path)
            }
            4 => {
                let path = self.table_path(rng);
                let old = std::mem::replace(&mut self.tables[table].path, path.clone());
                format!("表 {old} 移到 {path}，引用跟着改")
            }
            5 => {
                let column = self.column(rng);
                self.tables[table].columns.push(column);
                format!("{} 新增一列", self.tables[table].path)
            }
            6 if !self.tables[table].columns.is_empty() => {
                let at = rng.below(self.tables[table].columns.len());
                let column = self.tables[table].columns.remove(at);
                format!(
                    "{} 删除列 {}，引用没有改",
                    self.tables[table].path, column.db
                )
            }
            7 if !self.tables[table].columns.is_empty() => {
                let live = self.live_tables();
                let at = rng.below(self.tables[table].columns.len());
                let dimension = (!live.is_empty() && !rng.one_in(3)).then(|| *rng.pick(&live));
                self.tables[table].columns[at].dimension = dimension;
                format!("{} 第 {at} 列换维表", self.tables[table].path)
            }
            8 => {
                let source = rng.below(3);
                self.pages[page].sources[source] = table;
                format!("{} 第 {source} 个数据源换表", self.pages[page].path)
            }
            9 => {
                self.add_component(rng, page);
                format!("{} 新增组件", self.pages[page].path)
            }
            10 if !self.pages[page].components.is_empty() => {
                let at = rng.below(self.pages[page].components.len());
                let removed = self.pages[page].components.remove(at);
                format!(
                    "{} 删除组件 {}，引用没有改",
                    self.pages[page].path, removed.id
                )
            }
            _ => {
                let found = self.a_use(rng, page);
                let components = &mut self.pages[page].components;
                if let (Some(found), false) = (found, components.is_empty()) {
                    let at = rng.below(components.len());
                    components[at].uses.push(found);
                    if components[at].uses.len() > 4 {
                        components[at].uses.remove(0);
                    }
                }
                format!("{} 改一处引用", self.pages[page].path)
            }
        }
    }

    /// 页面上每个组件应有的引用；引用的东西已经不在时没有这一条。
    fn expected(&self) -> BTreeSet<(String, String)> {
        let mut links = BTreeSet::new();
        for page in &self.pages {
            let local = |id: &str| format!("comp:{}|{id}", page.path);
            for component in &page.components {
                let mut link = |target: String| {
                    // 组件用到自己不算关系
                    if target != local(&component.id) {
                        links.insert((local(&component.id), target));
                    }
                };
                for used in &component.uses {
                    match used {
                        Use::Param(at) => {
                            link(format!("param:{}|{}", page.path, page.params[*at].1));
                        }
                        Use::Component(id) => {
                            if page.components.iter().any(|other| other.id == *id) {
                                link(local(id));
                            }
                        }
                        Use::Part(list, column) => {
                            if let Some(id) = node_id_of_part(page, list, column) {
                                link(local(&id));
                            }
                        }
                        Use::Field(source, chain) => {
                            let mut next = Some(page.sources[*source]);
                            for db in chain {
                                let Some(table) = next.map(|id| &self.tables[id]) else {
                                    break;
                                };
                                let found = table.columns.iter().find(|column| column.db == *db);
                                let (Some(column), false) = (found, table.deleted) else {
                                    break;
                                };
                                link(format!("field:{}|{db}", table.path));
                                next = column.dimension;
                            }
                        }
                    }
                }
            }
        }
        links
    }

    /// 把项目写成文件：路径到内容。引用随机选一种写法，意思不变。
    fn files(&self, seed: u64) -> BTreeMap<String, String> {
        let mut files = BTreeMap::new();
        for table in self.tables.iter().filter(|table| !table.deleted) {
            let column = |column: &Column| {
                let mut item = json!({"name": column.name, "dbfield": column.db});
                if let Some(dimension) = column.dimension {
                    item["dimensionPath"] = json!(written_path(&self.tables[dimension].path));
                }
                item
            };
            let columns: Vec<Value> = table.columns.iter().map(column).collect();
            let content = json!({"dimensions": columns, "properties": {}});
            files.insert(table.path.clone(), content.to_string());
        }
        for page in &self.pages {
            // 写法只由种子和页面决定，没有改动的页面逐字不变
            let style = page
                .path
                .bytes()
                .fold(seed, |sum, byte| sum.rotate_left(7) ^ u64::from(byte));
            let content = self.page_file(&mut Rng(style), page).to_string();
            files.insert(page.path.clone(), content);
        }
        files
    }

    fn page_file(&self, rng: &mut Rng, page: &Page) -> Value {
        let sources = page.sources.iter().enumerate();
        let sources: Vec<Value> = sources
            .map(|(at, table)| {
                let path = written_path(&self.tables[*table].path);
                json!({"id": format!("model{}", at + 1), "modelType": "dwtable", "path": path})
            })
            .collect();
        let params: Vec<Value> = page
            .params
            .iter()
            .map(|(id, name)| json!({"id": id, "name": name}))
            .collect();
        let components: Vec<Value> = page
            .components
            .iter()
            .map(|component| self.component_file(rng, page, component))
            .collect();
        json!({
            "params": params,
            "sources": sources,
            "canvas": {"id": "canvas", "type": "canvas", "components": components}
        })
    }

    fn component_file(&self, rng: &mut Rng, page: &Page, component: &Component) -> Value {
        let mut item = Map::new();
        item.insert("id".to_string(), json!(component.id));
        let kind = if component.columns.is_empty() {
            "text"
        } else {
            "list"
        };
        item.insert("type".to_string(), json!(kind));
        if !component.columns.is_empty() {
            let columns: Vec<Value> = component
                .columns
                .iter()
                .map(|id| json!({"id": id, "type": "list.column"}))
                .collect();
            item.insert("columns".to_string(), json!(columns));
        }
        let mut names = component.uses.iter();
        // 四个用处各占一处：两个条件、一条样式规则、一段文字
        for place in ["visible", "disable", "style", "text"] {
            let Some(used) = names.next() else { break };
            let name = self.written(rng, page, used);
            match place {
                "visible" | "disable" => {
                    item.insert(place.to_string(), json!("condition"));
                    item.insert(format!("{place}Condition"), json!(sentence(rng, &name)));
                }
                "style" => {
                    let rule = json!({"value": sentence(rng, &name)});
                    let style = json!([{"id": "style1", "type": "exp", "rule": rule}]);
                    item.insert("conditionStyles".to_string(), style);
                }
                _ => {
                    // 列表自己的 `value` 不起作用，提示文字都起作用
                    let text = format!("共 ${{{}}} 个", sentence(rng, &name));
                    item.insert("tip".to_string(), json!(text));
                }
            }
        }
        Value::Object(item)
    }

    /// 一个名称的随机一种写法。平台不区分大小写，任何一段都可以加方括号。
    fn written(&self, rng: &mut Rng, page: &Page, used: &Use) -> String {
        let mut segments: Vec<String> = match used {
            Use::Param(at) => {
                let (id, name) = &page.params[*at];
                vec![if rng.one_in(2) { id } else { name }.clone()]
            }
            Use::Component(id) => vec![id.clone()],
            Use::Part(list, column) => vec![list.clone(), column.clone()],
            Use::Field(source, chain) => {
                let mut segments = vec![format!("model{}", source + 1)];
                let mut next = Some(page.sources[*source]);
                for db in chain {
                    let table = next.map(|id| &self.tables[id]);
                    let column = table.and_then(|table| table.columns.iter().find(|c| c.db == *db));
                    segments.push(match column {
                        Some(column) if rng.one_in(3) => column.name.clone(),
                        _ => db.clone(),
                    });
                    next = column.and_then(|column| column.dimension);
                }
                segments
            }
        };
        if matches!(used, Use::Component(_) | Use::Part(..)) && !rng.one_in(3) {
            segments.push("value".to_string());
        }
        let written: Vec<String> = segments
            .into_iter()
            .map(|segment| {
                let segment = match rng.below(4) {
                    0 => segment.to_uppercase(),
                    1 => segment.to_lowercase(),
                    _ => segment,
                };
                match segment.contains(' ') || rng.one_in(4) {
                    true => format!("[{segment}]"),
                    false => segment,
                }
            })
            .collect();
        written.join(".")
    }
}

/// 名称放进一句随机的表达式；字符串和注释里的名称不是引用。
fn sentence(rng: &mut Rng, name: &str) -> String {
    match rng.below(5) {
        0 => name.to_string(),
        1 => format!("IFNULL({name}, 'model1.COL_1')"),
        2 => format!("{name}='1' and\n {name} != \"param1\""),
        3 => format!("/* comp1 */ {name} is not null"),
        _ => format!("CASE WHEN {name}>1 THEN 1 ELSE NULL END"),
    }
}

fn written_path(path: &str) -> String {
    path.replacen("data/tables", "$DATA:", 1)
}

/// 列的节点 id：页面里重复的 id 按出现次序编号，写作 `column1@2`。
fn node_id_of_part(page: &Page, list: &str, column: &str) -> Option<String> {
    let mut seen = 0;
    for component in &page.components {
        if component.columns.iter().any(|id| id == column) {
            seen += 1;
            if component.id == list {
                return Some(match seen {
                    1 => column.to_string(),
                    _ => format!("{column}@{seen}"),
                });
            }
        }
    }
    None
}

struct Workspace {
    root: PathBuf,
    binding: ProjectBinding,
    written: BTreeMap<String, String>,
}

impl Workspace {
    fn new(seed: u64) -> Self {
        Self::for_case("simulate", seed)
    }

    fn for_case(case: &str, seed: u64) -> Self {
        let root = std::env::temp_dir().join(format!("mc-{case}-{seed}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("db")).expect("db folder");
        Self {
            root,
            binding: ProjectBinding::new("simulate/project").expect("binding"),
            written: BTreeMap::new(),
        }
    }

    fn sources(&self) -> PathBuf {
        self.root.join("project")
    }

    /// 只写内容有变的文件，和人编辑项目时一样。
    fn write(&mut self, files: BTreeMap<String, String>) {
        for path in self
            .written
            .keys()
            .filter(|path| !files.contains_key(*path))
        {
            std::fs::remove_file(self.sources().join(path)).expect("remove file");
        }
        for (path, content) in &files {
            if self.written.get(path) != Some(content) {
                let path = self.sources().join(path);
                std::fs::create_dir_all(path.parent().expect("parent")).expect("folder");
                std::fs::write(path, content).expect("write file");
            }
        }
        self.written = files;
    }

    fn scan(&self, db: &Path) {
        ProjectIndexer::scan_with_diagnostics_for_project(&self.sources(), db, &self.binding)
            .expect("scan project");
    }

    fn rows(reader: &GrafeoQueryReader, query: &str) -> Vec<Vec<Value>> {
        let table = reader.query_gql_read_only(query, 1_000_000).expect("query");
        assert!(!table.truncated, "不能只比较被截断的前几行");
        table.rows
    }

    /// 组件连到组件、参数和表的列的边，表的列只看表文件那一份。
    fn links(&self, db: &Path) -> BTreeSet<(String, String)> {
        let reader = GrafeoQueryReader::open_active(db, Some(&self.binding)).expect("open graph");
        let rows = Self::rows(
            &reader,
            "MATCH (a:Node)-[r]->(b:Node) WHERE a.id STARTS WITH 'comp:' \
             AND type(r) IN ['DependsOn', 'Reads'] RETURN a.id, b.id, type(r)",
        );
        let text = |value: &Value| value.as_str().expect("text").to_string();
        rows.iter()
            .filter_map(|row| {
                let target = text(&row[1]);
                let relation = if target.starts_with("field:data/") {
                    "Reads"
                } else if target.starts_with("comp:") || target.starts_with("param:") {
                    "DependsOn"
                } else {
                    return None;
                };
                assert_eq!(row[2], relation, "{row:?}");
                Some((text(&row[0]), target))
            })
            .collect()
    }

    /// 每条记录出现的次数也要相同。用集合会掩盖重复写入，单看端点会漏掉
    /// 关系种类、来源路径和诊断丢失。三次查询共用同一代的只读句柄。
    fn content(&self, db: &Path) -> BTreeMap<String, usize> {
        let reader = GrafeoQueryReader::open_active(db, Some(&self.binding)).expect("open graph");
        let queries = [
            "MATCH (n:Node) RETURN n.id, n.node_type, n.path, n.name, n.meta, n.origin_file",
            "MATCH (a:Node)-[r]->(b:Node) RETURN a.id, type(r), b.id, r.field_path, r.meta, \
             r.origin_file",
            "MATCH (s:IndexState) WHERE s.key STARTS WITH 'scanner_entry:' RETURN s.key, s.value",
        ];
        let mut counts = BTreeMap::new();
        for query in queries {
            for row in Self::rows(&reader, query) {
                *counts
                    .entry(serde_json::to_string(&row).expect("序列化行"))
                    .or_default() += 1;
            }
        }
        counts
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        // 临时目录，清理失败不影响结果
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn simulate(seed: u64, steps: usize) {
    let mut rng = Rng(seed);
    let mut model = Model::new(&mut rng);
    let mut workspace = Workspace::new(seed);
    let db = workspace.root.join("db").join("graph.grafeo");
    let mut last = "新建项目".to_string();
    // 损坏用单独的随机序列，加减损坏的种类不会改变已有种子的编辑过程。
    let mut accidents = Rng(seed ^ 0xacc1_de47);
    for step in 0..=steps {
        workspace.write(model.files(seed));
        let damaged = step > 0 && accidents.one_in(8);
        if damaged {
            let what = damage(&mut accidents, &db);
            last = format!("{last}；然后{what}");
        }
        workspace.scan(&db);
        let (expected, found) = (model.expected(), workspace.links(&db));
        assert!(
            step > 0 || !expected.is_empty(),
            "种子 {seed} 没有任何引用可核对"
        );
        let missing: Vec<_> = expected.difference(&found).take(5).collect();
        let extra: Vec<_> = found.difference(&expected).take(5).collect();
        assert!(
            missing.is_empty() && extra.is_empty(),
            "种子 {seed} 第 {step} 步（{last}）\n缺少：{missing:#?}\n多出：{extra:#?}"
        );
        if damaged || step % 10 == 0 {
            let fresh = workspace
                .root
                .join("db")
                .join(format!("fresh-{step}.grafeo"));
            workspace.scan(&fresh);
            let (updated, rebuilt) = (workspace.content(&db), workspace.content(&fresh));
            let differences = |left: &BTreeMap<String, usize>, right: &BTreeMap<String, usize>| {
                left.iter()
                    .filter(|(row, n)| **n > right.get(*row).copied().unwrap_or_default())
                    .take(5)
                    .map(|(row, n)| (row.clone(), *n))
                    .collect::<Vec<_>>()
            };
            let extra = differences(&updated, &rebuilt);
            let missing = differences(&rebuilt, &updated);
            assert!(
                missing.is_empty() && extra.is_empty(),
                "种子 {seed} 第 {step} 步（{last}）更新与重建不同\n更新后缺少：{missing:#?}\n更新后多出：{extra:#?}"
            );
        }
        last = model.change(&mut rng);
    }
}

/// 停机或磁盘出错以后，图库旁边的文件可能变成的样子。
fn damage(rng: &mut Rng, db: &Path) -> &'static str {
    let graph = reopen_complete_grafeo_candidate(&ActivePointer::for_database(db))
        .expect("active generation");
    let pointer = PathBuf::from(format!("{}.active", db.display()));
    let manifest = graph.with_extension("manifest.json");
    match rng.below(8) {
        0 => {
            let mut bytes = std::fs::read(&graph).expect("graph");
            let at = rng.below(bytes.len());
            bytes[at] ^= 1 << rng.below(8);
            std::fs::write(&graph, bytes).expect("flip");
            "图库文件错了一位"
        }
        1 => {
            let bytes = std::fs::read(&graph).expect("graph");
            std::fs::write(&graph, &bytes[..rng.below(bytes.len())]).expect("cut");
            "图库文件被截断"
        }
        2 => {
            std::fs::remove_file(&graph).expect("remove graph");
            "图库文件不见了"
        }
        3 => {
            std::fs::write(&pointer, "").expect("empty pointer");
            ".active 变成空文件"
        }
        4 => {
            std::fs::write(&pointer, "{\"schema_version\":1}").expect("partial pointer");
            ".active 不完整"
        }
        5 => {
            std::fs::remove_file(&pointer).expect("remove pointer");
            ".active 不见了"
        }
        6 => {
            std::fs::remove_file(&manifest).expect("remove manifest");
            "清单不见了"
        }
        _ => {
            std::fs::write(&manifest, "x").expect("bad manifest");
            "清单读不懂"
        }
    }
}

fn number(name: &str) -> Option<u64> {
    let text = std::env::var(name).ok()?;
    Some(
        text.parse()
            .unwrap_or_else(|_| panic!("{name} 要写数字：{text}")),
    )
}

/// 目的：长期反复修改以后，页面上的每条引用仍然正好连到此刻的对象，不多不少。
#[test]
fn references_stay_exact_through_random_edits() {
    let steps = usize::try_from(number("SIM_STEPS").unwrap_or(40)).expect("steps");
    match number("SIM_SEED") {
        Some(seed) => simulate(seed, steps),
        None => {
            let seeds = number("SIM_SEEDS").unwrap_or(6);
            std::thread::scope(|scope| {
                for lane in 0..4 {
                    scope.spawn(move || {
                        (1..=seeds)
                            .filter(|seed| seed % 4 == lane)
                            .for_each(|seed| simulate(seed, steps));
                    });
                }
            });
        }
    }
}
