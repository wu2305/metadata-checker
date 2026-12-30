//! 图存储抽象模块
//!
//! M39：把图查询、图写入、索引状态提交拆开，让 query 不再绑定 redb。
//! 读写分离：GraphReadStore / GraphWriteStore / IndexStateStore。

use crate::graph::{Edge, FileState, Node};
use crate::ownership::FileContributionLedger;
use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt;

/// 图存储操作结果
pub type GraphStoreResult<T> = Result<T, GraphStoreError>;

/// 图存储错误枚举
///
/// 内部图存储错误的稳定 code 来源，不直接复用 ToolErrorCode，但预留统一映射函数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GraphStoreError {
    /// 节点或资源不存在
    NotFound { resource: String },
    /// 参数非法
    InvalidArgument { message: String },
    /// 打开数据库失败
    OpenFailed { path: String, reason: String },
    /// 读取失败
    ReadFailed { reason: String },
    /// 写入失败
    WriteFailed { reason: String },
    /// 序列化失败
    SerializeFailed { reason: String },
    /// 反序列化失败
    DeserializeFailed { reason: String },
    /// 获取锁超时
    LockTimeout { path: String },
    /// 权限不足
    PermissionDenied { path: String },
    /// 数据损坏
    Corrupted { reason: String },
    /// 不支持的操作
    UnsupportedOperation { message: String },
    /// 写入的节点或边违反 `graph_schema.rs` 契约表（L0 写入校验）；
    /// `message` 已含源文件、节点或边与具体原因。
    SchemaViolation { message: String },
    /// 图违反了 [`crate::graph_invariants`] 的规则：扫描器自己的错误，不是文件的错误。
    InvariantViolation { message: String },
}

impl GraphStoreError {
    /// 返回稳定错误码字符串
    pub fn code(&self) -> &'static str {
        match self {
            GraphStoreError::NotFound { .. } => "GRAPH_DB_NOT_FOUND",
            GraphStoreError::InvalidArgument { .. } => "INVALID_ARGUMENT",
            GraphStoreError::OpenFailed { .. } => "GRAPH_DB_OPEN_FAILED",
            GraphStoreError::ReadFailed { .. } => "GRAPH_DB_READ_FAILED",
            GraphStoreError::WriteFailed { .. } => "GRAPH_DB_WRITE_FAILED",
            GraphStoreError::SerializeFailed { .. } => "GRAPH_DB_SERIALIZE_FAILED",
            GraphStoreError::DeserializeFailed { .. } => "GRAPH_DB_DESERIALIZE_FAILED",
            GraphStoreError::LockTimeout { .. } => "GRAPH_DB_LOCK_TIMEOUT",
            GraphStoreError::PermissionDenied { .. } => "GRAPH_DB_PERMISSION_DENIED",
            GraphStoreError::Corrupted { .. } => "GRAPH_DB_CORRUPTED",
            GraphStoreError::UnsupportedOperation { .. } => "GRAPH_DB_UNSUPPORTED_OPERATION",
            GraphStoreError::SchemaViolation { .. } => "GRAPH_SCHEMA_VIOLATION",
            GraphStoreError::InvariantViolation { .. } => "GRAPH_INVARIANT_VIOLATION",
        }
    }
}

impl fmt::Display for GraphStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GraphStoreError::NotFound { resource } => {
                write!(f, "Graph store resource not found: {}", resource)
            }
            GraphStoreError::InvalidArgument { message } => {
                write!(f, "Invalid graph store argument: {}", message)
            }
            GraphStoreError::OpenFailed { path, reason } => {
                write!(f, "Failed to open graph store at {}: {}", path, reason)
            }
            GraphStoreError::ReadFailed { reason } => {
                write!(f, "Graph store read failed: {}", reason)
            }
            GraphStoreError::WriteFailed { reason } => {
                write!(f, "Graph store write failed: {}", reason)
            }
            GraphStoreError::SerializeFailed { reason } => {
                write!(f, "Graph store serialize failed: {}", reason)
            }
            GraphStoreError::DeserializeFailed { reason } => {
                write!(f, "Graph store deserialize failed: {}", reason)
            }
            GraphStoreError::LockTimeout { path } => {
                write!(f, "Graph store lock timeout at: {}", path)
            }
            GraphStoreError::PermissionDenied { path } => {
                write!(f, "Graph store permission denied at: {}", path)
            }
            GraphStoreError::Corrupted { reason } => {
                write!(f, "Graph store corrupted: {}", reason)
            }
            GraphStoreError::UnsupportedOperation { message } => {
                write!(f, "Graph store unsupported operation: {}", message)
            }
            GraphStoreError::SchemaViolation { message } => {
                write!(f, "Graph schema violation: {}", message)
            }
            GraphStoreError::InvariantViolation { message } => write!(
                f,
                "The graph would not be correct, so it was not saved. \
                 This is a mistake in the tool, not in the project files. {message}"
            ),
        }
    }
}

impl std::error::Error for GraphStoreError {}

impl GraphStoreError {
    /// 错误文本里的稳定错误码是不是**正好** `code`。
    ///
    /// 为什么需要它：`code()` 只按变体取码，而 ownership 的三类拒载
    /// （`GRAPH_OWNERSHIP_SCHEMA_STALE` / `GRAPH_PROJECT_BINDING_REQUIRED` /
    /// `GRAPH_PROJECT_BINDING_MISMATCH`）写在 `reason` 文本里——它们共用一个
    /// 变体（`OpenFailed`），变体名区分不出来。evidence 形态与 redb 侧
    /// `anyhow::bail!("GRAPH_...")` 同属「稳定错误码 + 说明」的一段文本。
    ///
    /// 判定不是子串包含，而是「`code` 后面紧跟文本结束、`:`、空白或另一种
    /// 非码字符」：错误码常量之间有真前缀关系（`GRAPH_PROJECT_BINDING` 是
    /// REQUIRED 与 MISMATCH 的公共前缀），裸 `contains` 会让
    /// `reason_code_is("GRAPH_PROJECT_BINDING")` 同时命中两种语义完全不同的
    /// 拒载，测试里用宽码就会变成假绿。写成边界比对后，「查父前缀」不再是
    /// 一次悄悄放水的匹配，而是明确不成立。
    ///
    /// 只服务测试与诊断读取，别让生产控制流依赖文本：`reason` 是给人看的
    /// 说明，改措辞不该改程序行为。
    pub fn reason_code_is(&self, code: &str) -> bool {
        if code.is_empty() {
            return false;
        }
        let text = self.to_string();
        text.match_indices(code).any(|(start, _)| {
            // 码的左边界同样要比：否则 `FOO_GRAPH_OWNERSHIP_SCHEMA_STALE`
            // 这类拼接文本会命中后缀。
            let left_ok =
                start == 0 || !text[..start].chars().next_back().is_some_and(is_code_char);
            let rest = &text[start + code.len()..];
            let right_ok = !rest.chars().next().is_some_and(is_code_char);
            left_ok && right_ok
        })
    }
}

/// 稳定错误码允许出现的字符：大写字母、数字、下划线。
///
/// 用它划边界而不是枚举分隔符：错误码的书写规则（`GRAPH_...` / `SCANNER_...`
/// / `GQL_...`）比分隔符集合稳定得多，`reason_code_is("GRAPH_DB")` 因此不会
/// 命中 `GRAPH_DB_CORRUPTED`。
fn is_code_char(ch: char) -> bool {
    ch.is_ascii_uppercase() || ch.is_ascii_digit() || ch == '_'
}

/// `.grafeo` 扩展名是图后端选择器。
///
/// grafeo 对新路径按扩展名选存储格式，单文件格式只认 `.grafeo`
/// （见 `GrafeoGraphStore::open`），所以扫描/运行时路径用同一个判定分流：
/// `.grafeo` 走 Grafeo 直写后端，其余一律走默认 redb。redb 的 `.graphdb`
/// 只是惯例名，没有格式约束。
pub fn is_grafeo_db_path(path: &std::path::Path) -> bool {
    path.extension().is_some_and(|ext| ext == "grafeo")
}

/// 只读 GQL 查询的失败：稳定错误码 + 面向调用方（LLM）的说明。
///
/// 独立于 `GraphStoreError`：后者描述存储层故障，而 GQL 调用方要靠 `code`
/// 决定下一步——`GQL_READ_ONLY` 说明语句本身被禁止（换成读查询），
/// `GQL_QUERY_INVALID` 说明语法/语义有误（按错误位置改写），
/// `GQL_QUERY_TIMEOUT` 说明查询太重（收窄条件），
/// `GQL_BACKEND_UNSUPPORTED` 说明当前图库不是 `.grafeo`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GqlError {
    /// 稳定错误码
    pub code: &'static str,
    /// 说明文本（引擎原始报错 / 拒绝原因）
    pub message: String,
}

impl GqlError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl fmt::Display for GqlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for GqlError {}

/// 只读 GQL 查询的结果表（M59-3 C4）。
///
/// 与具体图后端无关：值已经从引擎类型转成 JSON，runtime 与 CLI 只认这张表。
/// `total_rows` 是引擎实际返回的行数，`rows` 最多保留调用方给的 `max_rows` 行，
/// 超出部分丢弃并把 `truncated` 置位——LLM 调用方据此知道结果不完整，
/// 应该收窄查询而不是把截断后的表当全集。
#[derive(Debug, Clone, PartialEq)]
pub struct GqlRows {
    /// RETURN 子句的列名
    pub columns: Vec<String>,
    /// 保留下来的行，每行与 `columns` 一一对应
    pub rows: Vec<Vec<serde_json::Value>>,
    /// 引擎返回的总行数（截断前）
    pub total_rows: usize,
    /// `rows` 是否被 `max_rows` 截断
    pub truncated: bool,
    /// 结果可能不是提问者想要的答案的原因：查询里有图中不存在的名称，或图比源文件旧。
    pub warnings: Vec<String>,
}

impl GqlRows {
    /// 结构化 JSON 形态：`{columns, rows, row_count, total_rows, truncated}`，
    /// 有需要提醒的事时另有 `warnings`。
    pub fn to_json(&self) -> serde_json::Value {
        let mut table = serde_json::json!({
            "columns": self.columns,
            "rows": self.rows,
            "row_count": self.rows.len(),
            "total_rows": self.total_rows,
            "truncated": self.truncated,
        });
        if !self.warnings.is_empty() {
            table["warnings"] = serde_json::json!(self.warnings);
        }
        table
    }

    /// 人类可读的 TSV：首行列名，其后每行一条记录；非字符串值按 JSON 文本输出。
    /// 制表符与换行在单元格里会破坏列对齐，统一转义成 `\t` / `\n`。
    pub fn to_tsv(&self) -> String {
        fn cell(value: &serde_json::Value) -> String {
            let text = match value {
                serde_json::Value::String(text) => text.clone(),
                other => other.to_string(),
            };
            text.replace('\t', "\\t").replace('\n', "\\n")
        }
        let mut out = self.columns.join("\t");
        for row in &self.rows {
            out.push('\n');
            out.push_str(&row.iter().map(cell).collect::<Vec<_>>().join("\t"));
        }
        if self.truncated {
            out.push_str(&format!(
                "\n# 已截断：返回 {} 行，仅显示前 {} 行",
                self.total_rows,
                self.rows.len()
            ));
        }
        for warning in &self.warnings {
            out.push_str(&format!("\n# 注意：{warning}"));
        }
        out
    }
}

/// 节点边的视图（owned，避免 trait 生命周期复杂化）
#[derive(Debug, Clone)]
pub struct GraphEdgeView {
    pub node: Node,
    pub edge: Edge,
}

/// 节点的邻居（出边和入边）
#[derive(Debug, Clone)]
pub struct GraphNeighbors {
    pub outgoing: Vec<GraphEdgeView>,
    pub incoming: Vec<GraphEdgeView>,
}

/// 图只读存储 trait
///
/// 不包含 reader/writer/dataflow 这类业务 helper，只表达低语义图读取能力。
pub trait GraphReadStore {
    /// 按 ID 获取节点（返回克隆）
    fn get_node(&self, node_id: &str) -> GraphStoreResult<Option<Node>>;

    /// 按 ID 获取节点的出边和入边
    ///
    /// 排序契约：redb hydrate 按 [`edge_storage_key`] 升序插边、petgraph
    /// 邻接按插入倒序枚举，复合结果为**该键降序**——这是既有查询输出的
    /// 事实标准（语料快照与其绑死）；grafeo / memory 后端按同键降序对齐。
    fn get_node_edges(&self, node_id: &str) -> GraphStoreResult<Option<GraphNeighbors>>;

    /// 节点总数
    fn node_count(&self) -> GraphStoreResult<usize>;

    /// 边总数
    fn edge_count(&self) -> GraphStoreResult<usize>;

    /// 遍历所有节点（返回 owned Node，避免生命周期复杂化）
    ///
    /// 排序契约：redb hydrate 按 NODES_TABLE 键序（= 节点 id 字典序）插点，
    /// `NodeIndex` 升序即为 id 字典序；grafeo / memory 按 id 字典序对齐。
    fn iter_nodes(&self) -> GraphStoreResult<Box<dyn Iterator<Item = Node> + '_>>;
}

/// 图写入存储 trait
///
/// 写接口接收完整 Node / Edge，方便后续自定义新增节点和边。
/// 不继承 GraphReadStore，读写可独立组合。
pub trait GraphWriteStore {
    /// 插入或更新节点
    fn upsert_node(&mut self, node: Node) -> GraphStoreResult<()>;

    /// 添加边
    fn add_edge(&mut self, edge: Edge) -> GraphStoreResult<()>;

    /// 按 ID 列表删除节点
    fn remove_nodes_by_ids(&mut self, node_ids: &[String]) -> GraphStoreResult<()>;

    /// 已写入节点的类型；节点不存在返回 `None`。
    ///
    /// 写入校验（[`crate::graph_write_guard::SchemaGuard`]）要靠它解析边的端点类型：
    /// 增量扫描时边可以指向别的文件早已写入的节点，只看本次写过的节点不够。
    /// 只读取类型，不构造整个 `Node`（Grafeo 侧要解析 meta 文本，这里不需要）。
    fn node_type_of(&self, node_id: &str) -> GraphStoreResult<Option<crate::graph::NodeType>>;

    /// 把整张图换成给定的节点和边，只写与现状不同的部分。
    ///
    /// 与「清空后逐条写入」结果相同：不在清单里的节点和边会被删掉，节点的 meta 直接覆盖、
    /// 不与旧值合并。返回 `false` 表示后端没有实现、一个字都没写，由调用方清空重写。
    fn replace_graph(
        &mut self,
        _nodes: &[Cow<'_, Node>],
        _edges: &[&Edge],
    ) -> GraphStoreResult<bool> {
        Ok(false)
    }
}

/// 来源账本（ownership）提交能力。
///
/// M59 S2 P2-2：把 ownership 扫描从 `GraphDB` 具体 API 提成后端无关契约。
/// 之前扫描编排（`scanner::indexer`）只能对 redb 句柄做账本重建，`.grafeo`
/// 库因此必须 fail-closed 拒绝 ownership 扫描。契约拉出来之后，两个后端各自
/// 实现「读账本 / 写账本」，编排层只认 trait。
///
/// 为什么单独一个 trait 而不并进 `GraphWriteStore`：ownership 是**可选的**
/// 提交语义——未绑定项目的普通图库（内存 store、browser 侧的等价后端）根本
/// 没有账本，让它们为了实现 trait 而返回「不支持」会把「后端不支持」和
/// 「这个库没启用 ownership」混成同一个信号。这里只保留真正拥有账本的后端。
///
/// 契约里没有 `rebuild_graph_from_ledgers`：那一步的入参是
/// `&mut dyn GraphStore`，而枚举后端（`ScanBackend`）没法把自身降级成
/// `&mut dyn` 再还回来。因此重建仍由编排层对 `GraphWriteStore` 调用，
/// 本 trait 只负责账本的读写与校验。
pub trait OwnershipStore {
    /// 当前句柄持有的来源账本；未启用 ownership 的库返回 `None`。
    fn ownership_ledgers(
        &self,
    ) -> Option<&std::collections::BTreeMap<String, FileContributionLedger>>;

    /// 用完整账本快照替换当前句柄的账本（落盘发生在下一次 `persist_index`）。
    ///
    /// 实现必须先校验再替换：快照的项目绑定、版本、key/`origin_file` 一致性
    /// 不合法时直接报错，不能让非法输入先进内存再在下一次提交时炸。
    fn replace_ownership_ledgers(
        &mut self,
        ledgers: std::collections::BTreeMap<String, FileContributionLedger>,
    ) -> GraphStoreResult<()>;
}

/// 「既是图，也有来源账本」的组合契约（M59 S2 P2-2）。
///
/// 为什么需要这个空 trait：ownership 重建要在**同一个**句柄上先清空图、
/// 再由账本派生、最后回写账本。Rust 的 trait object 一次只能命名一个非 auto
/// trait（`dyn GraphStore + OwnershipStore` 直接编译不过），所以必须把它们
/// 合成一条契约。做成 supertrait 而不是把方法搬进 `GraphStore`：没有账本的
/// 后端（`memory_graph_store`）不该被迫实现一组「永远返回不支持」的方法。
pub trait GraphStoreWithOwnership: GraphStore + OwnershipStore {}

impl<T: GraphStore + OwnershipStore + ?Sized> GraphStoreWithOwnership for T {}

/// 组合读写 trait（用于需要同时读写的场景）
pub trait GraphStore: GraphReadStore + GraphWriteStore {}

impl<T: GraphReadStore + GraphWriteStore + ?Sized> GraphStore for T {}
/// 索引提交单元
///
/// 一次索引操作产生的图变更 + 文件状态快照。
/// `checkpoint` 仅 diff-refresh 通路设置，与 graph/file states 在同一
/// write transaction 提交；其余调用点显式传 `None`。
/// `delta` 为 M56 增量持久化负载：`Some` 时 persist 只写受影响
/// node/edge/file-state keys 并把 v2 shadow 标记 Stale；
/// `None` 时维持全量重写（显式 full rebuild/compaction 路径，v2 置 Current）。
#[derive(Debug, Clone)]
pub struct IndexCommit {
    pub file_states: HashMap<String, FileState>,
    pub dirty_nodes: Vec<String>,
    pub deleted_nodes: Vec<String>,
    /// diff-refresh checkpoint（active/deleted 双 cursor 水位）
    pub checkpoint: Option<crate::diff_refresh::DiffRefreshCheckpoint>,
    /// M56 增量持久化 delta；`None` 表示走全量重写路径
    pub delta: Option<IndexDelta>,
    /// M58.3 复核返修：scanner 诊断载荷，与 nodes/edges/file_states/checkpoint
    /// 在同一 write transaction 落库（同生共死，避免 checkpoint 已推进但诊断
    /// 陈旧的持久不一致）。
    /// `scanner_entries`：本轮脏文件的 `(logical_path, 序列化计数 bytes)`，
    /// 覆盖同 key 旧值；计数为零的修复文件也携带 entry 以覆盖旧值。
    /// `scanner_deleted_paths`：已删除文件的 logical_path，移除其 entry。
    /// 两者皆空表示本次提交不涉及 scanner 诊断变更。
    pub scanner_entries: Vec<(String, Vec<u8>)>,
    /// 已删除文件的 logical_path 列表，落库时移除其 scanner 诊断 entry
    pub scanner_deleted_paths: Vec<String>,
}

/// M56：增量持久化 delta（由 scanner 在 remove/re-add 时收集，persist 只消费）。
#[derive(Debug, Clone)]
pub struct IndexDelta {
    /// 新增/变更节点的 incident edges（apply 后快照，按键去重）
    pub dirty_edges: Vec<crate::graph::Edge>,
    /// 被删节点的 incident edge keys（apply 前快照）
    pub removed_edge_keys: Vec<String>,
    /// file state 发生变化的文件路径
    pub changed_file_states: Vec<String>,
    /// 已删除文件的路径
    pub removed_file_paths: Vec<String>,
}

/// v2 shadow 状态。
///
/// `Current`：v2 与 v1 一致，`GraphDB::open` 优先 v2 hydrate；
/// `Stale`：v1 已有增量提交而 v2 未重建，open 必须跳过 v2 走 v1 hydrate。
/// 类型放在 graph_store（ungated），供 PersistReport 跨 feature 引用。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum V2ShadowState {
    Current,
    Stale,
}

/// M56：一次 persist 提交的成本报告。
///
/// 由 `GraphDB::persist_commit` 返回；`IndexStateStore::persist_index`
/// 的 `IndexReport` 保持高层摘要不变。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PersistReport {
    /// 受影响的节点 keys 数（removed + dirty）
    pub dirty_nodes: usize,
    /// 受影响的 edge keys 数（delta 路径为 removed+dirty；全量路径为全图边数）
    pub dirty_edges: usize,
    /// 受影响的 file-state keys 数（delta 路径为 changed+removed；全量路径为全量 states）
    pub changed_file_states: usize,
    /// 本轮实际写入 redb 的字节数（insert 的 key+value 合计；remove 不计）
    pub bytes_written: u64,
    /// persist 提交耗时（毫秒）
    pub commit_ms: u128,
    /// 是否走了全量 durable rewrite（delta=None 的显式 full rebuild 路径）。
    /// 空提交（无 dirty 且无 checkpoint）标记 false，因为没有实际写入。
    pub full_rewrite: bool,
    /// 提交后的 v2 shadow 状态
    pub v2_shadow_state: V2ShadowState,
}

/// 索引报告
///
/// 一次索引提交后的结果摘要。**四个字段均为文件口径**（不是节点数）：
/// `indexed` = 发现的文件总数，`dirty` = 本轮重新解析的脏文件数，
/// `deleted` = 本轮删除的文件数，`unchanged` = `indexed - dirty`。
///
/// 注意：`IndexStateStore::persist_index` 的 store 实现（redb/memory）
/// 只能从 `IndexCommit` 拿到节点数，返回的是节点口径的近似值；
/// 文件口径由 `ProjectIndexer::scan_with_diagnostics` 在报告出口层
/// 用 diff 计划覆盖（M58.3 PR1 refix，F6）。直接消费 store 层
/// `persist_index` 返回值的调用方（如 perf profile）读到的仍是节点口径。
#[derive(Debug, Clone)]
pub struct IndexReport {
    /// 发现的文件总数
    pub indexed: usize,
    /// 未变更文件数（`indexed - dirty`）
    pub unchanged: usize,
    /// 本轮重新解析的脏文件数
    pub dirty: usize,
    /// 本轮删除的文件数
    pub deleted: usize,
}

/// 索引状态存储 trait
///
/// 负责 file states 与一次索引结果提交。
pub trait IndexStateStore {
    /// 加载已持久化的文件状态
    fn load_file_states(&self) -> GraphStoreResult<HashMap<String, FileState>>;

    /// 持久化索引结果（IndexCommit 为唯一提交边界）
    fn persist_index(&mut self, commit: IndexCommit) -> GraphStoreResult<IndexReport>;
}

/// 把 GraphStoreError 映射为 ToolError（统一错误出口）
impl From<GraphStoreError> for crate::tool_contract::ToolError {
    fn from(err: GraphStoreError) -> Self {
        let code = match err.code() {
            "GRAPH_DB_NOT_FOUND" => crate::tool_contract::ToolErrorCode::GraphDbNotFound,
            "INVALID_ARGUMENT" => crate::tool_contract::ToolErrorCode::InvalidArgument,
            "GRAPH_DB_OPEN_FAILED" => crate::tool_contract::ToolErrorCode::InternalError,
            "GRAPH_DB_READ_FAILED" => crate::tool_contract::ToolErrorCode::InternalError,
            "GRAPH_DB_WRITE_FAILED" => crate::tool_contract::ToolErrorCode::InternalError,
            "GRAPH_DB_SERIALIZE_FAILED" => crate::tool_contract::ToolErrorCode::InternalError,
            "GRAPH_DB_DESERIALIZE_FAILED" => crate::tool_contract::ToolErrorCode::InternalError,
            "GRAPH_DB_LOCK_TIMEOUT" => crate::tool_contract::ToolErrorCode::InternalError,
            "GRAPH_DB_PERMISSION_DENIED" => crate::tool_contract::ToolErrorCode::InternalError,
            "GRAPH_DB_CORRUPTED" => crate::tool_contract::ToolErrorCode::InternalError,
            _ => crate::tool_contract::ToolErrorCode::InternalError,
        };
        crate::tool_contract::ToolError::new(code, err.to_string())
    }
}

/// 合并写入节点 meta —— **GraphStore 契约的一部分**，所有实现共用这一个函数。
///
/// M59-B1：本函数原先私有于 `graph_redb.rs`，而 `MemoryGraphStore::upsert_node`
/// 直接 `insert` 覆盖，于是同一组写入在两个实现上产出不同的 meta。规则一旦分头
/// 实现就必然分叉，所以提到 trait 模块，`graph_redb` 与 `memory_graph_store`
/// 都调这一份；将来的 Grafeo 实现同样调它，而不是再抄一遍。
///
/// 规则：
/// 1. 写入方没带 meta ⇒ **保留既有 meta**。扫描器会为「尚未见到定义的引用目标」
///    先建占位节点，之后真正的定义再 upsert 上来；反过来也有先定义后被引用的
///    顺序。无条件覆盖会让后到的、信息更少的那次写入抹掉已有事实。
/// 2. 既有为空 ⇒ 采用写入方的 meta。
/// 3. **占位节点不得被降级**：`PhysicalTable` 是引用侧推断出的保守类型，
///    不能覆盖已经确认的 `DataFlow` / `App`。其余情况以写入方为准。
pub fn merge_upsert_meta(
    existing_meta: Option<serde_json::Value>,
    incoming_meta: Option<serde_json::Value>,
) -> Option<serde_json::Value> {
    let Some(incoming_meta) = incoming_meta else {
        return existing_meta;
    };
    let Some(existing_meta) = existing_meta else {
        return Some(incoming_meta);
    };

    let existing_model_type = existing_meta.get("modelType").and_then(|v| v.as_str());
    let incoming_model_type = incoming_meta.get("modelType").and_then(|v| v.as_str());
    if incoming_model_type == Some("PhysicalTable")
        && matches!(existing_model_type, Some("DataFlow" | "App"))
    {
        return Some(existing_meta);
    }

    Some(incoming_meta)
}

/// 完整事实键：关系相同但来源或属性不同的事实不能相互覆盖。
/// metadata 参与事实身份；关系投影可以另按前四项去重。
pub type EdgeFactKey = (
    String,
    String,
    crate::graph::EdgeType,
    Option<String>,
    Option<serde_json::Value>,
    Option<String>,
);

/// M56：edge 在 EDGES_TABLE 的存储键（存储格式契约）。
///
/// scanner/bench 收集 delta 与 persist 全量/增量写共用同一格式，避免两套键。
/// 放在 ungated 的 graph_store：grafeo/memory 的邻接排序契约以它的降序
/// 为准（见 [`GraphReadStore::get_node_edges`] 文档）。
pub fn edge_storage_key(edge: &Edge) -> String {
    // 关系排序前缀保留既有重启后的邻接顺序；它只负责排序，不负责唯一性。
    // NUL 后的完整 JSON 负责身份，JSON 会转义输入中的 NUL，段边界不可混淆。
    // 直接序列化借用的元组，避免 json! 深拷贝每条边的整份 meta。
    let field = edge.field_path.as_deref().unwrap_or("");
    let mut key = Vec::with_capacity(2 * (edge.from.len() + edge.to.len() + field.len()) + 96);
    key.extend_from_slice(edge.from.as_bytes());
    key.push(b'|');
    key.extend_from_slice(edge.to.as_bytes());
    key.push(b'|');
    serde_json::to_writer(&mut key, &edge.edge_type).expect("边类型可以序列化");
    key.push(b'|');
    key.extend_from_slice(field.as_bytes());
    key.push(0);
    let fact = (
        &edge.from,
        &edge.to,
        &edge.edge_type,
        &edge.field_path,
        &edge.meta,
        &edge.origin_file,
    );
    serde_json::to_writer(&mut key, &fact).expect("边只含字符串和 JSON 值");
    String::from_utf8(key).expect("存储键只包含 UTF-8 字符串和 JSON")
}

/// 构造跨 memory/redb/dense 共用的事实键。
pub fn edge_dedup_key(edge: &Edge) -> EdgeFactKey {
    (
        edge.from.clone(),
        edge.to.clone(),
        edge.edge_type.clone(),
        edge.field_path.clone(),
        edge.meta.clone(),
        edge.origin_file.clone(),
    )
}
