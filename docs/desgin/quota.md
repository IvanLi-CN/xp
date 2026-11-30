# xp · 配额与周期重置

> 当前实现合同以 [node-quota-enforcement](../specs/node-quota-enforcement/SPEC.md) 为准；
> 本文记录设计口径与取舍。

## 1. 配额口径

- 统计口径：**双向合计**，`used_bytes = uplink_bytes + downlink_bytes`。
- 共享节点配额先扣除 buffer，再按优先级和权重分配；P1/P2 有日额度与 carry，P3 只消费溢出。
- 误差来自采样间隔、并发连接尾部和封禁到断链的延迟；不使用固定字节阈值判定。

## 2. 周期（Cycle）定义

每个 **Membership** 有一个当前周期窗口：

- `cycle_start_at`：周期起点（含）
- `cycle_end_at`：周期终点（不含），等于下一周期起点

周期参数来源（按节点/用户配置）：

- 时区：节点固定 offset 或本地时区
- `cycle_day_of_month`：每月 X 日（1–31）

规则：

1. 周期起点是 **每月 X 日 00:00**（按对应时区）。
2. 若当月不存在 X 日，则周期起点为 **当月最后一天 00:00**。
3. 周期终点为下一周期起点。

## 3. 本地持久化状态（不进 Raft）

每个节点只维护“属于本节点”的 **Membership** 用量状态：

- `membership_key`
- `cycle_start_at` / `cycle_end_at`
- `used_bytes`
- `last_uplink_total` / `last_downlink_total`：上次成功读取的累计值
- `last_seen_at`：最后一次成功读取计数器的时间
- `quota_banned` / `quota_banned_at`：节点本地 **Quota Ban**

> 数据面的计数器是累计值。`xp` 用“当前值 - 上次值”求增量并累计到 `used_bytes`。

## 4. 用量采样

### 4.1 来源

每轮 quota tick 从当前 **Ingress Runtime** 解析一次 **Traffic Source** 并复用：

- Xray：gRPC stats。
- `xp-proxy`：control socket 的 `TrafficStats`。

只采样该源结构上可服务的 **Membership**，不跨源回退。运行时切换会开启一条新的计数器链。

### 4.2 增量计算

对单个 membership：

1. 拉取 `(uplink_total, downlink_total)`。
2. 若任一累计值回退（进程重启或 runtime 切换），只重置 baseline，本轮增量按 0 计，不倒扣。
3. `used_bytes += delta_up + delta_down`。
4. 某 membership 没有可读计数器时，本轮不更新 `used_bytes` 与 `last_seen_at`；
   不得把缺失值当作 0 应用，否则 baseline 会被错误重置。

### 4.3 拉取频率

默认 10s，可配置 5s–30s。

## 5. 超限判定与封禁

当 `quota_limit_bytes > 0` 时：

- 每个用户按日额度与 carry 得到 bank；`delta` 超过 bank 时写本地 **Quota Ban**，并把该用户
  在本节点的所有 membership 一起标记。
- 封禁变化触发一次 full reconcile；封禁状态不写入 Raft。
- Xray runtime 通过 `alter_inbound` + `RemoveUserOperation` 下发；native runtime 通过从
  Proxy Snapshot 的 **Effective Membership** 中省略该成员下发。两者都不新增第二条
  desired-state 通道。
- 新连接在下一次 reconcile 激活后立即被拒绝；既有会话允许自然结束。
- 采样源不可用时仍执行周期滚动、日额度与自动解封，只是不推进用量增量。周期切换会把本节点
  每个 **Membership** 的 `used_bytes` 归零；切换 tick 没有 fresh sample 的成员不会把上一周期
  用量带进新周期的首个 `delta`。

## 6. 周期切换与自动解封

当进入下一周期：

1. 重置该节点的 pacing 状态与日额度。
2. 若开启自动解封，清除该节点所有 membership 的 **Quota Ban**。
3. 把所有本地 membership 的 `used_bytes` 归零并更新其 cycle 字段，保留 `last_uplink_total` /
   `last_downlink_total` 作为下次采样的 baseline。
4. 不依赖计数器可读性；采样恢复后的 replay 只影响日额度与消费，不延迟解封。

## 7. 与集群一致性的关系

- 用量累计与 **Quota Ban** 都是节点本地状态，不写入 Raft。
- 管理面按节点查询用量；封禁通过告警类型 `quota_banned_membership` 暴露。
- 采样可用性复用 Traffic analytics 的 **Sampling State**，不新增 quota 专属状态面。

## 8. Effective Membership

`effective_enabled` 的当前命名是 **Effective Membership**：本节点未被 **Quota Ban** 的
membership 集合。数据面只接受该集合；Xray 逐 inbound 移除用户，native 通过 Proxy Snapshot
省略成员并以 `(user_id, endpoint_id)` 校验准入。

封禁必须对管理员可见；不可用时必须报告**不可用**而不是零用量或零 IP。
