# CNB → GitHub：开发分支定时补同步

状态：approved。仓库负责人确认全部开发分支同步至 GitHub，供 Claude 跟进评审。

## 契约

- CNB 为源。保留 main push 和现有手动出站入口，新增每 30 分钟的出站补同步。未合并分支无需等待 main 有新提交。
- 发布当前 CNB 的全部开发分支；不发布 GitHub 回流的保留引用 `github-sync` / `github-sync/*`。不发布标签，不删除 GitHub 上任何引用，不允许非快进覆盖。GitHub → CNB 保持原配置。
- 公开镜像的分支及其 Git 历史可被任何人查看。测试分支也不得提交客户元数据或凭据。
- 缺少密钥、目标分支分叉或推送失败时明确报错；不以成功退出掩盖失败。各分支可独立快进；同批中有分叉则整次任务报告失败，由负责人处理分叉。
- 继续复用现有凭据导入；不改变组织、仓库或密钥权限。定时身份与规则见 [CNB 定时任务](https://docs.cnb.cool/zh/build/crontab.html) 和 [文件引用](https://docs.cnb.cool/zh/build/file-reference.html)。

## 验收

离线用临时裸仓库运行真实脚本入口：开发分支更新；回流和标签未发布；GitHub 独有引用不删除；重跑幂等；GitHub 分叉未覆盖。接着核对真实 main 构建和第一次 CNB 定时任务的推送结果。只能用确切提交和出站日志确认同期同步。
