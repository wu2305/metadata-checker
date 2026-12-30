use anyhow::{Context, Result, anyhow};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::Hasher;
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use twox_hash::XxHash64;

use super::spg::PageIdentityMode;
use super::tbl::process_table_value;
use super::{
    PageCatalog, process_script_file, process_script_links, process_spg_file_in_catalog,
    process_tbl_file_from_string, process_ui_document,
};
use crate::graph::{EdgeType, FileState, GraphDB, NodeType};
use crate::graph_identity::NodeIdKind;
use crate::graph_invariants::StrictFileGraph;
use crate::graph_store::{
    GraphReadStore, GraphStoreError, GraphStoreResult, GraphWriteStore, IndexCommit, IndexReport,
    IndexStateStore,
};
use crate::graph_write_guard::DryRunSink;
use crate::ownership::{
    ContributionKind, EdgeContribution, EntityContribution, FileContributionLedger, ProjectBinding,
};
use crate::parsed_content::ParsedContent;
use crate::scripts::{ScriptFile, ScriptKind, ScriptProject};
use crate::source_id::{ProjectRef, SourceId};
use crate::storage_provider::{DocumentProvider, LocalStorageProvider};
use crate::ui_sources::{ModelTarget, TableIdentity, UiDocument, UiKind, UiProject};
use serde_json::Value;

/// 发现的文件数量（阶段内部使用，不暴露字段级细节）

/// 脏文件（需要重新解析）
pub type DirtyFile = (String, PathBuf, Option<Vec<u8>>);
/// 已删除文件记录
pub type DeletedFile = (String, Vec<String>);

/// 索引计划
#[derive(Debug)]
pub struct IndexPlan {
    pub discovered_count: usize,
    pub dirty: Vec<DirtyFile>,
    pub deleted: Vec<DeletedFile>,
}

/// 已解析待写图更新项
/// 扫描语义版本：同一份源文件内容会被扫成不同的图/诊断时必须递增。
///
/// 增量扫描只比较文件指纹，内容没变就跳过解析；若规则变了而指纹不变，升级后的旧图
/// 会一直保留旧规则的结果。把版本折进指纹，升级后每个文件第一次扫描都判为脏、
/// 按新规则重建一次。
/// - 2：跨页引用按前缀解析且不造幽灵 Page；空 `dbTableName` 不再中止（`landed: false`）。
/// - 3：路径解析正确但目标文件不存在的页面引用也不建边、不造 Page 节点，改记
///   `SCANNER_UNRESOLVED_REFERENCE`；升级后的第一次扫描顺带清掉旧版本留下的无文件 Page。
/// - 4：link 传参使用目标页的完整路径作为参数作用域；清理旧的页面名参数占位。
/// - 5：只被自身过滤引用的 dwtable 来源也有模型节点，过滤条件不再丢归属边。
/// - 6：表与内嵌数据流的度量（`measures`）也是字段；看板、报表、门户入图。
/// - 7：`.spg` 页面的引用按写法识别，不再局限于固定的属性表；页面参数按名称建节点；
///   裸字段名、组件名不再被当成模型。
/// - 8：绑定项目的扫描读取脚本文件，动作、数据流、脚本导入连到它们调用的脚本。
/// - 9：`custom.ts` 在 `CustomJS` 之外直接导出的 `CustomActions` 也绑定页面函数。
/// - 10：停用的动作不再有读写、跳转等边；同一页面里重复的组件 id 各有节点（`id@2`）；
///   动作记录顺序与名称；数据库列名连到列定义；提交动作只写提交范围里的输入。
/// - 11：表按文件路径、列按数据库列名标识，每列一个节点；数据库里的表是单独的节点；
///   指不到表文件的路径和表里没有的列改记诊断。只影响绑定项目的图。
/// - 12：数据流的每个步骤、过滤、关联、公式都有节点，输出列连到来源列或公式，列连到维表；
///   表自己的公式、过滤、默认值与装载设置入图。只影响绑定项目的图。
/// - 13：条件与组件、动作用同一份引用解释，显示文字不再被当成组件；下拉选项的过滤连到选项表；
///   指向不存在组件的动作改记诊断；列属于哪张表只由表文件说明一次。只影响绑定项目的图。
/// - 14：开关没有打开的条件、校验和设置不入图；禁用条件与显示条件分开；关闭弹窗指向弹窗；
///   更新与删除的数据范围、“或”过滤、控件标题、弹窗名称、提示文字、由接口等写入的参数入图；
///   绝对路径按项目标识解析；读不懂的文件跳过并记诊断。只影响绑定项目的图。
/// - 15：重算恢复或删除的坏文件的引用者，统一路径、列身份与输入别名，补全过滤依赖并清理接口地址。
/// - 16：看板和报表的跳转边带上文件里写的原始引用（`reference`）。
/// - 17：绝对路径的根别名参与指纹，修正并集的列映射、公式来源、接口提示开关与脚本入口。
/// - 18：上传、富文本附件、签名组件写入的列和按主键更新、删除的主键列入图；看板里重名的自定义
///   字段各有节点；带 BOM 或残缺表情符号的文件照常读；名称不能用、读不到的文件逐个报告。
/// - 19：按平台自己的页面编译结果补齐：自动过滤数据源的输入组件、经字段取到的维表列、
///   列表的列（`list1.column1.value`）、图片字段、条件样式的规则、看板跳转传的组件值；
///   画布、面板、列表、弹窗上残留的 `exp`/`value` 不再入图；组件名、参数名不分大小写。
/// - 20：页面表达式按参数、组件、模型的顺序解析，局部提交和根引用使用同一名称表；
///   补齐自动过滤、按主键重置多表、暂存复制和更新插入分支的字段读写。
/// - 21：统一控制、重置动作的组件实例，按选中根和提交条件收集草稿，清除失效范围。
/// - 22：失效来源撤回已消失的外部引用；按完整 id、实际行组件、数据集和可见性
///   区分局部提交、表单校验和行操作。
const SCANNER_SEMANTICS_VERSION: u32 = 22;

/// 纳入扫描的文件扩展名（区分大小写）。
const SCANNED_EXTENSIONS: [&str; 6] = ["spg", "tbl", "dash", "rpt", "tpg", "mpg"];

/// 扫描根的末段也能匹配绝对引用。只取解析器使用的名字，父目录不影响解析。
fn project_folder(project_dir: &Path) -> Result<Option<String>> {
    let root = project_dir
        .canonicalize()
        .with_context(|| format!("Failed to resolve {}", project_dir.display()))?;
    Ok(root
        .file_name()
        .map(|name| name.to_string_lossy().into_owned()))
}

/// 同一份内容随根目录别名变化可能产生不同的边。分隔符不会出现在目录名里。
fn content_fingerprint(content_bytes: &[u8], folder: Option<&str>) -> String {
    let mut hasher = XxHash64::default();
    hasher.write(folder.unwrap_or_default().as_bytes());
    hasher.write(&[0]);
    hasher.write(content_bytes);
    format!("s{SCANNER_SEMANTICS_VERSION}-{:x}", hasher.finish())
}

#[derive(Debug)]
pub struct ParsedGraphUpdate {
    /// 逻辑路径（相对项目路径）
    pub logical_path: String,
    /// 物理路径
    pub physical_path: PathBuf,
    /// 文件哈希
    pub file_hash: String,
    /// 文件修改时间（Unix seconds）
    pub mtime: u64,
    /// 文件大小
    pub size: u64,
    /// 上次解析产生的节点 ID，更新前需要先移除
    pub previous_node_ids: Vec<String>,
    /// 解析后的文件内容
    pub content: ParsedGraphContent,
}

/// 已解析文件内容
#[derive(Debug)]
pub enum ParsedGraphContent {
    Spg(Value),
    Tbl(String),
    /// 看板、报表或门户。名称在解析时就要对照被引用的表与页面，所以保存的是解析结果。
    Ui(Box<UiDocument>),
    /// 后端或前端脚本；只在绑定项目的扫描里出现。
    Script(Box<ScriptFile>),
}

/// 将单文件解析结果转换为可撤销的来源账本。
///
/// M59-2 根因修复：身份**在建节点之前**就已确定（见
/// [`crate::scanner::spg::PageIdentityMode`]）。旧实现先用旧全局 ID 建一张临时
/// 图、再按名字事后改写 ID——局部 source 与同名物理表在临时图里已经塌成同一个
/// 节点（`path`/`meta` 后写覆盖前写），此后无论怎么转换都只能靠猜。现在的临时
/// 图里两类实体天然是两个节点，账本只做归属分类，不再做身份猜测。
fn ledger_from_graph(
    logical_path: &str,
    temporary: StrictFileGraph<'_>,
    project: &UiProject<'_>,
) -> Result<FileContributionLedger> {
    let (nodes, edges) = temporary.into_graph().into_ordered_facts();
    let mut ledger = FileContributionLedger::new(logical_path, "");
    ledger.entities.reserve(nodes.len());
    ledger.edges.reserve(edges.len());

    let is_spg = logical_path.ends_with(".spg");
    let is_tbl = logical_path.ends_with(".tbl");

    // 1. 本页面的身份前缀：`model:<page>|` / `field:<page>|`。
    //    页面局部实体与物理实体在扫描侧已分好类，这里只按 id 判定归属，
    //    不再按名字反推（名字会撞：局部 source 名可以等于另一个 source 的物理表名）。
    let page_key = if is_spg {
        Some(crate::graph_identity::normalize_project_path(
            &logical_path.replace('\\', "/"),
        )?)
    } else {
        None
    };
    let is_page_local = |id: &str| -> bool {
        match page_key.as_deref() {
            Some(page) => match id.split_once('|') {
                Some((head, _)) => match head.split_once(':') {
                    Some((_, page_segment)) => page_segment == page,
                    None => false,
                },
                None => false,
            },
            None => false,
        }
    };

    // 2. 表文件定义的模型与列。这里必须与扫描的身份规则一致，否则主模型会被误判为
    //    Reference 并触发占位降级。
    let table = is_tbl
        .then(|| ModelTarget::table(logical_path, project.identity()))
        .transpose()?;
    // 表的加工步骤、条件和参数
    let logic_prefixes: Vec<String> = table
        .iter()
        .filter(|table| table.identity == TableIdentity::File)
        .flat_map(|table| {
            [NodeIdKind::Step, NodeIdKind::Cond, NodeIdKind::Param]
                .map(|kind| table.owned_node_id(kind, ""))
        })
        .collect();
    let table = table.map(|table| (table.node_id(), table.field_node_id("")));

    // 3. 判定 Definition vs Reference
    // 页面/组件/条件/动作只有 path 等于本文件时才是本源定义；embedsuperpage/link
    // 为目标页创建的 stub（path 是目标页）必须是 Reference，否则 embedder 会在
    // 重建时覆盖目标页自身的 origin_file 溯源（冷脸验收 P1）。
    // 模型/字段按 id 判定：带本页页面段的是本页定义的局部实体；全局 id 是物理
    // 实体或被嵌目标，属 Reference。
    for mut node in nodes {
        let is_definition = if is_spg {
            match node.node_type {
                NodeType::Page
                | NodeType::Ui
                | NodeType::Component
                | NodeType::Condition
                | NodeType::Action => node.path == logical_path,
                NodeType::Model | NodeType::Field | NodeType::Step => is_page_local(&node.id),
                // 页面从不定义脚本：脚本节点只由脚本文件自己的处理产出
                NodeType::Script => false,
            }
        } else if let Some((model_id, field_prefix)) = &table {
            node.id == *model_id
                || node.id.starts_with(field_prefix)
                || logic_prefixes
                    .iter()
                    .any(|prefix| node.id.starts_with(prefix))
        } else {
            node.path == logical_path
        };

        node.origin_file = Some(logical_path.to_string());
        ledger.entities.push(EntityContribution {
            origin_file: logical_path.to_string(),
            node,
            kind: if is_definition {
                ContributionKind::Definition
            } else {
                ContributionKind::Reference
            },
        });
    }

    for mut edge in edges {
        // 端点 ID 在扫描侧已按归属构造完成，不再按名字改写。
        edge.origin_file = Some(logical_path.to_string());
        ledger.edges.push(EdgeContribution {
            origin_file: logical_path.to_string(),
            edge,
        });
    }
    Ok(ledger)
}

/// ownership 扫描的账本增量应用：更新账本 → 全量重建图 → 回写账本。
///
/// M59 S2 P2-2：入参从 `&mut GraphDB` 收成扫描后端的 trait 对象，redb 与
/// grafeo 走同一份代码。之前这是 `GraphDB` 具体 API，`.grafeo` 上的 ownership
/// 扫描只能在入口 bail 掉（`GRAPH_BACKEND_UNSUPPORTED`）。
///
/// 扫描器独占候选图，在同一后端上移出旧账本，合并且核验后整份放回。
/// 出错直接丢弃候选，不能把缺少账本的中间状态交给持久化调用方。
///
/// 账本重建**永远是全量**语义：`rebuild_graph_from_ledgers` 由全部账本重新派生
/// 整张图，不在其中的内容一律删掉（Grafeo 只写差异，结果相同）。因此图里不会有账本之外的
/// 事实——`scan_store_body` 的 ownership 分支据此跳过 legacy 幽灵占位清理
/// 与孤儿参数清理（见那里的注释）。
///
/// 无事务边界（grafeo）：写图是逐条提交的，没有包进引擎事务，
/// 写图途中崩溃会留下半新的图而账本未动；候选文件不会生效，正在使用的图库不受影响。
///
fn apply_ownership_changes(
    store: &mut dyn IndexScanStore,
    mut ledgers: BTreeMap<String, FileContributionLedger>,
    contributions: Vec<FileContributionLedger>,
    updates: &[ParsedGraphUpdate],
    unreadable: &[&str],
    deleted: &[DeletedFile],
    states: &mut HashMap<String, FileState>,
) -> Result<(
    HashMap<String, Vec<String>>,
    Vec<crate::ownership::OwnershipConflict>,
)> {
    for (update, ledger) in updates.iter().zip(contributions) {
        ledgers.insert(update.logical_path.clone(), ledger);
    }
    for (logical_path, _) in deleted {
        ledgers.remove(logical_path);
    }
    // 主文件写坏时仍保留它上次成功的定义。若此时又删掉了目标页或列，
    // 旧账本不能替目标文件延长寿命。仅撤回来自坏文件的失效引用和相连的边；
    // 不改上次成功的指纹，文件恢复后重新解析才有依据恢复这些引用。
    let missing = crate::graph_invariants::obsolete_references(&ledgers, unreadable);
    if !missing.is_empty() {
        for file in unreadable {
            let Some(ledger) = ledgers.get_mut(*file) else {
                continue;
            };
            ledger
                .entities
                .retain(|entity| !missing.contains(&entity.node.id));
            ledger.edges.retain(|fact| {
                !missing.contains(&fact.edge.from) && !missing.contains(&fact.edge.to)
            });
            if let Some(state) = states.get_mut(*file) {
                state.node_ids.retain(|id| !missing.contains(id));
            }
        }
    }
    crate::graph_invariants::check_ledgers(&ledgers, unreadable)?;
    let conflicts = crate::ownership::rebuild_graph_from_ledgers(store, &ledgers)?;
    let node_ids = updates
        .iter()
        .map(|update| {
            let node_ids = ledgers
                .get(&update.logical_path)
                .map(|ledger| {
                    ledger
                        .entities
                        .iter()
                        .map(|contribution| contribution.node.id.clone())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            (update.logical_path.clone(), node_ids)
        })
        .collect();
    // 只有图重建与核验都完成，才允许把整份新账本交给后端。
    store.replace_ownership_ledgers(ledgers)?;
    Ok((node_ids, conflicts))
}

/// 把账本重建发现的来源冲突转为报告诊断（spec：必须报告，不得静默择一）。
pub fn ownership_conflict_diagnostics(
    conflicts: &[crate::ownership::OwnershipConflict],
) -> Vec<crate::output::Diagnostic> {
    conflicts
        .iter()
        .map(|conflict| {
            crate::diagnostics::envelope_diagnostic(
                crate::diagnostics::CODE_GRAPH_OWNERSHIP_CONFLICT,
                conflict.definition_origins.len(),
                crate::output::Location {
                    source_file: conflict.definition_origins.first().cloned(),
                    node_id: Some(conflict.node_id.clone()),
                    json_path: None,
                },
                format!(
                    "node '{}' has conflicting definitions from {}",
                    conflict.node_id,
                    conflict.definition_origins.join(", ")
                ),
            )
        })
        .collect()
}

/// 图已重建，答案是完整的；要让人知道的是磁盘出过问题，以及此刻读不懂的源文件
/// 不再有上一次的内容可用。
#[cfg(feature = "grafeo-store")]
fn rebuilt_after_damage(damage: &str) -> crate::output::Diagnostic {
    crate::diagnostics::envelope_diagnostic(
        crate::diagnostics::CODE_GRAPH_REBUILT_AFTER_DAMAGE,
        1,
        crate::output::Location::default(),
        format!(
            "The stored graph was damaged and has been rebuilt from the source files: {damage}"
        ),
    )
}

/// M59-B3：本轮解析失败、**未进候选图**的源文件.
///
/// 旧行为是 `tbl.rs` 把非法 JSON 静默转成 `Ok(空集)`：配合「先删旧节点再重建」，
/// 一个写坏的 `.tbl` 会让旧模型图被删、新图为空，而 file hash 照常记录——
/// 下次内容不变直接跳过，「读不出来」就此变成「模型不存在」。
///
/// 现在解析失败的文件**整个跳过**：
/// - 不进 `updates` ⇒ `previous_node_ids` 不进 `merged_removed` ⇒ 旧图原样保留；
/// - 不写 `new_states` ⇒ 旧 `file_hash` 保留 ⇒ 文件下一轮仍是脏的，会重试；
/// - 写一条 `SCANNER_FILE_PARSE_FAILED` 诊断 entry ⇒ 图里这部分是**陈旧**而非缺失，
///   查询方能区分这两件事。
#[derive(Debug, Clone)]
pub struct ParseFailure {
    /// 逻辑路径（相对项目路径）
    pub logical_path: String,
    /// 失败原因（UTF-8 / serde 报错原文）
    pub reason: String,
}

/// 逐次扫描诊断的合并结果，见 [`ProjectIndexer::merge_scanner_occurrence_entries`]。
#[derive(Debug, Default, Clone)]
pub struct ScannerOccurrenceReport {
    /// 全库逐次记录（路径字典序、文件内出现顺序）
    pub occurrences: Vec<crate::scanner::ScanOccurrence>,
    /// 只有计数、没有逐次记录的文件（旧版本写入；重新解析后补齐）
    pub legacy_files: Vec<String>,
}

/// 单文件扫描诊断计数的持久化镜像（M58.3 PR1 refix，F2）。
///
/// `ScanDiagnostics` 定义在 `scanner::spg`（只读模块边界，不加 serde derive），
/// 序列化格式由 indexer 侧拥有；graph_redb 只存取原始 bytes，不参与序列化/合并。
#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
struct FileScanDiagnostics {
    unrecognized_container_key: usize,
    duplicate_component_id: usize,
    /// M59-B3：本文件解析失败、未进候选图。旧库里的 entry 没有这个字段，
    /// `#[serde(default)]` 让它们照常反序列化为 0（不需要 schema 版本升级）。
    #[serde(default)]
    parse_failed: usize,
    /// 仅失败时写。若之前有依赖或诊断，复原时还需重建本文件自己的引用清单与诊断。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    refresh_on_restore: Option<bool>,
    sample_unrecognized_location: Option<crate::output::Location>,
    sample_duplicate_location: Option<crate::output::Location>,
    /// 旧库 entry 没有以下两个字段，`#[serde(default)]` 读作 0 / None。
    #[serde(default)]
    unresolved_reference: usize,
    #[serde(default)]
    sample_unresolved_reference_location: Option<crate::output::Location>,
    #[serde(default)]
    sample_parse_failed_location: Option<crate::output::Location>,
    #[serde(default)]
    parse_failed_reason: Option<String>,
    /// 逐次出现的记录。旧库 entry 没有这个字段（`#[serde(default)]` → 空），
    /// 此时计数大于记录数，见 [`FileScanDiagnostics::lacks_occurrences`]。
    #[serde(default)]
    occurrences: Vec<crate::scanner::ScanOccurrence>,
    /// 本文件的图内容所依赖的页面与脚本（含文件不存在的），升序去重。增量扫描
    /// 凭它找出「目标出现、消失或被改写」时需要重解析的引用者。旧库 entry 没有
    /// 这个字段（读作空）：旧语义版本下所有文件本轮都会重解析，不会漏。
    #[serde(default)]
    referenced_files: Vec<String>,
}

/// 失败文件保留上次成功的指纹，但引用者已按本次文件重算，不能凭旧指纹证明整图是新的。
/// 诊断读不出来时同样不签发可复用的摘要，损坏原因仍由读取诊断的入口报告。
#[cfg(feature = "grafeo-store")]
pub(crate) fn source_snapshot_complete(entries: &[ScannerEntry]) -> bool {
    entries.iter().all(|(_, bytes)| {
        serde_json::from_slice::<FileScanDiagnostics>(bytes)
            .is_ok_and(|entry| entry.parse_failed == 0)
    })
}

impl FileScanDiagnostics {
    /// 旧版本写入的 entry：有计数却没有逐次记录。聚合信封仍可用，
    /// 但不能据此把诊断挂到具体节点；重新解析该文件后才会补齐。
    fn lacks_occurrences(&self) -> bool {
        self.unrecognized_container_key
            + self.duplicate_component_id
            + self.parse_failed
            + self.unresolved_reference
            > self.occurrences.len()
    }

    /// 从 spg 侧计数结构拷贝为可序列化镜像。
    fn from_scan(counts: &crate::scanner::spg::ScanDiagnostics) -> Self {
        Self {
            unrecognized_container_key: counts.unrecognized_container_key,
            duplicate_component_id: counts.duplicate_component_id,
            parse_failed: counts.parse_failed,
            refresh_on_restore: None,
            unresolved_reference: counts.unresolved_reference,
            sample_unresolved_reference_location: counts
                .sample_unresolved_reference_location
                .clone(),
            sample_unrecognized_location: counts.sample_unrecognized_location.clone(),
            sample_duplicate_location: counts.sample_duplicate_location.clone(),
            sample_parse_failed_location: counts.sample_parse_failed_location.clone(),
            parse_failed_reason: counts.parse_failed_reason.clone(),
            occurrences: counts.occurrences.clone(),
            referenced_files: counts.referenced_files.iter().cloned().collect(),
        }
    }

    /// 还原为 spg 侧计数结构，供 `ScanDiagnostics::merge` 聚合。
    fn into_scan(self) -> crate::scanner::spg::ScanDiagnostics {
        crate::scanner::spg::ScanDiagnostics {
            unrecognized_container_key: self.unrecognized_container_key,
            duplicate_component_id: self.duplicate_component_id,
            parse_failed: self.parse_failed,
            unresolved_reference: self.unresolved_reference,
            sample_unresolved_reference_location: self.sample_unresolved_reference_location,
            sample_unrecognized_location: self.sample_unrecognized_location,
            sample_duplicate_location: self.sample_duplicate_location,
            sample_parse_failed_location: self.sample_parse_failed_location,
            parse_failed_reason: self.parse_failed_reason,
            occurrences: self.occurrences,
            ..Default::default()
        }
    }
}

/// 在编号、移除停用设置之前从原文收集诊断。尤其不能用编号后的页面统计重复 id。
fn raw_diagnostics(update: &ParsedGraphUpdate) -> super::spg::ScanDiagnostics {
    match &update.content {
        ParsedGraphContent::Spg(value) => {
            let mut counts = super::spg::scan_raw_counts(value);
            for location in [
                &mut counts.sample_unrecognized_location,
                &mut counts.sample_duplicate_location,
            ]
            .into_iter()
            .flatten()
            {
                location.source_file = Some(update.logical_path.clone());
            }
            for occurrence in &mut counts.occurrences {
                occurrence.location.source_file = Some(update.logical_path.clone());
            }
            counts
        }
        ParsedGraphContent::Ui(document) => super::spg::ScanDiagnostics::for_ui_document(document),
        ParsedGraphContent::Tbl(_) | ParsedGraphContent::Script(_) => {
            super::spg::ScanDiagnostics::collecting()
        }
    }
}

/// 计数为零也要写入，修好的文件借此覆盖原先的失败诊断。
fn per_file_scan_diagnostic_entry(
    path: &str,
    counts: &super::spg::ScanDiagnostics,
) -> Result<ScannerEntry> {
    let bytes = serde_json::to_vec(&FileScanDiagnostics::from_scan(counts))
        .with_context(|| format!("Failed to serialize scanner diagnostics for {path}"))?;
    Ok((path.to_string(), bytes))
}

/// 旧库按文件增量写图，诊断须在删掉原有节点之前独立完成。
fn legacy_scan_entry(update: &ParsedGraphUpdate, catalog: &PageCatalog) -> Result<ScannerEntry> {
    let mut counts = raw_diagnostics(update);
    if let ParsedGraphContent::Spg(value) = &update.content {
        let meta =
            crate::superpage::parse_superpage_from_value(value.clone()).with_context(|| {
                format!(
                    "Failed to parse {} for reference diagnostics",
                    update.logical_path
                )
            })?;
        let references = crate::superpage::references::page_references(&meta);
        super::spg::scan_page_reference_failures(
            &meta,
            &update.logical_path,
            Some(catalog),
            &references,
            None,
            &mut counts,
        )?;
    }
    per_file_scan_diagnostic_entry(&update.logical_path, &counts)
}

/// M59-B3：把一次解析失败序列化成 per-file 诊断 entry。
///
/// 与 `per_file_scan_diagnostic_entry` 共用同一张 `scanner_entries` 表、同一条
/// 「按 logical_path 覆盖」语义——所以下一轮解析成功时上面那个函数写的全零 entry
/// 会自动把这条抹掉，不需要额外的清理路径。
fn parse_failure_diagnostic_entry(
    failure: &ParseFailure,
    previous: Option<&[u8]>,
) -> Result<(String, Vec<u8>)> {
    let counts =
        crate::scanner::spg::ScanDiagnostics::parse_failure(&failure.logical_path, &failure.reason);
    let mut state = FileScanDiagnostics::from_scan(&counts);
    if let Some(old) =
        previous.and_then(|bytes| serde_json::from_slice::<FileScanDiagnostics>(bytes).ok())
    {
        state.refresh_on_restore = if old.parse_failed > 0 {
            old.refresh_on_restore
        } else {
            Some(
                !old.referenced_files.is_empty()
                    || !old.occurrences.is_empty()
                    || old.lacks_occurrences(),
            )
        };
    }
    let bytes = serde_json::to_vec(&state).with_context(|| {
        format!(
            "Failed to serialize parse failure diagnostics for {}",
            failure.logical_path
        )
    })?;
    Ok((failure.logical_path.clone(), bytes))
}

/// 一次发现的结果。
#[derive(Default)]
struct DiscoveredFiles {
    files: Vec<PathBuf>,
    /// 找到了但不能扫描的文件与文件夹，逐个报告。只有绑定项目的扫描区分。
    unusable: Vec<ParseFailure>,
}

/// 只有仍在本次项目清单里的坏文件，才允许被其他文件提到。名字不可用、变成管道
/// 等情形只保留诊断，旧引用和文件一起撤回。
fn unreadable_sources<'a>(
    failures: &'a [ParseFailure],
    discovered: &HashSet<String>,
) -> Vec<&'a str> {
    failures
        .iter()
        .map(|failure| failure.logical_path.as_str())
        .filter(|path| discovered.contains(*path))
        .collect()
}

/// 这个路径为什么不能进图；能进图时返回 `None`。
///
/// 节点 id 用 `|` 分隔路径与局部名。Windows 以外的系统允许文件名里有反斜杠，但引用里的
/// 反斜杠一律当作目录分隔，两个不同的文件会得到同一个 id。
fn unusable_name(logical_path: &str) -> Option<String> {
    let reserved = logical_path.chars().find(|c| matches!(c, '|' | '\\'))?;
    Some(format!(
        "the path contains '{reserved}', which cannot be part of a node id; rename the file or folder"
    ))
}

/// 扩展名只有大小写与扫描的不同（`page.SPG`）。平台按小写保存，引用也写小写。
fn has_scanned_extension_in_other_case(path: &Path) -> bool {
    let extension = path.extension().map(|found| found.to_string_lossy());
    extension.is_some_and(|found| {
        SCANNED_EXTENSIONS
            .iter()
            .any(|known| found.eq_ignore_ascii_case(known) && found != *known)
    })
}

/// 本次可以有诊断记录的全部路径。
fn paths_with_entries(discovered: &HashSet<String>, unusable: &[ParseFailure]) -> HashSet<String> {
    let unusable = unusable.iter().map(|failure| failure.logical_path.clone());
    discovered.iter().cloned().chain(unusable).collect()
}

/// 本次发现的、上次还没有报告过的不可用文件。已经报告过的不必为它重建图。
fn has_new_unusable(unusable: &[ParseFailure], entries: &[ScannerEntry]) -> bool {
    if unusable.is_empty() {
        return false;
    }
    let reported: HashMap<_, _> = entries
        .iter()
        .filter_map(|(path, bytes)| {
            let entry = serde_json::from_slice::<FileScanDiagnostics>(bytes).ok()?;
            Some((path.as_str(), entry.parse_failed_reason?))
        })
        .collect();
    unusable.iter().any(|failure| {
        let reason = crate::scanner::spg::ScanDiagnostics::parse_failure(
            &failure.logical_path,
            &failure.reason,
        );
        reported.get(failure.logical_path.as_str()) != reason.parse_failed_reason.as_ref()
    })
}

/// 磁盘路径 → 诊断/`FileState` 使用的 logical_path。
///
/// `diff_file_states` 与诊断对账必须用**同一个**派生，否则两边算出的路径集合会
/// 悄悄错开，对账要么漏删要么误删。
fn logical_path_of(path: &Path, project_dir: &Path) -> String {
    path.strip_prefix(project_dir)
        .unwrap_or(path)
        .to_string_lossy()
        .replace(std::path::MAIN_SEPARATOR, "/")
}

/// M59 codex 复审返修：把已落库的 per-file scanner 诊断与**当前文件集**对账，
/// 返回本轮应当移除的诊断路径。
///
/// 既有的淘汰机制是「文件这轮被解析 ⇒ 按 logical_path 覆盖它的 entry」
/// （见 [`per_file_scan_diagnostic_entry`]）。它有两个够不着的角落，两者都会让
/// `SCANNER_FILE_PARSE_FAILED` **无限期挂在一个已经不存在问题的路径上**：
///
/// 1. **孤儿**：文件已从磁盘消失。首次解析就失败的文件只写了诊断、**没写
///    `FileState`**（`parse_dirty_files_with_failures` 让失败文件整个跳过），
///    所以删掉它之后它既不在 discovered 里、也进不了 `plan.deleted`，
///    没有任何路径会去碰它的 entry。
/// 2. **陈旧失败**：文件内容被改回**上一次解析成功时的字节**。此时 hash 与保留
///    下来的 `FileState` 相同 ⇒ 文件不脏 ⇒ 不重新解析 ⇒ 覆盖机制不触发。
///    修好了，警告却还在。
///
/// 未绑定的图或没有依赖和诊断的独立表，第 2 类直接删 entry 而不重新解析，依据是：
/// `FileState.file_hash` **只**从 `updates` 里写入，而 `updates` 只含解析成功的
/// 文件。所以「hash 与已存 `FileState` 相同」本身就等价于「这份字节解析得通」。
/// 反过来若强制重新解析，会把一个内容未变的文件推进 apply 路径、连带删除并重建
/// 它的节点——在 §2.1 的跨文件边缺陷尚未修复前，那等于为了清一条警告去触发
/// 一次真实的丢边。绑定的图由账本重建，恢复与删除都会通知引用者。
///
/// **解码不出来的 entry 一律不碰**，哪怕它的路径已经不存在。损坏有它自己的响亮
/// 信号（`runtime` 的 `SCANNER_DIAGNOSTICS_REFRESH_FAILED`）；本函数只做生命周期
/// 记账，删掉损坏 entry 等于毁掉证据、把损坏悄悄抹平——正是 B3 要根除的那种
/// 「失败被转成非事件」。同理也不向上抛错：一条坏 entry 不该让整轮索引失败。
fn stale_scanner_diagnostic_paths(
    entries: &[(String, Vec<u8>)],
    discovered: &HashSet<String>,
    prev_states: &HashMap<String, FileState>,
    dirty: &[DirtyFile],
) -> Vec<String> {
    let dirty_paths: HashSet<&str> = dirty.iter().map(|(rel, _, _)| rel.as_str()).collect();
    let mut stale = Vec::new();
    for (path, bytes) in entries {
        let Ok(counts) = serde_json::from_slice::<FileScanDiagnostics>(bytes) else {
            continue;
        };
        if !discovered.contains(path.as_str()) {
            // 孤儿：文件没了。已在 `plan.deleted` 里的路径由调用方去重。
            stale.push(path.clone());
            continue;
        }
        if dirty_paths.contains(path.as_str()) || !prev_states.contains_key(path) {
            // 这轮会重新解析，覆盖机制自会处理；不要抢在解析结果之前删。
            continue;
        }
        if counts.parse_failed > 0 {
            stale.push(path.clone());
        }
    }
    stale
}

/// 本次扫描发现的页面集合（判定跨页引用的目标文件是否存在）。
fn page_catalog_of(discovered: &HashSet<String>) -> PageCatalog {
    PageCatalog::from_logical_paths(discovered.iter().map(String::as_str))
}

/// 目标页面或脚本本轮出现、消失或被改写时，把**未改动**的引用者补进待解析列表。
///
/// 引用者的图内容取决于目标页面的状态：目标出现，原先记的「目标不存在」要换成边；
/// 目标消失，边要换成诊断；目标被改写，批删它的节点会把引用者指向它的边一并删掉，
/// 而这些边属于引用者、不会自己长回来。引用者是谁，由每个文件的 scanner entry 里
/// 记下的 `referenced_files` 反查。旧版本写的 entry 没有这个字段，但语义版本升级后
/// 所有文件本轮都会重解析，不会漏。引用者本身也会被重解析（它的 Page 节点随旧节点
/// 一起被批删），所以补进来的引用者要继续反查它的引用者，直到没有新增（传递闭包）。
///
/// 解码不出来的 entry 不碰（与 [`stale_scanner_diagnostic_paths`] 同一处理）。
fn extend_dirty_with_referrers(
    plan: &mut IndexPlan,
    entries: &[(String, Vec<u8>)],
    files: &[PathBuf],
    project_dir: &Path,
    discovered: &HashSet<String>,
    ownership_enabled: bool,
) {
    // FileState 只记上次成功的内容。失败时引用者已经按坏文件重算过，即使原样恢复，
    // 也必须通知它们。独立表的内容和账本没变，不应计作脏文件。
    let mut candidates = Vec::new();
    let mut failed = BTreeMap::new();
    for (path, bytes) in entries {
        let Ok(entry) = serde_json::from_slice::<FileScanDiagnostics>(bytes) else {
            continue;
        };
        if ownership_enabled && entry.parse_failed > 0 {
            failed.insert(path.as_str(), entry.refresh_on_restore.unwrap_or(false));
        }
        if !entry.referenced_files.is_empty() && discovered.contains(path) {
            candidates.push((path, entry.referenced_files));
        }
    }
    if !failed.is_empty() {
        for (path, _, _) in &plan.dirty {
            failed.remove(path.as_str());
        }
        for (path, _) in &plan.deleted {
            failed.remove(path.as_str());
        }
        for (&path, &needs_refresh) in &failed {
            if discovered.contains(path) && (needs_refresh || !path.ends_with(".tbl")) {
                plan.dirty
                    .push((path.to_string(), project_dir.join(path), None));
            }
        }
    }
    // 包含从未成功建过 FileState 的删除，以及哈希与上次成功时相同的恢复。
    extend_dirty_with_ui_documents(plan, files, project_dir, !failed.is_empty());
    let is_table = |rel: &str| rel.ends_with(".tbl");
    let (changed_tables, mut changed_targets): (HashSet<String>, HashSet<String>) = plan
        .dirty
        .iter()
        .map(|(rel, _, _)| rel.replace('\\', "/"))
        .chain(plan.deleted.iter().map(|(rel, _)| rel.replace('\\', "/")))
        .chain(failed.keys().map(|path| path.replace('\\', "/")))
        .filter(|rel| {
            is_table(rel) || rel.ends_with(".spg") || ScriptKind::from_path(rel).is_some()
        })
        .partition(|rel| is_table(rel));
    if changed_targets.is_empty() && changed_tables.is_empty() {
        return;
    }
    // 沿「目标 → 引用者」走传递闭包。每个目标只出队一次，环和反向长链都不需要
    // 逐轮扫完整个项目。最终仍按文件发现顺序加入计划。
    let scheduled: HashSet<&str> = plan.dirty.iter().map(|(rel, _, _)| rel.as_str()).collect();
    let mut referrers = HashSet::new();
    let mut reverse: HashMap<&str, Vec<&str>> = HashMap::new();
    for (path, referenced) in &candidates {
        for target in referenced {
            // 直接改表只重查直接引用它的列。若同一文件也在脚本或页面的引用链上，
            // 仍按该链传播，不能因已在表的引用者里就提前停下。
            if changed_tables.contains(target) && !scheduled.contains(path.as_str()) {
                referrers.insert(path.as_str());
            }
            reverse.entry(target).or_default().push(path);
        }
    }
    let mut pending: Vec<String> = changed_targets.iter().cloned().collect();
    while let Some(target) = pending.pop() {
        let Some(parents) = reverse.remove(target.as_str()) else {
            continue;
        };
        for path in parents {
            let normalized = path.replace('\\', "/");
            if changed_targets.insert(normalized.clone()) {
                pending.push(normalized);
                // 看板等文档已在计划中，仍需继续传播，但不能重复解析和计数。
                if !scheduled.contains(path) {
                    referrers.insert(path);
                }
            }
        }
    }
    if referrers.is_empty() {
        return;
    }
    // 沿用文件发现的顺序，保持扫描序确定
    let extra: Vec<DirtyFile> = files
        .iter()
        .filter_map(|path| {
            let rel = logical_path_of(path, project_dir);
            referrers
                .contains(rel.as_str())
                .then(|| (rel, path.clone(), None))
        })
        .collect();
    plan.dirty.extend(extra);
}

/// 本轮有任何文件变化时，把**未改动**的看板、报表、门户全部补进待解析列表。
///
/// 它们的图内容取决于被引用的文件：表的列名对应关系、目标页面在不在、文件夹里有哪些页面。
/// 被引用文件重写时，指向它的边也会随旧节点一起删掉。逐个反查引用者要另存一份依赖清单，
/// 而这类文件数量少、解析快，整批重做更简单，也不会漏。
fn extend_dirty_with_ui_documents(
    plan: &mut IndexPlan,
    files: &[PathBuf],
    project_dir: &Path,
    recovered_or_removed: bool,
) {
    if !recovered_or_removed && plan.dirty.is_empty() && plan.deleted.is_empty() {
        return;
    }
    let already_dirty: HashSet<&str> = plan.dirty.iter().map(|(rel, _, _)| rel.as_str()).collect();
    let extra: Vec<DirtyFile> = files
        .iter()
        .map(|path| (logical_path_of(path, project_dir), path))
        .filter(|(rel, _)| {
            UiKind::from_path(rel).is_some() && !already_dirty.contains(rel.as_str())
        })
        .map(|(rel, path)| (rel, path.clone(), None))
        .collect();
    plan.dirty.extend(extra);
}

/// 绑定项目的图按文件标识表和列；没有绑定的旧图保持原来的 id。
fn table_identity(ownership_enabled: bool) -> TableIdentity {
    match ownership_enabled {
        true => TableIdentity::File,
        false => TableIdentity::Name,
    }
}

/// 一轮差异计算看到的源文件。脏文件已经持有原文，跨文件解析必须读取同一份内容。
/// 不缓存整个项目。未变文件若因引用而再次读取，内容必须仍匹配本轮刚比过的指纹。
struct ScanSources<'a> {
    root: &'a Path,
    folder: Option<String>,
    provider: &'a dyn DocumentProvider,
    previous: &'a HashMap<String, FileState>,
    dirty: &'a [DirtyFile],
    staged: HashMap<&'a Path, &'a [u8]>,
    unreadable: HashMap<PathBuf, String>,
    changed: std::cell::Cell<Option<PathBuf>>,
}

impl<'a> ScanSources<'a> {
    fn new(
        root: &'a Path,
        provider: &'a dyn DocumentProvider,
        previous: &'a HashMap<String, FileState>,
        dirty: &'a [DirtyFile],
        unreadable: HashMap<PathBuf, String>,
    ) -> Result<Self> {
        Ok(Self {
            root,
            folder: project_folder(root)?,
            provider,
            previous,
            dirty,
            staged: dirty
                .iter()
                .filter_map(|(_, path, bytes)| Some((path.as_path(), bytes.as_deref()?)))
                .collect(),
            unreadable,
            changed: Default::default(),
        })
    }

    /// 有些解析器会把外部依赖读取失败降级成诊断。因此在任何写图操作之前独立检查，
    /// 不让某一处已捕获的读取错误把新旧版本混成下一轮会命中缓存的一张图。
    fn check(&self) -> Result<()> {
        if let Some(path) = self.changed.take() {
            anyhow::bail!(
                "GRAPH_SOURCE_CHANGED: {} changed during graph construction, retry the scan",
                path.display()
            );
        }
        Ok(())
    }

    /// 扫描和候选准备使用相同的文件清单、模型缓存与解析失败记录。
    fn contributions(
        &self,
        files: &[PathBuf],
        unusable: Vec<ParseFailure>,
        binding: Option<&ProjectBinding>,
        catalog: &PageCatalog,
        entries: &[ScannerEntry],
    ) -> Result<FileContributions> {
        let project = project_context(files, self.root, self, binding)?;
        let (updates, mut failures) = ProjectIndexer::parse_in_project(
            self.previous,
            self.dirty,
            self.root,
            self,
            binding,
            Some(&project),
        )?;
        failures.extend(unusable);
        let result = if binding.is_some() {
            read_contributions(updates, failures, catalog, &project, entries)
        } else {
            let mut scanner_entries = Vec::new();
            for update in &updates {
                scanner_entries.push(legacy_scan_entry(update, catalog)?);
            }
            for failure in &failures {
                scanner_entries.push(parse_failure_diagnostic_entry(failure, None)?);
            }
            Ok(FileContributions {
                updates,
                ledgers: Vec::new(),
                failures,
                scanner_entries,
            })
        };
        self.check()?;
        result
    }
}

impl DocumentProvider for ScanSources<'_> {
    fn read_bytes(&self, path: &Path) -> Result<Vec<u8>> {
        if let Some(bytes) = self.staged.get(path) {
            return Ok(bytes.to_vec());
        }
        if let Some(error) = self.unreadable.get(path) {
            anyhow::bail!("{error}");
        }
        let content = self.provider.read_bytes(path);
        if let Some(state) = self.previous.get(&logical_path_of(path, self.root))
            && !content.as_ref().is_ok_and(|bytes| {
                content_fingerprint(bytes, self.folder.as_deref()) == state.file_hash
            })
        {
            self.changed.set(Some(path.to_owned()));
            anyhow::bail!("GRAPH_SOURCE_CHANGED: {}", path.display());
        }
        content
    }

    fn metadata(&self, path: &Path) -> Result<crate::storage_provider::DocumentFileMetadata> {
        self.provider.metadata(path)
    }
}

/// 解析引用时对照的项目：`files` 是本次发现的全部文件。
fn project_context<'a>(
    files: &[PathBuf],
    project_dir: &'a Path,
    provider: &'a dyn DocumentProvider,
    project_binding: Option<&ProjectBinding>,
) -> Result<UiProject<'a>> {
    let folder = project_folder(project_dir)?;
    // 检出目录可以叫任何名字；绑定名的最后一段是使用者给出的项目名
    let bound = project_binding
        .and_then(|binding| binding.as_str().rsplit('/').next())
        .map(str::to_string);
    let identity = table_identity(project_binding.is_some());
    Ok(UiProject::new(
        files.iter().map(|path| logical_path_of(path, project_dir)),
        folder.into_iter().chain(bound),
        identity,
        move |path| Ok(provider.read_bytes(&project_dir.join(path))?),
    ))
}

/// 绑定项目的一次扫描从待写文件里读出的内容。
struct FileContributions {
    updates: Vec<ParsedGraphUpdate>,
    /// 每个更新一份，顺序与 `updates` 相同。
    ledgers: Vec<FileContributionLedger>,
    failures: Vec<ParseFailure>,
    scanner_entries: Vec<(String, Vec<u8>)>,
}

/// 逐个文件算出它的脚本调用、诊断和对图的贡献。
///
/// 内容读不通的文件移进 `failures`，与 JSON 写坏的文件同样处理；扫描器自己的错误照常中止。
fn read_contributions(
    parsed: Vec<ParsedGraphUpdate>,
    failures: Vec<ParseFailure>,
    catalog: &PageCatalog,
    project: &UiProject<'_>,
    previous: &[ScannerEntry],
) -> Result<FileContributions> {
    let scripts = ScriptProject::new(project);
    let mut read = FileContributions {
        updates: Vec::with_capacity(parsed.len()),
        ledgers: Vec::with_capacity(parsed.len()),
        failures,
        scanner_entries: Vec::new(),
    };
    for update in parsed {
        match read_contribution(&update, catalog, project, &scripts) {
            Ok((ledger, entry)) => {
                read.ledgers.push(ledger);
                read.scanner_entries.push(entry);
                read.updates.push(update);
            }
            Err(error) => {
                let reason = reason_in_content(&update, &error, project);
                let Some(reason) = reason else {
                    return Err(error);
                };
                read.failures.push(ParseFailure {
                    logical_path: update.logical_path,
                    reason,
                });
            }
        }
    }
    if !read.failures.is_empty() {
        let old: HashMap<_, _> = previous
            .iter()
            .map(|(path, data)| (path.as_str(), data.as_slice()))
            .collect();
        for failure in &read.failures {
            let entry = parse_failure_diagnostic_entry(
                failure,
                old.get(failure.logical_path.as_str()).copied(),
            )?;
            read.scanner_entries.push(entry);
        }
    }
    Ok(read)
}

type ScannerEntry = (String, Vec<u8>);

fn read_contribution(
    update: &ParsedGraphUpdate,
    catalog: &PageCatalog,
    project: &UiProject<'_>,
    scripts: &ScriptProject<'_>,
) -> Result<(FileContributionLedger, ScannerEntry)> {
    let path = &update.logical_path;
    let mut counts = raw_diagnostics(update);
    let mut graph = StrictFileGraph::new(path);
    let schema = crate::graph_schema::schema();
    let identity = PageIdentityMode::InProject(project);
    let links = match &update.content {
        ParsedGraphContent::Spg(value) => {
            crate::superpage::check_ids(value)
                .with_context(|| format!("Invalid component or action id in {path}"))?;
            let page = crate::superpage::parse_superpage_with_unique_ids(value.clone())
                .with_context(|| format!("Failed to parse {path} for script calls"))?;
            let links = scripts.page_links(path, &page)?;
            super::spg::process_parsed_page(
                &mut graph,
                path,
                page,
                identity,
                schema,
                Some(catalog),
                Some((value, &mut counts)),
            )?;
            links
        }
        ParsedGraphContent::Tbl(text) => {
            let raw = super::tbl::parse_table_metadata(path, text)?;
            let links = scripts.table_links_from_value(path, &raw)?;
            process_table_value(&mut graph, path, raw, identity, schema, Some(&mut counts))?;
            links
        }
        ParsedGraphContent::Ui(document) => {
            let links = scripts.ui_links(document)?;
            process_ui_document(&mut graph, document)?;
            links
        }
        ParsedGraphContent::Script(script) => {
            let links = scripts.import_links(script)?;
            process_script_file(&mut graph, script)?;
            links
        }
    };
    counts.add_script_links(path, &links);
    process_script_links(&mut graph, path, &links)?;
    let entry = per_file_scan_diagnostic_entry(path, &counts)?;
    let mut ledger = ledger_from_graph(path, graph, project)?;
    ledger.revision = update.file_hash.clone();
    Ok((ledger, entry))
}

/// 错误能归到文件内容上时，返回要报告的原因：名称里有图身份的保留字符，或内容不成形。
/// 其余的是扫描器自己的错误，返回 `None`。
fn reason_in_content(
    update: &ParsedGraphUpdate,
    error: &anyhow::Error,
    project: &UiProject<'_>,
) -> Option<String> {
    let names_content = error.chain().any(|cause| {
        cause.is::<serde_json::Error>()
            || cause.is::<crate::graph_identity::IdentityError>()
            || cause.is::<super::ContentProblem>()
    });
    if names_content {
        return Some(format!("{error:#}"));
    }
    match &update.content {
        ParsedGraphContent::Spg(value) => super::shape::first_problem(value),
        ParsedGraphContent::Tbl(text) => {
            super::shape::first_problem(&crate::metadata_json::parse(text.as_bytes()).ok()?)
        }
        // 解析后的文档里已经没有原文
        ParsedGraphContent::Ui(_) => {
            let content = project.read_file(&update.logical_path).ok()?;
            super::shape::first_problem(&crate::metadata_json::parse(&content).ok()?)
        }
        ParsedGraphContent::Script(_) => None,
    }
}

/// 节点上是否还挂着任何边（传出/传入都算）。
fn node_has_edges(store: &dyn IndexScanStore, node_id: &str) -> Result<bool> {
    let neighbors = store
        .get_node_edges(node_id)
        .map_err(|err| anyhow!("{err}"))?;
    Ok(neighbors.is_some_and(|views| !views.outgoing.is_empty() || !views.incoming.is_empty()))
}

/// `discovered` 是 `logical_path_of` 的原始输出，Windows 上带 `\`；节点 path
/// 一律归一成正斜杠。比较前先把集合归一成同一口径，否则 Windows 上所有
/// Page/`param:` 节点都会被判成无文件幽灵。
fn normalized_discovered(discovered: &HashSet<String>) -> HashSet<String> {
    discovered
        .iter()
        .map(|path| path.replace('\\', "/"))
        .collect()
}

/// 旧语义版本留下的无文件占位节点：指纹不带当前语义版本前缀（说明这是升级后的第一次
/// 扫描）时，找出图里路径不在本次发现文件里的 Page，以及挂在这类目标页名下的 link 参数
/// 节点（`param:`，path 是目标页）。这些节点是旧版本为路径解析正确但文件不存在的引用
/// 留的占位，不属于任何文件，重解析引用者也删不掉它们。
/// `param:` 与 [`orphan_param_ids`] 同一口径：仍被边连着的（同名共享页仍引用）不能删。
fn legacy_ghost_stub_ids(
    store: &dyn IndexScanStore,
    prev_states: &HashMap<String, FileState>,
    discovered: &HashSet<String>,
) -> Result<Vec<String>> {
    let current_prefix = format!("s{SCANNER_SEMANTICS_VERSION}-");
    if prev_states
        .values()
        .all(|state| state.file_hash.starts_with(&current_prefix))
    {
        return Ok(Vec::new());
    }
    let discovered = normalized_discovered(discovered);
    let mut ghosts = Vec::new();
    for node in store.iter_nodes().map_err(|err| anyhow!("{err}"))? {
        let is_page = node.node_type == NodeType::Page;
        let is_param = node.node_type == NodeType::Field && node.id.starts_with("param:");
        // 旧格式的无边节点即使目标页仍存在也是占位；有边的旧参数由重扫引用者处理。
        let is_legacy_param = is_param && !node.id.contains('|');
        if !(is_page || is_param)
            || (!is_legacy_param && discovered.contains(&node.path.replace('\\', "/")))
        {
            continue;
        }
        if is_param && node_has_edges(store, &node.id)? {
            continue;
        }
        ghosts.push(node.id);
    }
    Ok(ghosts)
}

/// 目标页面被删后留下的孤儿 link 参数节点：`param:` 节点的 path 是目标页，且不归任何
/// 文件所有（不在 `FileState.node_ids` 里），引用者重解析和目标删除都清不掉它。
/// 只清「路径已不是本次发现的文件」**且已没有任何边**的；旧库中仍有引用的
/// 同名页面共享参数不能在引用者重扫之前删。
fn orphan_param_ids(
    store: &dyn IndexScanStore,
    discovered: &HashSet<String>,
) -> Result<Vec<String>> {
    let discovered = normalized_discovered(discovered);
    let mut orphans = Vec::new();
    for node in store.iter_nodes().map_err(|err| anyhow!("{err}"))? {
        if node.node_type != NodeType::Field
            || !node.id.starts_with("param:")
            || discovered.contains(&node.path.replace('\\', "/"))
        {
            continue;
        }
        if !node_has_edges(store, &node.id)? {
            orphans.push(node.id);
        }
    }
    Ok(orphans)
}

/// 只收集本轮将删除的动作原先传入的参数，不为清理孤儿每轮遍历整图。
/// 参数没有归入旧版的 FileState；若只删调用方而目标页未变，需等重连后按边判定。
fn outgoing_link_param_targets(
    store: &dyn IndexScanStore,
    removed: &[String],
) -> Result<Vec<String>> {
    let mut params = std::collections::BTreeSet::new();
    // 内嵌页面的组件（看板里的 iframe）同样传参
    let passes_params = |id: &&String| id.starts_with("action:") || id.starts_with("comp:");
    for id in removed.iter().filter(passes_params) {
        if let Some(neighbors) = store.get_node_edges(id)? {
            for view in neighbors.outgoing {
                if view.edge.edge_type == EdgeType::PassesParam {
                    params.insert(view.edge.to);
                }
            }
        }
    }
    Ok(params.into_iter().collect())
}

/// 仅删除没有任何证据边的参数；其它调用者和目标页的读取/赋值均可保留节点。
fn remove_unreferenced_link_params(
    store: &mut dyn IndexScanStore,
    targets: Vec<String>,
) -> Result<()> {
    let mut orphans = Vec::new();
    for id in targets {
        if !node_has_edges(store, &id)? {
            orphans.push(id);
        }
    }
    if !orphans.is_empty() {
        store.remove_nodes_by_ids(&orphans)?;
    }
    Ok(())
}

/// 把本轮删除文件的路径与对账出的陈旧诊断路径合并去重。
fn merge_scanner_deleted_paths(
    deleted: &[DeletedFile],
    stale: &[String],
    written: &[ScannerEntry],
) -> Vec<String> {
    if deleted.is_empty() && stale.is_empty() {
        return Vec::new();
    }
    // 路径仍在但已不能扫描时，撤销的是旧文件的图和指纹。诊断是新的，
    // 不得同时要求后端写入与删除它，否则结果随两次操作的顺序而变。
    let mut seen: HashSet<&str> = written.iter().map(|(path, _)| path.as_str()).collect();
    let mut merged = Vec::new();
    for path in deleted.iter().map(|(rel, _)| rel).chain(stale.iter()) {
        if seen.insert(path.as_str()) {
            merged.push(path.clone());
        }
    }
    merged
}

/// 合并多文件待删节点 ID 并去重（保持首次出现顺序）
fn merge_removed_node_ids<'a>(sources: impl Iterator<Item = &'a [String]>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut merged = Vec::new();
    for node_ids in sources {
        for node_id in node_ids {
            if seen.insert(node_id.clone()) {
                merged.push(node_id.clone());
            }
        }
    }
    merged
}

/// M56：apply 前快照——收集被删节点的 incident edge keys（去重）。
///
/// 与 persist 的 `edge_storage_key` 共用同一键格式；persist 只消费，
/// 不在提交阶段扫描全图 edges。
fn collect_incident_edge_keys(graph: &dyn GraphReadStore, node_ids: &[String]) -> Vec<String> {
    let mut keys = std::collections::HashSet::new();
    for node_id in node_ids {
        if let Ok(Some(neighbors)) =
            crate::graph_store::GraphReadStore::get_node_edges(graph, node_id)
        {
            for view in neighbors.outgoing.iter().chain(neighbors.incoming.iter()) {
                keys.insert(crate::graph_redb::edge_storage_key(&view.edge));
            }
        }
    }
    keys.into_iter().collect()
}

/// M56：apply 后快照——收集新增/变更节点的 incident edges（按键去重）。
fn collect_incident_edges(
    graph: &dyn GraphReadStore,
    node_ids: &[String],
) -> Vec<crate::graph::Edge> {
    let mut seen = std::collections::HashSet::new();
    let mut edges = Vec::new();
    for node_id in node_ids {
        if let Ok(Some(neighbors)) =
            crate::graph_store::GraphReadStore::get_node_edges(graph, node_id)
        {
            for view in neighbors.outgoing.iter().chain(neighbors.incoming.iter()) {
                if seen.insert(crate::graph_redb::edge_storage_key(&view.edge)) {
                    edges.push(view.edge.clone());
                }
            }
        }
    }
    edges
}

/// 扫描编排所需的图 + 索引侧状态能力（M59-3 C2）。
///
/// 图读写契约、`IndexStateStore` 提交、per-file scanner 诊断读写、本轮
/// 待定节点账（dirty/removed）。`GraphDB`（redb）与 `GrafeoGraphStore` 各自
/// 实现，共享同一条编排代码。
///
/// M59 S2 P2-2 起 ownership 扫描也走这两个实现：账本读写由
/// [`crate::graph_store::OwnershipStore`] 承担（图侧借用上直接调用），
/// 本 trait 不再需要回退具体类型。
pub trait IndexScanStore:
    GraphReadStore + GraphWriteStore + IndexStateStore + crate::graph_store::GraphStoreWithOwnership
{
    /// 全库 per-file scanner 诊断计数 entry
    /// （`logical_path → FileScanDiagnostics` JSON bytes）
    fn load_scanner_diagnostic_entries(&self) -> GraphStoreResult<Vec<(String, Vec<u8>)>>;

    /// 本轮已 upsert、尚未 persist 的节点 id
    fn pending_dirty_nodes(&self) -> Vec<String>;

    /// 本轮已删除、尚未 persist 的节点 id
    fn pending_removed_nodes(&self) -> Vec<String>;

    /// 是否需要收集 M56 增量 delta 载荷（edge-key 快照供 redb v2 shadow
    /// 置 Stale）。直写后端没有影子层，返回 false 让编排层跳过两遍
    /// 全邻接收集。
    fn wants_index_delta(&self) -> bool;
}

/// 复制候选时也要从已验证的普通文件句柄读，避免更换路径后卡在管道上。
#[cfg(feature = "grafeo-store")]
fn copy_grafeo_database(source: &Path, destination: &Path) -> Result<()> {
    let mut from = crate::storage_provider::open_regular(source)
        .with_context(|| format!("GRAPH_COMMIT_UNAVAILABLE: cannot open {}", source.display()))?;
    let mut options = std::fs::File::options();
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        options.mode(from.metadata()?.permissions().mode());
    }
    let mut to = options.write(true).create_new(true).open(destination)?;
    std::io::copy(&mut from, &mut to)?;
    Ok(())
}

/// 扫描打开的图后端：默认 redb；`.grafeo` 扩展名显式选择 Grafeo。
///
/// 枚举而不是裸 `&mut dyn IndexScanStore`：一个后端要同时满足
/// 「图读写 + 索引状态提交 + 账本读写」三组契约，而 trait 对象上做不出
/// `self -> (graph, ledger)` 的二次拆分（ownership 重建要在**同一个**句柄
/// 上先清图再回写账本）。枚举把「同一个句柄」这件事留在类型里，两次借用
/// 各自分给不同的 trait 对象。
enum ScanBackend {
    Redb(GraphDB),
    // 生产路径只接受候选库。负例测试保留直接写活动库的拒绝分支。
    #[cfg(all(feature = "grafeo-store", test))]
    Grafeo(crate::graph_grafeo::GrafeoGraphStore),
    #[cfg(feature = "grafeo-store")]
    GrafeoCandidate {
        store: crate::graph_grafeo::GrafeoGraphStore,
        pointer: crate::grafeo_generation::ActivePointer,
        // 必须排在 `store` 之后：字段按声明顺序析构，先关库、再决定是否删文件。
        candidate: CandidateFile,
        /// 打开候选的时刻，早于读任何源文件。
        opened_at: SystemTime,
        /// 原来的图坏在哪里；`Some` 表示这次从空图重建。
        damage: Option<String>,
        /// 图完好但与清单对不上（清单丢失、文件被重写过）；没有文件变化也要重新登记一次，
        /// 否则查询一直得不到「图是最新的」，每次构建也都要重查整个文件。
        unregistered: bool,
    },
}

/// 本轮扫描独占的候选图库文件；没有成为生效的一代就随扫描结束删除。
///
/// 每轮扫描都先整份复制当前图库，无改动或中途失败的扫描若不清理，每跑一次就留下
/// 一份完整副本。
#[cfg(feature = "grafeo-store")]
struct CandidateFile {
    path: PathBuf,
    name: String,
    keep: bool,
    /// 只有全新逻辑库会预登记。发生普通错误或空项目不发布时，与候选一起撤销。
    provisional_owner: Option<PathBuf>,
}

#[cfg(feature = "grafeo-store")]
impl CandidateFile {
    /// 切换生效指针。报错时指针可能已经指向本候选（改名成功、目录同步失败），
    /// 只有读回确认没有指向它才允许删除。
    fn activate(
        &mut self,
        pointer: &crate::grafeo_generation::ActivePointer,
        next: &crate::grafeo_generation::ActiveGeneration,
    ) -> Result<(), crate::grafeo_generation::GenerationError> {
        self.keep = true;
        let result = pointer.activate(next);
        if result.is_err() {
            if let Ok(current) = pointer.read() {
                self.keep = current.is_some_and(|active| active.candidate_file == self.name);
            }
        }
        result
    }
}

#[cfg(feature = "grafeo-store")]
impl Drop for CandidateFile {
    fn drop(&mut self) {
        if !self.keep {
            // 析构里无法上抛错误；删不掉只会多留一份没有指针引用的文件，不影响读取。
            let _ = std::fs::remove_file(&self.path);
            let _ = std::fs::remove_file(crate::grafeo_generation::manifest_path(&self.path));
            let _ = std::fs::remove_file(crate::graph_grafeo::pre_upgrade_path(&self.path));
            let _ = remove_if_exists(&crate::graph_grafeo::wal_path(&self.path));
            if let Some(owner) = &self.provisional_owner {
                let _ = std::fs::remove_file(owner);
            }
        }
    }
}

#[cfg(feature = "grafeo-store")]
fn unix_millis(time: SystemTime) -> u64 {
    let since = time
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(feature = "grafeo-store")]
fn remove_if_exists(path: &Path) -> std::io::Result<()> {
    // 引擎的 WAL 是一个目录。
    let removed = if path.is_dir() {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    };
    match removed {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err),
        _ => Ok(()),
    }
}

impl ScanBackend {
    /// 磁盘上的图坏了、本次从源文件重建时，返回坏在哪里。
    fn damage(&self) -> Option<&str> {
        match self {
            #[cfg(feature = "grafeo-store")]
            Self::GrafeoCandidate { damage, .. } => damage.as_deref(),
            _ => None,
        }
    }

    /// 图完好，但清单要重新写。
    #[cfg(feature = "grafeo-store")]
    fn unregistered(&self) -> bool {
        match self {
            Self::GrafeoCandidate { unregistered, .. } => *unregistered,
            _ => false,
        }
    }

    #[cfg(feature = "grafeo-store")]
    fn open_grafeo_candidate(
        db_path: &Path,
        project_binding: Option<&ProjectBinding>,
        ownership_enabled: bool,
    ) -> Result<Self> {
        use crate::grafeo_generation::StoredGraph;
        let pointer = crate::grafeo_generation::ActivePointer::for_database(db_path);
        let registered = pointer.check_owner(project_binding)?;
        let stored = crate::grafeo_generation::inspect_stored_graph(&pointer)
            .map_err(|err| anyhow!("GRAPH_COMMIT_UNAVAILABLE: active Grafeo pointer: {err}"))?;
        let (source, verified, mut damage) = match stored {
            // 指针机制之前建的库没有 `.active`，`db_path` 自己就是图库：必须拿它当来源，
            // 否则已绑定的旧库被整库重扫，未绑定的普通库则绕过归属校验被悄悄顶替。
            // 它没有登记过摘要，打不开时无从证明是我们建的，照旧报错。
            StoredGraph::Unpublished if registered => {
                (None, true, Some("missing .active file".to_string()))
            }
            StoredGraph::Unpublished => {
                anyhow::ensure!(
                    !pointer.has_candidates()?,
                    "GRAPH_PROJECT_BINDING_REQUIRED: orphaned generations, rebuild into a new graph path"
                );
                (
                    db_path.try_exists()?.then(|| db_path.to_path_buf()),
                    true,
                    None,
                )
            }
            StoredGraph::Published { path, verified } => (Some(path), verified, None),
            StoredGraph::Lost { reason } if registered && ownership_enabled => {
                (None, true, Some(reason))
            }
            StoredGraph::Lost { reason } => {
                anyhow::bail!(
                    "GRAPH_PROJECT_BINDING_REQUIRED: cannot verify graph owner, rebuild into a new graph path: {reason}"
                )
            }
        };
        let name = db_path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("graph.grafeo");
        let opened_at = SystemTime::now();
        let nonce = opened_at
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default();
        let candidate_file = format!("{name}.candidate-{}-{nonce}.grafeo", std::process::id());
        let parent = pointer.path().parent().unwrap_or_else(|| Path::new("."));
        let candidate_path = parent.join(&candidate_file);
        if candidate_path.exists() {
            return Err(anyhow!(
                "GRAPH_COMMIT_UNAVAILABLE: Grafeo candidate path already exists"
            ));
        }
        // 已检查无旧库、无遗留候选、无既有归属，且外层持有逻辑库锁。
        // 首次构建被强杀时析构不会执行，保留这个标记才能由同一项目安全重建。
        let provisional_owner = match (project_binding, ownership_enabled) {
            (Some(binding), true) if !registered && source.is_none() && damage.is_none() => {
                pointer.register_owner(binding)?
            }
            _ => None,
        };
        let candidate = CandidateFile {
            provisional_owner,
            path: candidate_path.clone(),
            name: candidate_file,
            keep: false,
        };
        if let Some(source) = &source {
            copy_grafeo_database(source, &candidate_path)?;
        }
        let candidate_backup = crate::graph_grafeo::pre_upgrade_path(&candidate_path);
        let store = match (project_binding, ownership_enabled) {
            (Some(binding), true) => {
                use crate::graph_grafeo::GrafeoGraphStore;
                use crate::graph_store::GraphStoreError;
                let fresh = || GrafeoGraphStore::open_with_ownership(&candidate_path, binding);
                let opened = if source.is_some() {
                    GrafeoGraphStore::open_existing_bound(&candidate_path, binding).and_then(
                        |store| {
                            if !verified {
                                store.check_whole_file()?;
                            }
                            Ok(store)
                        },
                    )
                } else {
                    fresh()
                };
                match opened {
                    Err(
                        err @ (GraphStoreError::Corrupted { .. }
                        | GraphStoreError::DeserializeFailed { .. }),
                    ) if registered && !verified => {
                        damage = Some(format!("the graph file is damaged: {err}"));
                        remove_if_exists(&candidate_path)?;
                        remove_if_exists(&crate::graph_grafeo::wal_path(&candidate_path))?;
                        remove_if_exists(&candidate_backup)?;
                        fresh()
                    }
                    other => other,
                }
                .map_err(|err| anyhow!("GRAPH_COMMIT_UNAVAILABLE: open candidate failed: {err}"))?
            }
            (Some(_), false) => anyhow::bail!(
                "GRAPH_BACKEND_UNSUPPORTED: grafeo does not support bound scans without ownership"
            ),
            (None, false) => crate::graph_grafeo::GrafeoGraphStore::open(&candidate_path)
                .map_err(|err| anyhow!("GRAPH_COMMIT_UNAVAILABLE: open candidate failed: {err}"))?,
            (None, true) => anyhow::bail!(
                "GRAPH_PROJECT_BINDING_REQUIRED: ownership scanning requires a project binding"
            ),
        };
        // 旧格式的图库在打开时由引擎换成新格式，并留下一份原文件。这里打开的是副本，
        // 原图库还在原处，不需要再留。
        remove_if_exists(&candidate_backup)?;
        Ok(Self::GrafeoCandidate {
            store,
            pointer,
            candidate,
            opened_at,
            unregistered: !verified && damage.is_none(),
            damage,
        })
    }

    fn store(&mut self) -> &mut dyn IndexScanStore {
        match self {
            Self::Redb(graph) => graph,
            #[cfg(all(feature = "grafeo-store", test))]
            Self::Grafeo(store) => store,
            #[cfg(feature = "grafeo-store")]
            Self::GrafeoCandidate { store, .. } => store,
        }
    }

    /// 从独占的候选中取走旧账本，避免为一个小改动复制所有未改文件及其边。
    fn take_scan_ledgers(&mut self) -> Option<BTreeMap<String, FileContributionLedger>> {
        match self {
            Self::Redb(graph) => graph.take_scan_ledgers(),
            #[cfg(all(feature = "grafeo-store", test))]
            Self::Grafeo(_) => None,
            #[cfg(feature = "grafeo-store")]
            Self::GrafeoCandidate { store, .. } => store.take_scan_ledgers(),
        }
    }

    /// Route scanner commits through the backend commit protocol.
    ///
    /// Grafeo must not mutate the active database directly: until candidate
    /// staging and the complete side-state manifest are installed, fail closed
    /// before any graph/file-state write. Redb remains the comparison backend.
    fn persist_commit(&mut self, commit: IndexCommit) -> Result<IndexReport> {
        match self {
            Self::Redb(graph) => ProjectIndexer::persist_index(graph, commit),
            #[cfg(all(feature = "grafeo-store", test))]
            Self::Grafeo(_) => Err(anyhow!(
                "GRAPH_COMMIT_UNAVAILABLE: Grafeo scanner requires candidate staging; direct active persist disabled"
            )),
            #[cfg(feature = "grafeo-store")]
            Self::GrafeoCandidate { store, .. } => ProjectIndexer::persist_index(store, commit),
        }
    }

    #[cfg(feature = "grafeo-store")]
    fn requires_generation_manifest(&self) -> bool {
        !matches!(self, Self::Redb(_))
    }

    /// 写完 manifest 后切换生效的一代。
    ///
    /// 按值消费 `self`：候选库必须先关闭、把内容全部落进库文件，指针才能指向它。
    /// 反过来的话，进程在两步之间退出会留下一个「已生效、内容却还在 WAL 里」的库，
    /// 而下一轮的整库复制不带 WAL。
    #[cfg(feature = "grafeo-store")]
    fn publish_generation(
        self,
        commit: IndexCommit,
        ownership_conflicts: &[crate::ownership::OwnershipConflict],
    ) -> Result<()> {
        match self {
            Self::Redb(_) => Ok(()),
            #[cfg(test)]
            Self::Grafeo(_) => Err(anyhow!(
                "GRAPH_COMMIT_UNAVAILABLE: Grafeo publication requires candidate staging"
            )),
            Self::GrafeoCandidate {
                store,
                pointer,
                mut candidate,
                opened_at,
                damage,
                ..
            } => {
                // `commit.checkpoint` 是远端 diff-refresh 的同步水位。本地扫描没有远端
                // 水位，`None` 就是如实的提交内容：manifest 对它同样取摘要，不作为拒绝
                // 激活的理由，也不得为了过闸在这里伪造一个水位。
                let ledgers = store.ownership_ledgers().ok_or_else(|| {
                    anyhow!("GRAPH_COMMIT_UNAVAILABLE: candidate ownership ledger is not enabled")
                })?;
                let ledger_digest =
                    crate::grafeo_generation::grafeo_ownership_ledger_digest(ledgers)
                        .map_err(|err| anyhow!("{err}"))?;
                let persisted_diagnostics = store
                    .load_scanner_diagnostic_entries()
                    .map_err(|err| anyhow!("{err}"))?;
                let binding = store.project_binding().cloned().ok_or_else(|| {
                    anyhow!("GRAPH_PROJECT_BINDING_REQUIRED: missing candidate binding")
                })?;
                let mut manifest_commit = commit;
                manifest_commit.scanner_entries = persisted_diagnostics;
                manifest_commit.scanner_deleted_paths.clear();
                store
                    .close()
                    .map_err(|err| anyhow!("GRAPH_COMMIT_UNAVAILABLE: close candidate: {err}"))?;
                // 断电后指针不能指向一个还没落到磁盘上的文件。
                // Windows 的 FlushFileBuffers 要求可写句柄，不能截断候选。
                std::fs::OpenOptions::new()
                    .write(true)
                    .open(&candidate.path)?
                    .sync_all()?;
                let current = match pointer.read() {
                    // 指针本身就是坏掉的那一个：由这次切换写出新的。
                    Err(crate::grafeo_generation::GenerationError::InvalidPointer(_))
                        if damage.is_some() =>
                    {
                        crate::grafeo_generation::inspect_stored_graph(&pointer)?;
                        None
                    }
                    read => read.map_err(|err| {
                        anyhow!("read active generation before candidate switch: {err}")
                    })?,
                };
                let identity = current.map(|generation| {
                    (
                        generation.generation.saturating_add(1),
                        generation.commit_seq.saturating_add(1),
                    )
                });
                let manifest = crate::grafeo_generation::write_existing_grafeo_manifest(
                    &candidate.path,
                    &manifest_commit,
                    Some(ledger_digest),
                    ownership_conflicts,
                    identity,
                    Some(unix_millis(opened_at)),
                )
                .map_err(|err| anyhow!("{err}"))?;
                let manifest_digest = crate::grafeo_generation::stable_digest(&manifest)
                    .map_err(|err| anyhow!("{err}"))?;
                let next = crate::grafeo_generation::ActiveGeneration::new(
                    manifest.generation,
                    manifest.commit_seq,
                    candidate.name.clone(),
                    manifest_digest,
                );
                pointer.register_owner(&binding)?;
                candidate.activate(&pointer, &next).map_err(|err| {
                    anyhow!(
                        "activate candidate={} pointer={}: {err}",
                        candidate.path.display(),
                        pointer.path().display()
                    )
                })?;
                crate::grafeo_generation::remove_superseded_generations(
                    &pointer,
                    &candidate.path,
                    next.generation,
                );
                Ok(())
            }
        }
    }
}

/// 延迟提交时，当前正在服务查询的图可能领先于磁盘。判脏、引用闭包和失败回退
/// 必须取同一份状态，不能把内存水位与磁盘上的旧贡献混用。
pub(crate) struct PendingScan<'a> {
    pub file_states: &'a HashMap<String, FileState>,
    pub ledgers: &'a BTreeMap<String, FileContributionLedger>,
    pub scanner_entries: Vec<ScannerEntry>,
}

/// 受清单约束的会话镜像。扫描使用同一批字节，写图前确认所有活动文件都已核验。
pub(crate) trait VerifiedMirror: DocumentProvider {
    fn includes(&self, logical_path: &str) -> bool;
    fn complete(&self) -> bool;
    fn confirms_empty(&self, previous: &HashMap<String, FileState>) -> bool;
}

/// 项目索引器
///
/// M39：把 scan_project 拆为可测试的阶段。
pub struct ProjectIndexer;

impl ProjectIndexer {
    /// 阶段 1：递归发现项目目录下全部纳入扫描的文件（[`SCANNED_EXTENSIONS`]），不含脚本
    ///
    /// 仅做本地路径发现，不读取文件内容。
    pub fn discover_files(project_dir: &Path) -> Result<Vec<PathBuf>> {
        Self::discover_sources(project_dir, false).map(|found| found.files)
    }

    /// 会话镜像中未登记的页和表可能是一次中断同步的残留。过滤必须早于构造
    /// 名称目录和引用关系，否则即使没有为它们建节点，其他页面也会指向它们。
    fn scan_inputs(
        project_dir: &Path,
        bound: bool,
        mirror: Option<&dyn VerifiedMirror>,
    ) -> Result<DiscoveredFiles> {
        let mut found = Self::discover_sources(project_dir, bound)?;
        if let Some(mirror) = mirror {
            found
                .files
                .retain(|p| mirror.includes(&logical_path_of(p, project_dir)));
            found.unusable.retain(|f| mirror.includes(&f.logical_path));
        }
        Ok(found)
    }

    pub(crate) fn mirror_files(
        project_dir: &Path,
        mirror: &dyn VerifiedMirror,
        preindexed: Option<&HashMap<String, FileState>>,
    ) -> Result<Vec<PathBuf>> {
        // 兼容只建过本地图、还没有远端清单的会话。只供空轮对账，
        // 仅检查图里已有的文件，不能借此把未登记的镜像文件纳入扫描。
        if let Some(states) = preindexed {
            let mut files = Self::discover_sources(project_dir, true)?.files;
            files.retain(|p| states.contains_key(&logical_path_of(p, project_dir)));
            return Ok(files);
        }
        Ok(Self::scan_inputs(project_dir, true, Some(mirror))?.files)
    }

    /// 发现本次扫描的文件。脚本只有绑定项目的扫描才读：未绑定的扫描按文件增量改图，
    /// 脚本一变，重解析的表会丢掉其他文件指向它的边。
    ///
    /// 不能扫描的文件也只有绑定项目的扫描才挑出来报告；旧图保持原来的行为。
    fn discover_sources(project_dir: &Path, project_bound: bool) -> Result<DiscoveredFiles> {
        let mut found = DiscoveredFiles::default();
        let root = project_dir
            .canonicalize()
            .with_context(|| format!("Failed to resolve {}", project_dir.display()))?;
        Self::collect_files(
            (project_dir, project_dir),
            project_bound,
            &mut vec![root],
            &mut found,
        )?;
        Ok(found)
    }

    /// `outer` 是从扫描根到 `current` 的各级文件夹的真实路径，用来认出指回上级的链接。
    fn collect_files(
        (project_dir, current): (&Path, &Path),
        project_bound: bool,
        outer: &mut Vec<PathBuf>,
        found: &mut DiscoveredFiles,
    ) -> Result<()> {
        // read_dir 的枚举序由文件系统决定（ext4 / APFS / overlayfs 各不相同）。
        // 跨页同名局部实体（如各页的 `model:model2`）按扫描序后写覆盖先写，
        // 序不固定会让建图结果随平台漂移，所以按路径排序后再处理。
        let mut paths = std::fs::read_dir(current)?
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<std::io::Result<Vec<PathBuf>>>()?;
        paths.sort();
        for path in paths {
            // 有损转换会把非法字节与真实的 U+FFFD 映成同一个文件。诊断用带转义的
            // 路径，前置 ./ 使它不会覆盖任何有效的相对路径，文件本身不参与建图。
            let relative = path.strip_prefix(project_dir).unwrap_or(&path);
            let valid_name = relative.to_str().is_some();
            let logical_path = if valid_name {
                logical_path_of(&path, project_dir)
            } else {
                format!("./{relative:?}")
            };
            let mut unusable = |reason: String| {
                if project_bound {
                    found.unusable.push(ParseFailure {
                        logical_path: logical_path.clone(),
                        reason,
                    });
                }
            };
            let metadata = path.metadata();
            if metadata.as_ref().is_ok_and(|meta| meta.is_dir()) {
                let real = path
                    .canonicalize()
                    .with_context(|| format!("Failed to resolve {}", path.display()))?;
                if outer.contains(&real) {
                    // 跟着走会把同一批文件反复扫描，直到系统的链接层数上限
                    unusable("the folder is a link to a folder that contains it".to_string());
                    continue;
                }
                outer.push(real);
                Self::collect_files((project_dir, &path), project_bound, outer, found)?;
                outer.pop();
                continue;
            }
            let is_scanned = path
                .extension()
                .is_some_and(|found| SCANNED_EXTENSIONS.iter().any(|known| found == *known))
                || (project_bound && ScriptKind::from_path(&path.to_string_lossy()).is_some());
            if !is_scanned {
                if has_scanned_extension_in_other_case(&path) {
                    unusable(
                        "the file extension is not in lower case, so the file was not read"
                            .to_string(),
                    );
                }
                continue;
            }
            // read 会等管道的另一端打开，还可能无止境地读设备。普通文件的链接照常跟随；
            // 取不到属性的路径交给后续读取阶段，按原来的方式报告断开的链接。
            if metadata.is_ok_and(|meta| !meta.is_file()) {
                unusable("the path is not a regular file".to_string());
                continue;
            }
            if !valid_name {
                unusable("the file path is not valid Unicode".to_string());
                continue;
            }
            match unusable_name(&logical_path).filter(|_| project_bound) {
                Some(reason) => unusable(reason),
                None => found.files.push(path),
            }
        }
        Ok(())
    }

    /// 阶段 2：对比文件 hash，找出脏文件和已删除文件
    ///
    /// 本阶段读取已发现文件并生成脏文件计划，不负责目录遍历。
    pub fn diff_file_states(
        discovered_files: &[PathBuf],
        prev_states: &HashMap<String, FileState>,
        project_dir: &Path,
        provider: &dyn DocumentProvider,
    ) -> Result<IndexPlan> {
        Self::diff_sources(discovered_files, prev_states, project_dir, provider)
            .map(|(plan, _)| plan)
    }

    /// 首次读取失败也属于这一轮的观测结果，不能让引用者或稍后的解析意外读到新版本。
    fn diff_sources(
        discovered_files: &[PathBuf],
        prev_states: &HashMap<String, FileState>,
        project_dir: &Path,
        provider: &dyn DocumentProvider,
    ) -> Result<(IndexPlan, HashMap<PathBuf, String>)> {
        let mut dirty = Vec::new();
        let mut unreadable = HashMap::new();
        let mut current_paths = HashSet::with_capacity(discovered_files.len());

        let folder = project_folder(project_dir)?;
        for path in discovered_files {
            let rel = logical_path_of(path, project_dir);
            current_paths.insert(rel.clone());
            let content_bytes = match provider.read_bytes(path) {
                Ok(bytes) => bytes,
                Err(error) => {
                    unreadable.insert(path.clone(), format!("{error:#}"));
                    dirty.push((rel, path.clone(), None));
                    continue;
                }
            };
            let file_hash = content_fingerprint(&content_bytes, folder.as_deref());

            match prev_states.get(&rel) {
                Some(state) if state.file_hash == file_hash => {
                    // 文件未变化，跳过后续解析。
                }
                _ => {
                    dirty.push((rel, path.clone(), Some(content_bytes)));
                }
            }
        }

        let mut deleted = Vec::new();
        for (rel, state) in prev_states {
            if !current_paths.contains(rel) {
                deleted.push((rel.clone(), state.node_ids.clone()));
            }
        }

        Ok((
            IndexPlan {
                discovered_count: discovered_files.len(),
                dirty,
                deleted,
            },
            unreadable,
        ))
    }

    /// 阶段 3：解析脏文件内容，返回待写图更新列表
    ///
    /// 该阶段仅负责内容解析，不执行图读写；上游只在内容确认为可解析后再应用更新。
    ///
    /// 便捷包装：丢弃解析失败清单。需要把失败落成诊断的调用点用
    /// [`Self::parse_dirty_files_with_failures`]。
    pub fn parse_dirty_files(
        prev_states: &HashMap<String, FileState>,
        dirty_files: &[DirtyFile],
        project_dir: &Path,
        provider: &dyn DocumentProvider,
    ) -> Result<Vec<ParsedGraphUpdate>> {
        Self::parse_dirty_files_with_failures(prev_states, dirty_files, project_dir, provider, None)
            .map(|(updates, _)| updates)
    }

    /// 阶段 3（M59-B3 完整版）：解析脏文件，同时返回**解析失败**的文件清单。
    ///
    /// 失败的文件不出现在返回的 updates 里，因此后续 apply 既不会删它的旧节点、
    /// 也不会给它写新的 `FileState`——旧图保留、文件保持脏、下轮重试。
    /// 见 [`ParseFailure`]。
    pub fn parse_dirty_files_with_failures(
        prev_states: &HashMap<String, FileState>,
        dirty_files: &[DirtyFile],
        project_dir: &Path,
        provider: &dyn DocumentProvider,
        project_binding: Option<&ProjectBinding>,
    ) -> Result<(Vec<ParsedGraphUpdate>, Vec<ParseFailure>)> {
        if !dirty_files
            .iter()
            .any(|(rel, _, _)| UiKind::from_path(rel).is_some())
        {
            return Self::parse_in_project(
                prev_states,
                dirty_files,
                project_dir,
                provider,
                project_binding,
                None,
            );
        }
        let files = Self::discover_sources(project_dir, project_binding.is_some())?.files;
        let view = ScanSources::new(
            project_dir,
            provider,
            prev_states,
            dirty_files,
            HashMap::new(),
        )?;
        let project = project_context(&files, project_dir, &view, project_binding)?;
        let result = Self::parse_in_project(
            prev_states,
            dirty_files,
            project_dir,
            provider,
            project_binding,
            Some(&project),
        );
        view.check()?;
        result
    }

    /// 调用者持有项目视图，UI 引用与页面、表和脚本记账共用它。
    fn parse_in_project(
        prev_states: &HashMap<String, FileState>,
        dirty_files: &[DirtyFile],
        project_dir: &Path,
        provider: &dyn DocumentProvider,
        project_binding: Option<&ProjectBinding>,
        ui_project: Option<&UiProject<'_>>,
    ) -> Result<(Vec<ParsedGraphUpdate>, Vec<ParseFailure>)> {
        let mut updates = Vec::with_capacity(dirty_files.len());
        let mut failures: Vec<ParseFailure> = Vec::new();
        let folder = project_folder(project_dir)?;
        for (rel, path, staged_bytes) in dirty_files {
            let content = match staged_bytes {
                Some(bytes) => Ok(bytes.clone()),
                None => provider.read_bytes(path),
            };
            let content_bytes = match content {
                Ok(bytes) => bytes,
                // 与内容写坏同样处理：一个文件读不到，不该让整个项目建不成图
                Err(error) if project_binding.is_some() => {
                    failures.push(ParseFailure {
                        logical_path: rel.clone(),
                        reason: format!("{:#}", anyhow::Error::from(error)),
                    });
                    continue;
                }
                Err(error) => return Err(error.into()),
            };

            let (file_hash, mtime, size) = {
                let hash = content_fingerprint(&content_bytes, folder.as_deref());

                let metadata = provider.metadata(path)?;
                let mtime = metadata
                    .modified
                    .unwrap_or(SystemTime::UNIX_EPOCH)
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                (hash, mtime, content_bytes.len() as u64)
            };

            let previous_node_ids = prev_states
                .get(rel)
                .map(|state| state.node_ids.clone())
                .unwrap_or_default();

            let content = if path.extension().map(|e| e == "spg").unwrap_or(false) {
                let source =
                    SourceId::from_local_path(ProjectRef::new("default"), path, Some(project_dir))
                        .with_context(|| format!("Failed to build SourceId for {}", rel))?;
                let parsed = ParsedContent::from_bytes(source, content_bytes);
                let raw_value = parsed
                    .json()
                    .with_context(|| format!("Failed to parse JSON for {}", rel))
                    .and_then(|value| {
                        // 列表或单个值里没有页面；当成空页面收下，等于说这个页面没有内容
                        if project_binding.is_some() && !value.is_object() {
                            anyhow::bail!("{rel} must have a JSON object root");
                        }
                        Ok(value)
                    });
                // 释放解析缓存的强引用，通常可以直接移交 JSON 所有权。
                drop(parsed);
                match raw_value {
                    Ok(value) => ParsedGraphContent::Spg(std::sync::Arc::unwrap_or_clone(value)),
                    // 绑定项目的图里，一个写坏的页面不该让其余页面都建不成
                    Err(err) if project_binding.is_some() => {
                        failures.push(ParseFailure {
                            logical_path: rel.clone(),
                            reason: format!("{err:#}"),
                        });
                        continue;
                    }
                    Err(err) => return Err(err),
                }
            } else if path.extension().map(|e| e == "tbl").unwrap_or(false) {
                // M59-B3：这里是**唯一**能把「读不出来」和「模型不存在」分开的地方。
                // 过了这一关才允许动候选图；`from_utf8_lossy` 会把坏字节抹成 U+FFFD
                // 再一路当成合法内容走下去，所以必须用严格版。
                let text = match String::from_utf8(content_bytes) {
                    Ok(text) => text,
                    Err(err) => {
                        failures.push(ParseFailure {
                            logical_path: rel.clone(),
                            reason: format!("invalid UTF-8: {err}"),
                        });
                        continue;
                    }
                };
                // 先拒绝非对象根，再允许撤销已经成功入图的表定义和字段。
                if let Err(err) = super::tbl::parse_table_metadata(rel, &text) {
                    failures.push(ParseFailure {
                        logical_path: rel.clone(),
                        reason: format!("{err:#}"),
                    });
                    continue;
                }
                ParsedGraphContent::Tbl(text)
            } else if let Some(project) = ui_project
                && UiKind::from_path(rel).is_some()
            {
                // 与 TBL 同样处理：读不出来的文件保留旧图、保持脏，并记诊断
                match crate::ui_sources::parse(project, rel, &content_bytes) {
                    Ok(document) => ParsedGraphContent::Ui(Box::new(document)),
                    Err(err) => {
                        failures.push(ParseFailure {
                            logical_path: rel.clone(),
                            reason: format!("{err:#}"),
                        });
                        continue;
                    }
                }
            } else if let Some(kind) = ScriptKind::from_path(rel) {
                ParsedGraphContent::Script(Box::new(ScriptFile::new(rel, kind, &content_bytes)))
            } else {
                continue;
            };

            updates.push(ParsedGraphUpdate {
                logical_path: rel.clone(),
                physical_path: path.clone(),
                file_hash,
                mtime,
                size,
                previous_node_ids,
                content,
            });
        }

        Ok((updates, failures))
    }

    /// 阶段 4：应用解析后的脏文件更新到图数据库
    ///
    /// 委托 `apply_incremental_changes`（空 deleted），共享同一套批删逻辑。
    pub fn apply_graph_updates(
        graph: &mut dyn GraphWriteStore,
        updates: &[ParsedGraphUpdate],
    ) -> Result<HashMap<String, Vec<String>>> {
        let mut unused_states = HashMap::new();
        Self::apply_incremental_changes(graph, &mut unused_states, updates, &[])
    }

    /// 阶段 5：应用删除操作
    ///
    /// 委托 `apply_incremental_changes`（空 updates），共享同一套批删逻辑。
    pub fn apply_deletions(
        graph: &mut dyn GraphWriteStore,
        new_states: &mut HashMap<String, FileState>,
        deleted: &[DeletedFile],
    ) -> Result<()> {
        Self::apply_incremental_changes(graph, new_states, &[], deleted).map(|_| ())
    }

    /// 阶段 4+5 合并入口：一批解析更新 + 删除记录，每轮 apply 最多一次图批删
    ///
    /// 合并 dirty 文件的 `previous_node_ids` 与 deleted 文件的 node IDs，
    /// 去重后单次 `remove_nodes_by_ids`，再应用所有新增节点并移除已删除
    /// 文件的 file states。indexer 持有的是 `GraphWriteStore` trait 对象，
    /// 批删固定走 trait 层；`GraphDB` inherent 的同名方法不另建批删路径。
    ///
    /// 没有本次扫描的页面集合，所以不检查跨页引用的目标文件是否存在；项目扫描
    /// 用 [`Self::apply_incremental_changes_in_catalog`]。
    pub fn apply_incremental_changes(
        graph: &mut dyn GraphWriteStore,
        new_states: &mut HashMap<String, FileState>,
        updates: &[ParsedGraphUpdate],
        deleted: &[DeletedFile],
    ) -> Result<HashMap<String, Vec<String>>> {
        Self::apply_changes(graph, new_states, updates, deleted, None, &[], true)
    }

    /// 同 [`Self::apply_incremental_changes`]，另给出本次扫描发现的页面集合：
    /// 目标文件不在集合里的跨页引用不建边、不造 Page 节点。`extra_removed` 是不归任何
    /// 文件所有、要随这一批一并删掉的节点（旧版本留下的占位）。
    pub fn apply_incremental_changes_in_catalog(
        graph: &mut dyn GraphWriteStore,
        new_states: &mut HashMap<String, FileState>,
        updates: &[ParsedGraphUpdate],
        deleted: &[DeletedFile],
        catalog: &PageCatalog,
        extra_removed: &[String],
    ) -> Result<HashMap<String, Vec<String>>> {
        Self::apply_changes(
            graph,
            new_states,
            updates,
            deleted,
            Some(catalog),
            extra_removed,
            true,
        )
    }

    /// `apply_incremental_changes` 的实现。`preflight` 决定是否先干跑校验：
    ///
    /// L0 写入校验：Grafeo 逐条提交，批删与真实写入一旦开始就无法回滚；违规若在中途
    /// 才暴露，会留下半份图，而 FileState 没更新、重试清不干净（例如修复后产出的节点变少，
    /// 失败那次的残留节点永远不会被清掉）。所以默认先把整批经 [`SchemaGuard`] 写进
    /// [`DryRunSink`] 干跑，全部通过才批删并真实写入；违规时图与 FileState 原样不动。
    /// 干跑要把每个文件多处理一遍，全量扫描时约多 14% 耗时，所以对「空图上的首次全量扫描」
    /// 由调用方传 `false`、改用失败后清空整张图的补偿（见 `scan_store_body`）。
    fn apply_changes(
        graph: &mut dyn GraphWriteStore,
        new_states: &mut HashMap<String, FileState>,
        updates: &[ParsedGraphUpdate],
        deleted: &[DeletedFile],
        catalog: Option<&PageCatalog>,
        extra_removed: &[String],
        preflight: bool,
    ) -> Result<HashMap<String, Vec<String>>> {
        let merged_removed = merge_removed_node_ids(
            updates
                .iter()
                .map(|update| update.previous_node_ids.as_slice())
                .chain(deleted.iter().map(|(_, node_ids)| node_ids.as_slice()))
                .chain(std::iter::once(extra_removed)),
        );
        if preflight {
            Self::preflight_schema(&*graph, updates, &merged_removed, catalog)?;
        }
        if !merged_removed.is_empty() {
            graph.remove_nodes_by_ids(&merged_removed)?;
        }

        let mut touched_nodes = HashMap::new();
        for update in updates {
            let node_ids = match &update.content {
                ParsedGraphContent::Spg(value) => process_spg_file_in_catalog(
                    graph,
                    &update.logical_path,
                    value.clone(),
                    crate::scanner::spg::PageIdentityMode::LegacyGlobal,
                    crate::graph_schema::schema(),
                    catalog,
                )?,
                ParsedGraphContent::Tbl(content) => {
                    process_tbl_file_from_string(graph, &update.logical_path, content)?
                }
                ParsedGraphContent::Ui(document) => process_ui_document(graph, document)?,
                ParsedGraphContent::Script(script) => process_script_file(graph, script)?,
            };
            touched_nodes.insert(update.logical_path.clone(), node_ids);
        }

        for (rel, _) in deleted {
            new_states.remove(rel);
        }

        Ok(touched_nodes)
    }

    /// 写入前干跑：把本批每个文件经 [`SchemaGuard`] 写进 [`DryRunSink`]，查出全部违规。
    ///
    /// 只读真实存储（`node_type_of`），不做任何写入，所以违规时图与 FileState 原样不动、
    /// 文件保持脏。每个文件至多报它的第一处违规；多个文件违规时合并成一条
    /// `GraphStoreError::SchemaViolation`（每条自带源文件、节点或边、原因）。
    /// 非校验类错误（解析失败等，真实写入同样会遇到）按原样立即返回，同样发生在改动之前。
    fn preflight_schema(
        graph: &dyn GraphWriteStore,
        updates: &[ParsedGraphUpdate],
        removed: &[String],
        catalog: Option<&PageCatalog>,
    ) -> Result<()> {
        if updates.is_empty() {
            return Ok(());
        }
        let removed: HashSet<&str> = removed.iter().map(String::as_str).collect();
        let mut sink = DryRunSink::new(graph, &removed);
        let mut violations: Vec<String> = Vec::new();
        for update in updates {
            let result = match &update.content {
                ParsedGraphContent::Spg(value) => process_spg_file_in_catalog(
                    &mut sink,
                    &update.logical_path,
                    value.clone(),
                    crate::scanner::spg::PageIdentityMode::LegacyGlobal,
                    crate::graph_schema::schema(),
                    catalog,
                ),
                ParsedGraphContent::Tbl(content) => {
                    process_tbl_file_from_string(&mut sink, &update.logical_path, content)
                }
                ParsedGraphContent::Ui(document) => process_ui_document(&mut sink, document),
                ParsedGraphContent::Script(script) => process_script_file(&mut sink, script),
            };
            let Err(error) = result else { continue };
            match error
                .chain()
                .find_map(|cause| cause.downcast_ref::<GraphStoreError>())
            {
                Some(GraphStoreError::SchemaViolation { message }) => {
                    violations.push(message.clone());
                }
                _ => return Err(error),
            }
        }
        if violations.is_empty() {
            return Ok(());
        }
        Err(anyhow::Error::new(GraphStoreError::SchemaViolation {
            message: violations.join("\n"),
        })
        .context("写入校验未通过：图与文件状态未改动，相关文件保持待扫描"))
    }

    /// 空图上的首次扫描失败后的补偿：扫描开始时图是空的，所以清空全部项目节点（连带其边）
    /// 就恰好回到扫描前；FileState 在提交前从未写入，文件保持待扫描。
    /// 清空本身失败时，把两个错误都带上，不假装已回滚。
    fn rollback_fresh_graph(store: &mut dyn IndexScanStore, error: anyhow::Error) -> anyhow::Error {
        let node_ids: GraphStoreResult<Vec<String>> = store
            .iter_nodes()
            .map(|nodes| nodes.map(|node| node.id).collect());
        match node_ids.and_then(|ids| store.remove_nodes_by_ids(&ids)) {
            Ok(()) => error.context("扫描失败：空图上的首次扫描已回滚，图保持为空"),
            Err(rollback) => error.context(format!(
                "扫描失败，且回滚清空失败（图可能残留部分写入）：{rollback}"
            )),
        }
    }

    /// 阶段 6：持久化索引结果
    pub fn persist_index(
        graph: &mut dyn IndexStateStore,
        commit: IndexCommit,
    ) -> Result<IndexReport> {
        IndexStateStore::persist_index(graph, commit)
            .map_err(|e| anyhow!("persist_index failed: {}", e))
    }

    /// 全量索引入口（替代 scan_project）。
    ///
    /// 未传入项目绑定时保持旧低层兼容路径；启用 M59-2 ownership 的调用方
    /// 必须使用 [`Self::scan_for_project`]，避免把 machine-specific 路径当身份。
    pub fn scan(project_dir: &Path, db_path: &Path) -> Result<IndexReport> {
        Self::scan_with_diagnostics(project_dir, db_path).map(|with| with.report)
    }

    /// 按稳定项目绑定执行一次索引，并在扫描前校验 ownership schema。
    pub fn scan_for_project(
        project_dir: &Path,
        db_path: &Path,
        project_binding: &ProjectBinding,
    ) -> Result<IndexReport> {
        Self::scan_with_diagnostics_for_project(project_dir, db_path, project_binding)
            .map(|with| with.report)
    }

    /// M58.3 PR1 refix（F2）：合并 redb 中的 per-file scanner 诊断计数 entry，
    /// 产出全库口径的信封诊断。
    ///
    /// 按 key（文件 logical_path）字典序合并（确定性），样例取「首个非空胜出」；
    /// 供构建报告出口与 runtime 加载诊断共用，同一 code 只经此一处进入 runtime。
    pub fn merge_scanner_diagnostic_entries(
        entries: &[(String, Vec<u8>)],
    ) -> Result<Vec<crate::output::Diagnostic>> {
        let mut sorted: Vec<&(String, Vec<u8>)> = entries.iter().collect();
        sorted.sort_by(|a, b| a.0.cmp(&b.0));
        let mut acc = crate::scanner::spg::ScanDiagnostics::default();
        for (path, bytes) in sorted {
            let file_counts: FileScanDiagnostics =
                serde_json::from_slice(bytes).with_context(|| {
                    format!("Failed to decode scanner diagnostics entry for {path}")
                })?;
            acc.merge(&file_counts.into_scan());
        }
        Ok(acc.to_diagnostics())
    }

    /// 合并 per-file scanner 诊断 entry 的**逐次记录**（不聚合）。
    ///
    /// 按文件 logical_path 字典序、文件内按出现顺序，输出确定。聚合信封请用
    /// [`Self::merge_scanner_diagnostic_entries`]。旧版本写入的 entry 没有逐次记录，
    /// 其路径列入 `legacy_files` 而不是静默当作「没有诊断」。
    pub fn merge_scanner_occurrence_entries(
        entries: &[(String, Vec<u8>)],
    ) -> Result<ScannerOccurrenceReport> {
        let mut sorted: Vec<&(String, Vec<u8>)> = entries.iter().collect();
        sorted.sort_by(|a, b| a.0.cmp(&b.0));
        let mut report = ScannerOccurrenceReport::default();
        for (path, bytes) in sorted {
            let file: FileScanDiagnostics = serde_json::from_slice(bytes).with_context(|| {
                format!("Failed to decode scanner diagnostics entry for {path}")
            })?;
            if file.lacks_occurrences() {
                report.legacy_files.push(path.clone());
            }
            report.occurrences.extend(file.occurrences);
        }
        Ok(report)
    }

    /// 全量索引并返回扫描诊断（未识别容器键 / 重复组件 id 的跨文件聚合）。
    pub fn scan_with_diagnostics(
        project_dir: &Path,
        db_path: &Path,
    ) -> Result<crate::scanner::IndexReportWithDiagnostics> {
        Self::scan_with_diagnostics_internal(project_dir, db_path, None, false, None)
    }

    /// 按稳定项目绑定执行 ownership 扫描，绑定与来源账本在同一入口启用。
    pub fn scan_with_diagnostics_for_project(
        project_dir: &Path,
        db_path: &Path,
        project_binding: &ProjectBinding,
    ) -> Result<crate::scanner::IndexReportWithDiagnostics> {
        Self::scan_with_diagnostics_internal(
            project_dir,
            db_path,
            Some(project_binding),
            true,
            None,
        )
    }

    /// 全量和局部同步在入库前核对镜像。返回成功后，调用方再确认可重用的文件版本。
    pub(crate) fn scan_mirror(
        project_dir: &Path,
        db_path: &Path,
        project_binding: &ProjectBinding,
        mirror: &dyn VerifiedMirror,
    ) -> Result<crate::scanner::IndexReportWithDiagnostics> {
        Self::scan_with_diagnostics_internal(
            project_dir,
            db_path,
            Some(project_binding),
            true,
            Some(mirror),
        )
    }

    fn scan_with_diagnostics_internal(
        project_dir: &Path,
        db_path: &Path,
        project_binding: Option<&ProjectBinding>,
        ownership_enabled: bool,
        mirror: Option<&dyn VerifiedMirror>,
    ) -> Result<crate::scanner::IndexReportWithDiagnostics> {
        // M59-3 C2：`.grafeo` 扩展名显式选择 Grafeo 直写后端。
        if crate::graph_store::is_grafeo_db_path(db_path) {
            #[cfg(feature = "grafeo-store")]
            {
                // M59 S2 P2-2：ownership 扫描已接线。入口按 (绑定, ownership)
                // 分两路，**不是**三路：
                // - 带绑定：无论是否启用 ownership 都走 `open_with_ownership`
                //   ——它是唯一会校验 marker 与绑定、并给句柄装上账本的入口；
                // - 无绑定 + 未启用 ownership：走未绑定 `open`，其未绑定拒载闸
                //   会挡住已绑定库，普通扫描进不来别人的项目库；
                // - 无绑定 + 启用 ownership：拒绝（见下，账本无从校验归属）。
                // `(Some(binding), false)` 是与 redb 侧的**已知差异**：redb 那条
                // 组合按字面走「有绑定但不启用账本」，而 grafeo 只有
                // `open_with_ownership` 会校验绑定，走未绑定 `open` 会被自己的
                // 拒载闸挡下。这条组合在 grafeo 上显式拒绝：允许它会写出一个
                // 「4 个 marker 齐备却不带账本」的库，打开方式与库语义直接错配。
                // 锁定逻辑库而非候选。两个构建若各自基于同一旧代开始，迟到的旧结果
                // 可能覆盖已发布的新图。读者仍可打开上一个完整版本，不参与构建锁。
                let pointer = crate::grafeo_generation::ActivePointer::for_database(db_path);
                if let Some(parent) = pointer.path().parent() {
                    std::fs::create_dir_all(parent)?;
                }
                let _writer =
                    crate::graph_redb::acquire_lock_file(&pointer.path().with_extension("lock"))
                        .map_err(|err| anyhow!("GRAPH_DB_LOCKED: {err:#}"))?;
                if let (Some(binding), true, None) = (project_binding, ownership_enabled, mirror) {
                    if let Some(report) =
                        Self::unchanged_grafeo_report(project_dir, db_path, binding)?
                    {
                        pointer.register_owner(binding)?;
                        return Ok(report);
                    }
                }
                let backend = ScanBackend::open_grafeo_candidate(
                    db_path,
                    project_binding,
                    ownership_enabled,
                )?;
                let rebuilt = backend.damage().map(rebuilt_after_damage);
                let mut report = Self::scan_store_body(
                    backend,
                    project_dir,
                    project_binding.filter(|_| ownership_enabled),
                    mirror,
                )?;
                report.diagnostics.extend(rebuilt);
                return Ok(report);
            }
            #[cfg(not(feature = "grafeo-store"))]
            anyhow::bail!(
                "GRAPH_BACKEND_UNSUPPORTED: 本构建未启用 grafeo-store，无法打开 .grafeo 图库"
            );
        }
        let backend = ScanBackend::Redb(match (project_binding, ownership_enabled) {
            (Some(binding), true) => GraphDB::open_with_ownership(db_path, binding)?,
            (Some(binding), false) => GraphDB::open_for_project(db_path, binding)?,
            (None, false) => GraphDB::open(db_path)?,
            (None, true) => anyhow::bail!(
                "GRAPH_PROJECT_BINDING_REQUIRED: ownership scanning requires a project binding"
            ),
        });
        Self::scan_store_body(
            backend,
            project_dir,
            project_binding.filter(|_| ownership_enabled),
            mirror,
        )
    }

    /// 共享扫描编排体：diff → 解析 → apply → commit → 诊断聚合。
    ///
    /// 两个后端、两条 apply 语义都在这里，没有「后端分支 + 语义分支」的交叉
    /// 组合：ownership 路径（账本全量重建）与非 ownership 路径（按脏文件增量
    /// 删除/重写）各自成块，块内只依赖 trait 对象。
    ///
    /// ownership 路径的两个不变式（与 redb 时代一致）：
    /// 1. **全量由账本重建**（`delta = None`）：`rebuild_graph_from_ledgers`
    ///    先清空整图再重新派生，所以不需要（也不能）携带 M56 增量快照。
    /// 2. **跳过 `legacy_ghost_stubs` 与 `orphan_param_ids`**：这两者是「旧语义
    ///    版本留下的占位、以及页面删除后没有主人的 link 参数」的补清逻辑，
    ///    判据都建立在「当前图里残留了什么」之上。账本路径的图每轮都被整张
    ///    扔掉重来，残留根本留不下来；反过来，在这条路径上跑它们会把账本刚
    ///    派生出的合法节点当成幽灵删掉（它们看起来同样是「有边但文件不在」），
    ///    立刻与下一轮重建互相打架。
    fn scan_store_body(
        mut backend: ScanBackend,
        project_dir: &Path,
        project_binding: Option<&ProjectBinding>,
        mirror: Option<&dyn VerifiedMirror>,
    ) -> Result<crate::scanner::IndexReportWithDiagnostics> {
        let ownership_enabled = project_binding.is_some();
        let prev_states = backend.store().load_file_states()?;

        let DiscoveredFiles { files, unusable } =
            Self::scan_inputs(project_dir, ownership_enabled, mirror)?;
        // 目录写错、没挂载上时一个文件也找不到；照「全部删除」处理会清空整张图还报成功
        if project_binding.is_some() && files.is_empty() {
            if let Some(damage) = backend.damage() {
                anyhow::bail!(
                    "GRAPH_PROJECT_EMPTY: the stored graph is damaged ({damage}), and no metadata files were found in {} to rebuild it from. Check --project-dir",
                    project_dir.display()
                );
            }
        }
        if project_binding.is_some()
            && files.is_empty()
            && !prev_states.is_empty()
            && !mirror.is_some_and(|source| source.confirms_empty(&prev_states))
        {
            anyhow::bail!(
                "GRAPH_PROJECT_EMPTY: no metadata files were found in {}, but the graph holds {} files. The graph was left as it is. Check --project-dir; to start over from an empty project, delete the graph database first",
                project_dir.display(),
                prev_states.len()
            );
        }
        let provider: &dyn DocumentProvider = match mirror {
            Some(source) => source,
            None => &LocalStorageProvider,
        };
        let (mut plan, unreadable) =
            Self::diff_sources(&files, &prev_states, project_dir, provider)?;
        anyhow::ensure!(
            mirror.is_none_or(|source| source.complete()),
            "DIFF_REFRESH_MIRROR_CHANGED: missing or mismatched session source"
        );

        let discovered: HashSet<String> = files
            .iter()
            .map(|path| logical_path_of(path, project_dir))
            .collect();
        let catalog = page_catalog_of(&discovered);
        let scanner_entries_before = backend
            .store()
            .load_scanner_diagnostic_entries()
            .map_err(|err| anyhow!("{err}"))?;
        // 目标页面出现、消失或被改写时，未改动的引用者也要重解析（见函数文档）。
        extend_dirty_with_referrers(
            &mut plan,
            &scanner_entries_before,
            &files,
            project_dir,
            &discovered,
            ownership_enabled,
        );
        // 旧语义版本留下的无文件 Page 占位：升级后的第一次扫描一并清掉。
        // ownership 路径由账本整体重建，不会留占位。
        let legacy_ghost_stubs = if ownership_enabled {
            Vec::new()
        } else {
            legacy_ghost_stub_ids(backend.store(), &prev_states, &discovered)?
        };

        // M59 codex 复审返修：与当前文件集对账，找出既有覆盖机制够不着的陈旧诊断
        // （孤儿 entry / 内容已复原但警告仍在）。见 `stale_scanner_diagnostic_paths`。
        // 不能扫描的文件不在 `discovered` 里，但它们的诊断不是孤儿。
        let with_entries = paths_with_entries(&discovered, &unusable);
        let stale_diagnostic_paths = stale_scanner_diagnostic_paths(
            &scanner_entries_before,
            &with_entries,
            &prev_states,
            &plan.dirty,
        );
        let wants_delta = backend.store().wants_index_delta();

        let mut new_states = prev_states.clone();

        // 只有陈旧诊断要清时也得进这个分支：否则清理提交永远没有机会发生。
        if !plan.dirty.is_empty()
            || !plan.deleted.is_empty()
            || !stale_diagnostic_paths.is_empty()
            || !legacy_ghost_stubs.is_empty()
            || has_new_unusable(&unusable, &scanner_entries_before)
        {
            let FileContributions {
                updates,
                ledgers: contributions,
                failures: parse_failures,
                scanner_entries,
            } = ScanSources::new(project_dir, provider, &prev_states, &plan.dirty, unreadable)?
                .contributions(
                    &files,
                    unusable,
                    project_binding,
                    &catalog,
                    &scanner_entries_before,
                )?;
            let mut ownership_conflicts: Vec<crate::ownership::OwnershipConflict> = Vec::new();
            // ownership 分支先于非 ownership 分支独立成块，因为它与后者的重建
            // 语义不同：账本路径是「清空整图 → 由全部账本重新派生」，非账本路径
            // 是「按脏文件增量删除 + 重写」。两条路径都在同一个后端句柄上跑，
            // redb / grafeo 共用这里的分支（M59 S2 P2-2 之前只能走 redb）。
            let ownership_applied = if ownership_enabled {
                // `ownership_enabled == true` 时账本是**必需**的：拿到 `None`
                // 说明句柄的 ownership 状态与调用方判断不一致（句柄被降级、
                // 或换成了不带账本的后端）。此时若按 `unwrap_or_default()`
                // 当成空账本往下走，本轮的「全量重建」会拿一份空账本把整张图
                // 派生为空——静默清库。宁可显式报错。
                let ledgers = backend
                    .take_scan_ledgers()
                    .ok_or_else(|| {
                        anyhow!(
                            "GRAPH_OWNERSHIP_SCHEMA_STALE: ownership 扫描要求句柄持有来源账本，但当前后端未启用 ownership"
                        )
                    })?;
                let (parsed_nodes, conflicts) = apply_ownership_changes(
                    backend.store(),
                    ledgers,
                    contributions,
                    &updates,
                    &unreadable_sources(&parse_failures, &discovered),
                    &plan.deleted,
                    &mut new_states,
                )?;
                ownership_conflicts = conflicts;
                for (logical_path, _) in &plan.deleted {
                    new_states.remove(logical_path);
                }
                // 账本已整体重建：本轮没有 M56 delta（边上没有增量快照可言），
                // 也不需要 legacy 幽灵占位 / 孤儿参数的补清——见下方注释。
                Some((parsed_nodes, Vec::new(), Vec::new()))
            } else {
                None
            };
            let (parsed_nodes, removed_edge_keys, dirty_edges) = match ownership_applied {
                Some(outcome) => outcome,
                None => {
                    let store = backend.store();
                    // M56：apply 前收集被删节点的 incident edge keys
                    //（persist 只消费 delta；grafeo 等不消费 delta 的后端直接跳过）
                    let merged_removed = merge_removed_node_ids(
                        updates
                            .iter()
                            .map(|update| update.previous_node_ids.as_slice())
                            .chain(plan.deleted.iter().map(|(_, node_ids)| node_ids.as_slice()))
                            .chain(std::iter::once(legacy_ghost_stubs.as_slice())),
                    );
                    let link_params = outgoing_link_param_targets(&*store, &merged_removed)?;
                    let removed_edge_keys = if wants_delta {
                        collect_incident_edge_keys(&*store, &merged_removed)
                    } else {
                        Vec::new()
                    };
                    // L0：空图上的首次全量扫描没有旧内容可保护，不干跑（省掉每个文件
                    // 多处理一遍的耗时），失败后把整张图清回空；其余情形先干跑再写。
                    let fresh =
                        prev_states.is_empty() && store.node_count().is_ok_and(|count| count == 0);
                    // M54：dirty previous IDs 与 deleted IDs 合并去重后只做一次图批删
                    let parsed_nodes = match Self::apply_changes(
                        &mut *store,
                        &mut new_states,
                        &updates,
                        &plan.deleted,
                        Some(&catalog),
                        &legacy_ghost_stubs,
                        !fresh,
                    ) {
                        Ok(parsed_nodes) => parsed_nodes,
                        Err(error) if fresh => {
                            return Err(Self::rollback_fresh_graph(store, error));
                        }
                        Err(error) => return Err(error),
                    };
                    remove_unreferenced_link_params(&mut *store, link_params)?;
                    // 页面被删后，它名下的 link 参数节点没有主人，这里补清。
                    if plan.deleted.iter().any(|(rel, _)| rel.ends_with(".spg")) {
                        let orphans = orphan_param_ids(&*store, &discovered)?;
                        if !orphans.is_empty() {
                            store.remove_nodes_by_ids(&orphans)?;
                        }
                    }
                    // M56：apply 后收集新增/变更节点的 incident edges
                    let new_node_ids: Vec<String> = parsed_nodes
                        .values()
                        .flat_map(|node_ids| node_ids.iter().cloned())
                        .collect();
                    let dirty_edges = if wants_delta {
                        collect_incident_edges(&*store, &new_node_ids)
                    } else {
                        Vec::new()
                    };
                    (parsed_nodes, removed_edge_keys, dirty_edges)
                }
            };

            let changed_file_states: Vec<String> = updates
                .iter()
                .map(|update| update.logical_path.clone())
                .collect();
            let removed_file_paths: Vec<String> =
                plan.deleted.iter().map(|(rel, _)| rel.clone()).collect();

            for update in updates {
                let logical_path = update.logical_path.clone();
                let node_ids = parsed_nodes
                    .get(logical_path.as_str())
                    .cloned()
                    .unwrap_or_default();
                new_states.insert(
                    logical_path.clone(),
                    FileState {
                        file_path: logical_path,
                        file_hash: update.file_hash,
                        mtime: update.mtime,
                        size: update.size,
                        node_ids,
                    },
                );
            }

            // M58.3 复核返修：本轮删除文件的 logical_path 随 commit 载荷落库，
            // 同事务移除其 scanner 诊断 entry；
            // M59 codex 复审返修：对账出的陈旧路径一并移除。
            let scanner_deleted_paths = merge_scanner_deleted_paths(
                &plan.deleted,
                &stale_diagnostic_paths,
                &scanner_entries,
            );
            let commit = IndexCommit {
                file_states: new_states,
                dirty_nodes: backend.store().pending_dirty_nodes(),
                deleted_nodes: backend.store().pending_removed_nodes(),
                checkpoint: None,
                // M56：初始全量构建（无 prev states）走显式 full rebuild 路径
                //（v2 置 Current）；增量提交走 delta 路径（v2 置 Stale）；
                // 直写后端（grafeo）没有影子层，不携带 delta。
                delta: if prev_states.is_empty() || ownership_enabled || !wants_delta {
                    None
                } else {
                    Some(crate::graph_store::IndexDelta {
                        dirty_edges,
                        removed_edge_keys,
                        changed_file_states,
                        removed_file_paths,
                    })
                },
                scanner_entries,
                scanner_deleted_paths,
            };
            let mut report = backend.persist_commit(commit.clone())?;
            // M58.3 复核返修：per-file 诊断计数已随 commit 同事务落库
            //（脏文件覆盖 entry，删除文件移除 entry），persist 成功后重新
            // load 合并全量——报告 envelope 反映全库口径，而非仅本轮脏文件。
            let scanner_diagnostics = Self::merge_scanner_diagnostic_entries(
                &backend
                    .store()
                    .load_scanner_diagnostic_entries()
                    .map_err(|err| anyhow!("{err}"))?,
            )?;
            let mut diagnostics = scanner_diagnostics;
            diagnostics.extend(ownership_conflict_diagnostics(&ownership_conflicts));
            // M58.3 PR1 refix（F6）：IndexReport 统一为文件口径。
            // store 层 persist_index 只能从 commit 拿到节点数（dirty_nodes/
            // deleted_nodes），文件数只有 diff 阶段的 plan 知道，因此在报告
            // 出口层覆盖，与下方 no-op 路径口径一致。
            report.indexed = plan.discovered_count;
            report.dirty = plan.dirty.len();
            report.deleted = plan.deleted.len();
            report.unchanged = plan.discovered_count.saturating_sub(plan.dirty.len());
            let node_count = backend.store().node_count().map_err(|e| anyhow!("{e}"))?;
            let edge_count = backend.store().edge_count().map_err(|e| anyhow!("{e}"))?;
            #[cfg(feature = "grafeo-store")]
            if backend.requires_generation_manifest() {
                backend.publish_generation(commit, &ownership_conflicts)?;
            }
            return Ok(crate::scanner::IndexReportWithDiagnostics {
                report,
                diagnostics,
                parse_failures,
                node_count,
                edge_count,
            });
        }

        // no-op 轮也要如实报告当前账本状态中仍然存在的来源冲突。
        // 冲突是**持久状态**（随账本落库），不会因为这一轮没有文件变化而消失；
        // 只报「本轮重建产出的冲突」会让重启后的第一轮 no-op 扫描把冲突丢掉。
        // M59 S2 P2-2：`ownership_ledgers()` 在两个后端上同名同义，这里只读借用
        // 一次——`ledger_definition_conflicts` 只算不写，整表 `cloned()` 是纯浪费。
        let store = backend.store();
        let conflicts = if ownership_enabled {
            let ledgers = store.ownership_ledgers().ok_or_else(|| {
                anyhow!(
                    "GRAPH_OWNERSHIP_SCHEMA_STALE: ownership 扫描要求句柄持有来源账本，但当前后端未启用 ownership"
                )
            })?;
            crate::ownership::ledger_definition_conflicts(ledgers)
        } else {
            Vec::new()
        };
        let scanner_entries = store
            .load_scanner_diagnostic_entries()
            .map_err(|err| anyhow!("{err}"))?;
        let report = Self::unchanged_report(
            plan.discovered_count,
            &scanner_entries,
            &conflicts,
            (
                store.node_count().map_err(|e| anyhow!("{e}"))?,
                store.edge_count().map_err(|e| anyhow!("{e}"))?,
            ),
        )?;
        #[cfg(feature = "grafeo-store")]
        if backend.unregistered() {
            let commit = IndexCommit {
                file_states: prev_states,
                dirty_nodes: Vec::new(),
                deleted_nodes: Vec::new(),
                checkpoint: None,
                delta: None,
                scanner_entries,
                scanner_deleted_paths: Vec::new(),
            };
            backend.publish_generation(commit, &conflicts)?;
        }
        Ok(report)
    }

    /// 没有文件变化时的报告。诊断来自已落库的记录，不会随无变更构建消失（M58.3 F2）。
    fn unchanged_report(
        discovered_count: usize,
        scanner_entries: &[(String, Vec<u8>)],
        conflicts: &[crate::ownership::OwnershipConflict],
        (node_count, edge_count): (usize, usize),
    ) -> Result<crate::scanner::IndexReportWithDiagnostics> {
        let mut diagnostics = Self::merge_scanner_diagnostic_entries(scanner_entries)?;
        diagnostics.extend(ownership_conflict_diagnostics(conflicts));
        Ok(crate::scanner::IndexReportWithDiagnostics {
            report: IndexReport {
                indexed: discovered_count,
                unchanged: discovered_count,
                dirty: 0,
                deleted: 0,
            },
            diagnostics,
            parse_failures: Vec::new(),
            node_count,
            edge_count,
        })
    }

    #[cfg(feature = "grafeo-store")]
    fn content_fingerprints(
        files: &[PathBuf],
        project_dir: &Path,
    ) -> Result<HashMap<String, String>> {
        let folder = project_folder(project_dir)?;
        let fingerprint = |path: &PathBuf| {
            let content = LocalStorageProvider.read_bytes(path)?;
            Ok((
                logical_path_of(path, project_dir),
                content_fingerprint(&content, folder.as_deref()),
            ))
        };
        files.iter().map(fingerprint).collect()
    }

    /// 当前生效的图是否由 `project_dir` 现在的内容建成。
    ///
    /// 工作树可能被替换为更早创建的副本。即便路径相同、时间都早于建图，
    /// 也不能据此确认内容相同。与无变化构建复用带扫描语义版本的内容指纹。
    #[cfg(feature = "grafeo-store")]
    pub fn is_graph_current(project_dir: &Path, db_path: &Path) -> Result<bool> {
        Ok(Self::matching_snapshot(project_dir, db_path, None)?.is_some())
    }

    /// 查询开始后可能发布新图。只有实际读取的那一代仍生效时，才能用它的清单确认结果。
    #[cfg(feature = "grafeo-store")]
    pub fn is_query_current(
        project_dir: &Path,
        db_path: &Path,
        reader: &crate::graph_grafeo::GrafeoQueryReader,
    ) -> Result<bool> {
        Ok(Self::matching_snapshot(project_dir, db_path, Some(&reader.candidate))?.is_some())
    }

    /// 查询与无变化构建共用同一代、同一组源文件的核对规则。
    #[cfg(feature = "grafeo-store")]
    fn matching_snapshot(
        project_dir: &Path,
        db_path: &Path,
        expected: Option<&Path>,
    ) -> Result<Option<(PathBuf, HashMap<String, String>)>> {
        use crate::grafeo_generation::{
            ActivePointer, active_candidate_with_manifest, source_files_digest,
        };
        let pointer = ActivePointer::for_database(db_path);
        let (candidate, manifest) =
            active_candidate_with_manifest(&pointer).map_err(|err| anyhow!("{err}"))?;
        // 有 WAL 时引擎可能回放清单未覆盖的写入。
        if expected.is_some_and(|path| path != candidate)
            || manifest.source_files_digest.is_none()
            || crate::graph_grafeo::wal_path(&candidate).exists()
        {
            return Ok(None);
        }
        let DiscoveredFiles { files, unusable } = Self::discover_sources(project_dir, true)?;
        if !unusable.is_empty() {
            return Ok(None);
        }
        let current = Self::content_fingerprints(&files, project_dir)?;
        let digest = source_files_digest(
            current
                .iter()
                .map(|(path, hash)| (path.as_str(), hash.as_str())),
        )
        .map_err(|err| anyhow!("{err}"))?;
        // 读取源文件期间可能已发生切换，不能用旧代清单给刚结束的查询背书。
        if manifest.source_files_digest != Some(digest)
            || pointer.resolve_candidate()?.as_ref() != Some(&candidate)
        {
            return Ok(None);
        }
        Ok(Some((candidate, current)))
    }

    /// 自上次构建以来没有文件变过时，只读打开图库直接给出报告；否则返回 `None`。
    ///
    /// 完整流程要先复制图库、还原全部账本，丢弃时引擎还会把副本整个重写一遍。
    ///
    /// 这里任何一步读不出来都返回 `None` 而不报错：完整流程会再读同样的文件，由它给出
    /// 正式的错误，两条路径不各报一套。
    #[cfg(feature = "grafeo-store")]
    fn unchanged_grafeo_report(
        project_dir: &Path,
        db_path: &Path,
        project_binding: &ProjectBinding,
    ) -> Result<Option<crate::scanner::IndexReportWithDiagnostics>> {
        let Ok(Some((candidate, current))) = Self::matching_snapshot(project_dir, db_path, None)
        else {
            return Ok(None);
        };
        let Ok(reader) =
            crate::graph_grafeo::GrafeoQueryReader::open_active(db_path, Some(project_binding))
        else {
            return Ok(None);
        };
        if reader.candidate != candidate {
            return Ok(None);
        }
        let Ok(Some(state)) = reader.build_state() else {
            return Ok(None);
        };
        // 摘要只是快速筛选，是否真的没有变化以库里的记录为准。
        let same_files = state.file_states.len() == current.len()
            && state
                .file_states
                .iter()
                .all(|(path, saved)| current.get(path) == Some(&saved.file_hash));
        let discovered: HashSet<String> = current.into_keys().collect();
        let stale_diagnostics = stale_scanner_diagnostic_paths(
            &state.scanner_entries,
            &discovered,
            &state.file_states,
            &[],
        );
        if !same_files || !stale_diagnostics.is_empty() {
            return Ok(None);
        }
        // 引擎只校验读到的部分；说「没有变化」之前要确认整个文件都没坏。
        if !matches!(
            crate::grafeo_generation::inspect_stored_graph(
                &crate::grafeo_generation::ActivePointer::for_database(db_path)
            ),
            Ok(crate::grafeo_generation::StoredGraph::Published { path, verified: true }) if path == candidate
        ) {
            return Ok(None);
        }
        Self::unchanged_report(
            discovered.len(),
            &state.scanner_entries,
            &state.conflicts,
            (state.node_count, state.edge_count),
        )
        .map(Some)
    }

    /// M54：候选准备入口 — 打开候选 GraphDB、完成 diff/parse/apply、
    /// 构造 commit，但不调用 `persist_index`（不写盘）。
    ///
    /// 与 `scan` 复用同一套阶段函数；graphdb 文件在 prepare 前后保持不变，
    /// 由调用方决定何时把 `commit`（可附加 diff-refresh checkpoint）落盘。
    /// M58.3 PR2：per-file scanner 诊断 entries 与删除路径随返回值透传；
    /// M58.3 复核返修：调用方须先把它们挂到 commit 的 scanner 载荷上
    /// （可与 pending 累积合并），再 persist，保证与图同事务落库。
    pub fn prepare(project_dir: &Path, db_path: &Path) -> Result<PreparedIndexUpdate> {
        Self::prepare_internal(project_dir, db_path, None, None, None)
    }

    /// 按稳定项目绑定准备 ownership 候选图，供 session/diff-refresh 生产路径使用。
    pub fn prepare_for_project(
        project_dir: &Path,
        db_path: &Path,
        project_binding: &ProjectBinding,
    ) -> Result<PreparedIndexUpdate> {
        Self::prepare_internal(project_dir, db_path, Some(project_binding), None, None)
    }

    /// 会话刷新在同一次文件读取上核对远端镜像摘要，不另读一份可能已经变动的源文件。
    pub(crate) fn prepare_internal(
        project_dir: &Path,
        db_path: &Path,
        project_binding: Option<&ProjectBinding>,
        mirror: Option<&dyn VerifiedMirror>,
        pending: Option<&PendingScan<'_>>,
    ) -> Result<PreparedIndexUpdate> {
        // M59-3 C2：diff-refresh 候选 prepare 还没接线 grafeo（PreparedIndexUpdate
        // 内嵌 GraphDB 候选图，属 diff-refresh 通路范围，不是 C2）。
        // 显式拒绝比让 redb 打开一个 grafeo 文件报格式错更清楚。
        //
        // M59 S2 P2-2 **刻意保留**这道拦截：本包只打通 `scan_for_project` 的
        // ownership 扫描路径。prepare 返回的 `PreparedIndexUpdate` 里嵌的是
        // redb 的 `GraphDB`，diff-refresh 编排器随后还要在它身上做 checkpoint
        // 合并与 `persist`；把 grafeo 硬塞进去只能靠「先把账本读出来、再在
        // redb 候选图上重建」这类假接线，产出一份不属于任何后端的候选图。
        // 真正的候选 prepare 接线（含 checkpoint 语义）是 P2-3 的范围，
        // 在此之前继续 fail-closed，`prepare_on_grafeo_path_fails_closed`
        // 必须保持通过。
        if crate::graph_store::is_grafeo_db_path(db_path) {
            anyhow::bail!(
                "GRAPH_BACKEND_UNSUPPORTED: 候选 prepare（diff-refresh）尚未支持 grafeo 后端"
            );
        }
        let ownership_enabled = project_binding.is_some();
        let mut graph = match project_binding {
            Some(binding) => GraphDB::open_with_ownership(db_path, binding)?,
            None => GraphDB::open(db_path)?,
        };
        let durable_states;
        let prev_states = if let Some(live) = pending {
            live.file_states
        } else {
            durable_states = graph.load_file_states()?;
            &durable_states
        };

        let DiscoveredFiles { files, unusable } =
            Self::scan_inputs(project_dir, ownership_enabled, mirror)?;
        // 与普通扫描一样，不能因为挂载暂时消失就准备删除整图。会话同步可根据清单
        // 确认真正的全量删除，或先丢弃这一候选并修复缺失文件。
        if ownership_enabled
            && files.is_empty()
            && !prev_states.is_empty()
            && !mirror
                .is_some_and(|source| !source.complete() || source.confirms_empty(prev_states))
        {
            anyhow::bail!(
                "GRAPH_PROJECT_EMPTY: no metadata files found in {} for {} indexed files",
                project_dir.display(),
                prev_states.len()
            );
        }
        let provider: &dyn DocumentProvider = match mirror {
            Some(source) => source,
            None => &LocalStorageProvider,
        };
        let (mut plan, unreadable) =
            Self::diff_sources(&files, prev_states, project_dir, provider)?;

        let discovered: HashSet<String> = files
            .iter()
            .map(|path| logical_path_of(path, project_dir))
            .collect();
        let catalog = page_catalog_of(&discovered);
        let durable_entries;
        let scanner_entries_before = if let Some(live) = pending {
            &live.scanner_entries
        } else {
            durable_entries = graph.load_scanner_diagnostic_entries()?;
            &durable_entries
        };
        // 与 scan 同一套：目标页面变化时，未改动的引用者也要重解析。
        extend_dirty_with_referrers(
            &mut plan,
            scanner_entries_before,
            &files,
            project_dir,
            &discovered,
            ownership_enabled,
        );
        // 与 scan 同一套：旧语义版本留下的无文件占位随升级后的第一轮清掉。
        let legacy_ghost_stubs = if ownership_enabled {
            Vec::new()
        } else {
            legacy_ghost_stub_ids(&graph, prev_states, &discovered)?
        };

        // M59 codex 复审返修：与 scan 同一套对账（prepare 不落盘，路径随
        // PreparedIndexUpdate 透传给编排器）。
        let with_entries = paths_with_entries(&discovered, &unusable);
        let stale_diagnostic_paths = stale_scanner_diagnostic_paths(
            scanner_entries_before,
            &with_entries,
            prev_states,
            &plan.dirty,
        );

        let mut new_states = prev_states.clone();
        let FileContributions {
            updates,
            ledgers: contributions,
            failures: parse_failures,
            scanner_entries,
        } = ScanSources::new(project_dir, provider, prev_states, &plan.dirty, unreadable)?
            .contributions(
                &files,
                unusable,
                project_binding,
                &catalog,
                scanner_entries_before,
            )?;
        let mut prepare_conflicts: Vec<crate::ownership::OwnershipConflict> = Vec::new();
        let (parsed_nodes, removed_edge_keys, dirty_edges) = if ownership_enabled {
            // 与 `scan_store_body` 同一道判据：ownership 开启而没有账本是状态
            // 异常，按空账本往下走会把候选图重建为空（见那边的注释）。
            let mut ledgers = graph
                .take_scan_ledgers()
                .ok_or_else(|| {
                    anyhow!(
                        "GRAPH_OWNERSHIP_SCHEMA_STALE: ownership 扫描要求句柄持有来源账本，但当前后端未启用 ownership"
                    )
                })?;
            if let Some(live) = pending {
                // 保留磁盘图作为最终落库时的删除基准。账本以正在服务查询的版本
                // 为准，仅复制不相同的条目。即使文件指纹一样，引用变化也会改变账本。
                ledgers.retain(|path, _| live.ledgers.contains_key(path));
                for (path, ledger) in live.ledgers {
                    if ledgers.get(path) != Some(ledger) {
                        ledgers.insert(path.clone(), ledger.clone());
                    }
                }
            }
            // M59-2：来源冲突随候选更新透出（不再丢弃）——调用方（diff-refresh
            // 编排器）据此把冲突写进诊断与 runtime 状态，使冲突在查询侧可见。
            // prepare 分支同样走账本契约（`OwnershipStore`），只是候选图是
            // 内存里的 `GraphDB`：`prepare_internal` 在入口已拦截 `.grafeo`，
            // 所以这里的后端恒为 redb。
            let (parsed_nodes, conflicts) = apply_ownership_changes(
                &mut graph,
                ledgers,
                contributions,
                &updates,
                &unreadable_sources(&parse_failures, &discovered),
                &plan.deleted,
                &mut new_states,
            )?;
            prepare_conflicts = conflicts;
            for (logical_path, _) in &plan.deleted {
                new_states.remove(logical_path);
            }
            (parsed_nodes, Vec::new(), Vec::new())
        } else {
            // M56：apply 前收集被删节点的 incident edge keys（persist 只消费 delta）
            let merged_removed = merge_removed_node_ids(
                updates
                    .iter()
                    .map(|update| update.previous_node_ids.as_slice())
                    .chain(plan.deleted.iter().map(|(_, node_ids)| node_ids.as_slice()))
                    .chain(std::iter::once(legacy_ghost_stubs.as_slice())),
            );
            let link_params = outgoing_link_param_targets(&graph, &merged_removed)?;
            let removed_edge_keys = collect_incident_edge_keys(&graph, &merged_removed);
            // dirty previous IDs 与 deleted IDs 合并去重后只做一次图批删（与 scan 一致）
            let parsed_nodes = Self::apply_incremental_changes_in_catalog(
                &mut graph,
                &mut new_states,
                &updates,
                &plan.deleted,
                &catalog,
                &legacy_ghost_stubs,
            )?;
            remove_unreferenced_link_params(&mut graph, link_params)?;
            // 页面被删后，它名下的 link 参数节点没有主人，这里补清（与 scan 同一套）。
            if plan.deleted.iter().any(|(rel, _)| rel.ends_with(".spg")) {
                let orphans = orphan_param_ids(&graph, &discovered)?;
                if !orphans.is_empty() {
                    GraphWriteStore::remove_nodes_by_ids(&mut graph, &orphans)?;
                }
            }
            // M56：apply 后收集新增/变更节点的 incident edges
            let new_node_ids: Vec<String> = parsed_nodes
                .values()
                .flat_map(|node_ids| node_ids.iter().cloned())
                .collect();
            let dirty_edges = collect_incident_edges(&graph, &new_node_ids);
            (parsed_nodes, removed_edge_keys, dirty_edges)
        };

        // 完整 dirty IDs：dirty 文件旧节点 ∪ 新增节点（页面失效需覆盖两侧）
        let mut dirty_node_ids = merge_removed_node_ids(
            updates
                .iter()
                .map(|update| update.previous_node_ids.as_slice()),
        );
        let mut seen_dirty: std::collections::HashSet<String> =
            dirty_node_ids.iter().cloned().collect();
        for node_ids in parsed_nodes.values() {
            for node_id in node_ids {
                if seen_dirty.insert(node_id.clone()) {
                    dirty_node_ids.push(node_id.clone());
                }
            }
        }
        let deleted_node_ids =
            merge_removed_node_ids(plan.deleted.iter().map(|(_, node_ids)| node_ids.as_slice()));

        let changed_file_states: Vec<String> = updates
            .iter()
            .map(|update| update.logical_path.clone())
            .collect();
        let removed_file_paths: Vec<String> =
            plan.deleted.iter().map(|(rel, _)| rel.clone()).collect();
        // M58.3 PR2：本轮删除文件的 logical_path，落库时需移除其诊断 entry；
        // M59 codex 复审返修：并上对账出的陈旧路径。
        let scanner_deleted_paths =
            merge_scanner_deleted_paths(&plan.deleted, &stale_diagnostic_paths, &scanner_entries);

        for update in &updates {
            let logical_path = update.logical_path.clone();
            let node_ids = parsed_nodes
                .get(logical_path.as_str())
                .cloned()
                .unwrap_or_default();
            new_states.insert(
                logical_path.clone(),
                FileState {
                    file_path: logical_path,
                    file_hash: update.file_hash.clone(),
                    mtime: update.mtime,
                    size: update.size,
                    node_ids,
                },
            );
        }

        let commit = IndexCommit {
            file_states: new_states,
            dirty_nodes: graph.dirty_nodes_set().iter().cloned().collect(),
            deleted_nodes: graph.removed_nodes_set().iter().cloned().collect(),
            checkpoint: None,
            // M56：初始全量构建（无 prev states）走显式 full rebuild 路径
            //（v2 置 Current）；增量提交走 delta 路径（v2 置 Stale）
            delta: if prev_states.is_empty() || ownership_enabled {
                None
            } else {
                Some(crate::graph_store::IndexDelta {
                    dirty_edges,
                    removed_edge_keys,
                    changed_file_states,
                    removed_file_paths,
                })
            },
            // M58.3 复核返修：prepare 不落盘，scanner 载荷由调用方
            // （diff-refresh 编排器）合并 pending 累积后挂到 commit 再 persist
            scanner_entries: Vec::new(),
            scanner_deleted_paths: Vec::new(),
        };
        Ok(PreparedIndexUpdate {
            graph,
            commit,
            dirty_node_ids,
            deleted_node_ids,
            scanner_entries,
            scanner_deleted_paths,
            // M59-2 B：本轮解析失败但**已消费变更事件**的源文件。
            // 非空 ⇒ 本轮是部分失败：必须保留旧贡献（已完成）、保持文件脏
            // （可重试），且**不得推进 diff-refresh checkpoint**。
            parse_failures,
            ownership_conflicts: prepare_conflicts,
        })
    }
}

/// M54：候选索引更新（`ProjectIndexer::prepare` 产物，不落盘）
///
/// 不实现 Debug：`GraphDB` 未实现 Debug，且候选图体积不适合日志输出。
pub struct PreparedIndexUpdate {
    /// 完成 diff/parse/apply 后的候选图（内存态，尚未持久化）
    pub graph: GraphDB,
    /// 提交单元；调用方可附加 diff-refresh checkpoint 后交给 `persist_index`
    pub commit: IndexCommit,
    /// 完整 dirty 节点 ID：dirty 文件旧节点与新增节点的并集（去重）
    pub dirty_node_ids: Vec<String>,
    /// 完整 deleted 节点 ID：已删除文件节点的并集（去重）
    pub deleted_node_ids: Vec<String>,
    /// M58.3 PR2：本轮脏 SPG 文件的 per-file scanner 诊断 entries
    /// （序列化 bytes；计数为零的修复文件也携带 entry 以覆盖旧值）。
    /// 生命周期（M58.3 复核返修）：调用方把本字段挂到 commit 的 scanner
    /// 载荷上随 commit 同事务落库；deferred 模式由编排器跨轮合并
    /// （脏覆盖、删除移除），随 pending commit 一起原子落库。
    pub scanner_entries: Vec<(String, Vec<u8>)>,
    /// M58.3 PR2：本轮删除文件的 logical_path，落库时移除其诊断 entry
    pub scanner_deleted_paths: Vec<String>,
    /// M59-2 B：本轮解析失败的文件（事件已被消费，但内容未进候选图）。
    ///
    /// 旧图与旧贡献原样保留、file hash 不推进，因此文件下一轮仍是脏的、
    /// 会重试。非空即表示本轮是**部分失败**：调用方不得把 checkpoint 推进到
    /// 本轮水位——否则这些事件被永久消费掉，只能等未来新事件偶然触发重试。
    pub parse_failures: Vec<ParseFailure>,
    /// M59-2 C：本轮账本中仍然存在的来源冲突。
    ///
    /// prepare 不落盘，但冲突不能随返回值蒸发；调用方须把它写进 runtime
    /// 诊断与持久化诊断，使冲突在 query/status 与重启后一致可见。
    pub ownership_conflicts: Vec<crate::ownership::OwnershipConflict>,
}

impl PreparedIndexUpdate {
    /// 本轮是否为部分失败（存在已消费但未入图的源文件）。
    pub fn has_parse_failure(&self) -> bool {
        !self.parse_failures.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::{EdgeType, Node};

    /// 新库首次打开候选时就应能证明项目归属。正常取消时撤销临时登记，
    /// 旧库或来历不明的候选不允许通过这个入口认领。
    #[cfg(feature = "grafeo-store")]
    #[test]
    fn first_generation_reserves_only_a_fresh_path_until_publication() -> Result<()> {
        use crate::grafeo_generation::ActivePointer;
        let db = temp_db("first-owner").with_extension("grafeo");
        let root = db.parent().unwrap();
        let pointer = ActivePointer::for_database(&db);
        let binding = ProjectBinding::new("lab/project")?;
        let other = ProjectBinding::new("lab/other")?;
        let candidate = ScanBackend::open_grafeo_candidate(&db, Some(&binding), true)?;
        assert!(pointer.check_owner(Some(&binding))?);
        assert!(pointer.check_owner(Some(&other)).is_err());
        assert!(pointer.read()?.is_none());
        drop(candidate);
        assert!(!pointer.check_owner(Some(&binding))?);
        let orphan = root.join("graph.grafeo.candidate-100-200.grafeo");
        std::fs::write(&orphan, b"unidentified")?;
        assert!(ScanBackend::open_grafeo_candidate(&db, Some(&binding), true).is_err());
        assert!(!pointer.check_owner(Some(&binding))?);
        assert_eq!(std::fs::read(orphan)?, b"unidentified");
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    /// 指纹计算和字段解析之间，元数据同步把同一路径替换成了等长的另一张表。
    /// 新表在脏文件中时用已经读到的内容；原来未变时不能用新列覆盖旧指纹的结果。
    #[test]
    fn field_bindings_share_the_table_version_seen_by_the_diff() -> Result<()> {
        let root = temp_db("snapshot").parent().unwrap().to_owned();
        std::fs::create_dir_all(root.join("app"))?;
        std::fs::create_dir_all(root.join("data/tables"))?;
        let file = root.join("data/tables/form.tbl");
        let old = r#"{"dimensions":[{"name":"old","dbfield":"old"}]}"#;
        std::fs::write(&file, old)?;
        std::fs::write(
            root.join("app/form.spg"),
            r#"{
            "sources":[{"id":"s","modelType":"dwtable","path":"$DATA:/form.tbl"}],
            "canvas":{"id":"canvas","type":"canvas","components":[
              {"id":"x","type":"input","submitField":"s.old"},
              {"id":"go","type":"button","actions":[{"id":"save","actionType":"submitData"}]}
            ]}}"#,
        )?;
        let files = ProjectIndexer::discover_files(&root)?;
        let binding = ProjectBinding::new("local/snapshot")?;
        let catalog = PageCatalog::from_logical_paths(["app/form.spg"]);
        let provider = LocalStorageProvider;
        let swap = |states: &HashMap<String, FileState>| -> Result<FileContributions> {
            let (plan, errors) = ProjectIndexer::diff_sources(&files, states, &root, &provider)?;
            std::fs::write(&file, old.replace("old", "bad"))?;
            ScanSources::new(&root, &provider, states, &plan.dirty, errors)?.contributions(
                &files,
                Vec::new(),
                Some(&binding),
                &catalog,
                &[],
            )
        };
        let first = swap(&HashMap::new())?;
        assert_eq!(first.failures.len(), 0);
        let writes = first
            .ledgers
            .iter()
            .flat_map(|ledger| &ledger.edges)
            .map(|record| &record.edge)
            .filter(|edge| {
                edge.edge_type == EdgeType::FieldWrite
                    && edge.is_write()
                    && edge.from == "action:app/form.spg|go|save"
            })
            .map(|edge| edge.to.as_str())
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(
            writes,
            ["field:app/form.spg|s.old", "field:data/tables/form.tbl|old"]
                .into_iter()
                .collect()
        );
        let table = first
            .updates
            .iter()
            .find(|update| update.physical_path == file)
            .unwrap();
        let states = HashMap::from([(
            table.logical_path.clone(),
            FileState {
                file_path: table.logical_path.clone(),
                file_hash: table.file_hash.clone(),
                size: table.size,
                mtime: table.mtime,
                node_ids: Vec::new(),
            },
        )]);
        std::fs::write(&file, old)?;
        let error = swap(&states).err().expect("拒绝把新列记在上一版指纹下");
        assert!(
            error.to_string().contains("GRAPH_SOURCE_CHANGED"),
            "{error:#}"
        );
        // 首次读取失败则整轮一致地当作不可读，不接受稍后被替换进来的数据。
        std::fs::remove_file(&file)?;
        let partial = swap(&states)?;
        assert_eq!(partial.failures.len(), 1);
        assert_eq!(partial.failures[0].logical_path, table.logical_path);
        assert_eq!(partial.updates.len(), 1);
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    /// 表的直接引用、被页引用链重新触及的表、环和重复记录同时出现。
    /// 计划只加入一次，仍按文件发现顺序；仅由表变化补入的引用者不继续传递。
    #[test]
    fn referrer_closure_preserves_discovery_order_and_stops_at_table_only_changes() {
        let root = Path::new("project");
        let refs = [
            ("never.spg", vec!["leaf.spg"]),
            ("outer.spg", vec!["middle.spg"]),
            ("leaf.spg", vec!["changed.tbl"]),
            ("middle.spg", vec!["changed.tbl", "inner.spg", "inner.spg"]),
            ("inner.spg", vec!["middle.spg", "gone.spg"]),
            ("changed.tbl", vec![]),
        ];
        let files = refs.each_ref().map(|(file, _)| root.join(file));
        let discovered = refs.iter().map(|(file, _)| file.to_string()).collect();
        let entries = refs.map(|(path, targets)| {
            let entry = FileScanDiagnostics {
                referenced_files: targets.into_iter().map(str::to_owned).collect(),
                ..Default::default()
            };
            (path.to_string(), serde_json::to_vec(&entry).unwrap())
        });
        let mut plan = IndexPlan {
            discovered_count: files.len(),
            dirty: vec![("changed.tbl".into(), files[5].clone(), None)],
            deleted: vec![("gone.spg".into(), vec![])],
        };
        extend_dirty_with_referrers(&mut plan, &entries, &files, root, &discovered, true);
        assert_eq!(
            plan.dirty.iter().map(|e| e.0.as_str()).collect::<Vec<_>>(),
            [
                "changed.tbl",
                "outer.spg",
                "leaf.spg",
                "middle.spg",
                "inner.spg"
            ]
        );
    }

    #[test]
    fn a_dashboard_already_scheduled_is_not_added_again_as_a_page_referrer() {
        let root = Path::new("project");
        let files = ["page.spg", "app.dash"].map(|file| root.join(file));
        let entry = FileScanDiagnostics {
            referenced_files: vec!["page.spg".into()],
            ..Default::default()
        };
        let records = [("app.dash".into(), serde_json::to_vec(&entry).unwrap())];
        let mut plan = IndexPlan {
            discovered_count: files.len(),
            dirty: vec![("page.spg".into(), files[0].clone(), None)],
            deleted: vec![],
        };
        let discovered = files
            .iter()
            .map(|path| logical_path_of(path, root))
            .collect();
        extend_dirty_with_referrers(&mut plan, &records, &files, root, &discovered, true);
        assert_eq!(
            plan.dirty
                .iter()
                .map(|(id, _, _)| id.as_str())
                .collect::<Vec<_>>(),
            ["page.spg", "app.dash"]
        );
    }

    fn temp_db(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("l0b-unit-{tag}-{nanos}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create dir");
        dir.join("graph.graphdb")
    }

    fn node(id: &str, node_type: NodeType, path: &str) -> Node {
        Node {
            id: id.to_string(),
            node_type,
            path: path.to_string(),
            name: id.to_string(),
            meta: None,
            origin_file: None,
        }
    }

    /// 带一个旧语义指纹的 file states，让升级清扫分支放行。
    fn legacy_states() -> HashMap<String, FileState> {
        HashMap::from([(
            "app/a.spg".to_string(),
            FileState {
                file_path: "app/a.spg".to_string(),
                file_hash: "s2-legacy".to_string(),
                mtime: 0,
                size: 0,
                node_ids: Vec::new(),
            },
        )])
    }

    /// Windows 上 `logical_path_of` 产出的 `discovered` 带 `\`；节点 path 是正斜杠
    /// 口径。两处幽灵判定必须先归一 `discovered` 再比较，否则 Windows 上路径真实
    /// 存在的节点也会被判成幽灵（复审 P1 返修的回归钉）。
    #[test]
    fn ghost_sweeps_normalize_backslash_discovered_paths() -> Result<()> {
        let db = temp_db("normalize");
        let mut graph = GraphDB::open(&db)?;
        for n in [
            node("page:app/a.spg", NodeType::Page, "app/a.spg"),
            node("param:app/a.spg|order_id", NodeType::Field, "app/a.spg"),
        ] {
            graph.upsert_node(n).map_err(|e| anyhow!("{e}"))?;
        }
        // Windows `logical_path_of` 的输出形态：同一文件、平台分隔符
        let discovered: HashSet<String> = ["app\\a.spg".to_string()].into_iter().collect();
        let ghosts = legacy_ghost_stub_ids(&graph, &legacy_states(), &discovered)?;
        assert_eq!(ghosts, Vec::<String>::new());
        let orphans = orphan_param_ids(&graph, &discovered)?;
        assert_eq!(orphans, Vec::<String>::new());
        drop(graph);
        let _ = std::fs::remove_dir_all(db.parent().expect("parent"));
        Ok(())
    }

    /// `legacy_ghost_stub_ids` 对 `param:` 与 `orphan_param_ids` 同一口径：
    /// 路径不在发现集里但仍带着边（同名共享页仍引用）的参数节点不能清；
    /// 真正无主的才清（复审 P2-1 返修的回归钉）。
    #[test]
    fn legacy_sweep_keeps_param_nodes_that_still_have_edges() -> Result<()> {
        let db = temp_db("param-edges");
        let mut graph = GraphDB::open(&db)?;
        for n in [
            node("page:app/gone.spg", NodeType::Page, "app/gone.spg"),
            node("param:gone/order_id", NodeType::Field, "app/gone.spg"),
            node("param:gone2/order_id", NodeType::Field, "app/gone2.spg"),
            node("page:app/live.spg", NodeType::Page, "app/live.spg"),
        ] {
            graph.upsert_node(n).map_err(|e| anyhow!("{e}"))?;
        }
        graph.add_edge(
            "page:app/live.spg",
            "param:gone/order_id",
            EdgeType::PassesParam,
            None,
        );
        let discovered: HashSet<String> = ["app/live.spg".to_string()].into_iter().collect();
        let mut ghosts = legacy_ghost_stub_ids(&graph, &legacy_states(), &discovered)?;
        ghosts.sort();
        assert_eq!(
            ghosts,
            vec![
                "page:app/gone.spg".to_string(),
                "param:gone2/order_id".to_string()
            ]
        );
        drop(graph);
        let _ = std::fs::remove_dir_all(db.parent().expect("parent"));
        Ok(())
    }
    #[cfg(feature = "grafeo-store")]
    #[test]
    fn grafeo_scanner_commit_gate_rejects_direct_active_persist() {
        let path = std::env::temp_dir().join(format!(
            "metadata-checker-grafeo-gate-{}.grafeo",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let store = crate::graph_grafeo::GrafeoGraphStore::open(&path).expect("open Grafeo");
        let mut backend = ScanBackend::Grafeo(store);
        let commit = IndexCommit {
            file_states: HashMap::new(),
            dirty_nodes: Vec::new(),
            deleted_nodes: Vec::new(),
            checkpoint: None,
            delta: None,
            scanner_entries: Vec::new(),
            scanner_deleted_paths: Vec::new(),
        };

        let err = backend
            .persist_commit(commit)
            .expect_err("Grafeo direct persist must be gated");
        let message = err.to_string();
        assert!(message.contains("GRAPH_COMMIT_UNAVAILABLE"));
        assert!(message.contains("candidate staging"));
        drop(backend);
        let _ = std::fs::remove_file(&path);
    }
    #[cfg(feature = "grafeo-store")]
    #[test]
    fn grafeo_candidate_commit_switches_only_after_complete_manifest() {
        let root = std::env::temp_dir().join(format!(
            "metadata-checker-candidate-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos(),
        ));
        std::fs::create_dir_all(&root).expect("create root");
        let db_path = root.join("index.grafeo");
        let binding = ProjectBinding::new("candidate-commit-test").expect("binding");
        let mut backend = ScanBackend::open_grafeo_candidate(&db_path, Some(&binding), true)
            .expect("open candidate");
        let commit = IndexCommit {
            file_states: HashMap::new(),
            dirty_nodes: Vec::new(),
            deleted_nodes: Vec::new(),
            checkpoint: Some(crate::diff_refresh::DiffRefreshCheckpoint {
                active: crate::diff_refresh::SourceCursor::new(1, Vec::new()),
                deleted: crate::diff_refresh::SourceCursor::new(1, Vec::new()),
            }),
            delta: None,
            scanner_entries: Vec::new(),
            scanner_deleted_paths: Vec::new(),
        };
        backend
            .persist_commit(commit.clone())
            .expect("persist candidate");
        backend
            .publish_generation(commit, &[])
            .expect("activate complete candidate");

        let pointer = crate::grafeo_generation::ActivePointer::for_database(&db_path);
        let selected = pointer
            .resolve_candidate()
            .expect("resolve pointer")
            .expect("active candidate");
        assert!(selected.is_file());
        assert_eq!(pointer.read().expect("read pointer").unwrap().generation, 1);
        let _ = std::fs::remove_dir_all(&root);
    }
}
