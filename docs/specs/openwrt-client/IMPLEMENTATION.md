# OpenWrt 客户端与网页管理面实施

## 当前状态

S0 可行性已完成并有运行证据。S1 进行中：共享出站 crate、按流目标 API 与 TUN 取包层已落地；
netstack 桥接、DNS 子系统、控制端点与 `--role core` 主循环尚未开始。

## 代码落点

- 复用面：`crates/xp-proxy-core` 的 `reality.rs`、`vless.rs`、`ss2022/tcp.rs`、
  `hysteria2/client.rs`。
- 待新增：`crates/xp-transport`（lib，从 `xp-proxy` 的 bin 模块提取的客户端承载：
  `reality_tls`、`reality_stream`、`hysteria2_h3`、`outbound`；`dial`、`xhttp_h2` 属于服务端
  中继路径，留在 `xp-proxy`）、
  `crates/xp-client`（lib + bin：lib 放 `PacketIo`、netstack 桥接、flow 派发与控制协议类型，
  bin 用 `--role core|daemon` 选角色）、`packaging/openwrt/`。
- `xp-transport` 独立成 crate 的依据是消费者数量：`xp-proxy` 的 `--outbound-config` 自检、
  `xp` 的端点探测、以及新客户端都要拨号。客户端数据面只有一个消费者，因此不另立 `-core`
  crate，用同一 crate 的 lib target 换取可测试性即可。
- 客户端不直接依赖 `xp-proxy-core`；承载库会间接依赖它，因此“客户端二进制是否会带入入站
  监听代码”需在 S1 用符号/体积实测确认，不预先假设链接器会完全剔除。
- 已知缺口：仓库内没有 TUN 或透明拦截代码，需要从零实现；`Pool` 目前只做固定目标 TCP 中继。

## S0 结果（2026-12-12）

| 项目                | 结果                                                          |
| ------------------- | ------------------------------------------------------------- |
| musl release 体积   | 5,547,984 B（5.29 MiB），SHA256 `9875912a…`                   |
| 空闲 RSS            | 1.3 MiB（`/proc/<pid>/status` 的 `VmHWM`）                    |
| aarch64 musl        | 裸 `cargo` 缺 `aarch64-linux-musl-gcc`，走 release 的 `cross` |
| SS2022 客户端       | musl 二进制下 13/13 通过                                      |
| Hysteria2 客户端    | musl 二进制下 4/4 通过，含对官方服务端互通                    |
| REALITY 双端互通    | 进程内 `ipv6_tests` 全覆盖用例通过                            |
| REALITY → 真实 Xray | 26.3.27 上完成握手并进入 VLESS 阶段                           |

复现命令统一带 `--release --target x86_64-unknown-linux-musl`：构建为
`cargo build --locked -p xp-proxy`，协议用例为 `cargo test` 加模块名
（`ss2022_tests`、`hysteria2_tests`、`ipv6_tests`），出站链路由
`xp-proxy --outbound-config` 指向本地 Xray。

S0 出口门禁全部满足，没有保持打开的阻断项。

一次调查中的中间结论需要记录：曾把 `parse_client_hello` 的 `session_id_offset` 误读为
wire 绝对偏移，据此判定了"客户端与服务端 REALITY 不兼容"。该判断错误。
`session_id_offset` 是 `ClientHelloInfo::handshake` 缓冲内的偏移，wire 上的绝对位置是
44（record 头 5 + 握手头 4）。服务端读取与校验在同一布局下自洽，测试装置误用不构成产品缺陷。

## 阶段计划

| 阶段 | 交付                                | 出口门禁                       |
| ---- | ----------------------------------- | ------------------------------ |
| S0   | 可行性度量与双端互通验证            | 已完成                         |
| S1   | core 角色：TUN、DNS、出站、控制端点 | 真实 Xray 可用；三种出站均验证 |
| S2   | 订阅、URI 导入、原子落盘            | 失败保留旧集合；重启后选择不变 |
| S3   | daemon 角色：回环 API、SSE、前端    | 认证生效；升级失败可回滚       |
| S4   | OpenWrt 打包与真机验证              | 自启、网页可用、卸载无残留     |
| S5   | 节点精益模式（后续主题）            | 不在本主题内                   |

## 未决项

- daemon 降权方案（非特权进程 + 窄 root helper）未定；v1 两个角色都以 root 运行，
  见 [ADR 0047](../../adr/0047-client-core-plane-split.md) 的后果段。
- 按用户约束的只读订阅包接口属于后续主题，本主题内依赖本地认证。

## S1 已收敛决定

- 取包入口：`PacketIo` 接口 + Linux `/dev/net/tun`（`IFF_TUN | IFF_NO_PI`），不用 TUN crate，
  不实现 macOS `utun`；依据见 [ADR 0046](../../adr/0046-tun-entry-as-packet-seam.md)。
- 设备配置边界：core 角色管创建、MTU、`IFF_UP`、可选地址；路由与防火墙归 S4 打包侧。
- 控制面与数据面按 [ADR 0047](../../adr/0047-client-core-plane-split.md) 拆分：单一二进制双角色，
  控制 socket 只承载期望状态与状态回报，数据包不跨 socket。
- 按流目标 API：`Pool::connect(&Target) -> Flow`，`relay` 退化为封装；`DialOptions.bind_iface`
  供客户端绑定 WAN 接口。见 [ADR 0050](../../adr/0050-xp-transport-per-flow-target.md)。
- 配置与控制协议：`/etc/xp-client/config.json`（`schema_version`、原子写、`0600`）与
  `/run/xp-client/core.sock`（u32 长度 + JSON，`Prepare`/`Activate`/`Drain`/`Stop`/`Rollback`/
  `Status`）。见 [ADR 0051](../../adr/0051-client-config-and-control-protocol.md)。
- 控制协议类型照抄 `crates/xp-proxy-core/src/control.rs` 的形状
  （`protocol_version` + `request_id` + `generation` + `operation`），但不复用其
  `ProxySnapshot` 语义。
- UDP 与 DNS：v1 只做 TCP 出口；DNS 在 core 本地应答，上游走隧道内 DNS-over-TCP；客户端自身
  出站绑定 WAN 接口绕开 TUN。见 [ADR 0049](../../adr/0049-client-udp-and-dns-policy.md)。
- 用户态栈：`smoltcp` 0.13.1（`std`、`medium-ip`、IPv4/IPv6、TCP/UDP/ICMP、`async`），
  自实现 `Device` 与 waker 桥接，不引第三方 wrapper；实测与理由见
  [ADR 0048](../../adr/0048-netstack-smoltcp.md)。缓冲按连接预分配，连接数显式封顶。
- `libc` 0.2.186 在 Linux 不导出 `ifreq`，需自建 `#[repr(C)]` 布局并做尺寸断言。

## S1 开工前置

1. 新建 `crates/xp-transport`：把 `outbound`、`reality_tls`、`reality_stream`、`hysteria2_h3`
   从 bin-only 的 `xp-proxy` 移出，`xp-proxy` 改为依赖它；`dial`、`xhttp_h2`、
   `hysteria2_target` 是服务端中继路径，留在 `xp-proxy`（ADR 0050 决定 1）。
   抽取前后跑通 `outbound_tests`、`ipv6_tests`、`ss2022_tests`、`hysteria2_tests`。
2. 按 [ADR 0050](../../adr/0050-xp-transport-per-flow-target.md) 把 `relay` 改为按流目标，
   `relay` 保留为 `connect` + `copy_bidirectional` 的封装。
3. 新建 `crates/xp-client` 的 lib target：`PacketIo`、Linux opener、内存实现、控制协议类型。
4. 加 `--role core`：接控制端点、建池、起 TUN；`daemon` 角色留到 S3。
5. 写 DNS 子系统：UDP/TCP 53 本地应答、TTL 缓存、查询合并、隧道内 DNS-over-TCP 上游。
6. 给出站拨号加 `SO_BINDTODEVICE` 绑定 WAN 接口，并实现服务器域名的引导解析。

## S1 进度

- `crates/xp-transport` 抽取：完成。服务端 58 + 共享 crate 12，与抽取前 69 基线一致。
- 按流目标 API：完成。`Pool::connect(&Target) -> Flow`；同池双目标用例通过。
- `crates/xp-client` 取包层：完成。`PacketIo`、Linux opener、内存实现、双角色骨架。
- `SO_BINDTODEVICE` 拨号：完成（TCP）。REALITY/SS2022 生效；HY2 与绑定同时设置时失败。
- netstack 桥接：完成（ADR 0048）。smoltcp 0.13.1 + AnyIP；SYN 预扫描建监听、按流目标拨号、
  CUBIC 拥塞控制、连接空闲与握手超时回收。
- DNS 子系统：完成（ADR 0049）。UDP 53 与 TCP 53 本地应答、A/AAAA 缓存与合并、隧道内 DNS-over-TCP
  上游、失败返回 SERVFAIL。
- 控制端点与 `--role core`：完成（ADR 0051）。unix socket 分帧 JSON，`Status` 返回指标，
  `Prepare`/`Activate`/`Drain`/`Stop` 维护状态机。
- 端到端与出口门禁：通过。`scripts/xp-client-s1-e2e.sh` 在 VM 内跑通
  TUN → smoltcp → REALITY → 真实 `xp-proxy` → HTTP 服务端；`scripts/xp-client-s1-bench.sh`
  给出三项门禁数据。

一次实现期缺陷记录：`AsyncFd` 在 `TUNSETIFF` 之前注册 fd，epoll 等待队列挂在未 attach 的
设备上，读取永远不触发。修复为先 attach、再包 `AsyncFd`；`packet_io/linux.rs` 的注释保留该约束。

第二个实现期缺陷：`Pool::connect` 曾在返回前等待 HTTP 响应与两字节 VLESS 响应头。真实 Xray 的
XHTTP 响应体在收到客户端首个载荷之前保持为空，于是两端互等——对端只看到 0 字节后 EOF
（`xp-proxy-perf` 的 interop 与 address-family 两个门禁同时失败）。现在响应与 VLESS 头都推迟到
首次读取时解析，写入方向可以先发；`crates/xp-transport/src/outbound_read_tests.rs` 用「服务端收到
载荷后才作答应」的真实 h2 连接固定该时序。

### S1 门禁实测（agent VM，x86_64 musl，MTU 1420）

| 门禁             | 阈值         | 实测                                 | 结论 |
| ---------------- | ------------ | ------------------------------------ | ---- |
| 单流吞吐         | ≥ 100 Mbps   | 133.2 Mbps（100 MiB，多次 133–224）  | 通过 |
| 256 并发常驻 RSS | ≤ 8 MiB      | 7,872 KiB（VmRSS，空闲连接不拨号）   | 通过 |
| 1% 丢包          | 无数量级下降 | 123.1 → 87.1 Mbps（0.71×），握手成功 | 通过 |

复现：`BIN=<target>/x86_64-unknown-linux-musl/release sh scripts/xp-client-s1-bench.sh`。
测量口径：吞吐为 100 MiB 下载总耗时；RSS 为 256 条空闲连接建立后 `/proc/<pid>/status` 的
`VmRSS`；丢包用 `tc qdisc netem loss 1%` 作用于 `xp0` 出口（LAN→栈方向）。

### 真机复核（OpenWrt 25.12.6 / x86_64 / PVE VM，2026-12-14）

以 192.168.31.203 的真机复跑同一数据面：本机 `curl --interface 10.99.0.2` 经策略表进
`xp0` → smoltcp → REALITY → 同机 `xp-proxy` → LAN 主机上的 HTTP origin。该机没有
veth/netem/python3/opkg，因此用源地址策略路由代替 netns，丢包门禁沿用上方 VM 结果。

- 100 MiB 单流（8 KiB 缓冲，默认）：44.1 MB/s（353 Mbps），104857600 字节，exit 0。
- 100 MiB 单流（64 KiB 缓冲）：68–100 MB/s（547–800 Mbps），同样 104857600 字节。
- 256 空闲连接（8 KiB）：`connections_active=256`，RSS 3.5 → 9.3 MiB（增量 6.0 MiB）。
- 256 空闲连接（64 KiB）：`connections_active=256`，RSS 3.5 → 13.8 MiB（增量 10.6 MiB）。
- 连接释放：全部关闭后 `connections_active=0`、RSS 回落 3.6 MiB、fd 12，后续下载正常。
- DNS VIP：`nslookup example.com 10.99.0.9` 经隧道内 DNS-over-TCP 上游正常应答。

真机暴露一个只在大响应下出现的缺陷：flow 任务结束时先清 `from_tunnel` 再 `close()`，
会把环里尚未写入套接字的尾部丢掉，实测 100 MiB 响应缺 2852–4940 B（curl exit 18）。
现在只在环形缓冲排空后发 FIN；复测 size 与 Content-Length 一致。

内存口径：以上 RSS 为 `VmRSS` 总量，增量按减去空载基线（该机 3.5 MiB，随运行时线程数
变化）。8 KiB 档每连接约 23 KiB，64 KiB 档约 41 KiB；64 KiB 是高 RTT 链路的调优档，默认
仍为 8 KiB。

### procd 生命周期（同一台真机）

把二进制装到 `/usr/bin/xp-client`，用包内 procd 单元验证托管形态：

- 启动：daemon 与 core 各一个进程，`xp0` 建立，`/api/status` 报 `active`。
- 正常停止：`service xp-client stop` 约 1 s 内两个进程消失、`xp0` 删除。
- daemon 崩溃：`kill -KILL` daemon 后 1 s 内 core 与 `xp0` 一起消失
  （`PR_SET_PDEATHSIG`），procd 5 s 后重建整对进程。
- 卡住兜底：core 4 s 内不退出时 `stop_service` 用 `KILL` 清理，不遗留进程或 `xp0`。

procd 只停 daemon，core 靠 daemon 的 SIGTERM 路径关闭。`stop_service` 的匹配必须锚定
`^/usr/bin/xp-client`：未锚定的 `xp-client` 也会命中命令行里提到该字符串的 shell（包含调用者
自己），`pgrep`/`pkill` 会误杀调用方。

### 服务模式出网（同一台真机）

端点经 daemon 的导入接口写入，而不是手改 `config.json`：`POST /api/import`
（`kind=mihomo`，Mihomo profile 文本）→ `Prepare`/`Activate` 热切换，core pid 不变；
导入后 `config.selected` 指向新端点，`generation=2`。

| 检查                  | 结果                                                                  |
| --------------------- | --------------------------------------------------------------------- |
| 隧道内 DNS            | `nslookup example.com 10.99.0.9` 返回 A/AAAA                          |
| 真实 HTTPS（IP 直连） | `https://1.1.1.1/` 301，`ssl_verify_result=0`                         |
| 真实 HTTPS（域名）    | `https://example.com/` 200，577 字节，`ssl_verify_result=0`           |
| procd 重启后          | 新 core（generation 1）复跑 DNS 与 200，导入结果落盘并被启动路径读取  |
| 服务模式 100 MiB      | 90.3 MB/s（722 Mbps），104857600 字节，curl exit 0，core RSS 3.8 MiB  |
| 指标                  | `bytes_from_flow=104863133`、`connections_total` 增长、`state=active` |

端点是一次性的同机 `xp-proxy --snapshot` 测试服务，手工启动、不归 procd 管理，REALITY
密钥为本次生成；机器重启后该服务消失，端点要换成真实节点。本次导入的是 profile 文本；
订阅 URL 拉取的验证见「订阅 URL」。

### 转发客户端与 LAN 转向（同一台真机，2026-12-14）

真机没有可用的二层客户端：路由器内核不含 veth/macvlan（`kmod-veth` 的 vermagic 与运行内核
不一致），本机 Mac 加临时 /32 路由需要 sudo 口令，agent VM 又在 NAT 后面。因此用一台转发客户端
代替：路由器侧 `socat TUN,tun-name=xpcli0 UDP-LISTEN:9999`，VM 侧同构 TUN 指向它，两端
10.9.0.1/24 与 10.9.0.2/24；把 `xp-client.main.lan_device` 设为 `xpcli0` 后由包内脚本执行
真实的 apply 路径。客户端不是本机进程，抓的是 `iif` 转发与防火墙转发的完整链路。

| 检查                  | 结果                                                                     |
| --------------------- | ------------------------------------------------------------------------ |
| 转向规则              | `5215: from all iif xpcli0 lookup 100`，表 100 `default dev xp0` + throw |
| 转发查找              | `ip route get 1.1.1.1 iif xpcli0 from 10.9.0.2` → `dev xp0 table 100`    |
| 直连 3 MB 下载        | 成功；`xp0` 计数不变（rx 126 / tx 158）                                  |
| 经路由器 3 MB 下载    | 成功；`xp0` 计数 rx 126→2420、tx 158→1014（+2294 / +856 包）             |
| 客户端 DNS（dnsmasq） | 转发客户端向 192.168.31.203:53 查询，rcode 0、1–2 条应答                 |
| 路由器自身 DNS        | `nslookup example.com 127.0.0.1` 正常应答（走 VIP 与隧道）               |

同一轮清理里发现并修复一个缺陷：`sync_dnsmasq` 在 `dns_hijack=0` 时先 `return 0`，所以把 hijack
关掉再 apply 不会删除上一次写入的 `server=10.99.0.9` 与 `noresolv=1`，路由器就只剩一个指向死 VIP
的上游，整个 LAN 的 DNS 变成 REFUSED。现在 `del` 无条件执行，`add` 在 hijack 关闭时降级为 `del`，
并且只删除本脚本写入的那一条（手写的同名上游保留）。实测：开启后 `servers=192.168.31.1 10.99.0.9`、
`noresolv=1`；关闭并 apply 后 `servers=192.168.31.1`、`noresolv=0`，解析立即恢复；`teardown`
再 `apply` 不产生变化；`service xp-client stop` 由 teardown 清掉规则、`xp0` 与 VIP 路由，
`start` 后由 netdev hotplug 重新 apply。

未验证：真实的 `iif br-lan` 匹配（需要一台同二层主机把默认路由改到本机）。规则文本与转发查找已按
设备替换验证，剩余部分只是内核按到达接口匹配规则的标准行为。

### 端点切换与出口验证（两台主机）

换节点必须真的换出口，只改配置不算。门禁用两台主机各跑一个一次性
`xp-proxy --snapshot` REALITY 监听（node A 在客户端所在机 `192.168.31.203:20006`，
node B 在 LAN 内另一台 `192.168.31.6:20016`），在第二台上放 echo 服务回显它看到的对端
地址；客户端在同一台真机里用 `curl --interface 10.99.0.2` 请求同一个 URL，只切
`/api/select`。

| 目标                 | 目的端看到的对端 | core pid | generation |
| -------------------- | ---------------- | -------- | ---------- |
| 直连对照（不经隧道） | 192.168.31.203   | -        | -          |
| node A 选中          | 192.168.31.203   | 12033    | 2          |
| node B 选中          | 192.168.31.6     | 12033    | 3          |

对端地址随选中节点变化，core pid 不变，`connections_total` 由 2 增到 4，说明切换是热切换，
且数据确实从选中节点所在主机的网络发出。

公网 IP 是节点所在网络的属性：两节点共用一个 WAN，隧道内 `https://1.1.1.1/cdn-cgi/trace`
在 A 与 B 下都返回同一直连的 IPv6（`2001:470:1f06:6ba:…`，`loc=US`）。换节点在这个环境里
不会改变公网 IP；要看到公网 IP 变化需要有位于其他网络的节点，本次未具备，未验证。

收尾：停掉 node B 与 echo，重导入单节点 profile（`generation=7`），隧道内 DNS 与
`https://example.com/` 200 复验通过。

### 订阅 URL（真机）

`POST /api/subscription {"url": …}` 由 daemon 在服务端拉取：只接受 http/https，最多 4 次
重定向，20 秒超时，正文上限 2 MiB；正文按 Mihomo profile（含 `proxies`）或逐行分享链接解析，
没有可用条目视为失败。**先拉取、解析成功后才写配置**，因此任何失败都保留上一次成功的端点
集合与订阅记录。

- 本机 profile：`http://127.0.0.1/xp-sub.yaml` → `imported=1`，selected 切到 `sub-box`，
  `updated_at=2026-12-14T09:22:04Z`。
- 404：`subscription returned HTTP 404`，端点与订阅记录不变。
- 超上限：`subscription declares 3072000 bytes, over the 2097152 byte cap`，不变。
- HTTPS：本机 DNS 可用时 `https://example.com/` 拉取成功，错误只到
  `no supported endpoints found`（TLS 校验通过）。
- DNS 故障：错误链完整，含 `dns error: failed to lookup address information`。
- 管理页：`:6170/` 含「订阅 URL」表单与上次成功时间。
- 出网：订阅端点建池后 `curl --interface 10.99.0.2 https://1.1.1.1/cdn-cgi/trace` 有 trace。

体积：musl release 3,728,224 → 4,105,056 B（+368 KiB，reqwest + rustls/webpki-roots），仍在
S0 的 5.29 MiB 基线内。

### 透明代理门禁（独立 LAN 客户端）

`scripts/xp-client-lan-e2e.sh` 在 VM 内建立独立的 `xp-lan` 网络命名空间，经 veth 接到
路由器根命名空间，按源子网做策略路由（`from 10.20.0.0/24 lookup 100`，表 100 默认路由到
`xp0`），验证：

| 检查                                | 结果                               |
| ----------------------------------- | ---------------------------------- |
| LAN 客户端按 IP 访问                | HTTP 200，`s1-e2e-ok`              |
| LAN 客户端经路由器 DNS 解析后再连接 | A 记录 10.99.0.1，HTTP 200         |
| DNS over TCP                        | 本地应答，A 记录 10.99.0.1         |
| 回程路径                            | 由 `xp0` 回到 `lan-root`，无需 NAT |
| WAN 绑定                            | `wan_iface=veth-root` 下拨号成功   |

前置修正：TUN 不再配置内核地址（`10.0.0.1/32` 会让内核把发往 DNS VIP 的查询当成本机
流量），DNS VIP 改为纯路由；TCP 53 由 core 本地应答。VM 镜像自带 Docker 的 `FORWARD DROP`
策略会丢弃转发包，测试脚本显式放行 `lan-root`。

### LAN 转向打包（真机）

包内新增 `usr/libexec/xp-client-routing`、`etc/uci-defaults/90-xp-client-firewall` 与
`etc/hotplug.d/{net,iface}/90-xp-client`；客户端进程仍然不碰路由、mark 与防火墙
（REQ-TUN-ENGINE），这些规则全部由打包侧持有。

转向用 `ip rule pref 5215 iif <lan> lookup 100` + 表 100 的 `default dev xp0`：只有从 LAN
设备**进来**的包查表 100，本机发出的连接不带该输入设备，因此 daemon/core 自身拨号不会回流
进隧道；LAN 前缀在同一张表里 `throw`，局域网互访仍走主表。

- 包树语法：六个 shell 资产 `sh -n` + `luac -p` 通过。
- firewall zone：uci-defaults 建 `xp`（device `xp0`，lan↔xp forwarding，`masq=0`）。
- 转向规则：`5215: from all iif br-lan lookup 100`；表 100 为 `default dev xp0` 加
  `throw 192.168.31.0/24`。
- 转发查找：`ip route get 1.1.1.1 iif br-lan from 192.168.31.6` → `dev xp0 table 100`。
- 局域网互访：`ip route get 192.168.31.50 iif br-lan from 192.168.31.6` → `dev br-lan`。
- 路由器自身：`ip route get 1.1.1.1 from 192.168.31.203` → `via 192.168.31.1 dev br-lan`，
  不进隧道。
- 防火墙链：`forward_lan` jump `accept_to_xp`（`oifname "xp0" accept`），`forward_xp`
  jump `accept_to_lan`。
- DNS VIP：`10.99.0.9/32 dev xp0 scope link src 10.99.0.2`；
  `nslookup example.com 10.99.0.9` 有应答。
- hotplug：`service xp-client restart` 后由 netdev hook 重新 apply，`logread` 有 steering 记录。

真实 LAN 主机的端到端未在本机验证：该路由器内核没有 `veth`/`macvlan` 模块
（`RTNETLINK answers: Not supported`），kmods 源与运行内核的 vermagic 不一致，无法在机内
建 netns 客户端。等价形态由 `scripts/xp-client-lan-e2e.sh` 在 VM 内验证。

## S2–S5 进度

### 代码落点

- `daemon.rs`：daemon 角色。监督 core 子进程、HTTP API、令牌认证、内嵌管理页、
  `Prepare`/`Activate` 热切换、升级编排。
- `subscription.rs`：Mihomo profile 与 `vless://` / `ss://` / `hysteria2://` 导入。
  不支持的条目进入 `skipped`，不静默丢弃。
- `store.rs`：同目录临时文件 + `rename` + `fsync`，权限 `0600`。
- `control.rs`：`Prepare` 接收完整客户端配置，构造新 `Pool`；`Activate` 通过
  `arc-swap` 原子替换，既有流保持旧池，新流使用新池。
- `packaging/openwrt/`：procd init、UCI 进程参数、占位配置、LuCI controller/menu/view。

### 门禁结果（agent VM）

- S2 构建：`aarch64-unknown-linux-musl` 通过（`aarch64-linux-gnu-gcc` +
  `rust-lld` 自包含链接）。
- S2 包树：procd、`/etc/config/xp-client`、二进制齐全；`sh -n` 与 `luac -p` 通过。
- S3 构建：`cd web && bun run build` 通过（既有管理端未改动）。
- S3 浏览器：登录、读取状态、切换端点通过（ego-browser，真实页面）。
- S3 热切换：导入/切换后 core pid 不变。
- S4 导入：Mihomo profile 3 种协议 + 1 条跳过；单条 URI（vless/hysteria2）通过。
- S4 落盘：原子写与 `0600` 通过。
- S5 升级：校验和升级到 9.9.9 并上报新版本。
- S5 回滚：坏校验和拒绝；启动失败回滚，`rolled_back=true`，core 恢复 9.9.9。

复现：`BIN=… NEW_BIN=… sh scripts/xp-client-daemon-test.sh`；
包树：`scripts/build-openwrt-package.sh <aarch64-xp-client>`。

### 与 SPEC 的已知差距

- **管理面监听地址**：REQ-WEB-ADMIN 写“只监听回环”，实现默认监听配置地址
  （包内 `0.0.0.0:6170`），用首次启动生成、`0600` 保存的令牌认证，没有默认口令。
  原因是局域网浏览器与 LuCI iframe 无法访问路由器回环；把 `listen` 改成 `127.0.0.1`
  即可回到回环模式。LuCI 反向代理到回环的形态留作后续。
- **订阅自动刷新**：拉取只在管理面触发，没有定时刷新；路由器重启后沿用上次成功的集合，
  需要手动再拉一次才更新。
- **core 启动配置**：core 仍从 `config.json` 读取启动快照；REQ-PLANE-SPLIT 要求 core
  只接受控制协议快照。启动后所有端点变更已经走 `Prepare`/`Activate`，不再重启 core；
  把启动也改为 daemon 下发是后续控制面重构。
- **计数跨重启**：core 重启后指标归零；REQ-UPGRADE 要求持久化或显式清零上报，
  当前是清零且未显式上报，需在 S5 后续补齐。
- **DNS 细节**：A/AAAA 缓存与并发合并已实现；EDNS0 缓冲与 A/AAAA 并发探测未单独实现，
  查询按原样转发上游，缓存命中时本地合成响应。
- **LAN 端到端**：包已安装转向规则、DNS VIP 与 firewall zone，但真实 LAN 主机经路由器
  的端到端未在本机跑通（路由器内核缺 `veth`/`macvlan`），目前只有内核查找级证据与 VM 内
  的 netns 等价验证。路由器自身流量默认不进隧道。

## S1 出口门禁

未达标则回到 [ADR 0048](../../adr/0048-netstack-smoltcp.md) 重新选型，不带着缺口进 S2。

- 参考硬件单流吞吐 ≥ 100 Mbps（MTU 1420，1400 B MSS）。
- 256 并发连接下常驻 RSS ≤ 8 MiB（相对空载基线的增量；绝对总量随运行时线程数变化）。
- 1% 丢包注入下握手成功率与单流吞吐不出现数量级下降。
- 经真实 `xp-proxy` 监听的 REALITY 出站成功，证明栈与传输层拼装正确。
