# OpenWrt 客户端与网页管理面（core / daemon）

> 本文是当前有效的主题合同。实现覆盖、交付状态与 rollout 事实见
> [IMPLEMENTATION.md](./IMPLEMENTATION.md)，主题生命周期与兼容性记录见
> [HISTORY.md](./HISTORY.md)。

## Related ADRs

- [ADR 0031：Rust 原生 VLESS XHTTP 数据面](../../adr/0031-native-vless-xhttp-data-plane.md)
- [ADR 0035：xp-proxy 独占节点入口 runtime](../../adr/0035-xp-proxy-exclusive-node-runtime.md)
- [ADR 0042：在 xp-proxy 内实现 Shadowsocks 2022](../../adr/0042-native-ss2022-in-xp-proxy.md)
- [ADR 0045：xp-proxy 内的原生 Hysteria2](../../adr/0045-native-hysteria2-in-xp-proxy.md)
- [ADR 0046：TUN 入口取包接口与 /dev/net/tun](../../adr/0046-tun-entry-as-packet-seam.md)
- [ADR 0047：client / core 拆分与控制面分离](../../adr/0047-client-core-plane-split.md)
- [ADR 0048：用户态栈选用 smoltcp](../../adr/0048-netstack-smoltcp.md)
- [ADR 0049：客户端 UDP 与 DNS 策略](../../adr/0049-client-udp-and-dns-policy.md)
- [ADR 0050：xp-transport 的按流目标 API](../../adr/0050-xp-transport-per-flow-target.md)
- [ADR 0051：客户端配置模型与控制协议](../../adr/0051-client-config-and-control-protocol.md)
- [ADR 0052：core 降权为独立账户，daemon 保留 root](../../adr/0052-core-privilege-split.md)
- [ADR 0054：客户端路由模式与 Mihomo 风格规则引擎](../../adr/0054-client-routing-modes.md)
- [ADR 0055：客户端软硬路由资源档位](../../adr/0055-client-resource-profiles.md)
- [ADR 0062：客户端 rule 模式 DNS、域名还原与嗅探对齐 Mihomo](../../adr/0062-client-mihomo-dns-and-sniffing.md)

## Context and Scope

XP 目前只有服务端数据面：`xp` 是集群控制面，`xp-proxy` 是节点入口数据面（VLESS + REALITY +
XHTTP、SS2022、Hysteria2）。用户在 OpenWrt 路由器上使用 XP 服务时，只能靠外部客户端（Mihomo、
Sing-box 等）消费订阅，XP 自身没有客户端运行时，也没有面向路由器的管理面。

本主题定义一个 **OpenWrt 客户端产品**：以 `xp-proxy` 的协议实现复用的常驻客户端，配一个本地网页
管理面。对标 Mihomo 类产品，但不引入第二个协议实现。

- In scope：`xp-client` 单二进制的两个角色（`core` 数据面、`daemon` 管理面）；`xp-transport`
  承载库的提取；OpenWrt 打包（`procd`、`uci`、固件体积约束）；可行的主机先行验证路径；
  `AGENTS.md`、`docs/ops/**` 与部署矩阵的同步。
- Out of scope：把客户端接入 Raft 集群（受管辖的托管客户端另立
  [托管客户端主题](../managed-client/SPEC.md)）；在路由器上运行 `xp` 控制面；
  新增协议实现或改写 `xp-proxy-core` 的既有编解码；替换 `endpoint_probe`；容器部署路径的客户端
  形态；向任何防火墙/路由子系统做权限委托。

## 架构总览

### 进程模型

一个二进制、两个角色，由启动参数选定：

- `core`（`xp-client` 账户）：拥有 PacketIo、netstack、flow、出站池、全部会话与继承的 TUN fd；
  不拥有配置、订阅、网页。
- `daemon`（root）：拥有网页、配置、订阅、升级编排、TUN 创建与主 fd；不拥有任何数据包。

两条跨进程连线性质不同：**控制协议**（快照 / 状态 / stop）与**进程替换**（重启 / 回滚）。
数据包不跨 socket，热路径完全在 core 进程内。core 通过 `PR_SET_PDEATHSIG` 与 daemon 绑定：
daemon 死亡时 core 收到 `SIGTERM` 退出，由 procd 重启整对进程。

### crate 结构

```text
xp-proxy-core (lib)  ──► xp（控制面）、xp-proxy（数据面）
       ▲
xp-transport (lib)   ──► xp-proxy --outbound-config、xp 端点探测、xp-client
       ▲
xp-client (lib+bin)  ──► lib：PacketIo / netstack 桥接 / flow / 控制协议类型
                         bin：--role core | daemon
```

- `xp-transport` 独立的判据是消费者数量（三个）；客户端数据面只有一个消费者，不另立 `-core`
  crate，用同一 crate 的 lib target 换取可集成测试。
- 客户端进程不进 `xp-proxy`：其控制协议 v4 与 `xp` 构成成对替换契约，路由器升级不应被绑进去；
  两者的权限、生命周期与分发通道也不同。

### 三条路径

```text
数据：LAN → 内核路由 → xp0 TUN → PacketIo → netstack → flow → 出站池 → 远端 xp-proxy
控制：daemon ── unix socket ──► core（prepare / activate / status / stop；v1 不含 drain / rollback）
升级：SHA-256 校验 → 暂存并 fsync/chmod → .prev 备份 → 停 core → 原子替换
      → 启 core → 等 active；失败恢复 .prev 并等 active
```

### 已定与未定

- 已定：取包接口与 `/dev/net/tun`（ADR 0046）；client/core 拆分（ADR 0047）；
  用户态栈 `smoltcp` 0.13 + 自建桥接（ADR 0048）；crate 结构；控制协议版本化。
- 已定：core 降权为专用账户、daemon 保留 root（ADR 0052）。
- 未定：按用户约束的只读订阅包接口（后续主题）。

## Terms and Interfaces

- **Core**：`xp-client --role core` 进程，持有 TUN 设备、出站传输池与全部会话；启动时读取一次
  配置快照，运行期不写配置。
- **Daemon**：`xp-client --role daemon` 进程，持有配置、订阅与升级编排，不接触数据包。
- **Transport**：一个可用的出站描述，来自订阅解析或 URI 导入，落为
  `OutboundConfig` 的等价结构。
- **Package**：管理面导入的单位，可以是一条 `vless://` / `ss://` / `hysteria2://` URI，也可以
  是订阅 URL 的解析结果。
- **Routing Mode**：客户端对客户端流量的分流模式：`global` 全走 `GLOBAL` 策略组当前选中成员、`rule` 按有序规则匹配、
  `direct` 全部直连；DNS 上游默认直连，仅当 `respect-rules` 或 `#RULES` 选择出口时按规则分流。
- **Routing Rule**：一条 Mihomo 风格的匹配条件加一个 **Policy Target**；首个匹配生效，
  `MATCH` 作为列表末尾的兜底。
- **Policy Target**：连接决策的结果：`DIRECT`、`PROXY`（当前选中端点）、`REJECT`/`REJECT-DROP`、命名 Policy Group 或端点名。
- **DNS Enhanced Mode**：`normal`、`redir-host` 或 `fake-ip`；`normal` 只保留解析器与应答缓存（不记录映射、不做
  `preHandle`），`redir-host` 记录有界 IP→域名映射，`fake-ip` 返回可反查域名的合成地址。
- **Redir-Host Mapping**：本地 DNS 解析器从全局单播 A/AAAA 应答建立的有界 `IP → 域名` 映射，按 LRU 淘汰、
  不按 TTL 过期并保留 10 分钟宽限窗口。
- **Fake-IP**：按域名从配置地址池分配的唯一合成地址，连接进入时反查域名；映射无 TTL。
- **Sniffer**：规则匹配前对 TCP 首包的有界协议检查（TLS SNI、HTTP/1 Host 或 HTTP/2 authority），用于恢复或覆盖 TCP 连接
  （含纯 IP 目标与 `force-dns-mapping` 允许的 DNS 映射连接）的域名。
- **Rule Host**：域名规则使用的 Host：存在嗅探结果时取嗅探 Host，否则取恢复或协议携带的 Host。
- **Default Resolver / Direct Resolver / Proxy Server Resolver**：三种解析器角色；分别用于规则 GEOIP 懒解析与 fake-ip 真
  实解析、DIRECT 拨号与 DIRECT 健康探测、代理端点引导与控制面/VLAN 引导。
- **Subscription Snapshot**：一次拉取得到的不可变 `Package` 集合，带拉取时间与失败原因。
- **TUN Engine**：core 内从虚拟网卡读取 IP 包、按 TCP/UDP 分流、再交给出站会话的组件。
- Interface：出站承载来自 `crates/xp-transport`（`reality_tls`、`reality_stream`、
  `hysteria2_h3`、`outbound`）；`dial`、`xhttp_h2` 属于服务端中继路径，留在 `xp-proxy`；
  协议原语来自 `crates/xp-proxy-core`（`reality`、`vless`、`ss2022`、`hysteria2`）；
  `PacketIo`、netstack 桥接与 flow 派发位于 `crates/xp-client` 的 lib target。

## Goals and Non-goals

### Goals

- 在 OpenWrt 路由器上以两个常驻角色提供可用代理，且固件体积与常驻内存显著低于同功能 Go 客户端。
- 复用既有 native 协议实现，不产生第二套 REALITY / SS2022 / Hysteria2 代码路径。
- 用户在本地网页完成导入、切换、状态查看，不依赖云端或 XP 集群在线。
- 每个阶段都有可在路由器之外完成的验证关口，失败不推迟到真机才发现。

### Non-goals

- 取代完整 Mihomo 规则生态（`GEOSITE` provider、脚本规则、`IP-ASN`、`UID`、`DSCP` 与 relay
  链式策略组）；策略组与规则覆盖 `RULE-SET`、`GEOIP`、`PROCESS-NAME` 及成员健康探测，
  但不实现脚本规则与 UDP 代理。
- 在客户端内实现集群成员管理、加入/退出、Raft 复制。
- 支持非 OpenWrt 的路由器固件作为一等目标。

## 需求（Requirements）

### REQ-S0-FEASIBILITY：S0 可行性关口

- S0 必须在写 TUN 之前给出可复核的数字：musl 二进制的文件体积、常驻 RSS、交叉编译路径、三种出站协议在 musl 下的可用性，以及 REALITY 客户端与本项目监听的双端互通。
- 任何一项不成立都作为阶段门禁保持打开，不得以"后续再验证"推迟。

### REQ-S0-EVIDENCE：S0 证据形态

- S0 结论必须来自可重复的运行，而不是静态推断。
- 引用外部二进制的体积时注明版本、目标三元组与构建 tags，因为同产品的不同构建可相差数倍。
- 工具的度量必须与产品度量分开记录；测试装置自身的错误不得计入产品缺陷。

### REQ-CORE-REUSE：协议实现复用

- `xp-client` 的出站必须复用 `crates/xp-proxy-core` 的既有实现，不新增协议编解码。
- 客户端不得复制服务端的 listener 解析路径，也不得依赖 `ListenerSnapshot` 形态来表达出站。
- 客户端承载模块必须位于可被客户端依赖的 `xp-transport`（`outbound`、`reality_tls`、`reality_stream`、`hysteria2_h3`），不得以复制
  模块的方式交给客户端。
- `dial` 与 `xhttp_h2` 属于服务端中继路径，留在 `xp-proxy`，不进入客户端依赖。

### REQ-TUN-ENGINE：TUN 引擎

- TUN 引擎负责从虚拟网卡读取 IP 包、按方向与协议分流，并把会话交给出站。
- 取包入口是 `PacketIo` 接口（`read_packet` / `write_packet`，整包 IP 数据报），Linux 实现基于
  `/dev/net/tun`；引擎与分流层不得直接持有设备 fd（ADR 0046）。
- 接口创建、MTU 与 `IFF_UP` 由 daemon 以 `CAP_NET_ADMIN` 完成并经继承 fd 交给 core；core 不
  创建设备。TUN 不配置内核地址，DNS VIP 由打包侧用路由指向该设备，避免内核把发往 VIP 的查询
  当作本机流量。
- 路由、`ip rule`、`SO_MARK` 与 nftables 不进入任何客户端进程。
- UDP 与 DNS 的行为由 REQ-UDP-POLICY、REQ-DNS、ADR 0049 与 ADR 0062 定义；本主题内没有 UDP 中继。

### REQ-UDP-POLICY：UDP 策略

- v1 出口只有 TCP，不实现 UDP 中继。
- 未被本地处理的 UDP 一律回 ICMP port unreachable，不得静默丢包。
- QUIC 与依赖 UDP 的应用在 v1 不可用，属于已声明的降级，必须在网页与包内 README 中明示。
- 嗅探仅覆盖 TCP 的 TLS/HTTP，不做 QUIC 嗅探；除本地 DNS 外的 UDP 不进入嗅探或中继。

### REQ-DNS：本地 DNS 解析

- core 在 UDP 53 与 TCP 53 上本地应答，不把查询透传上游；查询解析按 ADR 0062 的 Mihomo 对齐语义执行，ADR 0049 的“全部 DNS 经隧道内
  DNS-over-TCP”与“无明文回退”已被取代。
- `dns` 配置采用 Mihomo 字段名与语义：`enhanced-mode`、`nameserver`、`fallback`、`fallback-filter`、
  `fallback-lazy-query`、`nameserver-policy`、`default-nameserver`、`proxy-server-nameserver`、
  `proxy-server-nameserver-policy`、`direct-nameserver`、`direct-nameserver-follow-policy`、
  `respect-rules`、`fake-ip-range`、`fake-ip-ttl`、`fake-ip-filter`、`fake-ip-filter-mode`、
  `fake-ip-disable-mapping`、`cache-max-size`；旧 `dns.upstream`/`dns.bootstrap_upstream`/
  `dns.cache_entries` 仅作为加载迁移输入（`bootstrap_upstream` 同时映射到 `proxy-server-nameserver` 与
  `direct-nameserver`），新文档只写新字段。
- `nameserver`/`fallback`/`nameserver-policy` 的上游连接默认直连，不经过规则或代理；套接字必须经 `SocketProtector` 保护
  （TUN 模式下未保护即 fail-closed）。`respect-rules: true` 仅让上述列表中未带显式 fragment 的条目按规则选择出口；
  `#RULES` 与 `#<proxy|group>`/`#DIRECT` 显式指定出口。任一
  `nameserver`/`fallback`/`nameserver-policy` 条目可经代理/组
  或 `#RULES` 分流时（包括 `respect-rules: true` 或显式代理 fragment），`proxy-server-nameserver` 必须非空，否则校验
  失败。bootstrap 解析器字段（`default-nameserver`、`proxy-server-nameserver`、
  `proxy-server-nameserver-policy`、
  `direct-nameserver`）不应用 `respect-rules`，且必须为直连条目：拒绝 `#RULES` 与 `#<proxy|group>`，允许无 fragment
  或 `#DIRECT`；`default-nameserver` 只接受纯 IP（无 fragment）。`proxy-server-nameserver-policy` 非空时要求
  `proxy-server-nameserver` 非空，否则校验失败。代理出口仅 TCP，经代理/组或 `#RULES` 命中代理的 DNS 上游强制使用
  DNS-over-TCP，`udp://#<proxy>` 在校验期拒绝。
- 首期上游协议只支持 UDP 与 TCP（裸 `ip:port` 默认 UDP，`tcp://` 显式 TCP；直连 UDP 在 TC 或超时后回落 TCP，这是产品增强，
  Mihomo 仅在 TC 时重试）；DoH/DoT/DoQ、`system`/`dhcp`、`prefer-h3` 与 ECS 不在本次范围。服务器主机名由
  `default-nameserver` 的纯 IP 列表解析；`#RULES` 评估使用已解析服务器地址并带递归保护，不触发 GEOIP 懒解析递归。
- **Default Resolver**：`nameserver-policy` 命中优先并绕过 fallback；`fallback-filter.domain` 命中只查 fallback；
  否则主
  `nameserver` 与 `fallback` 并发（`fallback-lazy-query: true` 时先主后 fallback）。主结果全部为未污染 IP（启用的
  `geoip` 过滤器接受该地址——属于 `geoip-code`（默认 `cn`）或属于其豁免地址——且启用的 `ipcidr` 过滤器不匹配）时采用
  主结果；任一启用的过滤器拒绝该地址（`geoip` 判定为非 `geoip-code` 且非豁免地址，或 `ipcidr` 匹配）时采用 fallback
  结果。`geoip` 过滤器将私网、回环、链路本地、未指定与组播地址视为未污染，`ipcidr` 不做该豁免。同列表多服务器并发
  查询、首个成功答案胜出；非 A/AAAA/CNAME 查询只走 `nameserver-policy` 或主 `nameserver`；应答缓存遵循本规范 TTL 语义
  （见下），不采用 Mihomo 的 stale-while-revalidate 与 5 秒 `SERVFAIL` 缓存；上游失败返回 `SERVFAIL`。
  `fallback-filter.geoip: true` 要求 `routing.geoip` 含对应 `geoip-code`（默认 `cn`）表，本地缺表时校验失败，Mihomo
  profile 导入时补充拉取对应国家表。
- 解析器角色：**Default Resolver** 用于规则 GEOIP 懒解析、fake-ip 真实解析与未配置 direct 解析器时的 DIRECT 拨号；
  **Direct Resolver** 使用 `direct-nameserver`（未配置时回退 Default Resolver，
  `direct-nameserver-follow-policy` 决定是否
  复用 `nameserver-policy`）用于 DIRECT 出站拨号与 DIRECT 健康探测；**Proxy Server Resolver** 使用
  `proxy-server-nameserver-policy`（与 `nameserver-policy` 相同的 domain pattern 匹配代理端点域名并
  优先）与 `proxy-server-nameserver`（未配置时回退 Default Resolver）用于代理端点域名引导、控制面拉取与 VLAN 引导。
- TTL 为 0 的记录不进入应答缓存；缓存命中只公布实际剩余 TTL，夹在 1..3600 秒，不得把将过期的记录续长；fake-ip 应答 TTL 取 `fake-ip-ttl`（默认 1，最小
  1）。
- 上游应答必须与所问问题一致：name、qtype 与 qclass 全部匹配才可写入缓存；16 位 ID 单独不足以确认一条应答。
- 并发解析上限按档位为 soft 64 / hard 16，超限的查询直接丢弃并计入 `dns_dropped`，不得无界起任务。
- 缓存键把域名折叠为小写，避免大小写变体绕过缓存。
- DNS 应答缓存与 **Redir-Host Mapping** 都是 **LRU**：容量满时淘汰最久未被使用的一项；命中会提升该项为最近使用，因此热点域名与正在被连接使用的地址不会因一次性查询
  把容量填满而被随机挤掉。
- 同名并发查询合并为一次上游请求；leader 失败时等待者重新选举，不得把等待者永久挂起。
- 非 IN 查询类返回 `NOTIMP`，不得用 IN 缓存应答。
- UDP 应答超过 1232 字节时必须截断并置 TC，让客户端改走 TCP，不得让数据报被栈静默丢弃。
- 查询带 EDNS0 `OPT` 记录时，应答必须带自己的 `OPT`（公布 1232），有效上限取 `min(客户端公布值, 1232)` 且不低于 512；客户端没带 `OPT` 时不得擅自添
  加。
- `enhanced-mode` 支持 `normal`、`redir-host`、`fake-ip`；库默认 `redir-host`，终端产品默认配置使用 `fake-ip`。`normal`
  只保留解析器与应答缓存，不记录 `IP → 域名` 映射、不分配 fake-ip，也不做 `preHandle` 恢复。`redir-host` 的 **Redir-Host Mapping**
  为 LRU（soft 4096 / hard 1024）且不按 TTL 过期，使用固定 10 分钟宽限窗口，只记录全局单播 A/AAAA 应答；`fake-ip` 同样记录映射，除非
  `fake-ip-disable-mapping: true`。
- `fake-ip` 池默认 `198.18.0.1/16`（gateway `.1`、first `.4`、last `.255.255`），按域名顺序分配、回绕并在冲突时先删旧映射；
  `host→ip` 与 `ip→host` 双 LRU（soft 1000 / hard 512），无 TTL，持久化存储不在本次范围；`fake-ip-filter` 支持
  `blacklist`（默认）、`whitelist` 与 `rule`（规则模式命中条目不使用 fake-ip），条目支持 domain pattern；
  `rule-set:` 与 `geosite:`
  不支持并在校验期拒绝；无 IPv6 range
  时 AAAA 返回空，SVCB/HTTPS 在 fake-ip 下返回空 `NOERROR`，在 `redir-host`/`normal` 下按非 IP 查询转发主 `nameserver`。
- `enhanced-mode` 为 `fake-ip`/`redir-host` 时，TUN 接收连接先执行 `preHandle`：fake-ip 命中清空目的 IP 并记录域名
  （`DNSFakeIP`），redir-host 映射命中保留目的 IP（`DNSMapping`）；目的 IP 落在 `fake-ip-range` 内但 fake 映射缺失时返回
  明确错误（TCP 在启用嗅探时可先尝试嗅探恢复，UDP 直接丢弃）；范围外真实 IP 目标保留目的 IP 继续处理（启用嗅探时按序
  嗅探）。
- 规则匹配前按 `preHandle` → 嗅探 → GEOIP 解析 → 规则匹配 → 拨号处理；嗅探仅覆盖 TCP 的 TLS ClientHello SNI、HTTP/1
  `Host`/absolute-URI 与 HTTP/2 `:authority`（HPACK），不做 QUIC 嗅探与 UDP 中继。`sniffer` 字段与默认值对齐 Mihomo：
  `enable` 默认 false（终端产品默认配置为 true）、
  `override-destination`/`force-dns-mapping`/`parse-pure-ip` 默认 true、
  `sniff.TLS` 端口默认 443、`sniff.HTTP` 端口默认 80、协议级 `override-destination`、`skip-domain`/`force-domain`/
  `skip-src-address`/`skip-dst-address`；`shouldOverride` 按
  `skip-src-address`/`skip-dst-address`、`Host` 为空且
  `parse-pure-ip`、`DNSMapping` 且 `force-dns-mapping`、`force-domain` 判定；`skip-domain` 在嗅探成功后拒绝替换。失败
  缓存 LRU 128、600 秒、同目的超过 5 次失败跳过（`force-domain` 除外）。
- 嗅探成功记录 `sniff_host`；`override-destination` 为 true（全局或协议级）时令 `Host = sniff_host` 并清空目的 IP，否则
  保留原 `Host`/目的 IP，域规则通过 `RuleHost = sniff_host.or(host)` 使用嗅探结果。GEOIP/IP 规则仅在目的 IP 为空时用
  `Host` 经 **Default Resolver** 懒解析一次并写回目的 IP，`no-resolve` 跳过解析。嗅探实际执行时（未开启、命中
  `skip-src-address`/`skip-dst-address`、嗅探失败缓存跳过或协议/端口不适用时不预读），`Reject` 可先读取嗅探字节再关闭
  （包括随后被 `skip-domain` 拒绝替换的情况）；其余情况保持读取首包前关闭。
- DNS 与嗅探配置随 `Prepare` / `Activate` 与路由快照同代热切换；DNS 配置变化清空应答缓存，
  **Redir-Host Mapping** 与 fake-ip 池跨 DNS 配置重载保留，代理端点切换清空缓存与映射。
- 服务器地址是域名时，引导解析由 **Proxy Server Resolver** 执行，socket 绑定 `wan_iface`（Linux `SO_BINDTODEVICE`）；A 与
  AAAA 并行发出，各用独立 socket 以保证应答不串，每次最多两次尝试、5 秒超时；两条都拿到地址时优先返回 A。引导解析只查询该主机名，不使用系统解析器，也不查询其他主机；选中的地址写入日
  志：`xp-client: bootstrap <host> -> <ip> via <upstream>`。
- 客户端必须提供可开关的 `diagnostics.flow_decisions`（默认 false），开启时按流记录入站、源、目的、`Host`、嗅探结果、解析目的 IP、命中规则（来源/行号/原
  文）、目标与策略组链路及解析器角色，并以令牌桶限流与抑制计数；`client_log` 在文件或父目录被外部删除/替换时必须重建父目录（0700）并重新打开日志文件（0600），轮转失败不得继续写
  unlinked 句柄。

### REQ-SELF-EGRESS：客户端自身出站

- 客户端到代理服务器的连接必须绑定配置的 WAN 接口（`SO_BINDTODEVICE`），不得回流进 TUN。
- 服务器地址为域名时，引导解析走 REQ-DNS 描述的绑定路径、明文、仅针对该主机名，并写入日志。
- WAN 接口名变更后必须重建出站池并重新解析服务器地址，不得沿用旧绑定。
- 出站 socket 保护（`SocketProtector`）已覆盖 `hysteria2` QUIC UDP socket；配置 `wan_iface` 时，
  包括 `hysteria2` 在内的出站连接同样按 `SO_BINDTODEVICE` 绑定到该接口，不再拒绝共存。

### REQ-PLANE-SPLIT：控制面与数据面分离

- 客户端是单一二进制、两个角色，角色由启动参数 `--role core|daemon` 选定，不由构建产物区分。
- `core` 持有 TUN、PacketIo、netstack、flow、出站池与全部会话；`daemon` 持有配置、订阅、网页与升级编排。
- 控制 socket 只承载期望状态与状态回报，任何数据包不得跨 socket；数据面热路径完全在 core 进程内，拆分不得引入每包开销。
- core 在启动时向内核登记 `PR_SET_PDEATHSIG`（`SIGTERM`），daemon 死亡时 core 随之退出，由 procd 重启整对进程。
- 一个 TUN 设备只属于一个 fd，第二个 core 无法接管，未被监督的 core 也无法被升级或 drain；因此 core 不设计成比 daemon 活得久。
- 拆分的目的不是延长 core 的生命周期，而是隔离管理面（HTTP API、网页、升级）与数据面状态机，使一次失败的升级不破坏转发状态。
- core 不写配置文件；启动时读取一次 daemon 落盘的快照，运行期状态变更只经控制协议下发。配置只有一个所有者（daemon）。
- `daemon` 以 root 运行并独占特权动作：创建 TUN（`CAP_NET_ADMIN`）、替换安装二进制、编排升级。
  `core` 以包创建的 `xp-client` 账户运行，仅保留 ADR 0052 规定的条件性 `CAP_NET_RAW`（配置
  要求绑定 WAN 接口时），也不保留 supplementary groups。
- `core` 需要的 TUN 与配置文档都以继承描述符交付，从不自行打开 `/dev/net/tun`，也不读取
  `0600 root` 的凭据文档（仅当以 root 直接运行 `core` 的主机门禁才在环境变量缺失时自行打开；
  daemon 启动的 `core` 不走该回落）。账户缺失时 `core` 以 root 启动并在日志里说明这一降级。
- `daemon` 常驻持有 TUN 主描述符，每次启动 `core` 时复制一份交给子进程，所以只替换 `core`
  的升级不会让接口消失，引用它的路由与 `ip rule` 也不需要在升级窗口里重建。
- 账户由包在安装期创建、卸载期删除；卸载后 `/etc/passwd`、`/etc/group`、`/etc/shadow` 必须回到
  安装前的内容。控制 socket 目录归 `core` 账户所有，socket 仍为 `0600`。
- 控制协议走 Unix socket：4 字节大端长度前缀后接 JSON；请求是一个对象，含 `protocol_version`、
  `request_id` 与 `operation` 三个字段。
- `operation` 以 `kind` 区分操作；`prepare` 额外携带 `snapshot`，`activate` 与 `rollback` 携带 `generation`。
- 应答含 `protocol_version`、`version`、`pid`、`request_id`、`generation`、`state`、`ok`，
  并按需携带 `error` 与 `metrics`。
- 操作集为 `status`、`prepare {snapshot}`、`activate {generation}`、`drain`、`stop`、
  `rollback {generation}`。
- `state` 取 `idle` / `prepared` / `active` / `draining` / `stopped` / `rejected` / `failed`。
- `prepare` 返回它暂存的 generation（每次 prepare 递增的单调计数）；`activate` 必须携带完全相同的值，更新的一次 prepare
  会让旧的失效（`generation N is stale: snapshot M is pending`）。
- v1 的 `drain` 与 `rollback` 直接拒绝（`drain is not implemented` / `rollback is not implemented`），不得假装成功。
- 控制 socket 目录 `/var/run/xp-client` 由 init 脚本以 `0750`、属主 `xp-client` 创建，socket 由 core 绑定且为 `0600`。
- 控制协议必须自带版本号；core 拒绝不匹配的 `protocol_version`（`protocol_version N unsupported`），不得静默降级。

### REQ-CONFIG-MODEL：配置与状态模型

- 客户端配置是节点本地的 `/etc/xp-client/config.json`（`schema_version: 1`），字段包括可选 `wan_iface`、
  `tun {name, mtu}`、`limits {max_connections, tcp_buffer_kib}`、`dns`（Mihomo 字段名：`enhanced-mode`、
  `nameserver`、`fallback`、`fallback-filter`、`fallback-lazy-query`、`nameserver-policy`、
  `default-nameserver`、`proxy-server-nameserver`、`proxy-server-nameserver-policy`、
  `direct-nameserver`、`direct-nameserver-follow-policy`、`respect-rules`、`fake-ip-range`、
  `fake-ip-ttl`、`fake-ip-filter`、`fake-ip-filter-mode`、`fake-ip-disable-mapping`、`cache-max-size`）、可
  选 `sniffer`（`enable`、`override-destination`、`force-dns-mapping`、`parse-pure-ip`、`sniff.TLS/HTTP`、
  `skip-domain`、`force-domain`、`skip-src-address`、`skip-dst-address`）、可选
  `diagnostics {flow_decisions}`、可选旧版 `server`、
  `endpoints[] {id, name, server {address, transport}}`、`selected`、可选
  `subscription {url, updated_at, interval_secs, import_profile_network}`、以及可选 `reality_private_key`
  （客户端 X25519 私钥，首次导入时生成）与可选 `routing` 包含 `mode`、`rules[]`、`subscription_rules[]`、`proxy_groups[]`、
  `group_selections{}`、`rule_providers{}`、`geoip{}` 与 `sub_rules{}`；其中 `rule_providers`、`geoip` 与
  `sub_rules` 为导入后持久化的策略数据，缺失时视为空映射。
- 旧 `dns.upstream`/`dns.bootstrap_upstream`/`dns.cache_entries` 仅作为加载迁移输入（`bootstrap_upstream` 同时映射到
  `proxy-server-nameserver` 与 `direct-nameserver`），新文档只写 Mihomo 字段；旧版二进制无法读取缺少 `upstream` 的新文档，降级前需恢
  复旧字段。
- 缺少 `routing` 等价于 `mode: "global"` 且规则为空；`routing.mode` 只取 `global` / `rule` /
  `direct`。`rules` 是本地严格校验的规则行；`subscription_rules` 来自订阅 profile 的 `rules:`，
  不支持或非法的行跳过并进入诊断，不拒绝整份文档。规则数量上限按档位为 soft 4096 / hard 1024、单行上限 512 字节，
  本地规则出错必须拒绝保存/加载；订阅规则诊断最多保留 64 条。
- 配置不写入任何集群状态。
- 每个端点的 `transport` 携带该端点自己的凭据；REALITY 客户端私钥字段是 `private_key`，文档没有顶层 `user` 对象，也没有 `public_key`
  字段（服务端公钥字段是 `server_public_key`）。
- `transport` 的形态固定，三种协议分别为：
  `{"kind":"reality","server_name","server_public_key","private_key","short_id","path","uuid"}`、
  `{"kind":"ss2022","server_psk","user_psk"}`、
  `{"kind":"hysteria2","server_name","auth","cert_pin_sha256","obfs_password","allow_insecure"}`。
- 加载和每次 API 写入都必须校验边界：`schema_version` 必须是 1。
- `tun.name` 非空、短于 16 字节、不含 `/`、空格、制表符或 NUL，且不是 `.` 或 `..`。
- `tun.mtu` 576..9000；`limits.max_connections` 1..10000；`limits.tcp_buffer_kib` 4..1024。
- `dns.cache-max-size` 16..65536；`nameserver`/`fallback`/`default-nameserver`/
  `proxy-server-nameserver`/
  `direct-nameserver` 以及 `nameserver-policy`/`proxy-server-nameserver-policy` 的值（单值或列表）必须解析为受支持的
  UDP/TCP `ip:port` 或 host:port（端口非零、非回环；`default-nameserver` 只接受纯 IP），拒绝
  `https://`/`tls://`/`quic://`/`dhcp://`/`system`。
  `nameserver`/`fallback`/`nameserver-policy` 中任一条目可经代理/组或
  `#RULES` 分流时（包括 `respect-rules: true` 或显式代理 fragment），`proxy-server-nameserver` 必须非空；bootstrap
  解析器字段（`default-nameserver`、`proxy-server-nameserver`、
  `proxy-server-nameserver-policy`、`direct-nameserver`）
  必须为直连条目，拒绝 `#RULES` 与 `#<proxy|group>`（`default-nameserver` 无 fragment），允许无 fragment 或 `#DIRECT`；
  `proxy-server-nameserver-policy` 非空时要求 `proxy-server-nameserver` 非空；`udp://#<proxy>` 拒绝；
  `fallback-filter.geoip: true` 要求 `routing.geoip` 含对应国家表。
- `sniffer` 端口非零，域名/CIDR matcher 复用规则语法，`sniff.QUIC` 拒绝；`fake-ip-range` 为 IPv4 CIDR 且不与回环、
  链路本地及 RFC 1918 私有网段重叠；`fake-ip-ttl >= 1`；`fake-ip-filter-mode` 取 `blacklist`/`whitelist`/`rule`。
- 非空的 `selected` 必须解析到端点；解析不到是错误，不得静默回退。
- 配置读写必须原子：一个进程级保存锁、同目录的每进程 staging
  文件 `.config.json.<pid>.tmp`（`0600`）、`sync_all`、一次原子 `rename`，随后对目录 `fsync`。
- 保存失败必须删除自己的 staging 文件；并发写入不得发布半份文档。
- 写失败时保留上一份完整配置或返回明确错误，不得留下截断文件。

### REQ-WEB-ADMIN：本地管理面

- 管理面默认只监听 `127.0.0.1:6170`；把它暴露到局域网是操作方的显式配置改动，不是默认行为。
- 认证凭据由本地生成或首次写入时设置，没有默认口令。
- 管理面在导入、切换、状态查询与升级上提供稳定 API；页面每 2 秒轮询 `/api/status`，不使用 SSE。
- 不使用 SSE 的原因是 `EventSource` 无法携带 `Authorization` 头，把令牌放进查询串又会泄漏进日志。
- 页面必须由带逐响应 nonce 的 `Content-Security-Policy` 提供：`default-src 'none'`、`connect-src 'self'`。
- 所有来自订阅的字符串只能以文本节点写入 DOM（`textContent`），不得拼进 HTML 标记；
  节点只在值变化时更新，避免 live region 每轮轮询重复播报。
- 页面与包内 README 必须明示 v1 只代理 TCP，UDP 与 QUIC 不在隧道内。
- `PUT /api/config` 必须先校验文档，并拒绝仍带 `***` 脱敏占位符的文档（`<path> still holds the *** placeholder`）。
- 当 `tun`、`limits` 或 `wan_iface` 变化时，`PUT /api/config` 必须在应答的 `restart_required` 中列出这些字段，因为 core 只在启
  动时读一次；`dns` 与 `sniffer` 配置随 `Prepare` / `Activate` 热切换，不列入 `restart_required`。
- 未认证连接必须有界：最多 64 条并发，10 秒内必须交付请求。
- 管理面禁止提供能扩大系统权限的操作（防火墙、路由表、系统服务管理）；唯一例外是内核升级，且必须走固定流程（见 REQ-UPGRADE），不得提供任意命令执行。
- 管理页是桌面管理面：按指针与键盘设计，不做触屏适配，不为窄视口引入移动断点或触控目标补偿；
  它的验收只看桌面浏览器。
- 可访问性底线：每个控件有程序化标签，错误以 `role="alert"`、结果以 `aria-live="polite"` 播报，
  页面自绘可见焦点环；颜色与圆角取控制台 token（`web/src/styles.css`），两边不得各自造值。
  对比度按 1.4.11 与 1.4.3 判定：表单控件边界对卡片 ≥3:1、焦点指示实色 ≥3:1、正文与其各状态
  （含 hover）≥4.5:1；语义色分填充与文字两个角色，浅色背景上的正文级语义文字用 `*-text`。
- 轮询不得摧毁键盘焦点：统计与端点行按 key 复用节点，只更新变化的文本；同一时刻最多一个在途
  `/api/status`，页面隐藏时停止轮询。
- 状态必须能回答“流量在不在动”：分别呈现上下行字节、入站包数与 DNS 查询/丢弃，并标注取样时刻；
  连续读取失败要显示为过期，而不是停在一个仍在更新的旧快照上。
- `GET /api/status` 的 `routing` 对象包含 `mode`、`revision`、`rules_count`、`subscription_rules_count`、
  `groups_count` 与 `diagnostics`，不得在每 2 秒轮询中携带完整
  规则原文；`GET /api/routing` 按需返回 `mode`、`revision`、本地 `rules`、`proxy_groups`、
  `group_selections`、计数与诊断。`PUT /api/routing` 接受
  `{mode?, rules?, proxy_groups?, group_selections?, selected?}`，缺省字段保持不变，
  `group_selections` 合并更新，`selected` 更新遗留选中端点；先校验并持久化，再热应用；持久化失败不得
  改变运行中的策略。
  管理页提供模式分段选择（图形化选择路由策略）与 Mihomo 本地规则原文编辑；规则必须通过
  文本语法配置，不提供图形化逐条规则编辑器；订阅规则只读显示条数。
- 端点切换必须留下可核验的状态：选中行有 `aria-current` 与不依赖颜色的视觉标记，切换结果经
  live region 播报，且该行按钮在变成“当前”后仍留在焦点顺序里，键盘焦点不因此回到页首。
- 不可逆与高风险动作（替换端点、升级内核）必须用页内对话框列出对象与后果后再确认，
  不使用浏览器原生 `confirm`。
- 失败必须按 输入 / 网络 / 认证 / 内核 分类，给出中文原因与下一步，后端原文只作折叠详情；
  令牌失效时先说明再清除会话。

### REQ-UPGRADE：升级与回滚

- 配置与订阅变更必须热生效：新建传输池、原子切换，新流使用新池、既有流保持旧池直到结束；不得为配置变更重启 core。
- 二进制替换允许有界中断，但必须保留上一版本、在替换前校验提供的 SHA-256、首启失败时回滚，不得把设备留在无流量状态。
- 升级事务固定为：暂存并校验二进制 → `fsync` / `chmod` → 把已安装二进制复制为 `.prev` → 停止 core → 一次原子 `rename`
  覆盖安装路径（安装路径在替换期间不会缺失）→ 启动 → 等待 active generation。
- 失败时恢复备份，并且只有恢复后的 generation 真的变为 active 才可报告 `rolled_back: true`；仅仅重新拉起进程不算回滚成功。
- 升级报告必须带 `stage`（`preflight` / `install` / `activation` / `complete`）。预检失败意味着
  安装路径与 core 都未被改动，API 与页面不得声称核心可能已停止；只有 `activation` 阶段失败且
  `rolled_back: false` 才允许出现该结论。
- 升级锁被持有时 core 监控不得退出 daemon，让一次坏的首启走到回滚，而不是先杀掉监督者。
- 网页触发的 core 升级必须在 daemon 侧完成并可持续观察（进度、失败原因、回滚结果）；daemon 自身被升级时整对进程一起重启，允许有界中断，但不得破坏配置与回滚状态。
- 客户端升级不要求服务端同版本；线协议兼容性由既有能力协商承担，不引入客户端与服务端的配对切换。
- 用量计数跨重启要么持久化，要么在升级后显式清零并上报，不得静默归零；本实现取上报：
  `/api/status` 的 `counters.since` 是按 core uptime 反推的起算时刻，`counters.reset_at`
  只在同一 daemon 观察到 core 的 pid 变化时出现，页面同时展示两者。

### REQ-SUBSCRIPTION：订阅与导入

- 支持单条 URI 导入与订阅 URL 拉取，两者产出一致的 `Transport` 表示。
- 拉取失败必须保留上一次成功的集合并标注失败原因，不得清空用户已有配置。
- 订阅内容的解析复用既有 Mihomo 兼容面（profile/provider）语义，不新增第三套订阅格式。
- Mihomo profile 的 HTTP `proxy-providers` 在导入/刷新时拉取并展开为端点；`proxy-groups` 的
  `use` / `filter` / `exclude-filter` / `empty-fallback` 展开为具体成员。provider 拉取失败使本次
  导入失败并保留旧集合；切换订阅 URL 时，旧 `selected` 不在新集合中则清除并重新选择。
- 配置了订阅后由 daemon 按 `subscription.interval_secs` 自动刷新；该值域为 60..2_592_000 秒，
  缺省 86_400 秒，越界在加载与每次 API 写入时拒绝，`url` 必须是 http 或 https。
- 调度以 `updated_at` 为准：`updated_at + interval` 已过、时间戳不可解析、或时间戳晚于本机
  时钟时都立即尝试，不让一个读不出来的时间戳把刷新冻死一个周期。
- 自动刷新失败必须保留已安装的端点集合、`selected` 与 `updated_at`，只更新
  `last_attempt_at` 与 `last_error`；失败后的下一次尝试延迟取 `min(interval, 300)` 秒。
- 一次在途拉取不得复活操作方在此期间清空或改指的订阅：文档中的 `url` 与在途请求不一致时
  放弃该次结果。
- 生效的 `interval_secs`、`last_attempt_at` 与 `last_error` 必须由 `/api/status` 返回并由
  管理页展示；失败时页面必须说明仍在使用上一次成功的端点。
- 管理面必须能改刷新周期（`PUT /api/subscription`），越界值在写盘前拒绝，改后立刻重排，
  不让新周期等旧截止时间跑完；`/api/status` 还要返回 `next_due_at`，页面显示下次刷新时刻。
- Mihomo profile 的 `rules:` 导入为 `routing.subscription_rules`；订阅刷新成功才替换该列表，
  刷新失败保留旧端点集合与旧订阅规则。集群 `/xp-client` 投影在非空时自动按 `node_id` /
  `node_name`（兼容缺少该字段的旧服务端时按服务器 host 回退）合成单节点 `fallback` 组与内置
  公开规则蓝本（不含任何私有规则集，`mode: rule`，且 `💎 高质量` / `💎 节点选择` 不兜底
  `DIRECT`）；公开 `rule-providers` 与 GeoIP 先直连拉取，直连失败后自动经刚导入的可用端点代理
  拉取，两者都失败时保留已有缓存并记入诊断，不阻塞节点安装。空集合投影仍按权威结果清空并停流。
- Mihomo profile 顶层 `mode: rule|global|direct` 导入为 `routing.mode`；缺少该字段时保留当前
  模式，未知取值进入导入 `skipped` 列表而不改变现有模式。
- Mihomo profile 的 `dns:` 与 `sniffer:` 段仅在 `subscription.import_profile_network: true` 时导入；导入保持宽松诊断语
  义，不支持字段（`geosite:`、DoH/DoT/DoQ、`prefer-h3`、`fake-ip-range6`、旧 `sniffing`）进入诊断而不使订阅失败；开关关闭时本地配置权威。
  profile 启用 `fallback-filter.geoip` 时在导入/刷新阶段补充拉取对应国家 GeoIP 表。

### REQ-ROUTING：三模式与 Mihomo 风格规则

- 支持 `global`、`rule`、`direct` 三种模式；模式与规则由 `Prepare` / `Activate` 热切换，
  已建立连接保留原路径，不得为模式切换重启 core 或重建 TUN。
- `global` 的客户端流量全部交给 `GLOBAL` 策略组当前选中的成员（DNS 上游默认直连，仅当 `respect-rules` 或 `#RULES` 选择出口时按规则分流）；
  `direct` 全部由 core 直接拨号
  （存在 `wan_iface` 时绑定 WAN 接口）；`rule` 按本地规则、订阅规则顺序匹配，首条命中决定 `Direct` / `Proxy` /
  `Reject`，未命中时兜底 `Direct`。
- 支持 Mihomo 规则类型：`DOMAIN`、`DOMAIN-SUFFIX`、`DOMAIN-KEYWORD`、`DOMAIN-WILDCARD`、
  `DOMAIN-REGEX`、`IP-CIDR`、`IP-CIDR6`、`IP-SUFFIX`、`SRC-IP-CIDR`、`SRC-IP-CIDR6`、
  `SRC-IP-SUFFIX`、`DST-PORT`、`SRC-PORT`、`NETWORK`、`IN-TYPE`、`AND`、`OR`、`NOT`、
  `MATCH`、`RULE-SET`（classical / ipcidr / domain provider，支持 `no-resolve`、`src` 与逻辑组合）、
  `GEOIP` / `SRC-GEOIP`（按导入的 GeoIP 表匹配 IP）与 `PROCESS-NAME`（按 FlowContext 的
  进程字段匹配；TUN 入口没有进程归属时不会命中）。接受 `no-resolve`、`src` 参数与端口范围，
  `IP-SUFFIX` / `SRC-IP-SUFFIX` 按地址低位前缀位比较并同时接受 IPv4/IPv6。
  `IP-CIDR` / `SRC-IP-CIDR` 同时接受 IPv4 与 IPv6，`IP-CIDR6` / `SRC-IP-CIDR6` 仍要求 IPv6。
  domain provider 行支持精确域名、`.` 仅子域、`+.` 精确加子域与 `*` / `?` 通配符。
  规则与 provider 边界：规则上限按档位 4096/1024，单行 512 字节，逻辑嵌套 16 层，诊断最多 64 条；
  rule-provider 总条目上限 16384，抓取最多 128 个且合计不超过 16 MiB（proxy-provider 32 个、
  合计不超过 16 MiB、解析出的端点合计不超过 4096 个）；provider/GeoIP 解析总超时 120 秒，
  订阅与 provider YAML 拒绝 anchor/alias 展开（扫描覆盖文档标记与 flow key，JSON projection
  不经过 YAML 扫描）；`DOMAIN-REGEX` 空表达式在顶层、逻辑子规则与 provider 行均拒绝；
  `RULE-SET,...,src` 中 provider 的普通与 `SRC-*` 匹配都读取源地址/端口；GeoIP 合并后范围上限 524288、原始 CIDR 上限
  2000000、最终展开 CIDR 上限 524288、扫描网络条目上限 2000000 且扫描不超过 30 秒，缺失国家
  只影响引用它的规则诊断。
  `MATCH` 必须位于合并规则末尾，本地 `MATCH` 之后的订阅规则跳过并进入诊断。`GEOSITE`、
  `IP-ASN`、`UID`、`DSCP`、`IN-USER`、`IN-NAME`、`REMATCH-NAME`、`SUB-RULE` 等暂不支持并
  必须报告诊断，不得静默当作任意目标。
- 支持 Mihomo 策略组：`routing.proxy_groups` 定义 `select` / `url-test` / `fallback` /
  `load-balance` 组，成员可为端点名称或 id、其他策略组、`DIRECT`、`REJECT`/`REJECT-DROP`、`PROXY`；
  禁止环、未知成员以及端点与策略组的重名；`GLOBAL` 为内置策略组（全部端点、用户策略组、
  `DIRECT`、`REJECT`，以及遗留单 `server` 配置或端点与用户策略组均为空时的 `PROXY`）。`select` 的当前成员持久化在
  `routing.group_selections`，切换后热生效；`GLOBAL` 选择端点时同时同步遗留
  `config.selected`，`selected` 更新也同步 `group_selections.GLOBAL`，两者冲突时拒绝，
  使端点页的当前项与实际选择一致；`global`
  模式交给 `GLOBAL` 选中成员，`rule` 规则目标可以是策略组名、端点名或保留目标
  `DIRECT`/`PROXY`/`REJECT`/`REJECT-DROP`；`PROXY` 仍指向当前选中端点。订阅规则中未知目标
  仍归一为 `PROXY` 并写入诊断。`url-test`/`fallback`/`load-balance` 的池按“任一成员可能被
  选择”准备，不依赖当前健康数据；`select`/`relay` 也按任一成员可能被回退选择建池，
  `relay` 链式组不支持。
  解析失败的可选端点被排除，不会被动态组选中；组无法解析到可用成员时按 `REJECT` 处理，
  不回落 `DIRECT`；`select` 组自身的 `url` 不参与健康判定。core 后台遵循抗抖动 `HealthCheck`
  语义：动态组缺省 `url` 使用 `http://www.gstatic.com/generate_204`，缺省 `interval` 为 `300s`，
  缺省 `lazy` 为 `true`，缺省 `timeout` 为 `5000ms`，缺省 `max-failed-times` 为 `5`；每个动态组
  独立按自身 `interval` 与 `lazy` 调度（启动时执行首测，后续周期仅在过去一个 `interval` 内有
  真实业务流量 `touch` 过该组时执行）。探测经成员隧道向测试 URL 发起真实 HTTP/HTTPS `HEAD`
  请求，收到合法 `HTTP/` 状态行即判定成功而不必等待对端 FIN/EOF；未探测过的成员默认
  `alive = true`，仅延迟读取要求已测通记录；周期探测引入连续失败防抖（首次失败不立即切换，
  约 `2s` 后自动快速复核，连续 `3` 次失败才标为不健康，任意 `1` 次成功立即恢复并清零计数）。
  真实业务拨号区分代理隧道失败与目标站拒连（`TargetRejected` 视作隧道可用并清零失败计数，
  `"connection refused"` 不再绕过 `max-failed-times` 立即触发重测）；其余隧道失败在 `timeout`
  窗口内达到 `max-failed-times` 次后触发复核，超出窗口则重置计数。当 `fallback` 组已降级跳过
  高优先级子组时，其周期探测会递归覆盖被跳过子组内的全部候选叶子端点（`Select` 子组仅沿选中
  分支展开），避免内层子组全灭且 `lazy: true` 时陷入无法恢复的死角。测试 URL 仅接受
  `http`/`https`，`DIRECT` 解析结果含回环、私网、链路本地、CGNAT 或保留地址时跳过并记为不健康；
  健康记录按 `(endpoint, url)` 隔离，同一批次内重复 `(endpoint, url)` 按最大 timeout 去重，
  并发上限为 10，下一轮从探测完成时间起算 interval。
  `url-test` 选健康且延迟最低的成员并尊重 `tolerance`；`fallback` 选首个 `alive` 成员；
  `load-balance` 仅支持 `round-robin` 并在 `alive` 成员间轮询；`url-test` 无已测通延迟数据时
  保留可用运行时 current，否则取首个可用成员；`fallback`/`load-balance` 全不可用时回退到
  成员顺序。快照切换只继承 server/transport 指纹未变化端点的健康记录。
- 管理页参考 Zashboard：路由区分“策略”与“规则”两个视图；“策略”视图提供模式分段选择、
  策略组筛选与全部收起/展开，每个策略组卡片显示组名、类型、当前成员及其元信息、成员网格；
  `select` 组（含 `GLOBAL`）点击成员立即切换并持久化，`url-test`/`fallback`/
  `load-balance` 只读展示自动选择（不把配置成员误标为运行时 current），不在管理页编辑策略组定义；
  模式、规则与选择分别提交，不重发陈旧字段；取消规则编辑会重新拉取详情；本地规则默认只读展示，点击
  “编辑本地规则”单独进入编辑模式后以 Mihomo 原文文本编辑，禁止图形化逐条配置规则。
- 域名规则依据 **Rule Host** 匹配：嗅探成功时优先 `sniff_host`，否则使用 `preHandle` 恢复的域名或协议携带的域名；
  `redir-host` 映射保留目的 IP，`fake-ip` 恢复清空目的 IP，`override-destination: false` 的纯 IP 嗅探保留目的 IP 供
  GEOIP 匹配；GEOIP/IP 规则在目的 IP 为空时经 **Default Resolver** 懒解析 `Host` 一次并写回目的 IP，`no-resolve` 跳过。
  直接 IP、DoH/DoT 或未经过本客户端 DNS 的连接在嗅探失败时只能匹配 IP/端口或兜底规则。嗅探实际执行时（未开启、命中
  `skip-src-address`/`skip-dst-address`、嗅探失败缓存跳过或协议/端口不适用时不预读），`Reject` 可先读取嗅探字节再关闭
  （包括随后被 `skip-domain` 拒绝替换的情况）；其余情况保持读取首包前关闭，不建立出站。
- 流级决策诊断由 `diagnostics.flow_decisions` 控制（默认 false），开启时记录命中规则（来源/行号/原文）、目标与策略组链路、`Rule Host` 与
  GEOIP/DIRECT 使用的解析器角色，并以令牌桶限流与抑制计数避免日志轮转抖动。
- 规则由本地 `routing.rules` 与订阅 `routing.subscription_rules` 组成，本地规则优先；订阅失败
  保留旧规则，一次在途刷新不得复活已清空或改指的订阅。

### REQ-PROFILE：软路由与硬路由资源档位

- 客户端必须提供启动参数 `--profile auto|soft|hard`（缺省 `auto`），`daemon` 与 `core` 都
  接受；`daemon` 解析 `auto` 一次，并以解析后的 `soft` / `hard` 启动 `core`。OpenWrt 通过
  `/etc/config/xp-client` 的 `option profile 'auto'` 由 procd 传入。
- `auto` 读取 `/proc/meminfo` 的 `MemTotal`：小于 256 MiB 选 `hard`，否则 `soft`；读取失败按
  `hard`。`profile` 是节点本地启动参数，不写入 `config.json`，不进入集群投影或 Raft；切换档位
  需要重启服务，运行中的模式/规则热切换不受影响。
- 档位是配置与内部表的**上限**，不得静默改写配置：启动、控制面 `Prepare`、API 写入与订阅安装
  发现配置超过档位上限时必须拒绝并报告字段、档位与上限。档位上限：

  | 项                          | soft   | hard   |
  | --------------------------- | ------ | ------ |
  | `limits.max_connections`    | 10000  | 256    |
  | `limits.tcp_buffer_kib`     | 1024   | 16     |
  | `dns.cache-max-size`        | 65536  | 512    |
  | 编译规则                    | 4096   | 1024   |
  | Redir-Host Mapping          | 4096   | 1024   |
  | Fake-IP 池（每方向）        | 1000   | 512    |
  | 嗅探失败缓存                | 128    | 128    |
  | 嗅探缓冲（每连接）          | 64 KiB | 16 KiB |
  | DNS 在途请求                | 64     | 16     |
  | 管理 API 并发连接           | 64     | 16     |
  | tokio worker 线程（每进程） | 默认   | 1      |

- 本地规则超过档位上限报错；订阅规则超上限时沿用宽松语义，达到上限后停止编译并进入诊断。
- `/api/status` 必须返回解析后的 `profile`。
- 运营偏好：硬路由保持随包默认值（256 连接 / 8 KiB 缓冲 / 512 DNS 缓存），不调高上限，规则
  保持 ≤1024；软路由可按实际需要提高连接数、缓冲、缓存与规则数（上限见表）。跨设备复制配置前
  确认目标档位上限。
- `dns.rs` 的 `Resolver::with_config` 与 `Sniffer` 设置 Redir-Host Mapping、Fake-IP 池、嗅探失败缓存与
  缓冲容量；`netstack.rs` 的 DNS 并发同样受档位约束。

### REQ-OPENWRT-PACKAGING：OpenWrt 打包

- 包必须提供 `procd` 服务、`uci` 配置与可回滚的启停语义；不向 `/usr` 写运行期文件。
- `uci`（`/etc/config/xp-client`）只承载进程与打包参数（`enabled`、`listen`、转向策略等）；端点与 DNS 解析器的唯一事实来源是 JSON
  配置文档，不引入 `--config-dir` 形式的第二套配置目录。
- 包体积目标以 S0 实测值为基线，超出基线必须重新评估，而不是默认接受。
- `opkg remove` 只删除包清单里的文件，因此包必须自带一个卸载入口，清掉它在安装期与
  运行期创建的持久化面：`firewall` 的 `xp` zone 与两条 forwarding、`/etc/rc.d` 的启用链接、
  `/etc/xp-client` 的配置文档与 admin token、以及中断升级可能留下的 `.new`/`.prev` 候选。
- 卸载只删除能证明自己写过的对象：操作方自建的 `xp` zone 与同名手写 dnsmasq drop-in 必须存活。
- 卸载必须幂等；`--keep-config` 保留凭据以便重装，`--stop-only` 供服务停止复用同一段进程
  清理逻辑，且不得触碰防火墙、启用链接与凭据。

### REQ-STAGING：分阶段验证

- 每个阶段都必须在路由器之外的等价环境完成验证再进入下一阶段；真机验证只确认已验证行为。
- 阶段推进不得以"先合并再验证"的形式绕过门禁。

## 验收标准（Acceptance Criteria）

1. musl 构建产物在 S0 记录中给出体积与 RSS 数字，且可由命令复现。
2. `xp-client` 的出站在主机上对真实 Xray 服务端完成 REALITY、SS2022、Hysteria2 三种连接；设置
   `wan_iface` 时，三者的出站 socket 均通过 `SocketProtector`（`SO_BINDTODEVICE`）绑定至该接口。
3. REALITY 双端互通由仓库内测试覆盖：真实客户端发起的 ClientHello 被本项目监听接受。
4. 主机 TUN 形态下，浏览器流量经客户端出站可用；不可用协议显式报错。
5. 管理面导入一条 URI 后，配置原子落盘，刷新页面后选择保持不变。
6. 订阅按 `subscription.interval_secs` 自动刷新；拉取失败时保留上一份集合、`selected` 与
   `updated_at`，并在页面与 `/api/status` 展示最近一次失败原因。
7. OpenWrt 上安装后服务随开机启动，网页可访问；卸载后持久化文件集合与未安装前的 rootfs
   完全一致，且没有进程、TUN、`ip rule`、`table 100` 路由或 dnsmasq drop-in 残留。
8. 管理面默认只监听回环；页面每 2 秒轮询状态，并明示 v1 只代理 TCP。
9. 三种路由模式在真实 TUN → netstack → 出站路径上可切换：`global` 走选中端点、`direct` 由 core
   直连且不依赖端点、`rule` 首条命中与 `REJECT` 生效；切换不重启 core，已建立连接不被打断。
10. Mihomo profile 的 `rules:` 导入为订阅规则并显示诊断；订阅刷新失败时端点集合与订阅规则都
    保留上一份成功内容。
11. `--profile auto|soft|hard` 在 daemon 与 core 一致生效；`/api/status` 报告解析后的档位；
    超过档位上限的配置在启动与 `Prepare` 被拒绝而不是静默裁剪；hard 档在随包默认配置下可启动。
12. `rule` 模式配置 `nameserver` + `fallback` + `fallback-filter` 后，未列入域名白名单但国内解析为 CN IP 的站点/CDN 在 TUN 下
    命中 `GEOIP,CN,DIRECT`，境外域名采用 fallback 且不采用国内污染答案；短 TTL、应用缓存 IP、共享 CDN IP 与 DoH 场景下白名单域名经
    `fake-ip` 或 `redir-host` + 嗅探仍命中域名规则直连；profile 导入开关开启时导入 `dns`/`sniffer` 并在启用
    `fallback-filter.geoip` 时补充拉取对应国家表，关闭时本地配置与表不变；DNS/嗅探热重载保留映射，流级决策日志可开关并限流，日志路径被外部删除后可重建。

## 风险（Risks）

- **固件体积**：TUN 引擎与用户态网络栈的增量不可预估，需在 S1 结束后重测；S0 的 5.29 MiB 不含 TUN 成本。
- **GPL/许可边界**：复用 Mihomo 订阅与资源语义时只做语义兼容，不引入其代码。
- **凭据暴露面**：订阅凭据是按用户的 `subscription_token`，只读、可轮换，作用域是该用户自己的订阅
  （`admin_auth` 只包住 `/admin`）。它落在设备的 `config.json` 里，所以能读到该文件的本地管理员
  即可取得该用户的订阅；REQ-WEB-ADMIN 的本地认证因此是硬要求。这不构成管理员级暴露，但设备丢失
  时轮换该 token 是唯一正确的处理。
- **OpenWrt 内存**：路由器可用内存远低于服务器，资源监控与日志必须在包内默认收敛。
- **档位误配**：硬路由强行 `--profile soft` 会放开配置上限，可能在 128 MiB 设备上耗尽内存；
  `auto` 依赖 `/proc/meminfo`，容器或虚拟化环境可能报告宿主机内存，需要确定性时必须显式指定档位。
- **路由配置降级**：`schema_version: 1` 的旧 core 会忽略新增 `routing` 字段；在非 `global` 模式
  降级到不识别路由的构建前必须恢复默认配置，否则会静默退回全局代理。
- **DNS 明文直连与配置降级**：ADR 0062 默认将 `nameserver`/`fallback` 上游连接直接发往配置解析器（受 `SocketProtector` 保护，首期仅
  UDP/TCP 明文）；需要更强隐私的部署应经代理上游或等待 DoH/DoT 支持。新配置只写 Mihomo 字段，旧 core 无法读取缺少 `dns.upstream` 的文档，降级前必须恢复
  旧字段。

## 参考资料（References）

- `docs/specs/native-vless-xhttp-proxy/SPEC.md`
- `docs/specs/native-ss2022-proxy/SPEC.md`
- `docs/specs/native-hysteria2-proxy/SPEC.md`
- `docs/ops/README.md`
