# ADR 0048：用户态 TCP/IP 栈选用 smoltcp，自建 tokio 桥接

## 状态

Accepted（2026-12-13）。取代 `docs/specs/openwrt-client/` 中「栈选型未定」的占位结论。

## 背景

ADR 0046 已把取包接口定为 `PacketIo`（`/dev/net/tun` + `AsyncFd`），但没有决定谁在进程内
终止 TCP。这个选择决定客户端的内存模型、吞吐上限与集成成本，必须在写 flow 派发之前定下来。

约束：musl 静态链接、目标设备 64–256 MiB 内存、单进程持有全部会话、需要同时处理 TCP
（HTTP/TLS）与 UDP（DNS/QUIC）。

## 决定

使用 **`smoltcp` 0.13.1**，关闭默认特性，只开 `std`、`alloc`、`medium-ip`、`proto-ipv4`、
`proto-ipv6`、`socket-tcp`、`socket-tcp-cubic`、`socket-udp`、`socket-icmp`、`async`；由
`xp-client` 自己实现 `Device`（约 100 行）并桥接到 tokio。拥塞控制显式选 CUBIC：默认实现
不随特性一起进来，而路由器侧的长肥链路需要它。

不引入第三方 netstack wrapper，不使用内核 TPROXY，不自写 TCP。

## 证据

以下均为本机或 agent VM 上的实测，不是估算。

- **MSRV 兼容**：smoltcp 0.13.1 要求 1.91，仓库固定 1.96（读 crate 元数据）。
- **双栈握手**：两个 smoltcp 实例经内存队列互通，TCP 握手成功、双向载荷正确（自写 spike）。
- **目标平台运行**：同一 spike 在 `x86_64-unknown-linux-musl` 下构建并运行通过（agent VM）。
- **代码体积**：musl 基线 554,960 B，含 smoltcp 626,360 B，增量 71,400 B ≈ 70 KiB。
- **内存**：栈本身 RSS ≈ 196–236 KiB；8 KiB + 8 KiB 缓冲每连接实测 ≈ 11 KiB RSS。
- **512 连接**：RSS 5.5 MiB（缓冲分配 8 MiB，零页未全部驻留）。
- **客户端复核（2026-12-14，OpenWrt 真机）**：256 条空闲连接、8 KiB 双向缓冲实测 RSS
  增量约 6.0 MiB（≈23 KiB/连接，含两个 smoltcp 缓冲与 1 KiB 中继环）；64 KiB 双向缓冲
  增量约 10.6 MiB。空载基线随运行时线程数变化（该机 3.5 MiB，VM 1.3 MiB），
  绝对总量不能跨机器比较。
- **异步桥接**：TCP 套接字提供 `register_recv_waker` / `register_send_waker`，无需忙轮询。
- **TUN 常量**：smoltcp 自带 phy 使用 `IFF_TUN | IFF_NO_PI`、`TUNSETIFF`、`SIOCGIFMTU`。

最后一条同时是对 ADR 0046 的旁证：我们手写的 ioctl 序列与成熟实现一致。

## 否决的备选

- **`netstack-smoltcp` 等第三方 wrapper**：本地 registry 无该 crate，属新增依赖；它锁定
  smoltcp 版本，而我们的桥接只需约 100 行（spike 已证）。收益不足以承担维护风险。
- **内核 TPROXY（不做用户态栈）**：ADR 0046 已把 nftables / `ip rule` / `SO_MARK` 排除在
  客户端进程外；那套权限模型与 OpenWrt 的 firewall4 冲突面更大。保留为吞吐门禁失败时的逃生口。
- **gVisor / lwIP**：前者是 Go 运行时，后者要 C 交叉工具链；体积与 musl 链接成本都高于
  smoltcp。
- **自写 TCP 栈**：拥塞控制、重传、窗口管理的工作量与正确性风险不成比例。
- **直接复用 smoltcp 自带 `TunTapInterface`**：它是阻塞 I/O，与 ADR 0046 的 `AsyncFd`
  数据面冲突；只作为 ioctl 与 `Device` 形状的参考。

## 后果

- **缓冲是主要内存成本**，不是栈。连接数必须显式封顶，缓冲大小必须可配置；默认 256 连接、
  8 KiB 双向缓冲（每连接约 23 KiB 增量）；64 KiB 双向缓冲是低 RTT 大窗口与高 RTT 链路的
  调优档，实测 256 条空闲连接增量约 10.6 MiB。
- `SocketSet` 预分配容量，避免运行时扩容抖动。
- 需要一个 poll 任务持有 `Interface` + `Device`，套接字通过 waker 唤醒上层任务；不能每包一次
  `poll`。
- **已知能力缺口**（smoltcp 文档明列）：无 SACK、无时间戳、无 PLPMTUD、无 silly-window 规避。
  影响落在 LAN 侧 TCP；隧道侧走 REALITY/SS2022/Hysteria2，不经过这个栈。Wi-Fi 丢包场景的
  恢复效率会低于内核栈，需在 S1 用丢包注入量化。
- 拥塞控制可用 CUBIC/Reno，需显式启用。
- 代码体积增量 70 KiB 对 8 MiB 预算可接受；真正的大头仍是 h3/quinn 与 rustls。

## 实施修正（S1 落地）

- **缓冲分两层**：smoltcp 套接字缓冲承载窗口（默认 8 KiB/方向），进程内中继环只做交接，
  取缓冲的 1/8（下限 1 KiB）。早期把两层都设为 8 KiB，256 条连接实测 10.5 MiB，超过门禁。
- **空闲连接不拨号**：`pump_flow` 先等 LAN 侧首个字节，再向传输池拨号。预连接但无数据的
  套接字只占缓冲，不占隧道流；这也是 256 连接 RSS 达标的关键。
- **拥塞控制显式启用 CUBIC**：Reno 在 1% 随机丢包下吞吐降至 5 Mbps（RTO 主导）；
  CUBIC 下 1% 丢包保持 0.71×，满足“无数量级下降”。
- **收尾顺序**：`close()` 必须等中继环排空后再调用；`FinWait1` 的 `may_send()` 为假，
  先 close 会丢掉环内最后几 KiB（实测每次 2–5 KiB）。
- **等待队列时序**：`AsyncFd` 必须在 `TUNSETIFF` 之后创建，否则 epoll 挂在未 attach 的设备上，
  读事件永不触发。该约束写在 `packet_io/linux.rs`。

## 验证

S1 必须以实测闭环，未达标则回到本 ADR：

- 参考硬件上单流吞吐 ≥ 100 Mbps（MTU 1420，1400 B MSS）。
- 256 并发连接下常驻 RSS ≤ 12 MiB（与 S1 bench/IMPLEMENTATION 的 12,288 KiB 门禁一致）。
- 1% 丢包注入下握手成功率与单流吞吐不出现数量级下降。
- 与 `xp-proxy` 监听完成一次真实出站（REALITY），证明栈与传输层拼装正确。
