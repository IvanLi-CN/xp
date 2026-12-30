# 虚拟局域网与 macOS 逐网段路由挂载实现状态

> 当前有效规范仍以 `./SPEC.md` 为准；这里记录实现覆盖、分阶段交付顺序、已知边界与遗留差距，
> 避免将任务进度混入规范正文。

## Current Status

- Implementation: in progress
- Lifecycle: active
- Catalog note: L3 + macOS

## Implementation Coverage

- `REQ-VLAN-CONTROL-DOMAIN`：已完成 Phase 1 与 Phase 2 Hub 运行时接入（`src/domain/virtual_lan.rs`、
  `src/state/virtual_lan.rs`、`src/state/membership_operation.rs`、`src/http/virtual_lan_routes.rs`、
  `src/http/virtual_lan_downgrade.rs`、`src/raft/virtual_lan_downgrade.rs`、
  `src/ops/virtual_lan_downgrade.rs`、`src/ops/upgrade/control_cutover.rs`、`src/http/mod.rs`、
  `src/raft/app.rs`、`src/http/join_capability.rs`、`src/http/capabilities.rs`
  （`ingress.vlan-hub-v1`）、`src/ops/runtime.rs` / `src/ops/deploy.rs`
  （`virtual_lan_hub_assigned` / `virtual_lan_state_unreadable`）与 `web/src/views/VirtualLan*`
  管理端控制台及 `ui_demo` 模型）。
- `REQ-VLAN-ENROLL-PROJECTION`：控制面与投影端已完成 Phase 1（`src/vlan_candidates.rs`、
  `src/http/virtual_lan_routes.rs`、`src/http/virtual_lan_projection.rs`、
  `src/http/subscription_routes.rs`、`docs/specs/managed-client/SPEC.md`、`projection-v1-vlan.json`
  与 `src/http/client_projection_tests.rs`）；`xp-client` 密钥生成、头上报、投影解析与脱敏已完成
  Phase 3（`crates/xp-client/src/vlan_config.rs`、`config.rs`、`subscription.rs`、`daemon_util.rs`
  与 `session.rs`）；macOS Keychain 持久化与锁定 fail-closed 已完成 Phase 4
  （`crates/xp-client-macos/src/keychain.rs`、`vlan_host.rs`）。
- `REQ-VLAN-HUB-RELAY`：已完成 Phase 2（`crates/xp-proxy-core/src/` 下
  `{vlan_auth,vlan_wire,control_vlan,control,vless}.rs` 与
  `hysteria2/{mod,frame,client,snapshot}.rs`、`crates/xp-transport/src/hysteria2_h3.rs`
  （`0x402` 容量 `16` 通道）、`crates/xp-proxy/src/` 下
  `{vlan_hub,vlan_session,vlan_tests,hysteria2_relay,hysteria2_listener,xhttp_h2,main}.rs`
  与 `src/{native_proxy_supervisor,reconcile,main}.rs`，递增 `CONTROL_PROTOCOL_VERSION = 5`，落地
  VLESS `0x04` 绕开 `StreamOneSession`、Hysteria2 `0x402` `/auth` 前限 `4` 条并等待 `auth_rx`、
  `VlanHubRegistry` `ArcSwap` 原子已提交快照、四步 Ed25519 挑战握手、12B 帧头、RPF、提交后主动
  断流、`256` 帧 / `512 KiB` drop-oldest 与 `L3_PACKET` 净荷记账）。
- `REQ-VLAN-PACKET-DEMUX`：实现与跨平台单元测试已完成 Phase 3（`crates/xp-proxy-core/src/scm_rights.rs`
  参数化共享 Unix `SCM_RIGHTS`（macOS `16 KiB` / OpenWrt `1 MiB`）、
  `crates/xp-transport/src/vlan_dial.rs` 独立 REALITY `0x04` 与 Hysteria2 `0x402` 拨号器、
  `crates/xp-client/src/vlan/` 平台无关 `VlanRouter` / `VlanManager` / ICMP PTB 与 Frag Needed 合成、
  `crates/xp-client/src/session.rs` 独立于 `ClientRuntime` 的平级生命周期、`control.rs` v2
  （`AttachVlanTun` / `DetachVlanTun`）、`packet_io/linux.rs` 配地址、`daemon_vlan.rs`
  （`xpv0..xpv15`、`table 101`、双栈 `pref 5200`、`table inet xp_client_vlan` 与冲突检测）以及
  `packaging/openwrt/` 的 `xp_vlan`（`xpv+`）zone 首装/升级/卸载联动）；Linux `agent-vm` 编
  译、单测与 `VER-VLAN-DEMUX-SUBNET-EXPORT` netns/OpenWrt 三部分实机验证已通过（见下方验证记
  录）。
- `REQ-VLAN-MACOS-MOUNT`：已完成 Phase 4 实现与单元/无头 UI 测试
  （`crates/xp-client/src/{dispatch,local_proxy,runtime,session,session_view,vlan_view}.rs`、
  `crates/xp-client/src/vlan_config.rs`、
  `crates/xp-client-ui/src/{platform,controller,actions,actions_prefs,actions_vlan,apply}.rs`、
  `crates/xp-client-ui/src/tests.rs` 与 `ui/{models,vlans,home,tray,app,app_android}.slint`、
  `crates/xp-client-macos/src/{keychain,net_route,system_proxy,vlan_route,tun_helper}.rs`、
  `crates/xp-client-macos/src/{tun_helper_os,tun_helper_tests,vlan_host,vlan_host_tests}.rs`
  与 `bin/xp-client-desktop.rs`），覆盖零 DNS 最高优先级保护豁免、多会话 Helper、双栈
  `delete_owned_vlan_route`、独立 `rollback_vlan`、
  `net_route::detect_foreign_tun_route(&[String])`、无快照 no-op 的 `update_bypass_domains`、
  `10.0.0.0/30` 与物理子网重叠避让、跨专网原子切换、Keychain 锁定 fail-closed 以及 Slint 双端
  （桌面 + Android 返回键）视图；本机 macOS 管理员权限下的 `xp-tun-helper` 联调待实机执行。

## Coverage / rollout summary

- **主干基线对齐**：`desktop-mobile-client`（PR #594，`3ff134f8`）已合入 `origin/main`；
  `GLOSSARY.md` 与 `docs/specs/README.md`（`[68]` / `[69]`）已完成对齐无冲突。
- **无循环依赖的四阶段实施顺序**：
  1. **已完成** — `src/` 与 `web/`：`PersistedState` 领域模型、
     `src/state/membership_operation.rs` `BeginMembershipOperation { kind: RemoveNode }` 与
     `ensure_virtual_lan_hub_mutation_is_allowed` 拦截（及 `DeleteNode` 纵深校验）、
     `src/http/mod.rs`（`From<StoreError>`）与 `src/raft/app.rs`（`map_store_error`）显式错
     误码映射、`join_capability.rs` 两层能力检查、Raft 降级预检
     （`prepare-virtual-lan-downgrade` 显式 `409` / 退出码 `7` 及 `control_cutover.rs`
     `version < 5` 拦截）、多节点候选扇出聚合、Web Admin 组网管理页与 `ui_demo` 支持以及
     `managed-client/SPEC.md` / `projection-v1.json` 与 `projection-v1-vlan.json` /
     `client_projection_tests.rs` 投影同步；
  2. **已完成** — `crates/xp-transport`、`crates/xp-proxy-core`、`crates/xp-proxy`、
     `src/native_proxy_supervisor.rs`、`src/reconcile/`、`src/main.rs` 与 `src/ops/`：复用
     `xp-proxy-core` 既有 `ring = "0.17"` 实现 Ed25519、协议 v5 升级、VLESS `0x04`（`vless.rs`、
     `xhttp_h2.rs` 绕开 `StreamOneSession`）/ Hysteria2 `0x402`（`hysteria2_h3.rs` 容量 `16`
     通道与 `hysteria2_listener.rs` `/auth` 前限 `4` 条并等待 `auth_rx`）复用锚点、四步挑战握
     手、`VlanHubRegistry`（`ArcSwap` 原子已提交快照含 `uuid -> user_id`、提交后调
     `reconcile_snapshot`、RPF、主动断流、背压与净荷记账至 `TrafficContext`）及 `xp-ops` 守
     卫；
  3. **已完成（Linux `agent-vm` 实机验证已通过）** — `crates/xp-client`、
     `crates/xp-proxy-core`、`crates/xp-transport` 与 `packaging/openwrt/`：将 `xp-proxy-core` 提至
     `crates/xp-client/Cargo.toml` `[dependencies]` 复用 `ring = "0.17"` Ed25519 与线协议编
     解码，抽离按 `max_frame_bytes` 参数化的共享 `scm_rights`（`16 KiB` / `1 MiB`），新增独立
     `vlan_dial.rs` 拨号器，实现独立于 `ClientRuntime` 的 `VlanManager` / `VlanRouter`、
     `control.rs` v2 热挂载、`packet_io/linux.rs` 配地址、`daemon_util.rs` `redact` 键列表更新、
     `core_can_run_with`、`daemon_vlan.rs`，以及 OpenWrt `xp_vlan` zone（首装/升级/卸载）、
     双栈 `pref 5200 lookup 101` 与 `table inet xp_client_vlan` 子网导出；
  4. **已完成（真实 root macOS 宿主冒烟待补）** — `crates/xp-client-macos`（含
     `bin/xp-client-desktop.rs`）与 `crates/xp-client-ui`（`platform.rs` 与 Slint 多虚拟局域网视
     图）：扩展 `tun_helper.rs`（拆出 `tun_helper_os.rs`）多会话 / `HelperResponse::Status`、
     `vlan_route.rs` 双栈 `delete_owned_vlan_route` 与独立 `rollback_vlan`、`net_route.rs`
     `&[String]` 排除集合（覆盖 `tun_helper.rs` `preflight`/`apply` 与桌面入口）、`keychain.rs`
     锁定 fail-closed、`MacosSystemProxyManager` 原始 `bypass_domains` 合并、
     `enable_for(&self, listen, extra_bypass_domains)` 签名（含桌面调用点与单测）与无快照
     no-op 的 `update_bypass_domains`、`local_proxy.rs`（含挂起避让网段与已解析 IP 字面量强制
     覆盖）显式保护豁免、`vlan_host.rs` 三阶段协调器及冲突护栏。
- **部署契约联动**：实现阶段推进协议 v5 与新增宿主机切换/降级守卫时，须同步更新 `AGENTS.md` 与
  `docs/ops/README.md`。

## Known Boundaries and Risks

- **协议 v5 成对升级与 Raft 降级**：`ProxySnapshot` 增加 `virtual_lans` 会将
  `CONTROL_PROTOCOL_VERSION` 升至 `5`，`xp` 与 `xp-proxy` 必须成对替换与回滚；降级旧版 `xp` 前
  须先清空专网配置并运行 `xp-ops xp prepare-virtual-lan-downgrade --apply --yes`。
- **Hysteria2 重绑与会话连续性**：现网 `replace_listeners` 在 `commit()` 前会调用
  `runtime.stop_all()` 关闭 Hysteria2 QUIC 监听，导致在途 QUIC 组网会话断开（不会在旧连接上直
  接发出 `ERROR_CLOSE`）；重连到已提交新快照后立即收到握手期 `ERROR_CLOSE`（撤权/移除）或外层
  `/auth` 非 `233` 拒绝（**Quota Ban** / 成员撤回），而存活的 `VLESS XHTTP` 组网流则在
  `commit()` 后直接收到 `ERROR_CLOSE`。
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

- Phase 1–4 实现与跨平台单元/无头 UI 测试已完成；`VER-VLAN-DEMUX-SUBNET-EXPORT` Linux
  `agent-vm` 验证已通过（`rustc 1.91.1`，clippy 零警告，`xp-client` 294 / `xp-proxy-core` 126
  / `xp-transport` 18 通过；真实 `daemon` + UID `65533` `CapEff=0` `core`、双栈 `pref 5200` /
  `table 101` / `table inet xp_client_vlan`、`br-lan` 与 `10.99.0.9/32` 冲突跳过、`/api/config`
  脱敏拒绝、热 `AttachVlanTun`/`DetachVlanTun` 与 `/api/upgrade` 保持 `xp0`/`xpv0` `ifindex`、
  `SIGTERM` 零残留；四命名空间 `fw4` 默认拒绝 + `pref 5215` 覆盖、双栈
  `masquerade`/`preserve_source` 与站到站 `xpv0 -> xpv1` SNAT 精确源 IP；OpenWrt
  `90-xp-client-firewall`、`ensure-vlan-firewall` 幂等与 `xp-client-uninstall --keep-config` 清
  理）。
- 次要观察项（不影响当前功能与验证通过）：`crates/xp-client/src/daemon.rs:135` 使用
  `let _ = state.vlan_host.sync_with_core(...)` 静默吞掉启动同步错误；`daemon_vlan.rs` 在全新
  netns 首次启动执行清理命令时会在 stderr 输出无害的规则/表不存在提示。
- 遗留实机验证项：
  - `VER-VLAN-MACOS-ROUTE-MOUNT` 的本机 macOS 管理员权限 `xp-tun-helper` / `ExceptionsList`
    IPv4/IPv6 CIDR 兼容性冒烟验证。

### Android Single-TUN & Real-Device Verification

- **Android 单 TUN 集成实现（提交 `ed3599b3`）**：
  - `crates/xp-client/src/vlan/demux.rs`：`SingleTunDemux` 与最长前缀匹配 `DemuxTable`，含无状态
    IPv4/IPv6 地址重写及 RFC 1624 增量校验和更新（含 ICMPv4/ICMPv6 嵌套错误头重写）。
  - `crates/xp-client/src/vlan/tcp_dial.rs`：`SmoltcpVlanDialer` 接入 `local_proxy.rs` 的
    `VlanDialerSlot`，确保 Android `setHttpProxy`（如 Chrome）对已挂载虚拟局域网网段在进程内直连
    `SingleTunDemux -> VlanRouter`，本地重叠挂起的网段回退到 `direct_connect_ip_unprotected`。
  - `crates/xp-client-android/src/vlan_host.rs`、`engine.rs`、`android_hooks.rs`、`jni_bridge.rs` 与
    `XpVpnService.kt`：实现 `AndroidVlanHost`、物理链路 CIDR 回调上报及 IPv6 路由按需安装；
    `crates/xp-client/src/vlan_config.rs` 与 `session.rs` 将子网导出限制在 Linux 宿主；
    `crates/xp-proxy-core/src/scm_rights.rs` 开启 Android `SO_PEERCRED` 支持。
- **构建与门禁**：
  - `cargo fmt --check`、`python3 scripts/check-style-budget.py`、
    `cargo clippy -p xp-proxy-core --all-targets -- -D warnings` 及
    `cargo test -p xp-proxy-core`（127/127）通过。
  - `cargo ndk`（`arm64-v8a`, `--locked --release -p xp-client-android`）产物（21 MiB）通过
    `llvm-nm -Du` C++ ABI 检查，Gradle 8.11.1 `assembleDebug` 生成 `app-debug.apk`（24 MiB）。
- **真机端到端验证（Android 16 (`arm64-v8a`) 实机 + `agent-vm` v5 Hub）**：
  - 环境：在独立 `agent-vm` 内启动协议 v5 `xp` + `xp-proxy` Hub（`demo-lan` `100.64.99.0/24`，
    `payload_mtu: 1280`，VLESS+REALITY+XHTTP 监听 `18443`）、Linux `xp-client` 网关节点
    （`100.64.99.2`，`masquerade` 导出 `172.28.50.0/24`、`172.28.60.0/24` 与远端测试局域网网段）、
    `vm-demo`（`0.0.0.0:8080`）与独立 netns `ns-lan-demo`（`172.28.60.10:8081`）；通过 SSH
    端口转发与 `adb reverse tcp:18443 tcp:18443` 桥接。Android 实机端合并真实订阅配置（17 个真实节点
    加 1 个测试 Hub 节点，默认出口保持真实 Hysteria2 节点，规则模式，禁用测试副本自动刷新，原配置
    备份至 `files/config.json.bak`），分配 `100.64.99.3` 并开启全部 4 条网段挂载。
  - 四类目标实测结果（均经 Chrome 回环 HTTP 代理 `SmoltcpVlanDialer` 与原生 `tun0` 双路径验证）：
    - **Google**：代理 `https://www.google.com` 返回 `HTTP 200`（1.03s）；原生 `tun0`
      `www.google.com:80/generate_204` 返回 `HTTP/1.0 204 No Content`。
    - **IP 查询页**：代理 `https://ipinfo.io/json` 与原生 `tun0` `http://ipinfo.io/ip` 均返回真实
      代理出口 IP。
    - **VM Demo 服务**：`ping -c 3 100.64.99.2` 0% 丢包（avg 79.2 ms）；代理与原生 `tun0` 访问
      `http://100.64.99.2:8080/` 及 `http://172.28.50.1:8080/` 均返回 `service: "vm-demo"` 且源地址为
      `100.64.99.3`。
    - **局域网其他服务**：代理与原生 `tun0` 访问 `http://172.28.60.10:8081/` 均返回
      `service: "lan-demo-netns"` 且源地址经 `masquerade` 转换为 `172.28.60.1`；访问远端测试局域网
      HTTP 服务返回 `HTTP 200 OK`；本地 Wi-Fi 网关 HTTP 服务经 `tun0` 与代理均正常直连返回 `301`
      （跳转至本地登录页）。
  - **Hub 与网关指标**：`xp-proxy` Hub 上/下行各 `10258` 字节，`invalid_dropped` 为 `0`。
- **实测运维发现（Linux 网关节点）**：
  - 在同时运行 Docker 的 Linux 宿主上，Docker 写入的 `table ip filter` `FORWARD` 默认策略为
    `DROP`，会在 `table inet xp_client_vlan` 放行后丢弃经 `xpv0` 转发至外部/netns 导出网段的报文；
    需要在 `DOCKER-USER` 链显式放行 `xpv0` 对应的导出网段与 `RELATED,ESTABLISHED` 回包。
  - 在纯 IPv4 虚拟局域网（`virtual_ipv6_cidr: null`）上，Linux 内核默认会在新创建的 `xpv0` 上发出
    IPv6 链路本地组播/RS 报文，触发客户端 RPF 丢弃计数（本次启动及开启期间共 7 包）；在 `xpv0` 上
    设置 `net.ipv6.conf.xpv0.disable_ipv6=1` 并完成全部 Target 4 流量测试后，`rpf_dropped` 增量为
    `0`。
  - Android 全接管 `0.0.0.0/0` 下，`tun0` 仅对已挂载虚拟局域网网段透传 ICMP，故 ping 本地 Wi-Fi
    网关按 ADR 0049 不回包，而 TCP 访问本地 Wi-Fi 网关 HTTP 服务经受保护直连套接字正常可达。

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
