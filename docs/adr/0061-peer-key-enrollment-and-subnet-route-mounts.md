# ADR 0061：单订阅公钥准入与 macOS 按需逐网段路由挂载

## 状态

Accepted（2026-12-27；2026-12-29 对齐 `desktop-mobile-client` 主干基线）。在
[ADR 0053](0053-managed-client-is-not-a-cluster-node.md) 单订阅链接模型、
[ADR 0056](0056-in-process-slint-client-shell.md) 同进程 Slint 界面壳、
[ADR 0057](0057-client-ingress-modes-and-socket-protection.md) 分层入口与套接字保护以及
[ADR 0060](0060-virtual-lan-packet-demux-and-hub-relay.md) 每专网独立 TUN 承载之上，约束虚拟
局域网设备身份准入、多节点候选聚合、即时撤权收口与 macOS 本地路由挂载优先级。

## 背景

[ADR 0053](0053-managed-client-is-not-a-cluster-node.md) 规定 **Managed Client** 不是集群节点，
只凭一条 `User.subscription_token` 链接拉取投影，而 `Managed Client Device` 只是无认证的自报标签。
引入多用户共享的 **Virtual LAN** 后，必须解决四项问题：

- **同一订阅下的强身份与单设备吊销**：同一用户名下多台设备共用 `subscription_token`，但必须绑定
  不可互冒的虚拟 IP 与子网导出白名单，且丢设备时无需轮换订阅链接。
- **多节点集群下的审批可见性**：订阅请求可能命中任意节点，只读单节点进程内内存会导致管理员在另一
  节点看不到待审批的 **Peer Candidate**，节点重启还会丢失记录并面临最长 24 小时默认刷新延迟。
- **macOS 逐网段挂载与 `SCPreferences` 持久状态**：用户需按异地网段独立挂载且不接管默认路由；同时
  macOS 内核路由与 `utun` 属易失内存态，而系统代理绕过列表（`ExceptionsList`）持久化在系统配置
  中，崩溃与断电重启后的清理责任截然不同。
- **系统代理旁路与零 DNS 冲突**：在 `global` 模式下直接解析全部域名会破坏桌面端零 DNS 约束；而
  若不豁免命中已挂载组网网段的套接字 `IP_BOUND_IF` 绑定，代理回环防护又会把内网连接甩出物理口。

## 决定

1. **单订阅 Ed25519 密钥对上报、多节点候选聚合与即时撤权**：
   - 客户端仍仅配置一条 `subscription_token` URL，不成为 Raft 成员或 **DesiredState Node**。
   - **私钥存放与密码学依赖**：统一在 `crates/xp-proxy-core` 复用既有 `ring = "0.17"` 实现
     Ed25519 生成、签名与验签（`Ed25519KeyPair::from_seed_unchecked` 与
     `UnparsedPublicKey::new(&ED25519, ...)`），不在 `xp-client` / `xp-proxy` / `xp-transport` /
     `xp-client-macos` / `xp-client-android` 新引 `ed25519-dalek`；私钥统一以 32 字节原始 seed
     的无填充 base64url（43 个 ASCII 字符）持久化。macOS 经既有
     `crates/xp-client-macos/src/keychain.rs`（`security -i` stdin 传密，无 `argv` 泄密，
     account 固定 `"vlan-peer-ed25519-key"`）持久化；钥匙串锁定或读取失败时必须 fail-closed 报
     错阻断，严禁回退 `0600` 文件重新生成新密钥导致身份变更（`0600` 文件回退仅限隔离测试或沙盒
     `--config` 模式）。OpenWrt 存于 `config.json` 以复用既有 `CONFIG_FD_ENV` 继承描述符交付降权
     `core`，且同步更新 `crates/xp-client/src/daemon_util.rs` 的 `redact` 键列表（直接复用既有
     递归 `reject_redacted`）防止经控制页泄露或覆盖。
   - 拉取投影时附带 `X-XP-Client-Peer-Key`（32B 原始公钥无填充 base64url）、可选
     `X-XP-Client-Peer-Name` 与 `X-XP-Client-Version`。无有效公钥头时响应省略 `virtual_lans`
     保持 `schema_version: 1` 旧契约；有合法公钥头时返回权威 `virtual_lans[]`（纳入
     `generation` SHA-256 摘要）。
   - 各节点进程内维护有界 **Peer Candidate** 表（`32`/用户、`4096`/节点、`30` 天 TTL）；管理端查
     询经内部签名接口向全集群节点扇出聚合（去重并报告 `unreachable_nodes[]`），同时支持管理员手
     动粘贴公钥录入。
   - 集群强制同一 `public_key` 仅归属单个 `User`（`peer_key_owned_by_other_user`），准入唯一键为
     `(vlan_id, public_key)`。支持单专网移出（`DELETE .../peers/{peer_id}`）与按公钥跨专网原子
     吊销（`POST .../revoke-key`）。Hub 返回 `peer_revoked` / `vlan_removed` 时，客户端立即卸载
     对应路由并触发一次有界刷新（最小冷却 `30s`）；返回 `membership_banned` 时挂起并卸载该专网，
     按 `30s..=300s` 退避重试，避免刷新风暴或停留在 24 小时旧路由黑洞。
2. **与公网入口解耦的每专网 `utun` 挂载与分层崩溃恢复**：
   - **独立生命周期**：在 `ClientSession` 上将 `VlanRouter` / `VlanManager` 设为独立于
     `ClientRuntime`（`connect` / `disconnect`）的平级子系统，并通过 `PlatformHooks` 专用组网
     钩子与宿主联动，避免关闭系统代理/全局 TUN 或公网 `endpoints[]` 为空时误停可用组网。
   - macOS 复用已落地的 `crates/xp-client-macos/src/tun_helper.rs`
     （`/var/run/xp-tun-helper.sock`、`lchown` + `0600` + `LOCAL_PEERCRED`
     `verify_peer_uid(allowed_uid)`，并由 `helper_install.rs` 对内置与已安装二进制执行逐字节比
     较 `bundled_bytes != installed_bytes` 提示升级；升级执行 `launchctl bootout/bootstrap` 会
     中断全部活跃 `proxy` 与 `vlan:<id>` 会话并触发自动重连）：将既有单槽位 `active_session` 扩
     展为按 key 隔离的多会话管理（`proxy` 与 `vlan:<vlan_id>`），`HelperResponse::Status` 同步
     改为多会话结构，新增 `OpenVlanTun`、`SyncVlanRoutes` 与 `CloseVlanTun` 操作；主进程复用
     `crates/xp-client/src/unix_packet_io.rs` 的 `UtunPacketIo` 处理 4 字节协议族头。
   - 每个启用中的 **Virtual LAN** 独立持有经 `SCM_RIGHTS` 移交的 `utunN`（IPv4 使用
     `ifconfig <utunN> inet <v4> <v4> netmask 255.255.255.255 mtu <payload_mtu> up`，IPv6 使用
     `ifconfig <utunN> inet6 <v6>/<prefix_len> mtu <payload_mtu> up`）。仅开启组网网段时不注入
     全局代理分流路由（如 `DARWIN_TUN_IPV4_ROUTES` 或任何默认覆盖路由），亦不注册
     `SCDynamicStore` 全局通配 DNS（`ScDynamicStoreDnsRegistrar`）或写入 `/etc/resolver/*`。
   - 拨动单个 **Subnet Route Mount** 开关时，Helper 按声明式活跃集合计算差集增量执行
     `route -n add/delete [-inet6] -net <cidr> -interface <utunN>`，不重建 `utunN` 亦不中断其余
     网段连接；因现网 `delete_owned_split_route` 仅支持 IPv4 且硬编码网关 `10.0.0.1`，组网路由须
     新增双栈严格接口校验的 `delete_owned_vlan_route`（必须满足
     `entry.interface == own_utun_name`），严禁误删他方 VPN 的重叠路由；`vlan:<vlan_id>` 会话须
     使用独立的 `rollback_vlan(utun_name, owned_cidrs)` 清理路径，不得复用会无条件撤销全局
     `active_dns_lease` 与 `snapshot_path` 的 `OsRouteDnsOps::rollback`。
   - **分层恢复语义**：主进程退出或 `SIGKILL` 触发控制 socket `EOF` 时，各会话的
     `RollbackGuard` 立即释放易失的 `utunN`、组网内核路由及全局 TUN 的临时 `SCDynamicStore`
     DNS 租约（`CFRelease`）；宿主机异常断电重启后内核路由与临时 DNS 已自然消失，冷启动自检负责
     恢复持久化在 macOS `SCPreferences` 中的 `MacosSystemProxyManager` `0600`
     `SystemProxySnapshot`（含代理端点及原始 `bypass_domains` / `ExceptionsList`）及
     `OsRouteDnsOps::recover_stale()` 兼容清理的 `/var/run/xp-tun-helper.dns-snapshot.json`。
3. **已挂载网段最高分流优先级、显式保护豁免与冲突护栏**：
   - 所有活跃挂载网段及因本地重叠而挂起避让的网段享有高于系统代理与任意 **Routing Mode** 的优
     先级，同时严格遵守桌面端零 DNS 原则：既有 `local_proxy.rs`（同时服务 **System Proxy Mode**
     与 macOS **TUN Mode** 下按配置 `mixed_listen` 启动的兼容本地代理；默认 `127.0.0.1:7890`，
     开启 LAN Sharing 时为 IPv4 通配，启动失败会回滚 TUN 连接）在评估 **Routing Mode** 前仅对**字面
     量 IP 目标**匹配活跃挂载或避让挂起的组网网段（零 DNS 查询，避免 `ALL_PROXY` 环境变量把局
     域网流量送入公网代理）；在 `rule` 模式下若未标 `no-resolve` 的规则已触发惰性受控解析且结果
     命中上述网段，必须**强制覆盖 `Proxy` 或 `Reject` 规则决策**并**直接拨号已解析的 `IpAddr`
     字面量**（不得把原始域名传给 `protector = None` 的 `direct_connect_with_fallback`，避免
     `dispatch.rs` 回退宿主明文 `lookup_host`）；在 `global` 模式下域名目标维持零本地 DNS 查询。
   - 当本地混合代理拨号命中活跃挂载或避让挂起的组网 CIDR 时，构成桌面端 `SocketProtector`
     fail-closed 规则的**唯一显式豁免**：跳过 `IP_BOUND_IF` / `IPV6_BOUND_IF` 物理口绑定，由宿主
     路由表直接送入对应专网的 `utunN`（避让挂起时则自然落入物理局域网直连）。
   - `MacosSystemProxyManager` 必须保留并合并原始 `svc.bypass_domains`、基础本地项
     `["127.0.0.1", "localhost", "*.local"]` 及活跃/挂起避让的组网 CIDR，并提供不覆盖
     `proxy-snapshot.json` 的增量 `update_bypass_domains` 方法；当 **System Proxy Mode** 关闭
     （`!snapshot_path.exists()`）时，`update_bypass_domains` 必须为 no-op（不得在无快照时写
     入 `networksetup -setproxybypassdomains`，避免日后开启系统代理时将组网 CIDR 误捕获为原始
     白名单），由 `ClientSession` 内存维护期望集合并在开启时传入 `enable_for`。
   - **本地同网段自动避让（含全局 TUN 网段）**：按完整前缀相交判定（相等、子网与超网均视为重叠，
     涵盖 `virtual_cidr` 重叠），除物理活跃网卡直连子网外，当 **TUN Mode** 开启时还须把全局代理
     TUN 点对点网段 `10.0.0.0/30`（`10.0.0.2 <-> 10.0.0.1`）纳入避让保护以防劫持 `10.0.0.1`
     解析器 VIP；重叠项自动从内核路由挂载挂起并在 UI 标记避让，但**保留在 `bypass_domains` 中**
     确保本地直连不误入公网代理；同时 `net_route::detect_foreign_tun_route` 必须改为接受 Helper
     自持的 `utun` 名称集合（`&[String]`，覆盖 `tun_helper.rs` 的 `preflight`/`apply` 与
     `xp-client-desktop.rs`），避免误拦截全局 **TUN Mode** 预检。离开重叠网络后自
     动恢复挂载。
   - **跨专网重名子网互斥**：不同 **Virtual LAN** 允许声明重叠物理导出子网，本地同一时刻仅挂载其
     中一个，开启冲突项时提示确认后原子切换。首期不改写 `/etc/resolver/*` 提供 Split DNS。

## 备选方案

- **以自报 `X-XP-Client-Device` 授权组网身份**：无私钥证明，同订阅任一设备均可伪造他人身份，不采
  纳。
- **后台预签独立设备 Token（双凭据配置）**：破坏单订阅 URL 接入体验，不采纳。
- **仅在单节点内存查 `Peer Candidate` 不做集群扇出**：多节点部署下管理员连接另一节点时无法审批，
  导致准入主流程断链，不采纳。
- **在 `global` 模式下为所有域名先做本地解析以探测是否命中内网**：彻底破坏桌面端零 DNS 与防泄漏
  原则并拖慢全部公网连接，不采纳。
- **为跨断电重启实现“持久化内核路由清理账本”**：macOS 内核路由不跨重启持久化，真正需要冷启动自检
  恢复的是 `SCPreferences` 里的 `ExceptionsList` 与系统 DNS。

## 后果

- 兼顾 [ADR 0053](0053-managed-client-is-not-a-cluster-node.md) 单订阅体验与密码学强度的单设备
  准入及即时撤权。
- 即使客户端未选中公网代理出口（如 `routing.mode = direct` 或 `selected` 为空），只要存在
  `hub_endpoint_ids` 非空的已启用 **Virtual LAN**，核心仍保持对应 `VlanRouter` 运行；若某专网
  的 `hub_endpoint_ids` 为空（含因 Hub **Membership** 被撤回导致 `endpoints[]` 为空），则挂起并
  卸载该专网的 `xpvN` / `utunN` 接口与路由，报告 `missing_hub_membership` 降级状态而非形成黑洞。
- 完整 HTTP 头、投影字段与错误码见
  [http-apis.md](../specs/virtual-lan/contracts/http-apis.md)。
