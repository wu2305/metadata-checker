//! 图存储抽象模块
//!
//! M39：把图查询、图写入、索引状态提交拆开，让 query 不再绑定 redb。
//! 读写分离：GraphReadStore / GraphWriteStore / IndexStateStore。

use crate::graph::{Edge, FileState, Node};
use crate::ownership::FileContributionLedger;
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
    /// 图库的库级前提不成立，只能从源重建或换入口（P1-4）。
    ///
    /// 荷载**不是**一个新造的码，而是原本就写在文本里的稳定码
    /// （`GRAPH_OWNERSHIP_SCHEMA_STALE` / `GRAPH_PROJECT_BINDING_REQUIRED` /
    /// `GRAPH_PROJECT_BINDING_MISMATCH` / `GRAPH_SCHEMA_STALE`）。这些码在 redb
    /// 与 grafeo 两侧都以 `anyhow::bail!("GRAPH_...: 说明")` 的文本形态存在，是
    /// 两后端共用的唯一可 grep 证据；把它们**原样**放进 `code` 字段，`code()`
    /// 与 `ToolErrorCode` 出口才不会再退化成 `INVALID_ARGUMENT`。
    ///
    /// 为什么不复用 `InvalidArgument`：这四类失败跟「调用方传了个坏参数」在语义上
    /// 完全不同——参数重传也是错的，要么重建库、要么换绑定入口。压成
    /// `INVALID_ARGUMENT` 会让 LLM 调用方在错误的维度上重试，且丢失可执行提示。
    ///
    /// 为什么也不新建一个 `GraphDbSchemaStale` 变体：这四类码分属两条互斥的处置
    /// 路径（重建 vs 换入口），合成一个变体又得靠文本再分流一次。
    StableCode { code: String, message: String },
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
            // 稳定码原样返回：`code` 是 `&'static str`，而这里装的是运行期拼出
            // 来的文本，所以借用期要跟着 `&self` 走——这正是把字段做成 `String`
            // 的原因（改成枚举常量会让新增一种库级前提也得改这个函数）。
            GraphStoreError::StableCode { code, .. } => {
                stable_code_static(code).unwrap_or("GRAPH_DB_WRITE_FAILED")
            }
        }
    }
}

/// 把运行期的稳定错误码映射回 `&'static str`。
///
/// `code()` 的返回类型是 `&'static str`（它被 `From<GraphStoreError> for ToolError`
/// 按字面量匹配），而稳定码来自错误文本。四个码都是常量字面量的复写，这里做
/// 一次显式对照：**未登记的码不得从这里溜出去**，否则 `code()` 会返回一个与
/// `ToolErrorCode` 映射表对不上的值，反而比直接报 `GRAPH_DB_WRITE_FAILED` 更糟。
///
/// 只登记「库级前提」这一类码：它们由 `persist_error_to_store_error`（redb）与
/// `graph_grafeo::ownership_stale`（grafeo）两侧产出，是提交链路上唯一的稳定码
/// 集合。其余码要么是 `GraphStoreError` 自己的变体（`code()` 直接按变体取），
/// 要么没有跨后端契约。
fn stable_code_static(code: &str) -> Option<&'static str> {
    match code {
        "GRAPH_SCHEMA_STALE" => Some("GRAPH_SCHEMA_STALE"),
        "GRAPH_OWNERSHIP_SCHEMA_STALE" => Some("GRAPH_OWNERSHIP_SCHEMA_STALE"),
        "GRAPH_PROJECT_BINDING_REQUIRED" => Some("GRAPH_PROJECT_BINDING_REQUIRED"),
        "GRAPH_PROJECT_BINDING_MISMATCH" => Some("GRAPH_PROJECT_BINDING_MISMATCH"),
        _ => None,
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
            // 文本形态与 `anyhow::bail!("GRAPH_...: 说明")` 保持一致：下游按前缀
            // 分流的口径（`reason_code_is` / 诊断层）因此对这个变体同样成立。
            GraphStoreError::StableCode { code, message } => write!(f, "{}: {}", code, message),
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
}

impl GqlRows {
    /// 结构化 JSON 形态：`{columns, rows, row_count, total_rows, truncated}`。
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "columns": self.columns,
            "rows": self.rows,
            "row_count": self.rows.len(),
            "total_rows": self.total_rows,
            "truncated": self.truncated,
        })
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
/// 由 `GraphDB::persist_commit`（redb）与 `GrafeoGraphStore::persist_index`
/// 返回；`IndexStateStore::persist_index` 的 `IndexReport` 保持高层摘要不变。
///
/// 前三个计数是**两个后端同口径**的提交成本（受影响的 keys 数），照旧。
/// 后三个字段是**后端专属**的：`bytes_written` 与 `v2_shadow_state` 描述的是
/// redb 的写字节数与 v2 影子层状态，grafeo 直写既没有字节计数也没有影子层。
/// 早先它们是无条件的 `u64` / `V2ShadowState`，grafeo 接线时只能二选一：填 0
/// 与 `Current`（等于宣称「写了 0 字节、影子层最新」），或让它继续 fail-closed。
/// 两个都是误导，所以这里显式收进 [`BackendPersistFacts`]——取值是 **`None`**
/// 而不是零值，语义是「本后端不提供该口径」，读报告的人不会把一个
/// 「没有这个概念」读成「这项是 0」。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PersistReport {
    /// 受影响的节点 keys 数（removed + dirty）
    pub dirty_nodes: usize,
    /// 受影响的 edge keys 数（delta 路径为 removed+dirty；全量路径为全图边数）
    pub dirty_edges: usize,
    /// 受影响的 file-state keys 数（delta 路径为 changed+removed；全量路径为全量 states）
    pub changed_file_states: usize,
    /// persist 提交耗时（毫秒）
    pub commit_ms: u128,
    /// 是否走了全量 durable rewrite（delta=None 的显式 full rebuild 路径）。
    /// 空提交（无 dirty 且无 checkpoint）标记 false，因为没有实际写入。
    pub full_rewrite: bool,
    /// 后端专属的提交事实；`None` 表示当前后端不提供这一口径。
    pub backend_facts: Option<BackendPersistFacts>,
}

/// 后端专属的 persist 事实（M59 S2 P2-3）。
///
/// 为什么单独一个类型而不是把两个 `Option` 平铺进 [`PersistReport`]：
/// 它们同生同灭（都来自同一次 redb 提交），平铺会让「一个有值另一个没有」
/// 这种不存在的组合在类型上合法，读的人还得自己维护这条不变式。
///
/// 为什么用 `Option<Self>` 而不是让每个字段都能缺：grafeo 从来不给这两个
/// 数，用整个结构缺席表达得比「两个字段都恰好为 None」更明确——后者仍可能
/// 是「redb 这次没测出来」。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BackendPersistFacts {
    /// 本轮实际写入 redb 的字节数（insert 的 key+value 合计；remove 不计）
    pub bytes_written: u64,
    /// 提交后的 redb v2 shadow 状态
    pub v2_shadow_state: V2ShadowState,
}

impl PersistReport {
    /// redb 提交成本：附带 redb 专属的字节数与 v2 shadow 状态。
    pub fn with_redb_facts(
        dirty_nodes: usize,
        dirty_edges: usize,
        changed_file_states: usize,
        commit_ms: u128,
        full_rewrite: bool,
        bytes_written: u64,
        v2_shadow_state: V2ShadowState,
    ) -> Self {
        Self {
            dirty_nodes,
            dirty_edges,
            changed_file_states,
            commit_ms,
            full_rewrite,
            backend_facts: Some(BackendPersistFacts {
                bytes_written,
                v2_shadow_state,
            }),
        }
    }

    /// 无字节口径后端的提交成本（grafeo 直写）。
    ///
    /// 不给 `bytes_written` / `v2_shadow_state` 填占位值：grafeo 没有写字节
    /// 计数（写入的是引擎内部结构，不是 key/value 对），也没有 v2 影子层
    /// （`wants_index_delta` 恒 false，扫描端不会收集 delta）。
    pub fn without_backend_facts(
        dirty_nodes: usize,
        dirty_edges: usize,
        changed_file_states: usize,
        commit_ms: u128,
        full_rewrite: bool,
    ) -> Self {
        Self {
            dirty_nodes,
            dirty_edges,
            changed_file_states,
            commit_ms,
            full_rewrite,
            backend_facts: None,
        }
    }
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

/// 带成本报告的提交契约（M59 S2 P2-3）。
///
/// 为什么从 `IndexStateStore` 之外另起一条：`IndexStateStore::persist_index`
/// 是**扫描编排**的提交出口，返回的是文件口径的 `IndexReport`；
/// diff-refresh 要的是**提交成本**（受影响的 keys 数、耗时、是否全量重写），
/// 用于阈值判断与报告。两者共用同一个提交边界（`IndexCommit`），但消费方
/// 不同——把成本报告塞进 `IndexReport` 会让所有扫描调用点白算一遍成本，
/// 而让 diff-refresh 继续调 `GraphDB::persist_commit` 正是本包要解除的
/// 后端硬绑定。
///
/// 契约只有「提交一个 `IndexCommit`」这一件事，因此 redb 与 grafeo 各自
/// 以 thin wrapper 实现它即可；编排层（`diff_refresh::orchestrator::PersistFn`）
/// 只认这条 trait，不再命名 `GraphDB`。
pub trait PersistCommitStore {
    /// 提交索引结果并返回本次提交的成本报告。
    ///
    /// **入参是 owned `IndexCommit`（P1-4）**：早先收 `&IndexCommit`，于是 grafeo
    /// 的实现只能 `IndexStateStore::persist_index(self, commit.clone())` 整份深拷贝
    /// ——每轮提交都把 file_states（整份 `HashMap`）、dirty/deleted 节点 id 列表、
    /// scanner 诊断载荷（`Vec<u8>` 的 bytes）复制一遍，只为借一个已经可以交出去的
    /// 值。改按所有权传递后，那条 clone 直接消失。
    ///
    /// 为什么不是「给 redb 也加个借用版」：两个后端共用同一条契约，签名一旦分叉，
    /// 编排层的 `PersistFn` 就得知道「这一轮提交给谁」——那正是本包要拆掉的后端
    /// 耦合。统一 owned 的代价只有一处：deferred 路径的 pending commit 不能把
    /// `self.pending_commit` 里的那份直接交出去（失败后还要留着重试），必须先
    /// 取出来、失败时再放回去。这件事由编排器在调用点处理（见
    /// `diff_refresh::orchestrator::persist_pending`），比让每个后端各自复制一份
    /// 便宜得多。
    fn persist_commit(&mut self, commit: IndexCommit) -> GraphStoreResult<PersistReport>;
}

/// diff-refresh 候选图的后端无关形态（M59 S2 P2-3）。
///
/// 之前 `PreparedIndexUpdate.graph` 直接是 redb 的 `GraphDB`，`.grafeo` 上的
/// 候选 `prepare` 只能 fail-closed。改成枚举而不是 `Box<dyn ...>`：候选图要在
/// `prepare` → `prepare_replacement`（只读借用）→ `persist`（可变借用）→
/// `install_replacement`（所有权移交）之间走一圈，trait object 在这段上必然
/// 撞上「借出去了又想要回来」的所有权问题；枚举把「到底是哪个后端」留在
/// 类型里，三段借用各自 match 一次就有确定形态，不需要任何 `Box` 的重新
/// 装填动作。
///
/// 变体名与 [`crate::runtime::RuntimeGraphBackend`] 对齐（同一个后端在候选侧
/// 与运行时侧用同一个名字），但**不复用那个类型**：runtime 侧持有的是读侧
/// 句柄（redb 用 `open_readonly*` 打开、grafeo 独占文件锁），候选图是
/// 可写/新建的独立句柄，两者生命周期与打开方式都不同，硬并成一个类型会让
/// 「我要怎么打开」这件事从类型里消失。
///
/// redb 变体随 `cli-local` 门控：`GraphDB` 只在 `cli-local` 下存在（browser 侧
/// 用 `memory_graph_store` 等替代后端）。diff-refresh 候选通路本身也在
/// `cli-local` 里，所以这不引入任何退化——只是别让 browser-wasm 构建去命名一个
/// 不存在的类型。
///
/// 整条枚举也因此随「至少有一个后端」门控：两个变体都被 cfg 掉时它会变成空
/// 枚举，下面所有 `match` 都变成不可满足的匹配（browser-wasm 构建直接编译
/// 不过）。diff-refresh 只在 native 侧存在，browser 侧不引用这个类型。
#[cfg(any(feature = "cli-local", feature = "grafeo-store"))]
pub enum IndexedGraph {
    /// redb 候选图（默认，`cli-local`）。
    #[cfg(feature = "cli-local")]
    Redb(crate::graph::GraphDB),
    /// Grafeo 候选图（`grafeo-store` feature）。
    #[cfg(feature = "grafeo-store")]
    Grafeo(crate::graph_grafeo::GrafeoGraphStore),
}

#[cfg(any(feature = "cli-local", feature = "grafeo-store"))]
impl IndexedGraph {
    /// 只读借用：`prepare_replacement` 只读候选图，不需要可写句柄。
    pub fn as_read_store(&self) -> &dyn GraphReadStore {
        match self {
            #[cfg(feature = "cli-local")]
            Self::Redb(graph) => graph,
            #[cfg(feature = "grafeo-store")]
            Self::Grafeo(store) => store,
        }
    }

    /// 提交候选图（写候选文件）。
    ///
    /// 这是 **synchronous 路径**的语义：先把候选图落成 durable，之后才允许
    /// `install_replacement` 把它换成运行时活图。deferred 路径不经过这里，
    /// 它直接提交运行时持有的活图（见 `diff_refresh` 编排器）。
    ///
    /// 无事务边界（诚实记录，不在本包修）：grafeo 提交是逐条直写，中途失败会留下
    /// 部分落库的侧状态；而 grafeo 的候选 `prepare` 本身就是直写，所以 synchronous
    /// 路径在 `persist` 失败时，候选文件里可能已有一份未带 checkpoint 的图。
    ///
    /// **不要把「下一轮重投」读成「下一轮一定修好」**（与
    /// `scanner::indexer::apply_ownership_changes` 的无事务边界一节同口径）：
    /// `persist_index` 里 checkpoint 的写入排在 `sync_ownership_records` **之前**，
    /// 若在 checkpoint 之后、账本同步之前失败，而源文件自那次提交以来没有再变脏，
    /// 下一轮 `diff_file_states` 会对全部文件走 no-op 出口——既不进重建分支、也
    /// 不重算账本，于是**不会**自动收敛。只有源文件再次变脏、或走强制重建，图
    /// 与账本才会一致。彻底的崩溃恢复与按 `origin_file` 的孤儿清理是 P2-4。
    pub fn persist_commit(&mut self, commit: IndexCommit) -> GraphStoreResult<PersistReport> {
        match self {
            #[cfg(feature = "cli-local")]
            Self::Redb(graph) => PersistCommitStore::persist_commit(graph, commit),
            #[cfg(feature = "grafeo-store")]
            Self::Grafeo(store) => PersistCommitStore::persist_commit(store, commit),
        }
    }

    /// 可变借用成提交契约（`diff_refresh` 的 `PersistFn` 用它落库）。
    pub fn commit_store_mut(&mut self) -> &mut dyn PersistCommitStore {
        match self {
            #[cfg(feature = "cli-local")]
            Self::Redb(graph) => graph,
            #[cfg(feature = "grafeo-store")]
            Self::Grafeo(store) => store,
        }
    }

    /// 关闭候选图句柄，落 checkpoint 并释放文件锁。
    ///
    /// 为什么需要显式一步：grafeo 独占用文件锁，句柄不关就被进程继续持有，
    /// 之后 runtime 想在同一路径上开新句柄（`install_replacement` 之后的读侧
    /// 也可能是同进程内另一条打开路径）会撞锁；同时 grafeo 的 WAL 需要
    /// `close()` 才落盘，直接 drop 会留下未 checkpoint 的写。
    ///
    /// redb 侧无对应动作：它没有常驻文件锁，写入在事务提交时就落了。
    /// 用 `Result` 是为了让 grafeo 的关闭失败**不被静默吞掉**——关闭失败意味着
    /// checkpoint 没落，调用方必须知道。
    pub fn close(self) -> GraphStoreResult<()> {
        match self {
            #[cfg(feature = "cli-local")]
            Self::Redb(_) => Ok(()),
            #[cfg(feature = "grafeo-store")]
            Self::Grafeo(store) => store.close(),
        }
    }
}

#[cfg(any(feature = "cli-local", feature = "grafeo-store"))]
impl GraphReadStore for IndexedGraph {
    fn get_node(&self, node_id: &str) -> GraphStoreResult<Option<Node>> {
        self.as_read_store().get_node(node_id)
    }

    fn get_node_edges(&self, node_id: &str) -> GraphStoreResult<Option<GraphNeighbors>> {
        self.as_read_store().get_node_edges(node_id)
    }

    fn node_count(&self) -> GraphStoreResult<usize> {
        self.as_read_store().node_count()
    }

    fn edge_count(&self) -> GraphStoreResult<usize> {
        self.as_read_store().edge_count()
    }

    fn iter_nodes(&self) -> GraphStoreResult<Box<dyn Iterator<Item = Node> + '_>> {
        self.as_read_store().iter_nodes()
    }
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
            // P1-4：四类库级前提码不得退化成 `InternalError`/`INVALID_ARGUMENT`。
            // 它们都是**可执行**的失败（重建库 / 换入口），必须带自己的码出去。
            "GRAPH_SCHEMA_STALE"
            | "GRAPH_OWNERSHIP_SCHEMA_STALE"
            | "GRAPH_PROJECT_BINDING_REQUIRED"
            | "GRAPH_PROJECT_BINDING_MISMATCH" => {
                crate::tool_contract::ToolErrorCode::GraphSchemaStale
            }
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
    let relation_order = format!(
        "{}|{}|{}|{}",
        edge.from,
        edge.to,
        serde_json::json!(edge.edge_type),
        edge.field_path.as_deref().unwrap_or("")
    );
    let fact = serde_json::json!([
        edge.from,
        edge.to,
        edge.edge_type,
        edge.field_path,
        edge.meta,
        edge.origin_file
    ]);
    format!("{relation_order}\0{fact}")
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
