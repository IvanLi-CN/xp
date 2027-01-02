# Virtual LAN 线协议与 Hub 控制契约

> 本文是 `docs/specs/virtual-lan/SPEC.md` 的配套接口契约，固定复用传输锚点、挑战握手、二进制
> 帧头、资源上界与控制协议版本边界。

## 1. 传输复用锚点（零新增公网端口）

- **`vlan_id` 格式**：ASCII 正则 `[a-z0-9][a-z0-9_-]{0,63}`（最长 64 字节）。若外层承载头携带的
  `vlan_id`（VLESS 域名目标或 Hysteria2 `0x402` 前缀）与 `CLIENT_HELLO.vlan_id` 不一致，Hub
  必须返回 `ERROR_CLOSE(protocol_error)` 并立即关闭流。
- **`VLESS + REALITY + XHTTP`**：复用既有 `POST <configured_path>` XHTTP stream-one 路径与标准
  VLESS UUID 用户鉴权；扩展 `crates/xp-proxy-core/src/vless.rs` 放行保留命令字节 `0x04`
  （`XP_VLAN_MUX`），域名目标填写 `vlan_id`，端口固定为 `0`（区别于 `0x01` TCP、`0x02` UDP 与
  `0x03` MUX，不与 Xray 或 Mihomo 现有流量碰撞）。
  - 客户端可在 VLESS 请求头后紧随管线化发送 `CLIENT_HELLO`，随后等待服务端先返回标准 2 字节
    VLESS 响应前缀 `[0x00, 0x00]`（与 `xhttp_h2.rs` 一致）及 `SERVER_CHALLENGE`。
  - 客户端 `0x04` 组网流使用独立 REALITY + XHTTP 连接，绕开 `RealityPool` 的 XMUX 复用池；服务
    端 `xhttp_h2.rs` 对已鉴权 `0x04` 流完全绕开 `StreamOneSession::try_open_stream` 且不持有
    `SessionPermit`（彻底豁免 `max_concurrency`、`c_max_reuse_times`、`h_max_request_times`
    与 `h_max_reusable_secs`，避免长驻组网流饿死普通代理流），同时限制单连接最多 `4` 条并发未
    认证握手流与 Hub 容量硬上限；若因对端或中间链路断开，客户端按有界退避重连。
  - `xhttp_h2` 受理存量 H2 连接上新开的 `0x04` 流时，必须查询 `VlanHubRegistry` 内部持有的单一
    原子已提交快照（`ArcSwap`，含 `cluster_id`、`node_id`、`uuid -> user_id`、已授权
    `(user_id, endpoint_id)` 成员集与 `virtual_lans` 转发表；仅在 `manager.activate()` /
    `commit()` 成功后整体切换）完成鉴权，严禁依赖 TCP accept 时克隆的旧 `users`，也严禁读取
    `start_snapshot_listeners` 在 `commit()` 前预先同步至 `TrafficContext` 的未提交成员集
    （`TrafficContext` 仅承担 `uplink`/`downlink` 计数）。
- **`Hysteria2`**：在已完成 `HTTP/3 /auth -> 233` 鉴权的 QUIC 连接上，客户端发起一条专用双向
  QUIC 流，首帧写入 varint 帧类型 `FRAME_TYPE_XP_VLAN = 0x402`，紧随 varint 长度前缀编码的
  `vlan_id`。必须扩展 `crates/xp-transport/src/hysteria2_h3.rs` 的
  `<H3DispatchConnection as h3::quic::Connection<Bytes>>::poll_accept_bidi` 与 `0x401` 并列劫
  持 `0x402` 流写入每连接独立通道（容量 `16` 匹配单 Hub 上限以容纳 `/auth` 后突发重连）；同时
  `crates/xp-proxy/src/hysteria2_listener.rs` 的 `0x402` 消费端必须将 **`/auth` 前排队流严格限
  制为最多 `4` 条**（超限直接丢弃/重置以防未认证内存耗尽），并等待
  `auth_rx.wait_for(|v| v.is_some())`（受 `10s` `AUTHENTICATION_GRACE` 约束），不可沿用
  `relay_hijacked` 未认证即 `continue` 丢流的做法，从而消除 `/auth -> 233` 后的交接竞态。禁止
  使用 Hysteria2 QUIC Datagram 承载三层组网报文，因为其现行 `MAX_DATAGRAM_FRAME_SIZE = 1200`
  低于 IPv6 最小链路 MTU（`1280` 字节）。

## 2. 四步 Ed25519 挑战-应答握手

握手期与握手完成后的所有消息统一复用第 3 节的 12 字节大端序二进制帧头（握手期 `src_peer_slot`
与 `dst_peer_slot` 均填 `0`）：

1. `CLIENT_HELLO`（`0x10`）：
   `[proto_ver: u8 (1)][vlan_id_len: u16 BE][vlan_id: UTF-8][peer_public_key: 32B]`
   `[client_nonce: 32B]`
2. `SERVER_CHALLENGE`（`0x11`）：`[server_nonce: 32B]`
   - **新建连接 vs 活跃会话与快照提交时序（`Quota Ban` / 撤权）**：
     - `VlanHubRegistry::reconcile_snapshot` 必须严格在 `manager.activate()`（`commit()`）成
       功后调用，禁止在 `commit()` 前推送 `peer_revoked`/`vlan_removed`，确保候选快照失败回滚
       不误踢健康会话；
     - 新建连接时，`ProxySnapshot.memberships` 已省略被禁的 `(user_id, endpoint_id)`
       （`traffic.rs`），外层鉴权直接 fail-closed 拒连（`xhttp_h2` 回 HTTP `400`，
       `hysteria2_listener` 在 `/auth` 阶段排除该用户），不发送 `[0x00, 0x00]` 也不区分封禁与
       非成员；
     - 新建连接外层 **Effective Membership** 合法但组网未获准、已吊销或协议违例时，Hub 发送
       `ERROR_CLOSE`（`0x04`，携带 `peer_revoked`、`vlan_removed` 或 `protocol_error`）后关
       流；
     - **活跃 `VLESS XHTTP` 长会话**（存量 H2 连接不受 listener accept 循环替换影响）在
       `commit()` 后由 `VlanHubRegistry` 立即主动发送 `ERROR_CLOSE`（`membership_banned` /
       `peer_revoked` / `vlan_removed`）并关流；
     - **活跃 `Hysteria2` QUIC 会话**依 `AGENTS.md` 由 `replace_listeners` 的
       `runtime.stop_all()`（`endpoint.close(0, b"shutdown")`）重绑断开，客户端重连至已提交新
       快照后立即收到 `0x402` 握手期 `ERROR_CLOSE`（撤权/移除）或外层 `/auth` 非 `233` 拒绝
       （**Quota Ban** / 成员撤回）。
3. `CLIENT_AUTH`（`0x12`）：`[signature: 64B]`
   - 统一在 `crates/xp-proxy-core` 复用既有 `ring = "0.17"`（`Ed25519KeyPair::from_seed_unchecked`
     与 `UnparsedPublicKey::new(&ED25519, ...)`），客户端私钥存储为 32B 原始 seed 的无填充
     base64url（43 个 ASCII 字符）。
   - 使用设备 Ed25519 私钥对规范 transcript 签名，字节布局严格固定为：原始 15 字节 ASCII 域标签
     `b"xp-vlan-auth-v1"`（无长度前缀）+ 5 个 `u16 BE` 长度前缀 UTF-8 字符串（`cluster_id`、
     `hub_node_id`、`endpoint_id`、`vlan_id`、`user_id`）+ 3 个原始定长 32 字节字段
     （`peer_public_key`、`client_nonce`、`server_nonce`，无长度前缀）。
   - 双端各自从权威来源取得上下文：客户端取自投影 `virtual_lans[]`（含 `cluster_id`、
     `hub_node_id`、`user_id`、`vlan_id`），Hub 服务端取自 v5 `ProxySnapshot`（含 `cluster_id`、
     `node_id` 及各 Peer 条目的 `user_id`、`peer_id`、`public_key`）。
4. `SERVER_READY`（`0x13`）：
   `[assigned_peer_slot_id: u32 BE][payload_mtu: u16 BE][keepalive_secs: u16 BE]`
   - `SERVER_READY` 直接依赖外层 REALITY / Hysteria2 TLS 服务端认证，不附加冗余内层签名。
   - 握手成功后，若同 `(vlan_id, peer_public_key)` 存在旧会话，Hub 原子替换旧句柄并关闭旧流。

## 3. 统一 12 字节二进制帧头与校验

握手期与数据期的全部报文均采用大端序定长帧头：

```text
[frame_len: u16 BE][version_flags: u8][frame_type: u8]
[src_peer_slot: u32 BE][dst_peer_slot: u32 BE][payload]
```

- `frame_len`：仅计 `payload` 字节数。握手帧（`0x10..=0x13`）与 `ERROR_CLOSE`（`0x04`）上限为
  `1024` 字节；`L3_PACKET`（`0x01`）上限为协商的 `payload_mtu`（不超过 `1400` 字节）。
- `version_flags`：高 4 位为协议版本号（固定 `1`），低 4 位为保留标志位。
- `frame_type`：
  - `0x01`：`L3_PACKET`（握手后，完整 IPv4 或 IPv6 裸数据报）
  - `0x02`：`PING`（握手后，任一端可发起；固定 8 字节 `u64 BE` token）
  - `0x03`：`PONG`（握手后，原样回显 `PING` 的 8 字节 `u64 BE` token）
  - `0x04`：`ERROR_CLOSE`（外层鉴权后可用，`[reason_len: u16 BE][reason_code: UTF-8]`，原因码
    取 `peer_revoked`、`vlan_removed`、`membership_banned` 或 `protocol_error`）
  - `0x10`：`CLIENT_HELLO`（握手期）
  - `0x11`：`SERVER_CHALLENGE`（握手期）
  - `0x12`：`CLIENT_AUTH`（握手期）
  - `0x13`：`SERVER_READY`（握手期）
- **Slot 规则**：握手期 `src_peer_slot` / `dst_peer_slot` 填 `0`；数据期客户端发送 `L3_PACKET`
  时填自身 `assigned_peer_slot_id`（或 `0`）与 `dst_peer_slot = 0`，Hub 忽略客户端所填 slot 并始终
  按已鉴权发送方与目的 Peer 查表结果覆写后再转发。
- **内层 IP 长度校验**：Hub 与客户端收包时必须校验 `frame_len >= 20`（IPv4）或 `>= 40`（IPv6），
  且 `frame_len` 精确等于 IPv4 Total Length 或 IPv6 Payload Length + 40；不符则丢弃并记入畸形计
  数。

## 4. MTU、计费口径与 64 MiB 节点资源上界

- **有效载荷净 MTU**：默认 `1380` 字节，允许配置范围 `1280..=1400` 字节（满足 IPv6 `1280` 最小
  链路 MTU，并在标准 `1500` WAN MTU 下预留不少于 `120` 字节隧道与封装开销）。该值直接设为每专
  网独立 TUN 接口（`utunN` / `xpvN`）的 MTU，由协议栈自动收敛 TCP MSS 与 IP 分片。
- **流量计费口径**：仅统计成功转发的 `L3_PACKET` **载荷字节数**（排除 12 字节帧头、`PING`/
  `PONG`、RPF 丢弃、畸形及 `drop-oldest` 丢弃帧）。Hub 受理 Peer A 的合法帧时计入 Peer A 所属
  `(user_A, endpoint_A)` 的 `uplink`；向 Peer B 的出站流成功写出时计入 Peer B 所属
  `(user_B, endpoint_B)` 的 `downlink`。
- **Hub 容量与背压硬上限**：
  - 单 Hub 节点最多承载 `16` 个 **Virtual LAN**；
  - 单 **Virtual LAN** 最多容纳 `64` 个 **Virtual LAN Peer**；
  - 单 **Virtual LAN Peer** 最多获批 `16` 条 **Exported Subnet**；
  - 每个在线 Peer 出站发送队列上限为 `256` 帧或 `512 KiB`，满时采用 **drop-oldest** 丢弃最旧
    帧，防止单个慢对端拖垮 Hub 进程内存；
  - 心跳周期 `25s`，空闲会话超时 `75s`。

## 5. 控制协议版本与升级边界

- 在 `ProxySnapshot` 中新增 `cluster_id`、`node_id` 与 `virtual_lans` 转发表项（每个 Peer 条目
  含 `user_id`、`peer_id`、`public_key`、虚拟 IP 及导出子网）时，必须将 `xp-proxy-core` 的
  `CONTROL_PROTOCOL_VERSION` 从 `4` 递增至 **`5`**。
- `xp` 与 `xp-proxy` 严格维持同版本成对升级与回滚边界：`xp-ops upgrade` 触发
  `pair_cutover_required` 交由校验后的目标驱动成对切换；运行时切换与部署预检继续执行
  `runtime_protocol_mismatch` 拒绝。
- 本地状态迁移完成后，若升级前 `xp` 早于 `local_storage_meta_text.min_rollback_version`，
  local-state rollback gate 阻止恢复旧 `xp` 与旧 `xp-proxy`，升级保留目标二进制、停止 `xp`
  并保留事务备份供人工恢复。
- 降级回不含 Virtual LAN 的旧版 `xp` 前，必须先冻结变更、移除全部 **Virtual LAN** 配置并执行
  `xp-ops xp prepare-virtual-lan-downgrade --apply --yes`（基于 Raft snapshot 与 purge）；若仍存在
  不兼容状态、快照或 WAL，HTTP 返回 `409`（`error.code == "virtual_lan_downgrade_not_ready"`），
  `xp-ops xp prepare-virtual-lan-downgrade` 与 `src/ops/upgrade/control_cutover.rs`（覆盖
  `version < 5` 及省略探针 `None`）均以退出码 `7` 与前缀 `virtual_lan_downgrade_not_ready:` 阻
  断。
