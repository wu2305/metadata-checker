# CNB → GitHub：main 定时补同步

状态：draft（Claude 审阅；不启用流水线、不触发同步）。

保留现有 CNB main push、手动 outbound API 的入口及 GitHub→CNB 的分支、现有 cron 和 web/API。将 outbound 改为仅发布 refs/heads/main 的普通快进推送。现有脚本的全 heads/tags force/prune 不适用于公开目标。首片不推标签：没有确认哪个 release 标签可对外发布，宽泛标签也可指向未公开的提交。旧镜像分支/标签不删；是否清理由仓库负责人另行批准。

拟议补丁（仅在此文档呈现，先评审）：
1. .cnb.yml 的 github-mirror-push stage 改名为 mirror public main to github。为现有 main 下的 "crontab: */30 * * * *" 增加第二个流水线锚点 *github_mirror_push_ci（保留第一项 *github_sync_from_ci）。main.push 与 outbound API 已调用该锚点，不改其他分支。官方 CNB 定时文档：https://docs.cnb.cool/zh/build/crontab.html ；Asia/Shanghai、明确 main 分支、30 分钟高于平台最小间隔。
2. scripts/sync-to-github.sh 保留既有凭据来源与缺 token skip，不更改密钥仓库/权限；更新脚本头说明。删除“fetch 全部 heads/tags”及其后的本地清理、force/prune push，替换成下面四行：
```bash
git fetch --no-tags origin refs/heads/main
echo "==> git push $REMOTE_NAME (refs/heads/main only)"
git -c "remote.$REMOTE_NAME.mirror=false" push --no-follow-tags --recurse-submodules=no "$REMOTE_NAME" FETCH_HEAD:refs/heads/main
echo "GITHUB_SYNC_DONE: 已同步公开 main"
```
脚本遇到目标不是源 main 的祖先时，普通 Git push 应明确失败；不强推、不自动合并/回退。若重叠运行旧事件遇到目标已更新，也按正常拒绝/后续 catch-up 处理；不需要并发锁来维持快进安全。推 main 之前仍须审查 main 所含历史，不是秘密扫描器。定时任务读取外部 imports/密钥仓库权限尚未在官方 runner 点验，不自动扩大组织授权；无 token 的退出是 skipped，不是“已同步”。如平台不允许，保留 main push，另审最小授权或外部调度。

验收：使用仅本地临时 bare origin 和 destination，不填真实 token、禁止网络。固定两边同根历史：源 main 前进，有额外验证分支、隔离分支、标签；目标有独有分支/标签。第一次 push 只使目标 main 到源；第二次不改变任何目标 refs；故意让目标 main 独立前进后，脚本非零且远端 main 不被覆盖。至少一次测试强制 push.followTags=true 并创建从 main 可达的注释标签，仍不发布。定时和 push 都共用此脚本，静态校验反向任务定义未变；PR 本身不得测试实际远端镜像。

审批：AGENTS / planning.md 对 CI 契约变更需要 approved spec。文档可先供 Claude 审阅；本文不授权生效、删除旧公开 refs、启用调度跨仓权限或迁移 token。

## 本次离线结果

用两个临时 bare 仓库运行了上方 fetch/push 主路径：首次只更新 main，目标独有分支和标签不变；开启 `push.followTags` 仍未推出注释标签；重复运行无变化；分叉后报告 non-fast-forward，远端所有 refs 保持原值。未运行现有凭据脚本、CNB cron 或真实 GitHub 镜像。

## 给 Claude 的评审问题

1. main 是否是唯一可自动公开的 ref？未来的发布标签应独立审批，且要求标签指向批准公开的提交。
2. 是否接受 main fast-forward-only？分叉时报告失败，由负责人决定如何对齐；不自动 force、删除或从回流分支合并。
3. 审核 [CNB 文件引用权限](https://docs.cnb.cool/zh/build/file-reference.html) 和 [定时任务身份与范围](https://docs.cnb.cool/zh/build/crontab.html)：确认现有密钥文件对 cron 的 slug/event/branch 规则。不要从 main.push 能读取推断 cron 能读取；不要打开全组织跨仓访问作为默认解决办法。
4. 建议同步失败次序测试：定时漏跑补齐、主分支推进与定时任务重叠、反向任务仍只写隔离命名空间。若 token 缺失，应显式区分跳过与镜像成功；首个真实调度观察目标提交与日志，无权时先不启用定时。
