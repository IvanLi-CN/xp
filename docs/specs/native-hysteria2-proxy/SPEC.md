# Rust 原生 Hysteria2 数据面（xp-proxy）

> 本文是当前有效的主题合同。实现覆盖、交付状态与 rollout 事实见
> [IMPLEMENTATION.md](./IMPLEMENTATION.md)，主题生命周期与兼容性记录见
> [HISTORY.md](./HISTORY.md)。

## Related ADRs

- [ADR 0031：Rust 原生 VLESS XHTTP 数据面](../../adr/0031-native-vless-xhttp-data-plane.md)
- [ADR 0035：xp-proxy 独占节点入口 runtime](../../adr/0035-xp-proxy-exclusive-node-runtime.md)
- [ADR 0042：在 xp-proxy 内实现 Shadowsocks 2022](../../adr/0042-native-ss2022-in-xp-proxy.md)
- [ADR 0045：在 xp-proxy 内实现 Hysteria2](../../adr/0045-native-hysteria2-in-xp-proxy.md)

## Context and Scope

Hysteria2 是 QUIC/UDP 代理协议，官方实现为 Go（`HyNetworks/hysteria`，当前 `app/v2.14.0`），
Rust 生态只有不完整的社区实现。XP 的 native 数据面 `xp-proxy` 目前服务 VLESS XHTTP 与 SS2022；
本主题把 Hysteria2 变成 native 数据面的一等协议，覆盖**入站**与**出站**，不覆盖 Mesh。

- In scope：Hysteria2 服务端 listener；`xp-proxy --outbound-config` 的 Hysteria2 固定目标出站；
  QUIC v1 + HTTP/3 认证；`userpass` 多用户；TCP stream 与 UDP datagram relay；TLS 托管/自签；
  Salamander 混淆；BBR 与 Brutal；masquerade；端口跳跃；按 `(user_id, endpoint_id)` 的
  fail-closed 授权、流量归属与配额封禁；control protocol v4；订阅渲染；native 探测；互操作验收。
- Out of scope：Mesh 走 Hysteria2；容器 native runtime；通用 SOCKS5 出站；Gecko、ECH、realm/P2P、
  mimic、speedTest、ACL/sniff/outbounds；managed-default Hysteria2 端点；把 runtime 选择写入 Raft。

## Terms and Interfaces

- **Hysteria2 Endpoint**：`EndpointKind::Hysteria2` 的端点，单 UDP 监听端口，可选端口范围。
- **Hysteria2 Auth Identity**：由 `user_id` 与 `credential_epoch` 派生的 `user:password`，只在
  该端点的 **Membership** 内有效。
- **Hysteria2 Port Range**：客户端可跳跃的 UDP 端口区间；服务端仍只监听一个端口，区间由
  nftables redirect 收敛到该端口。
- **Hysteria2 Masquerade**：未通过认证的 HTTP/3 请求得到的普通网站响应，默认反代
  **VLESS HTTPS Canary**，不可用时返回 404。
- **Hysteria2 Certificate Mode**：`managed`（复用 canary 证书）或 `self_signed`（每节点稳定密钥）。
- **Hysteria2 Outbound**：`xp-proxy` 以客户端身份把本地固定目标转发到远端 Hysteria2 服务端。
- Interface：`crates/xp-proxy-core/src/hysteria2/`（server 与 client 共享认证、帧、地址、混淆、
  拥塞控制器）；`crates/xp-proxy/src/hysteria2_listener.rs`、`hysteria2_h3.rs` 与 `outbound.rs`；
  `CONTROL_PROTOCOL_VERSION = 4` 的 `ListenerSnapshot::Hysteria2`；`xp-proxy --snapshot` 与
  `--validate-snapshot` 作为协议级验证入口。

## Goals and Non-goals

### Goals

- 让 native runtime 节点上的 Hysteria2 端点成为真实可服务的入口，并让 `xp-proxy` 能作为
  Hysteria2 客户端出站。
- 与官方 Go 实现、sing-box、Mihomo 及社区 Rust 实现双向互通，而不是自测自洽。
- 复用既有 membership 授权、流量计数、配额封禁与 generation 生命周期，不新增第二套计数。
- 在当前 64 MiB 节点内存预算内提供 BBR、Brutal、Salamander 与端口跳跃。

### Non-goals

- 让 Xray 服务 Hysteria2（Xray-core 没有该协议）。
- 让容器节点服务 Hysteria2；容器继续 Xray-only。
- 把 Hysteria2 用作控制面 Mesh 传输。
- 实现 Gecko、ECH、realm、mimic、speedTest、ACL、sniff、outbounds。
- 改变 Xray 节点上既有 VLESS/SS2022 的任何行为。

## Requirements

### 协议范围

#### REQ-HY2-001

- `xp-proxy` MUST 实现 QUIC v1（RFC 9000）、TLS 1.3（RFC 9001）、HTTP/3（RFC 9114）与
  Unreliable Datagram Extension（RFC 9221），ALPN 固定 `h3`。
- Inputs：客户端 QUIC 连接。
- Outputs：认证、TCP stream relay、UDP datagram relay 在同一 QUIC 连接上工作。

#### REQ-HY2-002

- 认证 MUST 使用 HTTP/3 `POST https://hysteria/auth`（`:authority` 为 `hysteria`，`:path` 为
  `/auth`），请求头 `Hysteria-Auth`、`Hysteria-CC-RX`（bytes/sec）、`Hysteria-Padding`；成功响应
  状态 `233`，并返回 `Hysteria-UDP: true`、`Hysteria-CC-RX`（bytes/sec 或 `auto`）、
  `Hysteria-Padding`。
- Inputs：客户端认证请求与端点配置。
- Outputs：成功时建立可代理连接；失败时 MUST 走 masquerade，不得返回可区分的错误状态。

#### REQ-HY2-003

- TCP relay MUST 使用双向 QUIC stream：首帧 `0x401`、varint 地址长度、`host:port`、varint padding
  长度与随机 padding；服务端回 `0x00` 成功或 `0x01` 失败，后跟 varint 消息长度与消息。
- Inputs：客户端 stream 与目标地址。
- Outputs：认证、目标解析、连接建立与双向字节流；地址、消息、padding 上限分别为
  2048/2048/4096 字节。

#### REQ-HY2-004

- UDP relay MUST 使用 QUIC datagram：`u32` session id、`u16` packet id、`u8` fragment id、
  `u8` fragment count、varint 地址长度、地址、payload；单 datagram 上限 1200 字节，单 UDP
  payload 上限 4096 字节，超限必须分片并在收端重组。
- Inputs：客户端 datagram。
- Outputs：目标 UDP 往返；缺片、超时或畸形包被丢弃，不阻塞其他 session。

#### REQ-HY2-005

- 地址 MUST 支持 `host:port` 与 `[v6]:port`；域名解析 MUST 有 5 秒上限并使用既有
  `dial.rs` 的多地址错峰拨号。
- Inputs：任意客户端目标地址。
- Outputs：合法地址得到连接；非法、超长或无法解析的地址返回失败帧或静默丢弃 UDP 包。

#### REQ-HY2-006

- 同一 QUIC 连接上的 H3 请求流与代理流 MUST 按首帧类型分流：`0x401` 进入 TCP relay，其余进入
  H3 认证/masquerade；不得让两个 accept 循环竞争同一批双向流。
- Inputs：客户端打开的双向流。
- Outputs：认证、masquerade 与 TCP relay 在同一连接上互不误判。

### 快照与控制协议

#### REQ-HY2-010

- `CONTROL_PROTOCOL_VERSION` MUST 升到 4，`ListenerSnapshot` MUST 增加 `hysteria2` 分支；
  v3 与 v4 互不接受对方快照或状态响应。
- Inputs：v4 快照或 v3 快照。
- Outputs：同版本按分支校验；异版本整个 Prepare/Activate 失败，不降级。

#### REQ-HY2-011

- `hysteria2` listener MUST 表达 `bind`、`endpoint_id`、`cert_path`、`key_path`、
  `cert_pin_sha256`（仅自签）、`obfs`、`bandwidth`、`congestion`、`masquerade`、`hop_range`、
  `udp_enabled` 与 QUIC 调优参数；MUST NOT 表达 REALITY、XMUX、fallback 或 SS PSK。
- Inputs：本地节点端点与 membership 集合。
- Outputs：`xp-proxy` 只凭快照即可绑定并服务，不读取 Raft 或 Web 状态。

#### REQ-HY2-012

- 快照 MUST 以全局 `users[]` 携带 `hysteria2_password`，仅被 Hysteria2 listener 引用的用户必须
  有密码；`Status` MUST NOT 返回密码、私钥或完整快照。
- Inputs：端点 membership 与派生凭据。
- Outputs：缺密码的快照校验失败；状态只暴露 capability、计数与证书到期时间。

#### REQ-HY2-013

- generation 语义 MUST 保持整份替换。新 generation 激活后，已建立且身份仍有效的 QUIC 连接继续
  服务；身份已被移除或封禁的连接 MUST 收到 `CONNECTION_CLOSE` 并被关闭。实现按 REQ-HY2-017
  原地换状态，不重建 endpoint。
- Inputs：新快照与既有连接表。
- Outputs：新连接立即使用新授权集合；被移除身份不能继续开新 stream。

#### REQ-HY2-014

- `Status` MUST 增加 `hysteria2_cert_not_after`（最早到期时间）与
  `hysteria2_hop_active`（当前 generation 是否安装了端口范围规则）；自检跳过的端点继续使用
  `self_test_skipped`。
- Inputs：当前 generation。
- Outputs：运维可区分“证书将过期”“跳跃规则未生效”和普通 ready。

#### REQ-HY2-015

- 快照校验 MUST 拒绝：不可解析的 bind、缺失或不可读的证书路径、非 64 hex 的 pin、
  `congestion=brutal` 缺失或零带宽、`congestion=bbr` 携带带宽、`self_signed` 缺 pin、
  `managed` 携带 pin、非法 hop range、重复 endpoint_id、重复 membership，以及引用了未发布
  端点或用户的 membership。
- Inputs：任意快照。
- Outputs：声明式错误；不得绑定端口后才失败。

#### REQ-HY2-016

- Hysteria2 listener MUST 只绑 UDP；staging MUST NOT 为它创建 TCP socket。`ListenerRuntime`
  MUST 按 `(transport, SocketAddr)` 而不是单一 `SocketAddr` 去重，使同一数字端口的 TCP 与 UDP
  listener 可以共存。
- Inputs：混合协议快照。
- Outputs：TCP 端点与 Hysteria2 端点可使用同一端口号；两个 UDP listener 仍互斥。

#### REQ-HY2-017

- Hysteria2 listener MUST 以 bind 为生命周期单位长期持有 UDP socket 与 `quinn::Endpoint`；同一 bind
  的 generation 切换 MUST 原地替换认证/membership 状态，不得 stop/start 整个 listener，也不得
  让未受影响的连接断开。bind 变化时旧 endpoint 进入 drain，新 endpoint 绑定新端口。
- 数据面 MUST 维护按 `(user_id, endpoint_id)` 索引的连接表，activation 只关闭新集合中缺失的
  身份；activation 失败时 MUST 恢复旧状态。
- Inputs：新 generation 与既有 listener。
- Outputs：普通用户增删、epoch 轮换与配额封禁只影响相关连接；不出现全端点重连风暴。

### TLS 与证书

#### REQ-HY2-020

- `managed` 模式 MUST 复用 **VLESS HTTPS Canary** 为节点 `access_host` 签发的证书。`xp` 负责
  ACME 续期，并在每次续期成功后把 `cert.pem`/`key.pem` 原子复制到
  `/var/lib/xp-hysteria2-tls/<endpoint_id>/`；目录 `2750 xp:xp-proxy`，文件
  `0640 xp:xp-proxy`。`xp` 作为所有者写入，`xp-proxy` 以组权限读取；proxy 私有状态目录不共享。
- Inputs：canary 证书与端点。
- Outputs：`xp-proxy` 可按路径读取；续期后无需新 generation，因为证书在每个握手重新读取。

#### REQ-HY2-021

- `self_signed` 模式 MUST 使用每节点稳定 ECDSA P-256 密钥，DNS SAN 为 `access_host`，有效期
  10 年；pin 为整张 DER 证书的 SHA-256 小写 hex。
- Inputs：端点创建。
- Outputs：证书与密钥写入同一共享目录；pin 写入端点 meta 并进入订阅。

#### REQ-HY2-022

- 服务端 MUST 使用 `dns-san` 语义校验 SNI；证书 MUST 在每次握手重新读取，使托管证书续期无需
  重启。证书 MUST NOT 使用 Ed25519，因为官方客户端默认 Chrome parroting 不宣告 Ed25519。
- Inputs：客户端 SNI 与证书文件。
- Outputs：SNI 不匹配或证书不可读时握手失败；续期后新握手使用新证书。

#### REQ-HY2-023

- managed 模式 MUST NOT 在订阅写 pin；self_signed 模式 MUST 在订阅写整证书 pin，并保持
  `skip-cert-verify: false` / `insecure: 0`。
- Inputs：端点 meta 与订阅渲染。
- Outputs：托管模式走公共 CA 校验；自签模式走 pin 校验。

### 认证与授权

#### REQ-HY2-030

- 用户密码 MUST 由 `HMAC-SHA256(cluster_ca_key, "xp:v1:cred:hysteria2:{user_id}:{epoch}")`
  派生，base64url 无 padding；用户名 MUST 为小写 `user_id`。
- Inputs：集群 CA、用户、epoch。
- Outputs：同一用户在所有 Hysteria2 端点使用同一密码；`credential_epoch` 轮换后旧密码失效。

#### REQ-HY2-031

- 认证 MUST fail-closed 按端点 membership：密码正确但用户不是该端点成员时 MUST 拒绝；不得退化为
  节点级用户列表。
- Inputs：认证字符串、listener 的 `endpoint_id`、快照 memberships。
- Outputs：成员建立会话并归属该 membership；非成员静默拒绝且不产生计数。

#### REQ-HY2-032

- 认证失败、未知用户、错误密码与探测性请求 MUST 得到与 masquerade 一致的响应；日志按每
  listener 1 秒节流。
- Inputs：错误凭据或随机 HTTP/3 请求。
- Outputs：无可用于枚举用户的差异响应。

### 混淆

#### REQ-HY2-040

- Salamander MUST 实现为 `key = BLAKE2b-256(password)`、
  `[8 字节随机 salt][payload XOR BLAKE2b-256(key ‖ salt)]`，按 QUIC packet 逐包处理；密码错误
  表现为超时而不是认证错误。
- Inputs：任意 QUIC 包。
- Outputs：密码一致时正常解析；不一致时连接无法建立。

#### REQ-HY2-041

- Salamander MUST 默认开启，密码由服务端生成并存入 meta；端点可显式关闭。
- Inputs：创建/修改请求。
- Outputs：默认订阅携带 `obfs: salamander` 与 `obfs-password`；关闭时不携带。

### 拥塞与带宽

#### REQ-HY2-050

- BBR MUST 为默认拥塞控制，使用 `quinn::congestion::BbrConfig`（`quinn-proto 0.11.15` 已内置
  BBR v1）；
  profile 固定 `standard`。
- Inputs：未配置 `bandwidth` 的端点。
- Outputs：认证响应 `Hysteria-CC-RX: auto`，客户端自行选择控制器。

#### REQ-HY2-051

- `bandwidth.up_mbps`/`down_mbps` 存在时 MUST 切换为 Brutal：服务端发送方向按
  `min(server.up, client.down)`，接收方向按 `min(server.down, client.up)`；丢包补偿默认开启。
- Inputs：端点带宽与客户端 `Hysteria-CC-RX`。
- Outputs：认证响应返回服务端接收速率（bytes/sec），客户端按该值发送。

#### REQ-HY2-052

- Brutal MUST 以自定义 `quinn_proto::congestion::Controller` 实现，固定速率、按 RTT 与丢包补偿
  调整窗口；不得用“把 CUBIC 窗口钉死”冒充。
- Inputs：ACK、丢包、RTT、MTU 事件。
- Outputs：稳定接近配置速率的吞吐，且不因单次丢包崩到零。

#### REQ-HY2-053

- 出站客户端 MUST 默认 BBR；配置 `bandwidth` 时切换 Brutal，并在认证请求里发送自己的接收速率。
- Inputs：出站配置。
- Outputs：与服务端方向语义对称。

### 端口跳跃

#### REQ-HY2-060

- 端点 meta MAY 声明 `ports: {start, end}`；`endpoint.port` 是初始监听端口，范围与它一起被
  `xp-proxy` 绑定。
- Inputs：创建/修改请求。
- Outputs：范围 `1024..=65535`、长度 `1..=128`、不得与同节点其他 Hysteria2 范围重叠。

#### REQ-HY2-061

- `xp-proxy` MUST 直接绑定范围内每个 UDP 端口；不依赖 `CAP_NET_ADMIN`、nftables 或主机
  redirect。监听端口若也在范围内只绑定一次。
- Inputs：generation 中的 hop range。
- Outputs：范围内任意端口到达同一 listener 语义；所有端口在任何新 generation 暴露前完成绑定。

#### REQ-HY2-062

- 任一范围端口绑定失败时，带范围的 activation MUST 失败并保留旧 generation；不得静默退化为
  单端口。
- Inputs：端口冲突或资源不足。
- Outputs：明确错误 `hysteria2_hop_bind_failed`，运维可修复后重试。

#### REQ-HY2-063

- 停止或 generation 替换 MUST 关闭范围内所有 QUIC endpoint 并释放 UDP 端口。
- Inputs：Stop、崩溃重启、generation 切换。
- Outputs：不残留监听 socket；进程崩溃由内核回收。

#### REQ-HY2-064

- 客户端 MUST 在 `hop_interval`（默认 30 秒，最小 5 秒）后切换到范围内随机端口；范围内任意端口
  到达的报文 MUST 由对应 listener 处理，且不打断已建立连接。
- Inputs：订阅或出站配置中的范围与间隔。
- Outputs：跳跃不打断已建立连接。

#### REQ-HY2-065

- 节点内端口唯一性 MUST 按 `(transport, port)` 判定：一个 Hysteria2 UDP 端口可以与一个 TCP
  端点同号，但两个 UDP 端点不得同号；hop range 之间不得重叠。
- Inputs：端点创建/修改。
- Outputs：冲突返回 409；合法共享端口不报错。

### Masquerade

#### REQ-HY2-070

- 未配置 masquerade 时 MUST 返回 404；显式 `proxy` 模式 MUST 反代配置的 URL 并返回其状态与
  响应体，响应体上限 2 MiB。
- Inputs：未认证 HTTP/3 请求。
- Outputs：普通网站响应，不泄露代理特征。

#### REQ-HY2-071

- 端点 MAY 覆盖为 `file`、`string` 或 `not_found`；`string.status` MUST NOT 为 233。
- Inputs：端点 meta。
- Outputs：按配置返回静态文件、固定响应或 404。

### 流量与配额

#### REQ-HY2-080

- 会话 MUST 以认证身份写入既有 `MembershipTrafficRegistry`，按 `(user_id, endpoint_id)` 归属；
  `tx`（客户端上传）计 uplink，`rx`（客户端下载）计 downlink。
- Inputs：已认证连接的上下行字节。
- Outputs：`traffic_stats_v1` 采样与配额判定与 VLESS/SS2022 同等可用。

#### REQ-HY2-081

- 激活自检 MUST 用第一个授权 membership 完成一次 loopback TCP echo 与一次 UDP echo，各 2 秒
  超时；自检流量 MUST 不计入任何 membership；自检失败 MUST 使整次 activation 失败并保留旧
  generation。
- Inputs：已绑定端口与授权用户。
- Outputs：自检通过才 active；无 membership 时只做 bind 校验并记录跳过。

#### REQ-HY2-082

- **Quota Ban** 的唯一表达 MUST 是从快照的 `memberships` 与 `users[]` 省略该 membership；数据面
  MUST 在认证时校验 membership 集合并按 REQ-HY2-013 关闭既有连接。
- Inputs：quota worker 的封禁集合。
- Outputs：封禁在下一次 activation 立即生效，不依赖 Xray。

#### REQ-HY2-083

- Online IP usage 仍是 Xray 专属；native Hysteria2 MUST 报告
  `online_stats_unavailable=true`，不得写入零 IP 分钟。
- Inputs：quota tick。
- Outputs：与 SS2022 native 行为一致。

### 归属、切换与部署

#### REQ-HY2-090

- `EndpointKind::Hysteria2` MUST 只由 native 数据面拥有；serde 名为 `hysteria2`，tag 前缀
  `hysteria2-`。`is_native_endpoint` 恒真，`serves_native_endpoint` 只在本地 runtime 为
  `xp-proxy` 且 native 启用时为真。
- Inputs：端点 kind 与本地 runtime。
- Outputs：Xray reconcile 不尝试为该端点建 inbound；native reconcile 构建 listener。

#### REQ-HY2-091

- 创建 Hysteria2 端点 MUST 要求所有 voter 声明 `admin.endpoint-hysteria2`（XP 构建能力），且
  目标节点声明 `ingress.hysteria2-v1`（本地 runtime 为 native 且 `xp-proxy` 活跃）。前者防止旧
  `xp` 在 Raft apply 时无法反序列化新 `EndpointKind`，后者防止端点落在不可服务节点。
- Inputs：创建请求、集群 voter 能力与目标节点能力。
- Outputs：任一不满足时返回冲突错误，不写入 Raft。

#### REQ-HY2-092

- `xp-ops runtime switch --to xray` 与解析后目标 runtime 为 xray 的 `xp-ops deploy` MUST 在停止
  任何服务前检查本节点 Hysteria2 端点；存在时以 `hysteria2_endpoints_present` 失败并列出端点，
  不提供强制跳过。
- Inputs：本地端点状态。
- Outputs：runtime 状态不变；删除端点后才能切换。

#### REQ-HY2-093

- `xp` 与 `xp-proxy` MUST 作为同版本对替换与回滚；`xp-ops upgrade` 继续用目标 `xp-ops` 校验
  control protocol，v3↔v4 不匹配时以 `pair_cutover_required` 失败。
- Inputs：升级/回滚。
- 回退到 v4 之前时，当前状态、持久 Raft 快照和 WAL MUST 不再编码 Hysteria2 端点或自动分配类型。
  检测到残留或无法读取时，已安装的驱动 MUST 在变更服务前失败，不交给旧驱动。
- 节点本地签名的回退准备操作默认只读；显式确认后，仅通过运行中的 Raft 生成快照并清理其覆盖的日志。集群须先删除所有 Hysteria2 端点，并冻结相关写入直至切换完成。
- Outputs：混合版本对不激活新快照。未就绪时返回 `hysteria2_downgrade_not_ready`。

#### REQ-HY2-094

- 容器节点 MUST NOT 广告 `ingress.hysteria2-v1`；容器上的 Hysteria2 端点创建被拒绝，因此不存在
  需要渲染的容器 Hysteria2 端点。
- Inputs：容器节点。
- Outputs：容器保持 Xray-only，不出现死链。

#### REQ-HY2-095

- `xp-ops init` MUST 为 `xp-proxy` 单元写入 `AmbientCapabilities=CAP_NET_ADMIN` 与
  `CapabilityBoundingSet=CAP_NET_ADMIN`，OpenRC 写入对应 `capabilities`；`upgrade` MUST 保留
  该设置。`xp-ops` 继续安装/校验 `nft`，但不新增 `hysteria2` 二进制或 release asset。
- Inputs：host-managed 部署。
- Outputs：带范围的 listener 可安装规则；无范围时不要求该能力。

#### REQ-HY2-096

- 端点 PATCH MUST 允许修改 `port`、`ports`、`obfs`、`bandwidth`、`masquerade` 与 `tls_mode`，
  继续使用 `UpsertEndpoint{expected}` CAS；`tls_mode` 变更 MUST 重新生成证书与 pin。
- Inputs：PATCH 请求与当前快照。
- Outputs：冲突返回 `EndpointChanged`；不允许的字段被拒绝。

#### REQ-HY2-097

- 管理 API 与 Web UI MUST 广告并门控 `admin.endpoint-hysteria2`；创建表单提供 kind、端口、
  可选范围、证书模式、混淆、带宽与 masquerade 字段，并在目标节点无
  `ingress.hysteria2-v1` 时阻止提交。
- Inputs：管理员操作。
- Outputs：与 API 契约一致的 UI；不出现可提交但必然失败的路径。

#### REQ-HY2-098

- XP 或 `xp-ops` 启动时 MUST 检查 `net.core.rmem_max`/`wmem_max`，低于 16 MiB 时记录告警；MUST NOT
  修改宿主 sysctl。告警不影响 listener activation。
- Inputs：节点内核参数。
- Outputs：运维能看到吞吐风险；`xp-ops` 不产生全局副作用。

### 出站

#### REQ-HY2-100

- `--outbound-config` MUST 支持 `protocol: hysteria2`，字段与 VLESS 出站保持同一形状：
  `listen`、`remote`（代理服务器 `SocketAddr`）、`destination_host`、`destination_port`、
  `server_name`、`auth`、`pin_sha256`/`insecure`、`obfs`、`bandwidth`、`ports`、
  `hop_interval_secs`。
- Inputs：出站配置。
- Outputs：本地 TCP listener 把每个连接转发到固定 `destination_host:destination_port`；一个
  QUIC 连接复用多个 stream。

#### REQ-HY2-101

- 出站 MUST 只支持 TCP 固定目标转发，与 VLESS 出站一致；不实现 SOCKS5、UDP associate 或
  透明代理。
- Inputs：本地 TCP 连接。
- Outputs：目标 TCP 字节流。

#### REQ-HY2-102

- 出站 MUST 支持系统 CA 校验、`pin_sha256` 与显式 `insecure` 三种模式；默认系统 CA。
- Inputs：出站配置。
- Outputs：证书错误默认失败；pin 不匹配失败；`insecure` 需显式开启。

### 探测

#### REQ-HY2-110

- `endpoint_probe` MUST 对 Hysteria2 使用 native client，不再 spawn Xray 子进程；探测用户、
  目标、超时与并发上限沿用现有契约。
- Inputs：探测任务。
- Outputs：与 VLESS/SS2022 相同形状的样本与 `config_hash`。

### 订阅

#### REQ-HY2-120

- raw URI MUST 使用官方格式：`hysteria2://<auth>@<host>:<port>`，auth 为 `user:pass`，端口支持
  `,` 列表与 `-` 范围，查询参数含 `sni`；Salamander 开启时含 `obfs`/`obfs-password`，关闭时省略；
  managed 模式省略 `pinSHA256`，self_signed 模式必须携带。
- Inputs：端点、节点、用户、派生凭据。
- Outputs：官方客户端可直接导入。

#### REQ-HY2-121

- Mihomo 输出 MUST 使用 `type: hysteria2`、`password: "user:pass"`、`sni`、
  `skip-cert-verify: false`；Salamander 开启时写 `obfs`/`obfs-password`，self_signed 时写
  `fingerprint`，配置范围时写 `ports`/`hop-interval`，Brutal 时写 `up`/`down`。
- Inputs：同一上下文。
- Outputs：真实订阅产物可完成 TCP 与 UDP 往返。

#### REQ-HY2-122

- 带宽映射 MUST 为：客户端 `up` = 服务端 `down_mbps`，客户端 `down` = 服务端 `up_mbps`；
  BBR 模式 MUST 省略 `up`/`down`。
- Inputs：端点带宽。
- Outputs：Mihomo 与官方客户端得到一致方向。

### 安全与资源

#### REQ-HY2-130

- 服务端 dialer MUST 默认拒绝 loopback、link-local、multicast 与 unspecified 目标；私网按节点本地
  `XP_HY2_ALLOWED_PRIVATE_CIDRS` 白名单放行，裸 IP 规范化为 `/32` 或 `/128`。
- Inputs：客户端目标地址。
- Outputs：云元数据与节点自身 API 不可被普通用户触达；策略状态不进入 Raft。

#### REQ-HY2-131

- 每 listener MUST 有界：QUIC 连接 512、每连接 incoming stream 256、UDP session 1024、
  UDP idle 60 秒、分片重组缓存有界。
- Inputs：并发连接与异常包。
- Outputs：超限拒绝或淘汰最旧，不无限增长。

#### REQ-HY2-132

- QUIC 窗口 MUST 固定为 stream 1 MiB、connection 4 MiB（init 与 max 相同），idle 30 秒；
  不得沿用官方 8/20 MiB 默认。
- Inputs：节点 64 MiB 预算。
- Outputs：128 MiB/no-swap 资源证据通过。

#### REQ-HY2-133

- 证书私钥文件 MUST 为 `0640 xp:xp-proxy`，目录 MUST 为 `2770 xp-proxy:xp-proxy`；快照与状态
  文件不得包含私钥明文。
- Inputs：证书落盘。
- Outputs：`xp-proxy` 可读、其他用户不可读。

### 文档

#### REQ-HY2-140

- 交付 MUST 同步 `AGENTS.md`、`docs/ops/README.md`、
  `docs/specs/native-vless-xhttp-proxy/COMPATIBILITY.md` 与 `GLOSSARY.md`。
- Inputs：本主题变更。
- Outputs：部署真值、兼容矩阵与术语一致。

### 验收与互操作

#### REQ-HY2-150

- 验收 MUST 覆盖三层：L1 协议级（Rust 客户端/服务端向量、畸形、重放、错误凭据）；L2 真实互连
  （官方、sing-box、Mihomo、shoes、rsteria2）；L3 全栈（`xp` 发布真实快照、流量计数、配额封禁、
  generation 关闭连接、端口跳跃）。
- Inputs：固定基线资产与脚本。
- Outputs：每层可复现断言；任一层缺失即未完成。

#### REQ-HY2-151

- 互操作 MUST 至少覆盖六向：官方 client→我们 server、我们 client→官方 server、sing-box
  client→我们 server、Mihomo 真实订阅→我们 server、shoes client→我们 server、rsteria2
  client→我们 server。
- Inputs：锁定版本。
- Outputs：每向覆盖 TCP、UDP、Salamander、BBR/Brutal 中适用的组合；仅自研互连不算证据。

#### REQ-HY2-152

- 基线 MUST 锁定官方 `app/v2.14.0`、sing-box `v1.14.8`、Mihomo `v1.19.29`（沿用本仓库既有
  基线）、`shoes 0.3.8`、`rsteria2 0.1.1`。未锁定版本不得替代证据。
- Inputs：CI 与本地 harness。
- Outputs：结果与版本、平台、checksum 绑定。

## Compatibility and Acceptance

```text
官方 hysteria client  -> xp-proxy Hysteria2 listener   (主验收方向)
xp-proxy outbound     -> 官方 hysteria server          (参考实现作为服务端)
sing-box client       -> xp-proxy Hysteria2 listener
Mihomo 订阅产物        -> xp-proxy Hysteria2 listener
shoes client          -> xp-proxy Hysteria2 listener
rsteria2 client       -> xp-proxy Hysteria2 listener
```

L1 用 `rsteria2`/`shoes` 作为 dev-dependency 客户端/服务端做协议向量；L2 用锁定二进制；L3 用
`xp` 真实快照与真实流量。

## Verification

- **VER-HY2-001** covers REQ-HY2-001..005. Method：QUIC/H3 握手、TCP 大包与半关闭、UDP 往返与
  分片、非法地址。Pass：双向字节一致，畸形输入被拒。
- **VER-HY2-010** covers REQ-HY2-010..017. Method：v3/v4 双向拒绝、快照字段校验、generation
  替换与连接关闭、TCP/UDP 同号端口、原地换状态。Pass：无跨版本误读，移除身份后旧连接被关闭，
  未受影响连接不中断，同号端口共存。
- **VER-HY2-020** covers REQ-HY2-020..023. Method：托管证书续期、自签 pin、SNI 不匹配、Ed25519
  负例。Pass：续期不中断，pin 稳定，错误 SNI 被拒。
- **VER-HY2-030** covers REQ-HY2-030..032. Method：派生向量、非成员、错误密码、枚举差异。
  Pass：fail-closed 且响应不可区分。
- **VER-HY2-040** covers REQ-HY2-040..041. Method：Salamander 开/关、错误密码。Pass：开时仅
  Hysteria2 客户端可连，关时标准 H3 可探测。
- **VER-HY2-050** covers REQ-HY2-050..053. Method：BBR 吞吐、Brutal 速率误差、丢包补偿。
  Pass：BBR 在丢包链路不退化到 CUBIC 水平；Brutal 误差在 ±15% 内。
- **VER-HY2-060** covers REQ-HY2-060..065. Method：范围校验、nftables 规则、缺 capability、
  崩溃残留、客户端跳跃、范围重叠。Pass：范围内任意端口可达，停止后无残留，重叠被拒。
- **VER-HY2-070** covers REQ-HY2-070..071. Method：未认证 H3 请求、canary 开/关、file/string
  覆盖。Pass：响应与配置一致，无代理特征。
- **VER-HY2-080** covers REQ-HY2-080..083. Method：真实流量计数、封禁、周期滚动、IP usage。
  Pass：归属正确，封禁即时，IP 状态为 unavailable。
- **VER-HY2-090** covers REQ-HY2-090..097. Method：能力矩阵、切换拦截、成对升级/回滚、容器、
  unit capability、PATCH 与 UI 门控。Pass：不满足能力时创建失败；切换被拒；只对目标可读取的持久状态完成成对回退。
- **VER-HY2-100** covers REQ-HY2-100..102. Method：出站到官方 server、pin/insecure 负例。
  Pass：TCP 往返成功，证书策略生效。
- **VER-HY2-110** covers REQ-HY2-110. Method：探测 Hysteria2 端点。Pass：样本 ok，无 Xray 子进程。
- **VER-HY2-120** covers REQ-HY2-120..122. Method：raw/Clash/Mihomo 产物对比。Pass：字段与方向
  正确，Mihomo 可连。
- **VER-HY2-130** covers REQ-HY2-130..133、098. Method：loopback/私网目标、连接/流/session 上限、
  sysctl 低值告警、128 MiB 资源运行。Pass：策略生效，内存不超预算，告警不阻断 activation。
- **VER-HY2-140** covers REQ-HY2-140. Method：文档同步检查。Pass：四份文档均更新。
- **VER-HY2-150** covers REQ-HY2-150..152. Method：六向矩阵与三层证据。Pass：全部方向通过，
  版本与 checksum 绑定。

## Acceptance Criteria

- **AC-1 可服务入站**：native 节点上的 Hysteria2 端点可由官方客户端完成 TCP 与 UDP 往返。
- **AC-2 可服务出站**：`xp-proxy --outbound-config` 可经官方服务端完成 TCP 转发。
- **AC-3 认证正确**：错误密码、非成员、未知用户均被 masquerade 吸收，无差异响应。
- **AC-4 归属一致**：流量落到 `(user_id, endpoint_id)`，封禁后新连接被拒且旧连接被关闭。
- **AC-5 混淆与拥塞**：Salamander 默认可用；BBR 默认；Brutal 在配置带宽时达到目标速率。
- **AC-6 跳跃可用**：范围内端口均可到达同一 listener，停止后规则清理。
- **AC-7 证书双模**：managed 无 pin 可连，self_signed 仅 pin 可连。
- **AC-8 版本边界**：v3 与 v4 互不接受；持久状态兼容时完成成对升级与回退。
- **AC-9 容器边界**：容器节点不能创建 Hysteria2 端点。
- **AC-10 资源**：单节点多连接下内存与 FD 有界，64 MiB 预算内。

## Risks

- QUIC 栈与 H3 依赖较新，`h3 0.0.8`/`h3-quinn 0.0.10` 的 API 可能随 quinn 升级漂移。缓解：锁定
  版本，协议层封装在 `xp-proxy-core`，不让 h3 类型泄漏到控制面。
- Rust `h3` 没有 quic-go 的 `StreamHijacker`，而 Hysteria2 依赖“首帧 0x401 劫持”区分代理流。
  缓解：在 `h3::quic::Connection` 上做 peek/回放适配器，或实现最小 H3 驱动；先用 L1 向量锁定
  分流行为，再谈性能。
- quinn 的 BBR 与官方 quic-go fork 的 BBR 不是逐字节同一实现。缓解：以吞吐/丢包行为验收，不要求
  算法级一致；必要时用 `BbrConfig` 调参。
- Brutal 是固定速率控制器，配置高于真实链路会抖动。缓解：默认 BBR，Brutal 只在显式带宽时启用，
  文档说明风险。
- quinn 的 pacer 基于窗口/RTT，不读取 `ControllerMetrics.pacing_rate`；BBR 与 Brutal 的实际速率
  精度受限。缓解：验收量化误差，必要时向上游提交 pacer 接口，不用“算法正确”代替吞吐证据。
- `CAP_NET_ADMIN` 扩大数据面权限。缓解：只操作固定表名，规则内容由快照派生，启动先清理。
- 自签 pin 与 sing-box 稳定版不兼容（只有 SPKI）。缓解：v1 不输出 sing-box；文档说明。
- UDP 被整体封锁时 Hysteria2 不可用。缓解：文档明确，不承诺穿透。
- 证书文件跨用户共享可能泄露私钥。缓解：`0640 xp:xp-proxy`，目录 `2770 xp-proxy:xp-proxy`，不放 `/tmp`。
- managed 证书续期失败最终会让握手失败。缓解：`Status` 暴露最早 `not_after`，到期前告警；
  canary 已有 30 天续期窗口。
- nftables redirect 依赖 `nf_nat`/`nft_redir` 内核模块。缓解：activation 前 `nft check`，缺失时
  以 `hysteria2_hop_unavailable` 失败。

## References

- 官方协议：`https://v2.hysteria.network/docs/developers/Protocol/`
- 官方 URI：`https://v2.hysteria.network/docs/developers/URI-Scheme/`
- 官方服务端配置：`https://v2.hysteria.network/docs/advanced/Full-Server-Config/`
- 官方客户端配置：`https://v2.hysteria.network/docs/advanced/Full-Client-Config/`
- `crates/xp-proxy-core/src/control.rs`：当前 v3 快照与控制协议。
- `crates/xp-proxy/src/main.rs`：当前 listener staging 与 dispatch。
- `src/native_proxy_supervisor.rs`：当前快照构建与能力探针。
- `src/endpoint_probe.rs`：当前 Xray 子进程探测。
- `docs/specs/native-ss2022-proxy/SPEC.md`：native 数据面生命周期与自检合同。
