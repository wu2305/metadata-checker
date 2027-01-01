# 4. CLI 与运行时查询

← [3. 存储与候选代次](03-storage-generations.md) · [Wiki 目录](README.md) · [5. 验证与故障矩阵测试](05-verification-testing.md) →

> 分析基线：`main` @ `3a842b012d5eb43c22dae1f276b87913ae010256`。本页描述当前实现。参数定义以 `src/cli.rs` 和 `metadata-checker --help` 为准，分发逻辑在 `src/main.rs:1603` 的 `main()`。

CLI 没有子命令，所有操作都通过位置参数 `FILE` 或扁平的 `--flag` 触发。下文用 `metadata-checker` 表示构建出的二进制，例如 `./target/release/metadata-checker`。

## 4.1 常用工作流

```bash
# 默认 redb：写入 /path/to/project/.metadata-checker.graphdb
metadata-checker --project-dir /path/to/project --build-graph

# 绑定项目的 Grafeo：--project-ref 必填
metadata-checker --project-dir /path/to/project --project-ref my_project \
  --graph-db-path /tmp/my_project.grafeo --build-graph

# 查询 Grafeo 图时同样提供 --project-ref
metadata-checker --graph-db-path /tmp/my_project.grafeo --project-ref my_project --find orders
metadata-checker --graph-db-path /tmp/my_project.grafeo --project-ref my_project \
  --explain "field:data/tables/sales/orders.tbl|order_no"

# 导出图 Schema，不需要项目或图库
metadata-checker --graph-schema --human
```

修改源文件后再次运行同一条 `--build-graph` 即可增量更新。**问：查询会自动重新扫描项目吗？答：不会。** 查询只读取已有图库。

## 4.2 默认图库与构建参数

| 参数 | 默认值与行为 |
|---|---|
| `--project-dir <DIR>` | 要扫描或查询的项目目录 |
| `--graph-db-path <PATH>` | 显式路径优先；否则为 `<project-dir>/.metadata-checker.graphdb`（redb）。路径以 `.grafeo` 结尾时选择 Grafeo |
| `--project-ref <PROJECT>` | 稳定的项目身份。绑定项目的扫描会读取脚本并记录来源账本；构建 Grafeo 图必填 |
| `--build-graph` | 需要 `--project-dir`；构建或更新图库，默认输出一个 JSON `ScanReport` |
| `--graph-lock-timeout-ms <MS>` | 获取图库锁的超时，默认 `10000` |
| `--check-graph` | 输出 redb 图库检查报告；需要 `--project-dir` 或 `--graph-db-path`。不用于 Grafeo |
| `--status` | 输出已加载图库的运行时状态 |
| `--reload-graph` | 从磁盘重新加载图库；Grafeo 不支持 |
| `--check-reload` | 检查图库是否变化，有变化则重新加载；Grafeo 不支持运行时重新加载 |

只给 `--graph-db-path`、不给 `--project-dir` 也可以查询已有图库。如果既没有显式图库路径也没有项目目录，普通图查询会报错。

`ScanReport` 字段为 `indexed`、`unchanged`、`dirty`、`deleted`、`node_count`、`edge_count` 和 `diagnostics`（`src/scanner/mod.rs`）。构建时应检查 `diagnostics`，因为绑定项目的扫描会跳过内容有问题的文件并继续。

## 4.3 单文件解析

```bash
metadata-checker page.spg
metadata-checker page.spg --query input3 --priority
metadata-checker page.spg --detail
metadata-checker page.spg --human
metadata-checker orders.tbl --human
```

| 参数 | 行为 |
|---|---|
| `<FILE>` | 解析单个页面或表文件，默认输出 JSON |
| `--query <ID>` | 查询单页中某个组件的详细信息 |
| `--priority` | 附加计算优先级分析 |
| `--detail` | 输出完整结构，而不是紧凑摘要 |
| `--human` | 对 `.spg` 单文件进入交互式 REPL；对 `.tbl` 输出人类可读摘要 |
| `--interactive` | `--human` 的交互别名 |
| `--non-human` | 机器可读的单个 JSON 输出，默认模式；与 `--human` 互斥 |

报表、看板和门户需要放在项目中通过 `--build-graph` 分析，因为它们的字段和路径要借助项目内其他文件解析。

## 4.4 项目图查询

| 参数 | 行为 |
|---|---|
| `--find <KEYWORD>` | 按名称定位页面、模型或组件，返回规范 target |
| `--explain <TARGET>` | 解释节点是什么、做什么、为什么这样。接受 `comp:`、`action:`、`field:`、`model:`、`page:`、`dataflow:`，裸名称会先被解析 |
| `--relations <TARGET>` | 查询谁读取、谁写入以及它连接到哪里。接受 `page:`、`model:`、`dataflow:`，或用 `'page:A,page:B'` 查跨页关系 |
| `--depth <N>` | 为 `--explain` 附加 N 跳内的上下游邻居；默认不附加 |
| `--intent <INTENT>` | `auto`（默认）、`display`、`value-source`、`writer`、`availability`、`context`、`action` |
| `--budget <BUDGET>` | `compact`、`normal`（默认）、`full`。三个主要查询动词的输出上限分别为 8,000 字节、40,000 字节和不限制 |
| `--resolve-model <PAGE_ID> <MODEL>` | 在页面范围内解析局部模型；也可只传模型并配合 `--resolve-model-page <PAGE_ID>` |
| `--graph-schema` | 输出节点、边、ID 格式、`meta` 键和 GQL 说明；默认 JSON，`--human` 输出 Markdown |

隐藏的兼容参数仍然存在，包括 `--query-model`、`--query-page`、`--query-cross`、`--query-dataflow`、`--query-page-logic`、`--find-page`、`--find-model`、`--find-component`、`--context`、`--explain-condition` 和 `--advise-query`。新的集成应使用 `--find`、`--explain` 和 `--relations`。

## 4.5 运行时查询流程

```mermaid
flowchart TD
    A["CLI --find / --explain / --relations"] --> B["确定图库路径"]
    B --> C["GraphRuntime 加载已有图库"]
    C --> D["合并扫描诊断与来源冲突"]
    D --> E{"目标带规范前缀？"}
    E -- "否，裸名称" --> F["先执行 Find 定位"]
    F --> G{"唯一定位？"}
    G -- "否" --> H["返回候选或 TARGET_NOT_FOUND"]
    G -- "是" --> I["route::route 生成主调用与补充调用"]
    E -- "是" --> I
    E -- "只写前缀" --> J["列出该前缀下的目标"]
    I --> K["CliAdapter → GraphRuntime::query"]
    S["stdio JSONL 请求"] --> K
    K --> L["query / explain / path 模块读取图"]
    L --> M["合并结果，补充字段血缘 next_queries"]
    M --> O["应用预算，去重诊断，附加置信度"]
    O --> P["summary / details / evidence / diagnostics"]
```

- `src/main.rs` 的 `run_surface()` 不会替用户猜测有歧义的目标，而是返回 `candidate_targets`。补充调用失败只记录 `SUPPLEMENT_UNAVAILABLE` 诊断，不影响主结果。
- `GraphRuntime::query()`（`src/runtime.rs:1306`）是 CLI 和 stdio 共用的运行时查询入口。一次性 CLI 使用 `OneShot`，stdio 使用 `LongLived`。
- 带 `--project-dir` 的 CLI 查询如果无法加载图库，会输出 redb 图库检查报告；Grafeo 场景下这类加载失败信息可能不足以定位原因，应核对路径和 `--project-ref`。

## 4.6 影响分析与字段来源

当前没有独立的 `--impact` 参数。影响分析通过关系和只读 GQL 完成：

1. 用 `--find` 找到规范 ID。
2. 用 `--relations model:<模型>` 查看读取者、写入者、数据流输入和输出。
3. 用 `--explain model:...` 或 `--explain field:... --depth 2` 查看字段来源和上下游邻居。模型查询结果可能在 `next_queries` 中给出具体字段的血缘命令。
4. 在 Grafeo 上沿入边反查使用方。例如查找读取某字段的对象，以及由该字段派生的输出列：

```bash
metadata-checker --graph-db-path /tmp/my_project.grafeo --project-ref my_project \
  --gql "MATCH (a:Node)-[r:Reads|DerivesFrom]->(b:Node) WHERE b.id = 'field:data/tables/sales/orders.tbl|order_no' RETURN a.id, a.node_type, r.field_path"
```

判断某个字段是否受变更影响时，还要检查该列经过 `FieldAlias` 对应的页面局部字段，并结合诊断判断是否存在未解析引用。查询结果为空不能单独证明没有影响，原因可能包括旧图、未绑定扫描不含脚本，或引用未解析。

## 4.7 只读 GQL

| 参数 | 行为 |
|---|---|
| `--gql <QUERY>` | 对 Grafeo 当前代执行只读 GQL；redb 返回 `GQL_BACKEND_UNSUPPORTED` |
| `--gql-max-rows <N>` | 最大返回行数，默认 `200`；还有更多匹配行时 `truncated=true` |

节点写作 `(:Node {id, node_type, path, name, meta, origin_file})`，边类型名就是 `EdgeType` 的变体名，例如 `[:Reads]`，边属性为 `field_path`、`meta`、`origin_file`。内部索引状态使用 `:IndexState` 标签。`meta` 保存为 JSON 文本。

语句必须以 `MATCH`、`OPTIONAL`、`UNWIND`、`FOR` 或 `RETURN` 开头，长度不超过 16 KiB。包含独立单词 `LOAD` 的查询会被 `GQL_READ_ONLY` 拒绝，引擎另外使用只读会话。多种边类型写作 `[:A|B]`。

成功时输出 JSON，包含 `columns`、`rows`、`row_count`、`total_rows`、`truncated`，必要时带 `warnings`；`--human` 输出 TSV。同时提供 `--project-dir` 时，如果源文件在建图后发生变化，结果会附带过期警告。查询错误以 `{ok:false,error:{code,message}}` 输出，错误码包括 `GQL_READ_ONLY`、`GQL_QUERY_INVALID`、`GQL_QUERY_TIMEOUT`、`GQL_QUERY_FAILED` 和 `GQL_BACKEND_UNSUPPORTED`。

## 4.8 stdio 服务

```bash
metadata-checker --project-dir /path/to/project --serve-stdio
```

`--serve-stdio` 需要 `--graph-db-path` 或 `--project-dir`。每行 stdin 是一个 JSON 请求，必填 `request_id` 和 `command`，可选 `target`、`budget`、`intent`、`human`、`check_reload`、`depth`、`page_scope`；每行 stdout 是一个 JSON 响应，包含 `request_id`、`ok`、`result`、`error`、`diagnostics` 和可选的 `timing`（`src/stdio_server.rs`）。命令名由 `ToolRegistry` 校验。参考协议见 [docs/reference/stdio-server.md](../reference/stdio-server.md)。

## 4.9 远端会话

| 参数 | 行为 |
|---|---|
| `--session-dir <DIR>` | 会话根目录，默认 `~/.metadata-checker/sessions` |
| `--session-list`、`--session-show <ID>`、`--session-status <ID>` | 列出会话、查看 manifest、查看会话状态 |
| `--session-delete <ID>` | 删除会话目录 |
| `--session-refresh <ID>` | 从远端拉取并刷新会话；别名 `--remote-index` |
| `--session-diff-refresh <ID>` | 对已有会话执行一轮差量刷新，需要 `--remote-username` 和 `--remote-password`；仅支持 redb |
| `--runtime-session-id <ID>` | 为 `--serve-stdio` 绑定会话差量刷新上下文；图库路径必须与会话 manifest 一致 |

拉取远端时使用 `--remote-server`（别名 `--base-url`）、`--remote-project`（别名 `--project`）、`--remote-username`、`--remote-password`，可选 `--session-sync-mode full|partial`，以及过滤参数 `--remote-source`、`--remote-module`、`--remote-file`。

 ```bash
metadata-checker --remote-index demo --base-url https://bi.example.com --project analyzer \
  --remote-username <user> --remote-password <password> --session-sync-mode full \
  --graph-db-path /tmp/remote-analyzer.graphdb
```

会话 manifest 不保存 token、cookie 或密码。

## 4.10 观测

`--trace off|json|otlp` 默认 `off`。`json` 把 tracing 输出写到 stderr；`otlp` 发送到远端，可用 `--otlp-endpoint <URL>` 和 `--otlp-metrics-endpoint <URL>` 指定端点。观测功能需要构建时启用 `telemetry` 或 `telemetry-otlp` feature。

## 已批准计划

无。

## 已知缺陷

`--check-graph` 只检查 redb；Grafeo 不支持 `--reload-graph` 和远端差量刷新，见 [#60](https://cnb.cool/wu2305/metadata-checker/-/issues/60)。运行时加载 Grafeo 时不暴露来源账本冲突，见 [#85](https://cnb.cool/wu2305/metadata-checker/-/issues/85)。

## 历史状态

无。
