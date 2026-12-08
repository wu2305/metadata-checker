---
name: metadata-checker
description: |
  Use the metadata-checker CLI tool to parse and analyze SuperPage (.spg) and Table (.tbl) metadata files from a low-code platform.
  This skill guides you on when and how to invoke the tool to extract component trees, expressions, dependencies,
  value source traces, and calculation priority analysis from page metadata JSON files.

  Use this skill when:
  1. You need to parse or analyze a .spg file (low-code platform SuperPage metadata).
  2. You need to trace the source of a component's value (e.g., which model/param/component it comes from).
  3. You need to build a dependency graph of components and detect cycles.
  4. You need to analyze calculation priority rules (defaultValue vs exp vs calcCondition).
  5. You need to extract structured metadata from a low-code platform page for downstream processing.
---

# metadata-checker Skill

## 使用边界

`metadata-checker` 是 Rust CLI 工具，用于解析低代码平台 `.spg` SuperPage 元数据和 `.tbl` Table/DataFlow 元数据。AI 使用本 skill 的目标是低噪声、可核验地选择查询路径并消费机器输出，不是背诵 CLI 参数列表。

优先级：
1. 有 Function Calling 工具时，优先调用工具层；工具层通过 stdio server 复用已加载 graph。
2. 没有工具层时，使用 CLI 命令；CLI 示例中的单引号只服务于 shell 转义。
3. 只做单文件分析时，直接解析 `.spg` 或 `.tbl`；需要跨文件关系时必须使用项目级 graphdb。

调用层边界：
| 场景 | target 写法 | 示例 |
|---|---|---|
| Shell / CLI | 含 `|`、中文、`$`、空格、括号时用单引号 | `--explain 'comp:首页.spg|button1'` |
| stdio JSON | 不带 shell 单引号 | `"target":"comp:首页.spg|button1"` |
| Function Calling | 不带 shell 单引号，由 wrapper 传 JSON payload | `{ "target": "comp:首页.spg|button1" }` |

`--human` 和 `--interactive` 只用于人工探索，不用于自动化/机器消费。

## 快速分流

只有三个查询动词。**动词只决定问什么，target 前缀决定去哪**——不需要在提问阶段判断
节点是组件还是动作、条件问题还是语义问题。

| 动词 | 回答哪一类问题 | 接受的 target |
|---|---|---|
| `--find <KEYWORD>` | 我说的这个名字在项目里的哪儿？ | 任意关键词，不分类型 |
| `--explain <TARGET>` | 它是什么、做什么、为什么这样表现 | `comp:` `action:` `field:` `model:` `page:` `dataflow:`，或裸名 |
| `--relations <TARGET>` | 谁读它、谁写它、它连到哪 | `page:` `model:` `dataflow:`，或 `page:A,page:B` |

分流只需两问：

1. **知道确切目标吗？** 不知道就先 `--find`，它会给回可直接使用的规范 target。
2. **问的是这一个节点，还是它和别人的关系？** 前者 `--explain`，后者 `--relations`。

| 用户问题 | 命令 | 首读字段 | 禁止混淆 |
|---|---|---|---|
| 这个组件什么时候显示/为什么不显示？ | `--explain 'comp:PAGE\|ID'` | `summary.primary_reason`、`details.condition_facts.answer_facts.display_facts` | `value` / `exp` 不是显示条件 |
| 这个组件显示什么值/值来自哪张表？ | `--explain 'comp:PAGE\|ID'` | `details.condition_facts.answer_facts.value_source_facts` | 裸字段 `${FIELD}` 不是表名 |
| 这个字段被谁写入/生成？ | `--explain 'field:MODEL.FIELD'` | `details.condition_facts.answer_facts.writer_facts`、`details.lineage` | `related_context` 不是必要条件 |
| 为什么数据源可能为空？ | `--explain 'model:ID'` | `details.condition_facts.answer_facts.availability_facts` | DataFlow filter 不是组件显示门禁 |
| 这个按钮/动作做什么/为什么点不动/在什么条件下执行？ | `--explain 'comp:PAGE\|ID'` 或 `--explain 'action:PAGE\|button\|action'`，**两种写法返回同一组事实块** | `summary.what_is_it`、`details.triggers`、`details.writes_models`、`details.condition_facts.answer_facts.action_facts` | `action_facts.related_actions` 是别的组件的动作，只是门禁引用了本目标 |
| 这个页面做什么/有哪些逻辑？ | `--relations 'page:PAGE'` | `summary.key_findings`、`details.action_flows`、`details.entrypoints` | compact 数组可能截断 |
| 谁读写这个模型/表？ | `--relations 'model:MODEL'` | `summary`、`details.read_by`、`details.write_by`、`details.consumed_by_dataflows` | `read_by_count=0` 不等于未使用 |
| 这张 DataFlow 表怎么来的？ | `--relations 'model:MODEL'` | `details.dataflow_subgraph.inputs[]`、`.outputs[]` | 取不到该块说明它不是 DataFlow |
| 周围还有什么关系？ | `--explain 'TARGET' --depth 2` | `details.neighbor_context` | 补充块，不是主答案 |

`--intent` 只收窄 `condition_facts` 的输出，不改变主结论；不确定就不要写。
`--budget` 只控制输出大小，不影响结论正确性。

## Single Thinking Flow

所有机器输出都按同一条阅读流消费：
1. 判断 intent / question kind：从 `summary.intent`、用户问题和命令类型确认 display、value-source、writer、availability、action、page-logic、model-relationships 等意图。
2. 先读 `summary`：优先看 `summary.what_is_it`、`summary.primary_reason`、`summary.key_findings`、`summary.evidence_summary` 和计数字段。
3. 读 answer contract：`--explain` 在 `details.condition_facts.answer_contract`（旧命令 `--explain-condition` 在 `details.answer_contract`，`--advise-query` 直接给 `details.primary_fact_path` / `details.forbidden_fact_paths[]`）：确认 `primary_fact_path`、`forbidden_fact_paths[]`、`must_read_summary_first`。
4. 只深入主证据块：按 `primary_fact_path` 读取 `details.condition_facts.answer_facts.<fact_block>`，不要把 forbidden fact block 混成同一结论。
5. 查容量和后续动作：若 `details.condition_facts.truncation_guard.safe_to_answer_full_relationships=false` 或有 `OUTPUT_TRUNCATED`，按 `required_budget_for_complete_answer` 从 `--budget compact` 升级到 `normal` 或 `--budget full`；若 `details.condition_facts.required_followups[]` 中 `must_run_for_complete_answer=true`，先执行 followup。
6. 需要核验时再读 `evidence`：优先使用 `confidence=high` 且有真实 `source_file` / `json_path` 的证据。
7. 有 `diagnostics` 时降级回答：按 Diagnostics & Fallback Matrix 说明限制、下一步和不确定性。
8. 最终回答声明使用的 fact block 或证据类型，例如“根据 display_facts...”。

默认不要读取 raw JSON 大对象，不要默认使用 full budget。

## 目标定位协议

目标不确定时先定位，禁止猜测 `model1`、`model5`、`model74` 这类局部 ID。

| 目标类型 | 格式 | 说明 |
|---|---|---|
| component | `comp:app/page.spg|button1` | 单文件模式可用裸 ID，如 `button1` |
| action | `action:app/page.spg|button1|action1` | 指向具体组件动作 |
| model | `model:model1` 或 `modelName` | CLI 兼容裸模型名和 `model:` 前缀 |
| field | `field:model1.fieldA` | 字段级追溯 |
| page | `page:app/page.spg` | 页面节点使用规范化相对路径 |
| dataflow | `model:dataflow_output` | DataFlow 在图中也是 Model 类型 |

定位步骤：
1. **target 只写你确实知道的部分，剩下的交给工具补全。** 文件路径可以省成文件名、
   可以省掉扩展名，也可以整个省掉：`page:首页`、`comp:首页.spg|button1`、
   `comp:button1` 都会被定位到真实节点，`diagnostics` 里留 `RESOLVED_TARGET` 说明补成
   了什么。唯一命中就直接返回结果；有歧义则返回 `AMBIGUOUS_TARGET` 和真实的
   `candidate_targets`，从候选里挑一个重发即可。
   **永远不要自己拼路径**——写不出来的那一段就别写，补全是确定性的图查询，猜出来的
   路径只会变成一次无效调用。本文档示例里的大写占位段只是格式说明，不是真实路径。
2. 页面内局部 model ID：用 `--resolve-model-page 'page:...' --resolve-model model5` 映射到真实全局模型。
3. 拼写错误或不存在：读取 `TARGET_NOT_FOUND` 和 `candidate_targets`，从候选确认，不要自动替用户选。
4. 目标含特殊字符时，CLI 用单引号；stdio / function calling JSON payload 不加单引号。

## 项目级图数据库流程

项目级查询都需要 `--project-dir <DIR>`，并通常依赖 graphdb。

```bash
# 检查 graphdb 状态
metadata-checker --check-graph --graph-db-path /tmp/project.graphdb

# 构建 graphdb
metadata-checker --project-dir /path/to/project --build-graph --graph-db-path /tmp/project.graphdb

# 查询时复用 graphdb
metadata-checker --project-dir /path/to/project --relations 'page:app/销售.app/销售/合同协议.spg' --graph-db-path /tmp/project.graphdb --budget compact
```

默认 graphdb 路径是 `<project-dir>/.metadata-checker.graphdb`。项目目录只读或沙箱限制写入时，把 `--graph-db-path` 指向 `/tmp/...`。

可用项目级查询：
- `--find <KEYWORD>`：定位页面/模型/组件，返回规范 target。
- `--explain <TARGET>`：节点是什么、做什么、为什么这样表现（含条件成因）。加
  `--depth 2` 时附带上下游邻居。
- `--relations <TARGET>`：`page:` 给页面入口/动作/读写/跳转/可见性，`model:` 给模型
  读写关系和 DataFlow 子图，`page:A,page:B` 给跨页关系。

除三个查询动词外，还有四个**非隐藏**的一等参数（出现在 `--help`，可以直接教给模型）：

| 参数 | 作用 | 需要图库 |
|---|---|---|
| `--gql <QUERY>` | 对 `.grafeo` 图库跑只读 GQL；redb 上返回 `GQL_BACKEND_UNSUPPORTED` | 需要，且必须是 `.grafeo` |
| `--gql-max-rows <N>` | `--gql` 行数上限，默认 200；超限时结果带 `truncated=true` | 同上 |
| `--graph-schema` | 打印图 Schema 契约（JSON；`--human` 为 Markdown），列出 id 写法、`meta` 键、边端点、「边缺席不代表关系不存在」与 GQL 方言差异 | 不需要 |
| `--resolve-model` | 把页面局部模型名解析到真实 id；两种写法：`--resolve-model 'PAGE_ID MODEL'` 或配 `--resolve-model-page` | 需要 |

`--resolve-model-page` 本身不是隐藏参数（出现在 `--help`），但单列没有意义——它只作为
`--resolve-model` 的单参数写法的作用域，见上表。

旧动词（`--explain-condition`、`--context`、`--query-model`、`--query-page`、
`--query-cross`、`--query-dataflow`、`--query-page-logic`、`--find-page`、
`--find-model`、`--find-component`、`--advise-query`）仍然可用，但已从 `--help` 隐藏，
新集成不要再用。

## Session 差量刷新路径

已有远端 session 需要更新时，先执行一轮 one-shot 差量刷新：

```bash
metadata-checker --session-dir ~/.metadata-checker/sessions \
  --session-diff-refresh <SESSION_ID> \
  --remote-username '<USER>' --remote-password '<PASSWORD>'
```

需要在同一进程内连续查询时，启动 stdio 并绑定 session：

```bash
metadata-checker --session-dir ~/.metadata-checker/sessions \
  --serve-stdio --runtime-session-id <SESSION_ID> \
  --remote-username '<USER>' --remote-password '<PASSWORD>'
```

随后发送 JSONL 请求：

```json
{"request_id":"refresh-1","command":"diff_refresh"}
```

`diff_refresh` 是一次刷新操作，不是普通查询；成功结果中的 `persist_report` 来自实际 graph persist，`checkpoint` 表示本轮消费水位。`DiffRefreshReport` 自身带 `schema_version="1.0"`、`kind="DiffRefresh"`——**stdio 下它在 `result` 里，不在 `StdioResponse` 顶层**（stdio 外层既无 `schema_version` 也无 `kind`）。不要读取 `timing` 作为业务证据。
**`--gql` 不在 stdio / MCP 工具契约里**：`StdioRequest` 没有 GQL 字段，`ToolCommand` 没有 `gql` 变体；给 stdio 发 `{"command":"gql"}` 只会落到未知命令。GQL 只通过 CLI 使用。

凭证边界：密码不写入 session manifest；401/403 返回稳定错误码和脱敏后的服务端 message，不默认静默重登。遇到鉴权失败，重新以用户名/密码绑定 session；不要把密码、token、cookie、cipherPassport 或 Set-Cookie 复制进回答。

## explain-condition 协议

`--explain` 的 `details.condition_facts` 块用于回答显示、可用性、值来源、写入来源问题。

支持 target：
- `comp:PAGE|ID`
- `model:ID`
- `field:MODEL.FIELD`
- `page:PATH`

intent 到 fact block 映射（`--explain` 下全部位于 `details.condition_facts.*`；旧命令 `--explain-condition` 输出同一组块，但位于 `details.*` 顶层）：
| intent | 主证据块 |
|---|---|
| `display` | `details.condition_facts.answer_facts.display_facts` |
| `value-source` | `details.condition_facts.answer_facts.value_source_facts` |
| `writer` | `details.condition_facts.answer_facts.writer_facts` |
| `availability` | `details.condition_facts.answer_facts.availability_facts` |
| `action` | `details.condition_facts.answer_facts.action_facts` |

关键字段：
- `details.condition_facts.answer_contract.primary_fact_path`：本次唯一主证据路径。
- `details.condition_facts.answer_contract.forbidden_fact_paths[]`：不能混入主结论的证据块。
- `details.condition_facts.answer_facts.*.paths[].steps[].why_included`：每一步为什么被纳入链路，用它过滤普通图邻居。
- `details.condition_facts.thinking_frame`：缺什么、不能用什么、下一步怎么查。
- `details.condition_facts.truncation_guard`：当前 budget 是否足以回答全量关系。
- `details.condition_facts.required_followups[]`：完整答案必须执行或建议执行的后续查询。

### Display Logic Gating Hierarchy

显示/隐藏问题只使用显示门禁证据，不使用 `value`、`exp` 或 `primary_path` 作为显示条件。

按以下 if-else 读取 `condition_scope`：
1. If `condition_scope = direct`：这是目标组件自身的显示/禁用/只读条件。
2. Else if `condition_scope = inherited`：这是祖先容器条件，是目标组件能显示的必要门禁。
3. If direct 或 inherited 条件引用 `modelX.totalRowCount__`：继续读取 `details.condition_facts.data_empty_gates` 中 `condition_scope = expanded_from_total_row_count` 的展开规则。
4. Else if `condition_scope = referenced_by_model_filter`：这是其他模型 filter 反向引用目标组件，只能作为 supporting context，不是目标显示门禁。
5. 若存在 `deduped_condition_ids` / `deduped_owner_node_ids`，只在审计重复条件时使用。

### Bare Symbol Protocol

当组件值形如 `${FIELD}` 且 `FIELD` 没有模型前缀时，不要回答“来自 FIELD 表”或“读取 model:FIELD”。

读取链路：
1. `raw_expr` / `bare_symbol`
2. `nearest_data_context.component_id` 和 `nearest_data_context.dataSet`
3. `field_path = dataSet.FIELD`
4. `table_source_path` 指向页面 source 或 DataFlow 表
5. `dataflow_field_origin.module_table_path` 存在时，才可作为字段级物理输入证明

如果只有 `candidate_inputs[]` 或 `table_source_path`，只能说候选来源；不能把 `candidate_inputs` 当作 `proven_physical_input`。

### 语义边界

- `blocking_conditions` / `data_empty_gates` 回答“何时能显示/何时有数据”。
- `value_source_context` 回答“显示之后值从哪里来”。
- `primary_path` 回答“字段级读写因果链”。
- `related_context` 和 `supporting_context` 是相关上下文，不是必要条件，除非用户明确要求扩展范围。
- 普通链式组件引用不默认递归展开；例如 `A.visibleCondition = B.value != ''` 时，只有用户追问 B 的来源才继续查 B。

## Function Calling 工具层

同一项目连续追问时，优先让 function calling wrapper 通过 stdio server 复用已加载 graph。工具层只暴露任务型工具，不让 AI 直接拼任意 stdio request。

| Tool | stdio command | 何时使用 |
|---|---|---|
| `metadata_explain_condition` | `explain_condition` | 为什么不显示 / 为什么没数据 / 值从哪来 |
| `metadata_explain` | `explain` | 这个对象是什么 |
| `metadata_context` | `context` | 周围关系是什么 / 需要补查上下游 |
| `metadata_query_model` | `query_model` | 模型读写全貌 / 谁写了这个表 |
| `metadata_query_page` | `query_page` | 页面出边/入边关系 |
| `metadata_query_page_logic` | `query_page_logic` | 页面整体逻辑 / 入口 / 写入 / 跳转 / 可见性 |
| `metadata_advise_query` | `advise_query` | 为目标生成结构化查询建议 |
| `metadata_runtime_status` | `status` | 只检查 runtime/graph 状态 |
| `metadata_runtime_reload` | `reload_graph` | graphdb 更新后手动刷新 |
| `metadata_runtime_check_reload` | `check_reload` | graphdb 变更时自动刷新 |

工具层约束：
- `timing` 只能用于性能判断，不能作为业务证据。
- `timing.output_size_bytes` 用于容量治理，表示最终 stdout JSON 行字节数。
- 业务回答优先读取 `result.summary`。
- 证据核查读取 `result.details.primary_path`、`result.summary.key_primary_paths`、`result.evidence`。
- `related_context` 默认不是必要条件，只能作为相关上下文表述。
- `metadata_runtime_status` / `metadata_runtime_reload` / `metadata_runtime_check_reload` 不能回答业务来源链路。

## 输出结构

所有机器输出默认遵循统一顶层结构：

```json
{
  "schema_version": "1.0",
  "kind": "SuperPage | Table | PageQuery | ModelQuery | CrossPageQuery | DataFlowQuery | ComponentQuery | PriorityQuery | Explain | Context | PageLogic | DataFlow | GraphDbCheck | QueryAdvice",
  "query_target": "...",
  "summary": {},
  "details": {},
  "evidence": [],
  "diagnostics": [],
  "next_queries": []
}
```

`kind` 取值来自 `OutputKind` 枚举（14 个变体，PascalCase），**`DiffRefresh` 是第 15 个值但不是
`OutputKind` 变体**——它来自 `DiffRefreshReport`（`src/diff_refresh/orchestrator.rs:51`），
只在 diff_refresh 的响应里出现。把 `DiffRefresh` 当普通查询 kind 去匹配是错的。

一层信封（只有 one-shot JSON 和 diff_refresh 有）：
- **`schema_version` 只属于 one-shot JSON 信封**（`AiOutput`，固定 `"1.0"`）与
  diff_refresh 的报告（`DiffRefreshReport`，同样带 `schema_version: "1.0"` + `kind: "DiffRefresh"`）。
- **stdio 的 `StdioResponse` 不含 `schema_version`**：它的字段只有
  `request_id / ok / result / error / diagnostics / timing`；业务信封在 `result` 里，
  `result.schema_version` 是那一层的字段，不是 stdio 响应自身有。stdio 也没有顶层 `kind`。
- 读「契约版本」时必须分清是哪一层：stdio 外层没有版本号，不代表业务结果也没有。

summary-first 规则：
- 先读 `summary.what_is_it`、`summary.page_role` / `importance`、`summary.key_findings`、`summary.evidence_summary`。
- 需要核验再读 `evidence`。
- summary + evidence 仍不足时才展开 `details`。
- 遇到 `diagnostics` 必须保守表达。

### summary 与 details 冲突

当 `summary` 的计数/角色字段与 `details` 数组看似不一致时，通常是 compact 截断。

处理优先级：
1. 优先采信 `summary.dataflow_role`、`summary.consumed_by_dataflow_count`、`summary.produced_by_count`、`summary.dataflow_input_count`、`summary.dataflow_output_count`。
2. `details.*` 在 compact 下可能只是 Top-N 样本，不代表全集。
3. 禁止只看 `read_by_count=0` 就断言“模型没有被使用”；必须同时检查 `consumed_by_dataflow_count` 和 `dataflow_role`。
4. 禁止只看 `details.upstream` 为空就断言“没有上游依赖”。

### Budget 升级

| Budget | 使用时机 | 说明 |
|---|---|---|
| `compact` | 第一轮默认 | 低噪声 summary + key_findings + evidence_summary + Top-N details |
| `normal` | 需要核查关键细节 | 展开主要 details，数组仍可能截断 |
| `full` | 深度审计、必须完整数组 | 输出完整 details，不作为第一轮默认 |

只有遇到 `OUTPUT_TRUNCATED`、`truncation_guard` 提示、或用户明确要求全量关系时，才从 `compact` 升级。

## 证据强弱分级

AI 引用 CLI 输出时必须区分证据可信度。

| 证据特征 | 可信度 | 表达要求 |
|---|---|---|
| `json_path` 为真实文件路径，`source_file` 存在，`node_id` 非 `?` | high | 可直接引用 |
| `json_path="<graph-edge-derived>"`，无原始 JSON 路径 | medium/low 弱证据 | 降级表达，标注“图推导” |
| `node_id="?"` 或 `source_file` 缺失 | low 弱证据 | 说明“证据位置缺失” |
| `raw_expr="n/a"` 且 `confidence=medium` | low 弱证据 | 不可作为独立依据 |
| 出现 `EVIDENCE_LOCATION_MISSING` | 需人工确认 | 说明“该结论缺少原始文件定位” |

## Diagnostics & Fallback Matrix

真实项目故障处理和输出降级统一按下表执行。

| code / severity | 含义 | AI 回答口径 | 下一步 |
|---|---|---|---|
| `GRAPH_DB_NOT_FOUND` | graphdb 不存在 | 不能做项目级关系结论 | 执行 `--build-graph` |
| `GRAPH_DB_LOCKED` | 锁冲突 | 当前查询受阻 | 等待、换 `--graph-db-path`，或加 `--graph-lock-timeout-ms 30000` |
| `GRAPH_DB_PERMISSION_DENIED` | 只读或无权限 | 当前路径不可写 | 使用 `/tmp/...` graphdb 路径 |
| `GRAPH_DB_OPEN_ERROR` | redb/IO 错误 | graphdb 状态不可信 | 重建 graphdb |
| `TARGET_NOT_FOUND` | 目标不存在或拼写错误 | 不要猜测目标 | 读取 `candidate_targets`，或先 `--find <KEYWORD>` |
| `OUTPUT_TRUNCATED` | 输出数组被截断 | 只能回答 Top-N 或摘要结论 | 按需升级 budget |
| `EVIDENCE_SAMPLED` | evidence 为控噪采样 | 可回答局部结论，不可声称全集 | 需要全集时升级 budget 或读 details 全量数组 |
| `EVIDENCE_INCOMPLETE` | 证据不完整 | 降级为“初步判断” | 补查 next_queries |
| `UNRESOLVED_REF` | 引用未解析 | 不把该引用当确定链路 | 先定位目标或补查上下文 |
| `LINEAGE_SOURCE_MISSING` | 血缘来源缺失 | 字段来源不完整 | 查 lineage / DataFlow |
| `LINEAGE_EXPR_UNPARSED` | 表达式无法解析 | 不能确定字段转换来源 | 说明表达式解析限制 |
| `UNKNOWN_ACTION_TYPE` | 动作类型未知 | 不强行解释动作为写入/跳转 | 查原始 evidence 或 next_queries |
| `GRAPH_BACKEND_UNSUPPORTED` | 该操作在当前后端上没有实现（`.grafeo` 上的 ownership 扫描/绑定、diff-refresh `prepare` 与持久化、runtime `reload()`；或本构建未启用 `grafeo-store`） | 明确说「该能力在此后端上不可用」，**不要把它当成「图里没有数据」** | redb 上做这类操作，或等该后端接线 |
| `GQL_BACKEND_UNSUPPORTED` | `--gql` 打到了非 `.grafeo` 图库（redb） | 说「GQL 只支持 `.grafeo`」，**不要回答「图里没有这条关系」** | `--build-graph` 时把 `--graph-db-path` 指到 `.grafeo` |
| `GQL_READ_ONLY` | GQL 语句被只读闸拒绝（写语句、DDL、会话命令，或任意含 `LOAD` 一词） | 不是语法错误，是策略拒绝；换成纯读查询 | 去掉写入子句；查询里不要出现 `load` 一词 |
| `GQL_QUERY_INVALID` | GQL 语法/语义有误，或超过 16 KiB 文本上限 | 按报错位置改写查询 | 检查起始关键字只能是 `MATCH` / `OPTIONAL` / `UNWIND` / `FOR` / `RETURN` |
| `GQL_QUERY_TIMEOUT` | 引擎 30 秒超时（行数上限只在返回后截断，不限制引擎内部物化） | 说明查询过重、结果不完整 | 收窄 `MATCH` 条件，不要指望 `--gql-max-rows` 救重查询 |
| `GQL_QUERY_FAILED` | 其他 GQL 执行失败 | 保守表达，不要编造结果 | 读 `error.message`，改写或换动词 |
| `severity=error` | 查询或解析失败 | “输出包含错误诊断，无法确定” | 修复后重试 |
| `severity=warning` | 结论可能不完整 | “存在警告诊断，结论可能不完整” | 补查证据 |
| `severity=info` | 提示信息 | 可继续使用主结论 | 仅在相关时说明 |

单文件 fallback：如果 graphdb 无法构建或查询失败，但只需要分析单个文件，可直接运行：

```bash
metadata-checker page.spg --budget compact
metadata-checker table.tbl --budget compact
```

此时无法获得跨文件关系，只能得到单文件组件语义、字段血缘或表结构。

## .tbl 与 DataFlow 路径

单文件 `.tbl` 和项目级 DataFlow 是两条不同路径。

| 场景 | 命令 | 可回答 | 不可回答 |
|---|---|---|---|
| 单文件 `.tbl` | `metadata-checker app_table.tbl --budget compact` | 表类型、字段列表、单文件 `field_lineage` | 全局读写关系、被哪些页面消费 |
| 项目级 DataFlow | `--relations 'model:dataflow_name' --budget compact` | `details.dataflow_subgraph.inputs[]`、`.outputs[]`、`details.consumed_by_dataflows[]` | 单个页面组件显示条件 |
| 项目级模型 | `--relations 'model:fact_saleContract' --budget compact` | 模型被哪些页面/组件/DataFlow 读写 | 单文件内部完整字段表达式 |
| 页面局部 DataFlow/model | `--resolve-model-page 'page:app/某页.spg' --resolve-model model5` | 局部 ID 到真实模型映射 | 未解析前不可直接解释 model5 |

单文件 `.tbl` 阅读顺序：
1. `summary.table_type`、`field_count`、`input_count`、`output_count`、`what_is_it`。
2. `details.field_lineage`：`target_field`、`source_fields`、`source_expr`、`transform`、`confidence`。
3. `details.dataflow_inputs` / `details.dataflow_outputs`。
4. `evidence.source_file` / `evidence.json_path`。
5. `diagnostics`，例如 `DATAFLOW_NO_OUTPUT`。

`.tbl kind=Table` 不能按 SuperPage 语义解释；没有 `field_lineage` 时不能编造字段来源。

## Page Logic 输出

当用户问“这个页面主要做什么、用户能触发哪些逻辑、会影响哪些数据”时，用 `--relations 'page:PAGE'`，不是对页面里的单个组件用 `--explain`。

关键字段：
- `summary.what_is_it`：页面一句话摘要。
- `summary.page_role`：`form_submit_page` / `readonly_dashboard` / `navigation_page` / `data_maintenance_page` / `mixed_interaction_page` / `unknown`。
- `summary.page_jump_count`：真实页面跳转数量。判据是 `OpensPage` **或** `ActionNavigates` 指向 `page:` 节点；**但 `OpensPage` 当前 `emitted=false`（扫描器从不写），所以实际只由 `ActionNavigates` 产出**。`page_role` 与结论中的「跳转」以此为准；**不要把 `OpensPage` 当作可查询的边**。
- `summary.page_embed_count`：嵌入页面数量（只统计 `EmbedsPage` 边），表示页面组合关系，不是用户跳转。
- `summary.navigation_count`：导航相关边总数，含页面嵌入、组件控制与传参边；不要与 `page_jump_count` 混用。
- `details.entrypoints`：用户可触发入口，不含普通 input。
- `details.action_flows`：动作链，含 `action_id`、`action_type`、`action_category`、`semantic_summary`、`component_id`、`trigger_type`、`blocks_on`、`condition`、`reads`、`writes`、`navigation`、`sets_params`、`passes_params`。
- `details.data_sources`：页面读取的模型和字段。
- `details.write_targets`：页面写入的模型和字段。
- `details.navigation`：跳转、嵌入、参数传递、组件控制关系（`to` 以 `page:` 开头的才是页面跳转）。
- `details.visibility_rules`：visible/hidden/disabled/readonly 规则。
- `details.risk_diagnostics`：`NO_WRITE_TARGETS`、`NO_ENTRYPOINTS`、`ACTION_FLOW_INCOMPLETE`、`EVIDENCE_SAMPLED`、`UNRESOLVED_PAGE_NAVIGATION`、`UNRESOLVED_MODEL_WRITE`、`VISIBILITY_RULE_UNRESOLVED`。

## 来源分类使用指南

当用户问“这个值从哪里来”“这个字段是用户输入的还是自动带出的”，读取 `details.value_trace[]` 或 `details.lineage[]` 中的 `source_type`。

| source_type | 含义 | 回答建议 |
|---|---|---|
| `Param` | 页面参数 | “来自页面参数” |
| `UserInput` | 用户可交互输入 | “用户输入” |
| `ModelAuto` | 数据模型自动绑定 | “从数据模型自动获取” |
| `System` | 系统变量 | “系统变量” |
| `Computed` | 表达式计算 | “由表达式计算产生” |
| `Constant` | 固定常量 | “固定常量” |
| `Unknown` | 无法分类 | “来源无法确定，保守回答” |

使用顺序：
1. 先看 `summary` 是否有 `source_type` 或 `value_trace_count`。
2. 需要追溯时看 `details.value_trace[]`。
3. 字段级 lineage 用 `details.lineage[]`：`target_field` -> `source_fields` -> `via_node` -> `transform`。
4. 用 evidence 验证 `claim`、`source_file`、`json_path`。

## DataFlow Projection

当目标字段或页面 model 指向 DataFlow 加工表时，`--explain` 会在 `details.condition_facts.answer_facts.<fact_block>` 下输出 DataFlow 内部投影短事实。

value-source intent：
- 读取 `details.condition_facts.answer_facts.value_source_facts.dataflow_table`、`dataflow_output_field`、`physical_source_fields[]`、`via`、`original_node`、`original_field`、`candidate_inputs[]`。
- `physical_source_fields[]` 非空时才可把 `proven_physical_input` 当作字段级物理来源证明。
- 只有 `candidate_inputs[]` 或 `table_source_path` 时，只能说候选来源。

availability intent：
- 页面局部 model 优先使用 page-scoped target，例如 `model:app/售后.app/绑定车辆/会员已注册.spg|model11`。
- 读取 `details.condition_facts.answer_facts.availability_facts.dataflow_availability`、`dataflow_table`、`physical_inputs[]`、`source_filters[]`、`output_filters[]`、`join_rules[]`、`union_rules[]`、`referenced_vars[]`。
- DataFlow filter 描述 model 数据可用性，不是组件自身 direct/inherited visibleCondition。

action intent：
- 用户问句里不会出现内部 action id，所以先在组件上查 `--intent action`，
  再用 `details.condition_facts.answer_facts.action_facts.actions[].action_target` 作为下一条命令的 target。
- `actions[]` 是目标自己挂的动作（图上的 Triggers 边）；`related_actions[]` 是别的组件的动作，
  只是它们的门禁条件引用了本目标——回答「为什么点不动」要用它，但不能说成本目标的动作。
- `gate_conditions[].raw_expr` 是动作门禁原文；组件自身的 visibleCondition/disableCondition 不是动作门禁。

compact 约束：
- compact 模式不展开完整 DataFlow 节点树；优先读取 `answer_facts` 中的短事实。
- 如果 compact availability 混入其他页面同名局部 model gates，应改用 page-scoped target 或视为输出回退。

## Legacy Compatibility Map

这些字段保留兼容，但不作为新回答的主语义来源。

| legacy 字段/旧语义 | 当前优先字段 |
|---|---|
| `triggered_by` 中的 Contains | `details.located_in` |
| `affects` 总包字段 | `details.triggers` / `details.writes_models` / `details.affects_components` |
| `upstream_dependencies` | `produced_by` / `consumed_by_dataflows` / `dataflow_inputs` |
| `downstream_outputs` | `dataflow_outputs` / `produced_by` |
| 旧 `importance=data_source/write_target/navigation` | `entrypoint` / `data_source_display` / `calculated_display` / `static_display` / `container` / `form_input` / `action_target` / `unknown` |

## 常用示例

```bash
# Parse single file, compact JSON output
metadata-checker page.spg

# Parse with full details
metadata-checker page.spg --detail

# Query specific component
metadata-checker page.spg --query input3

# Explain a component
metadata-checker page.spg --explain input1

# Build graph for project
metadata-checker --project-dir /path/to/project --build-graph --graph-db-path /tmp/project.graphdb

# Query model
metadata-checker --project-dir /path/to/project --relations 'model:model1' --budget compact

# Get context around a button
metadata-checker --project-dir /path/to/project --explain 'comp:app/page.spg|button1' --depth 2 --budget normal

# Page logic summary
metadata-checker --project-dir /path/to/project --relations 'page:app/合同管理/销售合同.spg' --budget compact
```

## Negative Constraints Checklist

- 禁止默认读取 raw JSON 大对象。
- 禁止跳过 `summary` 直接读取 `details` 或 `evidence`。
- 禁止默认使用 `--budget full`；第一轮默认 `--budget compact`，按需升级。
- 禁止用 compact sample 回答“全部 readers/writers/关系”。
- 禁止忽略 diagnostics 做空洞确定性结论。
- 禁止在 evidence 不足时编造来源。
- 禁止把 `<graph-edge-derived>` 当作可核验强证据。
- 禁止忽略 `node_id="?"` 或 `raw_expr="n/a"` 做确定性结论。
- 禁止在 `EVIDENCE_LOCATION_MISSING` 存在时假装证据完整。
- 禁止 value-source 回答 display 问题。
- 禁止把 `related_context` / `supporting_context` 当作必要条件。
- 禁止把 `candidate_inputs` 当作 `proven_physical_input`。
- 禁止把 `read_by_count=0` 当作“模型没有被使用”；必须同时检查 `consumed_by_dataflow_count` 和 `dataflow_role`。
- 禁止把单文件 `.tbl` 输出当作项目级 DataFlow 的全局拓扑。
- 禁止把 `.tbl` 当作 SuperPage 解析。
- 禁止在没有 `value_trace`、`lineage` 或 `field_lineage` 时凭空推断来源。
- 禁止将 `Computed` 误判为 `UserInput`。
- 禁止在目标 ID 不确定时猜测；必须先 `--find-*` 或 `--resolve-model`。
- 禁止把 CLI 单引号带进 stdio JSON 或 function calling payload。
- **禁止把 redb 上的 `GQL_BACKEND_UNSUPPORTED` 当成「图里没有数据」。** 它说明当前图库是
  redb、GQL 用不上；换个动词查，或把 `--graph-db-path` 指到 `.grafeo` 重建后再查。
  同理，`GRAPH_BACKEND_UNSUPPORTED` 说明该能力在当前后端未接线，不是「没有结果」。
- **禁止在 GQL 里用 `LOAD`（`LOAD CSV` / `LOAD DATA`）读本地文件。** 它会被形态闸整条拒绝
  （`GQL_READ_ONLY`）；即便没被拒，读本地文件也越出了图查询的边界。含 `load` 一词的合法
  查询也一并被拒——改个变量名或属性名即可，不要试图绕过闸门。
- **禁止把 `Script` 节点缺失当成「项目没有脚本」或「脚本副作用已分析」。** `Script` 类型
  已登记 schema，但扫描器当前不产出它（`discover_files` 只收 `.spg` / `.tbl`），
  `ExecutesScript` / `LinksScript` 两条边也仍是 `emitted=false`。查不到脚本节点只说明
  摄入未落地，不能推出「没有脚本」或「脚本没有副作用」。
