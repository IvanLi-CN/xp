# 节点配额计量与跨运行时封禁

> 当前有效规范以本文为准；实现覆盖见 [IMPLEMENTATION.md](./IMPLEMENTATION.md)，演进记录见
> [HISTORY.md](./HISTORY.md)。

## Related ADRs

- [ADR 0039](../../adr/0039-membership-traffic-counters-over-control-socket.md)
- [ADR 0040](../../adr/0040-quota-enforcement-follows-the-ingress-runtime.md)

## 背景 / 问题陈述

- 节点共享配额只能从数据面的累计计数器求增量。Xray runtime 通过 gRPC stats 提供，
  `xp-proxy` runtime 通过 control socket 的 `TrafficStats` 提供。
- 历史实现只连接 Xray stats：`xp-proxy` 节点上整轮 quota tick 在连接失败后返回，用量不增长、
  不封禁、不告警；Inbound IP Usage 也因读取失败把“采不到”记成“0 IP”。
- 封禁集合只参与 Xray desired state。native Proxy Snapshot 从不消费 `quota_banned`，
  因此即使用量正确，native 数据面也不会拒绝已封禁的 **Membership**。
- 用户在同一节点可有多个 endpoint **Membership**；native 授权必须按
  `(user_id, endpoint_id)` 判定，不能只凭 UUID。

## 目标 / 非目标

### Goals

- 两种 **Ingress Runtime** 上，用量随真实流量增长，超配额触发 **Quota Ban** 与
  `quota_banned_membership` 告警。
- 计数器不可读时不产生虚假增量，也不产生虚假的“零 IP 分钟”。
- 封禁在新数据面立即生效，且不依赖 Xray 进程存在。
- 周期滚动与自动解封不依赖计数器可读性。

### Non-goals

- SS2022 在 native runtime 上是否可服务（#527）。
- Analytics 对“源结构性不可服务”的 membership 的假零修正（#532）。
- `xp-proxy` 的 online IP 采集能力。
- 逐分钟 IP 可用性位图、per-source 计数器 baseline、quota 专属 UI/告警。
- 分配算法、优先级、carry、replay 与告警规则本身。

## 需求（Requirements）

### MUST

- **REQ-SOURCE:** quota tick 每轮从当前 **Ingress Runtime** 解析一次 **Traffic Source**，并从
  该源的累计计数器求增量。Xray 走 gRPC stats，`xp-proxy` 走 control socket 的
  `TrafficStats`；一轮内不得混用两条计数器链，也不得在源不可用时回退到另一条链。
- **REQ-DOMAIN:** 只对当前源结构上可服务的 **Membership** 采样。`xp-proxy` 只服务 native
  VLESS/XHTTP listener；其余 membership 不采样、不写零，也不推进 `last_seen_at`。
- **REQ-MISSING:** 缺失计数器不等于零。源级 `unavailable` / `unsupported` 时整轮不推进用量；
  Xray 单个 membership 读取失败时只跳过该 membership；任何缺失项都不得以 `0` 调用
  `apply_membership_usage_sample`。
- **REQ-CYCLE:** 用量推进与周期推进解耦。即使本轮采样不可用，周期滚动、日额度重算、policy
  reconcile 与自动解封仍必须基于持久化 `used_bytes` 继续执行；跨周期解封不得等待采样恢复。
  周期切换必须把所有本地 **Membership** 的 `used_bytes` 归零并更新 cycle 字段；没有 fresh
  sample 的成员不得把上一周期用量计入新周期的首个 `delta`。
- **REQ-BAN-LOCAL:** 超限时写入节点本地 **Quota Ban**，并触发一次 full reconcile。封禁按
  user-node 粒度作用于该用户在本节点的所有 **Membership**，包括当前源不可服务的成员；
  封禁状态不进入 Raft。
- **REQ-BAN-XRAY:** Xray runtime 继续用 `alter_inbound` + `RemoveUserOperation` 下发封禁；
  失败时 reconcile 的 desired state 必须仍然收敛。
- **REQ-BAN-NATIVE:** native 数据面的封禁唯一表达是从 Proxy Snapshot 的 `memberships` 与
  `users` 中省略该 **Membership**。`xp-proxy` 在接受连接时必须校验
  `(user_id, endpoint_id)` 属于 active snapshot 的 membership 集合；uuid 有效但 membership
  不在集合内必须拒绝。新连接在下一次 reconcile 激活后立即拒绝，既有会话允许自然结束。
- **REQ-ADMISSION-COMPAT:** 没有 `memberships` 的旧 XP snapshot 保持 uuid-only 授权；有
  membership 身份时以 membership 集合为授权集合。协议保持 v2，不新增 capability。
- **REQ-IP-USAGE:** online IP 是 Xray 专属能力。native runtime 或 Xray online stats 不可读时，
  必须置 `online_stats_unavailable=true`，不得推进 `latest_minute`，也不得写入零 IP 分钟。
  恢复后的下一次成功采样按真实分钟差跨过缺口。
- **REQ-VISIBILITY:** 采样可用性复用 Traffic analytics 的 **Sampling State**；本轮不新增
  quota 专属状态 API、UI 或告警类型。
- **REQ-COMPAT:** 旧 `xp-proxy`（无 `traffic_stats_v1`）按 `unsupported` 降级：停止计量与
  封禁决策，但不得阻断数据面或伪造零用量。

### SHOULD

- quota tick 的采样集合与 Proxy Snapshot 的 listener/membership 判定共用同一函数，避免两个
  组件对“该源能服务什么”产生分歧。
- 真实的 runtime 切换验收必须覆盖：切换到 `xp-proxy` 后既有 **Quota Ban** 立即生效、
  用量继续增长、切回 Xray 后计数器 reset 不导致重复计费。

## 功能与行为规格

### 一轮 quota tick

1. 解析 **Ingress Runtime**；状态文件不可读时记录 `unsupported` 并结束本轮。
2. 从本地状态构造该源可服务的 **Membership** 快照。
3. 读取一次 **Traffic Sample**：
   - `active`：对每个有计数器的 membership 求增量并累计 `used_bytes`，更新 `last_seen_at`；
   - `unavailable` / `unsupported`：不更新 `used_bytes` / `last_seen_at`；
   - 部分 membership 缺失：只更新有计数器的成员。
4. 基于持久化用量执行周期/日额度/封禁判定，生成 remove 操作。
5. 写回 **Quota Ban** 变化并 `request_full`。
6. 仅当源为 Xray 且存在 remove 操作时，尝试 `alter_inbound` 快速通道；失败不回滚本地封禁。

### runtime 切换

- Xray → native：计数器从零链开始。计数值回退只重置 baseline，`used_bytes` 单调不减；
  切换瞬间至多丢失一个采样间隔。
- 既有 **Quota Ban** 在下一次 native snapshot 发布时通过 **Effective Membership** 生效，
  与切换前状态无关。
- native → Xray：Xray 计数器重新开始；同样的 reset 语义适用。

### IP usage

| 场景                            | `online_stats_unavailable` | `latest_minute`  |
| ------------------------------- | -------------------------- | ---------------- |
| 源可用且读取成功                | false                      | 推进到当前分钟   |
| 源可用但 online stats 缺失/错误 | true                       | 保持不变         |
| native runtime                  | true                       | 保持不变         |
| 恢复后首次成功                  | false                      | 按真实分钟差推进 |

窗口终点停在上次成功采样的分钟，UI 通过 warning 表达“未采样”，而不是把缺口画成零。

## Verification

- **VER-SOURCE:** `native_runtime_samples_usage_and_bans_from_the_control_socket` 覆盖
  control socket 增量、二次采样只计 delta、超限封禁与 full reconcile。
- **VER-MISSING:** `unavailable_native_source_does_not_advance_usage_or_ip_minute` 覆盖
  `used_bytes` / `last_seen_at` 不前进，以及 IP 分钟水位不前进。
- **VER-CYCLE:** `cycle_rollover_unbans_without_a_readable_counter_source` 与
  `cycle_rollover_does_not_charge_previous_cycle_usage_of_an_unserved_membership` 覆盖采样
  不可用及非 served membership 的跨周期自动解封与归零。
- **VER-BAN:** `reconcile::effective::tests::drops_quota_banned_pairs_only` 与
  `store_filter_drops_quota_banned_pair` 覆盖 native 快照过滤（含启动发布）；
  `admission_requires_an_active_membership`、`legacy_snapshot_keeps_uuid_only_admission`、
  `activation_drops_admission_for_removed_memberships_only` 与
  `vless_listener_rejects_a_banned_membership_before_dialing` 覆盖 native 授权边界。
- **VER-IP:** `unavailable_minute_keeps_the_last_sampled_watermark`、quota tick 的
  `missing_online_ip_list_with_nonzero_online_count_marks_ip_usage_unavailable` 与
  `native_node_without_a_served_membership_still_marks_online_stats_unavailable` 覆盖缺口
  与 native 无 served membership 的不可用状态。
- **VER-SWITCH:** host-managed 节点按 [IMPLEMENTATION.md](./IMPLEMENTATION.md) 的切换清单
  验证封禁跨 runtime 生效。

## Acceptance Criteria

- `xp-proxy` 节点：用量随真实流量增长；超配额写入 **Quota Ban** 并触发告警。
- 封禁后 native VLESS 立即拒绝该 **Membership** 的新连接，不依赖 Xray 恢复；同一用户的
  其他有效 membership 不受影响。
- 计数器不可读的轮次不产生用量增量，也不产生“零 IP 分钟”。
- 切换 runtime 后既有 **Quota Ban** 立即在新数据面生效。
- 旧 `xp-proxy` 或不可读源只降级计量，不阻断入口流量。

## Risks

- 源切换会丢失至多一个采样间隔的增量；`used_bytes` 只可能少计，不会重复计费。
- native 节点上的 Inbound IP Usage 在补齐 online IP 能力前没有数据；warning 必须可解释。
- 旧 proxy 与旧 XP 的组合依赖 legacy 回退；升级后首次发布 snapshot 即收敛。

## References

- [Quota policy](../quota-policy-node-ratio-editor/SPEC.md)
- [Traffic analytics](../node-user-traffic-analytics/SPEC.md)
- [Inbound IP usage](../node-user-inbound-ip-usage/SPEC.md)
- [Native VLESS XHTTP](../native-vless-xhttp-proxy/SPEC.md)
