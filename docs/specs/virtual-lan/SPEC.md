# 虚拟局域网与 macOS 逐网段路由挂载

> 本文是当前有效的主题合同。实现覆盖与分阶段规划见 [IMPLEMENTATION.md](./IMPLEMENTATION.md)，
> 主题生命周期与决策背景见 [HISTORY.md](./HISTORY.md)。

## Context and Scope

- Context：XP 已有宿主机 `xp-proxy` 原生数据面、`xp-client` 路由器客户端以及已合入主干的桌面端底座
  （`ClientRuntime`、`ClientSession`、`xp-client-ui` Slint 界面壳、`xp-client-macos` 的
  `MacosSystemProxyManager` / `xp-tun-helper` / `UtunPacketIo` 与跨平台 `SocketProtector`）。
  本主题在此之上引入中心辐射式多虚拟局域网（**Virtual LAN**），并在 macOS 客户端实现与公网代理
  模式解耦的多虚拟局域网开关及逐异地网段路由表挂载能力。
- In scope：控制面 **Virtual LAN** / **Virtual LAN Peer** / **Peer Candidate** 领域模型、多节点
  候选聚合与 Web Admin 管理接口、单订阅链接下的客户端密钥对上报与公钥审批准入、
  `GET /api/sub/{subscription_token}/xp-client` 组网清单投影与 `generation` 契约、宿主机
  `xp-proxy` **Virtual LAN Hub** 复用承载（协议 v5、反向路径过滤、主动踢除与 **Membership**
  配额联动）、每活跃专网独立 TUN 接口（`utunN` / `xpvN`）与平台无关 `VlanRouter`（TCP + UDP +
  ICMP 全透传）、Linux / OpenWrt 物理子网导出（`table inet xp_client_vlan` 隔离表与
  `masquerade` / `preserve_source`）、macOS 按需逐网段增量路由挂载、显式保护豁免下的系统代理
  旁路规避、本地同网段自动避让与跨专网重名网段互斥护栏。
- Out of scope：STUN 候选交换与 P2P UDP 打洞直连、在 `Xray` 或 Docker 容器节点上承载 **Virtual
  LAN Hub**、允许 macOS 终端向外导出所在物理 Wi-Fi 子网、改写 `/etc/resolver/*` 的异地私有域名
  Split DNS / MagicDNS、公网代理出口的非 DNS UDP 中继、依赖付费 Apple Developer 商业签名的
  `NEPacketTunnelProvider`。

## Terms and Interfaces

- **Virtual LAN**：由 **Control Plane** 定义的隔离三层私有覆盖网络，拥有集群内按地址族全局互斥的
  虚拟设备地址池、零个或多个 **Exported Subnets** 以及指定的 **Virtual LAN Hub**。
- **Virtual LAN Hub**：运行宿主机 `xp-proxy` 的 **Registered Cluster Node**，在 **Data Plane**
  内为单个 **Virtual LAN** 交换三层 IP 数据报并执行源前缀授权校验（容器与 `Xray` 节点不具备资格）。
- **Peer Candidate**：客户端通过用户订阅拉取上报、尚待管理员准入的本机公钥身份；获准前不持有虚拟
  IP，亦不授予任何组网权限。
- **Virtual LAN Peer**：绑定到某一用户并获准加入指定 **Virtual LAN** 的设备身份，拥有唯一虚拟 IP
  与显式 **Exported Subnets** 白名单，其中继流量计入该用户在该 Hub 节点上的 **Membership**。
- **Exported Subnet**：控制面授权特定 Linux / OpenWrt **Virtual LAN Peer** 向同专网其他成员路由的
  物理 IP 网段。
- **Subnet Route Mount**：客户端本地持久化的逐网段开关状态，控制是否将已启用 **Virtual LAN** 的某
  一可达网段注入宿主机内核路由表。
- **Client Ingress Mode**、**System Proxy Mode**、**TUN Mode**、**Socket Protection** 与
  **Privileged TUN Helper** 沿用 `GLOSSARY.md` 与 `desktop-mobile-client` 既有定义。
- Interface：线协议复用锚点、握手与帧格式见
  [wire-protocol.md](./contracts/wire-protocol.md)；订阅请求头、投影 JSON、多节点候选聚合、管理
  接口与结构化错误码见 [http-apis.md](./contracts/http-apis.md)；客户端复用既有
  `crates/xp-client`、`crates/xp-client-ui`、`crates/xp-client-macos` 与
  `crates/xp-client-android`。

## Requirements

### REQ-VLAN-CONTROL-DOMAIN

- 控制面必须在 Raft `PersistedState`（`DesiredStateCommand`）中持久化 **Virtual LAN**（包含符合
  `[a-z0-9][a-z0-9_-]{0,63}` 的稳定 `vlan_id`、名称、按族可空但至少其一非空的
  `virtual_ipv4_cidr`（前缀 `<= /29`，保留网络与广播地址）/ `virtual_ipv6_cidr`（前缀
  `<= /120`）、承载节点 `hub_node_id` 及净载荷 `payload_mtu`）及 **Virtual LAN Peer**（包含
  `peer_id`、所属 `vlan_id`、所属 `user_id`、设备 Ed25519 公钥、与所属专网同族对应的
  `virtual_ipv4` / `virtual_ipv6` 以及获批 `exported_subnets[]` 列表，每条携带 `cidr`、可选
  `label` 与 `snat_mode`）。
- 集群内所有 **Virtual LAN** 的同族虚拟设备地址池必须两两互斥不重叠，且不得包含回环、链路本地、组
  播、广播或未指定地址；同一专网内各成员 `virtual_ip*` 必须落在对应 `virtual_ip*_cidr` 内且唯一
  （未指定时自动分配最低未占用主机地址）；同专网内的虚拟地址池与全部 `exported_subnets` 不得重
  叠，同一专网内不同 Peer 的 `exported_subnets` 不得重叠，所有 `exported_subnets` 禁止包含
  `0.0.0.0/0`、`::/0`、回环、链路本地、组播或未指定前缀，且每条导出子网地址族必须在所属专网拥有
  对应族虚拟地址分配（否则返回 `subnet_family_mismatch`）。不同专网之间必须允许声明重叠的物理
  `exported_subnets`。
- 同一 **Virtual LAN** 必须支持编入归属不同 XP `User` 的 **Virtual LAN Peer**；集群强制同一
  `public_key` 只能归属单个 `User`（跨用户重复绑定必须返回 `peer_key_owned_by_other_user`），准入
  唯一键为 `(vlan_id, public_key)`。删除某一 `User` 时，控制面必须同步移除其名下全部 **Virtual LAN
  Peer**。
- **Virtual LAN Hub** 必须仅允许指定满足 `!is_container_runtime() && allows_native_proxy()` 且实
  时上报 `ingress.vlan-hub-v1` 的宿主机 `xp-proxy` 节点。控制面写入前必须拆分执行两层能力预检：
  ① `admin.virtual-lan-v1` 沿用既有 Raft Voter 屏障（不支持的在线 Voter 返回
  `coordinated_upgrade_required` HTTP `409`；不可达 Voter 允许回退 `<= 24h` 持久化能力报告，无
  有效报告返回 `staged_join_capability_unavailable` HTTP `503`）；② `ingress.vlan-hub-v1` 仅在
  所选 **`hub_node_id`** 上执行实时预检，不得回退至 24 小时历史能力报告（容器、`Xray`、不可达或
  缺失返回 `hub_node_not_eligible` HTTP `409`）。含容器 follower 或 `Xray` 节点的混合集群仍可
  在合格 `xp-proxy` 宿主节点上创建 **Virtual LAN**；`PATCH` 变更 `hub_node_id` 亦用于永久失联
  Hub 迁移退场（允许存量 Peer 在新 Hub 暂缺兼容 **Membership** 并进入
  `missing_hub_membership` 降级态，响应附带 `peers_missing_hub_membership`）；`PATCH` 新增此前
  未启用的第二地址族 CIDR 时按 `peer_id asc` 为存量 Peer 原子补配最低未占用主机地址（容量不
  足返回 `409`）。
- 审批加入某 **Virtual LAN** 时，控制面必须校验目标 `User` 在 `hub_node_id` 上至少持有一个兼容的
  `VLESS + REALITY + XHTTP` 或 `Hysteria2` **Membership**（否则返回 `user_missing_hub_membership`）；
  若该用户事后被撤回全部 Hub **Membership** 或承载端点被删除，既有 Peer 记录不得阻塞管理端撤权操作，
  而是进入不可连接降级态并由 Hub 实时断开其会话。
- 当某节点仍被任一 **Virtual LAN** 引用为 `hub_node_id` 时，节点删除校验必须在
  `src/state/membership_operation.rs` 的 `BeginMembershipOperation { kind: RemoveNode }` 阶段即
  返回 `virtual_lan_hub_assigned` 拦截（在移出任何 Raft 成员前阻断 `admin_delete_node`、
  `delete_endpoints=true`、`unreachable_voter_eviction.rs`、`stale_learner_retirement.rs` 与
  `membership_restore.rs`），在 `src/state.rs` `DeleteNode` 保留纵深校验，并新增
  `ensure_virtual_lan_hub_mutation_is_allowed` 拒绝在活跃 `RemoveNode` 期间将目标节点指派为
  Hub（`NodeLifecycleOperationActive`）。宿主机 `xp-ops runtime switch --to xray`、
  `xp-ops deploy --runtime xray` 必须在停止任何服务前 fail-closed 拒绝并返回
  `virtual_lan_hub_assigned`；持久化状态不可读时返回 `virtual_lan_state_unreadable`。
- 降级回不含 Virtual LAN 支持的旧版 `xp` 前，必须先冻结写入、删除全部 **Virtual LAN** 并运行本机签
  名 `xp-ops xp prepare-virtual-lan-downgrade --apply --yes`（基于 Raft snapshot 与 purge）；若仍含
  不兼容状态、快照或 WAL，HTTP 返回 `409`（`error.code == "virtual_lan_downgrade_not_ready"`），
  `xp-ops xp prepare-virtual-lan-downgrade` 与 `src/ops/upgrade/control_cutover.rs`（拦截
  `version < 5` 与省略探针 `None`）均返回退出码 `7` 与前缀 `virtual_lan_downgrade_not_ready:`。
- Inputs：管理员提交的拓扑、公钥准入、子网白名单、节点删除/运行时切换及降级预检请求。
- Outputs：满足地址互斥、单用户公钥归属与运行时守卫的 `PersistedState` 变更或结构化错误码。

### REQ-VLAN-ENROLL-PROJECTION

- 客户端不得要求用户配置第二条组网专属 URL 或手动粘贴每设备独立 Token；客户端首次启动必须生成并持
  久化本机 Ed25519 密钥对（统一在 `crates/xp-proxy-core` 复用既有 `ring = "0.17"`，不向客户端或
  `xp-proxy` 新引 `ed25519-dalek`；私钥以 32B 原始 seed 的无填充 base64url 43 字符保存，永不出
  本机）：macOS 经既有 `crates/xp-client-macos/src/keychain.rs`（`security -i` stdin 传密，
  account `"vlan-peer-ed25519-key"`）持久化，钥匙串锁定或读取失败时必须 fail-closed 报错阻断，
  不得回退 `0600` 文件重生成新密钥（`0600` 回退仅限隔离测试或沙盒 `--config` 模式）；OpenWrt 存入
  `config.json` 并沿用 `CONFIG_FD_ENV` 继承描述符交付降权 `core`，且同步更新
  `crates/xp-client/src/daemon_util.rs` 的 `redact` 键列表（复用既有递归 `reject_redacted`）以遮
  蔽私钥并拒绝占位符覆写。
- 每次请求 `GET /api/sub/{subscription_token}/xp-client` 时，客户端携带 `X-XP-Client-Peer-Key`
  （32 字节原始公钥无填充 base64url）、可选 `X-XP-Client-Peer-Name`（去除空白最多 64 字符）与
  `X-XP-Client-Version`；缺失或畸形请求头不得导致订阅拉取失败。客户端界面必须提供手动刷新订阅入口。
- 服务端必须在每节点进程内按用户有界维护未获准的 **Peer Candidate** 列表（单用户 `32` 条、单节点
  `4096` 条、`30` 天 TTL，超出淘汰最旧项）。管理端候选查询经签名内部路由
  `GET /api/admin/_internal/virtual-lans/candidates`（单节点超时 `5s`、响应上限 `1 MiB`）向全部
  **Registered Cluster Node** 扇出并按 `(user_id, public_key)` 去重聚合（保留最新时间与
  `observed_node_ids[]`），未知 `user_id` 返回 `404`，部分节点失联时返回已得集合及
  `unreachable_nodes[]`；同时提供手动粘贴 `public_key` 录入的兜底审批入口。
- 管理端必须同时支持将设备移出单个专网（`DELETE .../peers/{peer_id}`）以及按 `public_key` 原子吊销
  该设备在全部专网的准入（`POST .../revoke-key`），无需轮换 `User.subscription_token`。
- 投影兼容合同（`schema_version: 1`）：未携带或携带畸形 `X-XP-Client-Peer-Key` 时，响应必须省略
  顶层 `virtual_lans` 字段以保持既有五键契约不变；携带合法 `X-XP-Client-Peer-Key` 时必须包含
  `virtual_lans[]`（可能为 `[]`）并将完整渲染文档纳入 `generation` SHA-256 摘要，返回按
  `(user_id, public_key)` 过滤的权威清单（`hub_endpoint_ids` 仅含实际拨号主机非空的可用 XHTTP /
  Hysteria2 端点——`Hysteria2` 取 `advertise_host.unwrap_or(node.access_host)`——并按
  `(XHTTP < Hysteria2, endpoint_id asc)` 确定性排序；自身 `exported_subnets[]` 固定为
  `{ cidr, snat_mode }`，可选 `label` 仅投影至他方 `remote_subnets[].label`）。
- 权威撤权与快速收敛：成功拉取的投影若移除了原已接入的 **Virtual LAN** 或远端网段（含返回 `[]`），
  客户端必须先原子更新缓存，再立即断开对应 Hub 会话并卸载多余路由；若 Hub 主动返回 `peer_revoked`
  或 `vlan_removed` 终止帧，客户端必须停止重连、卸载对应本地路由并触发一次有界刷新（最小冷却
  `30s`）；收到 `membership_banned`，或全部 `hub_endpoint_ids` **连续 `2` 轮**均遭外层鉴权显式
  拒绝（因 `xhttp_h2.rs` 将全部 `open_stream` 错误统一映射为 HTTP `400`，避免单次偶发帧错误误拆
  路由；含 Hysteria2 `/auth` 非 `233`）时，挂起并卸载该专网，按 `30s..=300s` 退避重试（并触发
  最小冷却 `30s` 的有界刷新）。拉取网络失败时保留上一份已获准拓扑继续运行。
- **独立生命周期归属**：`VlanRouter` / `VlanManager` 必须作为 `ClientSession` 上独立于
  `ClientRuntime`（`connect` / `disconnect`）的平级子系统运行（并经 `PlatformHooks` 专用组网钩子
  协调宿主状态），且同步更新 OpenWrt `core_can_run_with`：未选公网代理出口（如 `selected` 为空或
  `routing.mode = direct`）时只要存在 `hub_endpoint_ids` 非空的已启用专网就必须保持运行；若某专网
  的 `hub_endpoint_ids` 为空（含因 Hub **Membership** 被撤回导致 `endpoints[]` 为空），客户端必须
  挂起并卸载该专网接口与路由并标记 `missing_hub_membership` 降级状态，不影响其他可用专网。
- Inputs：携带订阅令牌与公钥头的投影拉取请求、跨节点候选查询、手动公钥录入及管理员审批/吊销操作。
- Outputs：跨节点可审批的 **Peer Candidate** 聚合视图、兼容的投影文档与即时撤权收口。

### REQ-VLAN-HUB-RELAY

- 扩展 `ProxySnapshot` 携带 `cluster_id`、`node_id` 与 `virtual_lans` 转发表项（含每 Peer 的
  `user_id`、`peer_id`、`public_key`、虚拟 IP 及导出子网）时，必须将 `CONTROL_PROTOCOL_VERSION`
  从 `4` 递增至 **`5`**，并遵循 `xp` 与 `xp-proxy` 成对升级与回滚契约（`pair_cutover_required`
  与 `runtime_protocol_mismatch`）。仅节点处于 `xp-proxy` 运行时时才可下发 Hub 表项。
- `xp-proxy` 必须复用既有监听端口受理组网会话，不得新增任何公网 TCP/UDP 端口：
  - `VLESS + REALITY + XHTTP`：扩展 `crates/xp-proxy-core/src/vless.rs` 放行保留命令字节 `0x04`
    （`XP_VLAN_MUX`）携带 `vlan_id` 与端口 `0`；客户端走独立连接绕开 `RealityPool` XMUX 复用池，
    可管线化发送 `CLIENT_HELLO`，服务端外层鉴权通过后先回 `[0x00, 0x00]` 再发送握手帧；服务端
    `xhttp_h2.rs` 对已鉴权 `0x04` 流完全绕开 `StreamOneSession::try_open_stream` 且不持有
    `SessionPermit`（彻底豁免 `max_concurrency`、`c_max_reuse_times`、`h_max_request_times` 与
    `h_max_reusable_secs`，并限制单连接最多 `4` 条未认证握手流）；存量 H2 连接新开 `0x04` 流必须
    查询 `VlanHubRegistry` 在 `commit()` 成功后原子切换的单一已提交快照（`ArcSwap`，含
    `cluster_id`、`node_id`、`uuid -> user_id`、已授权 `(user_id, endpoint_id)` 成员集与
    `virtual_lans` 转发表；严禁读 accept 时克隆的旧 `users` 或 `start_snapshot_listeners` 预提
    交写入 `TrafficContext` 的未提交成员集）；
  - `Hysteria2`：在已鉴权 QUIC 连接上打开专用双向流 `FRAME_TYPE_XP_VLAN = 0x402` 并携带 `vlan_id`；
    在 `crates/xp-transport/src/hysteria2_h3.rs` 的
    `<H3DispatchConnection as h3::quic::Connection<Bytes>>::poll_accept_bidi` 中与 `0x401` 并列
    劫持写入每连接独立通道（容量 `16` 匹配单 Hub 上限以容纳 `/auth` 后突发重连），并在
    `crates/xp-proxy/src/hysteria2_listener.rs` 中将 `/auth` 前排队流严格限制为最多 `4` 条（超
    限直接丢弃/重置），等待 `auth_rx.wait_for(|v| v.is_some())`（受 `10s`
    `AUTHENTICATION_GRACE` 约束）以消除 `/auth -> 233` 后的交接竞态；严禁使用
    `MAX_DATAGRAM_FRAME_SIZE = 1200` 的 QUIC Datagram 承载 L3 报文。
- Hub 握手与数据期统一采用 12 字节定长二进制帧头（`frame_len`、`version_flags`、`frame_type`、
  `src_peer_slot`、`dst_peer_slot`），并严格执行四步 Ed25519 挑战-应答（详见
  [wire-protocol.md](./contracts/wire-protocol.md)）：外层 `vlan_id` 与 `CLIENT_HELLO.vlan_id` 不
  一致时回 `ERROR_CLOSE(protocol_error)`；新建连接遇 **Quota Ban** 时外层鉴权直接 fail-closed
  拒连（HTTP `400` / `/auth` 失败）；外层已鉴权但组网未获准或失效时返回 `ERROR_CLOSE`
  （`peer_revoked` / `vlan_removed` / `protocol_error`）；规范 transcript 依次编码原始 15B 域标
  签 `b"xp-vlan-auth-v1"`、5 个 `u16 BE` 长度前缀 UTF-8 字段及 3 个原始 32B 字段；握手帧上限
  `1024B`，`PING`/`PONG` 携 8B `u64 BE` token；数据期 Hub 覆写 `src_peer_slot`/`dst_peer_slot`
  并校验内层 IP 长度与 `frame_len` 精确相等；同 `(vlan_id, peer_public_key)` 新会话验证通过后原
  子替换旧会话。
- Hub 转发前必须执行同族反向路径校验（`src_ip` 必须精确等于发送方 `virtual_ip*` 或属于其获批
  `exported_subnets`），违例帧直接丢弃并计入安全诊断计数；仅在同专网隔离表内按 `dst_ip` 最长前缀
  投递至在线目标 Peer，严禁跨专网转发或回退宿主公网默认路由。
- 计费口径仅统计成功转发的 `L3_PACKET` 净荷字节（不含 12B 帧头、心跳、RPF 丢弃、畸形与
  `drop-oldest` 帧）：受理 Peer A 帧计其 `(user_A, endpoint_A)` `uplink`，写出 Peer B 流计其
  `(user_B, endpoint_B)` `downlink`。`VlanHubRegistry::reconcile_snapshot` 必须严格在
  `manager.activate()`（`commit()`）成功后运行（确保候选快照失败回滚不误踢健康会话）：对存量存
  活的 `VLESS XHTTP` 组网长会话在 **Quota Ban**、**Membership** 移除或 Peer 吊销生效时立即主动
  发送 `ERROR_CLOSE`（`membership_banned` / `peer_revoked` / `vlan_removed`）并断开；对
  `Hysteria2` 会话，按 `AGENTS.md` 由 `replace_listeners` 的 `runtime.stop_all()`
  （`endpoint.close(0, b"shutdown")`）重绑断开，客户端重连至已提交新快照后立即收到 `0x402` 握手
  期 `ERROR_CLOSE`（撤权/移除）或外层 `/auth` 非 `233` 拒绝（**Quota Ban** / 成员撤回）。
- 受 64 MiB 节点内存预算约束，Hub 必须执行硬上限：单节点最多 `16` 个专网、每专网最多 `64` 个 Peer、
  每 Peer 最多 `16` 条导出子网；每 Peer 发送队列上限 `256` 帧或 `512 KiB` 并采用 **drop-oldest**
  拥塞丢弃；心跳间隔 `25s`，空闲超时 `75s`；默认净有效载荷 MTU `1380` 字节（范围 `1280..=1400`）。
- Inputs：复用端口上的组网握手流与 12 字节帧头包裹的 IPv4/IPv6 数据报。
- Outputs：跨 NAT 隔离交换的三层数据报、精确 `(user_id, endpoint_id)` 记账、主动撤权断流与有界背压。

### REQ-VLAN-PACKET-DEMUX

- `crates/xp-client` 必须通过平台无关的 `VlanRouter` 驱动**每活跃专网独立 TUN 接口**（macOS 为
  `utunN`，Linux/OpenWrt 为 `xpvN`），每个接口直接配置该专网获批的 `virtual_ipv4` / `virtual_ipv6`
  与净有效载荷 MTU（默认 `1380`，范围 `1280..=1400`），通过 `PacketIo` 完整透传 TCP、UDP 与真实端
  到端 ICMP（不进入 `smoltcp`），不得让多个专网或全局代理 TUN 共用同一无 `RTA_PREFSRC` 能力的虚拟
  接口。既有公网代理 TUN（`xp0` / 全局代理 `utun` -> `smoltcp`）维持纯 TCP 与本地 DNS 边界不变。
- `VlanRouter` 对从 Hub 收到的下行三层数据报必须校验内层目的地址属于本机 `virtual_ip*` 或本机获批
  导出的物理子网，且源地址属于同专网合法网段后才写回对应 `xpvN` / `utunN`。
- `VlanRouter` 发起的全部 Hub 长连接底层套接字必须强制经过 **Socket Protection**（`SocketProtector`），
  保护失败必须 fail-closed 中止拨号；超出 `payload_mtu` 的本地报文由内核协议栈收敛 MSS/PMTU，若
  `VlanRouter` 仍收到超限 IPv6 或 IPv4 DF=1 报文则以本机接口 `virtual_ip*` 回送
  `ICMPv6 Packet Too Big` / `ICMP Fragmentation Needed` 而不得静默截断（IPv4 DF=0 交由发送侧/内核分
  片处理）。
- 物理子网导出仅限 Linux / OpenWrt `xp-client`，macOS 客户端必须拒绝激活任何物理子网转发。在
  Linux / OpenWrt 上，`core` 必须继续保持降权运行（`xp-client` 账户，零 `CAP_NET_ADMIN`）；root
  `daemon` 负责创建带 `virtual_ip*` 的 `xpv*` 接口（补齐 `crates/xp-client/src/packet_io/linux.rs`
  配地址能力），将 `crates/xp-client/src/control.rs` `PROTOCOL_VERSION` 递增至 `2` 并抽离按
  `max_frame_bytes` 参数化的共享 Unix `scm_rights` 编解码（macOS Helper 保持 `16 KiB`，OpenWrt
  `control.rs` 保持 `1 MiB` 以承载完整 `Prepare` 快照），以 **`SCM_RIGHTS`**（`AttachVlanTun` /
  `DetachVlanTun`）运行期动态交付与撤销 `xpvN` fd，并由 `daemon` 持有主 fd 跨 `core` 升级自动重
  挂，无需重启 `core` 或中断 `xp0`。
  - **OpenWrt `fw4` 升级/卸载与双栈策略路由共存**：`90-xp-client-firewall` 仅在首装运行，安装包与
    升级/启动钩子均必须幂等确保匹配通配设备 `xpv+` 的独立 UCI 防火墙 zone `xp_vlan`（与 `lan` 双向
    `forward`，`masq='0'`，既有 `xp` zone 不变），并同步更新 `xp-client-uninstall` 清理
    `firewall.xp_vlan` 及其转发项；root `daemon` 将活跃组网路由（**同时包含 `virtual_ip*_cidr` 与挂
    载的远端导出子网**）写入 `table 101`，同时挂接优先级高于 `pref 5215 iif br-lan lookup 100` 的
    双栈规则 **`ip -4 rule pref 5200 lookup 101`** 与 **`ip -6 rule pref 5200 lookup 101`**（及按
    需开启 `net.ipv6.conf.all.forwarding=1`），并检查与 `br-lan`、OpenWrt `dns_vip` / `vip_source`
    （如 `10.99.0.9/32`、`10.99.0.2/32`）的网段冲突。
  - **子网 NAT 隔离表**：存在导出子网时，root `daemon` 启用内核转发并独占管理
    **`table inet xp_client_vlan`** nftables 表（同地址族 `postrouting masquerade` 匹配
    `(iifname xpvN, daddr <exported_cidr>, oifname != xpvN)`，依靠每专网独立 `xpvN` 隔离不同专
    网混用 `masquerade` 与 `preserve_source` 并保障站到站 `exported_A -> exported_B` 在
    `masquerade` 下正确 SNAT；无 `fw4` 的普通 Linux 同时配置 `xpv* <-> exported_cidr` 与
    `established,related` 的 `forward` 放行），停止或撤权时确定性清除 `pref 5200`（双栈）、
    `table 101`、`xpv*` 与该表。
- Inputs：每专网 `PacketIo` 读写的 IPv4/IPv6 数据报、Hub 下行帧与子网 `snat_mode` 策略。
- Outputs：与公网代理隔离的原生三层组网互通流、受保护的 Hub 长会话及零残留隔离转发规则。

### REQ-VLAN-MACOS-MOUNT

- macOS 桌面客户端必须在共享 Slint 界面中展示所有已获准 **Virtual LAN**（连接状态、本机
  `virtual_ip*`、虚拟设备网段与远端 **Exported Subnets**），提供专网总开关与每网段独立
  **Subnet Route Mount** 开关并原子持久化本地偏好。
- 组网 `utun` 挂载必须与公网 **Client Ingress Mode** 完全解耦：
  - 复用已落地的 `crates/xp-client-macos/src/tun_helper.rs`（监听
    `/var/run/xp-tun-helper.sock`，经 `lchown`、`0600` 与 `scm_rights.rs` 的 `LOCAL_PEERCRED`
    `verify_peer_uid(allowed_uid)` 校验对端，并由 `helper_install.rs` 逐字节比对
    `bundled_bytes != installed_bytes` 提示升级；升级触发 `launchctl bootout/bootstrap` 会中断
    活跃 `proxy` 与 `vlan:<id>` 会话并触发自动重连），将既有单槽位 `active_session` 扩展为按 key
    隔离的多会话管理（`proxy` 与 `vlan:<vlan_id>`），同步扩展 `HelperResponse::Status` 返回多会
    话状态，新增 `OpenVlanTun`、`SyncVlanRoutes` 与 `CloseVlanTun` 操作，并复用
    `crates/xp-client/src/unix_packet_io.rs` 的 `UtunPacketIo` 处理 4 字节协议族头；
  - 每个已启用 **Virtual LAN** 持有独立经 `SCM_RIGHTS` 移交的 `utunN`（IPv4 配置
    `ifconfig <utunN> inet <v4> <v4> netmask 255.255.255.255 mtu <payload_mtu> up`；IPv6 配置
    `ifconfig <utunN> inet6 <v6>/<prefix_len> mtu <payload_mtu> up`）；仅开启组网网段时，**严禁注
    入全局代理分流路由（如 `DARWIN_TUN_IPV4_ROUTES` 或任何默认覆盖路由），亦严禁注册
    `SCDynamicStore` 全局通配 DNS（`ScDynamicStoreDnsRegistrar`）或写入 `/etc/resolver/*`**；
  - 若同时开启全局代理 **TUN Mode**，公网代理继续持有其独立 `utun`，与各专网 `utunN` 凭最长前缀路
    由共存，避免 XNU 缺少 `RTA_PREFSRC` 引发错选源 IP；且 `net_route::detect_foreign_tun_route`
    必须改为接受 Helper 自持的 `utun` 名称集合（`&[String]`，同步更新 `tun_helper.rs` 的
    `preflight`/`apply` 与 `xp-client-desktop.rs`），避免误阻断全局 **TUN Mode** 预检。
- 运行期开关单个 **Subnet Route Mount** 时，主进程向 Helper 发送该专网的声明式活跃网段集，Helper
  仅对差集增量执行 `route -n add/delete [-inet6] -net <cidr> -interface <utunN>`，**不得重建
  `utunN` 或中断其余网段连接**；因现网 `delete_owned_split_route` 仅支持 IPv4 且硬编码网关
  `10.0.0.1`，组网路由删除必须实现双栈严格接口校验的 `delete_owned_vlan_route`（必须满足
  `entry.interface == own_utun_name`），严禁误删其他 VPN 的重叠路由；`vlan:<vlan_id>` 会话必须
  走独立的 `rollback_vlan(utun_name, owned_cidrs)` 清理路径，不得复用会无条件撤销全局
  `active_dns_lease`、`DARWIN_TUN_IPV4_ROUTES` 与 `snapshot_path` 的 `OsRouteDnsOps::rollback`。
  分层恢复契约：主进程正常退出、崩溃或 `SIGKILL` 触发控制 socket `EOF` 时，对应会话的
  `RollbackGuard` 立即卸载易失内核路由并释放 `utunN`（全局 TUN 同步经 `CFRelease` 撤除临时
  `SCDynamicStore` DNS 租约）；宿主机断电重启后易失路由与临时 DNS 已自然消失，冷启动自检负责精确
  恢复持久化在 `SCPreferences` 中的 `MacosSystemProxyManager` `SystemProxySnapshot`（含原始
  `bypass_domains` / `ExceptionsList`）以及 `OsRouteDnsOps::recover_stale()` 兼容的
  `/var/run/xp-tun-helper.dns-snapshot.json`。
- 所有活跃挂载及因本地重叠而挂起避让的 **Subnet Route Mount** 网段享有高于系统代理与任意
  **Routing Mode** 的最高优先级，同时严格遵守零 DNS 原则：
  - `MacosSystemProxyManager` 必须保留并合并原始 `svc.bypass_domains`、基础本地项
    `["127.0.0.1", "localhost", "*.local"]` 及活跃/避让挂起的组网 CIDR，并提供不覆盖
    `proxy-snapshot.json` 的增量 `update_bypass_domains` 方法；**System Proxy Mode** 关闭
    （`!snapshot_path.exists()`）时，`update_bypass_domains` 必须为 no-op（不得在无快照时调用
    `networksetup -setproxybypassdomains`），由 `ClientSession` 内存持有并在开启系统代理时传入
    `enable_for(&self, listen: SocketAddr, extra_bypass_domains: &[String])`（同步更新
    `bin/xp-client-desktop.rs` 调用点与 `system_proxy.rs` 单测），退出或卸载时按
    `SystemProxySnapshot` 精确还原；
  - 既有 `local_proxy.rs`（同时服务 **System Proxy Mode** 与 macOS **TUN Mode** 下按配置
    `mixed_listen` 启动的兼容本地代理；默认 `127.0.0.1:7890`，开启 LAN Sharing 时为 IPv4
    通配，启动失败会回滚 TUN 连接）在评估 **Routing Mode** 前，仅对**字面量 IP 目标**匹配活跃挂载或避让挂起
    的组网网段（零 DNS 查询，避免 `ALL_PROXY` 环境变量把重叠局域网送入公网代理）；在 `rule` 模式
    下若未标 `no-resolve` 的规则已触发惰性受控 `Resolver` 解析且结果命中上述网段，必须**强制覆
    盖 `Proxy` 或 `Reject` 规则决策**并**直接拨号已解析的 `IpAddr` 字面量**（不得把原始域名传给
    `protector = None` 的 `direct_connect_with_fallback`，以防触发 `dispatch.rs` 宿主明文
    `lookup_host`）；在 `global` 模式下域名目标维持零本地 DNS 查询，不额外发起解析；
  - 当本地混合代理拨号命中活跃挂载或避让挂起的组网 CIDR 时，作为 `SocketProtector` fail-closed 策
    略的**唯一显式豁免**，必须跳过 `IP_BOUND_IF` / `IPV6_BOUND_IF` 物理口绑定，使内核按路由表送入
    对应专网的 `utunN`（避让挂起时则自然落入物理局域网直连）。
- 两项路由冲突护栏与界面状态：
  - **本地同网段自动避让（含全局 TUN 网段）**：实时监听活跃物理网卡直连子网；按完整前缀相交判定
    （相等、子网与超网均算重叠，含 `virtual_ip*_cidr` 重叠）。除物理子网外，全局代理 **TUN Mode**
    启用时还必须将 `10.0.0.0/30`（`10.0.0.2 <-> 10.0.0.1`）纳入重叠避让，避免劫持 `10.0.0.1` 解析
    器 VIP。一旦已开启网段发生重叠，自动挂起其内核路由注入（保留在 `bypass_domains` 确保直连不误
    走公网代理）并标记避让状态，离开重叠网络后自动恢复挂载；
  - **跨专网重名子网互斥**：开启与另一已挂载生效网段 CIDR 重叠的条目时，拦截并提示确认后在同一事务内
    先卸载旧归属再挂载新归属。
- Inputs：Slint 开关操作、活跃物理子网变更事件与当前 **Client Ingress Mode**。
- Outputs：增量内核路由表项、零旁路且遵守零 DNS 的系统代理协同以及崩溃/重启后无残留的宿主状态。

### REQ-VLAN-ANDROID-MOUNT

- Android 终端以单个 `VpnService` `tun0` 接口复用既有 `ClientRuntime` 与多个 **Virtual LAN**，
  并保持终端禁止导出物理子网（`allow_subnet_export = false`）：
  - 在 `crates/xp-client/src/vlan/demux.rs` 提供平台无关 `SingleTunDemux`，按目的前缀最长匹配
    将命中活跃挂载网段的裸 IP 包与 `ClientRuntime` `smoltcp` 分流；对发往各专网的报文执行无状
    态 `virtual_ip <-> tun_local_ip` 地址重写与 RFC 1624 校验和增量更新（覆盖 IPv4 头、TCP、
    UDP、ICMPv6 及 ICMPv4 差错报文内嵌头），使多专网在单一 `tun0` 上通过 **Virtual LAN Hub**
    反向路径过滤且不干扰公网代理流量；
  - 在 `crates/xp-client/src/vlan/tcp_dial.rs` 提供进程内用户态 `SmoltcpVlanDialer` 接入
    `local_proxy.rs`：因 Android `VpnService` 通过 `addDisallowedApplication(packageName)` 豁免
    自身进程以防回环，使用 `setHttpProxy` 的浏览器/应用访问已挂载组网 CIDR 时由
    `SmoltcpVlanDialer` 直接注入 `SingleTunDemux`（跳过 `VpnService.protect`），而本地重叠避让
    挂起的 CIDR 仍回退 `direct_connect_ip_unprotected` 直走物理 Wi-Fi；
  - 客户端首次启动在私有 `filesDir/config.json` 持久化 Ed25519 设备种子并随订阅拉取携带
    `X-XP-Client-Peer-Key`；实时同步 `ConnectivityManager` `LinkProperties` 物理子网，联合
    `10.0.0.0/30` 执行本地重叠自动避让与跨专网冲突互斥；仅 IPv4 路由变化时热更新
    `DemuxTable` 不中断 VPN，仅当 IPv6 组网路由集合或有效 MTU 上限变化时触发 `XpVpnService`
    重建隧道并下发 `fd00:5850::2/126` 与对应 IPv6 路由；
  - `ClientSession::connect` 必须将活跃 `SocketProtector`（Android 为
    `VpnService.protect(fd)`）同步通知给 `VlanManager`，保证组网 Hub 出站连接始终受保护不回
    环。
- Inputs：Slint 组网开关、Android `VpnService` `tunFd` / `protect(fd)` 与物理 `LinkProperties`。
- Outputs：单 TUN 多专网 L3 互访（TCP/UDP/真 ICMP）、HTTP 代理协同以及重叠避让后的无残留状态。

## Verification

### VER-VLAN-CONTROL-PROJECTION

- Method：通过控制面单元测试与 HTTP/API 集成测试覆盖 `PersistedState` 双栈 `virtual_ip*_cidr`
  （含 `/29`、`/120` 与自动主机 IP 分配）及 `exported_subnets` 禁配前缀/同专网互斥校验、跨专网
  重叠导出子网放行、跨 `User` 编入与单 `public_key` 跨用户冲突拒绝、两层能力预检（旧在线 Voter 缺
  `admin.virtual-lan-v1` 返回 `409 coordinated_upgrade_required`；不可达且无 `<= 24h` 报告返
  回 `503 staged_join_capability_unavailable`；混合集群含容器/`Xray` Voter 但目标 Hub 合格时放
  行；目标 Hub 为容器/`Xray`/不可达返回 `409 hub_node_not_eligible` 且不回退 24h 旧报告）、
  `PATCH hub_node_id` 迁移（返回 `peers_missing_hub_membership`）、`PATCH` 新增第二地址族自动
  补配、`user_missing_hub_membership` 审批拒绝与事后撤回成员不阻塞、
  `BeginMembershipOperation { kind: RemoveNode }` 拦截（在移出 Raft 成员前返回
  `virtual_lan_hub_assigned`，覆盖 `delete_endpoints=true`、驱逐、退役与恢复路径）及活跃
  `RemoveNode` 期间并发指派 Hub 拒绝、
  `xp-ops runtime switch --to xray` 拒绝、降级预检 `prepare-virtual-lan-downgrade`（HTTP `409`
  `virtual_lan_downgrade_not_ready` / CLI 退出码 `7`）与 `control_cutover.rs` `version < 5` 拦
  截、删除 `User` 级联清理、内部扇出 `/api/admin/_internal/virtual-lans/candidates`（`5s`/
  `1 MiB`、未知 `user_id` 返回 `404`、部分失联降级）、手动录入公钥、`hub_endpoint_ids` 过滤（含
  Hysteria2 `advertise_host`）与确定性排序、OpenWrt `config.json` 32B seed 存储与
  `daemon_util.rs` `redact`/`reject_redacted`、无公钥头 `projection-v1.json` 与带公钥头
  `projection-v1-vlan.json`（自身 `exported_subnets` 不含 `label`）双夹具断言及 `generation` 变
  更检测。
- covers: `REQ-VLAN-CONTROL-DOMAIN`, `REQ-VLAN-ENROLL-PROJECTION`
- Pass condition：所有约束违例 100% 返回规定 HTTP 状态码/CLI 退出码与结构化错误码；跨节点候选去重
  聚合审批可用；双夹具各自通过严格键比对；`GET /api/config` 不泄露 OpenWrt 私钥。

### VER-VLAN-HUB-ISOLATION-QUOTA

- Method：启动真实 `xp-proxy`（`CONTROL_PROTOCOL_VERSION = 5`，快照含 `cluster_id`/`node_id`）
  加载两个 **Virtual LAN** 快照，复用既有 `VLESS + REALITY + XHTTP`（命令 `0x04` 管线化
  `CLIENT_HELLO`、`[0x00, 0x00]` 响应前缀、客户端独立连接及服务端完全绕开 `StreamOneSession`
  且在 `max_concurrency: 1` 下不饿死普通代理流、存量 H2 连接严格查 `VlanHubRegistry` `ArcSwap`
  已提交快照而非未提交 `TrafficContext` 成员集）与 `Hysteria2`（双向流 `0x402`、通道容量 `16`
  支撑 `/auth` 后突发、`/auth` 前超 `4` 条有界拒流与 `auth_rx` 等待消除交接竞态）端口，以统一 12 字节帧头接入多用户客户端，验证：① 错误私钥签名、
  外层未鉴权流量及外层/内层 `vlan_id` 不一致拒连；② 伪造 `src_ip`、跨专网互访、公网逃逸包、
  client slot 覆写及内层 IP 长度不符拦截；③ 传输 `1380` 字节 IPv6 满载报文及 `PING`/`PONG` 8B
  token 回显；④ 慢接收 Peer 触发 `256` 帧 / `512 KiB` drop-oldest 不影响其他 Peer；⑤ 转发
  `L3_PACKET` 净荷的 `uplink`/`downlink` 精确归属（排除 12B 头/心跳/丢弃），候选快照失败回滚不
  误踢健康会话，新建被禁连接外层 fail-closed 拒连，存活 `VLESS XHTTP` 会话在 `commit()` 后主动
  收到 `membership_banned` / `peer_revoked`，`Hysteria2` 会话重绑断开重连后立即收到 `0x402` 握手
  期 `ERROR_CLOSE`（撤权/移除）或 `/auth` 非 `233` 拒绝（**Quota Ban**），客户端均按退避/冷却收
  口。
- covers: `REQ-VLAN-HUB-RELAY`
- Pass condition：零新增公网端口；违例/畸形帧 100% 丢弃并计数；`1380` 字节 IPv6 报文端到端完整；
  慢对端不引发内存失控；配额记账与新建/活跃封禁语义完全一致。

### VER-VLAN-DEMUX-SUBNET-EXPORT

- Method：使用内存 `PacketIo` 对验证 `VlanRouter` 独立于 `ClientSession::disconnect`（未选公网出口
  但 `hub_endpoint_ids` 非空时组网持续运行，而 `hub_endpoint_ids` 为空时对应专网挂起并报
  `missing_hub_membership`）、离线 IP 无伪造 `Echo Reply`、超 `payload_mtu` IPv6/DF=1 以
  `virtual_ip*` 回送 `Packet Too Big`/`Fragmentation Needed`、`SocketProtector` 失败
  fail-closed；在 Linux 隔离网络命名空间（`agent-vm`）中模拟 `fw4` 默认拒绝 forward 链（含存量升
  级补建 `xp_vlan`/`xpv+` zone 与 `xp-client-uninstall` 清理）及
  `ip rule pref 5215 iif br-lan lookup 100`，验证非特权 `core` 经 `control.rs` v2 `SCM_RIGHTS`
  （`1 MiB` `Prepare` 快照不截断、`AttachVlanTun`/`DetachVlanTun`）热挂载及跨 `core` 升级自动
  重挂 `xpv*`、双栈 `ip -4/-6 rule pref 5200 lookup 101`（含 `virtual_ip*_cidr`）、两专网同导出
  网段混用 `masquerade` 与 `preserve_source` 无串扰以及站到站 `exported_A -> exported_B` 在
  `masquerade` 模式下正确 SNAT（匹配 `(iifname xpvN, daddr <exported_cidr>, oifname != xpvN)`）、
  本机 `virtual_ip*` ping 及 `10.99.0.9/32`/`br-lan` 冲突检测，同时断言 macOS 构建拒绝子网导出。
- covers: `REQ-VLAN-PACKET-DEMUX`
- Pass condition：双栈组网 TCP/UDP/真 `ping` 与导出端 `virtual_ip*` 均双向可达；`br-lan` 出站与
  `preserve_source` 回包不被 `pref 5215` 劫持或被 `fw4` 拒绝；`core` 零 `CAP_NET_ADMIN` 且升级/
  热挂载不中断 `xp0`；停机与卸载后 `pref 5200`、`table 101`、`table inet xp_client_vlan`、
  `xp_vlan` 与 `xpv*` 零残留。

### VER-VLAN-MACOS-ROUTE-MOUNT

- Method：在单元状态机与真实 macOS 宿主上验证：① 仅开组网网段时不注入 `DARWIN_TUN_IPV4_ROUTES` 或
  默认覆盖路由、不注册 `SCDynamicStore` 全局通配 DNS 或写入 `/etc/resolver/*`；② `tun_helper.rs`
  多会话（`proxy` 与两个 `vlan:<id>` 共存）、`HelperResponse::Status` 多会话返回、
  `detect_foreign_tun_route(&[String])`（覆盖 `preflight`/`apply` 与桌面入口）排除自身组网
  `utunN` 且关闭单一专网 `rollback_vlan` 不撤除全局 DNS 租约；③ **并发挂载两个不同
  `virtual_cidr` 的 Virtual LAN 并同时开启全局代理 TUN Mode**，抓包验证各接口 `src_ip` 严格匹
  配所属 `virtual_ip` 且通过 Hub RPF；④ 开关单条异地网段路由不重建 `utunN`、不断开其余活跃 TCP
  流，且双栈 `delete_owned_vlan_route`（`-inet6` / `-interface <utunN>` 严格接口匹配）不误删
  他方 VPN 重叠路由；⑤ **System Proxy Mode**（含 `global` 及 `ALL_PROXY`）与 **TUN Mode**
  按配置 `mixed_listen`（默认 `127.0.0.1:7890`，开启 LAN Sharing 时为 IPv4 通配）下验证
  字面量 IP（含活跃与避让挂起网段）最高优先级且豁免 `IP_BOUND_IF`、
  `global` 域名零额外本地 DNS 查询、`rule` 模式已解析 IP 命中时强制覆盖 `Proxy`/`Reject` 并直
  拨 `IpAddr` 字面量（无宿主明文 `lookup_host`）；⑥ `MacosSystemProxyManager` 保留合并原始
  `bypass_domains`、`update_bypass_domains` 在系统代理关闭时为 no-op 不污染快照，并实测
  IPv4/IPv6 CIDR 在 `ExceptionsList` / `NO_PROXY` 中的兼容性；⑦ 物理子网相等/子网/超网重叠（含 `virtual_cidr` 与全局 TUN
  `10.0.0.0/30`）自动挂起并保留 `bypass_domains`、跨专网重叠互斥切换；⑧ `keychain.rs` stdin 私钥
  读写无 `argv` 泄密且锁定时 fail-closed 不回退 `0600`；⑨ `SIGKILL` 后 `EOF` 清理 `utunN`/路由与
  临时 `SCDynamicStore` 租约，模拟重启后恢复 `SystemProxySnapshot` 与
  `/var/run/xp-tun-helper.dns-snapshot.json`。
- covers: `REQ-VLAN-MACOS-MOUNT`
- Pass condition：双专网与全局 TUN 并发下零 RPF 丢包且预检不被自身组网 `utunN` 拦截；单网段开关
  不断其余连接且不误删外部路由；原始白名单不丢失、`ALL_PROXY` 不劫持重叠局域网、Keychain 锁定不换
  钥；`SIGKILL` 与模拟重启后易失路由及持久 `SystemProxySnapshot` 均精确恢复。

### VER-VLAN-ANDROID-SINGLE-TUN

- Method：通过跨平台单元测试验证 `SingleTunDemux` 的 IPv4/IPv6 TCP/UDP/ICMP 校验和重算一致
  性、多专网最长前缀分流与 `VlanRouter` 反向路径放行；验证 `SmoltcpVlanDialer` 经
  `SingleTunDemux`、`VlanRouter` 与 mock Hub 完成端到端 TCP 请求/响应；验证
  `xp-client-android` 自动密钥生成、`X-XP-Client-Peer-Key` 上报、物理子网重叠避让、
  `VlanHostOverlay` 徽标与 `vlan_ipv6_routes` / MTU 收敛；使用 `cargo ndk` r30+ 构建
  `arm64-v8a` APK 并校验零 `aws-lc-sys` 与零未解析 C++ ABI 符号；在连接的一加手机（Android
  16）上配合隔离 v5 `xp` + `xp-proxy` 测试 Hub 与真实订阅，实测 Google、IP 查询网页、VM Demo
  服务（虚拟 IP 与导出网段）及远端/本地局域网服务。
- covers: `REQ-VLAN-ANDROID-MOUNT`
- Pass condition：所有校验和与端到端单测通过；APK 顺利安装并启动；手机同时通过真实订阅访问公
  网（Google 与查 IP 出口匹配代理节点）并经 Virtual LAN 访问 VM Demo（含真 ICMP）、导出子网与
  局域网 Demo 服务，`rpf_dropped == 0`。

## Related ADRs

- [ADR 0035：xp-proxy 独占节点入口运行时](../../adr/0035-xp-proxy-exclusive-node-runtime.md)
- [ADR 0045：xp-proxy 内的原生 Hysteria2](../../adr/0045-native-hysteria2-in-xp-proxy.md)
- [ADR 0046：TUN 入口取包接口](../../adr/0046-tun-entry-as-packet-seam.md)
- [ADR 0048：用户态栈选用 smoltcp](../../adr/0048-netstack-smoltcp.md)
- [ADR 0049：客户端 UDP 与 DNS 策略](../../adr/0049-client-udp-and-dns-policy.md)
- [ADR 0052：core 降权为独立账户，daemon 保留 root](../../adr/0052-core-privilege-split.md)
- [ADR 0053：托管客户端是订阅消费者](../../adr/0053-managed-client-is-not-a-cluster-node.md)
- [ADR 0054：客户端路由模式与规则引擎](../../adr/0054-client-routing-modes.md)
- [ADR 0056：桌面与移动端同进程 Slint 界面壳](../../adr/0056-in-process-slint-client-shell.md)
- [ADR 0057：客户端流量入口分层与出站套接字保护](../../adr/0057-client-ingress-modes-and-socket-protection.md)
- [ADR 0060：每专网独立 TUN 接口与 xp-proxy 组网承载](../../adr/0060-virtual-lan-packet-demux-and-hub-relay.md)
- [ADR 0061：单订阅公钥准入与 macOS 按需逐网段路由挂载](../../adr/0061-peer-key-enrollment-and-subnet-route-mounts.md)

## References

- `./IMPLEMENTATION.md`
- `./HISTORY.md`
- `./contracts/wire-protocol.md`
- `./contracts/http-apis.md`
- `../openwrt-client/SPEC.md`
- `../managed-client/SPEC.md`
- `../desktop-mobile-client/SPEC.md`
- `../node-quota-enforcement/SPEC.md`
- `../../../GLOSSARY.md`
