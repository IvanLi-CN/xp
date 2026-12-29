# 虚拟局域网与 macOS 逐网段路由挂载实现状态

> 当前有效规范仍以 `./SPEC.md` 为准；这里记录实现覆盖、分阶段交付顺序、已知边界与遗留差距，
> 避免将任务进度混入规范正文。

## Current Status

- Implementation: not started
- Lifecycle: active
- Catalog note: L3 + macOS

## Implementation Coverage

- `REQ-VLAN-CONTROL-DOMAIN`：未开始（计划在 `src/domain/`、`src/state.rs`（`PersistedState` 与
  `DeleteNode` 拦截）、`src/http/join_capability.rs`、`src/ops/` 与 Web Admin 新增双栈
  **Virtual LAN**、**Virtual LAN Peer** 状态、地址池互斥与单用户公钥归属校验、拆分式
  `admin.virtual-lan-v1` / 实时 `ingress.vlan-hub-v1` 预检、`prepare-virtual-lan-downgrade` 与
  `xp-proxy` Hub 守卫）。
- `REQ-VLAN-ENROLL-PROJECTION`：未开始（计划在 `crates/xp-client` 实现 `config.json` 密钥存储、
  `daemon.rs` `redact`/`reject_redacted` 与公钥头上报，在 `src/http/` 新增多节点 **Peer
  Candidate** 扇出聚合、手动录入、单设备跨专网吊销并同步 `managed-client` 投影契约与双夹具断言）。
- `REQ-VLAN-HUB-RELAY`：未开始（计划在 `crates/xp-transport`（`hysteria2_h3.rs`）、
  `crates/xp-proxy-core`（`vless.rs`、`control.rs`）、`crates/xp-proxy` 与
  `src/native_proxy_supervisor.rs` 递增 `CONTROL_PROTOCOL_VERSION = 5`，落地 VLESS `0x04` /
  Hysteria2 `0x402` 复用流、挑战握手、12 字节帧头、RPF、`VlanHubRegistry` 实时鉴权/主动撤权断
  流、队列背压与 `L3_PACKET` 净荷记账）。
- `REQ-VLAN-PACKET-DEMUX`：未开始（计划基于已落地的 `xp-proxy-core::socket_protect` 与
  `crates/xp-client/src/unix_packet_io.rs`，在 `crates/xp-client` 实现独立于 `ClientSession`
  `connect`/`disconnect` 的 `VlanManager` / `VlanRouter`、`control.rs` v2 + 共享 `scm_rights`
  （`AttachVlanTun` / `DetachVlanTun`）热挂载、`packet_io/linux.rs` 配地址，以及
  `packaging/openwrt` 的 `xp_vlan`（`xpv+`）zone 升级/卸载迁移、双栈 `pref 5200 lookup 101` 路
  由豁免与隔离 `table inet xp_client_vlan` 导出转发）。
- `REQ-VLAN-MACOS-MOUNT`：未开始（计划基于已落地的 `crates/xp-client-ui`（`platform.rs` 组网钩
  子与 Slint 视图）、`ClientRuntime` / `ClientSession`、`local_proxy.rs` 与
  `crates/xp-client-macos`（`tun_helper.rs` 多会话 + `delete_owned_vlan_route`、`net_route.rs`
  `&[String]` 排除集合、`system_proxy.rs` 原始白名单合并 + `update_bypass_domains`、`keychain.rs`
  锁定 fail-closed 与 `bin/xp-client-desktop.rs`）落地逐网段增量挂载、零 DNS 最高优先级保护豁免
  及冲突护栏）。

## Coverage / rollout summary

- **主干基线对齐**：`desktop-mobile-client`（PR #594，`3ff134f8`）已合入 `origin/main`；
  `GLOSSARY.md` 与 `docs/specs/README.md`（`[68]` / `[69]`）已完成对齐无冲突。
- **无循环依赖的四阶段实施顺序**：
  1. `src/` 与 `web/`：`PersistedState` 领域模型、状态机 `DeleteNode` 拦截、
     `join_capability.rs` 两层能力检查、Raft 降级预检（`prepare-virtual-lan-downgrade`）、多节点
     候选扇出聚合、Web Admin 组网管理页以及 `managed-client/SPEC.md` / `projection-v1.json` +
     `projection-v1-vlan.json` / `client_projection_tests.rs` 投影同步；
  2. `crates/xp-transport`、`crates/xp-proxy-core`、`crates/xp-proxy`、
     `src/native_proxy_supervisor.rs` 与 `src/ops/`：协议 v5 升级、VLESS `0x04`（`vless.rs`）/
     Hysteria2 `0x402`（`hysteria2_h3.rs`）复用锚点、四步挑战握手、`VlanHubRegistry`（实时鉴
     权、RPF、主动断流、背压与净荷记账）及 `xp-ops` 守卫；
  3. `crates/xp-client` 与 `packaging/openwrt/`：复用已落地的 `SocketProtector` 与
     `UtunPacketIo`，实现独立于 `ClientRuntime` 的 `VlanManager` / `VlanRouter`、`control.rs` v2
     与共享 `scm_rights` 热挂载、`packet_io/linux.rs` 配地址、`daemon.rs` 私钥脱敏与
     `core_can_run_with`，以及 OpenWrt `xp_vlan` zone（首装/升级/卸载）、双栈
     `pref 5200 lookup 101` 与 `table inet xp_client_vlan` 子网导出；
  4. `crates/xp-client-macos`（含 `bin/xp-client-desktop.rs`）与 `crates/xp-client-ui`
     （`platform.rs` 与 Slint 多虚拟局域网视图）：扩展 `tun_helper.rs` 多会话 /
     `HelperResponse::Status` 与双栈 `delete_owned_vlan_route`、`net_route.rs` `&[String]` 排除
     集合、`keychain.rs` 锁定 fail-closed、`MacosSystemProxyManager` 原始 `bypass_domains` 合并
     与 `update_bypass_domains`、`local_proxy.rs`（含挂起避让网段）显式保护豁免及冲突护栏。
- **部署契约联动**：实现阶段推进协议 v5 与新增宿主机切换/降级守卫时，须同步更新 `AGENTS.md` 与
  `docs/ops/README.md`。

## Known Boundaries and Risks

- **协议 v5 成对升级与 Raft 降级**：`ProxySnapshot` 增加 `virtual_lans` 会将
  `CONTROL_PROTOCOL_VERSION` 升至 `5`，`xp` 与 `xp-proxy` 必须成对替换与回滚；降级旧版 `xp` 前
  须先清空专网配置并运行 `xp-ops xp prepare-virtual-lan-downgrade --apply --yes`。
- **Hysteria2 重绑与会话连续性**：现网 `replace_listeners` 在 `Activate` 时会重建 Hysteria2
  监听导致在途 QUIC 组网流短暂重连（VLESS XHTTP 仅在用户被 **Quota Ban**、吊销或端口配置变动
  时由 `VlanHubRegistry` 断开）。
- **路径 MTU 与封装开销**：默认净有效载荷 MTU `1380` 字节（`1280..=1400`）直接应用于每专网
  TUN 接口以保障 IPv6 最小 MTU 与 MSS 收敛，避免使用 `1200` 字节上限的 Hysteria2 Datagram。
- **macOS 持久状态恢复与实验性全局 TUN**：`utunN`、组网路由与 `SCDynamicStore` 临时通配 DNS
  租约在断电重启后自然消失，冷启动自检重点恢复持久化在 `SCPreferences` 中的
  `MacosSystemProxyManager` `SystemProxySnapshot`（含 `bypass_domains`）及
  `/var/run/xp-tun-helper.dns-snapshot.json`；`helper_install.rs` 升级替换执行
  `launchctl bootout/bootstrap` 会中断当前活跃的 `proxy` 与全部 `vlan:<id>` 会话；
  `desktop-mobile-client` 的全局 **TUN Mode** 国内分流稳定性仍属实验阶段，而纯 Virtual LAN 按需
  路由挂载与之完全解耦，不触发全局分流路由或临时 DNS。
- **无 PoP 候选灌水与 `ExceptionsList` CIDR 兼容性**：`X-XP-Client-Peer-Key` 在拉取阶段无签
  名证明，持订阅链接者可能挤占单用户 32 条候选缓存（但无法伪造握手接入），由管理端手动录入公钥
  兜底；macOS `ExceptionsList` 写入 IPv4/IPv6 CIDR 对部分读取 `scutil --proxy` 转填 `NO_PROXY`
  的第三方 CLI 存在兼容性差异，需在实现阶段实机验证。
- **中心辐射跨境延迟**：首期经选定 **Virtual LAN Hub** 中转，同城设备若选用海外 Hub 会增加往返
  延迟；帧头已预留 Peer slot 字段供二期 P2P 直连演进。

## Remaining Gaps

- 全部验收项（`VER-VLAN-CONTROL-PROJECTION`、`VER-VLAN-HUB-ISOLATION-QUOTA`、
  `VER-VLAN-DEMUX-SUBNET-EXPORT`、`VER-VLAN-MACOS-ROUTE-MOUNT`）均待代码实施阶段逐项落地验证。

## Related Changes

- None

## References

- `./SPEC.md`
- `./HISTORY.md`
- `./contracts/wire-protocol.md`
- `./contracts/http-apis.md`
- `../../adr/0056-in-process-slint-client-shell.md`
- `../../adr/0057-client-ingress-modes-and-socket-protection.md`
- `../../adr/0058-virtual-lan-packet-demux-and-hub-relay.md`
- `../../adr/0059-peer-key-enrollment-and-subnet-route-mounts.md`
