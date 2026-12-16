# 托管客户端与端点集合投影

> 本文是当前有效的主题合同。实现覆盖与交付状态见 [IMPLEMENTATION.md](./IMPLEMENTATION.md)，
> 主题生命周期与决策记录见 [HISTORY.md](./HISTORY.md)。

## Related ADRs

- [ADR 0053：托管客户端是订阅消费者，不是集群节点](../../adr/0053-managed-client-is-not-a-cluster-node.md)
- [ADR 0051：客户端配置模型与控制协议](../../adr/0051-client-config-and-control-protocol.md)
- [ADR 0047：client / core 拆分与控制面分离](../../adr/0047-client-core-plane-split.md)

## Context and Scope

`openwrt-client` 已经让 `xp-client` 粘一条 Mihomo 订阅 URL 换到端点集合。这解决了“能跑”，
没有解决“能管”：端点集合、刷新周期与默认选择留在每台路由器的本地配置里，集群改一个端点要
逐台重贴 URL；运维也无法回答“这台路由器上次成功拉取是什么时候、跑的是哪个版本”。

按用户的认证其实已经存在：`User.subscription_token` 可轮换，
`/api/sub/{subscription_token}` 挂在公开 `api` 路由上（`admin_auth` 只包住 `/admin`），
`load_subscription_context` 已把该用户的 membership、endpoint、node 与探测结果装配好。缺的是
一个客户端吃得下的 **Endpoint Projection**。

- In scope：`/api` 上的客户端投影路由与 JSON 契约、共享夹具、策略字段与本地优先规则、
  **Managed Client Device** 回报、`xp-client` 侧解析与接入、以及 `openwrt-client` 相关文档的
  指向修正。
- Out of scope：把托管客户端登记为 **DesiredState Node**、**Raft Voter** 或 **Endpoint Owner**；
  在路由器上运行 `xp` 控制面；集群下发版本推送或触发升级；每设备独立凭据；客户端自行执行
  **Quota Ban**。

## Terms and Interfaces

- **Managed Client**：以某个用户的 `subscription_token` 拉取端点集合与策略的客户端实例。它不是
  集群对象（见 [ADR 0053](../../adr/0053-managed-client-is-not-a-cluster-node.md)）。
- **Managed Client Device**：一台自报的客户端实例身份。它是标签而不是凭据，不授予任何权限。
- **Endpoint Projection**：同一份 **Membership** 状态面向某类消费者的渲染。Mihomo 订阅与本文的
  客户端 feed 是两个投影，不是两个来源。
- **Policy**：集群建议的三项客户端行为（刷新周期、默认选择、端点顺序与显示名）。本地写过即为准。

## Goals and Non-goals

### Goals

- 运维仍然只做一个动作：粘一条带 `subscription_token` 的 URL。
- 集群改端点集合、显示名或建议周期后，路由器在下一次刷新时自动跟上，不需要重贴 URL。
- 运维能按用户看到“他有哪些设备、各自版本、最后一次成功拉取是什么时候”。
- 路由器侧的失败语义与今天完全一致：拉不到就继续用上一份集合。

### Non-goals

- 让路由器成为集群成员或入口。
- 由集群推送版本或触发客户端升级。
- 由客户端执行配额封禁。
- 每设备凭据与吊销。

## 需求（Requirements）

### REQ-MC-ENTRY：投影入口

- 投影是 `GET /api/sub/{subscription_token}/xp-client`，挂在公开 `api` 路由上，与
  `/api/sub/{subscription_token}` 走同一条鉴权路径（路径中的 `subscription_token`）。
- 不新增鉴权中间件，不新增凭据形态，也不把 token 移到自定义请求头。
- 响应 `Cache-Control: no-store`、`Content-Type: application/json`。
- 未知或已轮换的 token 返回 404，与 Mihomo 投影一致，不区分“不存在”与“无权限”。

### REQ-MC-PROJECTION：单一上下文

- 两个投影共用 `load_subscription_context` 的同一份上下文；不得为 JSON 另建查询路径。
- 同一用户的 **Membership** 集合在两个投影里必须逐项一致；由测试锁定，不靠评审。
- 端点集合的来源是现行的用户成员关系，不是节点可达性、探测结果或订阅历史。

### REQ-MC-SCHEMA：JSON 契约

- 顶层固定五个字段：`schema_version`（从 1 起）、`generation`、`endpoints[]`、`policy{}`、
  `quota{}`。
- `endpoints[]` 每项携带稳定 `id`、`name`、服务端地址与该端点自己的 **Transport** 形状；
  字段名与 `xp-client` 的既有 `Transport` 一致，客户端不需要第二套解码器。
- 契约以仓库内共享夹具固定：服务端渲染与客户端解析断言同一份文件，任一侧单独改字段都会失败。
- 服务端不得依赖 `crates/xp-client`；共享靠夹具与字段名，不靠跨 crate 依赖。

### REQ-MC-POLICY：策略与本地优先

- `policy{}` 只承载三项：`interval_secs` 建议值、`preferred_selected`、端点顺序与显示名。
- 本地优先且粘性：集群值只在本地从未写过该字段时生效；一旦本地写过，永不被集群覆盖。
- 策略不得携带任何扩大客户端权限的内容（防火墙、路由规则、命令、升级源）。

### REQ-MC-DEVICE：设备回报

- 客户端首次启动生成随机 `device_id`；它不是凭据，可被伪造，不参与鉴权，不扩大权限。
- 每次拉取带 `X-XP-Client-Device` 与 `X-XP-Client-Version`。
- 服务端按 `(user_id, device_id)` 保留有界的最后成功时间与版本，只进内存与快照，不进 Raft。
- 缺失或畸形的头不得使请求失败；只让该次拉取不进设备视图。

### REQ-MC-FAILURE：失败语义

- 控制面不可达与订阅站不可达行为一致：沿用现有刷新引擎与 `updated_at` / `last_attempt_at` /
  `last_error` 字段，不新增第二套状态机。
- 失败保留已安装端点集合、`selected` 与 `updated_at`；下一次尝试延迟取
  `min(interval, 300)` 秒。
- 一次在途拉取不得复活在此期间被清空或改指的订阅。

### REQ-MC-QUOTA：只读状态

- `quota{}` 只读展示该用户当前的配额与封禁计数，供管理页显示。
- 客户端不得据此拦截流量，也不得推断节点本地状态：**Quota Ban** 是节点本地事实。

## 未决（第三轮 grill）

1. **端点集合稳定性**：成员被删、端点被禁或改端口时，`generation` 如何递增，`selected` 与本地
   已安装集合如何随之变化。
2. **设备记录的有界与过期**：保留多少条、多久清理，以及快照重启后是否保留。
3. **验收门禁**：哪些断言进单元测试、哪些进共享夹具、哪些必须有运行证据。

## 验收标准（Acceptance Criteria，草案）

1. 用真实 `subscription_token` 拉取投影，得到的端点集合与同一用户的 Mihomo 投影逐项一致。
2. `xp-client` 只改订阅 URL 即消费投影；刷新失败后仍用上一份集合，页面显示失败原因。
3. 集群改显示名或建议周期后，路由器在下一个周期自动跟上；本地改过的字段不被覆盖。
4. 管理面能按用户列出设备、版本与最后成功拉取时间；缺失该头不影响任何一次拉取。
5. 未知 token 返回 404，响应带 `no-store`。

## 风险（Risks）

- **投影漂移**：两个投影各自过滤端点会让同一用户看到两种集合。缓解是同一上下文 + 共享夹具 +
  一致性测试。
- **设备视图被污染**：`device_id` 可伪造。它只用于“上次何时成功”，不参与任何授权判断。
- **凭据暴露面**：`subscription_token` 仍是只读、按用户、可轮换的凭据；拿到设备上的配置就等于
  拿到该用户的订阅。这一步不改变威胁模型，也不引入设备级吊销。

## 参考资料（References）

- `src/domain/mod.rs`：`User.subscription_token`、`credential_epoch`。
- `src/http/mod.rs`：公开 `api` 路由、`load_subscription_context`、Mihomo 投影处理器。
- `crates/xp-client/src/subscription.rs`、`crates/xp-client/src/fetch.rs`：客户端侧解析与拉取。
- `docs/specs/openwrt-client/SPEC.md`：REQ-SUBSCRIPTION 与 REQ-CONFIG-MODEL。
