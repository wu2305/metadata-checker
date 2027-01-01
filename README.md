# metadata-checker

低代码平台 SuperPage 元数据解析与血缘分析工具，使用 Rust 编写。它把页面、数据表、数据流、报表、看板、门户和脚本连接成一张跨文件图，用于追溯值来源和查找受影响的对象。

**[项目 Wiki](docs/knowledge/README.md)** · [文档与里程碑](docs/README.md) · [协作规范](docs/governance/workflow.md)

## Wiki

| 页面 | 内容 |
|---|---|
| [1. 项目概览与架构](docs/knowledge/01-overview-architecture.md) | 系统边界、架构图和模块地图 |
| [2. 扫描与血缘流水线](docs/knowledge/02-scanner-lineage.md) | 支持的文件、解析流程、节点与边类型 |
| [3. 存储与候选代次生命周期](docs/knowledge/03-storage-generations.md) | redb、Grafeo、原子发布与已知缺陷 |
| [4. CLI 与运行时查询](docs/knowledge/04-cli-runtime-query.md) | 完整命令参考、GQL、stdio 与远端会话 |
| [5. 验证与故障矩阵测试](docs/knowledge/05-verification-testing.md) | 测试套件、故障注入和 CI |

## 快速开始

需要 Rust 1.100 或更高版本（Rust 2024 Edition）。

```bash
cargo build --release

# 解析单个页面或表
./target/release/metadata-checker page.spg
./target/release/metadata-checker orders.tbl --human

# 构建默认 redb 图：/path/to/project/.metadata-checker.graphdb
./target/release/metadata-checker --project-dir /path/to/project \
  --project-ref my_project --build-graph

# 定位对象并查看关系
./target/release/metadata-checker --project-dir /path/to/project \
  --project-ref my_project --find orders
./target/release/metadata-checker --project-dir /path/to/project \
  --project-ref my_project --relations "page:app/order.spg"

# 构建 Grafeo 图并执行只读 GQL
./target/release/metadata-checker --project-dir /path/to/project \
  --project-ref my_project --graph-db-path /tmp/my_project.grafeo --build-graph
./target/release/metadata-checker --graph-db-path /tmp/my_project.grafeo \
  --project-ref my_project \
  --gql "MATCH (u:Node)-[:UiToTable]->(m:Node) RETURN u.id, m.id"
```

## 支持的输入

| 文件 | 用途 |
|---|---|
| `.spg` | SuperPage 页面 |
| `.tbl` | 数据表与数据流 |
| `.rpt`、`.dash` | 报表与看板 |
| `.tpg`、`.mpg` | PC 与移动门户 |
| `*.action.ts`、`custom.ts` | 后端与前端脚本的调用关系，需要 `--project-ref` |

## 测试

```bash
cargo fmt --check
cargo test
```
