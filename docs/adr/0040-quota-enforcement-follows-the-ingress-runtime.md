# ADR 0040：配额用量与封禁绑定 Ingress Runtime 的 Traffic Source

- Status: accepted

## 背景

ADR 0039 让 `xp-proxy` 通过 control socket 报告 per-membership 累计流量，但明确把 quota
计量与封禁过滤留给后续变更（#531）。旧实现只连接 Xray stats，因此 `xp-proxy` 节点的用量
永不增长、封禁永不触发；native Proxy Snapshot 也从不消费 `quota_banned`。

## 决定

- 每轮 quota tick 从当前 **Ingress Runtime** 解析一次 **Traffic Source** 并复用：Xray 走
  gRPC stats，`xp-proxy` 走 control socket `TrafficStats`。不跨源回退，避免两条计数器链被
  拼成一条序列。
- 只采样该源结构上可服务的 **Membership**；缺失计数器不得按零应用。源级不可用时不推进
  `used_bytes` / `last_seen_at`，但周期滚动、日额度与自动解封继续执行。
- **Quota Ban** 仍然是节点本地状态。封禁通过一次 full reconcile 收敛：
  - Xray 用 `alter_inbound` 快速通道作为延迟优化；
  - native 把 `quota_banned` membership 从 Proxy Snapshot 的 `memberships` 与 `users` 中
    省略，形成 **Effective Membership**。
- `xp-proxy` 在 snapshot 声明 membership 时按 `(user_id, endpoint_id)` 授权；uuid 有效但不
  属于 active membership 集合的连接被拒绝。没有 membership 身份的旧 snapshot 保持 uuid-only。
  协议保持 v2，不新增 capability。
- 计数器链在 runtime 切换时允许 reset：计数值回退只重置 baseline，`used_bytes` 单调不减；
  切换至多丢失一个采样间隔，不引入 per-source baseline 或 source epoch。
- online IP 仍是 Xray 专属能力；不可用时只标记并冻结分钟水位，不伪造零分钟。

## 考虑过的备选

- **继续只依赖 Xray stats，在 native 节点常驻 Xray stats 端口。** 拒绝：违反节点级互斥
  runtime（ADR 0035），并让 Xray 进程成为 native 的隐藏依赖。
- **quota 直接调用 `xp-proxy` 的控制面命令下发封禁。** 拒绝：会形成第二条 desired-state
  通道，绕过 reconcile 的幂等与故障恢复；snapshot 已经是唯一权威。
- **只过滤 `memberships`、不改变 native 授权。** 拒绝：uuid-only 授权无法表达逐 endpoint
  封禁，且与 **Effective Membership** 的领域定义冲突。
- **per-source baseline 保证切换严格连续。** 拒绝：旧源在切换后不再产生读数，额外状态
  只能避免重复计费，无法恢复切换间隔内的增量。
- **为 membership admission 新增 capability。** 拒绝：旧 proxy + 新 XP 仍靠 `users` 过滤
  正确工作；新 proxy + 旧 XP 靠空 membership 回退。当前语义不需要协商。

## 后果

- 两种 runtime 共享同一套 quota 语义，analytics 与 quota 读取同一份累计值。
- 旧 `xp-proxy`（无 `traffic_stats_v1`）在 quota 侧记为 `unsupported`：停止计量与封禁决策，
  但数据面继续服务；升级后自动恢复。
- native 节点的 Inbound IP Usage 在补齐 online IP 能力前保持 warning + 冻结窗口。
- 封禁只拒绝新连接；既有会话自然结束。
