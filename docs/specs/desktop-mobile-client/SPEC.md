# 桌面与移动端客户端

> 本文是当前有效的主题合同。实现覆盖与阶段规划见 [IMPLEMENTATION.md](./IMPLEMENTATION.md)，
> 主题生命周期与决策背景见 [HISTORY.md](./HISTORY.md)。

## Context and Scope

- Context：`xp-client` 已有纯 Rust 协议承载、`smoltcp` 协议栈、策略路由与托管投影消费能力，
  但仅覆盖 Linux/OpenWrt 路由器形态。本主题将该客户端能力扩展到 **macOS** 与 **Android**
  终端设备，提供统一界面、免提权桌面系统代理、可选桌面全局 TUN 与 Android 系统 VPN 接入。
- In scope：同进程 `ClientRuntime` 边界、`Slint` 共享界面层与许可合规、回环本地混合代理入口、
  跨平台 `SocketProtector` 防回环机制、macOS `.app` 与菜单栏/系统代理/可选
  **Privileged TUN Helper**、Android `cargo-ndk` + Gradle `VpnService` 宿主、托管投影消费与
  配置存储合同。
- Out of scope：iOS 客户端、应用内二进制自升级、UDP 中继与 QUIC 代理、完整第三方机场协议
  生态、把终端客户端登记为 Raft 集群节点或 **Endpoint Owner**、依赖付费 Apple Developer
  账号的 `NEPacketTunnelProvider`。

## Terms and Interfaces

- **Client Ingress Mode**：将本机流量导入数据面的方式，取 **System Proxy Mode** 或
  **TUN Mode**，独立于 **Routing Mode**。
- **Socket Protection**：在 **TUN Mode** 下对客户端发起的每个上游套接字在发包前施加豁免，
  防止出站流量回环进入虚拟网卡。
- **Privileged TUN Helper**：macOS 桌面端可选的最小化提权组件，仅负责 `utun` 创建、路由与
  DNS 转向及退出回滚。
- **Managed Client**：以用户 `subscription_token` 消费
  `/api/sub/{subscription_token}/xp-client` 的客户端实例，不是集群节点。
- **DNS Enhanced Mode**、**Redir-Host Mapping**、**Fake-IP**、**Sniffer**、**Rule Host** 与三种解析器角色
  （**Default Resolver** / **Direct Resolver** / **Proxy Server Resolver**）按仓库 `GLOSSARY.md` 定义，由 ADR
  0062 约束。
- Interface：`xp-proxy-core` / `xp-transport` / `xp-client` 提供同进程 `ClientRuntime`、
  `PacketIo`、`SocketProtector` 与回环混合代理监听器；桌面与移动端界面由共享 `Slint` crate
  直接调用 Rust 接口驱动。

## Requirements

### REQ-DMC-RUNTIME

- 桌面与移动端客户端必须复用 `crates/xp-proxy-core`、`crates/xp-transport` 与
  `crates/xp-client` 的既有协议、路由、DNS 与订阅实现，不得引入第二套协议编解码或内嵌
  GPL 代理内核。
- `crates/xp-client` 必须导出同进程可嵌入的 `ClientRuntime` 库接口，支持以代次化
  `Prepare` / `Activate` 语义热切换快照并查询运行指标与健康状态；OpenWrt 的
  `--role daemon|core` 双进程与二进制自升级路径必须保持隔离，不得进入桌面或移动端产物。
- `crates/xp-transport` 必须将仅服务端入站握手 `reality_tls::accept` 使用的
  `rustls/aws_lc_rs` 与 `rcgen` 隔离到服务端专用 Cargo feature（或将握手签名统一回
  `ring`），使客户端目标构建仅依赖纯 `ring`，不得引入 `aws-lc-sys`（`cmake` / C 工具链）
  构建依赖。
- 桌面端默认必须使用 `soft` 资源档位；Android 端必须支持按设备内存显式选择 `soft` 或 `hard`
  档位，并保持超限拒绝而不是静默裁剪配置。
- Inputs：合法配置快照、资源档位与目标构建三元组。
- Outputs：同进程可启动、可热切换快照且不含 `aws-lc-sys` 符号的客户端核心库与构建产物。

### REQ-DMC-UI-LICENSE

- 客户端界面层必须使用单一 **Slint** 声明式 UI 实现覆盖 macOS 与 Android，并将平台壳、托盘
  与系统网络能力隔离在明确接口之后以预留 Windows / Linux 桌面扩展接缝。
- 终端客户端不得默认暴露本地管理 HTTP 监听端口（如 `127.0.0.1:6170`）；界面与
  `ClientRuntime` 之间必须通过进程内 Rust API 通信。
- 文案与交互必须遵守仓库 `PRODUCT.md` 的冷静运维风格与术语约定（保留 `node`、`endpoint`、
  `quota`、`subscription`、`token`、`Mihomo` 等术语），敏感凭据在界面与日志中必须遮蔽或
  不回显，且界面必须明示当前仅代理 TCP、DNS 由客户端本地解析，不支持非 DNS UDP 与 QUIC。
- 客户端必须遵循 **Slint Royalty-free Desktop, Mobile, and Web License v2.0**：顶层可达的
  「关于（About）」页必须内置展示官方 `AboutSlint` 署名组件，并显示与构建产物一致的版本号。
- Inputs：用户操作、实时运行快照与构建版本元数据。
- Outputs：一致的跨平台控制界面、可读错误分类与满足许可义务的署名展示。

### REQ-DMC-LOCAL-PROXY

- 客户端必须提供回环本地混合代理入口，在默认仅绑定 `127.0.0.1` 的单一端口上按协议特征同时
  受理 `SOCKS5 CONNECT` 与 `HTTP/1.1 CONNECT` / 普通 HTTP 代理请求。
- 本地代理入口必须拒绝 `SOCKS5 UDP ASSOCIATE` 与其他非 TCP 转发请求并返回明确协议错误，
  不得静默丢弃请求。
- 当代理请求携带域名目标时，入口必须先将主机名写入 `FlowContext` 的 `Host` 槽位（实现可沿用现有字段名）评估前置域名与端口规则（命中时零 DNS 查询）；规则引擎必须保留并执行
  `no-resolve` 语义——
  仅当 `FlowContext.dest` 为空且评估到未声明 `no-resolve` 的目的 IP、`GEOIP` 或 IP 类 `RULE-SET` 规则时，才必须经
  **Default Resolver**（`nameserver` + `fallback` + `nameserver-policy`，不得经旧隧道 `dns_route()` 或宿主系统明文
  DNS）惰性解析一次并填入 `FlowContext.dest`，声明 `no-resolve` 的规则在无目的 IP 时必须直接跳过。
- 当代理请求目标为 IP 字面量且启用 **Sniffer** 时，入口必须在规则匹配前按与 TUN 相同的 `preHandle → sniff → rules`
  顺序读取有界首包并恢复域名，保留已读前缀字节供后续转发；嗅探实际执行时（未开启、命中 `skip-src-address`/
  `skip-dst-address`、嗅探失败缓存跳过或协议/端口不适用时不预读），`Reject` 可先读取嗅探字节再关闭（包括随后被
  `skip-domain` 拒绝替换的情况），其余情况保持读取首包前关闭。
- 命中代理端点时必须保留原始域名并直接编码进出站协议请求头；命中 `Direct` 且目标为域名时
  必须支持受保护的直连解析与 TCP 拨号，不得因目标非 IP 字面量而报错。
- 经本地混合代理建立的会话必须与 TUN 路径共用同一套运行时 `Metrics` 记账（活跃连接数、
  总连接数、分流决策计数与双向字节数），不得在 **System Proxy Mode** 下使流量与连接统计
  恒为零。
- 监听端口占用或绑定失败时必须返回明确错误，不得静默改绑其他端口或暴露到非回环地址。
- Inputs：回环 `SOCKS5` 或 `HTTP/1.1` TCP 代理请求与目标地址（域名或 IP）。
- Outputs：交由 `PolicyRouter` 决策的双向 TCP 流，或协议级拒绝响应。

### REQ-DMC-SOCKET-PROTECT

- 客户端必须通过跨平台 `SocketProtector` 抽象覆盖全部上游出站套接字，包括 `REALITY` TCP、
  `SS2022` TCP、`Hysteria2` QUIC UDP、`Direct` 直连 TCP、策略组健康探测 TCP、全部 DNS 上游套接字（默认直连的 `nameserver`/
  `fallback`/`nameserver-policy` 与代理端点引导/控制面引导 DNS），以及订阅/投影、规则提供器与 GeoIP 外部资源的 HTTP/HTTPS 拉取连接。
- 订阅与外部资源拉取客户端必须显式禁用宿主系统代理继承（`no_proxy`），并在 **TUN Mode**
  下通过受保护套接字（或 Android 自身包名排除）绕过虚拟网卡，确保当前节点失效断流时仍可
  直连控制面拉取新配置自愈。
- `SocketProtector` 覆盖 `Hysteria2` QUIC UDP 套接字后，配置校验与导入不得再因启用出站
  保护或接口绑定而拒绝 `Hysteria2` 端点。
- 策略组健康探测在探测代理端点成员时，校验测试 URL 非字面量私网或保留地址后必须直接将
  主机名经该候选成员自身隧道发起连接，不得预先调用宿主 `lookup_host` 明文解析；仅
  `DIRECT` 成员探测走受保护的直连解析。
- 在 **TUN Mode** 下，任一上游套接字（含 DNS 上游与代理端点引导套接字）若未成功完成保护，客户端必须 fail-closed 中止该次拨号并记录分类错误，不得继续发包造成路由回环。
- Android 平台必须通过 JNI 在套接字建连或发包前回调 `VpnService.protect(fd)`；macOS
  **TUN Mode** 必须通过 `IP_BOUND_IF` / `IPV6_BOUND_IF` 绑定当前默认物理上联接口索引，并
  在物理网络切换或休眠唤醒时刷新索引与连接池；Linux 平台必须沿用 `SO_BINDTODEVICE` 并覆盖
  `Hysteria2` QUIC UDP 套接字。
- Inputs：待拨号的 TCP/UDP 套接字描述符与当前 **Client Ingress Mode**。
- Outputs：已完成平台豁免且可安全发包的套接字，或 fail-closed 的拨号错误。

### REQ-DMC-MACOS

- macOS 交付物必须为标准 `.app` bundle（支持 GitHub Release 与 Homebrew Cask 分发），不依赖
  付费 Apple Developer `NetworkExtension` 签名资质。
- 客户端必须通过 Slint `SystemTrayIcon`（`NSStatusItem`）常驻菜单栏，支持快速切换连接开关、
  **Routing Mode** 与 **Client Ingress Mode**；关闭主窗口时必须隐藏回菜单栏而非退出进程，
  并按需隐藏 Dock 图标。
- macOS 默认必须采用免提权的 **System Proxy Mode**：启用前必须保存当前活跃网络服务的原系统
  代理配置快照；在停止、正常退出以及异常退出后的下次启动自检中必须精确恢复原快照。
- macOS 可选 **TUN Mode** 必须由最小化 **Privileged TUN Helper** 承载：仅负责创建 `utun`、
  配置宿主机路由与 DNS、经对端身份校验后的本地 Unix domain socket 以 `SCM_RIGHTS` 将
  `utun` 描述符移交给非特权主进程、状态查询与清理动作，不得提供任意命令执行；`utun` 4 字节
  协议族头与裸 IP `PacketIo` 的收发适配、`smoltcp` 及非特权 `IP_BOUND_IF` /
  `IPV6_BOUND_IF` 出站必须全部留在非特权主进程内执行，任何数据包不得跨控制 socket 传输。
  当主进程断开控制连接或异常退出时，Helper 必须确定性回滚宿主机路由与 DNS。
- Inputs：用户菜单栏操作、活跃网络服务快照、控制通道请求与进程生命周期信号。
- Outputs：可用系统代理或全局 `utun` 隧道，以及退出后无残留的宿主网络状态。

### REQ-DMC-ANDROID

- Android 客户端必须通过 `cargo-ndk` 与 Gradle 打包（`minSdk 26`），将核心库与界面作为
  native `.so` 集成到薄 Kotlin 宿主中，不引入 WebView 或额外动态脚本引擎。
- 界面 `Activity`、声明 `BIND_VPN_SERVICE` 的 `ForegroundService`（`VpnService`）与
  `TileService` 必须运行在**同一默认应用进程**内共享 `ClientRuntime` 实例，不得配置独立
  `:vpn` 子进程；`Activity` 退到后台或销毁重建时仅解绑与重绑同进程运行态订阅，前台通知与
  VPN 隧道必须保持运行。
- VPN 建立必须基于 `VpnService.Builder.establish()` 返回的裸 IP `tunFd` 接入 `PacketIo`，
  支持可选分应用排除列表；在系统撤销 VPN 权限或调用 `onRevoke` 时必须立即停止隧道与释放
  状态，不得继续假报已连接。
- 宿主必须注册 `ConnectivityManager.NetworkCallback` 监听物理网络切换，并通知核心刷新
  出站连接池与失效会话状态。
- Inputs：VPN 授权结果、分应用排除列表、`tunFd` 与系统网络变更事件。
- Outputs：可在后台稳定运行的 VPN 隧道、准确连接状态与可撤销的权限边界。

### REQ-DMC-CONFIG-SUB

- 配置与稳定 `device-id` 必须使用原子写入流程保存在平台标准私有目录（macOS 采用 `0600` 文件权限并可选借助 Keychain 封装存储敏感令牌；Android 使用应用私有
  沙箱目录）。必须保持 `config.json` `schema_version: 1` 增量兼容：`dns` 块采用 Mihomo 字段名与语义（`enhanced-mode`、
  `nameserver`、`fallback`、`fallback-filter`、`nameserver-policy`、`respect-rules`、`fake-ip-*`、
  `direct-nameserver`、`proxy-server-nameserver` 等），`sniffer` 块采用 Mihomo 字段与默认值；旧 `dns.upstream`/
  `dns.bootstrap_upstream`/`dns.cache_entries` 仅作为加载迁移输入（`bootstrap_upstream` 同时映射到
  `proxy-server-nameserver` 与 `direct-nameserver`），新文档只写新字段，旧二进制降级前需恢复旧字段。桌面与移动端新增的本地参数
  （**Client Ingress Mode**、本地混合代理回环端口、Android 分应用排除列表）必须作为带安全缺省值的可选字段或独立宿主偏好文件存储，不得破坏既有配置加载。
- 客户端必须兼容 [托管客户端规范](../managed-client/SPEC.md) 的
  `GET /api/sub/{subscription_token}/xp-client` 投影契约：每次拉取携带
  `X-XP-Client-Device` 与 `X-XP-Client-Version` 请求头，遵循本地优先与粘性策略规则，拉取
  失败保留上一份集合与 `last_error`，并将成功返回的空集合视为权威结果执行停流与清空选择。
  客户端必须解析并将只读 `quota`（含 `limits[]` 的 `node_id`、`quota_limit_bytes` 与
  `quota_reset`）随 `projection` 块一并原子持久化到 `config.json`，使冷启动无需联网即可
  只读展示，并在切换为 Mihomo 订阅时随 `projection` 一并清空。
- 客户端必须同时复用既有 Mihomo 订阅与分享链接导入逻辑，不得新增第三套订阅格式。
- Mihomo profile 的 `dns:` 与 `sniffer:` 段仅在显式配置开关 `subscription.import_profile_network: true` 时导入；导入保
  持宽松诊断语义，开关关闭时本地配置权威；profile 启用 `fallback-filter.geoip` 时补充拉取对应国家 GeoIP 表。
- 界面必须以只读方式展示投影携带的节点周期预算（`quota.limits[]`）以及本机上下行流量、
  连接数与 DNS 统计，不得根据配额预算在客户端侧拦截或封禁流量。
- Inputs：订阅 URL / 分享链接、用户本地覆盖配置与运行期投影响应。
- Outputs：原子落盘的私有配置、设备回报请求头、更新后的运行时快照与只读状态视图。

### REQ-DMC-DNS

- 桌面与移动端客户端必须遵循 ADR 0062 的 Mihomo 对齐语义：`dns` 块使用 Mihomo 字段名（`enhanced-mode`、`nameserver`、`fallback`、
  `fallback-filter`、`fallback-lazy-query`、`nameserver-policy`、`default-nameserver`、
  `proxy-server-nameserver`、`proxy-server-nameserver-policy`、`direct-nameserver`、
  `direct-nameserver-follow-policy`、`respect-rules`、`fake-ip-range`、`fake-ip-ttl`、`fake-ip-filter`、
  `fake-ip-filter-mode`、`fake-ip-disable-mapping`、`cache-max-size`）；旧 `dns.upstream`/
  `dns.bootstrap_upstream`/`dns.cache_entries` 仅作为加载迁移输入，其中 `bootstrap_upstream` 同时映射到
  `proxy-server-nameserver` 与 `direct-nameserver`，新文档只写新字段；`schema_version` 保持 1，旧二进制降级前需恢复旧字段。
- `nameserver`/`fallback`/`nameserver-policy` 的上游连接默认直连且必须受 **Socket Protection** 保护（TUN 下未保护即
  fail-closed）。`respect-rules: true` 仅让上述列表中未带显式 fragment 的条目按规则选择出口；`#RULES` 与
  `#<proxy|group>`/`#DIRECT` fragment 显式指定出口。任一
  `nameserver`/`fallback`/`nameserver-policy` 条目可经代理/组或
  `#RULES` 分流时（包括 `respect-rules: true` 或显式代理 fragment），`proxy-server-nameserver` 必须非空，否则校验失败。
  bootstrap 解析器字段（`default-nameserver`、`proxy-server-nameserver`、`proxy-server-nameserver-policy`、
  `direct-nameserver`）不应用 `respect-rules`，且必须为直连条目：拒绝 `#RULES` 与 `#<proxy|group>`，允许无 fragment
  或 `#DIRECT`；`default-nameserver` 只接受纯 IP（无 fragment）。`proxy-server-nameserver-policy` 非空时要求
  `proxy-server-nameserver` 非空，否则校验失败。代理出口仅 TCP，经代理/组或 `#RULES` 命中代理的 DNS 上游必须使用
  DNS-over-TCP，`udp://#<proxy>` 在校验期拒绝。首期上游协议仅 UDP/TCP（裸 `ip:port` 默认 UDP、`tcp://` 显式 TCP、
  直连 UDP 在 TC 或超时后回落 TCP，这是产品增强，Mihomo 仅 TC 时重试），不支持 DoH/DoT/DoQ、`system`/`dhcp`、
  `prefer-h3` 与 ECS；服务器主机名由 `default-nameserver` 的纯 IP 列表解析，`#RULES` 评估带递归保护。
- **Default Resolver** 必须实现：`nameserver-policy` 命中优先并绕过 fallback；`fallback-filter.domain` 命中只查
  `fallback`；否则主 `nameserver` 与 `fallback` 并发（`fallback-lazy-query: true` 时先主后 fallback）。主结果全部为未污染
  IP（启用的 `geoip` 过滤器接受该地址——属于 `geoip-code`（默认 `cn`）或属于其豁免地址——且启用的 `ipcidr` 过滤器
  不匹配）时采用主结果；任一启用的过滤器拒绝该地址（`geoip` 判定为非 `geoip-code` 且非豁免地址，或 `ipcidr` 匹配）
  时采用 fallback 结果。`geoip` 过滤器将私网、回环、链路本地、未指定与组播地址视为未污染，`ipcidr` 不做该豁免。
  同列表多服务器并发首胜；非 A/AAAA/CNAME 只走 `nameserver-policy` 或主 `nameserver`；应答缓存遵循本规范 TTL 语义
  （TTL 0 不缓存、命中公布剩余 TTL 夹在 1..3600、过期不续长），不采用 Mihomo 的 stale-while-revalidate 与 5 秒
  `SERVFAIL` 缓存；上游失败返回 `SERVFAIL`。`fallback-filter.geoip: true` 要求 `routing.geoip` 含对应国家表，本地缺表时
  校验失败，profile 导入时补充拉取。
- **Default Resolver** 用于规则 GEOIP 懒解析、fake-ip 真实解析与未配置 direct 解析器时的 DIRECT 拨号；**Direct Resolver**
  使用 `direct-nameserver`（未配置时回退 **Default Resolver**，`direct-nameserver-follow-policy` 决定是否复用
  `nameserver-policy`）负责 DIRECT 出站拨号与 DIRECT 健康探测；**Proxy Server Resolver** 使用
  `proxy-server-nameserver-policy`（与 `nameserver-policy` 相同的 domain pattern 匹配代理端点域名并
  优先）与 `proxy-server-nameserver`（未配置时回退 **Default Resolver**）负责代理端点域名引导、控制面拉取与 VLAN 引导。
- `enhanced-mode` 支持 `normal`、`redir-host`、`fake-ip`；库默认 `redir-host`，终端产品默认配置使用 `fake-ip`。`normal`
  只保留解析器与应答缓存，不记录 `IP → 域名` 映射、不分配 fake-ip，也不做 `preHandle` 恢复。`redir-host` 的 **Redir-Host Mapping**
  为 LRU（soft 4096 / hard 1024）且不按 TTL 过期，使用固定 10 分钟宽限窗口，只记录全局单播 A/AAAA 应答；`fake-ip` 同样记录映射，除非
  `fake-ip-disable-mapping: true`；`fake-ip` 使用 `198.18.0.1/16` 池（gateway `.1`、first `.4`、last
  `.255.255`），按域名顺序分配、回绕并冲突先删旧映射，`fake-ip-range` 必须为 IPv4 CIDR 且不与回环、链路本地及 RFC 1918
  私有网段重叠，双 LRU（soft 1000 / hard 512）且无 TTL，持久化不在本次范围；`fake-ip-ttl` 默认 1；
  `fake-ip-filter` 支持 `blacklist`（默认）/`whitelist`/`rule`（规则模式命中条目不使用 fake-ip）与 domain 条目
  （`rule-set:`/`geosite:` 不支持并在校验期拒绝）；无
  IPv6 range 时 AAAA 返回空，SVCB/HTTPS 在 `fake-ip` 下返回空 `NOERROR`，在 `redir-host`/`normal` 下转发主
  `nameserver`。
- TUN 连接与本地混合代理 IP 目标必须在规则匹配前按 `preHandle`（`enhanced-mode` 为 `fake-ip`/`redir-host` 时执行：
  fake-ip 清空目的 IP 并标记 `DNSFakeIP`；redir-host 保留目的 IP 并标记 `DNSMapping`；目的 IP 落在 `fake-ip-range` 内但
  fake 映射缺失时返回明确错误，TCP 在启用嗅探时可先尝试嗅探恢复，UDP 直接丢弃；范围外真实 IP 目标保留目的 IP 继续处理，
  启用嗅探时按序嗅探）→ **Sniffer** → GEOIP 解析 → 规则匹配 → 拨号 的顺序处理；嗅探仅覆盖 TCP 的 TLS ClientHello SNI、
  HTTP/1 `Host`/absolute-URI 与 HTTP/2 `:authority`（HPACK），不做 QUIC 嗅探与 UDP 中继。`sniffer` 字段与默认值对齐
  Mihomo：`enable` 默认 false（终端产品默认配置为 true）、
  `override-destination`/`force-dns-mapping`/`parse-pure-ip`
  默认 true、`sniff.TLS` 端口默认 443、`sniff.HTTP` 端口默认 80、协议级 `override-destination`、`skip-domain`/
  `force-domain`/`skip-src-address`/`skip-dst-address`；`shouldOverride` 按
  `skip-src-address`/`skip-dst-address`、
  `Host` 为空且 `parse-pure-ip`、`DNSMapping` 且 `force-dns-mapping`、`force-domain` 判定；
  `skip-domain` 在嗅探成功后
  拒绝替换。失败缓存 LRU 128、600 秒、同目的超过 5 次失败跳过（`force-domain` 除外）。
- 嗅探成功设置 `sniff_host`：`override-destination` 为 true 时令 `Host = sniff_host` 并清空目的 IP，否则保留原 `Host`/
  目的 IP，域规则使用 `RuleHost = sniff_host.or(host)`；GEOIP/IP 规则仅在目的 IP 为空时用 `Host` 经 **Default Resolver**
  懒解析一次，`no-resolve` 跳过；嗅探实际执行时（未开启、命中 `skip-src-address`/`skip-dst-address`、嗅探失败缓存跳过或
  协议/端口不适用时不预读），`Reject` 可先读取嗅探字节再关闭（包括随后被 `skip-domain` 拒绝替换的情况），其余情况保持
  读取首包前关闭。`local_proxy` 域名目标与 IP 目标、TUN 共用同一 `FlowContext` 语义。
- DNS 与嗅探配置必须随 `Prepare` / `Activate` 与路由快照同代热切换；DNS 配置变化清空应答缓存，
  映射与 fake-ip 池跨 DNS 配置重载保留，代理端点切换清空缓存与映射；配
  置变化不得要求重启客户端运行时。
- 客户端必须提供可开关的 `diagnostics.flow_decisions`（默认 false），开启时按流记录入站、源、目的、`Host`、嗅探结果、解析目的 IP、命中规则（来源/行号/原
  文）、目标与策略组链路及解析器角色，并以令牌桶限流与抑制计数；`client_log` 在文件或父目录被外部删除/替换时必须重建父目录（0700）并重新打开日志文件（0600），轮转失败不得继续写
  unlinked 句柄。
- Inputs：配置快照、TUN 与本地混合代理连接、本地 UDP/TCP 53 查询与嗅探首包。
- Outputs：解析结果、规则决策、恢复的域名与可选流级诊断日志。

## Verification

### VER-DMC-BUILD-DEPS

- Method：对桌面与 Android 目标执行 Cargo 依赖树检查、无 `aws-lc-sys` 特征验证，并检查
  「关于」视图源码与构建渲染结果中的 `AboutSlint` 组件和版本号一致性。
- covers: `REQ-DMC-RUNTIME`, `REQ-DMC-UI-LICENSE`
- Pass condition：客户端依赖树不含 `aws-lc-sys`、无默认本地管理 HTTP 端口暴露、无 GPL
  代理内核依赖，且顶层可达「关于」页正确渲染 `AboutSlint` 与构建版本。

### VER-DMC-INGRESS-PROTECT

- Method：通过自动化单元测试与集成测试驱动回环混合代理（`SOCKS5 CONNECT`、
  `HTTP/1.1 CONNECT`、普通 HTTP 代理、`UDP ASSOCIATE` 拒绝、域名规则零 DNS 命中、无
  `no-resolve` 的 `GEOIP` / `IP-CIDR` 触发 **Default Resolver** 惰性解析、带 `no-resolve` 跳过
  解析、`Direct` 域名目标拨号与共享 `Metrics` 记账）以及模拟失败的 `SocketProtector`
  （覆盖 TCP、QUIC UDP、引导 DNS、健康探测、`fetch` 拉取、宿主 DNS 不可信或默认 DNS 端点
  失效下的成员探测切换，以及代理失效下 `no_proxy` 自愈与 `Hysteria2` 共存）。
- covers: `REQ-DMC-LOCAL-PROXY`, `REQ-DMC-SOCKET-PROTECT`
- Pass condition：前置域名规则零宿主 DNS 查询即命中；`no-resolve` 跳过而缺失时触发受控
  惰性解析；`Direct` 域名目标拨号成功；混合代理转发后 `Metrics` 双向字节与连接/分流计数
  准确递增；宿主 DNS 不可信或默认 DNS 端点失效时代理成员探测仍直接经候选隧道传主机名完成
  `fallback` / `url-test` 切换；启用保护时 `Hysteria2` 不被拒绝；`UDP ASSOCIATE` 被明确
  拒绝；隧道或系统代理失效时订阅拉取仍绕过代理与 TUN 完成自愈；**TUN Mode** 下保护钩子
  返回失败时所有拨号路径均 fail-closed 且无未保护数据包发出。

### VER-DMC-CONFIG-PROJECTION

- Method：复用 `docs/specs/managed-client/fixtures/projection-v1.json` 共享夹具与本地 HTTP
  测试桩验证配置原子落盘、设备请求头、失败保留旧集合、空集合权威停流、`quota.limits[]`
  持久化与冷启动只读展示、切换 Mihomo 清理旧配额、旧配置兼容、旧 `dns.upstream`/`dns.bootstrap_upstream` 迁移、profile `dns`/
  `sniffer` 导入开关（含开启 `fallback-filter.geoip` 时补充拉取对应国家 GeoIP 表）以及分享链接导入。
- covers: `REQ-DMC-CONFIG-SUB`
- Pass condition：请求包含有效 `X-XP-Client-Device` 与 `X-XP-Client-Version`；拉取失败后
  旧端点集合与选择保持不变；空集合触发停流且无错误状态；`quota.limits[]` 冷启动可读且切换
  Mihomo 后清空；不含终端扩展字段的既有 `schema_version: 1` 配置可直接加载；旧 DNS 字段迁移为 Mihomo 字段且 `bootstrap_upstream` 同时映
  射 `proxy-server-nameserver` 与 `direct-nameserver`；profile 导入仅在开关开启时覆盖本地配置并触发对应国家 GeoIP 表补充拉取，开关关闭时
  本地配置与 GeoIP 表不变；本地不执行流量配额封禁。

### VER-DMC-DNS

- Method：单元测试与端到端测试覆盖 **Default Resolver**（并发/懒查 fallback、geoip CN 过滤与私网豁免、`ipcidr` 不豁免、
  `nameserver-policy` 绕过、`fallback-filter.domain`、多服务器并发首胜、非 IP qtype、TTL 缓存、上游失败返回
  `SERVFAIL`）、上游拨号（默认直连受保护、`#DIRECT`/`#RULES`/`#<proxy>`、代理强制 TCP、`udp://#<proxy>` 拒绝、
  `respect-rules` 作用域与 `proxy-server-nameserver` 非空校验、bootstrap 字段直连校验：拒绝 `#RULES`/`#<proxy|group>`，
  允许无 fragment 或 `#DIRECT`，`default-nameserver` 仅纯 IP、主机名服务器经 `default-nameserver`、
  `proxy-server-nameserver-policy` 匹配与回退及非空校验）、**Direct Resolver** / **Proxy Server Resolver** 接线、
  `normal` 模式（无映射、无 `preHandle`）、`redir-host` 映射（10 分钟宽限、LRU）、
  `fake-ip`（分配/回绕/过滤/TTL/SVCB/HTTPS/AAAA/
  `fake-ip-disable-mapping`）、`preHandle`（`fake-ip-range` 内缺映射报错与范围外真实 IP 放行）、嗅探（分片 TLS、HTTP/1、
  HTTP/2 HPACK、skip/force/`parse-pure-ip`/`override-destination`、失败缓存、`Reject` 时机、
  `local_proxy` IP 目标）、
  `RuleHost` 与 GEOIP 语义、`fallback-filter.geoip` 缺国家表时校验失败、DNS 热重载（清应答缓存、保留映射/fake 池）、
  `diagnostics.flow_decisions` 限流与 `client_log` 路径重建，以及 rule 模式下海外代理节点的国内 GeoDNS 与短 TTL/共享
  CDN/DoH 端到端场景。
- covers: `REQ-DMC-DNS`
- Pass condition：`nameserver` + `fallback` + `fallback-filter` 按 Mihomo 语义选择答案（启用 `geoip` 时须属于
  `geoip-code` 或属于其豁免地址，且启用 `ipcidr` 时不在 `ipcidr` 才采用主结果），未列入域名白名单但国内解析为 CN IP 的
  站点/CDN 在 TUN 与混合代理下命中 `GEOIP,CN,DIRECT`，境外域名采用 fallback 且不采用国内污染答案；上游失败返回
  `SERVFAIL`；短 TTL、应用缓存 IP、共享 CDN IP 与 DoH 场景下白名单域名经 fake-ip 或 redir-host + 嗅探仍命中域名规则
  直连；代理上游仅走 DNS-over-TCP；bootstrap 字段非法 fragment 被拒绝且 `proxy-server-nameserver` 非空要求生效；
  `normal` 不记录映射且不执行 `preHandle`；`preHandle` 对 `fake-ip-range` 内缺映射报错、范围外真实 IP 放行并可按序嗅探；
  缺对应 GeoIP 表时校验失败；`proxy-server-nameserver-policy` 按匹配与回退规则生效且非空时要求
  `proxy-server-nameserver` 非空；DNS 与嗅探热重载不中断映射；日志开关可验证单条流的命中规则与出口，日志文件或目录被
  外部删除后仍写入重建路径。

### VER-DMC-MACOS-HOST

- Method：在真实 macOS 宿主上验证 `.app` bundle 启动、菜单栏 `SystemTrayIcon` 常驻与关窗
  隐藏、**System Proxy Mode** 快照保存与正常/模拟崩溃后恢复、以及可选
  **Privileged TUN Helper** 经 `SCM_RIGHTS` 移交 `utun` fd 后主进程收发、非特权对端拒绝与
  断开连接自动回滚。
- covers: `REQ-DMC-MACOS`
- Pass condition：退出或恢复后系统代理、路由与 DNS 与启用前快照完全一致；数据包仅在非特权
  主进程内经 `utun` fd 收发且不跨控制 socket 传输；断开控制连接后 Helper 自动清理虚拟接口
  与路由变更。

### VER-DMC-ANDROID-DEVICE

- Method：在 Android 真机或模拟器（API 26+）上验证 `cargo-ndk` + Gradle 构建的 APK：
  授信 `VpnService`、核对 `Activity` 与 `VpnService` 进程 PID、退后台与销毁 `Activity` 后
  持续转发、快捷磁贴切换、分应用排除、系统撤销 VPN 权限停流以及 Wi-Fi 与蜂窝切换后的连接
  池恢复。
- covers: `REQ-DMC-ANDROID`
- Pass condition：`Activity` 与 `VpnService` 共享同一应用进程 PID；`Activity` 销毁后前台
  服务与流量不中断；系统撤销权限立即显示断开状态；网络切换后新连接可正常经隧道出站且无
  回环。

## Related ADRs

- [ADR 0046：TUN 入口取包接口](../../adr/0046-tun-entry-as-packet-seam.md)
- [ADR 0048：用户态栈选用 smoltcp](../../adr/0048-netstack-smoltcp.md)
- [ADR 0049：客户端 UDP 与 DNS 策略](../../adr/0049-client-udp-and-dns-policy.md)
- [ADR 0050：xp-transport 按流目标 API](../../adr/0050-xp-transport-per-flow-target.md)
- [ADR 0051：客户端配置模型与控制协议](../../adr/0051-client-config-and-control-protocol.md)
- [ADR 0053：托管客户端是订阅消费者](../../adr/0053-managed-client-is-not-a-cluster-node.md)
- [ADR 0054：客户端路由模式与规则引擎](../../adr/0054-client-routing-modes.md)
- [ADR 0055：客户端软硬路由资源档位](../../adr/0055-client-resource-profiles.md)
- [ADR 0056：桌面与移动端同进程 Slint 界面壳](../../adr/0056-in-process-slint-client-shell.md)
- [ADR 0057：客户端流量入口分层与出站套接字保护](../../adr/0057-client-ingress-modes-and-socket-protection.md)
- [ADR 0062：客户端 rule 模式 DNS、域名还原与嗅探对齐 Mihomo](../../adr/0062-client-mihomo-dns-and-sniffing.md)

## References

- `./IMPLEMENTATION.md`
- `./HISTORY.md`
- `../openwrt-client/SPEC.md`
- `../managed-client/SPEC.md`
- `../../../PRODUCT.md`
