# Stdio Server 协议

M24 引入的 JSONL stdin/stdout 长驻查询服务。

## 启动

```bash
metadata-checker --serve-stdio --graph-db-path /path/to/graph.db
# 或
metadata-checker --serve-stdio --project-dir /path/to/project
```

启动时 stderr 输出日志，stdout 保持静默（只输出 JSONL 响应）。

## 请求格式

每行一个 JSON 对象，stdin 逐行读取：

### explain_condition

```json
{
  "request_id": "req-1",
  "command": "explain_condition",
  "target": "comp:app/销售.app/销售/合同协议.spg|input3",
  "budget": "compact",
  "human": false,
  "check_reload": false
}
```

### status

```json
{
  "request_id": "req-status",
  "command": "status"
}
```

### reload_graph

```json
{
  "request_id": "req-reload",
  "command": "reload_graph"
}
```

### diff_refresh（绑定 session）

`diff_refresh` 只在进程启动时通过 `--runtime-session-id` 绑定了 session 的 stdio 服务中可用；未绑定时返回 `DIFF_REFRESH_CONTEXT_REQUIRED`。每次请求执行一轮差量刷新：

```json
{
  "request_id": "req-refresh",
  "command": "diff_refresh"
}
```

成功的 `result` 是完整的 `DiffRefreshReport`。下面这张表按**实际序列化结果**逐字段列全——早先文档只写了 `change_count` / `checkpoint` / `persist_report` / `warm_failures` / `timing`，漏掉了 `persisted`、`pending_dirty_total`、`parse_failures`、`ownership_conflicts`、`invalidated_pages`、`last_poll_at`、`page_dep_index_coverage`，读文档的人会误以为这些字段不存在。

| 字段 | 类型 | 说明 |
|---|---|---|
| `schema_version` | string | 稳定契约版本，当前 `"1.1"` |
| `kind` | string | 固定 `"DiffRefresh"` |
| `scope` | object | 本轮执行范围；默认回退为 `project/fallback` |
| `change_count` | number | 本轮消费的变更事件数（= `ChangeSet.change_count`） |
| `invalidated_pages` | string[] | 本轮失效页面（旧、新 `PageDependencyIndex` 并集，已排序） |
| `persist_report` | object / null | 实际持久化统计；空 poll 不重写 graph 时为 `null` |
| `persisted` | bool | 本轮是否完成 durable graph 提交。**`persist_report` 非 `null` 与它为 `true` 并不等价**：`persisted` 描述“这一轮到底有没有落库”，`persist_report` 只是落库时的成本明细 |
| `pending_dirty_total` | number | 本轮仍未落库的脏节点总数（deferred 模式累积，用于 pending 追踪）。落库轮与无 pending 时为 `0` |
| `warm_failures` | string[] | best-effort re-warm 失败的页面（按 `BatchWarmReport.pages[*].success` 判定，不只看外层 `Result`） |
| `parse_failures` | string[] | 本轮解析失败、事件已消费但未进候选图的源文件逻辑路径。非空 ⇒ 本轮为部分失败：checkpoint 停在旧水位（可重试），旧贡献保留 |
| `ownership_conflicts` | string[] | 本轮账本中仍然存在的来源冲突节点 id |
| `checkpoint` | object / null | 本轮提交后的 checkpoint；空 ChangeSet 时为当前（未推进的）checkpoint |
| `last_poll_at` | number | 本轮 poll/bootstrap 完成时间（Unix 毫秒） |
| `page_dep_index_coverage` | object | 页面依赖索引覆盖度；`partial` 表示覆盖无法证明、`invalidated_pages` 已保守扩大到全部 warm 页面 |
| `timing` | object | 分阶段耗时（`poll_or_bootstrap_ms` / `mirror_ms` / `prepare_ms` / `read_model_ms` / `commit_ms` / `swap_ms` / `rewarm_ms`） |

认证失败不自动重登，调用方应结束当前进程并重新绑定。

`schema_version` 在 **1.1** 有一次破坏性变更：`persist_report` 的后端专属字段
`bytes_written` 与 `v2_shadow_state` 收进了 `persist_report.backend_facts`。

| 后端 | `persist_report.backend_facts` |
|---|---|
| redb（默认，`.graphdb`） | 对象，含 `bytes_written`（u64）与 `v2_shadow_state`（`current` / `stale`） |
| grafeo（`.grafeo`） | `null`——该后端没有写字节计数，也没有 v2 影子层；用 `null` 表达「本后端不提供该口径」，**不是** 0 |

按 1.0 读顶层 `persist_report.bytes_written` / `.v2_shadow_state` 的调用方必须改读
`persist_report.backend_facts.*`，并且必须处理 `null`。

字段说明：

| 字段 | 类型 | 必需 | 说明 |
|---|---|---|---|
| `request_id` | string | 是 | 请求标识，响应原样返回 |
| `command` | string | 是 | 命令名：`explain_condition` / `explain` / `query_model` / `query_page` / `query_cross` / `query_dataflow` / `query_page_logic` / `context` / `find_page` / `find_model` / `find_component` / `advise_query` / `status` / `reload_graph` / `check_reload` / `diff_refresh`（需绑定 session） |
| `target` | string | explain_condition 必需 | 查询目标 |
| `budget` | string | 否 | `compact` / `normal` / `full`，默认 `normal` |
| `human` | bool | 否 | 是否生成 human_summary，默认 `false`；目前仅 `explain_condition` 支持 |
| `check_reload` | bool | 否 | 查询前检查 graphdb 是否变更并自动 reload，默认 `false` |

## 响应格式

每行一个 JSON 对象，stdout 逐行输出：

成功响应：

```json
{
  "request_id": "req-1",
  "ok": true,
  "result": { ... },
  "diagnostics": [],
  "timing": {
    "graph_load_ms": 0,
    "query_compute_ms": 5,
    "serialize_ms": 1,
    "total_ms": 6,
    "output_size_bytes": 76000
  }
}
```

错误响应：

```json
{
  "request_id": "",
  "ok": false,
  "error": {"code": "INVALID_JSON", "message": "JSON parse error: ..."},
  "diagnostics": [],
  "timing": {
    "graph_load_ms": 0,
    "query_compute_ms": 0,
    "serialize_ms": 0,
    "total_ms": 0,
    "output_size_bytes": 180
  }
}
```

字段说明：

| 字段 | 类型 | 说明 |
|---|---|---|
| `request_id` | string | 原始请求标识 |
| `ok` | bool | 是否成功 |
| `result` | object / null | 查询结果 |
| `error` | object / null | 结构化错误，包含 `code` 和 `message` |
| `diagnostics` | string[] | 诊断信息 |
| `timing` | object | 阶段耗时与 `output_size_bytes`，其中 `output_size_bytes` 是最终 stdout JSON 行字节数 |

## stdout / stderr 边界

- **stdout**：只包含 JSONL 响应行，每行一个完整 JSON。
- **stderr**：启动日志、运行日志、graphdb 扫描日志。
- 消费方读取 stdout 的 JSONL，忽略 stderr。

## 错误处理

- 空行：跳过，不产生响应。
- 非法 JSON：返回 `ok=false`，`error` 包含解析错误。
- 未知 command：返回 `ok=false`，`error` 包含 "Unknown command"。
- 查询异常：返回 `ok=false`，`error` 包含异常信息。
- 缺少 target：对 `explain_condition` 返回 `ok=false`，`error` 包含 "Missing target"。

## 热查询特性

同一个 stdio server 进程内连续执行多个查询时：

- 第一次查询包含 graph 加载。
- 第二次及以后查询 `timing.graph_load_ms == 0`。
- 通过 `request_id` 关联请求和响应。
