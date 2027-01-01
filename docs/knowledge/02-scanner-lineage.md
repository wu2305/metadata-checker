# 2. 扫描与血缘流水线

← [1. 项目概览与架构](01-overview-architecture.md) · [Wiki 目录](README.md) · [3. 存储与候选代次](03-storage-generations.md) →

> 分析基线：`main` @ `3a842b012d5eb43c22dae1f276b87913ae010256`。本页描述当前实现，扫描语义版本 `SCANNER_SEMANTICS_VERSION` 为 `17`（`src/scanner/indexer.rs:77`）。

## 2.1 支持的文件类型

`ProjectIndexer` 递归读取项目目录，同一目录内按路径排序。扩展名区分大小写，定义在 `SCANNED_EXTENSIONS`（`src/scanner/indexer.rs:80`）。

| 文件 | 提取内容 | 解析与写图模块 |
|---|---|---|
| `.spg` | SuperPage 组件树、表达式、动作、页面参数、数据源和跨页引用 | `src/superpage/`、`src/scanner/spg.rs` |
| `.tbl` | 表字段、数据库表、过滤与计算逻辑，以及 DataFlow 加工步骤 | `src/scanner/tbl.rs`、`src/ui_sources/flow.rs`、`src/scanner/flow.rs` |
| `.rpt` | 报表的工作表、单元格公式、组件、表达式及其使用的表和字段 | `src/ui_sources/page.rs`、`src/scanner/ui.rs` |
| `.dash` | 看板组件、数据项、表达式、跳转及其使用的表和字段 | `src/ui_sources/page.rs`、`src/scanner/ui.rs` |
| `.tpg` / `.mpg` | PC 门户和移动门户菜单列出的页面，表示页面已发布到对应终端 | `src/ui_sources/portal.rs`、`src/scanner/ui.rs` |
| `*.action.ts` | 后端 Nashorn 脚本的导入、导出函数名及其调用关系 | `src/scripts/source.rs`、`src/scripts/links.rs`、`src/scanner/script.rs` |
| `custom.ts` | 前端脚本绑定到页面的函数 | `src/scripts/source.rs`、`src/scripts/links.rs`、`src/scanner/script.rs` |

脚本只有在绑定项目（CLI 传 `--project-ref`）的扫描中才会读取。`ProjectIndexer::discover_files()` 只返回上表前六种扩展名；绑定扫描调用内部的 `discover_sources(project_dir, true)` 才会加入脚本。编译产物 `*.action` 和 `custom.js` 不单独建节点。

**问：图里没有 `Script` 节点，是否说明项目没有脚本？答：不一定。** 可能是未绑定项目的扫描，或使用了旧扫描语义；而且即使有脚本节点，工具也只记录调用关系，不分析函数体和副作用。

## 2.2 流水线

```mermaid
flowchart TD
    A["CLI --build-graph"] --> B["scanner::scan_project_with_report(_for_project)"]
    B --> C{"绑定的 Grafeo 图且快照未变？"}
    C -- "是" --> N["返回未变更报告"]
    C -- "否" --> D["递归发现文件并按路径排序"]
    D --> E["比较内容指纹，得到新增、变更、删除文件"]
    E --> F["把引用者与看板、报表、门户加入重解析"]
    F --> G["按文件类型解析，记录解析失败"]
    G --> H["解析页面、表字段和脚本引用"]
    H --> I{"绑定项目？"}
    I -- "是" --> J["每个文件生成贡献账本"]
    J --> K["检查不变式，由全部账本重建图"]
    I -- "否" --> L["删除脏文件旧内容并增量重写"]
    K --> M["持久化图、文件状态与诊断"]
    L --> M
    M --> P["Grafeo 发布候选代次；redb 已在事务中提交"]
    P --> Q["ScanReport 与合并后的诊断"]
```

### 变更检测

`ProjectIndexer::diff_file_states()` 读取每个已发现文件，判断是否重解析只看 `FileState.file_hash`，不按 mtime 判定；`mtime` 和 `size` 仍会记录。指纹是根目录末段名称与文件内容的 `XxHash64`，并带扫描语义版本前缀（`content_fingerprint`）。因此升级扫描语义版本后，旧文件会重新解析。已不存在的文件进入删除列表。

绑定项目的扫描如果一个元数据文件都没找到、而图中已有文件记录，会以 `GRAPH_PROJECT_EMPTY` 中止并保留原图，避免目录写错或未挂载时清空整张图。

### 引用者重解析

被引用文件出现、消失或改变时，`extend_dirty_with_referrers()` 会把未改动的引用者及其上层引用者加入待解析列表。本轮只要有文件变化，`extend_dirty_with_ui_documents()` 还会把全部看板、报表和门户加入重解析，因为它们依赖表中的列名映射和目标页面是否存在。

### 解析与坏文件

`ProjectIndexer::parse_dirty_files_with_failures()` 按扩展名分发：

- `.spg` 解析为 JSON。绑定项目时，JSON 损坏只记录为该文件的解析失败；未绑定项目时直接返回错误。
- `.tbl` 要求严格 UTF-8 和对象类型的根节点，不做有损解码。
- `.rpt`、`.dash`、`.tpg`、`.mpg` 由 `ui_sources::parse()` 在项目上下文中解析。
- 脚本由 `ScriptFile::new()` 提取名称。

绑定项目时，`read_contributions()` 区分文件内容问题和扫描器自身错误：文件内容有问题会跳过该文件并记诊断，原有的成功账本得以保留；扫描器自身错误会中止扫描。跳过坏文件的那一代不会在 manifest 中写入 `source_files_digest`，因为文件状态不能证明该代覆盖了全部输入。

### 引用解析

- **页面引用**：`src/scanner/utils.rs` 的 `resolve_reference_target()` 处理 `$TAPP:/X`（当前应用目录）、`$APP:/X`（`<root>/app/`）、`$ANA:/X`（`<root>/ana/`）、`$DATA:/X`（`<root>/data/tables/`）以及相对当前文件目录的路径。项目扫描中，`resolve_reference_path_in()` 还要求目标页面存在；不存在的目标记诊断，不为它创建页面节点。
- **报表与看板**：`src/ui_sources/page.rs` 先登记页面内全部可引用名称，再逐条解析表达式，因此前向引用也能解析。表达式写的是物理列名 `dbfield`，需通过被引用的 `.tbl` 对应到图中的字段。无法确定的引用进入 `UiDocument::unresolved`，不猜测目标。
- **数据流**：`src/ui_sources/flow.rs` 按每个步骤保存的 `inputField`、`exp`、`inputNode` 回溯输出列来源，回溯不到的记入 `FlowLogic::unresolved`。`src/scanner/flow.rs` 为每个加工步骤写一个 `Step`，为每条过滤、关联、公式写一个 `Condition`，并用 `DerivesFrom` 连接输出列与最初来源。
- **脚本**：`src/scripts/links.rs` 只为能确定的调用建边，不确定的记诊断。

绑定项目时，`ledger_from_parsed_content()` 先把单个文件写入临时图 `StrictFileGraph`，再形成该文件的 `FileContributionLedger`。`graph_invariants::check_ledgers()` 检查账本后，`ownership::rebuild_graph_from_ledgers()` 从全部账本重新派生整张图。多个来源定义冲突时生成 `OwnershipConflict` 诊断。绑定项目的表使用文件路径作为身份，未绑定的旧 redb 图可使用名称（`table_identity`）。

## 2.3 节点类型

`NodeType` 定义在 `src/graph.rs:11`，完整契约在 `src/graph_schema.rs`，可用 `metadata-checker --graph-schema` 导出。

| 节点 | 含义 | ID 形式 |
|---|---|---|
| `Page` | SuperPage 页面 | `page:<项目相对路径>` |
| `Ui` | 看板、报表或门户 | `ui:<项目相对路径>` |
| `Component` | 页面、看板或报表中的组件，包括报表工作表 | `comp:<路径>|<组件 id>` |
| `Model` | 表文件、页面内数据源或数据库表 | `model:<.tbl 路径>`、`model:<页面>|<数据源>`、`model:db:<数据源>/<schema>.<表>` |
| `Field` | 表字段，以及页面参数、用户属性、系统变量 | `field:...`、`param:...`、`user:...`、`system:...` |
| `Action` | 组件上配置的动作 | `action:<路径>|<组件 id>|<动作 id>` |
| `Condition` | 有语义角色的表达式、单元格公式、过滤条件 | `cond:...` |
| `Script` | 后端 `*.action.ts` 或前端 `custom.ts` | `script:<项目相对路径>` |
| `Step` | 数据流中的一个加工步骤 | `step:<.tbl 路径>|<步骤 id>` |

`Node` 包含 `id`、`node_type`、`path`、`name`、`meta` 和 `origin_file`。`Edge` 包含 `from`、`to`、`edge_type`、`field_path`、`meta` 和 `origin_file`；全部字段相同才是同一条事实。`origin_file` 记录产生该事实的源文件。

## 2.4 边类型

除 `SetsParam` 外，下表中的边在 `src/graph_schema.rs` 中均为 `emitted: true`。脚本相关边只在绑定项目的扫描中出现。

| 边 | 方向与含义 |
|---|---|
| `Contains` | 结构包含：页面到组件、组件到子组件、模型到字段、数据流到步骤 |
| `UiToTable` | 看板或报表 `Ui` 到它使用的表，或页面内定义的数据流 |
| `Reads` | 组件表达式读取模型字段；报表和看板也会汇总组件到字段的读取 |
| `Writes` | 组件通过 `submitField` 写入模型字段 |
| `FieldWrite` | 字段级关系，与同一动作的模型级关系并列；`meta.operation` 区分 `Writes`、`ActionWrites`、`ActionValidates`、`ActionLoadsData`，所以不一定是写入 |
| `Triggers` | 组件到它拥有的动作 |
| `ActionWrites` | 动作写入模型，例如提交、新增、更新、删除数据 |
| `ActionReads` | 动作读取模型或字段，用作查询输入或参数值 |
| `ActionNavigates` | 链接动作打开另一个页面 |
| `ActionSetsParam` | 动作设置页面参数，或把执行结果存入参数 |
| `ActionControlsComponent` | 动作打开或关闭对话框、显示或隐藏组件、设置组件属性或值 |
| `ActionValidates` | `validateData` 动作校验模型字段 |
| `ActionLoadsData` | `loadData` / `resetData` 类动作加载或重置模型或组件 |
| `EmbedsPage` | 组件嵌入另一个页面，属于页面组合而非用户跳转 |
| `OpensPage` | 门户在菜单中列出页面；页面内部的跳转使用 `ActionNavigates` |
| `PassesParam` | 链接动作向目标页面传参，或页面向所读取的表、数据流传参 |
| `SetsParam` | **当前扫描器不写入**；参数赋值用 `ActionSetsParam`，参数传递用 `PassesParam` |
| `DependsOn` | `meta.operation` 为 `DependsOn` 时表示表达式依赖上游符号；为 `Conditions` 时由 `Condition` 指向其所属对象 |
| `DataflowInput` | 数据流模型到它的输入模型；也表示页面数据源到表的绑定 |
| `DataflowOutput` | 上一条页面绑定的反向边：物理表指向绑定它的页面局部模型 |
| `OutputsTo` | 表文件通过 `dbTableName` 指向保存其数据的数据库表 |
| `FieldAlias` | 页面数据源的列到背后表文件的同一列 |
| `DataflowInternal` | 数据流步骤到它的输入：同流程的另一个步骤、表文件或数据库表 |
| `DerivesFrom` | 数据流输出列到最初来源，跳过中间步骤 |
| `DimensionTable` | 列到其取值所对应的维表 |
| `ExecutesScript` | 页面的 `script` 动作到绑定该页面的前端 `custom.ts` |
| `LinksScript` | `webAPI` 动作、数据流 `Script` 步骤或脚本导入到后端脚本 |

缺少某条边不一定表示业务上不存在该关系。每种边的 `absent_when` 说明写在 `--graph-schema` 的输出中。

## 2.5 一条血缘的方向示例

许多血缘边从使用方指向来源，分析影响范围时要反向遍历。下图省略了中间的 `Step` 和 `Condition`。

```mermaid
flowchart LR
    Portal["Ui 门户 .tpg"] -- "OpensPage" --> Page["Page 页面 .spg"]
    Report["Ui 报表 .rpt"] -- "UiToTable" --> Flow["Model 数据流 .tbl"]
    Comp["Component 报表组件"] -- "Reads" --> FlowField["Field 数据流输出列"]
    Report -- "Contains" --> Comp
    FlowField -- "DerivesFrom" --> SrcField["Field 源表字段"]
    Flow -- "DataflowInput" --> Src["Model 源表 .tbl"]
    Src -- "Contains" --> SrcField
    Src -- "OutputsTo" --> DB["Model 数据库表"]
```

## 已批准计划

无。

## 已知缺陷

- 脚本函数体不在分析范围内。
- 使用层面的前后对比（从日报改版定位受影响组件、公式与字段）是未排期提案 [#69](https://cnb.cool/wu2305/metadata-checker/-/issues/69)，[#70](https://cnb.cool/wu2305/metadata-checker/-/issues/70) 的自动发现研究依赖它；两者都不是当前扫描器的功能。

## 历史状态

无。早期文档称脚本、`OpensPage` 或 `DataflowInternal` 不会写入，这与当前 `src/graph_schema.rs` 不符。
