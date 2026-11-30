# 节点配额计量与跨运行时封禁实施

## 当前状态

实现完成，自动化覆盖已通过；真实 host-managed 节点的 runtime 切换验收按下方清单执行。

## 代码落点

- REQ-SOURCE: `src/traffic_source.rs` 的 `resolve` / `collect_with`；quota tick 每轮解析一次并复用。
- REQ-DOMAIN: `serves_native_endpoint` 与 quota tick 共用；按源过滤 membership。
- REQ-MISSING: 仅对有 counter 的 membership 调用 `apply_membership_usage_sample`，其余读取持久化用量。
- REQ-CYCLE: 每轮基于持久化用量执行 pacing/rollover/unban，采样失败也继续；
  cycle 切换把所有本地 membership 的 `used_bytes` 归零，旧周期用量不进入新 delta。
- REQ-BAN-LOCAL: `src/quota.rs` 写入 `quota_banned`，变化时 `request_full`。
- REQ-BAN-XRAY: Xray 源且存在 remove 操作时 `alter_inbound`；失败保留本地封禁。
- REQ-BAN-NATIVE: `src/reconcile/effective.rs` 过滤 Proxy Snapshot 输入，启动发布同样过滤。
- REQ-ADMISSION-COMPAT: `crates/xp-proxy/src/traffic.rs` 的 `admit` 与 legacy 回退。
- REQ-IP-USAGE: `src/inbound_ip_usage.rs` 的不可用水位；在线 IP 只走 Xray 路径，native
  节点即使没有 served membership 也写 `online_stats_unavailable`。
- REQ-VISIBILITY: 复用 Traffic analytics 的 `Sampling State`，无新增 API/UI。
- REQ-COMPAT: 旧 proxy `unsupported` 降级；旧 XP snapshot uuid-only 授权。

## 自动化覆盖

- `cargo test`（workspace）包含本主题新增用例。
- 关键用例：`native_runtime_samples_usage_and_bans_from_the_control_socket`、
  `unavailable_native_source_does_not_advance_usage_or_ip_minute`、
  `cycle_rollover_unbans_without_a_readable_counter_source`、
  `cycle_rollover_does_not_charge_previous_cycle_usage_of_an_unserved_membership`、
  `a_user_with_two_served_memberships_is_charged_once_per_tick`、
  `reconcile::effective::tests::drops_quota_banned_pairs_only`、
  `store_filter_drops_quota_banned_pair`、
  `admission_requires_an_active_membership`、
  `legacy_snapshot_keeps_uuid_only_admission`、
  `vless_listener_rejects_a_banned_membership_before_dialing`、
  `native_node_without_a_served_membership_still_marks_online_stats_unavailable`、
  `unavailable_minute_keeps_the_last_sampled_watermark`。
- `cargo fmt`、`cargo clippy -- -D warnings`。

## 真实节点切换清单

在一个 host-managed systemd 或 OpenRC 节点上：

1. 在当前 runtime 制造一个 **Quota Ban**（小节点配额 + 超限流量），确认
   `quota_banned_membership` 告警出现。
2. `xp-ops runtime switch --to xp-proxy --yes`；确认服务 ready、`xp-proxy` 为 active
   generation。
3. 用被封禁 membership 的订阅连接：新连接必须被拒绝；同一用户在其他 endpoint 上的有效
   membership 必须仍可连接。
4. 用有效 membership 产生流量，确认节点/用户用量继续增长、`last_seen_at` 前进。
5. 查询 IP usage：当前分钟不出现伪造零值，warning 为 `online_stats_unavailable`。
6. 切回 `xray`，确认用量继续累计且没有因计数器重置而重复计费。
7. 断开 `xp-proxy` 后执行一轮 quota tick，确认用量与 `last_seen_at` 不前进，周期滚动
   仍可在下一周期解封。

## 剩余边界

- native online IP 采集未实现，native 节点 IP usage 只有 warning 与上次成功窗口。
- 旧 `xp-proxy`（无 `traffic_stats_v1`）停止计量；升级后自动恢复。
- 源切换丢失至多一个采样间隔的增量，属于已接受的 reset 语义。
