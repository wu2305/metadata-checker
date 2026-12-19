//! M54 差量刷新编排器
//!
//! `DiffRefreshOrchestrator` 把 Tasks 2-6 的组件串成一轮原子刷新：
//! load checkpoint →（缺失则 `bootstrap`，否则 `poll`）→ mirror →
//! prepare candidate graph → prepare replacement read model →
//! persist（按运行时策略）+ install replacement → best-effort batch warm。
//!
//! 生命周期假设：
//! - orchestrator 独占持有 `GraphRuntime` 与内存 `SessionManifest`；
//!   manifest 变更后通过 `SessionManager::write_manifest` 落盘。
//! - `source` / `provider` 以 trait object 注入；fixture 与 BI 真源共用同一编排。
//! - 单轮语义为「一次 tick」：退避/定时循环由上层（M55）负责。
//! - 失败语义：mirror/prepare/commit 任一失败直接返回 Err，checkpoint 不推进；
//!   re-warm 是 best-effort，失败只记入 `warm_failures`。
//! - **失败后的 runtime 必须可用**（M59 S2 P2-3 复核 P0-1）：grafeo 的独占文件
//!   锁要求本轮先交还读侧句柄，而 `prepare` 之后的每一步都在「句柄已交还」的
//!   窗口里。因此窗口由 [`GraphLockReleaseGuard`] 包住：正常路径由
//!   `install_replacement` 装回新句柄，异常路径由 `Drop` 从磁盘重开读侧句柄。
//!   **绝不**允许返回 Err 时 runtime 还停在 `RuntimeGraphBackend::Closed`——
//!   那会让之后每一轮 refresh 与每一次查询都只报 `GRAPH_BACKEND_CLOSED`。

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, anyhow};

use super::mirror::apply_changeset_to_mirror;
use super::source::MetaFilesChangeSource;
use super::tick::run_tick_loop_with_hooks;
use super::types::{DiffRefreshCheckpoint, MetaFilesWatermark, SourceCursor};
use crate::diff_refresh::DiffRefreshTickReport;
use crate::graph_store::{IndexCommit, PersistCommitStore, PersistReport};
use crate::runtime::{BatchWarmReport, GraphRuntime, RuntimeMode, RuntimeReadModel};
use crate::scanner::indexer::ProjectIndexer;
use crate::session::RefreshScope;
use crate::session::SessionManager;
use crate::session::manifest::SessionManifest;
use crate::session::remote_provider::RemoteSessionProvider;
use crate::session::sync::project_mirror_root;

/// 一轮 diff refresh 的分阶段耗时（毫秒）。
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct DiffRefreshTiming {
    pub poll_or_bootstrap_ms: u128,
    pub mirror_ms: u128,
    pub prepare_ms: u128,
    pub read_model_ms: u128,
    pub commit_ms: u128,
    pub swap_ms: u128,
    pub rewarm_ms: u128,
}

/// `DiffRefresh` 报告对外机器契约的当前版本。
///
/// **1.1（M59 S2 P2-3）**：`persist_report` 的后端专属字段 `bytes_written` 与
/// `v2_shadow_state` 收进了 `backend_facts`（redb 下是对象，grafeo 下是
/// `null`）。这是**破坏性的形状变更**——按 1.0 读 `persist_report.bytes_written`
/// 的调用方会在 grafeo 上拿到 `null`、在 redb 上拿到 `null`（字段已经移位），
/// 所以版本号必须一起跳，不能让两种形状共用一个版本号。
pub const DIFF_REFRESH_REPORT_SCHEMA_VERSION: &str = "1.1";

/// 一轮 diff refresh 的结果报告。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct DiffRefreshReport {
    /// 稳定机器契约版本号。
    pub schema_version: String,
    /// 稳定机器契约类型名。
    pub kind: String,
    /// 本轮刷新执行范围声明；默认回退为 `project/fallback`。
    pub scope: RefreshScope,
    /// 本轮消费的变更事件数（等于 ChangeSet.change_count）。
    pub change_count: usize,
    /// 本轮失效的页面（旧、新 PageDependencyIndex 并集，已排序）。
    pub invalidated_pages: Vec<String>,
    /// 持久化统计，空提交/仅写 checkpoint 时也应返回真实值。
    pub persist_report: Option<PersistReport>,
    /// 本轮是否完成了 durable graph 的持久化提交。
    pub persisted: bool,
    /// 本轮仍待持久化提交的脏节点总数（用于 pending 追踪）。
    pub pending_dirty_total: usize,
    /// best-effort re-warm 失败的页面（来自 BatchWarmReport.pages[*].success，
    /// 不得仅凭外层 Result::Ok 判定全部成功）。
    pub warm_failures: Vec<String>,
    /// M59-2 B：本轮解析失败、事件已被消费但未进候选图的源文件。
    ///
    /// 非空 ⇒ 本轮为部分失败：checkpoint 停在旧水位（可重试），旧贡献保留。
    pub parse_failures: Vec<String>,
    /// M59-2 C：本轮账本中仍然存在的来源冲突节点 id。
    pub ownership_conflicts: Vec<String>,
    /// 本轮提交后的 checkpoint；空 ChangeSet 时为当前（未推进的）checkpoint。
    pub checkpoint: Option<DiffRefreshCheckpoint>,
    /// 本轮 poll/bootstrap 完成时间（Unix 毫秒）；空 ChangeSet 时只更新该字段。
    pub last_poll_at: u64,
    /// 页面依赖索引覆盖度；`partial` 表示覆盖无法证明、
    /// invalidated_pages 已保守扩大到全部 warm 页面。
    pub page_dep_index_coverage: crate::query::PageDependencyIndexCoverage,
    pub timing: DiffRefreshTiming,
}

/// 长生命周期持久化策略控制配置。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct LongLivedPersistPolicy {
    /// 允许累积的脏节点上限，超过后触发持久化或转入待决流程。
    pub dirty_node_threshold: usize,
    /// 最大 pending 轮次，达到上限应触发持久化回退。
    pub max_pending_rounds: usize,
}

/// 差量刷新持久化执行策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffRefreshPersistMode {
    /// 延迟持久化：先 install replacement，按 threshold/round 聚合提交。
    Deferred,
    /// 同步持久化：先 persist checkpoint，成功后 install replacement。
    Synchronous,
}

impl Default for LongLivedPersistPolicy {
    fn default() -> Self {
        Self {
            dirty_node_threshold: read_env_usize("METADATA_CHECKER_PERSIST_DIRTY_THRESHOLD", 100),
            max_pending_rounds: read_env_usize("METADATA_CHECKER_PERSIST_MAX_ROUNDS", 10),
        }
    }
}

/// re-warm 执行器：默认委托 `GraphRuntime::warm_page_logic_batch`，
/// 测试可注入失败以覆盖 warm-failure cold fallback 语义。
type WarmFn = Box<dyn FnMut(&mut GraphRuntime, &[(String, String)]) -> Result<BatchWarmReport>>;
/// 持久化执行器。
///
/// M59 S2 P2-3：入参从 `&mut GraphDB` 收成 `&mut dyn PersistCommitStore`。
/// 之前这里钉死 redb 具体类型，导致 `.grafeo` 后端在 persist 这一步只能
/// fail-closed；换成提交契约后，两条持久化路径（synchronous 写候选图、
/// deferred 写运行时活图）对两个后端用同一份代码。
///
/// 仍然用 `FnMut` 而不是 `Fn`：测试注入的失败钩子靠闭包里的可变计数器
/// 记录第几次调用。
///
/// **入参 owned `IndexCommit`（P1-4）**：契约改成按所有权提交后，这里跟着改，
/// 否则 grafeo 实现还得为了「接个引用」整份复制一次。两条调用路径的所有权处理
/// 见 [`DiffRefreshOrchestrator::persist_pending`]：deferred 的 pending commit
/// 失败后还要留着重试，所以那边是「取出 → 提交 → 失败放回」。
type PersistFn = Box<dyn FnMut(&mut dyn PersistCommitStore, IndexCommit) -> Result<PersistReport>>;

/// 「读侧句柄已交还、候选尚未装上」这段窗口的 RAII 兜底（M59 S2 P2-3 复核 P0-1）。
///
/// 为什么需要 guard：`release_graph_lock()` 之后到 `install_replacement()` 之前，
/// runtime 处于 `RuntimeGraphBackend::Closed`。这中间有两类失败出口——`?` 提前
/// 返回，以及 `persist` 失败路径——**每一处都要把句柄还回来**。逐处手写易漏，
/// 而漏一次的代价是永久的：之后所有查询与所有 refresh 轮都只报
/// `GRAPH_BACKEND_CLOSED`，进程只能重启。
///
/// 把「还句柄」写成 `Drop` 就变成不可能漏的：正常路径上 `install_replacement`
/// 已经装回新句柄（`Drop` 里发现不是 `Closed`，什么都不做）；异常路径上
/// `Drop` 发现还停在 `Closed`，从磁盘重开读侧句柄。
///
/// 重开而不是「回滚内存态」：旧句柄已在 release 时 `close()`（grafeo 关闭不可逆），
/// 能拿回来的只有 durable 那一份。于是失败轮的活图 == durable 内容，与
/// 「checkpoint 未推进 ⇒ 下一轮同一批事件重投」的收敛方式对得上。
///
/// `RefCell` 而不是 `&mut`：`Drop` 拿不到 `&mut self`，而 `refresh_once` 在窗口内
/// 还要继续可变借用 runtime（`prepare_replacement` 是 `&self`，但 `persist_pending`
/// 要 `&mut`）。用 `RefCell` 在窗口内借出、在 `Drop` 里再借一次，借用期不重叠。
///
/// **暂存扫描诊断的复位也归 `Drop` 管**（P1-1）：窗口内为了让 live 诊断刷新能读到
/// 「本轮即将提交的那份 entries」，会先
/// [`GraphRuntime::stage_pending_scanner_entries`] 暂存一份快照。清除动作若只写在
/// 正常出口，窗口里任何一个 `?` 早退都会把**过期快照**永久留在 runtime 上——之后
/// 每次 `status()` / `query()` 都拿这份快照覆盖 durable 诊断，直到进程重启。
/// 与「装回句柄」同一条理由：写成 `Drop` 就不可能漏，也不需要靠人工纪律。
struct GraphLockReleaseGuard {
    runtime: std::rc::Rc<std::cell::RefCell<GraphRuntime>>,
}

impl GraphLockReleaseGuard {
    /// 释放独占文件锁并接管「确保装回句柄」的责任。
    ///
    /// 入参是 `Rc` 而不是 `&RefCell`：guard 要在 `Drop` 里可变借用 runtime，
    /// 而 `refresh_once` 在同一作用域内还要把真 runtime 换回 `self.runtime`
    /// （那同样要可变借用）。用共享所有权把借用期解耦开——`Drop` 时用
    /// `try_borrow_mut`，冲突就放弃复位且**不 panic**（panic 会盖掉真正的错误）。
    fn acquire(runtime: std::rc::Rc<std::cell::RefCell<GraphRuntime>>) -> Self {
        runtime.borrow_mut().release_graph_lock();
        Self { runtime }
    }
}

impl Drop for GraphLockReleaseGuard {
    fn drop(&mut self) {
        // 步骤 1：无条件撤掉窗口内的 scanner 诊断暂存。
        //
        // **顺序要先想清楚**：暂存只在「图句柄已被取走」时有意义，而下面的
        // `reopen_graph_backend()` 恰好会装回一个能读 durable 的句柄。一旦句柄
        // 回来了，暂存就不再是「唯一能读到的源」，留着它只会让后续读取拿旧快照
        // 覆盖 durable。因此先复位暂存，再决定句柄装不装回去。
        //
        // 这里是**无条件**执行（不挂在任何 Result 上）：无论本轮是正常 install、
        // 还是从哪个 `?` 早退，只要窗口关了，暂存就必须消失。
        //
        // 借用冲突只可能来自「guard 在借用期内被 drop」——本模块的顺序保证不会
        // 发生。真发生时 `try_borrow_mut` 返回 Err，此时指针一定还被别的借用
        // 占着，复位与重开都做不了；直接返回，**不写任何诊断**（写了也挂不到
        // 那个被借走的 runtime 上），下一次借用方释放后由
        // `refresh_live_scanner_diagnostics_on` 按「durable ∪ 暂存」口径自行收敛。
        let Ok(mut runtime) = self.runtime.try_borrow_mut() else {
            return;
        };
        runtime.stage_pending_scanner_entries(None);

        // 步骤 2：句柄装回去。正常路径上 install 已经装好新句柄（这里 no-op）；
        // 异常路径上还停在 `Closed`，从磁盘重开——失败则留稳定 warning 由
        // status/query 透出。
        if let Err(error) = runtime.reopen_graph_backend() {
            runtime.mark_graph_backend_reopen_failed(&error);
        }
    }
}

/// 「图后端释放窗口」内产出的本轮结果（窗口体在 closure 里跑，结果带出来）。
///
/// 为什么要单独一个结构体：窗口体里的每一处 `?` 都必须先让 guard 把句柄装回去、
/// 把真 runtime 换回 `self.runtime`，再向上传播错误。用 closure 把窗口体包起来，
/// `?` 就只返回到 closure 边界，外面那段收尾代码一定能执行——这是「不靠人工
/// 纪律保证恢复」的关键。
struct WindowOutput {
    invalidated_pages: Vec<String>,
    rewarm_targets: Vec<(String, String)>,
    prepare_failures: Vec<String>,
    reported_checkpoint: Option<DiffRefreshCheckpoint>,
    page_dep_index_coverage: crate::query::PageDependencyIndexCoverage,
    persist_report: Option<PersistReport>,
    persisted: bool,
    pending_dirty_total: usize,
}

/// 差量刷新编排器（持有方见模块注释的生命周期假设）。
pub struct DiffRefreshOrchestrator {
    session_manager: SessionManager,
    session_dir: PathBuf,
    manifest: SessionManifest,
    graph_db_path: PathBuf,
    source: Box<dyn MetaFilesChangeSource>,
    provider: Box<dyn RemoteSessionProvider>,
    runtime: GraphRuntime,
    persist_policy: LongLivedPersistPolicy,
    persist_mode: DiffRefreshPersistMode,
    pending_checkpoint: Option<DiffRefreshCheckpoint>,
    pending_dirty_node_ids: Vec<String>,
    pending_commit: Option<IndexCommit>,
    /// M58.3 PR2：deferred 模式跨轮累积的 per-file scanner 诊断 entries
    /// （脏文件后者覆盖前者；删除文件移除 entry），随 pending commit 一起落库
    pending_scanner_entries: Vec<(String, Vec<u8>)>,
    /// M58.3 PR2：deferred 模式跨轮累积的删除文件路径（落库时移除其诊断 entry）
    pending_scanner_deleted_paths: Vec<String>,
    /// M59-2 B：本轮（及 deferred 跨轮累积）已成功 prepare、但尚未 durable
    /// 落库的源文件逻辑路径。
    ///
    /// 只有 durable 落库成功后才由 [`Self::commit_indexed_hashes`] 转写成
    /// manifest 的 `indexed_hash`。放在这里而不是立刻写 manifest，是因为
    /// 「prepare 成功」与「图已落库」之间还有 persist 这一步：提前写会让
    /// 失败/重启后的文件被真实 bootstrap 判 unchanged 而永久跳过。
    pending_indexed_paths: HashSet<String>,
    pending_rounds: usize,
    warm_fn: WarmFn,
    persist_fn: PersistFn,
}

impl DiffRefreshOrchestrator {
    fn new_machine_report(
        change_count: usize,
        invalidated_pages: Vec<String>,
        warm_failures: Vec<String>,
        parse_failures: Vec<String>,
        ownership_conflicts: Vec<String>,
        checkpoint: Option<DiffRefreshCheckpoint>,
        last_poll_at: u64,
        page_dep_index_coverage: crate::query::PageDependencyIndexCoverage,
        timing: DiffRefreshTiming,
        persist_report: Option<PersistReport>,
        persisted: bool,
        pending_dirty_total: usize,
    ) -> DiffRefreshReport {
        DiffRefreshReport {
            schema_version: DIFF_REFRESH_REPORT_SCHEMA_VERSION.to_string(),
            kind: "DiffRefresh".to_string(),
            scope: RefreshScope::default(),
            change_count,
            invalidated_pages,
            persist_report,
            persisted,
            pending_dirty_total,
            warm_failures,
            parse_failures,
            ownership_conflicts,
            checkpoint,
            last_poll_at,
            page_dep_index_coverage,
            timing,
        }
    }

    /// 组装编排器；graphdb 路径取自 manifest，调用方需保证
    /// `runtime` 以 LongLived 模式加载同一 graphdb。
    pub fn new(
        session_manager: SessionManager,
        session_dir: PathBuf,
        manifest: SessionManifest,
        source: Box<dyn MetaFilesChangeSource>,
        provider: Box<dyn RemoteSessionProvider>,
        runtime: GraphRuntime,
    ) -> Self {
        let graph_db_path = PathBuf::from(&manifest.graph_db_path);
        let persist_mode = if runtime.runtime_mode == RuntimeMode::OneShot {
            DiffRefreshPersistMode::Synchronous
        } else {
            DiffRefreshPersistMode::Deferred
        };
        Self {
            session_manager,
            session_dir,
            manifest,
            graph_db_path,
            source,
            provider,
            runtime,
            persist_policy: LongLivedPersistPolicy::default(),
            persist_mode,
            pending_checkpoint: None,
            pending_dirty_node_ids: Vec::new(),
            pending_commit: None,
            pending_scanner_entries: Vec::new(),
            pending_scanner_deleted_paths: Vec::new(),
            pending_indexed_paths: HashSet::new(),
            pending_rounds: 0,
            warm_fn: Box::new(|runtime, targets| runtime.warm_page_logic_batch(targets)),
            persist_fn: Box::new(|store, commit| {
                store
                    .persist_commit(commit)
                    .map_err(|error| anyhow!("persist_index failed: {error}"))
            }),
        }
    }

    /// 注入自定义 re-warm 执行器（测试用）。
    pub fn set_warm_fn(&mut self, warm_fn: WarmFn) {
        self.warm_fn = warm_fn;
    }

    /// 注入自定义持久化执行器（测试可覆盖）。
    pub fn set_persist_fn(&mut self, persist_fn: PersistFn) {
        self.persist_fn = persist_fn;
    }

    /// 显式设置单次命令同一次持久化：true 时先 persist 后 install。
    pub fn set_one_shot_mode(&mut self, one_shot: bool) {
        self.persist_mode = if one_shot {
            DiffRefreshPersistMode::Synchronous
        } else {
            DiffRefreshPersistMode::Deferred
        };
    }

    /// 配置长生命周期持久化策略，便于测试与调用方注入固定参数。
    pub fn set_persist_policy(&mut self, policy: LongLivedPersistPolicy) {
        self.persist_policy = policy;
    }

    /// 读取当前内存 manifest（mirror 后的最新状态）。
    pub fn manifest(&self) -> &SessionManifest {
        &self.manifest
    }

    /// 读取持有的 runtime（测试与上层查询用）。
    pub fn runtime(&self) -> &GraphRuntime {
        &self.runtime
    }

    /// 可变读取持有的 runtime（测试注入 warm 状态用）。
    pub fn runtime_mut(&mut self) -> &mut GraphRuntime {
        &mut self.runtime
    }

    /// 执行一轮差量刷新（一次 tick）。
    pub fn refresh_once(&mut self) -> Result<DiffRefreshReport> {
        // 0. 上一轮若把 runtime 留在 `Closed`（重开也失败），先就地把它修好。
        //
        // 放在最前面而不是靠 guard：guard 只覆盖「本轮开了窗口」这一种情况，
        // 而上一轮的 `Drop` 可能在重开时失败。这里重开失败就**直接返回 Err**
        // 并把原因记进诊断——继续往下走只会在读 checkpoint 那一步拿到一个
        // 没有解释的 `GRAPH_BACKEND_CLOSED`。
        if let Err(error) = self.runtime.reopen_graph_backend() {
            self.runtime.mark_graph_backend_reopen_failed(&error);
            return Err(error).context("reopen graph backend before diff refresh round");
        }
        let mut timing = DiffRefreshTiming::default();

        // 1. load checkpoint → poll 或 bootstrap
        let stage = Instant::now();
        let durable_checkpoint = self
            .runtime
            .graph
            .load_diff_refresh_checkpoint()
            .context("load diff refresh checkpoint")?;
        let current_checkpoint = self.effective_checkpoint(durable_checkpoint.as_ref());
        let changeset = match &current_checkpoint {
            Some(checkpoint) => {
                let since = MetaFilesWatermark {
                    active: checkpoint.active.clone(),
                    deleted: checkpoint.deleted.clone(),
                };
                self.source
                    .poll(&since)
                    .context("poll meta files changes")?
            }
            None => self
                .source
                .bootstrap(&self.manifest)
                .context("bootstrap meta files changes")?,
        };
        timing.poll_or_bootstrap_ms = stage.elapsed().as_millis();
        let last_poll_at = now_unix_millis();

        // 2. 空 ChangeSet：不写 graph，但首次 bootstrap 需落 checkpoint
        //    以避免下次 tick 重新全量 bootstrap（P2 修复）
        if changeset.change_count == 0 {
            let coverage = self
                .runtime
                .read_model
                .as_ref()
                .map(|model| model.page_dependency_index.coverage())
                .unwrap_or(crate::query::PageDependencyIndexCoverage::Partial);

            if let Some(pending_checkpoint) = self.pending_checkpoint.clone() {
                // 使用 pending watermark 继续轮询，避免重复消费；
                // 空 poll 仅在 pending 已满阈值或轮次回退时触发持久化。
                self.pending_rounds = self.pending_rounds.saturating_add(1);
                // M59-2 复验 P2：空轮也必须如实报告账本中仍然存在的来源冲突，
                // 不得硬编码空——否则持久冲突在无事件轮次从报告里「闪灭」。
                let persisting_conflicts = self.runtime.ownership_conflict_node_ids();
                if self.should_persist_pending() {
                    let stage = Instant::now();
                    // 空 ChangeSet 分支不在「释放窗口」里：runtime 就是 self 持有的
                    // 那一个，临时裹一层 `RefCell` 以满足 `persist_pending` 的签名，
                    // 用完立即换回。窗口内那条路径传的是 guard 持有的 cell。
                    let runtime_cell = std::cell::RefCell::new(std::mem::replace(
                        &mut self.runtime,
                        GraphRuntime::placeholder_for_release_window(&self.graph_db_path),
                    ));
                    let persisted_pending = self.persist_pending(&runtime_cell);
                    // 真 runtime 直接装回 `self.runtime`。这个分支不持有
                    // `GraphLockReleaseGuard`（那是第 4 步释放窗口才有），
                    // `into_inner()` 取所有权时没有借用冲突。
                    self.runtime = runtime_cell.into_inner();
                    let persist_report =
                        persisted_pending.context("persist pending graph and checkpoint")?;
                    timing.commit_ms = stage.elapsed().as_millis();
                    // M59-2 B：pending 已落库，登记此前 deferred 轮成功 prepare 的
                    // 文件为「已索引」——空 ChangeSet 轮同样可能触发 pending 落库。
                    self.commit_indexed_hashes()?;
                    return Ok(Self::new_machine_report(
                        0,
                        Vec::new(),
                        Vec::new(),
                        Vec::new(),
                        persisting_conflicts,
                        Some(pending_checkpoint),
                        last_poll_at,
                        coverage,
                        timing,
                        Some(persist_report),
                        true,
                        0,
                    ));
                }
                return Ok(Self::new_machine_report(
                    0,
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                    persisting_conflicts,
                    Some(pending_checkpoint),
                    last_poll_at,
                    coverage,
                    timing,
                    None,
                    false,
                    self.pending_dirty_node_ids.len(),
                ));
            }

            // 首次 bootstrap 后空结果：持久化 checkpoint-only commit，
            // 使下一轮走 poll 而非重新 bootstrap；已有 checkpoint 的空 poll 不写盘。
            //
            // M59-2 B 不变式：走到这里 ⇒ 没有任何「镜像已获取但图未索引」的文件。
            // 空 ChangeSet 要求全部 active 文件都被判 unchanged，而
            // `needs_index_retry()` 为真的文件（解析失败、或 deferred 轮已 prepare
            // 但未落库）恰恰会被判 changed 并重新投递。因此这里写下的 bootstrap
            // 水位不可能越过一个尚未入图的文件——这条水位只描述「这批快照已消化」。
            let (checkpoint, persist_report, persisted, pending_dirty_total) =
                if let Some(checkpoint) = current_checkpoint {
                    (Some(checkpoint), None, false, 0)
                } else {
                    let bootstrap_checkpoint: DiffRefreshCheckpoint =
                        changeset.next_watermark.clone().into();
                    let file_states = self
                        .runtime
                        .graph
                        .load_file_states()
                        .context("load file states before bootstrap checkpoint")?;
                    let stage = Instant::now();
                    // M59 S2 P2-3：bootstrap 只写 checkpoint（图内容为空提交），
                    // 走与常规轮同一份提交契约 —— 两个后端都经
                    // `PersistCommitStore`，不再需要 redb 具体化句柄。
                    //
                    // `delta = None` + 无 dirty/deleted 节点 ⇒ 不触发图重写，
                    // 只有 checkpoint 落到库里（redb 走「仅 checkpoint 提交」分支，
                    // grafeo 由 `persist_index` 覆盖 checkpoint 记录）。
                    let commit = IndexCommit {
                        file_states,
                        dirty_nodes: Vec::new(),
                        deleted_nodes: Vec::new(),
                        checkpoint: Some(bootstrap_checkpoint.clone()),
                        delta: None,
                        scanner_entries: Vec::new(),
                        scanner_deleted_paths: Vec::new(),
                    };
                    // P1-4：提交契约吃 owned `IndexCommit`，这里把刚拼好的 commit
                    // 直接交出去（此前是借一份，grafeo 侧因此每轮深拷贝一次）。
                    let persist_report =
                        (self.persist_fn)(self.runtime.graph.commit_store_mut()?, commit)
                            .context("persist bootstrap checkpoint")?;
                    timing.commit_ms = stage.elapsed().as_millis();
                    (Some(bootstrap_checkpoint), Some(persist_report), false, 0)
                };
            let persisting_conflicts = self.runtime.ownership_conflict_node_ids();
            return Ok(Self::new_machine_report(
                0,
                Vec::new(),
                Vec::new(),
                Vec::new(),
                persisting_conflicts,
                checkpoint,
                last_poll_at,
                coverage,
                timing,
                persist_report,
                persisted,
                pending_dirty_total,
            ));
        }

        // 3. mirror：失败则 checkpoint 不推进、旧 runtime 保持可用
        let stage = Instant::now();
        apply_changeset_to_mirror(
            &self.session_dir,
            &mut self.manifest,
            &changeset,
            self.provider.as_ref(),
        )
        .context("apply changeset to session mirror")?;
        self.session_manager
            .write_manifest(&self.manifest)
            .context("persist session manifest after mirror")?;
        timing.mirror_ms = stage.elapsed().as_millis();

        // 4. prepare candidate graph（redb：不写盘；grafeo：直写候选库）
        //
        // **grafeo 必须先放开 runtime 的读侧句柄**：它取排他文件锁，句柄还在时
        // 候选 `prepare` 打不开同一个路径。松手之后本轮走到 `install_replacement`
        // 之前，`self.runtime.graph` 都处于 `Closed` 状态——这段窗口里**不得**
        // 读 runtime 图，代码顺序保证只在 install 之后读（见下面 5/6/7 步）。
        //
        // 释放动作交给 [`GraphLockReleaseGuard`]：它不仅调
        // `release_graph_lock()`，还接管「无论从哪条路径离开这段窗口，都必须把
        // 句柄装回去」的责任。逐处手写恢复出口漏一次就会让 runtime 永久卡在
        // `Closed`（复核 P0-1）——`prepare` / `prepare_replacement` 的每个 `?`、
        // 同步 `persist` 的失败分支都在窗口内，靠 RAII 兜住。
        //
        // 释放本身不中止本轮：关闭失败只意味着 checkpoint 没落 / 锁没解开，
        // 随后的 `prepare` 会用它自己的错误说明真实问题（撞锁 → 明确的 open
        // failed），比在这里吞掉更清楚。诊断由 `close_current_graph_backend`
        // 挂上。
        //
        // **为什么是 `RefCell`**：窗口内后面还要可变借用 runtime（`persist_pending`
        // 与 install 都要），而 `Drop` 又拿不到 `&mut self`。把 runtime 临时移进
        // `RefCell` 就能同时满足两者；借用期互不重叠，`Drop` 里 `try_borrow_mut`
        // 一定成功。
        //
        // 占位 runtime 只活在这一次 `refresh_once` 里：窗口结束时（正常 install /
        // 异常 `Drop`）用 `std::mem::replace` 把真 runtime 换回 `self.runtime`，
        // `Drop` 之后再访问 `self.runtime` 才是安全的。因此下面每一处
        // `self.runtime` 的用法都必须在窗口关闭之后。
        let runtime_cell = std::rc::Rc::new(std::cell::RefCell::new(
            GraphRuntime::placeholder_for_release_window(&self.graph_db_path),
        ));
        std::mem::swap(&mut self.runtime, &mut runtime_cell.borrow_mut());
        let lock_guard = GraphLockReleaseGuard::acquire(std::rc::Rc::clone(&runtime_cell));
        // 窗口体的每一处 `?` 都在这里被接住：先让 guard 的 `Drop` 把句柄装回去，
        // 再把真 runtime 换回 `self.runtime`，最后才向上传播错误。
        //
        // 顺序不能反：`Drop` 只改 cell 里的 runtime（那是 guard 自己那份），
        // 不 swap 回来 `self.runtime` 就还是占位值——这正是「修了恢复逻辑但
        // 调用方依然看到 `Closed`」的那个坑。
        //
        // 闭包显式接收 `&mut timing`：窗口体要写分阶段耗时，而它是本次调用的
        // 局部可变量。写成参数而不是捕获，是为了让「窗口结束后 timing 才回到
        // 调用方」这件事在签名上就能看见。
        let window: Result<WindowOutput> =
            (|timing: &mut DiffRefreshTiming| -> Result<WindowOutput> {
                let stage = Instant::now();
                let prepared = {
                    let runtime = runtime_cell.borrow();
                    if let Some(project_binding) = runtime.project_binding.as_ref() {
                        ProjectIndexer::prepare_for_project(
                            &project_mirror_root(&self.session_dir),
                            &self.graph_db_path,
                            project_binding,
                        )
                        .context("prepare candidate ownership graph")?
                    } else {
                        // legacy runtime 仅保留给旧低层测试/迁移前调用；生产 session runtime 必须绑定。
                        ProjectIndexer::prepare(
                            &project_mirror_root(&self.session_dir),
                            &self.graph_db_path,
                        )
                        .context("prepare legacy candidate graph")?
                    }
                };
                timing.prepare_ms = stage.elapsed().as_millis();

                // 5. prepare replacement read model/cache
                let stage = Instant::now();
                // P0 修复：deleted_node_ids 必须参与失效。
                // 被删节点在新图中不存在（新索引查不到），但旧索引仍登记其原所属页，
                // 旧∪新索引并集计算下合并传入才能正确摘除被删页/依赖已删文件的页的 cache。
                let mut invalidation_ids = prepared.dirty_node_ids.clone();
                {
                    let mut seen: std::collections::HashSet<String> =
                        invalidation_ids.iter().cloned().collect();
                    for node_id in &prepared.deleted_node_ids {
                        if seen.insert(node_id.clone()) {
                            invalidation_ids.push(node_id.clone());
                        }
                    }
                }
                // read model 只基于 warm cache + 候选图，不需要 runtime 的图句柄——
                // 窗口内读 `Closed` 的 runtime 图正是 P0-1 之前最隐蔽的那类 bug。
                let replacement = runtime_cell
                    .borrow()
                    .prepare_replacement(prepared.graph.as_read_store(), &invalidation_ids)
                    .context("prepare replacement read model")?;
                // re-warm 目标：当前 warm cache 中受影响页面的 (page_id, budget) 条目；
                // 只保留仍存在于候选图中的页面——被删页/改名旧路径页不应被重建 cache
                let mut rewarm_targets = Self::collect_rewarm_targets(
                    runtime_cell.borrow().read_model.as_ref(),
                    &replacement.invalidated_pages,
                );
                rewarm_targets.retain(|(page_id, _)| {
                    matches!(
                        prepared.graph.as_read_store().get_node(page_id),
                        Ok(Some(_))
                    )
                });
                timing.read_model_ms = stage.elapsed().as_millis();

                // 6. 按策略持久化（OneShot 先持久化后切换）
                //
                // M59-2 B：本轮若有已消费事件但解析失败的文件，checkpoint **停在旧水位**。
                // spec 原子性契约要求「解析失败不得推进 checkpoint」——推进之后这些事件
                // 就被永久消费掉了，重试只能等未来某个新事件偶然触发。失败文件的旧贡献
                // 与旧图已保留（prepare 阶段完成），文件保持脏，下一轮同一批事件会重新
                // 投递并重试。
                let prepare_failed = prepared.has_parse_failure();
                let prepare_failures: Vec<String> = prepared
                    .parse_failures
                    .iter()
                    .map(|failure| failure.logical_path.clone())
                    .collect();
                let next_checkpoint: DiffRefreshCheckpoint = if prepare_failed {
                    current_checkpoint
                        .clone()
                        .unwrap_or_else(|| changeset.next_watermark.clone().into())
                } else {
                    changeset.next_watermark.clone().into()
                };
                let mut candidate = prepared.graph;
                let mut commit = prepared.commit;
                // 部分失败时不写本轮水位：保持旧 checkpoint（bootstrap 轮则保持「无
                // checkpoint」，下一轮重新 bootstrap 而非把失败静默固化）。
                commit.checkpoint = if prepare_failed {
                    current_checkpoint.clone()
                } else {
                    Some(next_checkpoint.clone())
                };
                // M59-2 B：本轮成功 prepare 的文件先登记为「待确认已索引」。
                //
                // **不在这里**写 `indexed_hash`：prepare 成功只证明内容进了内存候选图，
                // 还没有落库（同步模式在下面 persist，延迟模式等 pending 阈值）。此间
                // 进程重启或持久化失败都会让候选图消失，而 manifest 若已声称「已索引」，
                // 下一轮真实 bootstrap 就判 unchanged ⇒ 空 ChangeSet 分支推水位 ⇒
                // 文件永久不再重试。写入推迟到 durable 落库成功之后（见
                // `commit_indexed_hashes`）。
                //
                // 同一条理由也适用于 `commit` 本身：它在下面要被移进候选句柄
                // （`install_replacement`）或 pending 状态，所以 `reported_checkpoint`
                // 必须在移动**之前**取。
                self.stage_indexed_paths(&prepared.parse_failures);
                let reported_checkpoint = commit.checkpoint.clone();

                let mut persisted = false;
                let mut persist_report = None;
                let mut pending_dirty_total = 0usize;
                let invalidated_pages = replacement.invalidated_pages.clone();
                let page_dep_index_coverage = replacement.page_dep_index_coverage;

                if self.persist_mode == DiffRefreshPersistMode::Synchronous {
                    let mut stage = Instant::now();
                    // M58.3 复核返修：先合并 pending overlay 再挂到 commit 的 scanner
                    // 载荷，与图/checkpoint 一次原子写（模式中途切换时此前 deferred
                    // 轮次累积的诊断不丢失；正常同步模式下 pending 为空，等价于只写
                    // 本轮）。不再在 persist 成功后另开事务写 SCANNER_* 表。
                    self.merge_pending_scanner_diagnostics(
                        prepared.scanner_entries,
                        prepared.scanner_deleted_paths,
                    );
                    commit.scanner_entries = self.pending_scanner_entries.clone();
                    commit.scanner_deleted_paths = self.pending_scanner_deleted_paths.clone();
                    // 与 deferred 路径一样经 persist_fn 落库（缺省即 `PersistCommitStore`
                    // 的提交），保证注入点（测试/包装）对两种模式都生效，不再绕过。
                    //
                    // 两条路径的语义差异（M59 S2 P2-3 明确保留）：
                    // - **synchronous**：提交的是 `candidate`（尚未装进 runtime 的候选图），
                    //   先落库、成功后才 install；
                    // - **deferred**：candidate 已 install 成活图，提交的是 runtime 持有的
                    //   那个句柄（见 `persist_pending`）。
                    // 两者共用 `PersistFn`，但操作对象不同——合并成「永远提交候选图」会让
                    // deferred 路径在下一轮丢失活图上的累积改动。
                    //
                    // 失败恢复（复核 P0-1 返修）：**不再把失败轮里未经确认落盘的候选图
                    // install 成活图**。早先的写法是「persist 失败 → 把 candidate 装回去」，
                    // 那个判据是「不做会卡死在 `Closed`」，但装回去等于宣称「活图就是这份
                    // 候选态」，而 durable 里可能只写进去一半（grafeo 逐条直写，没有事务）。
                    // 现在改成：关掉候选句柄、让 `GraphLockReleaseGuard` 从**磁盘**重开读侧
                    // 句柄——活图因此与 durable 真实内容一致，失败轮同时**不推进
                    // checkpoint**，下一轮同一批事件重新投递把差补齐。这与 `prepare` /
                    // `prepare_replacement` 失败的恢复路径是同一条。
                    // P1-4：`commit` 在这里是最后一次使用（后面只读
                    // `commit.scanner_entries`，见下面的暂存），因此先取好暂存
                    // 需要的那份 clone，再把 `commit` 整份交出去。
                    //
                    // 为什么暂存还要 clone：窗口内 live 诊断刷新要读「本轮即将提交
                    // 的 entries」，那是**另一份所有权**（runtime 的暂存槽），与提交
                    // 载荷不是同一条命。这份 clone 是必要的，与后端实现无关。
                    let staged_entries = commit.scanner_entries.clone();
                    let report = match (self.persist_fn)(candidate.commit_store_mut(), commit) {
                        Ok(report) => report,
                        Err(error) => {
                            drop(candidate);
                            return Err(error).context("persist graph and checkpoint commit");
                        }
                    };
                    timing.commit_ms = stage.elapsed().as_millis();
                    persisted = true;
                    persist_report = Some(report);
                    stage = Instant::now();
                    // 同步路径在窗口内就把候选图装回 runtime，guard 的 `Drop` 因此
                    // 无事可做（发现挂的是候选图而不是占位句柄）。
                    // M59 S2 P2-3 复核 P0-2：释放窗口里 `graph` 句柄已被取走，
                    // 紧接着的 live 诊断刷新若去读 durable
                    // 表必然撞 `GRAPH_BACKEND_CLOSED`，整段诊断刷新失败、解析失败
                    // 文件从 status/query 里消失。本轮提交的 entries 就在手上，
                    // 先暂存给窗口内的读取出口，刷新完立刻清回「读图」。
                    runtime_cell
                        .borrow_mut()
                        .stage_pending_scanner_entries(Some(staged_entries));
                    runtime_cell
                        .borrow_mut()
                        .install_replacement(candidate, replacement);
                    timing.swap_ms = stage.elapsed().as_millis();
                    self.clear_pending_state();
                    // M59-2 B：durable 已落库，此刻才把本轮成功解析的文件记为「已索引」。
                    // 顺序不能提前到 persist 之前：那样 manifest 会声称一个只存在于内存
                    // 候选图里的内容已入图，失败/重启后该文件永久不再重试。
                    //
                    // 放在 install/clear 之后：manifest 是「已索引到哪」的缓存，durable 图
                    // 才是事实来源。写 manifest 失败时本进程的 runtime 与 durable 必须已经
                    // 一致，否则会把一次**已经成功**的提交留在半途（旧图配新 checkpoint）。
                    self.commit_indexed_hashes()?;
                    // M58.3 PR2：durable 已含本轮诊断，刷新 live 缓存使 status/query 立即反映。
                    // 必须刷到窗口里的真 runtime：`self.runtime` 这一段是占位句柄。
                    {
                        let mut runtime = runtime_cell.borrow_mut();
                        Self::refresh_live_scanner_diagnostics_on(
                            &mut runtime,
                            &self.pending_scanner_entries,
                            &self.pending_scanner_deleted_paths,
                        );
                        runtime.stage_pending_scanner_entries(None);
                    }
                } else {
                    let mut stage = Instant::now();
                    // 同上（P0-2）：窗口里读不到 durable，只能先暂存 pending 侧
                    // （本轮 + 此前 deferred 轮累积）。它的覆盖语义与下面
                    // 诊断刷新完全一致：pending 覆盖同名的
                    // durable 条目，因此刷新前后各算一次，结果与「一次算全」相同。
                    runtime_cell
                        .borrow_mut()
                        .stage_pending_scanner_entries(Some(self.pending_scanner_entries.clone()));
                    runtime_cell
                        .borrow_mut()
                        .install_replacement(candidate, replacement);
                    timing.swap_ms = stage.elapsed().as_millis();
                    // M59-2 B：deferred 失败轮的 pending 水位必须与 commit.checkpoint
                    // 停在同一提交边界上——bootstrap 轮失败 ⇒ None（下一轮重新
                    // bootstrap 重投同一批事件），既有 checkpoint ⇒ 旧值（同一批事件
                    // 按水位重投）。把失败轮的水位挂进 pending 会让下一轮从失败水位
                    // poll，事件被永久消费，重试只能等未来新事件偶然触发。
                    let pending_watermark = if prepare_failed {
                        commit.checkpoint.clone()
                    } else {
                        Some(next_checkpoint.clone())
                    };
                    self.merge_pending_state(
                        pending_watermark,
                        prepared.dirty_node_ids,
                        prepared.deleted_node_ids,
                        commit,
                        prepared.scanner_entries,
                        prepared.scanner_deleted_paths,
                    );
                    // M58.3 PR2：durable 尚未写入本轮诊断，但 live 缓存必须立即反映——
                    // 以「durable entries + pending overlay」口径刷新，同样刷到窗口
                    // 里的真 runtime（`self.runtime` 是占位句柄）。
                    {
                        let mut runtime = runtime_cell.borrow_mut();
                        Self::refresh_live_scanner_diagnostics_on(
                            &mut runtime,
                            &self.pending_scanner_entries,
                            &self.pending_scanner_deleted_paths,
                        );
                        runtime.stage_pending_scanner_entries(None);
                    }
                    if self.should_persist_pending() {
                        stage = Instant::now();
                        // deferred 提交写的是**运行时活图**（候选图已在上面 install），
                        // 因此这里必须借 `runtime_cell`——`self.runtime` 此刻还是占位句柄。
                        // 失败轮同样不推进 pending 水位（见 `persist_pending` 的文档）；
                        // guard 的 `Drop` 会从磁盘重开读侧句柄，让活图与 durable 一致。
                        let report = self
                            .persist_pending(&runtime_cell)
                            .context("persist deferred graph and checkpoint")?;
                        timing.commit_ms = stage.elapsed().as_millis();
                        persisted = true;
                        persist_report = Some(report);
                        // M59-2 B：pending 已落库，登记本轮（含此前 deferred 轮累积的）
                        // 成功解析文件为「已索引」。
                        self.commit_indexed_hashes()?;
                        // `persist_pending` 已按落库口径把 live 缓存刷到真 runtime，
                        // 这里只需撤掉窗口内的暂存，恢复「读 durable」语义。
                        runtime_cell
                            .borrow_mut()
                            .stage_pending_scanner_entries(None);
                    } else {
                        pending_dirty_total = self.pending_dirty_node_ids.len();
                    }
                }

                Ok(WindowOutput {
                    invalidated_pages,
                    rewarm_targets,
                    prepare_failures,
                    reported_checkpoint,
                    page_dep_index_coverage,
                    persist_report,
                    persisted,
                    pending_dirty_total,
                })
            })(&mut timing);

        // 窗口关闭：先让 guard 的 `Drop` 把句柄装回来（正常路径上它是 no-op，
        // 因为两种 persist 模式都已经 install 了新句柄；异常路径上它从磁盘重开），
        // 再把真 runtime 换回 `self.runtime`，最后才传播窗口内的错误。
        drop(lock_guard);
        std::mem::swap(&mut self.runtime, &mut runtime_cell.borrow_mut());
        let window = window?;

        // 7. best-effort batch warm：失败只记 warm_failures，不影响已推进的 checkpoint
        let stage = Instant::now();
        let warm_failures = self.rewarm_best_effort(&window.rewarm_targets);
        timing.rewarm_ms = stage.elapsed().as_millis();

        Ok(Self::new_machine_report(
            changeset.change_count,
            window.invalidated_pages,
            warm_failures,
            window.prepare_failures,
            self.runtime.ownership_conflict_node_ids(),
            // 部分失败时报告里也必须是**未推进**的水位，不能报一个没落库的值
            window.reported_checkpoint,
            last_poll_at,
            window.page_dep_index_coverage,
            timing,
            window.persist_report,
            window.persisted,
            window.pending_dirty_total,
        ))
    }

    /// 计算当前轮次应使用的 watermark：优先 pending checkpoint，若两者都存在取时间更靠后者。
    fn effective_checkpoint(
        &self,
        durable_checkpoint: Option<&DiffRefreshCheckpoint>,
    ) -> Option<DiffRefreshCheckpoint> {
        match (&self.pending_checkpoint, durable_checkpoint) {
            (None, Some(checkpoint)) => Some(checkpoint.clone()),
            (Some(checkpoint), None) => Some(checkpoint.clone()),
            (Some(pending), Some(durable)) => Some(max_checkpoint(pending, durable)),
            (None, None) => None,
        }
    }

    /// 清理 pending 状态。
    fn clear_pending_state(&mut self) {
        self.pending_checkpoint = None;
        self.pending_dirty_node_ids.clear();
        self.pending_commit = None;
        self.pending_scanner_entries.clear();
        self.pending_scanner_deleted_paths.clear();
        self.pending_rounds = 0;
    }

    /// 合并本轮脏节点并更新 pending 状态为最新 checkpoint/commit。
    ///
    /// `checkpoint` 为 `None` 表示本轮失败且没有可依赖的旧水位（bootstrap 失败
    /// 轮）：pending 不携带水位，下一轮重新 bootstrap；这不会覆盖 durable 中
    /// 可能存在的 checkpoint——bootstrap 只在 durable 与 pending 都为空时发生。
    fn merge_pending_state(
        &mut self,
        checkpoint: Option<DiffRefreshCheckpoint>,
        dirty_node_ids: Vec<String>,
        deleted_node_ids: Vec<String>,
        commit: IndexCommit,
        scanner_entries: Vec<(String, Vec<u8>)>,
        scanner_deleted_paths: Vec<String>,
    ) {
        let mut merged_dirty = HashSet::new();
        for id in self.pending_dirty_node_ids.iter() {
            merged_dirty.insert(id.clone());
        }
        for id in dirty_node_ids {
            merged_dirty.insert(id);
        }
        for id in deleted_node_ids {
            merged_dirty.insert(id);
        }
        self.pending_dirty_node_ids = merged_dirty.into_iter().collect();
        self.pending_dirty_node_ids.sort();
        self.pending_rounds = self.pending_rounds.saturating_add(1);
        self.pending_checkpoint = checkpoint;
        self.pending_commit = Some(commit);
        self.merge_pending_scanner_diagnostics(scanner_entries, scanner_deleted_paths);
    }

    /// M58.3 PR2：跨轮合并 pending scanner 诊断 entries。
    ///
    /// 与 scan 落库语义一致：本轮删除的文件丢弃其 pending entry 并登记删除路径；
    /// 本轮脏文件的 entry 覆盖同名旧 entry（后者覆盖前者），并清除其陈旧
    /// 删除记录（文件被重新创建）。不变式：pending entries 与 deleted paths 不交。
    fn merge_pending_scanner_diagnostics(
        &mut self,
        entries: Vec<(String, Vec<u8>)>,
        deleted_paths: Vec<String>,
    ) {
        self.pending_scanner_entries
            .retain(|(path, _)| !deleted_paths.contains(path));
        for path in deleted_paths {
            if !self.pending_scanner_deleted_paths.contains(&path) {
                self.pending_scanner_deleted_paths.push(path);
            }
        }
        for (path, bytes) in entries {
            self.pending_scanner_entries.retain(|(p, _)| p != &path);
            self.pending_scanner_deleted_paths.retain(|p| p != &path);
            self.pending_scanner_entries.push((path, bytes));
        }
    }

    /// 当前 pending 状态是否达到持久化阈值或轮次回退条件。
    fn should_persist_pending(&self) -> bool {
        self.pending_dirty_node_ids.len() > self.persist_policy.dirty_node_threshold
            || self.pending_rounds >= self.persist_policy.max_pending_rounds
    }

    /// 执行 pending 结果的 durable 持久化；成功后清理 pending 状态用于后续轮次。
    ///
    /// `runtime` 由调用方给出而不是读 `self.runtime`：deferred 路径在
    /// 「图后端释放窗口」里被触发，那个窗口内真 runtime 被临时移进了编排器
    /// 局部持有的 `RefCell`（见 [`GraphLockReleaseGuard`]），而 `self.runtime`
    /// 只是一份占位值。写成 `&RefCell<GraphRuntime>` 而不是 `&mut GraphRuntime`：
    /// pending commit 是 `&mut self` 的借用，同时还要可变借用 runtime，两者都
    /// 在 `self` 之外/之内分不开，只能按需借。
    fn persist_pending(
        &mut self,
        runtime: &std::cell::RefCell<GraphRuntime>,
    ) -> Result<PersistReport> {
        // P1-4：提交契约按所有权接收 `IndexCommit`，于是这里**必须把 pending
        // commit 取出来**（`take`）再交出去，而不是像早先那样借一份。
        //
        // 代价是「提交失败后 pending 还要留着重试」这条不变式要自己维护：本函数
        // 因此写成「取出 → 挂载载荷 → 提交 → 失败放回 / 成功保持已清空」。
        // 放回时必须把（可能已被改写的）commit 塞回去，否则下一轮
        // `persist_pending` 会在 `missing pending commit` 上直接失败，而那颗
        // 脏数据其实还在内存活图里、只是再也没机会落库了。
        let mut commit = self
            .pending_commit
            .take()
            .context("missing pending commit for persistence")?;
        // M58.3 复核返修：跨轮累积的 scanner 诊断 entries 挂到 pending commit
        // 载荷上，与图/checkpoint 同一事务原子落库；失败则 pending 状态
        // （含诊断 overlay）整体保留，下一轮随 commit 一起重试。
        commit.scanner_entries = self.pending_scanner_entries.clone();
        commit.scanner_deleted_paths = self.pending_scanner_deleted_paths.clone();
        // deferred 路径写的是**运行时活图**（candidate 早已 install 成 live），
        // 所以这里取的是 runtime 持有的后端而不是候选图句柄。
        // 提交成败都要能收敛，所以「提交用那份」与「失败后留着重试的那份」必须
        // 分开持有：契约吃 owned，于是这里先留一份备份再移交。
        //
        // 为什么这里**允许**一次 clone：`persist_pending` 的语义是「drop 之前
        // 必须还有一份能重试的 commit」，而 owned 契约把它交出去了。这份拷贝是
        // 语义要求的，不是实现偷懒——P1-4 要消掉的是 grafeo 实现里那条「纯粹为
        // 了借一个引用而复制整份」的 clone，它此前**每轮提交**都发生一次。
        //
        // 借用拆分：`persist_fn` 是 `&mut self` 字段，`store` 借的是调用方传入的
        // `runtime`（不是 `self.runtime`），两者是不同对象，先取 store 再取
        // `persist_fn` 不会撞借用冲突。
        let retry_copy = commit.clone();
        let result = {
            let mut runtime_guard = runtime.borrow_mut();
            let store = runtime_guard
                .graph
                .commit_store_mut()
                .context("graph backend unavailable while persisting pending changes")?;
            (self.persist_fn)(store, commit)
        };
        let report = match result {
            Ok(report) => report,
            Err(error) => {
                // 失败出口：把载荷完备的 commit 放回 pending。下一轮重试不必再等
                // 一次 prepare——脏节点 id 与水位都还在原处，活图（deferred 已
                // install）也还是这一份内容。
                //
                // 不放回会让下一轮 `persist_pending` 直接以
                // `missing pending commit` 失败：脏数据还在活图里，却再也没有
                // 落库的机会，只能等进程重启后从 durable（旧内容）重来。
                self.pending_commit = Some(retry_copy);
                return Err(error).context("persist pending graph and checkpoint");
            }
        };
        self.clear_pending_state();
        // durable 已更新且 overlay 清空，live 缓存直接反映最新持久化口径。
        // 刷到调用方给的这份 runtime（窗口内是 `runtime_cell` 里的真句柄；
        // `self.runtime` 那一段是占位值，刷进去等于白刷）。
        Self::refresh_live_scanner_diagnostics_on(
            &mut runtime.borrow_mut(),
            &self.pending_scanner_entries,
            &self.pending_scanner_deleted_paths,
        );
        Ok(report)
    }

    /// 登记本轮成功解析的源文件为「待确认已索引」。
    ///
    /// `parse_failures` 里的逻辑路径跳过——它们内容已进镜像但未进图，必须保持
    /// 失配以便下一轮重投。路径未在 manifest 中登记时不处理（非本 session
    /// 管理的文件）。
    ///
    /// 只登记**逻辑路径**，不在这里写 manifest：此刻内容仅在内存候选图里，
    /// 落库结果未知。真正写 `indexed_hash` 的是 [`Self::commit_indexed_hashes`]。
    fn stage_indexed_paths(&mut self, parse_failures: &[crate::scanner::indexer::ParseFailure]) {
        let failed_paths: HashSet<&str> = parse_failures
            .iter()
            .map(|failure| failure.logical_path.as_str())
            .collect();
        // 本轮解析失败的路径必须**撤下**登记：deferred 模式下它们可能是上一轮
        // 成功登记过的，而 manifest 里的 `hash` 已经指向本轮这份解析不出来的
        // 新内容。留着会让 `commit_indexed_hashes` 把未入图的内容标成已索引。
        self.pending_indexed_paths
            .retain(|path| !failed_paths.contains(path.as_str()));

        let mut staged: HashSet<String> = self.pending_indexed_paths.iter().cloned().collect();
        for file in &self.manifest.files {
            if file.deleted || file.hash.is_none() {
                continue;
            }
            if failed_paths.contains(file.source_path.as_str()) {
                continue;
            }
            staged.insert(file.source_path.clone());
        }
        self.pending_indexed_paths = staged;
    }

    /// 把已登记文件的镜像 hash 记为「已索引」并落盘。
    ///
    /// **只在 durable 落库成功后调用**：`indexed_hash` 的语义是「图已成功索引
    /// 到这个内容」，而 prepare 只把内容放进内存候选图。提前写会让失败/重启
    /// 后的文件被真实 bootstrap 判 unchanged，进而被空 ChangeSet 分支永久跳过。
    ///
    /// 只对本轮登记过的路径求值，因此 deferred 模式下跨轮累积的 pending 也能
    /// 在真正落库的那一轮一次性收敛。
    fn commit_indexed_hashes(&mut self) -> Result<()> {
        if self.pending_indexed_paths.is_empty() {
            return Ok(());
        }
        let staged = std::mem::take(&mut self.pending_indexed_paths);
        for file in self.manifest.files.iter_mut() {
            if file.deleted || file.hash.is_none() || !staged.contains(&file.source_path) {
                continue;
            }
            file.indexed_hash = file.hash.clone();
        }
        self.session_manager
            .write_manifest(&self.manifest)
            .context("persist session manifest after durable commit")
    }

    /// M58.3 PR2：以「durable entries 应用 pending overlay」口径计算并刷新
    /// runtime 的 scanner 诊断缓存。
    ///
    /// overlay：pending 覆盖（脏文件）/删除的路径从 durable entries 中剔除，
    /// 再附加 pending entries，按全库合并（与 `scan` 报告口径同源）。
    /// 读取/合并失败时不阻塞刷新主流程（下一轮 install/persist 再试），但必须
    /// 在诊断缓存留一条稳定的 `SCANNER_DIAGNOSTICS_REFRESH_FAILED` warning，
    /// 让 status/query 能透出「scanner 诊断缓存可能陈旧」（M58.3 复核返修）；
    /// 成功刷新时由 `replace_scanner_diagnostics` 一并清除该 warning。
    /// 把 durable entries 与 pending overlay 合成一份诊断 entry 集合。
    ///
    /// overlay 语义（与 `scan` 报告同源，M58.3 PR2）：脏文件/已删路径从 durable
    /// 中剔除，再附加 pending entries——否则同一个文件会同时以「旧诊断」和
    /// 「本轮诊断」两份身份参与合并。
    ///
    /// 抽成不接受 `&self` 的纯函数，是为了让释放窗口内也能算出这份集合：那一段
    /// 读不到 durable（图句柄已交还），只能把 pending 侧算好后暂存进 runtime
    /// （见 `GraphRuntime::stage_pending_scanner_entries`）。
    fn merge_scanner_diagnostic_sources(
        durable: &[(String, Vec<u8>)],
        pending: &[(String, Vec<u8>)],
        deleted_paths: &[String],
    ) -> Vec<(String, Vec<u8>)> {
        if pending.is_empty() && deleted_paths.is_empty() {
            return durable.to_vec();
        }
        let overlay_paths: HashSet<&str> = pending
            .iter()
            .map(|(path, _)| path.as_str())
            .chain(deleted_paths.iter().map(|path| path.as_str()))
            .collect();
        let mut entries: Vec<(String, Vec<u8>)> = durable
            .iter()
            .filter(|(path, _)| !overlay_paths.contains(path.as_str()))
            .cloned()
            .collect();
        entries.extend(pending.iter().cloned());
        entries
    }

    /// 把 live scanner 诊断缓存刷到**指定** runtime。
    ///
    /// 释放窗口内必须直接传窗口自己持有的那份 runtime：`self.runtime` 那一段是
    /// 占位句柄，刷进去的缓存会在窗口收尾被整体丢弃——live/status 于是停在旧
    /// 诊断上，这正是 `m58_3_pr2` 那批判失败用例的口径。
    fn refresh_live_scanner_diagnostics_on(
        runtime: &mut GraphRuntime,
        pending: &[(String, Vec<u8>)],
        pending_deleted: &[String],
    ) {
        let result = (|| -> Result<Vec<crate::output::Diagnostic>> {
            // 释放窗口内 `graph` 句柄已被取走，读它只会得到 `GRAPH_BACKEND_CLOSED`。
            // 那一段的 durable 侧由 `stage_pending_scanner_entries` 交棒：暂存本来就是
            // 「本轮要提交的那份」，这里再叠 overlay 与直接读图同口径。
            //
            // 暂存非空时**仍然读一次 durable 表**：暂存只覆盖本轮提交的那些路径，
            // 其余文件的条目只能从表里取。把暂存当成 durable 全集会让「本轮没碰
            // 的文件」从 live 诊断里凭空消失。
            let staged = runtime.staged_scanner_entries().map(<[_]>::to_vec);
            let durable = if runtime.graph.is_closed() {
                staged.clone().unwrap_or_default()
            } else {
                match runtime.graph.load_scanner_diagnostic_entries() {
                    Ok(loaded) => loaded,
                    // 读不了表时退回暂存：它至少是本轮真实的提交内容。但降级必须
                    // 可见——静默退回会让损坏的 durable 表永远不报警
                    // （`refresh_failure_surfaces_stale_cache_warning` 断言的正是这条）。
                    Err(error) if staged.is_some() => {
                        runtime.mark_scanner_diagnostics_refresh_failed(&error);
                        staged.clone().unwrap_or_default()
                    }
                    Err(error) => {
                        return Err(error).context("load durable scanner diagnostic entries");
                    }
                }
            };
            // 暂存侧也是 durable 的一部分（本轮即将提交 / 已提交的那份），
            // 因此用它覆盖同名条目，而不是只把它当 overlay 叠在后面。
            let mut entries = durable;
            if let Some(staged) = staged {
                let staged_paths: HashSet<&str> =
                    staged.iter().map(|(path, _)| path.as_str()).collect();
                entries.retain(|(path, _)| !staged_paths.contains(path.as_str()));
                entries.extend(staged);
            }
            let entries =
                Self::merge_scanner_diagnostic_sources(&entries, pending, pending_deleted);
            ProjectIndexer::merge_scanner_diagnostic_entries(&entries)
                .context("merge live scanner diagnostic entries")
        })();
        match result {
            Ok(diagnostics) => runtime.replace_scanner_diagnostics(diagnostics),
            // 失败不静默：保留旧缓存的同时追加稳定 warning（同 code 不堆叠）
            Err(error) => runtime.mark_scanner_diagnostics_refresh_failed(&error),
        }
    }

    /// 使用标准线程 sleep 执行一次限流 Tick 循环。
    pub fn run_tick_loop(&mut self, max_attempts: usize) -> Result<DiffRefreshTickReport> {
        self.run_tick_loop_with_sleep(max_attempts, |delay_secs| {
            std::thread::sleep(Duration::from_secs(delay_secs))
        })
    }

    /// 使用可注入 sleep 的 Tick 循环，便于 TDD 覆盖退避时序。
    pub fn run_tick_loop_with_sleep<F>(
        &mut self,
        max_attempts: usize,
        mut sleep_fn: F,
    ) -> Result<DiffRefreshTickReport>
    where
        F: FnMut(u64),
    {
        run_tick_loop_with_hooks(
            max_attempts,
            || self.refresh_once(),
            |delay_secs| sleep_fn(delay_secs),
        )
    }

    /// 收集 re-warm 目标：当前 warm cache 中受影响页面的 (page_id, budget)。
    ///
    /// `read_model` 由调用方给出而不是读 `self.runtime`：这个函数在「图后端释放
    /// 窗口」里被调用，而窗口内 `self.runtime` 是一份占位值（真 runtime 在
    /// `Rc<RefCell<..>>` 里）。用它读出的 targets 永远是空集——warm 会静默变成
    /// 什么都不做，而 `warm_failures` 也会随之永远为空。
    fn collect_rewarm_targets(
        read_model: Option<&Arc<RuntimeReadModel>>,
        invalidated_pages: &[String],
    ) -> Vec<(String, String)> {
        let Some(read_model) = read_model else {
            return Vec::new();
        };
        let mut targets: Vec<(String, String)> = read_model
            .page_logic_availability
            .keys()
            .filter_map(|key| {
                let mut parts = key.splitn(2, '\n');
                let page_id = parts.next()?;
                let budget = parts.next()?;
                if invalidated_pages.iter().any(|page| page == page_id) {
                    Some((page_id.to_string(), budget.to_string()))
                } else {
                    None
                }
            })
            .collect();
        targets.sort();
        targets
    }

    /// best-effort re-warm：逐页检查 BatchWarmReport.pages[*].success；
    /// 外层 Err 视为整批失败，均只记入 warm_failures。
    fn rewarm_best_effort(&mut self, targets: &[(String, String)]) -> Vec<String> {
        if targets.is_empty() {
            return Vec::new();
        }
        match (self.warm_fn)(&mut self.runtime, targets) {
            Ok(report) => {
                let mut failures: Vec<String> = report
                    .pages
                    .iter()
                    .filter(|page| !page.success)
                    .map(|page| page.page_id.clone())
                    .collect();
                failures.sort();
                failures
            }
            Err(_) => {
                let mut failures: Vec<String> =
                    targets.iter().map(|(page_id, _)| page_id.clone()).collect();
                failures.sort();
                failures
            }
        }
    }
}

/// 当前 Unix 毫秒时间。
fn now_unix_millis() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

/// 读取环境变量中的 usize 配置，读取失败时使用回退值。
fn read_env_usize(env_key: &str, fallback: usize) -> usize {
    std::env::var(env_key)
        .ok()
        .and_then(|raw| raw.parse::<usize>().ok())
        .unwrap_or(fallback)
}

fn max_source_cursor(left: &SourceCursor, right: &SourceCursor) -> SourceCursor {
    if left.updated_at_ms > right.updated_at_ms {
        return left.clone();
    }
    if left.updated_at_ms < right.updated_at_ms {
        return right.clone();
    }

    let mut boundary_event_ids = left
        .boundary_event_ids
        .iter()
        .chain(right.boundary_event_ids.iter())
        .cloned()
        .collect::<Vec<_>>();
    boundary_event_ids.sort();
    boundary_event_ids.dedup();
    SourceCursor::new(left.updated_at_ms, boundary_event_ids)
}

fn max_checkpoint(
    left: &DiffRefreshCheckpoint,
    right: &DiffRefreshCheckpoint,
) -> DiffRefreshCheckpoint {
    DiffRefreshCheckpoint {
        active: max_source_cursor(&left.active, &right.active),
        deleted: max_source_cursor(&left.deleted, &right.deleted),
    }
}
