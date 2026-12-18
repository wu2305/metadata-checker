# M59：TBL ModelTable 声明证据的影子校验

**状态：`draft`** ｜ 关联 [PR #68](https://cnb.cool/wu2305/metadata-checker/-/pulls/68)

## 1. 目标与范围

先在只读影子校验中回答：某个 TBL 数据流的 ModelTable 输入槽，能否由当前项目的文件目录与原始声明独立证明确实引用了某一份 TBL 定义？不从既有 `model:orders` 节点反推答案。同名异目录是 [M59 设计 §2.4](2026-09-05-grafeo-backend-migration-design.md) 已记录的问题，本文只提交首片决策，不宣布完成。

拟议首片仅覆盖独立 `.tbl` 文件中类型明确为 `ModelTable` 的输入。影子结果仅供验收，不接入生产扫描、增量刷新或查询；不改变图 ID、边、存储、查询字段和既有结果。排除 SPG 内嵌数据流、FileInput、其他格式，以及跨项目读取。不并入 #60、#61 的任务范围。

## 2. 三种身份与证据

| 身份 | 口径 |
|---|---|
| 声明发生位置 | 项目作用域、消费者文件逻辑路径、原生节点槽位（来源 JSON 位置；保留原生 ID）。同路径被两个槽位声明仍是两次。缺少稳定/唯一节点 ID 时保留位置证据，不按 ID 合并，也不承诺跨版本稳定。 |
| 逻辑 TBL 定义 | 项目作用域内的精确规范路径及目录所证实的定义版本。原始 `moduleTablePath` 原样保留；规范路径是待证明目标，不是已确认节点。 |
| 物理表 | 保持现有 `dbTableName`、物理表与 `OutputsTo` 口径。两个逻辑 TBL 可指向同一物理表。同名或同物理表均不构成逻辑定义证据。 |

首片只接受 `$DATA:/<segments>.tbl`：模块标记按 ASCII 不区分大小写，路径段保留大小写和 Unicode 原样；项目相对目标为 `data/tables/<segments>.tbl`，不使用 SPG 的 `data/` 规则。不接受空段、点段、反斜杠、控制字符、URI/驱动器或隐式转义。仅按字面路径查目录，不做 URL 解码或文件系统探测。其他路径形态不在本片解析：明确属于另一项目的绝对路径记为越界；未能核实所属项目的绝对路径及本项目绝对路径均记为未支持/未验证，不猜、不尝试读取外部目标。

每条影子证据至少包含扫描作用域及目录版本、消费者与槽位、原始值、可计算时的规范意向路径、结论及理由。结论区分：**已证实**（目录中恰有一份同作用域、可读且有效的 TBL 定义，并可追溯其版本）、**已覆盖且确知不存在**、**证据不足或冲突**（未覆盖、读取/解析失败、候选不唯一）、**越界或未支持**。只有已证实才附确认定义位置；其余仍保留声明和理由。以目录缺条目推出不存在，前提是该目录证明精确路径处于完整覆盖范围。既有图边、历史账本或相同 stem 不可替代目录证据。此证据不声称运行时可用或完成现有图的修复。

## 3. 刷新约束（仅影子）

反向索引按「作用域、规范意向路径」登记所有已规范化声明，含尚未解析的声明。消费者变更只重建其旧/新槽位；目标新增、删除、定义版本、读取/解析状态变化使该精确路径的槽位重判。改名按旧路径删除与新路径新增处理。覆盖范围变化时重判所有受该覆盖变化影响的路径；目录证据不完整时不得将未知升级为不存在。不按 stem 或物理名扇出。验收须与同一冻结输入的独立全量结果逐槽相等，另断言无关目录的同名编辑不会重判。同批次先归并目录与声明，再基于最终快照校验；输入重放不新增发生记录。

## 4. 依据与分步验收

- 产品基准：SuccBI 4.20.116 的 [DataFlowNodeImpl](https://cnb.cool/wu2305/bi/-/blob/0b09a0845e3e4b63febefedfecd5c657037c5729/com.succez.bi/src/main/java/com/succez/dw/meta/impl/flow/DataFlowNodeImpl.java#L357) 以消费者解析原声明；[MetaUtils 测试](https://cnb.cool/wu2305/bi/-/blob/0b09a0845e3e4b63febefedfecd5c657037c5729/com.succez.bi/src/test/java/com/succez/metadata/service/MetaUtilsTest.java#L64) 固定 `$DATA:` 的项目 `data/tables` 根；[装载器](https://cnb.cool/wu2305/bi/-/blob/0b09a0845e3e4b63febefedfecd5c657037c5729/com.succez.bi/src/main/java/com/succez/dw/services/impl/DwServiceMeta.java#L469) 查完整资源路径，校验 DW_TABLE 类型。
- 已归档正例：[酒店日报消费者](https://github.com/wu2305/zysf-bi/blob/75081388dce4a20220f0ab79853b75a3bd5cc681/projects/DEV/data/tables/ads/酒店/酒店加工/日报/ads_htl_daily_dash_dly.tbl)（blob `44d117e9`）声明 `$DATA:/ads/酒店/ads_htl_daily_oper_fact_dly.tbl`，[目标定义](https://github.com/wu2305/zysf-bi/blob/75081388dce4a20220f0ab79853b75a3bd5cc681/projects/DEV/data/tables/ads/酒店/ads_htl_daily_oper_fact_dly.tbl)（blob `c48ac740`）位于同项目精确路径。仅为静态文件证据，不复制客户文件到测试，不声明在线行为。#68 的 Rust 负例尚未执行。
- 首片门禁（批准后）：从手写输入和目录清单推导预期，不读取扫描器结果生成 gold。消费者不变，声明 `$DATA:/b/orders.tbl`：仅 A 时确认缺 B；加 B 后只命中 B；删 A 仍命中 B；删 B 后缺失；恢复 B 后重绑。另从 A+B 直接删 B，确保 A 的同一物理表仍成立，但 A 的定义和字段不作 B 的证明。另验双槽同目标、只改目标版本、精确路径不可读、目录部分覆盖、外部绝对路径旁有本地同名诱饵。逐槽比较结论、目标版本与证据，断言未受影响槽不被重判。
- 周报静态对照：[DEV 酒店周报](https://github.com/wu2305/zysf-bi/blob/75081388dce4a20220f0ab79853b75a3bd5cc681/projects/DEV/data/tables/ads/%E9%85%92%E5%BA%97/ads_htl_daily_oper_fact_wk.tbl) 的 `calendar` 声明 `$DATA:/系统表/DW_DIM_DATE.tbl`。DEV 的精确定义包含周报使用的 `年月周` 和 `年月周结束日期`；`sysdata` 同名表缺少这两个字段，不能替代。同一归档版本的 52 处 ModelTable 路径声明中，45 处使用 `$DATA:/`，7 处使用属主相对路径。这是静态语法盘点，不是扫描器运行覆盖率。
- 直接命中不等于整条链已验证：手写夹具模拟周报经 `$DATA:/dwd/target.tbl` 指向目标，目标再声明 `../budget.tbl`。DEV 目录完整且目标存在时，第一跳为「已证实」；相对预算路径为「未支持/未验证」，保留原声明，不返回已确认的定义，也不把整条链标为已验证。仅移除完整目录中的目标时，第一跳为「已覆盖且确知不存在」，不使用其他作用域的同名表，也不对不可达的预算槽作缺失判断。恢复目标后第一跳重绑，预算路径仍未支持。
- 先验影子与全量 oracle；真实 redb/Grafeo 重开、面向用户的诊断/查询、存储迁移及语料性能不是本片通过条件。后续获批再用官方 runner 增验；不得把影子通过写成产品验收通过。

## 5. 审阅决策

推荐先做影子证明，不迁移现库。若要将证明接入正式图，由产品方另行批准：① 路径级逻辑模型节点与现有物理节点并存的 ID 与兼容策略；② 含混的旧 stem 是否、何时以及怎样面向查询消歧；③ 从冻结源重建新版本图库，旧库保留作回切，不混写两种身份。扩展别名语法或跨项目解析也另审。按 [规划规范](../governance/planning.md) 先批设计；若多 PR 实施，再另拟并批准计划。
