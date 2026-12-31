# ADR 0060：每专网独立 TUN 接口与 xp-proxy 虚拟局域网中继承载

## 状态

Accepted（2026-12-27）。扩展 [ADR 0046](0046-tun-entry-as-packet-seam.md)、
[ADR 0048](0048-netstack-smoltcp.md)、[ADR 0049](0049-client-udp-and-dns-policy.md) 与
[ADR 0052](0052-core-privilege-split.md) 在异地虚拟组网场景下的虚拟接口模型、特权边界与服务端
交换承载契约。

## 背景

既有 `xp-client` 将 `PacketIo` 读取的全部裸 IP 报文送入开启 `AnyIP` 的 `smoltcp`，并按
[ADR 0049](0049-client-udp-and-dns-policy.md) 仅终结和代理 TCP 与本地 53 端口 DNS，其余 UDP
回送 `ICMP Port Unreachable`。这一模型无法直接承载异地虚拟组网（**Virtual LAN**）：

- **macOS / XNU 路由选源限制**：XNU `route(8)` / `RTM_ADD` 不支持 Linux 式的逐路由首选源地址
  （`RTA_PREFSRC`）。若让多个 **Virtual LAN**（或与全局代理 TUN）共用单个 `utun`，内核发往非直连
  子网的出站包只会选取该 `utun` 的主 IP 作为 `src_ip`，在 Hub 严格反向路径校验（RPF）下会被全量
  丢弃。
- **Linux / OpenWrt 无地址 TUN 与 martian 限制**：现网 `xp0` 刻意不配内核地址
  （[ADR 0046](0046-tun-entry-as-packet-seam.md)），降权 `core` 进程不持 `CAP_NET_ADMIN`。若在
  用户态把下行包源地址改为宿主内网 IP 后写回 `xp0`，Linux 内核会按 martian 报文丢弃，且局域网主
  机回包会进入本机 `INPUT` 而非转发回 `xp0`。
- **服务端资源与运行时契约**：`xp` 控制面受 28/32 MiB PSS 告警阈值约束，容器与 `Xray` 节点不承
  载自定义原生协议扩展；此外 Hysteria2 QUIC Datagram 上限固定为 `1200` 字节，低于 IPv6 最小链
  路 MTU（`1280` 字节）。

## 决定

1. **每活跃专网独立 TUN 接口（与 `smoltcp` 完全解耦）**：为每个已启用的 **Virtual LAN** 分配独立
   的 TUN 接口（macOS 为 `utunN`，Linux/OpenWrt 为 `xpvN`），直接配置该专网分配的
   `virtual_ipv4` / `virtual_ipv6` 与净有效载荷 MTU（默认 `1380`，范围 `1280..=1400`），通过
   `PacketIo` 接缝接入平台无关的 `VlanRouter` 做完整三层 IP 透传（TCP、UDP 与真实端到端 ICMP）。
   原有公网代理 TUN（`xp0` 或全局代理 `utun` -> `smoltcp`）保持完全独立，凭借更长前缀路由与多专网
   自然共存；macOS 每专网 `utunN` 直接复用已合入的 `UtunPacketIo`
   （`crates/xp-client/src/unix_packet_io.rs`）与
   [ADR 0057](0057-client-ingress-modes-and-socket-protection.md)
   定义的 `IfIndexSocketProtector`（`crates/xp-proxy-core/src/socket_protect.rs`）；未来 Android
   单 `VpnService` `tunFd` 可经由 `DemuxPacketIo` 适配器接入 `VlanRouter` 而不改核心逻辑。
2. **`xp-proxy` Hub 多路复用承载、协议 v5 与降级守卫**：每个 **Virtual LAN** 锚定一台宿主机托管且
   运行 `xp-proxy` 的集群节点（**Virtual LAN Hub**），复用既有监听端口且零新增公网端口：
   - `VLESS + REALITY + XHTTP`：复用 `POST <configured_path>` 与标准 UUID 鉴权，以保留命令字节
     `0x04`（`XP_VLAN_MUX`）携带 `vlan_id` 发起组网流；客户端走独立连接，服务端授权 `0x04` 流
     完全绕开 `StreamOneSession::try_open_stream` 且不持有 `SessionPermit`，彻底豁免 XMUX
     的 `max_concurrency`、`c_max_reuse_times`、`h_max_request_times` 与 `h_max_reusable_secs`
     （受每连接最多 `4` 条未认证握手流与 Hub 容量上限约束）。
   - `Hysteria2`：在已鉴权 QUIC 连接上使用专用双向流 `FRAME_TYPE_XP_VLAN = 0x402`，在
     `crates/xp-transport/src/hysteria2_h3.rs` 的
     `<H3DispatchConnection as h3::quic::Connection<Bytes>>::poll_accept_bidi` 中与 `0x401` 并
     列劫持移交至每连接独立通道（容量 `16` 以匹配单 Hub 上限并容纳 `/auth` 后突发重连），并在
     `crates/xp-proxy/src/hysteria2_listener.rs` 中将 `/auth` 前排队的未认证 `0x402` 流严格限
     定为最多 `4` 条（超限直接丢弃/重置），等待 `auth_rx.wait_for(|v| v.is_some())`（受 `10s`
     `AUTHENTICATION_GRACE` 约束）以消除 `/auth -> 233` 后的交接竞态；严禁使用 `1200` 字节上
     限的 QUIC Datagram 承载 L3 报文。
   - `VLESS` 流在存量 H2 连接上新开时必须查询 `VlanHubRegistry` 内部持有的单一原子已提交快照
     （`ArcSwap`：含 `cluster_id`、`node_id`、`uuid -> user_id`、已授权 `(user_id, endpoint_id)`
     成员集合与 `virtual_lans` 转发表，仅在 `manager.activate()` / `commit()` 成功后更新），
     严禁读取 TCP accept 时克隆的旧 `users` 或 `start_snapshot_listeners` 在 `commit()` 前预先
     写入 `TrafficContext` 的未提交成员集（`TrafficContext` 仅承担 `uplink`/`downlink` 计数）。
   - 帧头包含版本号、标志位及 `src_peer_slot` / `dst_peer_slot` 供二期 P2P 演进预留。
   - `ProxySnapshot` 扩展 `cluster_id`、`node_id` 与 `virtual_lans` 必须将
     `CONTROL_PROTOCOL_VERSION` 递增至 **`5`**，沿用 `pair_cutover_required` 与
     `runtime_protocol_mismatch` 同版本成对升级/回滚契约。
   - 能力门控拆分为两层：控制面 schema 能力 `admin.virtual-lan-v1` 沿用既有 Voter 屏障（不可达
     Voter 允许回退 `<= 24h` 持久化报告，无报告返回 `staged_join_capability_unavailable`，不支持
     返回 `coordinated_upgrade_required`）；数据面能力 `ingress.vlan-hub-v1` 严格绑定
     `!is_container_runtime() && allows_native_proxy()`，仅在所选 **`hub_node_id`** 上执行实时预
     检且禁止回退 24 小时旧报告（不满足返回 `hub_node_not_eligible`）。含容器 follower 或 `Xray`
     节点的混合集群仍可在合格的宿主机 `xp-proxy` 节点上创建 **Virtual LAN**。节点删除拦截下沉
     至 `src/state/membership_operation.rs` 的 `BeginMembershipOperation { kind: RemoveNode }`
     （在移出 Raft voter/learner 前即返回 `virtual_lan_hub_assigned`，统一覆盖管理端删除、
     驱逐、退役与恢复路径），并在 `src/state.rs` `DeleteNode` 保留纵深校验；同时新增
     `ensure_virtual_lan_hub_mutation_is_allowed` 与 `ensure_endpoint_mutation_is_allowed` 并
     列拒绝在活跃 `RemoveNode` 期间将目标节点指派为 Hub（`NodeLifecycleOperationActive`）。
     切换 `xray` 同样拒绝（`virtual_lan_hub_assigned` / `virtual_lan_state_unreadable`）。降
     级回旧版前必须执行 `xp-ops xp prepare-virtual-lan-downgrade --apply --yes`
     （`virtual_lan_downgrade_not_ready`）。
3. **`VlanHubRegistry` RPF、主动踢除与配额归属**：Hub 在每专网隔离路由表内按 `dst_ip` 最长前缀投
   递并严格丢弃未命中或跨专网报文（禁止回退宿主公网路由）。发包前执行同族反向路径校验（`src_ip` 须
   等于 Peer 虚拟 IP 或获批 **Exported Subnet**）。成功转发的 `L3_PACKET` 净荷字节计入发送方承载端
   点的 `uplink` 与接收方承载端点的 `downlink`（`(user_id, endpoint_id)` **Membership**；不含
   12B 帧头、心跳与丢弃帧）。`VlanHubRegistry::reconcile_snapshot` 仅在
   `manager.activate()`（`commit()`）成功后执行，避免候选快照失败回滚误踢健康会话：针对新建连接，
   被禁 **Membership** 在外层鉴权阶段 fail-closed 拒连；针对存量活跃会话，存活的 `VLESS XHTTP` 流
   由 `VlanHubRegistry` 立即主动发送 `ERROR_CLOSE`（`membership_banned` / `peer_revoked` /
   `vlan_removed`）并断开，而 `Hysteria2` 连接按 `AGENTS.md` 由 `replace_listeners` 的
   `stop_all()`（`endpoint.close(0, b"shutdown")`）重绑断开，客户端重连到已提交新快照后立即收
   到握手期 `ERROR_CLOSE`（撤权/移除）或外层 `/auth` 非 `233` 拒绝（**Quota Ban** / 成员撤
   回）。受 64 MiB 节点预算约束，限定每 Hub 最多 `16` 个专网、每专网 `64` Peer、每 Peer `16` 导
   出子网及 `256` 帧 / `512 KiB` drop-oldest 队列。
4. **Linux / OpenWrt 物理子网导出特权边界（限定扩展 ADR 0046 / 0052）**：仅 Linux / OpenWrt
   `xp-client` 可承担 **Exported Subnet** 转发，macOS 严禁导出物理子网。`core` 仍保持完全降权
   （`xp-client` 账户，零 `CAP_NET_ADMIN`）；root `daemon` 负责创建带 `virtual_ip*` 的 `xpv*` 接
   口（补齐 `packet_io/linux.rs` 内核配地址能力），递增 `crates/xp-client/src/control.rs`
   `PROTOCOL_VERSION` 至 `2` 并抽离带 `max_frame_bytes` 参数的共享 Unix `scm_rights` 帧编解码
   （macOS Helper 保持 `16 KiB`，OpenWrt `control.rs` 保持 `1 MiB` 以承载完整 `Prepare` 快
   照），以 **`SCM_RIGHTS`**（`AttachVlanTun` / `DetachVlanTun`）在运行期动态交付与撤销 `xpvN`
   fd，同时由 `daemon` 持有主 fd 跨 `core` 升级自动重挂，无需重启 `core` 或中断 `xp0`。
   - **OpenWrt `fw4` 与双栈策略路由共存**：`90-xp-client-firewall` 仅首装执行，因此安装包与升级/
     启动钩子均须幂等确保匹配 `xpv+` 的独立 UCI 防火墙 zone `xp_vlan`（与 `lan` 双向 `forward`，
     `masq='0'`，原有 `xp` zone 不变），并同步更新 `xp-client-uninstall` 清理 `xp_vlan` 及其转
     发项。root `daemon` 将活跃组网路由（含 `virtual_ip*_cidr` 与挂载的远端导出子网）写入
     `table 101`，同时挂接优先级高于 `pref 5215 iif br-lan lookup 100` 的双栈规则
     **`ip -4 rule pref 5200 lookup 101`** 与 **`ip -6 rule pref 5200 lookup 101`**（及按需开启
     `net.ipv6.conf.all.forwarding=1`），避免局域网出站与 `preserve_source` 回包被劫入 `xp0`，不
     改动 `table 100` 与 `xp-client-routing`。
   - **子网 NAT 隔离表**：当存在导出子网时，root `daemon` 启用内核转发并独占管理
     **`table inet xp_client_vlan`** nftables 表（同地址族 `postrouting masquerade` 匹配
     `(iifname xpvN, daddr <exported_cidr>, oifname != xpvN)`，依靠每专网独立 `xpvN` 隔离不同
     专网混用 `masquerade` 与 `preserve_source` 并支持站到站 `exported_A -> exported_B` 转发
     的 SNAT；在无 `fw4` 的普通 Linux 上同时补齐 `xpv* <-> exported_cidr` 与
     `established,related` 的 `forward` 放行），停止或撤权时确定性移除 `pref 5200`（IPv4/
     IPv6）、`table 101` 与该 nftables 表。

## 备选方案

- **在 macOS 单 `utun` 上做每专网无状态 1:1 源/目的 IP 改写**：需重写 L3/L4 校验和及 ICMP 差错内嵌
  报文并维护虚拟地址映射，极易引入校验错误与端到端诊断失真，不如每专网独立 `utun` 原生简洁。
- **在用户态将 Linux 入站导出包 `src_ip` 改为内网 IP 后写回 TUN**：触发 Linux martian 丢弃且回包落入
  宿主 `INPUT`，内核路径不可通，不采纳。
- **用 Hysteria2 QUIC Datagram 承载 L3 报文**：现网 `MAX_DATAGRAM_FRAME_SIZE = 1200` 无法容纳
  IPv6 最小 MTU（`1280` 字节）及 `1380` 净载荷，不采纳。
- **首期实现 P2P UDP 打洞直连，或由 `xp` / `Xray` 容器节点担任 Hub**：前者复杂度过高，后者破坏
  28/32 MiB 控制面内存预算或容器单运行时契约，均不采纳。

## 后果

- 多 **Virtual LAN** 与全局代理 TUN 并发时由内核原生保证正确的源 IP 选择、本机 `virtual_ip` 应答与
  TCP MSS 收敛，不再受限于 XNU 缺乏 `RTA_PREFSRC` 或 Linux 无地址 TUN。
- 复用 `REALITY` 与 `Hysteria2` 监听端口实现零新增公网端口，同时遵守 `CONTROL_PROTOCOL_VERSION = 5`
  成对升级与 Raft 降级预检纪律。
- Hysteria2 节点在 `ProxySnapshot` 触发全量 listener 重绑时会引起在途 QUIC 组网会话短暂重连；
  VLESS XHTTP 组网流仅在对应用户被 **Quota Ban**、吊销或端口配置变动时由 `VlanHubRegistry` 断开。
- 完整线协议细节见
  [wire-protocol.md](../specs/virtual-lan/contracts/wire-protocol.md)。
