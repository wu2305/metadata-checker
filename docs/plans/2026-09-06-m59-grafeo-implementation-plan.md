# M59 Grafeo 迁移实施与 M58 交接计划

> 状态：**approved**（2026-09-06 用户同意完成 M58 收口、PR14 合并准备与 M59 启动事项；本文细化已批准迁移设计的执行顺序）
> Spec：[Grafeo 迁移设计](../specs/2026-09-05-grafeo-backend-migration-design.md)（approved）
> Journal：[M59](../milestones/performance/m59-grafeo-backend-migration.md)
> 上游：[M58 范围收口](../milestones/ai-eval/m58-cheap-model-comprehension-eval.md)、[M58.3 原计划](2026-08-24-m58-3-command-surface-gap-fixes-plan.md)。

## 当前边界

PR14 交付评测基础设施、M58.3 PR1/PR2 和 M59 的 B1–B5/A1b 部分前置工作。
本计划从 PR14 合入后的 main 建分支执行，不继续向 PR14 追加迁移实现。
Grafeo 选型与本次迁移的 10 MB 体积预算豁免沿用已批准 spec，不重开选型。

完成 B5 指的是差分测试已建立。目前两项测试明确记录增量丢跨文件边和删除后残留占位
节点；M59-2 必须把它们改成全量与增量完全相等的回归测试。不得保留缺陷差额后宣称迁移正确。

## 执行单元

下表编号是本计划内的任务包，不是 CNB PR 号。每包单独 PR，经影响面测试与独立复核后
合入 main，下一包从更新后的 main 开始。主线程负责集成和验收账本；执行者只修改领到的
模块，独立验收者只读。表中失败处理不允许降低断言或更新快照掩盖差异。

| 包 | 现在能否做 / 前置 | 写入责任与结果 | 验收与交接 | 失败处理 |
|----|------------------|----------------|------------|----------|
| M59-1：A1/A1b/A2 身份与路径 | PR14 合入后可做 | graph/scanner/superpage/dependency 与 target 解析：统一项目、源文件、局部 id 身份；保留原始引用 token；共用路径归一化 | 同名跨页隔离；旧 target 显式解析，歧义诊断；中文、分隔符、点段、越界、引用 token 精确回归。身份编码与下包 A4 的版本切换共同发布，交接 M59-2 | 若新身份无法与旧持久化安全隔离，先保留旧默认路径，将身份编码放在未启用的新路径；不得读写混合 schema |
| M59-2：A3/A4 归属与版本切换 | 依赖 M59-1；A1 新编码在本包启用 | indexer/scanner/graph/store/persistence：节点和边的 origin_file、共享目标归属处理、版本键、拒绝不兼容库、强制重建 | 删除/修改被引用文件、删除唯一引用者、重启、修复后，全量和增量节点/边/全部属性及重复次数相等；B3 坏 TBL 保留旧图；B1 双后端契约通过。交接 M59-3 | 保持旧库可恢复，诊断说明重建原因；归属差分未过不得进入 C |
| M59-3：C1/C2 Grafeo store 与导入 | A 完成，按新 schema 复验 B1–B5 | GrafeoGraphStore、Cargo 特性、导入与持久化接线：原生 bulk/store API、自持 NodeId、索引 | 同一 B1 套件覆盖 memory/redb/Grafeo；重复写入、重启、删除、导入结果及错误语义一致；不把逐条 Cypher 导入当正式路径。交接 M59-4 | 保留 redb 默认实现；C1 受阻时按 spec 评估 with_read_store 退路，并记录差异，不静默替换方案 |
| M59-4：C3/C4/C5 查询、投影与 WASM | 依赖 M59-3 | query/runtime/output/visualization 与 browser glue：21 类链路边、只读 GQL 直查（C4，2026-10-01 取代手写表投影；输出 TSV/JSON）、WASM 接线 | 每类边有精确投影测试；query 不绑定 redb（M59-PATH 已 voided，见承接账本）；保留原始文件读取与证据定位；浏览器 WASM 构建和接入回归。新用户契约超出 spec 时先补批准设计。交接 M59-5 | 不支持的能力给稳定诊断；不宣称功能等价，不提前退役 redb |
| M59-5：D1/D2 真实验收与退役 | 依赖 C 全部完成 | 真实语料测量、baseline、redb/v2 shadow 退役与 docs | 固定源码/语料/hash，比较全量及增量产物、重启与查询；测冷启动至首查询、RSS/峰值和产物大小；通过后删除 redb 并重跑影响面测试。交接 M59 journal 收口 | 正确性或兼容性未过保留旧后端；性能未达目标按测量定位，不能仅凭合成图速度宣布成功 |

身份与 schema 的发布约束：M59-1 可独立合入未启用的编码/helper，但不得在旧 schema
版本下默认写入新 id。若无法拆开，应将 M59-1/M59-2 合成同一个 PR，先完成 A4 的
拒绝旧库与重建机制，再启用新身份；这只是交付边界合并，不改变 A 先于 C 的依赖。

## 2026-09-21 语义完整性修复补充

用户授权直接处理对抗性审核发现的根因，执行
[语义完整性修复 spec](../specs/2026-09-21-semantic-integrity-design.md)。
本批修复引用区间、追溯状态、属性路径、身份输入校验与事实证据丢失；事实存储版本独立于
M59-2 的实体归属版本。M59-2 必须消费该 spec 的实体/事实/来源撤销契约，不得把本批
fact 版本门槛当成 A3/A4 或 B5 已完成。Grafeo 仍按 M59-3 排序。

## M58 未完成事项的承接账本

“deferred”表示仍未完成。迁移实现不会自动完成表达式/事实契约，也不会证明模型的业务理解力。

| 来源 / 跟踪键 | 承接责任与阶段 | 状态 | 关闭条件 |
|---------------|----------------|------|----------|
| F4 / PR4b：页面局部身份 | M59-1 执行者，M59-2 集成 | queued | 跨页同名隔离、兼容 target 歧义、源范围身份与 schema 迁移回归通过 |
| PR4a：版本与重建 | M59-2 执行者 | queued | 不兼容库拒绝加载，不静默混用旧数据，完整重建后可恢复 |
| F3 / M59-F3：递归表达式提取 | M59 journal 查询事实后续队列；主线程维护，parser 执行包承接 | deferred，不阻塞纯后端迁移 | 依据原 M58.3 F3 设计补全嵌套表达式、CASE WHEN 与中文精确测试，CLI 能暴露源文件内对应表达式；实现前单列 PR |
| F5/F6 / M59-FACTS：calc 与写入条件事实 | M59 journal 查询事实后续队列；query 执行包承接，依赖 M59-F3 | deferred，不计入 C3/C4 已完成条件 | 依原 M58.3 事实契约证明 calc 值来源和 writer conditionExp，正常/降级/缺证据输出精确一致，源定位可复核；实现前单列 PR |
| PR6 / M59-REPLAY：全量重建与 13-case 重放 | M59-5 执行者与独立验收者 | queued | pin 语料与工具版本，全量重建后逐 case 保存命令、输出、断言与 gold 差异；若受 F3/FACTS 阻塞，逐 case 记原因，不放宽 gold，未完成部分继续留账 |
| PR6 / M59-BASELINE：11-case 首轮基线 | M59-5 后评测执行包；主线程负责排期 | deferred | 走 api_trigger_kimi_harness_smoke，同 pipeline generate/judge，归档 run/records/judge/transcripts、fixture hash/kimi 版本与三个率。可记录失败基线，不要求模型全答对，不把旧 6-case 分数代用 |
| PR6：断言变迁台账 | 本次 PR14 收口独立复核；未来变更由各包验收者复核 | 当前条目复核见链接；持续义务 | [快照台账](../ai-eval-runs/2026-08-26-m58-3-snapshot-change-ledger.md)逐项源证据与决定；新断言变化随 PR 登记，不以测试绿代替语义判定 |
| 路径特征 / M59-PATH | M59-4 query 执行者 | **voided（作废）**，2026-12-08 用户拍板 | 随 `src/path.rs` 按 Graph-first 路线冻结待退役，不再修复；图本身正确性由解析逻辑 + 独立 `source-gold` + `ownership-on-grafeo` 守门，且不得把 `path.rs` 旧输出/快照当作 GQL 对等基准（依据 [图优先重设计](../specs/2026-10-02-graph-first-redesign-design.md) §3.2 与 §7 Q5） |
| 建图 wall +41% 未归因 | M59-5 性能执行者 | observation | 记录同 pin、独占环境下建图/加载测量，区分环境差异与代码影响；不能声称迁移必然消除此差异 |

M59 的后端迁移可以在上述 F3/FACTS/BASELINE 仍 deferred 时按范围验收，但必须在 journal
保留承接键和未完成原因；不得将这些项改为 done。真实重建和图产物正确性属于 D1 必需项。

## 验证方式

Rust 编译/测试只在 CNB 环境的 `/workspace` login shell 执行。任务包按实际改动选择套件：

```bash
cargo test --features cli-local --test m59_b1_graph_store_contract_tests
cargo test --features cli-local --test m59_b3_tbl_parse_failure_tests
cargo test --features cli-local --test m59_b5_full_vs_incremental_diff_tests
cargo test --features cli-local --test core_feature_tests --test corpus_snapshot_tests
cargo check --no-default-features --features browser-wasm --target wasm32-unknown-unknown
```

身份、schema 和后端切换跨核心模块，除上述精确回归外需要完整 native 测试；D1 使用真实
语料单独测量。LLM 基线仍走 api_trigger 流水线，不以 dev workspace 手跑替代。
文档提交验证链接、表格状态与 `git diff --check`；所有交付批次按 AGENTS.md 运行指定
style/smell 审查。PR 中分别写语义验收、测试与性能的证据范围。


## 2026-09-21 项目绑定准备阶段的收口约束

见 [绑定门槛修正 spec](../specs/2026-09-21-project-binding-gate-design.md)。
`project_binding_schema_version=1` 仅表示项目绑定已初始化，不能当作 ownership 完成。
当前不写 `ownership_schema_version`；早期实验库中的该 marker 一律拒载，在新路径从源重建。
session 仍使用已发布扫描栈，不启用准备格式。重新接线必须同时交付来源账本、读写入口的
项目绑定传递及 B5 独立预期/全量增量验收；不得仅因准备 API 测试通过就启用新页面 ID。

## 2026-11-22 切换前四阶段事实验收门禁

> 授权：用户在[本会话](https://app.devin.ai/sessions/49da50eb73f74cb694eba7ae7136af82)明确授权补充各阶段验收目标并开始第一包。本节补充已批准 M59
> plan 的切换门槛，不回写历史结论，也不代表任何阶段已验收通过。
> 首片历史基线：source-gold 首片从 57aeed3990caaa9a762dfbe125d113eb2dc7ce69 建功能分支；
> PR #51 当时以 codex/reconcile-github-branches 为 base 并依赖 PR #50。
> 当前基线（2026-11-22）：PR #50 已通过 merge commit
> <code>968b6184bbf24814fddf57e4fe9130e4f52121ba</code> 合入 <code>main</code>；PR #51 已关闭，
> 并在正文顶部指向接续的 [PR #52](https://cnb.cool/wu2305/metadata-checker/-/pulls/52)，
> 后者以 <code>main</code> 为 base。首片的 source-gold 子集有 CI 证据，但 S1 尚未整体通过。

### S1：固定源数据的独立图事实 gold（启动中）

- 以人工解释、固定版本的 .spg / .tbl 原始文件建立 gold；逐项列出完整节点
  ID/类型/路径/名称、完整关系端点/类型/field_path、关键属性、来源位置和诊断。
  另列负例，检查不应存在的节点/边、旧事实撤销和未知/未解析状态。
- expected 值必须从夹具源 JSON 独立推导，不得从扫描器、redb 或另一轮图导出。
  全量/增量相等是辅助一致性门槛，不能代替 source gold；任何正例失败不得降低断言或
  更新快照掩盖差异。
- 未解析引用必须能与真正无关系区分；未支持的来源或解析形态必须显式标注为未知/
  不支持，不能把无边解释为无关系。
- **M59-PATH 状态：`voided`（作废，2026-12-08 用户拍板）**。随 `src/path.rs` 按
  Graph-first 路线冻结待退役，不再修复；图本身正确性由解析逻辑 + 独立 `source-gold`
  + `ownership-on-grafeo` 守门。`path.rs` 的 `same_page` 与物理字段识别**不再作为
  S1 的门禁项**，其旧输出/快照**不得当作 GQL 对等基准**——旧配方与新配方各自与
  源事实 gold 相比，不做「与旧输出逐项相等」。
- 第一包只建立静态夹具与 Grafeo 全量/重开/no-op/目标页修改的事实验收基础。旧兼容
  scanner 写入的 origin_file=None 不作为正确 gold；路径和 JSON 证据可先独立核验，
  origin_file 与完整 ownership 仍为未通过门槛。S1 只有完整事实矩阵及来源门槛全过
  才能关闭。

### S2：Grafeo 归属、持久化和恢复

- 在同一 S1 source gold 上接通 Grafeo 的 project binding / ownership 与持久化
  diff-refresh；验收 project-scoped identity、来源贡献和跨页局部模型隔离。
- 对新增、修改、删除、恢复、传递引用者重扫、关闭重开，逐项验证图事实、来源与诊断；
  检查写入中断后源文件回退的恢复/孤儿处理。全量等于增量仍是必要辅助项，不是语义
  正确证明。未完成时不得把 Grafeo ownership 或持久化标成已完成。

### S3：WASM 接入与固定真实语料 D1

- 完成 C5：在远端实际执行
  <code>cargo build --no-default-features --features browser-wasm --target wasm32-unknown-unknown</code>，
  并完成浏览器接入回归；沿用 C5 的 build 目标口径，不添加 <code>--lib</code>。
  CI 中的 check 不替代实际
  build/接入验收。
- 固定真实语料源码 revision、语料文件清单/hash、工具链版本和完整命令；在 Grafeo 上
  验证 source gold、关键查询、全量/增量/重开事实，并归档冷启动至首查询、RSS/峰值和
  图产物大小。语料不可达或授权未确认时本阶段不得通过。

### S4：默认切换与 redb 退役

- 仅当 S1–S3 全部有可复核证据通过，才可宣布默认切换完成并执行 D2/redb 退役。
  通过前保留 redb 回退路径；任何语义、恢复或兼容门槛失败都不能以 parity 或性能结果
  抵销。

F3/F5/F6、Graph-first L1–L5 和 Script 摄入继续按承接账本单列，不得把未覆盖解释为无事实。
M59-REPLAY 状态为 queued；其真实全量重建与图产物正确性是 D1 必需项。13-case 重放中
若有 F3/FACTS 阻塞，逐 case 记录 case id、源证据、预期事实和阻塞原因，不放宽 gold。
M59-BASELINE 状态为 deferred，单独排期且不能替代 D1 正确性验收。若 deferred / draft
事实能力属于目标图完整性范围，须显式提升为相应阶段的 gate；否则标为未支持/未知。

当前状态：S1 source-gold 首片已交付并有 PR #51 CI 证据；完整来源矩阵、origin_file /
ownership 与跨页局部模型隔离尚未通过。M59-PATH 已于 2026-12-08 作废（`voided`：
随 `src/path.rs` 冻结待退役，不再修复，也不再是 S1 门禁项；`path.rs` 旧输出不作
GQL 对等基准）。S2–S4 均未开始/未通过。
