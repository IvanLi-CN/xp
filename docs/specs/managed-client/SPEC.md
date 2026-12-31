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
- 集群改端点集合或端点命名数据后，路由器在下一次刷新时自动跟上，不需要重贴 URL。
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
  `quota{}`；仅当请求携带合法 `X-XP-Client-Peer-Key` 头时，响应附加 `virtual_lans[]`
  （详见 [virtual-lan/contracts/http-apis.md](../virtual-lan/contracts/http-apis.md)），并
  以双夹具 `projection-v1.json` 与 `projection-v1-vlan.json` 分别锁定无公钥头与有公钥头契约。
- `endpoints[]` 每项携带稳定 `id`、`name`、`node_id`、`node_name`、可选 `region`、服务端地址与
  该端点自己的 **Transport** 形状；字段名与 `xp-client` 的既有 `Transport` 一致，客户端不需要
  第二套解码器。
- `node_id` 与 `node_name` 标识端点所属服务器（`node_id` 与 `quota.limits[].node_id` 对齐），
  使客户端可直接按服务器归组多协议端点而不必猜测主机名或解析显示名；`region` 仅在该节点存在有效
  且未失效的出口探测记录时输出。
- 投影中的系统默认端点展示名采用简洁的 `{node}-{protocol}` 形式（协议缩写为 `reality` / `hy2` /
  `ss`；`{node}` 仅在该用户可见节点集合内按 `-2`、`-3` 去重，端点名冲突时同样按 `-2`、`-3` 递增并
  优先让可拨号端点占用基础名）；服务端对自定义端点 `tag` 优先原样输出，若与保留名、端点 ID 或
  已有名称冲突则回退为 `{node}-{tag}`（必要时继续追加 `-2`、`-3`）。客户端对 `policy.names`
  覆盖值优先保留；若端点 ID 或最终名称命中保留目标名则跳过该端点并上报原因，若与客户端固定蓝本
  策略组重名则追加 `-node`（必要时 `-node-2` 等）消歧。
- `id` 是该端点的 `endpoint_id`，跨拉取稳定；客户端据此保存选择，而不是按序号或名称。
- `transport.kind` 取 `reality` / `ss2022` / `hysteria2` / `unsupported`。最后一种携带
  `reason`，表示该端点存在但本客户端拨不了（例如 `vision_tcp` 的 REALITY）：条目留在文档里，
  由客户端报为跳过，而不是被服务端静默丢弃。
- REALITY 条目不携带 `private_key`：客户端私钥是本机生成的，集群从不持有它。
- `generation` 是内容摘要（有序端点条目 + 建议周期），不是 Raft 修订号。它只回答“集群这一侧
  有没有变”，所以新增集群状态的需求不成立。
- 契约以仓库内共享夹具固定：服务端渲染与客户端解析断言同一份文件。服务端的断言覆盖顶层
  字段、`policy{}`、`quota{}`、`quota.limits[]`、`endpoints[]` 与四类 `transport`（含
  `unsupported`）的字段名，任一侧单独增删字段都会失败；`cert_pin_sha256`、`obfs_password`、
  `preferred_selected` 与 `region` 四个字段例外，缺省即通过，因为它们的值取决于端点能力、
  出口探测与集群策略。
- 服务端不得依赖 `crates/xp-client`；共享靠夹具与字段名，不靠跨 crate 依赖。

### REQ-MC-POLICY：策略与本地优先

- `policy{}` 只承载三项：`interval_secs` 建议值、`preferred_selected`、端点顺序与显示名。
- v1 渲染的是固定取值：`interval_secs` 取内置建议周期、`preferred_selected` 省略、`names` 为空。
  共享夹具在 `policy` 里给出了非空的 `preferred_selected` 示例值，作为客户端接受该字段的证据；
  夹具不是任何一侧渲染结果的逐字副本。
  三个字段是给将来的集群策略留的位置，形状先固定下来；客户端已经按非默认值实现（集群给了就
  用、没给就走本地与内置默认），所以补上服务端取值不需要改客户端，也不需要改 schema。
- 本地优先且粘性：集群值只在本地从未写过该字段时生效；一旦本地写过，永不被集群覆盖。
- 策略不得携带任何扩大客户端权限的内容（防火墙、路由规则、命令、升级源）。
- 客户端把最近一次策略缓存在 `config.json` 的 `projection` 块里，字段为 `generation`、
  `interval_secs` 与 `preferred_selected`；一次 Mihomo 订阅拉取会清空该块，不让旧策略跨格式
  残留。
- 生效周期按“操作方 `subscription.interval_secs` → 集群 `projection.interval_secs` → 内置
  默认”取值；两者都在加载与写入时接受 60..2_592_000 的同一个边界校验。
- 选择顺序为“操作方 `selected` → 集群 `preferred_selected` → 集合首项”。操作方置空
  `selected` 即表示“跟随集群”，而不是“没有选择”。
- 显示名由文档给出，导入时写入端点；端点 `id` 不变，所以改名不会改动选择。

### REQ-MC-DEVICE：设备回报

- 客户端首次启动生成随机 `device_id`；它不是凭据，可被伪造，不参与鉴权，不扩大权限。
- 每次拉取带 `X-XP-Client-Device` 与 `X-XP-Client-Version`。
- 服务端按 `(user_id, device_id)` 保留最后成功时间与版本：每用户最多 32 条、全局最多 4096 条、
  30 天无成功拉取即淘汰，按最后成功时间淘汰最旧的一条。
- 缺失或畸形的头不得使请求失败；只让该次拉取不进设备视图。
- 登记只存在于进程内：集群快照是 Raft 状态，设备标签不该进入其中，因此这台节点重启会清空
  视图；每台设备在下一次拉取时重新出现。要持久化就必须新增一个节点本地文件与相配套的备份
  契约，本主题不做。
- `device_id` 落在配置目录的 `device-id` 文件里，首次使用时由本机生成并写回。
- 设备视图是 `GET /api/admin/users/{user_id}/devices`，返回
  `{user_id, devices[{device_id, version, first_seen_at, last_success_at}]}`，按最后成功时间倒序。
  未知用户返回 404，而不是空列表：打错 id 不应读成“没有设备”。

### REQ-MC-FAILURE：失败语义

- 控制面不可达与订阅站不可达行为一致：沿用现有刷新引擎与 `updated_at` / `last_attempt_at` /
  `last_error` 字段，不新增第二套状态机。
- 失败保留已安装端点集合、`selected` 与 `updated_at`；下一次尝试延迟取
  `min(interval, 300)` 秒。
- 一次在途拉取不得复活在此期间被清空或改指的订阅。

### REQ-MC-QUOTA：只读状态

- `quota{}` 只读展示该用户可达节点的周期预算：固定 `read_only` 与 `usage_included: false`，
  `limits[]` 每项带 `node_id`、`quota_limit_bytes` 与 `quota_reset`。
  `quota_reset` 是集群的 `NodeQuotaReset` 原样投影（`policy`、`day_of_month`，以及按节点时区
  置点计算时的 `tz_offset_minutes`），没设过时区就是 `null`。
- 用量与封禁计数不进投影：**Traffic Sample** 在节点上测得，**Quota Ban** 是节点本地事实；
  把它们汇聚到控制面会造出第二份事实来源，而本主题不允许。
- 客户端不得据此拦截流量。

### REQ-MC-EMPTY：集合变化与空集合

- 一次成功的投影就是权威答案，包括空集合：客户端替换已安装集合，而不是把它当作坏文档。
  订阅正文（Mihomo 或分享链接）仍保持原规则——解析不出任何可用条目即失败——因为两者
  的权威性不同。
- 选择要跟随成员关系消失时，按 REQ-MC-POLICY 的顺序回退；集合整体为空则清空 `selected` 并
  停止 core，状态里与“拉取失败”区分开：空集合是成功（无 `last_error`、`imported: 0`），
  失败则保留上一份集合。
- 空集合落地顺序固定：先把文档写盘，再停 core。反过来会让新起的 core 读到刚被撤销的集合。
- 集合从空回到非空时同样先写盘、再起 core，因为 core 只在启动时读一次配置。
- 被替换掉的端点在途流不强制 drain：按既有热切换语义跑完旧池，新流用新池。

## 已收敛决定（第三轮 grill）

- 端点集合稳定性与空集合语义：见 REQ-MC-SCHEMA 与 REQ-MC-EMPTY；`generation` 是内容摘要，
  不为它新增集群状态。
- 设备记录的有界与过期：见 REQ-MC-DEVICE；登记只在进程内，不写任何持久化快照，也不进 Raft。
- 验收门禁分层：见下方「验收门禁」。

## 验收门禁（分层）

1. 服务端单元测试：投影形状、与 Mihomo 投影的成员集合逐项一致、`no-store`、未知 token 404、
   空集合 200、设备登记与设备视图。
2. 共享夹具：仓库内保存一份投影文档，服务端断言自己渲染的每种 `transport` 键集合与夹具一致，
   `xp-client` 断言能按同一份文档解析出端点与策略。任一侧单独改字段都会失败。
3. `xp-client` 单元测试：成功替换集合、空集合是答案、更新 schema 被拒、策略与本地优先的回退
   顺序。
4. 运行门禁：`scripts/xp-client-refresh-e2e.sh` 覆盖真实 HTTP 拉取路径；真实集群对拉只做一次性
   人工验证，不作为门禁。

## 验收标准（Acceptance Criteria，草案）

1. 用真实 `subscription_token` 拉取投影，得到的端点集合与同一用户的 Mihomo 投影逐项一致。
2. `xp-client` 只改订阅 URL 即消费投影；刷新失败后仍用上一份集合，页面显示失败原因。
3. 集群改显示名或建议周期后，路由器在下一个周期自动跟上；本地改过的字段不被覆盖。
4. 管理面能按用户列出设备、版本与最后成功拉取时间；缺失该头不影响任何一次拉取。
5. 未知 token 返回 404，响应带 `no-store`。
6. 四种 `transport` 键集合与仓库夹具一致；`xp-client` 用同一份夹具解析出同样的端点与策略。
7. 集合整体为空时，客户端把文档落盘并停 core，`/api/status` 报成功且 `imported: 0`；成员关系
   恢复后，下一次拉取先写盘再起 core。

## 风险（Risks）

- **投影漂移**：两个投影各自过滤端点会让同一用户看到两种集合。缓解是同一上下文 + 共享夹具 +
  一致性测试。
- **设备视图被污染**：`device_id` 可伪造。它只用于“上次何时成功”，不参与任何授权判断。
- **凭据暴露面**：`subscription_token` 仍是只读、按用户、可轮换的凭据；拿到设备上的配置就等于
  拿到该用户的订阅。这一步不改变威胁模型，也不引入设备级吊销。

## 参考资料（References）

- `src/domain/mod.rs`：`User.subscription_token`、`credential_epoch`。
- `src/http/subscription_routes.rs`：公开 `/sub/{token}` 路由、`load_subscription_context`、
  Mihomo 投影与客户端投影处理器。
- `src/http/client_devices.rs`：设备登记与设备视图。
- `web/src/api/adminClientDevices.ts` 与 `web/src/views/UserDetailsPage.tsx` 的
  `Devices` 标签页：把设备视图接到管理页。
- `crates/xp-client/src/subscription.rs`、`crates/xp-client/src/fetch.rs`：客户端侧解析与拉取。
- `docs/specs/managed-client/fixtures/projection-v1.json`：两侧共用的投影夹具。
- `docs/specs/openwrt-client/SPEC.md`：REQ-SUBSCRIPTION 与 REQ-CONFIG-MODEL。
