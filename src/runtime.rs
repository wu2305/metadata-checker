#[cfg(feature = "cli-local")]
use anyhow::Context;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Instant, SystemTime};

#[cfg(feature = "cli-local")]
std::thread_local! {
    static PAGE_LOGIC_CACHE_WARM_STRUCTURAL_WRITES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static PAGE_LOGIC_CACHE_MAP_CLONE_ELEMENTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

use crate::dense_graph::DenseGraphSnapshot;
use crate::graph::GraphDB;
use crate::ownership::ProjectBinding;
use crate::response_processor::ResponseProcessor;
pub use crate::response_processor::{RuntimeQueryResponse, RuntimeTiming};

/// 读取 cli-local runtime 的图召回实验策略。
#[cfg(feature = "cli-local")]
fn runtime_graph_retrieval_strategy() -> Result<crate::graph_retrieval::GraphRetrievalStrategy> {
    let raw_value = std::env::var_os(crate::graph_retrieval::EXPERIMENTAL_GRAPH_RETRIEVAL_ENV);
    let value = raw_value
        .as_deref()
        .map(|value| {
            value.to_str().with_context(|| {
                format!(
                    "{} 必须是 UTF-8",
                    crate::graph_retrieval::EXPERIMENTAL_GRAPH_RETRIEVAL_ENV
                )
            })
        })
        .transpose()?;
    crate::graph_retrieval::GraphRetrievalStrategy::parse(value)
}

/// browser-wasm 不读取进程环境变量，始终保持 baseline。
#[cfg(not(feature = "cli-local"))]
fn runtime_graph_retrieval_strategy() -> Result<crate::graph_retrieval::GraphRetrievalStrategy> {
    Ok(crate::graph_retrieval::GraphRetrievalStrategy::Baseline)
}

/// Runtime 使用模式，用于区分一次性 CLI 查询和长生命周期服务。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RuntimeMode {
    /// 一次性查询路径，避免把初始化成本强行前移。
    OneShot,
    /// 长生命周期路径，允许在初始化阶段构建可复用读模型。
    LongLived,
}

/// 单页 page logic warm 结果。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BatchWarmPageResult {
    /// 页面节点 ID。
    pub page_id: String,
    /// 输出预算。
    pub budget: String,
    /// 是否成功写入 warm cache。
    pub success: bool,
    /// 单页 warm 耗时（毫秒）。
    pub warm_ms: u128,
    /// 失败时的错误信息。
    pub error: Option<String>,
}

/// 批量 page logic warm 报告。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BatchWarmReport {
    /// 各页 warm 结果。
    pub pages: Vec<BatchWarmPageResult>,
    /// 整批总耗时（毫秒）。
    pub total_ms: u128,
    /// 本次批量 warm 的结构性写入次数（应为 1）。
    pub structural_writes: usize,
}

/// Runtime 初始化阶段构建的只读派生模型。
pub struct RuntimeReadModel {
    /// 稠密 ID + CSR 风格只读图快照；build 失败时为 `None`。
    pub dense_graph: Option<Arc<DenseGraphSnapshot>>,
    /// M53：load-time 物化 availability condition facts。
    pub availability_facts: Arc<crate::query::MaterializedAvailabilityFactsIndex>,
    /// 预热后的页面 availability 缓存。
    pub page_logic_availability: HashMap<String, crate::query::PageLogicAvailabilityCache>,
    /// M53：page logic 节点到页面的反向依赖索引。
    pub page_dependency_index: Arc<crate::query::PageDependencyIndex>,
}

impl RuntimeReadModel {
    /// 构造 page availability 缓存 key。
    fn page_logic_availability_key(page_id: &str, budget: &str) -> String {
        format!("{page_id}\n{budget}")
    }

    /// 读取预热后的 page availability 缓存。
    pub fn page_logic_availability(
        &self,
        page_id: &str,
        budget: &str,
    ) -> Option<&crate::query::PageLogicAvailabilityCache> {
        self.page_logic_availability
            .get(&Self::page_logic_availability_key(page_id, budget))
    }

    /// 判断是否已经预热指定 page/budget。
    pub fn has_page_logic_availability(&self, page_id: &str, budget: &str) -> bool {
        self.page_logic_availability(page_id, budget).is_some()
    }
}

/// 运行时派生模型更新模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadModelUpdateMode {
    /// 三个关键索引均走增量更新路径。
    Incremental,
    /// 至少一个索引走增量、至少一个索引走回退全量。
    Mixed,
    /// 三个关键索引全部回退全量重建。
    Full,
}

/// M54：replacement read model — 基于候选图预先构建的只读派生模型。
///
/// `prepare_replacement` 的产物；`install_replacement` 只 move 已准备对象。
pub struct PreparedRuntimeReadModel {
    /// 候选 read model：dense graph / availability facts / PageDependencyIndex
    /// 已基于候选图重建，warm cache 只保留未受影响页面
    pub read_model: RuntimeReadModel,
    /// 候选稠密快照（与 read_model.dense_graph 同源）
    pub dense_snapshot: Option<Arc<DenseGraphSnapshot>>,
    /// 是否启用稠密快照
    pub dense_snapshot_enabled: bool,
    /// 稠密快照构建耗时（毫秒）
    pub dense_snapshot_build_ms: u128,
    /// availability facts 构建耗时（毫秒）
    pub availability_facts_build_ms: u128,
    /// PageDependencyIndex 构建耗时（毫秒）
    pub page_dependency_index_build_ms: u128,
    /// read model 构建总耗时（毫秒）
    pub read_model_build_ms: u128,
    /// 当前候选 read model 的更新策略。
    pub read_model_update_mode: ReadModelUpdateMode,
    /// 旧、新 PageDependencyIndex 计算的受影响页面并集（已排序）
    pub invalidated_pages: Vec<String>,
    /// 页面依赖索引覆盖度：旧、新索引任一为 Partial 即 Partial
    ///（覆盖无法证明时 invalidated_pages 已保守扩大到全部 warm 页面）
    pub page_dep_index_coverage: crate::query::PageDependencyIndexCoverage,
}

/// `RuntimeGraphBackend::Closed` 撞上读路径时的稳定错误文本。
///
/// 这是**不该发生**的状态：句柄只在 `install_replacement` 里被取走，并在同一
/// 次调用内被新后端填回。真撞上说明有一条路径在 install 中途读了图（比如某个
/// 回调重入了 runtime），所以报错而不是静默返回空图——静默会把它伪装成
/// 「库是空的」，那是最难查的那类症状。
const CLOSED_BACKEND_MESSAGE: &str = "GRAPH_BACKEND_CLOSED: graph backend handle was taken for replacement and has not been reinstalled";

/// 构造上面的错误（`GraphStore` 读路径的 `GraphStoreError` 出口）。
fn closed_backend_error() -> crate::graph_store::GraphStoreError {
    crate::graph_store::GraphStoreError::ReadFailed {
        reason: CLOSED_BACKEND_MESSAGE.to_string(),
    }
}

/// M59-3 C3：runtime 持有的图后端。
///
/// redb 是默认实现；`.grafeo` 扩展名选择 Grafeo 实验性读侧后端。
/// 查询层只依赖 `GraphReadStore`，本枚举实现同一 trait，`&runtime.graph`
/// 在所有查询入口继续按 trait object 使用。ownership 账本与 diff-refresh
/// 持久化仍是 redb 具体化路径：grafeo arm 上这些入口显式失败（fail-closed），
/// 不静默降级。
pub enum RuntimeGraphBackend {
    /// redb 后端（默认）。
    Redb(GraphDB),
    /// Grafeo 后端（`grafeo-store` feature，M59-3）。
    #[cfg(feature = "grafeo-store")]
    Grafeo(crate::graph_grafeo::GrafeoGraphStore),
    /// 句柄已被取走、尚待安装新后端的瞬态（M59 S2 P2-3）。
    ///
    /// 只出现在 `install_replacement` 内部的两行之间：旧 grafeo 句柄必须
    /// **先 close 再赋新**（close 要落 checkpoint 并释放独占文件锁），而
    /// `std::mem::replace` 需要一个同类型的替身。选一个显式变体而不是
    /// `Option<..>`：`Option` 会让所有读路径（查询、指纹、诊断）都多一层
    /// `unwrap` 或静默降级，而这里的不变式是「出了 install 就绝不为 Closed」。
    /// 任何读路径撞上它都是真错误，按下述方式响亮失败。
    Closed,
}

impl RuntimeGraphBackend {
    /// hydrate 阶段诊断：grafeo 没有 v2 shadow / decode-loss 概念，返回空统计。
    pub fn hydrate_diagnostics(&self) -> crate::diagnostics::HydrateDiagnostics {
        match self {
            Self::Redb(graph) => graph.hydrate_diagnostics().clone(),
            #[cfg(feature = "grafeo-store")]
            Self::Grafeo(_) => crate::diagnostics::HydrateDiagnostics::default(),
            // 瞬态变体：hydrate 统计来自打开时刻，Closed 时没有可报的内容。
            Self::Closed => crate::diagnostics::HydrateDiagnostics::default(),
        }
    }

    /// per-file scanner 诊断 entry，与 `GraphDB::load_scanner_diagnostic_entries`
    /// 同出口（两后端都返回 key → payload 列表）。
    pub fn load_scanner_diagnostic_entries(&self) -> Result<Vec<(String, Vec<u8>)>> {
        match self {
            Self::Redb(graph) => graph.load_scanner_diagnostic_entries(),
            #[cfg(feature = "grafeo-store")]
            Self::Grafeo(store) => store
                .load_scanner_diagnostic_entries()
                .map_err(|error| anyhow::anyhow!("grafeo scanner 诊断读取失败：{error}")),
            Self::Closed => anyhow::bail!("{}", CLOSED_BACKEND_MESSAGE),
        }
    }

    /// 句柄是否已被取走（`Closed` 瞬态）。
    ///
    /// 给「窗口内还有别的可用数据源」的读路径用：它们要先知道读图有没有结论，
    /// 而不是拿一次 `GRAPH_BACKEND_CLOSED` 去区分「句柄没了」和「表真的坏了」。
    pub fn is_closed(&self) -> bool {
        matches!(self, Self::Closed)
    }

    /// 已启用的来源账本；未启用 ownership 的库返回 `None`。
    ///
    /// M59 S2 P2-3 之前 grafeo 分支恒为 `None`（「grafeo 尚未接线 ownership」），
    /// 那是 P2-1/P2-2 只做落盘层与扫描侧的直接后果。现在扫描能写出绑定 `.grafeo`
    /// 库，runtime 若继续恒返回 `None`，加载期算出的来源冲突就会永远是空集——
    /// 库里有冲突账本、status 却说没有。改走 `OwnershipStore` 契约后两后端同口径：
    /// 有账本给账本，没有给 `None`（**不是空账本**，两者的区别是「未启用
    /// ownership」与「启用了但还没扫到任何文件」）。
    ///
    /// `Closed` 同样给 `None`——但要分清它与上面两种 `None` 的区别：句柄被取走
    /// 时这条通道**没有结论**（读不了账本），而 `None` 的既有语义是「未启用
    /// ownership」。这不会把冲突静默伪装成空集：refresh 窗口内不得读 runtime 图
    /// 由编排器顺序保证，窗口外的 `Closed` 已经由 [`Self::reopen_graph_backend`]
    /// 之外的所有路径堵死（见 `CLOSED_BACKEND_MESSAGE` 的说明），读到冲突的地方
    /// 不会停在 `Closed`。
    pub fn ownership_ledgers(
        &self,
    ) -> Option<&std::collections::BTreeMap<String, crate::ownership::FileContributionLedger>> {
        match self {
            Self::Redb(graph) => graph.ownership_ledgers(),
            #[cfg(feature = "grafeo-store")]
            Self::Grafeo(store) => crate::graph_store::OwnershipStore::ownership_ledgers(store),
            Self::Closed => None,
        }
    }

    /// 已落库的 diff-refresh checkpoint，与 `GraphDB::load_diff_refresh_checkpoint`
    /// 同出口（两后端都从索引边状态读出）。
    pub fn load_diff_refresh_checkpoint(
        &self,
    ) -> Result<Option<crate::diff_refresh::DiffRefreshCheckpoint>> {
        match self {
            Self::Redb(graph) => graph.load_diff_refresh_checkpoint(),
            #[cfg(feature = "grafeo-store")]
            Self::Grafeo(store) => store
                .load_diff_refresh_checkpoint()
                .map_err(|error| anyhow::anyhow!("grafeo checkpoint 读取失败：{error}")),
            Self::Closed => anyhow::bail!("{}", CLOSED_BACKEND_MESSAGE),
        }
    }

    /// 文件索引状态，与 `GraphDB::load_file_states` 同出口（diff-refresh 按 state 判脏）。
    pub fn load_file_states(&self) -> Result<HashMap<String, crate::graph::FileState>> {
        match self {
            Self::Redb(graph) => graph.load_file_states(),
            #[cfg(feature = "grafeo-store")]
            Self::Grafeo(store) => {
                <crate::graph_grafeo::GrafeoGraphStore as crate::graph_store::IndexStateStore>::load_file_states(
                    store,
                )
                .map_err(|error| anyhow::anyhow!("grafeo file_state 读取失败：{error}"))
            }
            Self::Closed => anyhow::bail!("{}", CLOSED_BACKEND_MESSAGE),
        }
    }

    /// M59-3 C4：在图库上执行只读 GQL 查询。
    ///
    /// 只有 grafeo 后端有 GQL 引擎；redb 后端显式失败并指路，而不是退化成别的
    /// 查询路径。只读边界的实现与取舍见 `GrafeoGraphStore::query_gql_read_only`。
    pub fn query_gql_read_only(
        &self,
        query: &str,
        max_rows: usize,
    ) -> Result<crate::graph_store::GqlRows, crate::graph_store::GqlError> {
        match self {
            Self::Redb(_) => {
                // 无 grafeo-store 的构建里这是唯一分支，参数在此显式消费。
                let _ = (query, max_rows);
                Err(crate::graph_store::GqlError::new(
                    "GQL_BACKEND_UNSUPPORTED",
                    "GQL 只支持 .grafeo 图库，当前图库是 redb；用 --build-graph 并把 --graph-db-path 指向 .grafeo 文件生成",
                ))
            }
            #[cfg(feature = "grafeo-store")]
            Self::Grafeo(store) => store.query_gql_read_only(query, max_rows),
            Self::Closed => {
                let _ = (query, max_rows);
                Err(crate::graph_store::GqlError::new(
                    "GQL_BACKEND_UNSUPPORTED",
                    CLOSED_BACKEND_MESSAGE,
                ))
            }
        }
    }

    /// 提交契约上的可变借用：diff-refresh 持久化（尤其是 deferred 路径写活图）
    /// 只依赖 `PersistCommitStore`，两个后端同口径（M59 S2 P2-3）。
    ///
    /// 这是 deferred 路径唯一需要的可变能力——它不读具体类型、也不关心后端
    /// 是哪个。把这个方法留在 `runtime` 侧而不是往 orchestrator 里塞
    /// `match backend`：编排器不该知道后端种类。
    pub fn commit_store_mut(&mut self) -> Result<&mut dyn crate::graph_store::PersistCommitStore> {
        match self {
            Self::Redb(graph) => Ok(graph),
            #[cfg(feature = "grafeo-store")]
            Self::Grafeo(store) => Ok(store),
            Self::Closed => anyhow::bail!("{}", CLOSED_BACKEND_MESSAGE),
        }
    }

    /// redb 具体化句柄。
    ///
    /// M59 S2 P2-3 之后 diff-refresh 不再需要它（改走
    /// [`Self::commit_store_mut`]）；保留给确实要 redb 型别的调用方，非 redb
    /// 后端（含 grafeo）在这里显式失败，不把写入静默导到另一套格式。
    pub fn graph_db_mut(&mut self) -> Result<&mut GraphDB> {
        match self {
            Self::Redb(graph) => Ok(graph),
            #[cfg(feature = "grafeo-store")]
            Self::Grafeo(_) => {
                anyhow::bail!(
                    "GRAPH_BACKEND_UNSUPPORTED: 该路径需要 redb 具体化句柄，当前图库是 grafeo 后端"
                )
            }
            Self::Closed => anyhow::bail!("{}", CLOSED_BACKEND_MESSAGE),
        }
    }
}

impl crate::graph_store::IndexedGraph {
    /// 把候选图装成运行时后端句柄（M59 S2 P2-3）。
    ///
    /// 纯所有权移交，不做任何打开/校验：候选图是 `prepare` 阶段按目标库的
    /// 绑定与 ownership 状态打开的（P2-1/P2-2 的拒载闸在那里已经生效过），
    /// install 再开一次只会重复一道锁竞争，且同进程内 grafeo 第二个句柄会撞锁。
    pub fn into_runtime_backend(self) -> RuntimeGraphBackend {
        match self {
            Self::Redb(graph) => RuntimeGraphBackend::Redb(graph),
            #[cfg(feature = "grafeo-store")]
            Self::Grafeo(store) => RuntimeGraphBackend::Grafeo(store),
        }
    }
}

impl RuntimeGraphBackend {
    /// 关闭当前持有的图后端句柄，把关闭失败降级成一条固定诊断。
    ///
    /// 为什么落在这里而不是 `Drop`：grafeo 的 `close()` 落 checkpoint 并释放
    /// 文件锁，`Drop` 里既没法报告失败、也没法把失败挂进 `load_diagnostics`。
    /// 只在两个已知的替换点显式调用，责任边界清楚：
    /// - `install_replacement`：新句柄接手同一路径之前；
    /// - [`GraphRuntime::release_graph_lock`]：diff-refresh 本轮先交还读侧句柄，
    ///   让同一个进程内的候选 `prepare` 能拿到那把独占锁。
    ///
    /// redb 分支直接放行：redb 的写入在事务提交时已落盘，没有常驻文件锁，
    /// 也没有需要 checkpoint 的 WAL。
    fn take_and_close(self) -> Result<(), String> {
        match self {
            Self::Redb(_) | Self::Closed => Ok(()),
            #[cfg(feature = "grafeo-store")]
            Self::Grafeo(store) => store.close().map_err(|error| format!("{error}")),
        }
    }
}

impl crate::graph_store::GraphReadStore for RuntimeGraphBackend {
    fn get_node(
        &self,
        node_id: &str,
    ) -> crate::graph_store::GraphStoreResult<Option<crate::graph::Node>> {
        match self {
            Self::Redb(graph) => crate::graph_store::GraphReadStore::get_node(graph, node_id),
            #[cfg(feature = "grafeo-store")]
            Self::Grafeo(store) => crate::graph_store::GraphReadStore::get_node(store, node_id),
            Self::Closed => Err(closed_backend_error()),
        }
    }

    fn get_node_edges(
        &self,
        node_id: &str,
    ) -> crate::graph_store::GraphStoreResult<Option<crate::graph_store::GraphNeighbors>> {
        match self {
            Self::Redb(graph) => crate::graph_store::GraphReadStore::get_node_edges(graph, node_id),
            #[cfg(feature = "grafeo-store")]
            Self::Grafeo(store) => {
                crate::graph_store::GraphReadStore::get_node_edges(store, node_id)
            }
            Self::Closed => Err(closed_backend_error()),
        }
    }

    fn node_count(&self) -> crate::graph_store::GraphStoreResult<usize> {
        match self {
            Self::Redb(graph) => crate::graph_store::GraphReadStore::node_count(graph),
            #[cfg(feature = "grafeo-store")]
            Self::Grafeo(store) => crate::graph_store::GraphReadStore::node_count(store),
            Self::Closed => Err(closed_backend_error()),
        }
    }

    fn edge_count(&self) -> crate::graph_store::GraphStoreResult<usize> {
        match self {
            Self::Redb(graph) => crate::graph_store::GraphReadStore::edge_count(graph),
            #[cfg(feature = "grafeo-store")]
            Self::Grafeo(store) => crate::graph_store::GraphReadStore::edge_count(store),
            Self::Closed => Err(closed_backend_error()),
        }
    }

    fn iter_nodes(
        &self,
    ) -> crate::graph_store::GraphStoreResult<Box<dyn Iterator<Item = crate::graph::Node> + '_>>
    {
        match self {
            Self::Redb(graph) => crate::graph_store::GraphReadStore::iter_nodes(graph),
            #[cfg(feature = "grafeo-store")]
            Self::Grafeo(store) => crate::graph_store::GraphReadStore::iter_nodes(store),
            Self::Closed => Err(closed_backend_error()),
        }
    }
}

/// Hot Graph Runtime：在同一进程内复用已加载的 GraphDB
///
/// M23 目标：把"加载图"和"执行查询"从 CLI 分支中解耦，
/// 证明同一个 runtime 连续执行多次查询时，第二次不再全量加载 graphdb。
pub struct GraphRuntime {
    /// 内存中的图数据库（全量加载）
    pub graph: RuntimeGraphBackend,
    /// graphdb 文件路径
    pub graph_db_path: PathBuf,
    /// 已绑定项目身份；legacy runtime 为 None。
    pub project_binding: Option<ProjectBinding>,
    /// 当前图后端句柄**实际**用哪份绑定打开的（M59 S2 P2-3 复核 P0-1）。
    ///
    /// 与 `project_binding` 分开的理由只有一条：`project_binding` 是可变字段，
    /// 而恢复动作（[`Self::reopen_graph_backend`]）必须用「当初打开成功的那个
    /// 绑定」重开，不能用一份可能已经被改坏的。两者在正常运行时恒等。
    pub backend_binding: Option<ProjectBinding>,
    /// 项目目录路径（从 graph_db_path 推导）
    pub project_dir: Option<PathBuf>,
    /// 加载时间戳
    pub loaded_at: SystemTime,
    /// graphdb 文件 mtime（用于后续增量检测）
    pub graph_file_mtime: Option<SystemTime>,
    /// graphdb 文件大小
    pub graph_file_size: u64,
    /// 累计加载次数（热查询应保持为 1）
    pub load_count: usize,
    /// 首次 graph 加载耗时（毫秒）
    pub graph_load_ms: u128,
    /// 累计 reload 次数
    pub reload_count: usize,
    /// 上次 reload 错误信息
    pub last_reload_error: Option<String>,
    /// graphdb 文件指纹
    pub graph_fingerprint: GraphFingerprint,
    /// 运行期预构建的稠密只读快照。
    pub dense_snapshot: Option<Arc<DenseGraphSnapshot>>,
    /// 稠密快照构建耗时（毫秒）。
    pub dense_snapshot_build_ms: u128,
    /// availability facts 物化索引构建耗时（毫秒）。
    pub availability_facts_build_ms: u128,
    /// page 反向依赖索引构建耗时（毫秒）。
    pub page_dependency_index_build_ms: u128,
    /// 是否在 runtime load/reload 阶段构建稠密快照。
    pub dense_snapshot_enabled: bool,
    /// Runtime 模式。
    pub runtime_mode: RuntimeMode,
    /// 长生命周期 runtime 的派生只读模型。
    pub read_model: Option<Arc<RuntimeReadModel>>,
    /// 派生只读模型构建耗时（毫秒）。
    pub read_model_build_ms: u128,
    /// 加载阶段的结构化诊断（PR1 存入 runtime，供 status/查询统一透出）：
    /// hydrate 损失、SCANNER_* 合并结果、scanner 诊断加载/合并失败（LOAD_FAILED）、
    /// read model 降级（READ_MODEL_DEGRADED）
    pub load_diagnostics: Vec<crate::output::Diagnostic>,
    /// M59-2 C：当前来源账本中仍然存在的来源冲突节点 id。
    ///
    /// 与图/账本同库持久化，因此重启后仍可见；冲突修复后随账本重算而消失。
    /// 它进入 `status.load_diagnostics` 与查询响应，不是只在扫描报告里出现一次。
    pub ownership_conflicts: Vec<crate::ownership::OwnershipConflict>,
    /// 释放窗口内暂存的 per-file scanner 诊断 entry（M59 S2 P2-3 复核 P0-2）。
    ///
    /// 窗口里 `graph` 句柄已被 `release_graph_lock()` 取走（grafeo 上物理必要），
    /// 此刻去读 durable 的 `SCANNER_*` 表必然撞 `GRAPH_BACKEND_CLOSED`，
    /// live 缓存刷新随之失败，status/query 只剩一条「缓存刷新失败」的 warning，
    /// 解析失败文件反而在诊断里消失。窗口内需要这份数据的调用方因此改读本字段；
    /// 它为 `Some` 时 [`Self::load_scanner_diagnostic_entries`] 直接返回暂存值，
    /// 不碰图句柄——「窗口里不得读 runtime 图」这条不变式因此仍然成立。
    ///
    /// 出了窗口必须清回 `None`：否则后续轮次会一直读到这一份过期快照。
    pending_scanner_entries: Option<Vec<(String, Vec<u8>)>>,
}

/// Runtime 查询命令枚举
///
/// M38 统一为 ToolCommand，消除 CLI / stdio / MCP 分叉。
pub type RuntimeQueryCommand = crate::tool_contract::ToolCommand;

/// Runtime 查询请求
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeQueryRequest {
    pub command: RuntimeQueryCommand,
    pub target: String,
    pub budget: String,
    pub human: bool,
    #[serde(default)]
    pub intent: Option<String>,
    pub page_scope: Option<String>,
    #[serde(default)]
    pub depth: Option<usize>,
    #[serde(default)]
    pub check_reload: bool,
}

/// GraphDB 文件指纹，用于变更检测
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GraphFingerprint {
    /// graphdb 文件路径
    pub path: PathBuf,
    /// 文件修改时间
    pub mtime: Option<SystemTime>,
    /// 文件大小
    pub size: u64,
    /// 文件前 4096 字节的内容 hash
    pub content_prefix_hash: u64,
}

/// 计算文件前 prefix_len 字节的内容 hash
fn compute_prefix_hash(path: &std::path::Path, prefix_len: usize) -> u64 {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    let mut hasher = DefaultHasher::new();
    if let Ok(data) = std::fs::read(path) {
        data.iter()
            .take(prefix_len)
            .for_each(|b| b.hash(&mut hasher));
    }
    hasher.finish()
}

/// M58.3 复核返修（P1-1）：加载期 scanner 诊断缓存读取/合并失败的结构化诊断。
///
/// 与 diff-refresh 侧的 `SCANNER_DIAGNOSTICS_REFRESH_FAILED` 区分：加载失败意味着
/// SCANNER_* 诊断整体缺失（而非可能陈旧），两者 answer_impact 同为 partial。
fn scanner_diagnostics_load_failed(message: String) -> crate::output::Diagnostic {
    crate::diagnostics::envelope_diagnostic(
        crate::diagnostics::CODE_SCANNER_DIAGNOSTICS_LOAD_FAILED,
        1,
        crate::output::Location::default(),
        message,
    )
}

/// M58.3 复核返修（P1-1）：read model（dense snapshot / 物化索引 / 页面依赖索引）
/// 构建失败或整体跳过的结构化诊断。
///
/// read model 是性能层派生索引，降级只影响延迟不影响答案正确性，
/// 故 answer_impact 为 none（见 `answer_impact_for` 显式表）。
fn read_model_degraded_diagnostic(message: impl Into<String>) -> crate::output::Diagnostic {
    crate::diagnostics::envelope_diagnostic(
        crate::diagnostics::CODE_RUNTIME_READ_MODEL_DEGRADED,
        1,
        crate::output::Location::default(),
        message,
    )
}

/// Runtime load 阶段构建的派生读模型及各阶段耗时。
struct RuntimeReadModelBuild {
    read_model: Option<Arc<RuntimeReadModel>>,
    dense_snapshot_build_ms: u128,
    availability_facts_build_ms: u128,
    page_dependency_index_build_ms: u128,
    read_model_build_ms: u128,
}

impl RuntimeReadModelBuild {
    /// OneShot 路径不构建派生读模型时的零值结果。
    fn empty() -> Self {
        Self {
            read_model: None,
            dense_snapshot_build_ms: 0,
            availability_facts_build_ms: 0,
            page_dependency_index_build_ms: 0,
            read_model_build_ms: 0,
        }
    }
}

/// 构建长生命周期 runtime 的派生读模型。
///
/// 该 helper 是生产 load 路径的唯一构建实现；派生索引失败时保留可用的
/// runtime，并将降级写入调用方的结构化加载诊断。测试可通过 trait object
/// 注入图读取故障而复用同一降级逻辑。
fn build_runtime_read_model(
    graph: &dyn crate::graph_store::GraphReadStore,
    load_diagnostics: &mut Vec<crate::output::Diagnostic>,
) -> RuntimeReadModelBuild {
    let dense_started = Instant::now();
    let dense_graph = DenseGraphSnapshot::from_graph(graph).ok().map(Arc::new);
    let dense_snapshot_build_ms = dense_started.elapsed().as_millis();
    if dense_graph.is_none() {
        load_diagnostics.push(read_model_degraded_diagnostic(
            "DenseGraphSnapshot build failed; long-lived dense path disabled",
        ));
    }

    let facts_started = Instant::now();
    let availability_facts = match crate::query::MaterializedAvailabilityFactsIndex::build(graph) {
        Ok(index) => Arc::new(index),
        Err(error) => {
            load_diagnostics.push(read_model_degraded_diagnostic(format!(
                "MaterializedAvailabilityFactsIndex build failed: {error}; using empty index"
            )));
            Arc::new(crate::query::MaterializedAvailabilityFactsIndex::empty())
        }
    };
    let availability_facts_build_ms = facts_started.elapsed().as_millis();

    let (read_model, page_dependency_index_build_ms) = if dense_graph.is_some()
        || availability_facts.node_count > 0
    {
        let page_dep_started = Instant::now();
        let page_dependency_index = match crate::query::PageDependencyIndex::build(graph) {
            Ok(index) => Arc::new(index),
            Err(error) => {
                load_diagnostics.push(read_model_degraded_diagnostic(format!(
                    "PageDependencyIndex build failed: {error}; using empty index"
                )));
                Arc::new(crate::query::PageDependencyIndex::empty())
            }
        };
        let page_dependency_index_build_ms = page_dep_started.elapsed().as_millis();
        let read_model = RuntimeReadModel {
            dense_graph,
            availability_facts,
            page_logic_availability: HashMap::new(),
            page_dependency_index,
        };
        (Some(Arc::new(read_model)), page_dependency_index_build_ms)
    } else {
        let message =
            "Long-lived read model skipped: dense snapshot and materialized index both unavailable";
        load_diagnostics.push(read_model_degraded_diagnostic(message));
        (None, 0)
    };

    RuntimeReadModelBuild {
        read_model,
        dense_snapshot_build_ms,
        availability_facts_build_ms,
        page_dependency_index_build_ms,
        read_model_build_ms: dense_snapshot_build_ms
            + availability_facts_build_ms
            + page_dependency_index_build_ms,
    }
}

/// M58.3 复核返修（P1-2）：把结构化 load_diagnostics 置顶合并进查询结果的
/// diagnostics 数组（load 侧在前，PARTIAL_HYDRATE 保持首位；result 自带条目原序保留在后）。
///
/// 跨来源不按 code 去重——spec「传播与归属」：同一 code 只在一处产生（加载期归
/// GraphRuntime，查询期归 page_logic diagnostics），code 本身即来源标识。旧实现按
/// code 去重会把查询期同 code 的多条明细（如每条未解析导航各一条的
/// UNRESOLVED_PAGE_NAVIGATION、按类型多条聚合的 UNKNOWN_ACTION_TYPE）静默丢到只剩
/// 第一条。
///
/// PARTIAL_HYDRATE 的取舍：契约上它只有 hydrate 一个产生点（`HydrateDiagnostics::
/// to_diagnostics` 置顶生成），load 侧与查询侧不会同时出现，因此不做特判去重；
/// 若未来契约被破坏出现双份，保留两份是 fail-visible（优于静默丢一条），且
/// confidence 重建路径（`confidence_value_with_extra` → `summarize_confidence`）本身
/// 按 code 去重 reasons，不会重复降级。
fn merge_load_diagnostics_ahead(
    load_diagnostics: &[crate::output::Diagnostic],
    result_diagnostics: &mut Vec<serde_json::Value>,
) {
    let mut merged: Vec<serde_json::Value> = Vec::new();
    for diag in load_diagnostics {
        match serde_json::to_value(diag) {
            Ok(value) => merged.push(value),
            Err(err) => {
                // fail-visible：序列化失败（信封必填字段缺失属构造方 bug）
                // 不得静默丢弃，用稳定兜底诊断替换，message 带原 code 与错误概要。
                // 跨来源不再按 code 去重，result 自带同 code 条目（若有）无条件保留。
                let fallback = crate::diagnostics::envelope_diagnostic(
                    crate::diagnostics::CODE_DIAGNOSTIC_SERIALIZE_FAILED,
                    1,
                    crate::output::Location::default(),
                    format!(
                        "load diagnostic {} failed to serialize and was replaced: {}",
                        diag.code, err
                    ),
                );
                match serde_json::to_value(&fallback) {
                    Ok(value) => merged.push(value),
                    // 兜底诊断由 envelope_diagnostic 构造、必填字段齐全，
                    // 正常不会失败；真失败时也要 fail-visible，留最小 JSON 占位
                    Err(fallback_err) => merged.push(serde_json::json!({
                        "severity": "warning",
                        "code": crate::diagnostics::CODE_DIAGNOSTIC_SERIALIZE_FAILED,
                        "message": format!(
                            "load diagnostic {} failed to serialize: {}; fallback diagnostic also failed: {}",
                            diag.code, err, fallback_err
                        ),
                    })),
                }
            }
        }
    }
    merged.append(result_diagnostics);
    *result_diagnostics = merged;
}

/// reload_if_changed 结果枚举
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum ReloadResult {
    /// 文件未变更，未执行 reload
    Unchanged,
    /// 文件已变更，reload 成功
    Reloaded,
    /// 文件已变更，reload 失败
    ReloadFailed { error: String },
}

/// Runtime 状态快照
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeStatus {
    /// graphdb 路径
    pub graph_db_path: PathBuf,
    /// 加载时间戳（Unix 时间戳秒数）
    pub loaded_at: u64,
    /// 首次加载次数
    pub load_count: usize,
    /// 累计 reload 次数
    pub reload_count: usize,
    /// 图中节点数量
    pub node_count: usize,
    /// 图中边数量
    pub edge_count: usize,
    /// 文件修改时间
    pub graph_file_mtime: Option<SystemTime>,
    /// 文件大小
    pub graph_file_size: u64,
    /// 上次 reload 错误
    pub last_reload_error: Option<String>,
    /// Runtime 模式（stdio 产品路径应为 LongLived）。
    pub runtime_mode: RuntimeMode,
    /// 是否已构建 LongLived 派生读模型。
    pub read_model_ready: bool,
    /// 加载阶段的结构化诊断（hydrate 损失等）
    #[serde(default)]
    pub load_diagnostics: Vec<crate::output::Diagnostic>,
}

/// M59-2 B：整段替换 `load_diagnostics` 里的 scanner 诊断段。
///
/// 按 `SCANNER_` 前缀整段替换，而不是逐个 code 列举。旧实现列举 code，漏掉
/// `SCANNER_FILE_PARSE_FAILED`：坏文件修好之后本轮合并结果里已无该 code，旧条目
/// 却被保留，status/query 继续声称「图内容是陈旧的」——比诊断缺失更糟，它断言了
/// 一个已经不存在的问题。新增 `SCANNER_*` code 也不该再靠记得改这张清单。
/// 非 `SCANNER_` 段（hydrate 损失等）原样保留。
fn replace_scanner_diagnostics_segment(
    load_diagnostics: &mut Vec<crate::output::Diagnostic>,
    scanner_diagnostics: Vec<crate::output::Diagnostic>,
) {
    load_diagnostics.retain(|diag| !diag.code.starts_with("SCANNER_"));
    load_diagnostics.extend(scanner_diagnostics);
}

impl GraphRuntime {
    /// 加载 graphdb 并构建 Runtime
    ///
    /// 记录文件 metadata，初始化 load_count = 1。
    /// 当显式提供 `project_dir` 时优先使用，否则从 `graph_db_path.parent()` 推导。
    pub fn load_with_project_dir(
        graph_db_path: impl AsRef<Path>,
        project_dir: Option<impl AsRef<Path>>,
    ) -> Result<Self> {
        Self::load_with_project_dir_and_mode(graph_db_path, project_dir, RuntimeMode::OneShot)
    }

    /// 加载 graphdb 并显式构建稠密只读快照。
    pub fn load_with_project_dir_and_dense_snapshot(
        graph_db_path: impl AsRef<Path>,
        project_dir: Option<impl AsRef<Path>>,
    ) -> Result<Self> {
        Self::load_with_project_dir_and_mode(graph_db_path, project_dir, RuntimeMode::LongLived)
    }

    /// 按指定 Runtime 模式加载 graphdb。
    pub fn load_with_project_dir_and_mode(
        graph_db_path: impl AsRef<Path>,
        project_dir: Option<impl AsRef<Path>>,
        runtime_mode: RuntimeMode,
    ) -> Result<Self> {
        Self::load_with_project_dir_internal(graph_db_path, project_dir, runtime_mode, None)
    }

    /// 加载已绑定项目的 ownership graph runtime。
    pub fn load_with_project_dir_and_mode_for_project(
        graph_db_path: impl AsRef<Path>,
        project_dir: Option<impl AsRef<Path>>,
        runtime_mode: RuntimeMode,
        project_binding: &ProjectBinding,
    ) -> Result<Self> {
        Self::load_with_project_dir_internal(
            graph_db_path,
            project_dir,
            runtime_mode,
            Some(project_binding),
        )
    }

    /// 打开 `.grafeo` 图库作为 runtime 读侧后端。
    ///
    /// 用 `open()`（非 `open_read_only`）：写者未干净退出时留下的 WAL
    /// 需要带写会话才能回放，只读打开会直接失败；独占文件锁与 redb 侧
    /// `acquire_graph_db_lock` 的串行化口径一致（runtime 与 --build-graph
    /// 写者同样互斥）。
    ///
    /// M59 S2 P2-3：带项目绑定时改走 `open_with_ownership`。这不是「顺手也支持
    /// 一下」——ownership 库（带 4 个 marker）在未绑定入口会被
    /// `reject_unbound_open_of_owned_database` 直接拒载，所以 P2-2 之后扫描侧
    /// 能写出绑定 `.grafeo` 库、runtime 却读不回来，两头对不上。改走绑定入口后：
    /// - marker 与绑定逐条校验（错绑定 → `GRAPH_PROJECT_BINDING_MISMATCH`）；
    /// - 句柄上装好来源账本 ⇒ `ownership_ledgers()` 不再恒 `None`，
    ///   加载期的来源冲突诊断能正常透出（`refresh_ownership_conflicts`）。
    ///
    /// 用 `open_with_ownership` 而不是 `open_read_only_with_ownership`：与上面
    /// 同一条理由（WAL 回放需要写会话）。它是**只读语义的读侧句柄**——runtime
    /// 不往图上写，写靠 diff-refresh 的候选图。
    #[cfg(feature = "grafeo-store")]
    fn open_grafeo_graph_backend(
        path: &Path,
        project_binding: Option<&ProjectBinding>,
    ) -> Result<RuntimeGraphBackend> {
        let store = match project_binding {
            Some(binding) => {
                crate::graph_grafeo::GrafeoGraphStore::open_with_ownership(path, binding)
                    .map_err(|error| anyhow::anyhow!("打开 grafeo ownership 图库失败：{error}"))?
            }
            None => crate::graph_grafeo::GrafeoGraphStore::open(path)
                .map_err(|error| anyhow::anyhow!("打开 grafeo 图库失败：{error}"))?,
        };
        Ok(RuntimeGraphBackend::Grafeo(store))
    }

    /// grafeo 后端未编入本构建时同样显式失败，而不是让 redb 去开 grafeo 文件报格式错。
    #[cfg(not(feature = "grafeo-store"))]
    fn open_grafeo_graph_backend(
        _path: &Path,
        _project_binding: Option<&ProjectBinding>,
    ) -> Result<RuntimeGraphBackend> {
        anyhow::bail!("GRAPH_BACKEND_UNSUPPORTED: 本构建未启用 grafeo-store，无法打开 .grafeo 图库")
    }

    fn load_with_project_dir_internal(
        graph_db_path: impl AsRef<Path>,
        project_dir: Option<impl AsRef<Path>>,
        runtime_mode: RuntimeMode,
        project_binding: Option<&ProjectBinding>,
    ) -> Result<Self> {
        let path = graph_db_path.as_ref().to_path_buf();
        #[cfg(feature = "telemetry")]
        let graph_load_span = crate::telemetry::graph_load_span(&path.to_string_lossy());
        #[cfg(feature = "telemetry")]
        let _graph_load_guard = graph_load_span.enter();

        let start = Instant::now();
        // M59-3 C3：`.grafeo` 扩展名选择 Grafeo 读侧后端。project_binding 只服务
        // ownership 语义（M59-2 未完成），与扫描入口同口径显式 bail——静默忽略
        // binding 会产生「看着像带项目绑定、实际没有」的 runtime。
        let graph = if crate::graph_store::is_grafeo_db_path(&path) {
            // M59 S2 P2-3：绑定库按绑定入口打开（见 `open_grafeo_graph_backend`
            // 的注释）；绑定由扫描侧写入，runtime 必须能把它读回来。
            Self::open_grafeo_graph_backend(&path, project_binding)?
        } else {
            RuntimeGraphBackend::Redb(match project_binding {
                Some(binding) => GraphDB::open_readonly_with_ownership(&path, binding)
                    .map_err(|error| anyhow::anyhow!("GraphDB bound open failed: {error:#}"))?,
                None => GraphDB::open_or_diagnostic(&path).map_err(|e| {
                    anyhow::anyhow!(
                        "GraphDB open failed: {}",
                        serde_json::to_string(&e).unwrap_or_default()
                    )
                })?,
            })
        };
        let graph_load_ms = start.elapsed().as_millis();

        let mut load_diagnostics = graph.hydrate_diagnostics().to_diagnostics();
        // M58.3 PR1 refix（F2）：scanner 诊断（SCANNER_*）持久化在图库索引边状态
        // 加载期并入 load_diagnostics——status() 与查询响应经既有管道自然透出，
        // 不在查询层另造第二套信号。
        // M58.3 复核返修（P1-1）：读取/合并失败不再吞进函数级死 vec，映射为结构化
        // SCANNER_DIAGNOSTICS_LOAD_FAILED 进入 load_diagnostics——否则 --status 与查询
        // 响应对「无 scanner 问题」与「scanner 诊断加载失败」不可区分（老库缺
        // SCANNER_DIAGNOSTICS_TABLE 时 open_readonly 从不建表，必走 Err 分支）。
        // 失败不阻塞加载：scanner 诊断缺失不影响图查询本身。
        // 注意：redb 连接 drop 时也会触碰 db 文件（clean-close 标记），因此所有
        // db I/O 必须发生在下方指纹采集之前，否则 check-reload 会误判文件已变更。
        match graph.load_scanner_diagnostic_entries() {
            Ok(entries) => {
                match crate::scanner::indexer::ProjectIndexer::merge_scanner_diagnostic_entries(
                    &entries,
                ) {
                    Ok(scanner_diagnostics) => load_diagnostics.extend(scanner_diagnostics),
                    Err(error) => load_diagnostics.push(scanner_diagnostics_load_failed(format!(
                        "Scanner diagnostics merge failed: {error:#}"
                    ))),
                }
            }
            Err(error) => load_diagnostics.push(scanner_diagnostics_load_failed(format!(
                "Scanner diagnostics load failed: {error:#}"
            ))),
        }

        // M59-2 C：来源冲突是持久状态，加载期就从账本重算，使 status/query
        // 与重启行为一致（旧实现只在扫描报告里出现一次，查询侧永远为空）。
        let ownership_conflicts = graph
            .ownership_ledgers()
            .map(crate::ownership::ledger_definition_conflicts)
            .unwrap_or_default();
        load_diagnostics.extend(crate::scanner::indexer::ownership_conflict_diagnostics(
            &ownership_conflicts,
        ));

        let (graph_file_mtime, graph_file_size) = std::fs::metadata(&path)
            .map(|m| (m.modified().ok(), m.len()))
            .unwrap_or((None, 0));

        let prefix_hash = compute_prefix_hash(&path, 4096);
        let fingerprint = GraphFingerprint {
            path: path.clone(),
            mtime: graph_file_mtime,
            size: graph_file_size,
            content_prefix_hash: prefix_hash,
        };
        let build_read_model = runtime_mode == RuntimeMode::LongLived;
        let RuntimeReadModelBuild {
            read_model,
            dense_snapshot_build_ms,
            availability_facts_build_ms,
            page_dependency_index_build_ms,
            read_model_build_ms,
        } = if build_read_model {
            build_runtime_read_model(&graph, &mut load_diagnostics)
        } else {
            RuntimeReadModelBuild::empty()
        };
        let dense_snapshot = read_model
            .as_ref()
            .and_then(|model| model.dense_graph.as_ref().map(Arc::clone));
        let dense_snapshot_enabled = dense_snapshot.is_some();

        let project_dir = project_dir
            .map(|p| p.as_ref().to_path_buf())
            .or_else(|| path.parent().map(|p| p.to_path_buf()));

        #[cfg(feature = "telemetry")]
        crate::telemetry::record_graph_load(
            &graph_load_span,
            graph_load_ms,
            crate::graph_store::GraphReadStore::node_count(&graph).unwrap_or_default(),
            crate::graph_store::GraphReadStore::edge_count(&graph).unwrap_or_default(),
        );

        Ok(GraphRuntime {
            graph,
            graph_db_path: path,
            project_binding: project_binding.cloned(),
            backend_binding: project_binding.cloned(),
            project_dir,
            loaded_at: SystemTime::now(),
            graph_file_mtime,
            graph_file_size,
            load_count: 1,
            graph_load_ms,
            reload_count: 0,
            last_reload_error: None,
            graph_fingerprint: fingerprint,
            dense_snapshot,
            dense_snapshot_build_ms,
            availability_facts_build_ms,
            page_dependency_index_build_ms,
            dense_snapshot_enabled,
            runtime_mode,
            read_model,
            read_model_build_ms,
            load_diagnostics,
            ownership_conflicts,
            pending_scanner_entries: None,
        })
    }

    /// 构造一个**只用于填充「图后端释放窗口」的占位 runtime**。
    ///
    /// 之所以要这个构造器：diff-refresh 在 `release_graph_lock()` 之后要把
    /// runtime 临时移进 `RefCell`（窗口里既要 `&runtime` 又要 `&mut runtime`，
    /// 而兜底重开的 `Drop` 又拿不到 `&mut self`），`std::mem::swap` 需要一个
    /// 同类型的临时值。
    ///
    /// 占位值的特点，与其说「约束」不如说「既然窗口内不许读它，就别假装它
    /// 能读」：
    /// - 图后端是 `Closed`（碰它就把 `GRAPH_BACKEND_CLOSED` 报出来）；
    /// - `load_count == 0`、无 read model、无诊断、无来源冲突；
    /// - **保留** `graph_db_path` 与项目目录，因为窗口内真正要读的只有路径；
    ///   绑定与运行模式由调用方在换回真 runtime 之后才需要，占位值不填免得
    ///   让人以为窗口里能读到它们。
    ///
    /// 不要用它当「空 runtime」：它不是加载失败的结果，也不该出现在窗口之外。
    pub fn placeholder_for_release_window(graph_db_path: &Path) -> Self {
        Self {
            graph: RuntimeGraphBackend::Closed,
            graph_db_path: graph_db_path.to_path_buf(),
            project_binding: None,
            backend_binding: None,
            project_dir: graph_db_path.parent().map(|parent| parent.to_path_buf()),
            loaded_at: SystemTime::now(),
            graph_file_mtime: None,
            graph_file_size: 0,
            load_count: 0,
            graph_load_ms: 0,
            reload_count: 0,
            last_reload_error: None,
            graph_fingerprint: GraphFingerprint {
                path: graph_db_path.to_path_buf(),
                mtime: None,
                size: 0,
                content_prefix_hash: 0,
            },
            dense_snapshot: None,
            dense_snapshot_build_ms: 0,
            availability_facts_build_ms: 0,
            page_dependency_index_build_ms: 0,
            dense_snapshot_enabled: false,
            runtime_mode: RuntimeMode::OneShot,
            read_model: None,
            read_model_build_ms: 0,
            load_diagnostics: Vec::new(),
            ownership_conflicts: Vec::new(),
            pending_scanner_entries: None,
        }
    }

    /// 兼容旧签名：从 graph_db_path.parent() 推导 project_dir
    pub fn load(graph_db_path: impl AsRef<Path>) -> Result<Self> {
        Self::load_with_project_dir(graph_db_path, None::<&Path>)
    }

    /// 在长生命周期 runtime 的初始化阶段预热 page logic availability。
    pub fn warm_page_logic_availability(&mut self, page_id: &str, budget: &str) -> Result<u128> {
        let started_at = Instant::now();
        let cache = self.build_page_logic_cache_entry(page_id, budget)?;
        self.insert_page_logic_cache_entry(page_id, budget, cache)?;
        Ok(started_at.elapsed().as_millis())
    }

    /// 批量预热 page logic availability，整批只做一次结构性写入。
    pub fn warm_page_logic_batch(
        &mut self,
        targets: &[(String, String)],
    ) -> Result<BatchWarmReport> {
        let started_at = Instant::now();
        let mut pages = Vec::with_capacity(targets.len());
        let mut pending: Vec<(String, crate::query::PageLogicAvailabilityCache)> =
            Vec::with_capacity(targets.len());

        for (page_id, budget) in targets {
            let page_started = Instant::now();
            match self.build_page_logic_cache_entry(page_id, budget) {
                Ok(cache) => {
                    pending.push((
                        RuntimeReadModel::page_logic_availability_key(page_id, budget),
                        cache,
                    ));
                    pages.push(BatchWarmPageResult {
                        page_id: page_id.clone(),
                        budget: budget.clone(),
                        success: true,
                        warm_ms: page_started.elapsed().as_millis(),
                        error: None,
                    });
                }
                Err(error) => {
                    pages.push(BatchWarmPageResult {
                        page_id: page_id.clone(),
                        budget: budget.clone(),
                        success: false,
                        warm_ms: page_started.elapsed().as_millis(),
                        error: Some(error.to_string()),
                    });
                }
            }
        }

        let structural_writes = if pending.is_empty() {
            0
        } else {
            self.insert_page_logic_cache_entries(pending)?;
            1
        };

        Ok(BatchWarmReport {
            pages,
            total_ms: started_at.elapsed().as_millis(),
            structural_writes,
        })
    }

    /// 根据 dirty node 列表摘除 warm cache 中受影响的页面条目。
    ///
    /// 只摘除缓存，不自动重新 warm，也不判断是否应该触发 reload。
    pub fn invalidate_pages_for_dirty_nodes(
        &mut self,
        dirty_node_ids: &[String],
    ) -> Result<Vec<String>> {
        let Some(read_model) = self.read_model.as_mut() else {
            return Err(anyhow::anyhow!(
                "page logic cache invalidation requires long-lived runtime read model"
            ));
        };
        let affected = read_model
            .page_dependency_index
            .affected_pages(dirty_node_ids);
        if affected.is_empty() {
            return Ok(Vec::new());
        }

        let model = Self::unique_read_model_mut(read_model)?;
        let mut removed_pages = Vec::new();
        model.page_logic_availability.retain(|key, _| {
            let page_id = key.split('\n').next().unwrap_or(key.as_str());
            if affected.contains(page_id) {
                if !removed_pages.iter().any(|existing| existing == page_id) {
                    removed_pages.push(page_id.to_string());
                }
                false
            } else {
                true
            }
        });
        removed_pages.sort();
        Ok(removed_pages)
    }

    /// M54：基于候选图预构建 replacement read model（不改动当前 runtime）。
    ///
    /// `dirty_ids` 由调用方传入 dirty ∪ deleted 节点集合。稳定 node set 时
    /// 增量更新 dense graph、availability facts、PageDependencyIndex；
    /// 新增/删除节点时统一回退 full rebuild。
    /// 受影响页面取旧、新索引计算结果的并集；warm cache 只复制未受影响页面。
    ///
    /// M59 S2 P2-3：`candidate` 从 `&GraphDB` 收成只读契约 `&dyn GraphReadStore`。
    /// 三个派生索引（dense snapshot / availability facts / PageDependencyIndex）
    /// 本来就直接在 `&dyn GraphReadStore` 上增量更新，这里只是把更外层的签名对齐
    /// ——收窄到只读是**语义上更严格**的约束（准备阶段不得改候选图），也让
    /// `.grafeo` 候选图不必先被降级成别的形态才能进来。
    pub fn prepare_replacement(
        &self,
        candidate: &dyn crate::graph_store::GraphReadStore,
        dirty_ids: &[String],
    ) -> Result<PreparedRuntimeReadModel> {
        let Some(current_model) = self.read_model.as_ref() else {
            return Err(anyhow::anyhow!(
                "prepare replacement requires long-lived runtime read model"
            ));
        };

        let mut dense_snapshot_update_by_incremental = false;
        let mut availability_update_by_incremental = false;
        let mut page_dep_update_by_incremental = false;

        let dense_started = Instant::now();
        let dense_graph = if let Some(current_dense_graph) = current_model.dense_graph.as_ref() {
            match current_dense_graph.try_update_incremental(candidate, dirty_ids) {
                Ok(Some(next_dense_graph)) => {
                    dense_snapshot_update_by_incremental = true;
                    Some(Arc::new(next_dense_graph))
                }
                Ok(None) | Err(_) => DenseGraphSnapshot::from_graph(candidate).ok().map(Arc::new),
            }
        } else {
            DenseGraphSnapshot::from_graph(candidate).ok().map(Arc::new)
        };
        let dense_snapshot_build_ms = dense_started.elapsed().as_millis();
        // Dense snapshot 的 node-set 校验是三个派生索引共享的安全闸门：
        // 新增/删除节点时所有索引都必须走 full fallback，避免 Facts/PageDep
        // 在缺少完整节点目录的情况下误报 incremental。
        let stable_node_set = dense_snapshot_update_by_incremental;

        let facts_started = Instant::now();
        let availability_facts = if stable_node_set {
            match current_model
                .availability_facts
                .try_update_incremental(candidate, dirty_ids)
            {
                Ok(Some(next_availability_facts)) => {
                    availability_update_by_incremental = true;
                    Arc::new(next_availability_facts)
                }
                Ok(None) | Err(_) => {
                    match crate::query::MaterializedAvailabilityFactsIndex::build(candidate) {
                        Ok(index) => Arc::new(index),
                        Err(_) => {
                            Arc::new(crate::query::MaterializedAvailabilityFactsIndex::empty())
                        }
                    }
                }
            }
        } else {
            match crate::query::MaterializedAvailabilityFactsIndex::build(candidate) {
                Ok(index) => Arc::new(index),
                Err(_) => Arc::new(crate::query::MaterializedAvailabilityFactsIndex::empty()),
            }
        };
        let availability_facts_build_ms = facts_started.elapsed().as_millis();

        let page_dep_started = Instant::now();
        let page_dependency_index = if stable_node_set {
            match current_model
                .page_dependency_index
                .try_update_incremental(candidate, dirty_ids)
            {
                Ok(Some(next_page_dep_index)) => {
                    page_dep_update_by_incremental = true;
                    Arc::new(next_page_dep_index)
                }
                Ok(None) | Err(_) => match crate::query::PageDependencyIndex::build(candidate) {
                    Ok(index) => Arc::new(index),
                    Err(_) => Arc::new(crate::query::PageDependencyIndex::empty()),
                },
            }
        } else {
            match crate::query::PageDependencyIndex::build(candidate) {
                Ok(index) => Arc::new(index),
                Err(_) => Arc::new(crate::query::PageDependencyIndex::empty()),
            }
        };
        let page_dependency_index_build_ms = page_dep_started.elapsed().as_millis();

        let read_model_update_mode = match (
            dense_snapshot_update_by_incremental,
            availability_update_by_incremental,
            page_dep_update_by_incremental,
        ) {
            (true, true, true) => ReadModelUpdateMode::Incremental,
            (false, false, false) => ReadModelUpdateMode::Full,
            _ => ReadModelUpdateMode::Mixed,
        };

        // 旧、新索引计算的受影响页面取并集，避免索引差异漏失效
        let mut affected = current_model
            .page_dependency_index
            .affected_pages(dirty_ids);
        affected.extend(page_dependency_index.affected_pages(dirty_ids));

        // M55：旧、新索引任一覆盖度为 Partial 时无法证明未受影响页面，
        // 保守扩大 invalidation 到当前 warm cache 的全部页面
        let page_dep_index_coverage = match (
            current_model.page_dependency_index.coverage(),
            page_dependency_index.coverage(),
        ) {
            (
                crate::query::PageDependencyIndexCoverage::Full,
                crate::query::PageDependencyIndexCoverage::Full,
            ) => crate::query::PageDependencyIndexCoverage::Full,
            _ => {
                for key in current_model.page_logic_availability.keys() {
                    let page_id = key.split('\n').next().unwrap_or(key.as_str());
                    affected.insert(page_id.to_string());
                }
                crate::query::PageDependencyIndexCoverage::Partial
            }
        };

        // warm cache 只复制未受影响页面
        let page_logic_availability = current_model
            .page_logic_availability
            .iter()
            .filter(|(key, _)| {
                let page_id = key.split('\n').next().unwrap_or(key.as_str());
                !affected.contains(page_id)
            })
            .map(|(key, cache)| (key.clone(), cache.clone()))
            .collect();

        let mut invalidated_pages: Vec<String> = affected.into_iter().collect();
        invalidated_pages.sort();
        let dense_snapshot_enabled = dense_graph.is_some();
        let read_model_build_ms =
            dense_snapshot_build_ms + availability_facts_build_ms + page_dependency_index_build_ms;
        Ok(PreparedRuntimeReadModel {
            read_model: RuntimeReadModel {
                dense_graph: dense_graph.clone(),
                availability_facts,
                page_logic_availability,
                page_dependency_index,
            },
            dense_snapshot: dense_graph,
            dense_snapshot_enabled,
            dense_snapshot_build_ms,
            availability_facts_build_ms,
            page_dependency_index_build_ms,
            read_model_build_ms,
            read_model_update_mode,
            invalidated_pages,
            page_dep_index_coverage,
        })
    }

    /// M54：安装候选图与已准备的 read model；只 move 已准备对象，不返回 Result。
    ///
    /// 调用方必须先完成 graph+checkpoint 原子提交再调用本方法；
    /// 本方法不做任何可能失败的图构建，只更新运行时持有对象与文件指纹。
    /// M58.3 PR2：本方法不刷新 scanner 诊断缓存——deferred 模式下 install 时
    /// durable 库尚未写入本轮诊断 entries，缓存口径由编排器在 install/persist
    /// 之后经 `replace_scanner_diagnostics` 统一刷新（durable + pending overlay）。
    ///
    /// M59 S2 P2-3：入参从 `GraphDB` 提成后端无关的
    /// [`crate::graph_store::IndexedGraph`]，`.grafeo` 候选图因此能直接被装成
    /// 运行时后端。
    ///
    /// **Grafeo 句柄的关闭责任放在这里**，理由与做法：
    /// - 被替换掉的旧句柄若是 grafeo，必须**在覆盖 `self.graph` 之前**显式
    ///   `close()`，否则 `drop` 之后文件锁与 WAL 的归属就说不清了。这个 runtime
    ///   是 grafeo 库的独占持有者（`open()` 要写会话回放 WAL），同进程里再开一个
    ///   句柄指向同一文件会撞锁。
    /// - 关闭失败只能降级成诊断而不返回 Err：本方法的契约是「只 move 已准备
    ///   对象」，一旦引入可失败的提交动作，`persist` 已成功的调用方就会处在
    ///   「durable 是新图、运行时还是旧图」的半途状态。改用一条固定的
    ///   `GRAPH_BACKEND_CLOSE_FAILED` warning 挂在 `load_diagnostics` 上——状态
    ///   可见、不静默，但不改变 install 的语义。
    pub fn install_replacement(
        &mut self,
        candidate: crate::graph_store::IndexedGraph,
        prepared: PreparedRuntimeReadModel,
    ) {
        // 旧句柄先关：grafeo 的 close 落 checkpoint + 释放文件锁，二者都必须在
        // 新句柄接手同一路径之前完成。redb 的 close 是 no-op（无常驻锁）。
        self.close_current_graph_backend();
        self.graph = candidate.into_runtime_backend();
        // 新句柄是候选图移交过来的，它按当前绑定打开成功 ⇒ 这才是重开时的依据。
        self.backend_binding = self.project_binding.clone();
        self.loaded_at = SystemTime::now();
        let (graph_file_mtime, graph_file_size) = std::fs::metadata(&self.graph_db_path)
            .map(|m| (m.modified().ok(), m.len()))
            .unwrap_or((None, 0));
        self.graph_file_mtime = graph_file_mtime;
        self.graph_file_size = graph_file_size;
        if let Ok(fingerprint) = self.current_fingerprint() {
            self.graph_fingerprint = fingerprint;
        }
        self.read_model = Some(Arc::new(prepared.read_model));
        // M59-2 C：候选图带新账本，冲突必须随之更新（修复后消失、新冲突出现）
        self.refresh_ownership_conflicts();
        self.dense_snapshot = prepared.dense_snapshot;
        self.dense_snapshot_enabled = prepared.dense_snapshot_enabled;
        self.dense_snapshot_build_ms = prepared.dense_snapshot_build_ms;
        self.availability_facts_build_ms = prepared.availability_facts_build_ms;
        self.page_dependency_index_build_ms = prepared.page_dependency_index_build_ms;
        self.read_model_build_ms = prepared.read_model_build_ms;
        self.reload_count += 1;
        self.last_reload_error = None;
    }

    /// 释放图后端句柄的**独占文件锁**，把 runtime 切成「句柄已交还」状态。
    ///
    /// M59 S2 P2-3 为什么需要这一步：grafeo 对单文件库取的是**排他文件锁**
    /// （`try_lock_exclusive`，见 grafeo-storage `GrafeoFileManager::open`），
    /// 只要本进程的句柄还在，别的句柄——**包括同进程内**那个指向同一路径的
    /// 候选句柄——就打不开。而 diff-refresh 的 `prepare` 恰恰要在同一个文件上
    /// 开一个可写候选图。
    ///
    /// 于是 grafeo 后端的 refresh 轮必须先放下读侧句柄（`close()` 落 checkpoint
    /// 并解锁），让 `prepare` / `persist` / `install_replacement` 走完，新句柄
    /// 由 install 装回来。这与 redb 无关：redb 的锁是 `acquire_graph_db_lock`
    /// 那种「短持有」的写锁，runtime 的只读句柄不占它。
    ///
    /// 本方法**不返回 `Result`**：关闭失败一律降级成
    /// `GRAPH_BACKEND_CLOSE_FAILED` 诊断挂到 `load_diagnostics` 上（见
    /// [`Self::close_current_graph_backend`]）。早先的签名带 `Result` 但三个分支
    /// 恒返回 `Ok(())`，注释却写「失败返回 Err、编排器有降级处理」——那是个
    /// 只会误导调用方的装饰性返回值，已去掉。
    ///
    /// **不变式**：返回后 `self.graph` 处于 `Closed`。调用方必须保证在
    /// [`Self::install_replacement`] 或 [`Self::reopen_graph_backend`] 之前
    /// **不读** runtime 图——`Closed` 上所有读路径都响亮报
    /// `GRAPH_BACKEND_CLOSED`，不会静默返回空图。
    pub fn release_graph_lock(&mut self) {
        match &self.graph {
            RuntimeGraphBackend::Redb(_) => {}
            #[cfg(feature = "grafeo-store")]
            RuntimeGraphBackend::Grafeo(_) => self.close_current_graph_backend(),
            // 已经释放过：幂等，不重复关闭。
            RuntimeGraphBackend::Closed => {}
        }
    }

    /// 从磁盘重开读侧句柄，把 `Closed` 的 runtime 拉回可用状态。
    ///
    /// 为什么需要这条出口：[`Self::release_graph_lock`] 之后，`prepare` /
    /// `prepare_replacement` / `persist` 任何一步失败都会让本轮提前返回，而那些
    /// 失败点里**没有候选图可以装回去**——候选图可能压根没打开，也可能已经在
    /// 失败路径上被丢弃。少了这条出口，`Closed` 就是永久的：之后每一轮 refresh
    /// 与每一次查询都只报 `GRAPH_BACKEND_CLOSED`，进程只能重启。
    ///
    /// 重开而不是回滚到旧句柄：旧句柄已经在 `release_graph_lock` 里 `close()` 掉
    /// （grafeo 的关闭不可逆，文件锁与 WAL 归属已交还），能拿回来的只有磁盘上的
    /// 那一份。因此**重开读回的是 durable 的真实内容**，不是被丢掉的内存态——
    /// 这正是同步 `persist` 失败后需要的结果：活图与 durable 一致，下一轮同一批
    /// 事件重新投递把差补齐（checkpoint 未推进）。
    ///
    /// 打开方式与加载期完全同源（[`Self::open_grafeo_graph_backend`] /
    /// `GraphDB::open_*`），不是「随手 `open` 一下」：错绑定、未绑定、marker 残缺
    /// 的库在这里仍然被拒载。
    ///
    /// 绑定取的是 **`backend_binding`**（这个句柄当初打开时用的那个），不是
    /// `project_binding`：后者是可变字段，可能在本轮中途被改坏（比如 diff-refresh
    /// 拿到一份错绑定的 runtime，`prepare` 因此失败）。恢复动作若跟着那份坏绑定
    /// 走，就会「因为绑定不对而重开失败」，把一次可恢复的失败变成永久不可用——
    /// 而这恰恰是恢复逻辑最该避免的事。没有 `backend_binding` 时（从未成功打开
    /// 过的句柄）才回落到 `project_binding`。
    ///
    /// 重开失败时 runtime 依然停在 `Closed`（没有更好的状态可选），错误原样上抛
    /// ——静默降级成某个默认后端才是真正会把「库读不到」伪装成「库是空的」。
    ///
    /// 只在 `Closed` 上动作：`Redb` / `Grafeo` 分支是 no-op（幂等），避免调用方
    /// 用「恢复」当成「重开一个已经好着的句柄」——那会多开一个句柄、撞上 grafeo
    /// 的独占文件锁。
    ///
    /// 返回 `true` 表示确实重开了一个句柄，`false` 表示原本就可用（no-op）。
    pub fn reopen_graph_backend(&mut self) -> Result<bool> {
        if !matches!(self.graph, RuntimeGraphBackend::Closed) {
            return Ok(false);
        }
        let binding = self
            .backend_binding
            .as_ref()
            .or(self.project_binding.as_ref());
        let reopened = if crate::graph_store::is_grafeo_db_path(&self.graph_db_path) {
            Self::open_grafeo_graph_backend(&self.graph_db_path, binding)?
        } else {
            RuntimeGraphBackend::Redb(match binding {
                Some(binding) => {
                    GraphDB::open_readonly_with_ownership(&self.graph_db_path, binding).map_err(
                        |error| anyhow::anyhow!("GraphDB bound reopen failed: {error:#}"),
                    )?
                }
                None => GraphDB::open_or_diagnostic(&self.graph_db_path).map_err(|e| {
                    anyhow::anyhow!(
                        "GraphDB reopen failed: {}",
                        serde_json::to_string(&e).unwrap_or_default()
                    )
                })?,
            })
        };
        self.graph = reopened;
        // M59 S2 P2-3 复核 P1-2：重开成功 ⇒ 摘掉此前的 `GRAPH_BACKEND_REOPEN_FAILED`。
        //
        // 那条诊断的语义是「**当下**装不回句柄，所有读路径都会失败」。句柄既然
        // 装回来了，它就成了一条僵尸诊断：`status()` 与每次 `query()` 都会把它
        // 当现行 warning 继续返回，调用方据此以为库仍不可用，而实际上早就恢复了。
        // 诊断要么真实、要么不存在，不能让一次已修复的失败长期挂在对外状态上。
        self.load_diagnostics
            .retain(|diag| diag.code != crate::diagnostics::CODE_GRAPH_BACKEND_REOPEN_FAILED);
        // 重开的句柄来自 durable，图内容可能与 `Closed` 之前的活图不同（正是
        // 失败轮的意义），账本与冲突结论必须按新句柄重算，不能留着旧口径。
        self.refresh_ownership_conflicts();
        Ok(true)
    }

    /// 关闭当前图后端句柄，把关闭失败降级为 `GRAPH_BACKEND_CLOSE_FAILED` 诊断。
    ///
    /// 只在句柄**即将被替换**时调用（`install_replacement`）。理由与取舍见那里的
    /// 文档注释：grafeo 的 `close()` 要落 checkpoint 并释放独占文件锁，这一步
    /// 失败不应把「durable 已提交、runtime 还是旧图」的调用方拖进 Err 半途。
    fn close_current_graph_backend(&mut self) {
        let closed = std::mem::replace(&mut self.graph, RuntimeGraphBackend::Closed);
        if let Err(message) = closed.take_and_close() {
            self.load_diagnostics
                .retain(|diag| diag.code != crate::diagnostics::CODE_GRAPH_BACKEND_CLOSE_FAILED);
            self.load_diagnostics
                .push(crate::diagnostics::envelope_diagnostic(
                    crate::diagnostics::CODE_GRAPH_BACKEND_CLOSE_FAILED,
                    1,
                    crate::output::schema::Location::default(),
                    format!(
                        "Graph backend handle was not closed cleanly before replacement; checkpoint or file lock may still be pending: {message}"
                    ),
                ));
        }
    }

    /// M58.3 PR2：整体替换 `load_diagnostics` 中的 scanner 诊断段（SCANNER_* code）。
    ///
    /// diff-refresh 在 install/persist 之后由编排器以「durable + pending overlay」
    /// 的全库口径调用，使 live status/query 立即反映修复或新变坏的文件；
    /// hydrate 等其他 code 的诊断保持不动。
    /// M58.3 复核返修：替换同时清除 `SCANNER_DIAGNOSTICS_REFRESH_FAILED`
    /// warning（成功刷新即证明缓存口径已最新）。
    /// M58.3 复核返修（P1-1）：同时清除 `SCANNER_DIAGNOSTICS_LOAD_FAILED`——
    /// 刷新成功说明 durable entries 此刻可读可合并，加载期失败的成因已消失。
    pub fn replace_scanner_diagnostics(
        &mut self,
        scanner_diagnostics: Vec<crate::output::Diagnostic>,
    ) {
        replace_scanner_diagnostics_segment(&mut self.load_diagnostics, scanner_diagnostics);
    }

    /// 释放窗口内暂存「本轮即将提交的 durable scanner 诊断 entry」。
    ///
    /// 只该由 diff-refresh 在 `release_graph_lock()` 之后、`install_replacement`
    /// 之间调用：那一段 runtime 图是 `Closed`，读它没有结论。传 `None` 清除暂存，
    /// 恢复「读图」语义（窗口结束时必须清，否则之后一直读这份过期快照）。
    pub fn stage_pending_scanner_entries(&mut self, entries: Option<Vec<(String, Vec<u8>)>>) {
        self.pending_scanner_entries = entries;
    }

    /// 释放窗口内暂存的 per-file scanner 诊断 entry（`None` 表示没有暂存）。
    ///
    /// 与 [`Self::stage_pending_scanner_entries`] 成对使用：窗口内的调用方读它，
    /// 而不是去读已被取走图句柄的 `graph`。
    pub fn staged_scanner_entries(&self) -> Option<&[(String, Vec<u8>)]> {
        self.pending_scanner_entries.as_deref()
    }

    /// M59 S2 P2-3 复核（P0-1）：重开读侧句柄失败时记录稳定 warning。
    ///
    /// 走到这里意味着 runtime **此刻**不可用（所有读路径报
    /// `GRAPH_BACKEND_CLOSED`），所以必须留下诊断，而不是只把错误吞进一次性的
    /// `Err`。同 code 先移除再追加，重复失败不堆叠。
    ///
    /// 「此刻」而不是「直至进程结束」：恢复入口不止这一处，
    /// `reopen_graph_backend` 在本次调用、下一轮 `refresh_once` 开头、以及
    /// 「释放窗口」的 guard `Drop` 里都会再试一遍；任一成功即由
    /// `reopen_graph_backend` 摘掉本条诊断（见那里的 retain）。
    pub fn mark_graph_backend_reopen_failed(&mut self, error: &anyhow::Error) {
        self.load_diagnostics
            .retain(|diag| diag.code != crate::diagnostics::CODE_GRAPH_BACKEND_REOPEN_FAILED);
        self.load_diagnostics
            .push(crate::diagnostics::envelope_diagnostic(
                crate::diagnostics::CODE_GRAPH_BACKEND_REOPEN_FAILED,
                1,
                crate::output::schema::Location::default(),
                format!(
                    "Graph backend handle could not be reinstalled after the diff-refresh replacement window; every further query will fail with {CLOSED_BACKEND_MESSAGE}: {error:#}"
                ),
            ));
    }

    /// M58.3 复核返修：live scanner 诊断缓存刷新失败时记录稳定 warning。
    ///
    /// 同 code 先移除再追加，重复失败不堆叠；message 携带错误概要。
    /// 成功刷新由 `replace_scanner_diagnostics` 清除该 warning。
    pub fn mark_scanner_diagnostics_refresh_failed(&mut self, error: &anyhow::Error) {
        self.load_diagnostics.retain(|diag| {
            diag.code != crate::diagnostics::CODE_SCANNER_DIAGNOSTICS_REFRESH_FAILED
        });
        self.load_diagnostics.push(crate::diagnostics::envelope_diagnostic(
            crate::diagnostics::CODE_SCANNER_DIAGNOSTICS_REFRESH_FAILED,
            1,
            crate::output::schema::Location::default(),
            format!(
                "Scanner diagnostics cache refresh failed, cached SCANNER_* diagnostics may be stale: {error:#}"
            ),
        ));
    }

    /// M59-2 C：从当前账本重算来源冲突，并同步进 `load_diagnostics` 与状态字段。
    ///
    /// 冲突是**可恢复、可更新**的持久状态：修复文件后随账本重算消失，重启后
    /// 由加载期重算恢复。它进 `status.load_diagnostics` 与查询响应，因此任何
    /// 入口（scan / prepare / diff-refresh / 重启）看到的口径一致。
    ///
    /// **`Closed` 态直接返回**（M59 S2 P2-3 复核 P1-3）：`ownership_ledgers()`
    /// 在 `Closed` 上返回 `None`，而 `None` 的既有语义是「未启用 ownership」。
    /// 若照旧走 `.unwrap_or_default()`，一次「读不到账本」就会被算成「零冲突」，
    /// 并通过 `set_ownership_conflicts` 把已经存在的
    /// `GRAPH_OWNERSHIP_CONFLICT` 诊断**清空**——恢复句柄之后，真实冲突要等
    /// 下一次账本重算才会重新出现，这中间 status/query 一直谎称无冲突。
    ///
    /// 「读不到」与「没有冲突」是两件事，前者不能得出任何结论，只能保持原判。
    /// 句柄装回来后由 `install_replacement` / `reopen_graph_backend` 再调一次，
    /// 那时才有结论。
    pub fn refresh_ownership_conflicts(&mut self) {
        if self.graph.is_closed() {
            return;
        }
        let conflicts = self
            .graph
            .ownership_ledgers()
            .map(crate::ownership::ledger_definition_conflicts)
            .unwrap_or_default();
        self.set_ownership_conflicts(conflicts);
    }

    /// 写入冲突状态并重建其在 `load_diagnostics` 中的诊断段（同 code 先清后加）。
    fn set_ownership_conflicts(&mut self, conflicts: Vec<crate::ownership::OwnershipConflict>) {
        self.load_diagnostics
            .retain(|diag| diag.code != crate::diagnostics::CODE_GRAPH_OWNERSHIP_CONFLICT);
        self.load_diagnostics
            .extend(crate::scanner::indexer::ownership_conflict_diagnostics(
                &conflicts,
            ));
        self.ownership_conflicts = conflicts;
    }

    /// 当前冲突节点 id（供上层报告与测试断言）。
    pub fn ownership_conflict_node_ids(&self) -> Vec<String> {
        self.ownership_conflicts
            .iter()
            .map(|conflict| conflict.node_id.clone())
            .collect()
    }

    /// 构建单条 page logic warm cache 条目（不写回 read model）。
    fn build_page_logic_cache_entry(
        &self,
        page_id: &str,
        budget: &str,
    ) -> Result<crate::query::PageLogicAvailabilityCache> {
        let Some(read_model) = self.read_model.as_ref() else {
            return Err(anyhow::anyhow!(
                "page logic availability warm requires long-lived runtime read model"
            ));
        };
        crate::query::build_page_logic_availability_cache(
            &self.graph,
            read_model.dense_graph.as_deref(),
            page_id,
            self.project_dir.as_deref(),
            budget,
            Some(read_model.availability_facts.as_ref()),
        )
    }

    /// 写入单条 page logic warm cache（原地更新，避免深拷贝整个 map）。
    fn insert_page_logic_cache_entry(
        &mut self,
        page_id: &str,
        budget: &str,
        cache: crate::query::PageLogicAvailabilityCache,
    ) -> Result<()> {
        let key = RuntimeReadModel::page_logic_availability_key(page_id, budget);
        self.insert_page_logic_cache_entries(vec![(key, cache)])
    }

    /// 批量写入 page logic warm cache（一次结构性写入）。
    fn insert_page_logic_cache_entries(
        &mut self,
        entries: Vec<(String, crate::query::PageLogicAvailabilityCache)>,
    ) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        let Some(read_model) = self.read_model.as_mut() else {
            return Err(anyhow::anyhow!(
                "page logic availability warm requires long-lived runtime read model"
            ));
        };
        let model = Self::unique_read_model_mut(read_model)?;
        for (key, cache) in entries {
            model.page_logic_availability.insert(key, cache);
        }
        record_page_logic_cache_structural_write();
        Ok(())
    }

    /// 获取唯一持有的 `RuntimeReadModel` 可变引用；若存在额外 Arc 持有者则仅克隆 warm cache map。
    fn unique_read_model_mut(
        read_model: &mut Arc<RuntimeReadModel>,
    ) -> Result<&mut RuntimeReadModel> {
        if Arc::strong_count(read_model) == 1 {
            return Ok(Arc::get_mut(read_model)
                .expect("unique Arc<RuntimeReadModel> must allow in-place mutation"));
        }
        let snapshot = Arc::clone(read_model);
        let page_logic_availability = snapshot.page_logic_availability.clone();
        #[cfg(feature = "cli-local")]
        PAGE_LOGIC_CACHE_MAP_CLONE_ELEMENTS.with(|counter| {
            counter.set(counter.get() + page_logic_availability.len());
        });
        *read_model = Arc::new(RuntimeReadModel {
            dense_graph: snapshot.dense_graph.clone(),
            availability_facts: Arc::clone(&snapshot.availability_facts),
            page_dependency_index: Arc::clone(&snapshot.page_dependency_index),
            page_logic_availability,
        });
        Ok(Arc::get_mut(read_model).expect("fresh Arc must be uniquely owned"))
    }

    /// 执行查询，复用内存中的 graph
    ///
    /// M38 统一入口：支持所有已加载 graphdb 后的运行期工具命令。
    pub fn query(&mut self, request: RuntimeQueryRequest) -> Result<RuntimeQueryResponse> {
        use crate::tool_contract::ToolCommand;
        let total_start = Instant::now();
        let mut diagnostics = Vec::new();
        #[cfg(feature = "telemetry")]
        let command_label = format!("{:?}", request.command);
        #[cfg(feature = "telemetry")]
        let (telemetry_nodes, telemetry_edges, telemetry_unavailable) =
            self.telemetry_graph_sizes();
        #[cfg(feature = "telemetry")]
        let query_span = crate::telemetry::runtime_query_span(
            &command_label,
            &request.target,
            &request.budget,
            request.intent.as_deref(),
            request.human,
            telemetry_nodes,
            telemetry_edges,
        );
        // C-P1-1：图后端不可用时把原因挂到 span 上，`0/0` 不再孤零零地看起来
        // 像空库。
        #[cfg(feature = "telemetry")]
        if let Some(reason) = telemetry_unavailable.as_deref() {
            crate::telemetry::record_graph_backend_unavailable(&query_span, reason);
        }
        #[cfg(feature = "telemetry")]
        let _query_guard = query_span.enter();

        // ReloadGraph / CheckReload 需要可变借用 self，在 match 之前单独处理
        if request.command == ToolCommand::ReloadGraph {
            let result = match self.reload() {
                Ok(()) => {
                    diagnostics.push("GRAPH_RELOADED".to_string());
                    serde_json::to_value(self.status())?
                }
                Err(e) => {
                    diagnostics.push("GRAPH_RELOAD_FAILED".to_string());
                    serde_json::json!({
                        "ok": false,
                        "error": format!("{}", e),
                        "diagnostics": vec!["GRAPH_RELOAD_FAILED"],
                    })
                }
            };
            let query_compute_ms = total_start.elapsed().as_millis();
            diagnostics.push(format!(
                "Query compute: {} ms before response processing",
                query_compute_ms
            ));
            let response = ResponseProcessor::runtime_response(
                result,
                diagnostics,
                0,
                query_compute_ms,
                total_start,
            )?;
            #[cfg(feature = "telemetry")]
            crate::telemetry::record_runtime_response(
                &query_span,
                &command_label,
                &request.budget,
                &response.timing,
            );
            return Ok(response);
        }

        if request.command == ToolCommand::CheckReload {
            let result = match self.reload_if_changed() {
                Ok(crate::runtime::ReloadResult::Reloaded) => {
                    diagnostics.push("GRAPH_RELOADED".to_string());
                    serde_json::json!({
                        "reloaded": true,
                        "status": self.status(),
                        "diagnostics": vec!["GRAPH_RELOADED"],
                    })
                }
                Ok(crate::runtime::ReloadResult::Unchanged) => {
                    diagnostics.push("GRAPH_UNCHANGED".to_string());
                    serde_json::json!({
                        "reloaded": false,
                        "status": self.status(),
                        "diagnostics": vec!["GRAPH_UNCHANGED"],
                    })
                }
                Ok(crate::runtime::ReloadResult::ReloadFailed { error }) => {
                    diagnostics.push("GRAPH_RELOAD_FAILED".to_string());
                    serde_json::json!({
                        "reloaded": false,
                        "error": error,
                        "diagnostics": vec!["GRAPH_RELOAD_FAILED"],
                    })
                }
                Err(e) => {
                    diagnostics.push("GRAPH_RELOAD_FAILED".to_string());
                    serde_json::json!({
                        "reloaded": false,
                        "error": format!("{}", e),
                        "diagnostics": vec!["GRAPH_RELOAD_FAILED"],
                    })
                }
            };
            let query_compute_ms = total_start.elapsed().as_millis();
            diagnostics.push(format!(
                "Query compute: {} ms before response processing",
                query_compute_ms
            ));
            let response = ResponseProcessor::runtime_response(
                result,
                diagnostics,
                0,
                query_compute_ms,
                total_start,
            )?;
            #[cfg(feature = "telemetry")]
            crate::telemetry::record_runtime_response(
                &query_span,
                &command_label,
                &request.budget,
                &response.timing,
            );
            return Ok(response);
        }

        let query_start = Instant::now();
        #[cfg(feature = "telemetry")]
        let query_compute_span = tracing::info_span!(
            "metadata_checker.stage.query_compute",
            "metadata_checker.command" = %command_label,
            "metadata_checker.target" = %request.target,
        );
        #[cfg(feature = "telemetry")]
        let query_compute_guard = query_compute_span.enter();
        let mut result = match request.command {
            ToolCommand::DiffRefresh => {
                // diff_refresh 不经 RuntimeQueryRequest 通路执行（stdio handler
                // 与 CLI one-shot 已先行拦截），到达此处一律视为协议错误。
                return Err(anyhow::anyhow!(
                    "DIFF_REFRESH_CONTEXT_REQUIRED: diff_refresh is not a runtime query command"
                ));
            }
            ToolCommand::AdviseQuery => {
                let question_kind = request.intent.as_deref().unwrap_or("auto");
                let page_scope = request.page_scope.as_deref();
                crate::answer_contract::build_advise_query_output(
                    &request.target,
                    page_scope,
                    question_kind,
                    &request.budget,
                )
            }
            ToolCommand::ExplainCondition => {
                let intent = crate::explain::TraversalIntent::parse(
                    request.intent.as_deref().unwrap_or("auto"),
                )?;
                let retrieval_strategy = runtime_graph_retrieval_strategy()?;
                crate::explain::build_explain_condition_output_with_intent_and_retrieval(
                    &self.graph,
                    &request.target,
                    &request.budget,
                    intent,
                    retrieval_strategy,
                )?
            }
            ToolCommand::QueryModel => crate::query::build_query_model_output(
                &self.graph,
                &request.target,
                &request.budget,
            )?,
            ToolCommand::QueryPageLogic => {
                let project_dir = self.project_dir.as_deref();
                let availability_cache = self.read_model.as_ref().and_then(|model| {
                    model.page_logic_availability(&request.target, &request.budget)
                });
                let materialized_availability = self
                    .read_model
                    .as_ref()
                    .map(|model| model.availability_facts.as_ref());
                crate::query::build_query_page_logic_output_with_availability_cache(
                    &self.graph,
                    self.read_model
                        .as_ref()
                        .and_then(|model| model.dense_graph.as_deref())
                        .or(self.dense_snapshot.as_deref()),
                    availability_cache,
                    materialized_availability,
                    &request.target,
                    project_dir,
                    &request.budget,
                )?
            }
            ToolCommand::Explain => {
                crate::explain::build_explain_output(&self.graph, &request.target)?
            }
            ToolCommand::Context => {
                let depth = request.depth.unwrap_or(1);
                crate::context::build_context_output(
                    &self.graph,
                    &request.target,
                    depth,
                    &request.budget,
                )?
            }
            ToolCommand::Find => serde_json::to_value(crate::query::find_nodes(
                &self.graph,
                &request.target,
                None,
                20,
            )?)?,
            ToolCommand::FindPage => serde_json::to_value(crate::query::find_nodes(
                &self.graph,
                &request.target,
                Some("page"),
                20,
            )?)?,
            ToolCommand::FindModel => serde_json::to_value(crate::query::find_nodes(
                &self.graph,
                &request.target,
                Some("model"),
                20,
            )?)?,
            ToolCommand::FindComponent => serde_json::to_value(crate::query::find_nodes(
                &self.graph,
                &request.target,
                Some("component"),
                20,
            )?)?,
            ToolCommand::QueryPage => {
                crate::query::build_query_page_output(&self.graph, &request.target)?
            }
            ToolCommand::QueryCross => {
                let (page_a, page_b) =
                    crate::tool_contract::parse_query_cross_target(&request.target)?;
                crate::query::build_query_cross_output(&self.graph, &page_a, &page_b)?
            }
            ToolCommand::QueryDataflow => {
                crate::query::build_query_dataflow_output(&self.graph, &request.target)?
            }
            ToolCommand::ReloadGraph | ToolCommand::CheckReload => {
                unreachable!("ReloadGraph and CheckReload handled before match")
            }
            ToolCommand::Status => {
                let status = self.status();
                serde_json::to_value(status)?
            }
        };
        #[cfg(feature = "telemetry")]
        drop(query_compute_guard);
        let query_compute_ms = query_start.elapsed().as_millis();

        if request.human {
            match request.command {
                ToolCommand::ExplainCondition => {
                    let human_text =
                        crate::explain::render_explain_condition_human(&result, &request.target);
                    if let Some(obj) = result.as_object_mut() {
                        obj.insert(
                            "human_summary".to_string(),
                            serde_json::Value::String(human_text),
                        );
                    }
                }
                _ => {
                    diagnostics.push("HUMAN_MODE_NOT_SUPPORTED".to_string());
                }
            }
        }

        diagnostics.push(format!(
            "Query compute: {} ms before response processing",
            query_compute_ms
        ));

        // PR1：所有查询响应置顶 hydrate 诊断（GRAPH_DB_PARTIAL_HYDRATE 闸门）
        // 置顶且 confidence 取「现有 level 与 partial 的更严重者」（reduced > partial > full）。
        if !self.load_diagnostics.is_empty() {
            // 将结构化 load_diagnostics 置顶合并进 result 的 diagnostics 数组
            if let Some(obj) = result.as_object_mut() {
                let slot = obj
                    .entry("diagnostics")
                    .or_insert_with(|| serde_json::json!([]));
                if let Some(arr) = slot.as_array_mut() {
                    merge_load_diagnostics_ahead(&self.load_diagnostics, arr);
                }
                let codes: Vec<String> = self
                    .load_diagnostics
                    .iter()
                    .map(|d| d.code.clone())
                    .collect();
                let has_partial = codes
                    .iter()
                    .any(|c| c == crate::diagnostics::CODE_GRAPH_DB_PARTIAL_HYDRATE);
                if has_partial {
                    if let Some(summary) = obj.get_mut("summary").and_then(|s| s.as_object_mut()) {
                        // M58.3 复核返修：level 取「现有与 partial 的更严重者」并用规范
                        // 构造函数重建整块（level/statement/reasons 一致），
                        // reasons 登记 GRAPH_DB_PARTIAL_HYDRATE；reduced 不被反向升级，
                        // 无既有块时同样生成规范形态（reasons 数组而非 reason 标量）。
                        let existing = summary.get("confidence").cloned();
                        summary.insert(
                            "confidence".to_string(),
                            crate::output::answer_effect::confidence_value_with_extra(
                                existing.as_ref(),
                                &[crate::diagnostics::CODE_GRAPH_DB_PARTIAL_HYDRATE],
                            ),
                        );
                    }
                }
            }
            // 外层 RuntimeQueryResponse diagnostics 也追加可读字符串版本
            for diag in &self.load_diagnostics {
                diagnostics.push(format!("{}: {}", diag.code, diag.message));
            }
        }

        let mut response = ResponseProcessor::runtime_response(
            result,
            diagnostics,
            0,
            query_compute_ms,
            total_start,
        )?;
        response.diagnostics.push(format!(
            "Response processed: serialize {} ms, total {} ms",
            response.timing.serialize_ms, response.timing.total_ms
        ));
        #[cfg(feature = "telemetry")]
        crate::telemetry::record_runtime_response(
            &query_span,
            &command_label,
            &request.budget,
            &response.timing,
        );
        Ok(response)
    }

    /// profiling 专用：执行 QueryPageLogic 并返回 page logic 归因 counters。
    ///
    /// 不改变默认 `query()` 契约；仅供 benchmark / perf_report 验证 B1/B2 集成。
    #[cfg(feature = "cli-local")]
    pub fn query_page_logic_profiled(
        &mut self,
        target: &str,
        budget: &str,
    ) -> Result<(
        crate::response_processor::RuntimeQueryResponse,
        crate::perf_profile::PerfProfile,
    )> {
        let total_start = Instant::now();
        let query_start = Instant::now();
        let availability_cache = self
            .read_model
            .as_ref()
            .and_then(|model| model.page_logic_availability(target, budget));
        let materialized_availability = self
            .read_model
            .as_ref()
            .map(|model| model.availability_facts.as_ref());
        let dense_snapshot = self
            .read_model
            .as_ref()
            .and_then(|model| model.dense_graph.as_deref())
            .or(self.dense_snapshot.as_deref());
        let (result, profile) =
            crate::query::build_query_page_logic_output_profiled_with_availability_cache(
                &self.graph,
                dense_snapshot,
                availability_cache,
                materialized_availability,
                target,
                self.project_dir.as_deref(),
                budget,
            )?;
        let query_compute_ms = query_start.elapsed().as_millis();
        let response = ResponseProcessor::runtime_response(
            result,
            Vec::new(),
            0,
            query_compute_ms,
            total_start,
        )?;
        Ok((response, profile))
    }

    /// 获取当前 graphdb 文件指纹
    pub fn current_fingerprint(&self) -> Result<GraphFingerprint> {
        let path = &self.graph_db_path;
        let (mtime, size) = std::fs::metadata(path)
            .map(|m| (m.modified().ok(), m.len()))
            .unwrap_or((None, 0));
        let prefix_hash = compute_prefix_hash(path, 4096);
        Ok(GraphFingerprint {
            path: path.clone(),
            mtime,
            size,
            content_prefix_hash: prefix_hash,
        })
    }

    /// 检查 graphdb 文件是否发生变化
    pub fn is_graph_changed(&self) -> Result<bool> {
        let current = self.current_fingerprint()?;
        let changed = current.size != self.graph_fingerprint.size
            || current.mtime != self.graph_fingerprint.mtime
            || current.content_prefix_hash != self.graph_fingerprint.content_prefix_hash;
        Ok(changed)
    }

    /// 如果 graphdb 发生变化则 reload，返回明确的结果枚举
    pub fn reload_if_changed(&mut self) -> Result<ReloadResult> {
        if self.is_graph_changed()? {
            match self.reload() {
                Ok(()) => Ok(ReloadResult::Reloaded),
                Err(e) => {
                    let err = format!("{}", e);
                    self.last_reload_error = Some(err.clone());
                    Ok(ReloadResult::ReloadFailed { error: err })
                }
            }
        } else {
            Ok(ReloadResult::Unchanged)
        }
    }

    /// 安全 reload：先加载新图，成功后再替换旧图
    pub fn reload(&mut self) -> Result<()> {
        // M59-3 C3：grafeo 后端独占文件锁，「先开新句柄成功再换旧图」的安全
        // 次序在物理上不成立——新句柄打不开被本进程锁住的文件，改成「先关旧
        // 再开新」又破坏失败后旧 runtime 继续服务的语义。显式 bail 比让
        // GrafeoDB 报锁错误更可读；进程内要拿新图请新建 runtime。
        //
        // M59 S2 P2-3 不改变这条边界：`.grafeo` 上的图更新走 diff-refresh 的
        // `install_replacement`（它在同一进程内把**候选句柄**装成活图，不重新
        // 打开同一路径），而不是 `reload`。二者不是同一件事——reload 重开磁盘
        // 文件，install 移交内存句柄；前者在 grafeo 上物理不成立，后者成立。
        if crate::graph_store::is_grafeo_db_path(&self.graph_db_path) {
            anyhow::bail!(
                "GRAPH_BACKEND_UNSUPPORTED: runtime reload 尚未支持 grafeo 后端\
                 （独占文件锁下新句柄无法与旧句柄共存）；请丢弃本 runtime 后重新 load"
            );
        }
        let project_dir = self.project_dir.clone();
        match Self::load_with_project_dir_internal(
            &self.graph_db_path,
            project_dir.as_deref(),
            self.runtime_mode,
            self.project_binding.as_ref(),
        ) {
            Ok(new_runtime) => {
                self.graph = new_runtime.graph;
                self.loaded_at = new_runtime.loaded_at;
                self.graph_file_mtime = new_runtime.graph_file_mtime;
                self.graph_file_size = new_runtime.graph_file_size;
                self.project_binding = new_runtime.project_binding;
                self.backend_binding = new_runtime.backend_binding;
                self.load_count = new_runtime.load_count;
                self.graph_load_ms = new_runtime.graph_load_ms;
                self.graph_fingerprint = new_runtime.graph_fingerprint;
                self.project_dir = new_runtime.project_dir;
                self.dense_snapshot = new_runtime.dense_snapshot;
                self.dense_snapshot_build_ms = new_runtime.dense_snapshot_build_ms;
                self.availability_facts_build_ms = new_runtime.availability_facts_build_ms;
                self.page_dependency_index_build_ms = new_runtime.page_dependency_index_build_ms;
                self.dense_snapshot_enabled = new_runtime.dense_snapshot_enabled;
                self.runtime_mode = new_runtime.runtime_mode;
                self.read_model = new_runtime.read_model;
                self.read_model_build_ms = new_runtime.read_model_build_ms;
                self.load_diagnostics = new_runtime.load_diagnostics;
                self.reload_count += 1;
                self.last_reload_error = None;
                Ok(())
            }
            Err(e) => {
                let err_msg = format!("reload failed: {}", e);
                self.last_reload_error = Some(err_msg.clone());
                Err(anyhow::anyhow!("{}", err_msg))
            }
        }
    }

    /// 获取当前 runtime 状态快照
    ///
    /// M59 S2 P2-3 复核（C-P1-1）：图后端读不出计数时**不再**用
    /// `unwrap_or_default()` 把它铺成 `0/0`。`0/0` 与「空库」在消费侧无法区分，
    /// 而 `Closed` 恰恰不是空库——它是「句柄被取走、这一轮还没装回来」。把
    /// `GRAPH_BACKEND_CLOSED` 写进 `last_reload_error` 是唯一能让调用方看见真相
    /// 的字段（`node_count` / `edge_count` 的类型不能再变成 `Option`，那会改机器
    /// 契约）。计数仍报 0，但不再是「看起来像空库的 0」。
    pub fn status(&self) -> RuntimeStatus {
        let loaded_at_secs = self
            .loaded_at
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        // 两个计数要么都读到，要么都记不可用：只报「节点 0、边 3」这种半真
        // 结果比报错更难查。
        let (node_count, edge_count, backend_error) = match (
            crate::graph_store::GraphReadStore::node_count(&self.graph),
            crate::graph_store::GraphReadStore::edge_count(&self.graph),
        ) {
            (Ok(nodes), Ok(edges)) => (nodes, edges, None),
            (node_error, edge_error) => (
                0,
                0,
                Some(format!(
                    "GRAPH_BACKEND_UNAVAILABLE: status counts unavailable: {}{}",
                    node_error
                        .err()
                        .map(|error| format!("node_count: {error}; "))
                        .unwrap_or_default(),
                    edge_error
                        .err()
                        .map(|error| format!("edge_count: {error}"))
                        .unwrap_or_default(),
                )),
            ),
        };
        RuntimeStatus {
            graph_db_path: self.graph_db_path.clone(),
            loaded_at: loaded_at_secs,
            load_count: self.load_count,
            reload_count: self.reload_count,
            node_count,
            edge_count,
            graph_file_mtime: self.graph_file_mtime,
            graph_file_size: self.graph_file_size,
            // 图后端不可用的原因不能被「上次 reload 成功」抹掉：两者同时存在时
            // 都要报，先报不可用（它是当下事实，reload 错误是历史）。
            last_reload_error: backend_error.or_else(|| self.last_reload_error.clone()),
            runtime_mode: self.runtime_mode,
            read_model_ready: self.read_model.is_some(),
            load_diagnostics: self.load_diagnostics.clone(),
        }
    }

    /// telemetry 用的图规模：读不到就如实标不可用，不报 `0/0`。
    ///
    /// span 字段是 `u64`，没法表达「没有值」，因此不可用时把节点/边都记 0 并
    /// **额外**把原因写进 `metadata_checker.graph.backend_unavailable` 字段——
    /// 只看计数的看板会把 `0/0` 读成空库，带上这条字段就不会。
    ///
    /// 门控与调用点一致（`telemetry`）：本函数唯一的消费者是 `query()` 里的
    /// span 记录，而那段本身就在 `#[cfg(feature = "telemetry")]` 下。把它开成
    /// `any(telemetry, cli-local)` 只会让只开 `cli-local` 的构建多一个
    /// `dead_code` 警告——那正是本包要清掉的东西。`status()` 不经过这里：
    /// 它自己把不可用原因写进 `last_reload_error`，那条出口与 telemetry 无关。
    #[cfg(feature = "telemetry")]
    fn telemetry_graph_sizes(&self) -> (usize, usize, Option<String>) {
        match (
            crate::graph_store::GraphReadStore::node_count(&self.graph),
            crate::graph_store::GraphReadStore::edge_count(&self.graph),
        ) {
            (Ok(nodes), Ok(edges)) => (nodes, edges, None),
            (node_error, edge_error) => (
                0,
                0,
                Some(
                    node_error
                        .err()
                        .map(|error| format!("{error}"))
                        .or_else(|| edge_error.err().map(|error| format!("{error}")))
                        .unwrap_or_else(|| CLOSED_BACKEND_MESSAGE.to_string()),
                ),
            ),
        }
    }
}

/// 记录 page logic warm 结构性写入。
fn record_page_logic_cache_structural_write() {
    #[cfg(feature = "cli-local")]
    PAGE_LOGIC_CACHE_WARM_STRUCTURAL_WRITES.with(|counter| {
        counter.set(counter.get() + 1);
    });
}

/// 重置 warm cache 观测计数器（测试用）。
#[cfg(feature = "cli-local")]
pub fn reset_page_logic_cache_write_counters() {
    PAGE_LOGIC_CACHE_WARM_STRUCTURAL_WRITES.with(|counter| counter.set(0));
    PAGE_LOGIC_CACHE_MAP_CLONE_ELEMENTS.with(|counter| counter.set(0));
}

/// 读取 warm 结构性写入次数（测试用）。
#[cfg(feature = "cli-local")]
pub fn page_logic_cache_warm_structural_writes() -> usize {
    PAGE_LOGIC_CACHE_WARM_STRUCTURAL_WRITES.with(|counter| counter.get())
}

/// 读取 warm cache HashMap 深拷贝元素累计（测试用，应为 0）。
#[cfg(feature = "cli-local")]
pub fn page_logic_cache_map_clone_elements() -> usize {
    PAGE_LOGIC_CACHE_MAP_CLONE_ELEMENTS.with(|counter| counter.get())
}

#[cfg(test)]
mod tests {
    //! M58.3 复核返修（P1-2）：`merge_load_diagnostics_ahead` 合并语义回归。
    use super::*;

    fn envelope_json(code: &str, message: &str) -> serde_json::Value {
        serde_json::to_value(crate::diagnostics::envelope_diagnostic(
            code,
            1,
            crate::output::Location::default(),
            message,
        ))
        .expect("信封诊断序列化不应失败")
    }

    fn codes_of(entries: &[serde_json::Value]) -> Vec<&str> {
        entries
            .iter()
            .filter_map(|entry| entry.get("code").and_then(|v| v.as_str()))
            .collect()
    }

    /// load 侧置顶在前，result 自带条目原序保留在后，一条不丢。
    #[test]
    fn merge_prepends_load_diagnostics_and_keeps_every_result_entry() {
        let load = vec![
            crate::diagnostics::envelope_diagnostic(
                crate::diagnostics::CODE_GRAPH_DB_PARTIAL_HYDRATE,
                3,
                crate::output::Location::default(),
                "partial hydrate",
            ),
            crate::diagnostics::envelope_diagnostic(
                crate::diagnostics::CODE_GRAPH_DB_NODE_DECODE_FAILED,
                1,
                crate::output::Location::default(),
                "bad node row",
            ),
        ];
        // 查询结果自带同 code 多条（每条未解析导航一条）+ 一个其他 code
        let mut result_side = vec![
            envelope_json("UNRESOLVED_PAGE_NAVIGATION", "nav to page A missing"),
            envelope_json("UNRESOLVED_PAGE_NAVIGATION", "nav to page B missing"),
            envelope_json("UNKNOWN_ACTION_TYPE", "unknown action type 'x'"),
        ];

        merge_load_diagnostics_ahead(&load, &mut result_side);

        assert_eq!(
            codes_of(&result_side),
            vec![
                "GRAPH_DB_PARTIAL_HYDRATE",
                "GRAPH_DB_NODE_DECODE_FAILED",
                "UNRESOLVED_PAGE_NAVIGATION",
                "UNRESOLVED_PAGE_NAVIGATION",
                "UNKNOWN_ACTION_TYPE",
            ],
            "load 置顶 + 查询侧同 code 多条全保留: {result_side:?}"
        );
    }

    /// M59-2 B：整段替换必须覆盖**所有** `SCANNER_*` code，而不是逐个列举。
    ///
    /// 旧实现逐个列 code，漏掉 `SCANNER_FILE_PARSE_FAILED`：坏文件修好之后，
    /// 本轮合并结果里已无该 code，但旧条目被保留下来，status/query 继续声称
    /// 「图内容是陈旧的」——比诊断缺失更糟，它断言了一个已经不存在的问题。
    #[test]
    fn replace_scanner_diagnostics_drops_every_scanner_code() {
        let load_diagnostics = vec![
            crate::diagnostics::envelope_diagnostic(
                crate::diagnostics::CODE_SCANNER_FILE_PARSE_FAILED,
                1,
                crate::output::Location::default(),
                "stale parse failure",
            ),
            crate::diagnostics::envelope_diagnostic(
                crate::diagnostics::CODE_SCANNER_DIAGNOSTICS_REFRESH_FAILED,
                1,
                crate::output::Location::default(),
                "cache may be stale",
            ),
            // 非 SCANNER_ 段必须原样留着：整段替换只针对 scanner 诊断
            crate::diagnostics::envelope_diagnostic(
                crate::diagnostics::CODE_GRAPH_DB_PARTIAL_HYDRATE,
                3,
                crate::output::Location::default(),
                "partial hydrate",
            ),
        ];

        // 本轮合并结果：只含一条 unrelated 的 SCANNER_ 诊断（新变坏的文件）
        let replacement = vec![crate::diagnostics::envelope_diagnostic(
            crate::diagnostics::CODE_SCANNER_DUPLICATE_COMPONENT_ID,
            1,
            crate::output::Location::default(),
            "duplicate ids",
        )];
        let mut runtime_holder = load_diagnostics;
        replace_scanner_diagnostics_segment(&mut runtime_holder, replacement);

        let codes: Vec<&str> = runtime_holder
            .iter()
            .map(|diagnostic| diagnostic.code.as_str())
            .collect();
        assert_eq!(
            codes,
            vec![
                crate::diagnostics::CODE_GRAPH_DB_PARTIAL_HYDRATE,
                crate::diagnostics::CODE_SCANNER_DUPLICATE_COMPONENT_ID,
            ],
            "替换后只应剩非 SCANNER_ 段与本轮新段：{codes:?}"
        );
    }

    /// 替换进来的空集合必须让所有 `SCANNER_*` 诊断消失（文件修好 = 无 scanner 问题）。
    #[test]
    fn replace_scanner_diagnostics_with_empty_clears_stale_warning() {
        let mut load_diagnostics = vec![
            crate::diagnostics::envelope_diagnostic(
                crate::diagnostics::CODE_SCANNER_FILE_PARSE_FAILED,
                1,
                crate::output::Location::default(),
                "stale parse failure",
            ),
            crate::diagnostics::envelope_diagnostic(
                crate::diagnostics::CODE_GRAPH_DB_PARTIAL_HYDRATE,
                3,
                crate::output::Location::default(),
                "partial hydrate",
            ),
        ];
        replace_scanner_diagnostics_segment(&mut load_diagnostics, Vec::new());
        assert!(
            !load_diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code.starts_with("SCANNER_")),
            "无辜的 SCANNER_ 诊断必须随空替换一起消失：{load_diagnostics:?}"
        );
        assert_eq!(
            load_diagnostics
                .iter()
                .map(|diagnostic| diagnostic.code.as_str())
                .collect::<Vec<_>>(),
            vec![crate::diagnostics::CODE_GRAPH_DB_PARTIAL_HYDRATE],
            "非 SCANNER_ 段不受影响"
        );
    }

    /// 跨来源同 code 不去重：code 本身即来源标识，同一 code 契约上只在一处产生；
    /// 若契约被破坏，保留双份是 fail-visible，优于静默丢一条。
    #[test]
    fn merge_does_not_dedup_same_code_across_sources() {
        let load = vec![crate::diagnostics::envelope_diagnostic(
            "UNKNOWN_ACTION_TYPE",
            1,
            crate::output::Location::default(),
            "load-side entry",
        )];
        let mut result_side = vec![
            envelope_json("UNKNOWN_ACTION_TYPE", "query-side entry one"),
            envelope_json("UNKNOWN_ACTION_TYPE", "query-side entry two"),
        ];

        merge_load_diagnostics_ahead(&load, &mut result_side);

        assert_eq!(result_side.len(), 3, "{result_side:?}");
        let messages: Vec<&str> = result_side
            .iter()
            .filter_map(|entry| entry.get("message").and_then(|v| v.as_str()))
            .collect();
        assert_eq!(
            messages,
            vec![
                "load-side entry",
                "query-side entry one",
                "query-side entry two"
            ],
            "跨来源同 code 条目必须全部保留且 load 置顶: {messages:?}"
        );
    }

    /// load 诊断序列化失败仍 fail-visible：兜底诊断替换进场，result 侧条目全保留。
    #[test]
    fn merge_unserializable_load_diagnostic_fails_visible() {
        let load = vec![crate::output::Diagnostic {
            severity: crate::output::DiagnosticSeverity::Warning,
            code: crate::diagnostics::CODE_GRAPH_DB_PARTIAL_HYDRATE.to_string(),
            message: "hand-built diagnostic missing envelope fields".to_string(),
            location: crate::output::Location::default(),
            suggestion: None,
            count: None,
            answer_impact: None,
            first_seen_phase: None,
        }];
        let mut result_side = vec![envelope_json(
            crate::diagnostics::CODE_GRAPH_DB_PARTIAL_HYDRATE,
            "query-side copy of the same code",
        )];

        merge_load_diagnostics_ahead(&load, &mut result_side);

        assert_eq!(
            codes_of(&result_side),
            vec![
                crate::diagnostics::CODE_DIAGNOSTIC_SERIALIZE_FAILED,
                crate::diagnostics::CODE_GRAPH_DB_PARTIAL_HYDRATE,
            ],
            "序列化失败替换为兜底诊断，result 侧同 code 条目不得被牵连丢弃: {result_side:?}"
        );
        let message = result_side[0]
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        assert!(
            message.contains(crate::diagnostics::CODE_GRAPH_DB_PARTIAL_HYDRATE),
            "兜底 message 必须带原 code: {message}"
        );
    }

    #[cfg(feature = "cli-local")]
    mod read_model_build_tests {
        use super::*;
        use crate::graph::GraphDB;
        use crate::graph_store::{
            GraphNeighbors, GraphReadStore, GraphStoreError, GraphStoreResult,
        };
        use std::cell::Cell;
        use std::path::{Path, PathBuf};
        use std::sync::atomic::{AtomicUsize, Ordering};

        static FIXTURE_COUNTER: AtomicUsize = AtomicUsize::new(0);

        /// 构建一个供 runtime 派生读模型单测使用的 fixture graph。
        fn fixture_graph() -> anyhow::Result<(PathBuf, GraphDB)> {
            let sequence = FIXTURE_COUNTER.fetch_add(1, Ordering::Relaxed);
            let db_path = std::env::temp_dir().join(format!(
                "metadata-checker-runtime-read-model-{}-{sequence}.graphdb",
                std::process::id()
            ));
            let _ = std::fs::remove_file(&db_path);
            crate::scanner::scan_project(Path::new("tests/fixtures/test_project"), &db_path)?;
            let graph = GraphDB::open(&db_path)?;
            Ok((db_path, graph))
        }

        /// dense snapshot 完成后再注入边读取失败，验证 PageDependencyIndex 的生产降级。
        struct FailAfterDenseGraphEdges<'a> {
            inner: &'a GraphDB,
            fail_after_edge_reads: usize,
            edge_reads: Cell<usize>,
        }

        impl<'a> FailAfterDenseGraphEdges<'a> {
            fn new(inner: &'a GraphDB) -> anyhow::Result<Self> {
                Ok(Self {
                    inner,
                    fail_after_edge_reads: GraphReadStore::node_count(inner)?,
                    edge_reads: Cell::new(0),
                })
            }
        }

        impl GraphReadStore for FailAfterDenseGraphEdges<'_> {
            fn get_node(&self, node_id: &str) -> GraphStoreResult<Option<crate::graph::Node>> {
                GraphReadStore::get_node(self.inner, node_id)
            }

            fn get_node_edges(&self, node_id: &str) -> GraphStoreResult<Option<GraphNeighbors>> {
                let read_number = self.edge_reads.get();
                self.edge_reads.set(read_number + 1);
                if read_number >= self.fail_after_edge_reads {
                    return Err(GraphStoreError::ReadFailed {
                        reason: format!("injected failure while reading edges for {node_id}"),
                    });
                }
                GraphReadStore::get_node_edges(self.inner, node_id)
            }

            fn node_count(&self) -> GraphStoreResult<usize> {
                GraphReadStore::node_count(self.inner)
            }

            fn edge_count(&self) -> GraphStoreResult<usize> {
                GraphReadStore::edge_count(self.inner)
            }

            fn iter_nodes(
                &self,
            ) -> GraphStoreResult<Box<dyn Iterator<Item = crate::graph::Node> + '_>> {
                GraphReadStore::iter_nodes(self.inner)
            }
        }

        /// 正常图应构建完整的 page dependency index，且阶段计时保持可解释。
        #[test]
        fn build_runtime_read_model_constructs_full_page_dependency_index() -> anyhow::Result<()> {
            let (db_path, graph) = fixture_graph()?;
            let mut diagnostics = Vec::new();
            let build = build_runtime_read_model(&graph, &mut diagnostics);

            let read_model = build
                .read_model
                .as_ref()
                .expect("fixture graph should produce a runtime read model");
            assert!(read_model.dense_graph.is_some());
            assert_eq!(
                read_model.page_dependency_index.coverage(),
                crate::query::PageDependencyIndexCoverage::Full
            );
            assert!(read_model.page_dependency_index.indexed_node_count() > 0);
            assert!(
                read_model
                    .page_dependency_index
                    .pages_for_node("comp:app/actions_test.spg|input1")
                    .contains("page:app/actions_test.spg")
            );
            assert!(!diagnostics.iter().any(|diagnostic| {
                diagnostic.code == crate::diagnostics::CODE_RUNTIME_READ_MODEL_DEGRADED
            }));
            assert_eq!(
                build.dense_snapshot_build_ms
                    + build.availability_facts_build_ms
                    + build.page_dependency_index_build_ms,
                build.read_model_build_ms
            );

            drop(graph);
            let _ = std::fs::remove_file(db_path);
            Ok(())
        }

        /// PageDependencyIndex 构建失败时应保留 read model，并仅将该索引降级为空。
        #[test]
        fn build_runtime_read_model_degrades_page_dependency_index() -> anyhow::Result<()> {
            let (db_path, graph) = fixture_graph()?;
            let failing_graph = FailAfterDenseGraphEdges::new(&graph)?;
            let mut diagnostics = Vec::new();
            let build = build_runtime_read_model(&failing_graph, &mut diagnostics);

            let read_model = build
                .read_model
                .as_ref()
                .expect("dense snapshot should keep the read model available");
            assert!(read_model.dense_graph.is_some());
            assert_eq!(read_model.page_dependency_index.indexed_node_count(), 0);
            assert_eq!(
                read_model.page_dependency_index.coverage(),
                crate::query::PageDependencyIndexCoverage::Partial
            );
            assert_eq!(diagnostics.len(), 1);
            let diagnostic = diagnostics
                .iter()
                .find(|diagnostic| {
                    diagnostic.code == crate::diagnostics::CODE_RUNTIME_READ_MODEL_DEGRADED
                })
                .expect("page dependency degradation should be diagnosed");
            assert_eq!(
                diagnostic.code,
                crate::diagnostics::CODE_RUNTIME_READ_MODEL_DEGRADED
            );
            assert_eq!(
                diagnostic.severity,
                crate::output::DiagnosticSeverity::Warning
            );
            assert_eq!(diagnostic.count, Some(1));
            assert_eq!(diagnostic.answer_impact.as_deref(), Some("none"));
            assert_eq!(
                diagnostic.first_seen_phase.as_deref(),
                Some(crate::diagnostics::PHASE_PR1)
            );
            assert!(
                diagnostic
                    .message
                    .contains("PageDependencyIndex build failed")
            );
            assert!(
                diagnostic
                    .message
                    .contains("injected failure while reading edges")
            );
            assert!(diagnostic.message.contains("using empty index"));
            let diagnostic_json = serde_json::to_value(diagnostic)?;
            assert_eq!(
                diagnostic_json
                    .get("code")
                    .and_then(serde_json::Value::as_str),
                Some(crate::diagnostics::CODE_RUNTIME_READ_MODEL_DEGRADED)
            );
            assert_eq!(
                diagnostic_json
                    .get("severity")
                    .and_then(serde_json::Value::as_str),
                Some("warning")
            );
            assert_eq!(
                diagnostic_json
                    .get("count")
                    .and_then(serde_json::Value::as_u64),
                Some(1)
            );
            assert_eq!(
                diagnostic_json
                    .get("answer_impact")
                    .and_then(serde_json::Value::as_str),
                Some("none")
            );
            assert_eq!(
                diagnostic_json
                    .get("first_seen_phase")
                    .and_then(serde_json::Value::as_str),
                Some(crate::diagnostics::PHASE_PR1)
            );
            assert!(diagnostic_json.get("sample_location").is_some());
            assert_eq!(
                build.dense_snapshot_build_ms
                    + build.availability_facts_build_ms
                    + build.page_dependency_index_build_ms,
                build.read_model_build_ms
            );

            drop(failing_graph);
            drop(graph);
            let _ = std::fs::remove_file(db_path);
            Ok(())
        }
    }
}
