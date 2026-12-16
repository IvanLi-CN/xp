# 托管客户端与端点集合投影实施

## 当前状态

设计收敛中，没有实现。本轮只落定三件事：托管客户端不是集群节点（
[ADR 0053](../../adr/0053-managed-client-is-not-a-cluster-node.md)）、范围与需求清单（
[SPEC.md](./SPEC.md)）、以及 `openwrt-client` 里三处指向本主题的占位。

`openwrt-client` 的 14 条 REQ 不因本主题改动；本主题只新增投影，不改客户端既有的刷新引擎、
配置模型与控制协议。

## 已确定的既有事实（实现前必须遵守）

- `User.subscription_token`（`src/domain/mod.rs:352`）按用户、只读、可轮换；`credential_epoch`
  与之相邻但不承担订阅鉴权。
- `/api/sub/{subscription_token}`（`src/http/mod.rs:1521`）挂在公开 `api` 路由上，
  `admin_auth` 只包住 `/admin`（`src/http/mod.rs:1502`）。投影路由沿用这条路径鉴权。
- `load_subscription_context`（`src/http/mod.rs:8532`）已装配 `user`、`memberships`、
  `endpoints`、`nodes`、`node_egress_probes` 与 `mihomo_profile`；两个投影共用它。
- `crates/xp-client/src/fetch.rs` 使用 `reqwest`，2 MiB 上限、20 秒超时、四跳重定向策略可原样
  复用；加请求头不需要改这些约束。
- `crates/xp-client/src/config.rs` 的 `SubscriptionConfig { url, updated_at, interval_secs }`
  只有一个 URL 槽位，投影走同一个槽位，不新增字段。

## 与 SPEC 的已知差距

- 全部 REQ 未实现。
- 三项未决（端点集合稳定性、设备记录界限、验收门禁）见 SPEC 的「未决（第三轮 grill）」。

## 交付顺序（草案）

1. 服务端投影路由与 JSON 渲染，复用 `load_subscription_context`；一致性测试先于客户端改动。
2. 共享夹具与两侧断言。
3. `xp-client` 侧解析同一 URL：先按 `Transport` 解码，再走既有刷新引擎。
4. 设备回报与只读视图。
5. 策略字段与本地优先粘性规则。
