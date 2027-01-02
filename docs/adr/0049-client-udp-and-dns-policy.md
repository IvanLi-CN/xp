# ADR 0049：客户端 UDP 与 DNS 策略（v1 仅 TCP 出口）

## 状态

Accepted（2026-12-13）。约束 S1 的 flow 派发与 DNS 子系统。第 3、4 条、第 6 条中的引导解析路径与第 7 条由
[ADR 0062](0062-client-mihomo-dns-and-sniffing.md) 取代；第 1、2、5 条与第 6 条的 WAN 绑定继续有效。

## 背景

`xp-proxy` 的出站中继只接受 `TcpStream`（`crates/xp-proxy/src/outbound.rs:319`），VLESS/REALITY
完全没有 UDP 实现，SS2022 与 Hysteria2 只有编解码或客户端 API、没有中继路径。而路由器客户端
必须先解决 DNS：LAN 侧设备与路由器自身的解析器都会把 UDP 53 发往上游，这条流量会进入 TUN。

同时存在一个必须先破的循环：客户端要连代理服务器，就得解析服务器域名；如果这个解析也走隧道，
而隧道尚未建立，启动就会死锁。

## 决定

1. **v1 出口只有 TCP**。netstack 终止 TCP，交给 flow 派发与出站池；不实现 UDP 中继。
2. **DNS 由 core 本地应答**。netstack 在 UDP 53 与 TCP 53 上各绑一个套接字，解析器在 core 内，
   不把查询透传给上游。
3. **上游解析走隧道内的 DNS-over-TCP**。对配置的解析器地址（默认 `1.1.1.1:53`）建 TCP 连接，
   经 flow 派发进入隧道；报文用 RFC 1035 的两字节长度前缀。隧道已加密，因此不额外套 TLS。
4. **不做明文回退**。隧道不可用时返回 `SERVFAIL`，绝不把查询发到隧道外。
5. **其余 UDP 一律回 ICMP port unreachable**，由 smoltcp 在无监听端口时自动生成；不静默丢包。
6. **客户端自身的出站绑定 WAN 接口**（`SO_BINDTODEVICE`），因此永不回流进 TUN。服务器域名的
   引导解析也走这条绑定路径，用同一个 DNS 客户端、明文、只针对服务器主机名；它发生在每一次
   准备快照时——进程启动、订阅刷新、管理员切换端点——而不是只在启动与刷新时。
   绑定需要 `CAP_NET_RAW`，core 在降权后只保留这一个 capability（ADR 0052），并且只在
   `wan_iface` 非空时保留。Hysteria2 的 QUIC UDP socket 也由 `SocketProtector` / WAN 接口绑定保护，
   可与 `wan_iface` 共存，不再要求清空绑定。
7. **v1 不做 fake-ip**。解析结果直接返回真实地址，缓存按 TTL 生效。

> 部分取代：[ADR 0062](0062-client-mihomo-dns-and-sniffing.md) 将 DNS 上游改为默认直连并支持经代理时的 DNS-over-TCP，引入
> `enhanced-mode`（`fake-ip` / `redir-host` / `normal`）、映射与 fake-ip 池不随 TTL 过期、规则匹配前嗅探，以及
> `ProxyServerHostResolver`（引导解析）与 `DirectHostResolver`（DIRECT 拨号与健康探测）解析器角色；本 ADR 其余决定继续有效。`否决的备选`
> 中对 DoH/DoT 与明文 DNS 的拒绝理由、`后果` 中「隧道断则解析失败 / 隧道断开时清空缓存 / 引导解析是唯一明文 DNS」以及 `验证` 中「WAN 抓包无 53 端口明文流量 /
> 断开隧道后仍无明文 53」均随第 3、4、6、7 条一并由 ADR 0062 取代；需要更强隐私的部署可按 ADR 0062 后续引入 DoH/DoT 或经代理上游。

## 否决的备选

- **B 方案：按端点能力分级接 UDP relay**（SS2022/HY2 走 UDP，REALITY 走 DNS 特例）。行为随端点
  类型变化，测试矩阵翻倍；且托管默认端点正是 REALITY，主路径仍要写 DNS 子系统，省不下工作。
- **C 方案：给 VLESS 补 UDP**。要同时改服务端数据面与客户端，是独立主题，不该塞进 S1。
- **DoH**。仓库有 `rustls` 与 `trust-dns-resolver`，但后者在 `xp` 二进制里、不在共享库；给客户端
  引入 HTTP 客户端与根证书会明显增加体积，而隧道本身已加密，收益只是“多一层端到端 TLS”。
- **DoT**。同样是额外 TLS 握手与证书校验，换来的机密性在隧道内是重复的。
- **明文 DNS 透传**。等于把查询暴露给节点出口网络，且无法保证与隧道同生命周期。
- **静默丢弃非 DNS UDP**。应用要等超时才回落 TCP，体验明显差于立即收到 ICMP。

## 后果

- QUIC（UDP 443）在 v1 不可用，浏览器与主流应用会回落 TCP；这是可接受的降级。
- 依赖 UDP 的应用（WireGuard、部分游戏、mDNS 跨网段）不可用，需在文档与网页上明示。
- DNS 成为单点：隧道断则全网解析失败。这是有意的 fail-closed，不是缺陷。
- 解析器需要：TTL 缓存（有界容量）、同查询合并、A/AAAA 并发、EDNS0 缓冲 1232、`SERVFAIL`
  语义、以及“隧道断开时清空缓存”的策略。
- 客户端自身出站依赖 `SO_BINDTODEVICE`，要求 `CAP_NET_RAW`（core 只保留这一个 capability，
  ADR 0052）；WAN 接口名必须可配，且变更后需要重建出站池。
- S4 打包不再需要为服务器 IP 安装绕过路由，因为绑定接口已经绕开 TUN；但 TUN 的默认路由仍由
  打包侧负责（ADR 0046）。Hysteria2 的 QUIC UDP socket 同样经 `SocketProtector` / WAN 接口绑定，
  无需为其服务器地址保留一条不经 `xp0` 的路径。
- 服务器地址为域名时，引导解析是唯一一处明文 DNS，必须限制为单个主机名、每次准备快照最多一次，
  并计入日志。

## 验证

- 隧道正常时，LAN 侧与路由器自身的域名解析成功，且 WAN 抓包无 53 端口明文流量。
- 断开隧道后，解析返回 `SERVFAIL`，WAN 抓包仍无明文 53。
- 访问 UDP 443 的应用在收到 ICMP 后于可接受时间内回落 TCP。
- 服务器地址为域名时，冷启动可完成引导解析并建立隧道，不出现死锁。
- 缓存命中不改变 TTL 语义；并发同名查询只产生一次上游请求。
