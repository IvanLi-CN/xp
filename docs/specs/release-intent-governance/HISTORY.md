# 发布意图治理演进历史

> 这里记录会影响 Agent 理解“为什么一步步变成现在这样”的关键演进。

## Decision Trace

- 采用 GitHub PR Issue events 截断到 merged event 的重放结果作为正常发布意图。
- 采用显式 Manual Backfill 输入修复历史发布，不修改历史 PR 标签，不创建自有记录。
- 发布 readiness 从单一 `ci` 扩展为目标 SHA 的 `ci`、`fixture-policy`、`xray-e2e` 三条 main push workflow。
- Release 构建从单 Job 串行编译演进为 reusable workflow 的架构矩阵；readiness 已证明
  的验证不再重复执行，并增加无发布副作用的固定 SHA 性能验收入口。

## Key Reasons / Replacements

- 当前 PR labels 会在合并后变化，不能作为历史发布决定的稳定来源。
- #267 曾因 `type:skip` 被跳过，纠正发布必须锁定其合并提交与 `3.33.0` expected version。
- CI 性能样本的缓存命名空间含 workflow attempt，部分重跑（`gh run rerun --failed`）无法为
  warm 恢复 cold 缓存；assert 因此先拒绝跨 attempt 的样本，再在单 attempt 样本内先校验回执，
  而不是把它报成时长上限超限。

## References

- `./SPEC.md`
- `./IMPLEMENTATION.md`
