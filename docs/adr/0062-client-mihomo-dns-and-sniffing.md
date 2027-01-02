# ADR 0062：客户端 rule 模式 DNS、域名还原与嗅探对齐 Mihomo

## 状态

Accepted（2027-01-01）。取代 [ADR 0049](0049-client-udp-and-dns-policy.md) 第 3、4 条、第 6 条中的引导解析路径与第 7 条，
[ADR 0054](0054-client-routing-modes.md) 第 6 条与第 2 条中的 `Reject` 时序约束，以及
[ADR 0051](0051-client-config-and-control-protocol.md) 中 DNS 配置字段、校验与 `dns` 变更需要重启的条款；
约束 `xp-client` 的 DNS 上游拨号、增强模式、
嗅探、解析器角色与流级诊断。ADR 0049 第 1、2、5 条与第 6 条的 WAN 绑定继续有效。

## 背景

`xp-client` 在 `rule` 模式下把全部常规 DNS 查询经代理隧道发往海外上游（默认 `1.1.1.1:53`），且 `DomainAssociation` 严格按上游短 TTL 过
期、没有协议嗅探兜底。现代国内站点与云厂商 CDN 的 GeoDNS 在海外解析时返回非 CN 地址，导致 `GEOIP,CN,DIRECT` 对未列入域名白名单的国内流量失效；短 TTL、共享
CDN IP 覆盖、应用缓存与 DoH 又会让白名单域名丢失 `IP → 域名` 关联并落入 `MATCH`。同时客户端没有流级命中规则与出口诊断，日志文件被外部删除后也不会重建路径。

Mihomo（`MetaCubeX/mihomo` 的 `Meta` 分支：`config/config.go`、`dns/resolver.go`、`dns/middleware.go`、
`dns/enhancer.go`、`component/fakeip/pool.go`、`tunnel/tunnel.go`、`tunnel/dns_dialer.go`、
`component/sniffer/*` 与官方 wiki）的实际行为是：上游 DNS 默认直连；主 `nameserver` 与 `fallback` 默认并发查询并由
`fallback-filter`（`geoip`/`ipcidr`/`domain`）选择结果，`nameserver-policy` 优先且绕过 fallback；`redir-host` 映射是
LRU 且不按 TTL 过期；`fake-ip` 池按域名分配唯一地址且无 TTL；嗅探发生在 `preHandleMetadata` 之后、规则匹配之前。本 ADR 采用这些语义作为客户端契约。

## 决定

1. **DNS 上游默认直连与分流解析**：
   - `dns` 块采用 Mihomo 字段名与语义：`enhanced-mode`、`nameserver`、`fallback`、`fallback-filter`、
     `fallback-lazy-query`、`nameserver-policy`、`default-nameserver`、`proxy-server-nameserver`、
     `proxy-server-nameserver-policy`、`direct-nameserver`、`direct-nameserver-follow-policy`、
     `respect-rules`、`fake-ip-range`、`fake-ip-ttl`、`fake-ip-filter`、`fake-ip-filter-mode`、
     `fake-ip-disable-mapping`、`cache-max-size`；旧 `dns.upstream`、`dns.bootstrap_upstream`、
     `dns.cache_entries` 仅作为加载时迁移输入，其中 `bootstrap_upstream` 同时映射到 `nameserver`、
     `proxy-server-nameserver` 与 `direct-nameserver`，`upstream` 迁移为 `fallback`（无 bootstrap 时默认
     `nameserver` 为 `223.5.5.5:53`）；终端与 OpenWrt 默认配置显式使用 `nameserver: 223.5.5.5:53` 与
     `fallback: 1.1.1.1:53`，库默认 `nameserver` 同为 `223.5.5.5:53`、`fallback` 为空。
   - `nameserver`/`fallback`/`nameserver-policy` 的上游连接默认直连，不经过规则或代理；套接字必须受
     `SocketProtector` 保护，TUN 模式下未完成保护即 fail-closed。`respect-rules: true` 仅让上述列表中未带显式
     fragment 的条目按规则选择出口；`#RULES` 与 `#<proxy|group>`/`#DIRECT` fragment 显式指定出口。任一
     `nameserver`/`fallback`/`nameserver-policy` 条目可经代理/组或 `#RULES` 分流时（包括 `respect-rules: true` 或
     显式代理 fragment），`proxy-server-nameserver` 必须非空，否则校验失败。bootstrap 解析器字段
     （`default-nameserver`、`proxy-server-nameserver`、`proxy-server-nameserver-policy`、
     `direct-nameserver`）
     不应用 `respect-rules`，且必须为直连条目：拒绝 `#RULES` 与 `#<proxy|group>`，允许无 fragment 或 `#DIRECT`；
     `default-nameserver` 只接受纯 IP（无 fragment）。`proxy-server-nameserver-policy` 非空时要求
     `proxy-server-nameserver` 非空，否则校验失败。代理出口仅支持 TCP，因此经代理/组或 `#RULES` 命中代理的 DNS
     上游强制使用 DNS-over-TCP，`udp://#<proxy>` 在校验期拒绝。
   - 首期上游协议只支持 UDP 与 TCP（裸 `ip:port` 默认 UDP，`tcp://` 显式 TCP；直连 UDP 在 TC 或超时后回落 TCP，
     这是产品增强，Mihomo 仅在 TC 时重试）；DoH/DoT/DoQ、`system`/`dhcp`、`prefer-h3` 与 ECS 不在本次范围。
     服务器主机名由 `default-nameserver` 的纯 IP 列表解析；`#RULES` 评估使用已解析服务器地址且带递归保护，不触发
     GEOIP 懒解析递归。
   - `nameserver-policy` 命中优先并绕过 fallback；`fallback-filter.domain` 命中只查 fallback；否则主 `nameserver` 与
     `fallback` 并发（`fallback-lazy-query: true` 时先主后 fallback）。主结果全部为未污染 IP（启用的 `geoip` 过滤器
     接受该地址——属于 `geoip-code` 或属于其豁免地址——且启用的 `ipcidr` 过滤器不匹配）时采用主结果；任一启用的
     过滤器拒绝该地址（`geoip` 判定为非 `geoip-code` 且非豁免地址，或 `ipcidr` 匹配）时采用 fallback 结果。
     `geoip` 过滤器将私网、回环、链路本地、未指定与组播地址视为未污染，`ipcidr` 不做该豁免。同列表多服务器并发查询、
     首个成功答案胜出；非 A/AAAA/CNAME 查询只走 `nameserver-policy` 或主 `nameserver`。应答缓存遵循产品规范：
     TTL 0 不进入缓存，命中只公布实际剩余 TTL 并夹在 1..3600，过期记录不续长；不采用 Mihomo 的
     stale-while-revalidate 与 5 秒 `SERVFAIL` 缓存。
   - `fallback-filter.geoip: true` 要求 `routing.geoip` 含对应 `geoip-code`（默认 `cn`）表；本地配置缺表且未配置
     `fallback` 时校验失败，配置了 `fallback` 时缺表将未豁免公网答案视为未分类并只采用 `fallback`，同时记录限流告警；
     Mihomo profile 导入/刷新时仅在 `subscription.import_profile_network: true` 开启后，按 profile 规则/子规则/
     rule-provider 中的 GEOIP 条目或 `fallback-filter.geoip` 补充拉取对应国家表，手动本地规则须先提供该表后才启用 CN 分流。
     上游失败返回 `SERVFAIL`。
   - 解析器角色拆分为 `DefaultResolver`（`nameserver`+`fallback`+`nameserver-policy`，用于规则 GEOIP 懒解析、fake-ip 真
     实解析与未配置 direct 解析器时的 DIRECT 拨号）、`DirectHostResolver`（`direct-nameserver` 优先，否则
     `DefaultResolver`，`direct-nameserver-follow-policy` 决定是否复用 `nameserver-policy`，用于 DIRECT 出站拨号与
     DIRECT 健康探测）、`ProxyServerHostResolver`（`proxy-server-nameserver-policy` 按与 `nameserver-policy`
     相同的 domain pattern 匹配代理端点域名并优先于 `proxy-server-nameserver`，未命中回退
     `proxy-server-nameserver`，再回退 `DefaultResolver`，用于代理端点域名引导、控制面拉取与 VLAN 引导）。
2. **增强模式与域名还原**：
   - `enhanced-mode` 支持 `fake-ip`、`redir-host`、`normal`；库默认 `redir-host`，终端产品默认配置使用 `fake-ip`。
     `normal` 只保留解析器与应答缓存，不记录 `IP → 域名` 映射、不分配 fake-ip，也不做 `preHandle` 恢复。
   - `redir-host` 使用 `IP → 域名` 映射 LRU（soft 4096 / hard 1024），不按 DNS TTL 过期，
     使用固定 10 分钟宽限窗口，只记录全局单播 A/AAAA 应答；
     `fake-ip` 模式同样记录映射，除非 `fake-ip-disable-mapping: true`。映射与 fake-ip 池跨 DNS 配置重载保留，
     但离开 `fake-ip` 模式会清空 fake-ip 池与映射，切换到 `normal` 或 `fake-ip-range` 变化会清空映射，
     `fake-ip-range` 变化会重建 fake-ip 池；
     DNS 配置变化时清空应答缓存，
     代理端点切换清空缓存与映射。
   - `fake-ip` 池默认 `198.18.0.1/16`（gateway `.1`、first `.4`、last `.255.255`），按域名顺序分配、回绕并在冲突时
     先删旧映射；`fake-ip-range` 必须为 IPv4 CIDR（最多 `/30`）且不与未指定、回环、链路本地、RFC 1918、CGNAT、
     组播及保留网段重叠；`host→ip` LRU 与由淘汰同步清理的 `ip→host` 索引（soft 1000 / hard 512），
     无 TTL，持久化存储不在本次范围。客户端应答 TTL 取 `fake-ip-ttl`
     （默认 1，最小 1）；`fake-ip-filter` 支持 `blacklist`（默认）、`whitelist` 与 `rule` 三种模式，条目支持 domain
     pattern；`rule-set:` 与 `geosite:` 不支持，校验期拒绝；无 IPv6 range 时 AAAA 返回空，SVCB/HTTPS 在 fake-ip 下返回空
     `NOERROR`，在 `redir-host`/`normal` 下按非 IP 查询转发主 `nameserver`。
   - TUN 与 `local_proxy` 的 IP 目标在 `enhanced-mode` 为 `fake-ip`/`redir-host` 时先执行 `preHandle`
     （`local_proxy` 域名目标已携带 `Host`，不查映射）：fake-ip 命中清空目的 IP 并记录域名（标记 `DNSFakeIP`），
     redir-host 映射命中保留目的 IP（标记 `DNSMapping`）；目的 IP 落在 `fake-ip-range` 内但 fake 映射缺失时返回明确
     错误（TCP 启用嗅探时可先尝试嗅探恢复，UDP 直接丢弃）；范围外真实 IP 目标保留目的 IP 继续处理（启用嗅探时按序
     嗅探）。
3. **嗅探前移与规则匹配语义**：
   - 处理顺序为 `preHandle` → 嗅探 → `resolveMetadata`/GEOIP → 规则匹配 → 拨号。嗅探仅处理 TCP，支持 TLS ClientHello SNI、
     HTTP/1 `Host`/absolute-URI 与 HTTP/2 `:authority`（HPACK）；不实现 QUIC 嗅探与 UDP 中继。
   - `sniffer` 字段与默认值对齐 Mihomo：库 `SnifferConfig::default()` 的 `enable` 默认 false，但 `ClientConfig`
     缺少 `sniffer` 字段时默认启用（兼容已有 rule/TUN 配置），终端产品默认配置也显式启用；`override-destination` 默认
     true、`force-dns-mapping` 默认 true、`parse-pure-ip` 默认 true、`sniff.TLS` 默认端口 443、`sniff.HTTP` 默认端口
     80、协议级 `override-destination`、`skip-domain`、`force-domain`、`skip-src-address`、
     `skip-dst-address`。
     `shouldOverride` 按 Mihomo 判定：`skip-src-address`/`skip-dst-address` 命中为 false；`Host` 为空且
     `parse-pure-ip` 为 true 时仍遵循全局/协议级 `override-destination`；`DNSMapping` 且 `force-dns-mapping`
     为 true；`force-domain` 命中 Host；否则 false。
     `skip-domain` 在嗅探成功后拒绝替换（已读取首字节）。嗅探失败缓存为 LRU 128、年龄 600 秒，同目的超过 5 次失败
     后跳过（`force-domain` 除外）。
   - 嗅探成功记录 `sniff_host`；`override-destination` 为 true（全局或协议级）时令 `Host = sniff_host` 并清空目的 IP，
     否则保留原 `Host`/目的 IP，仅域规则通过 `RuleHost = sniff_host.or(host)` 使用嗅探结果。嗅探实际执行时（未开启、
     命中 `skip-src-address`/`skip-dst-address`、嗅探失败缓存跳过或协议/端口不适用时不预读），`Reject` 规则可能先读取
     嗅探所需首字节（包括随后被 `skip-domain` 拒绝替换的情况）；其余情况保持读取首包前关闭。
   - 域规则使用 `RuleHost`；GEOIP/IP 规则仅当目的 IP 为空时使用 `Host` 经 `DefaultResolver` 懒解析一次并写回目的 IP，`no-resolve`
     跳过解析；`host` 为空的纯 IP 嗅探（`override-destination: false`）保留目的 IP 供 GEOIP 匹配。`local_proxy` 的域名目标与 IP
     目标、TUN 连接共用同一 `FlowContext` 语义；IP 目标在启用嗅探时按相同顺序读取并保留前缀字节后转发。
     `local_proxy` 读取嗅探前缀前必须先返回协议成功应答，随后拒绝或拨号失败只能关闭连接。
4. **配置、导入与热重载**：
   - 配置继续使用 `schema_version: 1` 并增量添加字段；新文档只写 Mihomo 字段，旧字段仅迁移读取。旧版二进制无法读取缺少
     `upstream` 的新文档，降级前必须恢复 `dns.upstream` 与 `dns.cache_entries` 等旧字段（在主题 `HISTORY.md` 与
     `IMPLEMENTATION.md` 记录）；旧 core 忽略新增字段，无需删除 `sniffer`/`diagnostics.flow_decisions`/
     `subscription.import_profile_network`。
   - Mihomo profile 的 `dns:` 与 `sniffer:` 段仅在配置开关 `subscription.import_profile_network: true` 时导入；导入
     保持宽松语义，不支持字段进入诊断而不使订阅失败；开关关闭时本地配置始终权威。仅在开关开启且 profile 含 GEOIP
     规则/子规则/rule-provider，或启用 `fallback-filter.geoip` 时，才在导入/刷新阶段补充拉取对应国家表。
   - DNS 与嗅探配置随 `Prepare` / `Activate` 热切换：候选 DNS 计划与路由快照同代校验并原子激活；DNS 配置变化清空应答缓存，映射与 fake-ip 池按第 2
     条保留（`normal`、离开 `fake-ip` 与 `fake-ip-range` 变化例外）；端点切换清空缓存与映射；
     `restart_required` 不再因 `dns`/`sniffer` 变化要求重启。
5. **可观测性与日志**：
   - 新增可开关的 `diagnostics.flow_decisions`（默认 false）；开启时按流记录入站、源、目的、`Host`、嗅探来源与结果、解析目的 IP、命中规则（来源/行号/
     原文）、目标与策略组链路以及 DIRECT/GEOIP 使用的解析器角色，并以令牌桶限流与抑制计数避免日志轮转抖动。不实现 Mihomo `/connections` 管理 API。
   - `client_log` 在写入与轮转前检查日志路径与已打开文件的一致性；文件或父目录被外部删除/替换时重建父目录（0700）并以追加方式重新打开（0600），轮转失败不得继续写入已
     unlink 的文件句柄。

## 备选方案

- **保留隧道内 DNS，只在隧道内做国内外双上游**：上游仍从海外出口查询 GeoDNS，`GEOIP,CN` 继续失真；且与 Mihomo 默认直连上游的语义不符，不采纳。
- **仅给 `DomainAssociation` 增加数分钟宽限期**：不能解决共享 CDN IP 覆盖、DoH 绕过与 `GEOIP,CN` 击穿；Mihomo 的做法是映射与 TTL 解耦并使
  用 fake-ip/嗅探，不采纳。
- **保持决策前嗅探，只在 `domain == None` 时补读首包**：与 Mihomo 顺序相反，无法覆盖 redir-host 映射连接与纯 IP 连接，也不符合
  `override-destination`/`force-dns-mapping` 语义，不采纳。
- **内嵌 Mihomo 内核**：引入 GPL 传染风险并重复既有协议实现（ADR 0056），不采纳。
- **本次一并实现 UDP 中继与 QUIC 嗅探**：属于 ADR 0049 的独立边界扩展，不在本次范围。

## 后果

- 默认明文直连上游取代 ADR 0049 的隧道内 DNS 与 fail-closed 解析语义；`SocketProtector` 的 fail-closed 保护继续覆盖全部上游套接字，需要更强
  隐私的部署后续可选 DoH/DoT 或经代理上游。
- `fake-ip` 与嗅探组合解决短 TTL、共享 CDN IP、应用缓存与 DoH 场景；`redir-host` 仍为单 IP 单域名映射，由 `force-dns-mapping` 嗅探缓解
  共享 IP 覆盖。
- 规则 GEOIP 懒解析与 DIRECT 拨号使用不同解析器角色，需同步调整 `local_proxy`、`health`、`fetch`、VLAN 与快照构建调用点。
- fake-ip 恢复后目的 IP 清空，IP 类规则不再匹配 fake 地址，GEOIP 经 `DefaultResolver` 解析 Host；资源档位继续约束缓存、映射、fake 池、DNS
  在途与嗅探缓冲。
- 首期仍仅代理 TCP、不支持非 DNS UDP 中继与 QUIC 嗅探；`geosite:`、DoH/DoT/DoQ、`fake-ip-range6` 与持久化 fake-ip 不在本次范围。
