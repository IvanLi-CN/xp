# Rust 原生 Hysteria2 数据面（xp-proxy）

> 本文是当前有效的主题合同。实现覆盖、交付状态与 rollout 事实见 [IMPLEMENTATION.md](./IMPLEMENTATION.md)，主题生命周期与兼容性记录见 [HISTORY.md](./HISTORY.md)。

## Related ADRs

- [ADR 0031：Rust 原生 VLESS XHTTP 数据面](../../adr/0031-native-vless-xhttp-data-plane.md)
- [ADR 0035：xp-proxy 独占节点入口 runtime](../../adr/0035-xp-proxy-exclusive-node-runtime.md)
- [ADR 0042：在 xp-proxy 内实现 Shadowsocks 2022](../../adr/0042-native-ss2022-in-xp-proxy.md)
- [ADR 0045：在 xp-proxy 内实现 Hysteria2](../../adr/0045-native-hysteria2-in-xp-proxy.md)

## Context and Scope

Hysteria2 是 QUIC/UDP 代理协议，官方实现为 Go（`HyNetworks/hysteria`，当前 `app/v2.14.0`），Rust 生态只有不完整的社区实现。XP 的 native 数据面 `xp-proxy` 服务 VLESS XHTTP、SS2022 和 Hysteria2；本主题覆盖 Hysteria2 **入站**与**出站**，不覆盖 Mesh。

- In scope：Hysteria2 服务端 listener；`xp-proxy --outbound-config` 的 Hysteria2 固定目标出站；QUIC v1 + HTTP/3 认证；`userpass` 多用户；TCP stream 与 UDP datagram relay；TLS 托管/自签；Salamander 混淆；BBR 与 Brutal；masquerade；端口跳跃；按 `(user_id, endpoint_id)` 的 fail-closed 授权、流量归属与配额封禁；control protocol v4；订阅渲染；native 探测；互操作验收。
- Out of scope：Mesh 走 Hysteria2；容器 native runtime；通用 SOCKS5 出站；Gecko、ECH、realm/P2P、mimic、speedTest、ACL/sniff/outbounds；managed-default Hysteria2 端点；把 runtime 选择写入 Raft。

## Terms and Interfaces

- **Hysteria2 Endpoint**：`EndpointKind::Hysteria2` 的端点，通过 QUIC/UDP 提供服务，可配置 UDP 端口范围。
- **Hysteria2 Auth Identity**：由 `user_id` 与 `credential_epoch` 派生的 `user:password`，只在该端点的 **Membership** 内有效。
- **Hysteria2 Port Range**：客户端可跳跃的 UDP 端口区间；服务端直接绑定范围内的 UDP 端口，每个端口都由该端点的 listener 处理。
- **Hysteria2 Masquerade**：未通过认证的 HTTP/3 请求得到的普通网站响应，默认反代 **VLESS HTTPS Canary**，不可用时返回 404。
- **Hysteria2 Certificate Mode**：`managed`（复用 canary 证书）或 `self_signed`（由订阅证书 pin 验证的端点证书）；self-signed 私钥只保留在目标节点的本地证书文件中，不进入端点元数据、Proxy Snapshot、Status 或订阅字段。
- **Hysteria2 Outbound**：`xp-proxy` 以客户端身份把本地固定目标转发到远端 Hysteria2 服务端。
- Interface：`crates/xp-proxy-core/src/hysteria2/`（server 与 client 共享认证、帧、地址、混淆、拥塞控制器）；`crates/xp-proxy/src/hysteria2_listener.rs`、`hysteria2_h3.rs` 与 `outbound.rs`；`CONTROL_PROTOCOL_VERSION = 4` 的 `ListenerSnapshot::Hysteria2`；`xp-proxy --snapshot` 与 `--validate-snapshot` 作为协议级验证入口。

## Goals and Non-goals

### Goals

- 让 native runtime 节点上的 Hysteria2 端点成为真实可服务的入口，并让 `xp-proxy` 能作为 Hysteria2 客户端出站。
- 对外部互操作证据明确记录版本、peer 方向、TCP/UDP 等 transport 覆盖范围，不把单向结果外推为双向兼容。
- 复用既有 membership 授权、流量计数与配额封禁，不新增第二套计数。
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

- `xp-proxy` MUST 实现 QUIC v1（RFC 9000）、TLS 1.3（RFC 9001）、HTTP/3（RFC 9114）与 Unreliable Datagram Extension（RFC 9221），ALPN 固定 `h3`。
- Inputs：客户端 QUIC 连接。
- Outputs：认证、TCP stream relay、UDP datagram relay 在同一 QUIC 连接上工作。

#### REQ-HY2-002

- 认证 MUST 使用 HTTP/3 `POST https://hysteria/auth`（`:authority` 为 `hysteria`，`:path` 为 `/auth`），请求头 `Hysteria-Auth`、`Hysteria-CC-RX`（bytes/sec）、`Hysteria-Padding`；成功响应状态 `233`，并返回 `Hysteria-UDP: true`、`Hysteria-CC-RX`（bytes/sec 或 `auto`）、`Hysteria-Padding`。
- Inputs：客户端认证请求与端点配置。
- Outputs：成功时建立可代理连接；失败时 MUST 走 masquerade，不得返回可区分的错误状态。

#### REQ-HY2-003

- TCP relay MUST 使用双向 QUIC stream：首帧 `0x401`、varint 地址长度、`host:port`、varint padding 长度与随机 padding；服务端回 `0x00` 成功或 `0x01` 失败，后跟 varint 消息长度与消息。
- Inputs：客户端 stream 与目标地址。
- Outputs：认证、目标解析、连接建立与双向字节流；地址、消息、padding 上限分别为 2048/2048/4096 字节。

#### REQ-HY2-004

- UDP relay MUST 使用 QUIC datagram：`u32` session id、`u16` packet id、`u8` fragment id、`u8` fragment count、varint 地址长度、地址、payload；单 datagram 上限 1200 字节，单 UDP payload 上限 4096 字节，超限必须分片并在收端重组。
- Inputs：客户端 datagram。
- Outputs：目标 UDP 往返；缺片、超时或畸形包被丢弃，不阻塞其他 session。

#### REQ-HY2-005

- 地址 MUST 支持 `host:port` 与 `[v6]:port`；域名解析 MUST 有 5 秒上限并使用既有 `dial.rs` 的多地址错峰拨号。
- Inputs：任意客户端目标地址。
- Outputs：合法地址得到连接；非法、超长或无法解析的地址返回失败帧或静默丢弃 UDP 包。

#### REQ-HY2-006

- 同一 QUIC 连接上的 H3 请求流与代理流 MUST 按首帧类型分流：`0x401` 进入 TCP relay，其余进入 H3 认证/masquerade；不得让两个 accept 循环竞争同一批双向流。
- Inputs：客户端打开的双向流。
- Outputs：认证、masquerade 与 TCP relay 在同一连接上互不误判。

### 快照与控制协议

#### REQ-HY2-010

- `CONTROL_PROTOCOL_VERSION` MUST 升到 4，`ListenerSnapshot` MUST 增加 `hysteria2` 分支；v3 与 v4 互不接受对方快照或状态响应。
- Inputs：v4 快照或 v3 快照。
- Outputs：同版本按分支校验；异版本整个 Prepare/Activate 失败，不降级。

#### REQ-HY2-011

- `hysteria2` listener MUST 表达 `bind`、`endpoint_id`、`cert_path`、`key_path`、`cert_pin_sha256`（仅自签）、`obfs`、`bandwidth`、`congestion`、`masquerade`、`hop_range`、`udp_enabled` 与 QUIC 调优参数；MUST NOT 表达 REALITY、XMUX、fallback 或 SS PSK。
- Inputs：本地节点端点与 membership 集合。
- Outputs：`xp-proxy` 只凭快照即可绑定并服务，不读取 Raft 或 Web 状态。

#### REQ-HY2-012

- 快照 MUST 以全局 `users[]` 携带 `hysteria2_password`，仅被 Hysteria2 listener 引用的用户必须有密码；`Status` MUST NOT 返回密码、私钥或完整快照。
- Inputs：端点 membership 与派生凭据。
- Outputs：缺密码的快照校验失败；状态只暴露当前声明的 capability 与统计字段。

#### REQ-HY2-013

- generation MUST 表示整份快照替换。每次 activation 都停止旧 listener，再绑定并自检候选 listener；已建立的 Hysteria2 QUIC 连接会随旧 listener 停止而中断，新连接使用成功提交的 generation。
- Inputs：新快照与当前 listener generation。
- Outputs：activation 成功后按新快照授权；候选失败时停止候选并尝试恢复先前快照。

#### REQ-HY2-014

- 有成员的 Hysteria2 listener MUST 在 activation 时运行 authenticated TCP 与 UDP loopback echo self-test；无成员 listener 只绑定并通过现有 `self_test_skipped` 字段报告。
- Inputs：当前 generation。
- Outputs：自检成功后 generation 才能提交；失败时停止候选并尝试恢复先前 generation。

#### REQ-HY2-015

- 快照校验 MUST 拒绝：不可解析的 bind、缺失或不可读的证书路径、非 64 hex 的 pin、`congestion=brutal` 缺失或零带宽、`congestion=bbr` 携带带宽、self-signed 缺 pin、managed 携带 pin、非法 hop range、重复 endpoint_id、重复 membership，以及引用了未发布端点或用户的 membership。
- Inputs：任意快照。
- Outputs：声明式错误；不得绑定端口后才失败。

#### REQ-HY2-016

- Hysteria2 listener MUST 只绑 UDP；staging MUST NOT 为它创建 TCP socket。listener transport/socket identity MUST distinguish TCP from UDP so equal numeric TCP and UDP ports can coexist.
- Inputs：混合协议快照。
- Outputs：TCP 端点与 Hysteria2 端点可使用同一端口号；两个 UDP listener 仍互斥。

#### REQ-HY2-017

- Hysteria2 listener MUST 按整份快照生命周期停止并重新绑定；同一 bind 的 generation 替换也会中断该 listener 的既有 QUIC 连接。候选 listener MUST 完成绑定与 activation self-test 后才可提交。
- Inputs：新 generation 与既有 listener。
- Outputs：成功替换后按新快照授权；候选失败时停止候选并尝试恢复旧快照。

### TLS 与证书

#### REQ-HY2-020

- `managed` 模式 MUST 复用 **VLESS HTTPS Canary** 的证书。`xp` 负责 ACME 续期，并把 `cert.pem`/`key.pem` 复制到 `/var/lib/xp-hysteria2-tls/<endpoint_id>/`；目录 `2750 xp:xp-proxy`，文件 `0640 xp:xp-proxy`。`xp` 作为所有者写入，`xp-proxy` 以组权限读取；proxy 私有状态目录不共享。
- Inputs：canary 证书与端点。
- Outputs：`xp-proxy` 可按路径读取；每次握手重新读取文件，使续期后新握手使用新证书。

#### REQ-HY2-021

- `self_signed` 模式 MUST 使用端点证书并以整张 DER 证书的 SHA-256 小写 hex 作为 pin；私钥仅保存在目标节点本地证书文件中，不进入 endpoint metadata、Proxy Snapshot、Status 或订阅。
- 证书 MUST 由拥有该端点的节点生成：leader 通过签名内部请求让目标节点用其本地密钥为自身 `access_host` 签名，只回传证书与 pin；私钥只写入目标节点数据目录，不经过 Raft 或管理 API。
- Inputs：端点创建。
- Outputs：证书与私钥写入 `/var/lib/xp-hysteria2-tls/<endpoint_id>/` 下的本地文件；pin 写入 endpoint metadata 并进入订阅。

#### REQ-HY2-022

- 服务端 MUST 使用 `dns-san` 语义校验 SNI；证书 MUST 在每次握手重新读取，使托管证书续期无需重启。证书 MUST NOT 使用 Ed25519，因为官方客户端默认 Chrome parroting 不宣告 Ed25519。
- Inputs：客户端 SNI 与证书文件。
- Outputs：SNI 不匹配或证书不可读时握手失败；续期后新握手使用新证书。

#### REQ-HY2-023

- managed 模式 MUST NOT 在订阅写 pin；self_signed 模式 MUST 在订阅写整证书 pin，并保持 `skip-cert-verify: false` / `insecure: 0`。
- Inputs：端点 metadata 与订阅渲染。
- Outputs：托管模式走公共 CA 校验；自签模式走 pin 校验。

### 认证与授权

#### REQ-HY2-030

- 用户密码 MUST 由 `HMAC-SHA256(cluster_ca_key, "xp:v1:cred:hysteria2:{user_id}:{epoch}")` 派生，base64url 无 padding；用户名 MUST 为小写 `user_id`。
- Inputs：集群 CA、用户、epoch。
- Outputs：同一用户在所有 Hysteria2 端点使用同一密码；`credential_epoch` 轮换后旧密码失效。

#### REQ-HY2-031

- 认证 MUST fail-closed 按端点 membership：密码正确但用户不是该端点成员时 MUST 拒绝；不得退化为节点级用户列表。
- Inputs：认证字符串、listener 的 `endpoint_id`、快照 memberships。
- Outputs：成员建立会话并归属该 membership；非成员静默拒绝且不产生计数。

#### REQ-HY2-032

- 认证失败、未知用户、错误密码与探测性请求 MUST 得到与 masquerade 一致的响应；日志按每 listener 1 秒节流。
- Inputs：错误凭据或随机 HTTP/3 请求。
- Outputs：无可用于枚举用户的差异响应。

### 混淆

#### REQ-HY2-040

- Salamander MUST 实现为 `key = BLAKE2b-256(password)`、`[8 字节随机 salt][payload XOR BLAKE2b-256(key ‖ salt)]`，按 QUIC packet 逐包处理；密码错误表现为超时而不是认证错误。
- Inputs：任意 QUIC 包。
- Outputs：密码一致时正常解析；不一致时连接无法建立。

#### REQ-HY2-041

- Salamander MUST 默认开启，密码由服务端生成并存入 endpoint metadata；端点可显式关闭。
- Inputs：创建/修改请求。
- Outputs：默认订阅携带 `obfs: salamander` 与 `obfs-password`；关闭时不携带。

### 拥塞与带宽

#### REQ-HY2-050

- BBR MUST 为默认拥塞控制，使用 `quinn::congestion::BbrConfig`（`quinn-proto 0.11.15` 已内置 BBR v1）；profile 固定 `standard`。
- Inputs：未配置 `bandwidth` 的端点。
- Outputs：认证响应 `Hysteria-CC-RX: auto`，客户端自行选择控制器。

#### REQ-HY2-051

- `bandwidth.up_mbps`/`down_mbps` 存在时 MUST 切换为 Brutal：服务端发送方向按 `min(server.up, client.down)`，接收方向按 `min(server.down, client.up)`；丢包补偿默认开启。
- quinn 每个 endpoint 只有一个 congestion controller factory，服务端发送方向 MUST 使用端点配置的 `up_mbps`；客户端 `Hysteria-CC-RX` 作为协商信息返回，不作为每连接发送上限。
- Inputs：端点带宽与客户端 `Hysteria-CC-RX`。
- Outputs：认证响应返回服务端接收速率（bytes/sec），客户端按该值发送。

#### REQ-HY2-052

- Brutal MUST 以自定义 `quinn_proto::congestion::Controller` 实现，固定速率、按 RTT 与丢包补偿调整窗口；不得用“把 CUBIC 窗口钉死”冒充。
- Inputs：ACK、丢包、RTT、MTU 事件。
- Outputs：固定速率窗口近似；quinn 的 pacer 不消费 controller pacing rate，因此不承诺官方 Brutal 的精确逐包速率。

#### REQ-HY2-053

- 出站客户端 MUST 默认 BBR；配置 `bandwidth` 时切换 Brutal，并在认证请求里发送自己的接收速率。
- Inputs：出站配置。
- Outputs：与服务端方向语义对称。

### 端口跳跃

#### REQ-HY2-060

- 端点 metadata MAY 声明 `ports: {start, end}`；`endpoint.port` 是初始监听端口，范围与它一起由 `xp-proxy` 绑定。
- Inputs：创建/修改请求。
- Outputs：范围 `1024..=65535`、长度 `1..=128`、不得与同节点其他 Hysteria2 范围重叠。

#### REQ-HY2-061

- `xp-proxy` MUST 直接绑定范围内每个 UDP 端口；不依赖 `CAP_NET_ADMIN`、nftables 或主机 redirect。监听端口若也在范围内只绑定一次。
- Inputs：generation 中的 hop range。
- Outputs：范围内每个端口都由同一 listener 语义处理；绑定范围内端口是 generation activation 的一部分。

#### REQ-HY2-062

- 任一范围端口绑定失败时，候选 activation MUST 失败并尝试恢复旧 generation；不得静默退化为单端口。
- Inputs：端口冲突或资源不足。
- Outputs：绑定失败使候选不可提交，操作员可排除冲突后重试。

#### REQ-HY2-063

- 停止或 generation 替换 MUST 关闭范围内所有 QUIC endpoint 并释放 UDP 端口。
- Inputs：Stop、崩溃重启、generation 切换。
- Outputs：不残留监听 socket；进程崩溃由内核回收。

#### REQ-HY2-064

- 客户端 MUST 在 `hop_interval`（默认 30 秒，最小 5 秒）后切换到范围内随机端口；范围内任意端口到达的报文 MUST 由对应 listener 处理，且不打断已建立连接。
- 端口跳跃只影响新建 QUIC 连接；已建立连接继续使用原端口，不做 QUIC connection migration。
- Inputs：订阅或出站配置中的范围与间隔。
- Outputs：跳跃不打断已建立连接。

#### REQ-HY2-065

- 节点内端口唯一性 MUST 按 `(transport, port)` 判定：一个 Hysteria2 UDP 端口可以与一个 TCP 端点同号，但两个 UDP 端点不得同号；hop range 之间不得重叠。
- Inputs：端点创建/修改。
- Outputs：冲突返回 409；合法共享端口不报错。

### Masquerade

#### REQ-HY2-070

- 未配置 masquerade 时 MUST 返回 404；显式 `proxy` 模式 MUST 反代配置的 URL 并返回其状态与响应体，响应体上限 2 MiB。
- Inputs：未认证 HTTP/3 请求。
- Outputs：普通网站响应，不泄露代理特征。

#### REQ-HY2-071

- 端点 MAY 覆盖为 `file`、`string` 或 `not_found`；`string.status` MUST NOT 为 233。
- Inputs：端点 metadata。
- Outputs：按配置返回静态文件、固定响应或 404。

### 流量与配额

#### REQ-HY2-080

- 会话 MUST 以认证身份写入既有 `MembershipTrafficRegistry`，按 `(user_id, endpoint_id)` 归属；`tx`（客户端上传）计 uplink，`rx`（客户端下载）计 downlink。
- Inputs：已认证连接的上下行字节。
- Outputs：`traffic_stats_v1` 采样与配额判定与 VLESS/SS2022 同等可用。

#### REQ-HY2-081

- 激活自检 MUST 用第一个授权 membership 完成 loopback TCP echo 与 UDP echo；自检流量 MUST 不计入任何 membership；自检失败 MUST 使整次 activation 失败并尝试恢复旧快照。
- Inputs：已绑定端口与授权用户。
- Outputs：自检通过才 active；无 membership 时只做 bind 校验并记录跳过。

#### REQ-HY2-082

- **Quota Ban** 的唯一表达 MUST 是从快照的 `memberships` 与 `users[]` 省略该 membership；数据面 MUST 在认证时校验 membership 集合；旧连接在 listener stop 时会被关闭。
- Inputs：quota worker 的封禁集合。
- Outputs：封禁在下一次 activation 生效，不依赖 Xray。

#### REQ-HY2-083

- Online IP usage 仍是 Xray 专属；native Hysteria2 MUST 报告 `online_stats_unavailable=true`，不得写入零 IP 分钟。
- Inputs：quota tick。
- Outputs：与 SS2022 native 行为一致。

### 归属、切换与部署

#### REQ-HY2-090

- `EndpointKind::Hysteria2` MUST 只由 native 数据面拥有；serde 名为 `hysteria2`，tag 前缀 `hysteria2-`。`is_native_endpoint` 恒真，`serves_native_endpoint` 只在本地 runtime 为 `xp-proxy` 且 native 启用时为真。
- Inputs：端点 kind 与本地 runtime。
- Outputs：Xray reconcile 不尝试为该端点建 inbound；native reconcile 构建 listener。

#### REQ-HY2-091

- 创建 Hysteria2 端点 MUST 要求所有 voter 声明 `admin.endpoint-hysteria2`，防止旧 `xp` 在 Raft apply 时无法反序列化新的 `EndpointKind`。Hysteria2 是 native-only；容器或 Xray runtime 不会服务此端点。
- Inputs：创建请求与集群 voter capability。
- Outputs：任一 voter 不满足 capability 时返回冲突错误，不写入 Raft。

#### REQ-HY2-092

- `xp-ops runtime switch --to xray` 与解析后目标 runtime 为 xray 的 `xp-ops deploy` MUST 在停止任何服务前检查本地持久化期望端点状态；Hysteria2 端点存在时以 `hysteria2_endpoints_present` 失败，不提供强制跳过；状态不可读时以 `hysteria2_endpoint_state_unreadable` 失败。
- Inputs：本地持久化期望端点状态。
- Outputs：runtime 状态不变；删除 Hysteria2 端点后才能切换。

#### REQ-HY2-093

- `xp` 与 `xp-proxy` MUST 作为同版本对替换与回滚；`xp-ops upgrade` 继续用目标 `xp-ops` 校验 control protocol，v3↔v4 不匹配时以 `pair_cutover_required` 失败。
- 本地状态迁移完成后，若升级前 `xp` 早于 `local_storage_meta_text.min_rollback_version`，
  local-state rollback gate MUST 阻止恢复旧 `xp` 与旧 `xp-proxy`，保留目标二进制与事务
  backup 并停止 `xp` 供人工恢复。
- Inputs：升级/回滚。
- 回退到 v3 之前，当前状态、持久 Raft 快照和 WAL MUST 不再编码 Hysteria2 端点或自动分配类型。检测到残留或无法读取时，已安装的驱动 MUST 在变更服务前失败，不交给旧驱动。
- 节点本地签名的回退准备操作默认只读；显式确认后，仅通过运行中的 Raft 生成快照并清理其覆盖的日志。集群须先删除所有 Hysteria2 端点，并冻结相关写入直至切换完成。
- Outputs：混合版本对不激活新快照。未就绪时返回 `hysteria2_downgrade_not_ready`。

#### REQ-HY2-094

- 容器节点 MUST NOT 广告 `ingress.hysteria2-v1`；容器上的 Hysteria2 端点创建被拒绝，因此不存在需要渲染的容器 Hysteria2 端点。
- Inputs：容器节点。
- Outputs：容器保持 Xray-only，不出现死链。

#### REQ-HY2-095

- Hysteria2 port hopping MUST NOT require `CAP_NET_ADMIN`, nftables, or a host redirect; `xp-proxy` binds each requested UDP port directly.
- Inputs：host-managed 部署。
- Outputs：a ranged listener binds each UDP port in its configured range.

#### REQ-HY2-096

- 端点 PATCH MUST 允许修改 `port`、`ports`、`obfs`、`bandwidth`、`masquerade` 与 `tls_mode`，继续使用 `UpsertEndpoint{expected}` CAS；`tls_mode` 变更 MUST 重新生成证书与 pin。
- Inputs：PATCH 请求与当前快照。
- Outputs：冲突返回 `EndpointChanged`；不允许的字段被拒绝。

#### REQ-HY2-097

- 管理 API 与 Web UI MUST 广告并门控 `admin.endpoint-hysteria2`；创建表单提供 kind、端口、可选范围、证书模式、混淆、带宽与 masquerade 字段，并在目标节点无 `ingress.hysteria2-v1` 时阻止提交。
- Inputs：管理员操作。
- Outputs：与 API 契约一致的 UI；不出现可提交但必然失败的路径。

#### REQ-HY2-098

- XP 与 `xp-ops` MUST NOT 修改宿主全局 sysctl；没有启动时 sysctl 低值检查或告警的合同。
- Inputs：节点内核参数。
- Outputs：节点 sysctl 状态不由 XP 或 `xp-ops` 改变。

### 出站

#### REQ-HY2-100

- `--outbound-config` MUST 支持 `protocol: hysteria2`，字段包括 `listen`、`remote`（代理服务器 `SocketAddr`）、`destination_host`、`destination_port`、`server_name`、`auth`、`pin_sha256`/`insecure`、`obfs`、`bandwidth`、`ports` 与 `hop_interval_secs`。
- Inputs：出站配置。
- Outputs：本地 TCP listener 把每个连接转发到固定 `destination_host:destination_port`；一个 QUIC 连接复用多个 stream。

#### REQ-HY2-101

- 出站 MUST 只支持 TCP 固定目标转发；不实现 SOCKS5、UDP associate 或透明代理。
- Inputs：本地 TCP 连接。
- Outputs：目标 TCP 字节流。

#### REQ-HY2-102

- 出站 MUST 支持系统 CA 校验、`pin_sha256` 与显式 `insecure` 三种模式；默认系统 CA。
- Inputs：出站配置。
- Outputs：证书错误默认失败；pin 不匹配失败；`insecure` 需显式开启。

### 探测

#### REQ-HY2-110

- `endpoint_probe` MUST 对 Hysteria2 使用 native client，不 spawn Xray 子进程。
- Inputs：探测任务。
- Outputs：与 VLESS/SS2022 相同形状的样本与 `config_hash`。

### 订阅

#### REQ-HY2-120

- raw URI MUST 使用官方格式：`hysteria2://<auth>@<host>:<port>`，auth 为 `user:pass`，端口支持 `,` 列表与 `-` 范围，查询参数含 `sni`；Salamander 开启时含 `obfs`/`obfs-password`，关闭时省略；managed 模式省略 `pinSHA256`，self_signed 模式携带证书 pin。
- Inputs：端点、节点、用户、派生凭据。
- Outputs：官方客户端可直接导入。

#### REQ-HY2-121

- Mihomo 输出 MUST 使用 `type: hysteria2`、`password: "user:pass"`、`sni`、`skip-cert-verify: false`；Salamander 开启时写 `obfs`/`obfs-password`，self_signed 时写 `fingerprint`，配置范围时写 `ports`/`hop-interval`，Brutal 时写 `up`/`down`。
- Inputs：同一上下文。
- Outputs：订阅产物可完成其实现支持的 transport 往返。

#### REQ-HY2-122

- 带宽映射 MUST 为：客户端 `up` = 服务端 `down_mbps`，客户端 `down` = 服务端 `up_mbps`；BBR 模式 MUST 省略 `up`/`down`。
- Inputs：端点带宽。
- Outputs：与 peer 客户端的带宽方向相符。

### 安全与资源

#### REQ-HY2-130

- 服务端 dialer MUST 默认拒绝 loopback、link-local、multicast 与 unspecified 目标；私网按节点本地 `XP_HY2_ALLOWED_PRIVATE_CIDRS` 白名单放行，裸 IP 规范化为 `/32` 或 `/128`。
- loopback 目标只在 listener 本身绑定 loopback，或请求来自激活自检身份时允许；自检流量不进入 membership 计数。
- Inputs：客户端目标地址。
- Outputs：云元数据与节点自身 API 不可被普通用户触达；策略状态不进入 Raft。

#### REQ-HY2-131

- 每 listener MUST 有界：QUIC 连接 512、每连接 incoming stream 256、UDP session 1024、UDP idle 60 秒、分片重组缓存有界。
- Inputs：并发连接与异常包。
- Outputs：超限拒绝或淘汰最旧，不无限增长。

#### REQ-HY2-132

- QUIC 窗口 MUST 固定为 stream 1 MiB、connection 4 MiB（init 与 max 相同），idle 30 秒；不得沿用官方 8/20 MiB 默认。
- Inputs：节点 64 MiB 预算。
- Outputs：128 MiB/no-swap resource evidence through the release gate.

#### REQ-HY2-133

- 证书私钥文件 MUST 为 `0640 xp:xp-proxy`，目录 MUST 为 `2750 xp:xp-proxy`；self-signed 私钥只保留在目标节点文件系统，不得进入端点 metadata、Proxy Snapshot、Status 或订阅。
- Inputs：证书落盘。
- Outputs：`xp-proxy` 可读、其他用户不可读。

### 文档

#### REQ-HY2-140

- 交付 MUST 同步 `AGENTS.md`、`docs/ops/README.md`、`docs/specs/native-vless-xhttp-proxy/COMPATIBILITY.md` 与 `GLOSSARY.md`。
- Inputs：本主题变更。
- Outputs：部署真值、兼容矩阵与术语一致。

### 验收与互操作

#### REQ-HY2-150

- 验收 MUST 覆盖协议级向量与错误输入、锁定 peer 的真实互连、以及 XP 发布真实快照后的流量计数与 quota ban。互操作证据 MUST 明确每个方向的 TCP/UDP 覆盖，不得以单向结果声称双向支持。
- Inputs：固定基线资产与脚本。
- Outputs：每层可复现断言；未覆盖的方向或 transport 不宣称兼容。

#### REQ-HY2-151

- Compatibility matrix MUST 分别记录官方 client→native listener、native client→official server、sing-box/Mihomo client→native listener、native client→shoes server、rsteria2 client→native listener 的方向与 transport。
- Inputs：锁定版本。
- Outputs：版本与真实运行结果绑定；peer 不支持或未被 fixture 覆盖的 transport 明确写明。

#### REQ-HY2-152

- 基线 MUST 锁定官方 `app/v2.14.0`、sing-box `v1.14.8`、Mihomo `v1.19.29`、`shoes 0.3.8`、`rsteria2 0.1.1`。未锁定版本不得替代证据。
- Inputs：CI 与本地 harness。
- Outputs：结果与版本、平台、checksum 绑定。

## Compatibility and Acceptance

```text
官方 Hysteria2 client -> xp-proxy listener: TCP, UDP, Salamander
native client -> official Hysteria2 server: TCP, UDP, Salamander
sing-box client -> xp-proxy listener: TCP only in current fixture
Mihomo client -> xp-proxy listener: TCP only in current fixture
native client -> shoes server: TCP and UDP
rsteria2 client -> xp-proxy listener: TCP only
```

L1 使用 Rust client/listener 协议向量；L2 使用锁定外部版本；L3 使用 XP 发布的真实 snapshot 与真实流量。

## Verification

- **VER-HY2-001** covers REQ-HY2-001..006. Method：QUIC/H3 握手、TCP 大包与半关闭、UDP 往返与分片、非法地址。Pass：双向字节一致，畸形输入被拒。
- **VER-HY2-010** covers REQ-HY2-010..017. Method：v3/v4 双向拒绝、快照字段校验、generation 替换、自检、TCP/UDP 同号端口与端口释放。Pass：无跨版本误读；候选成功时新 generation active，失败时停止候选并尝试恢复旧快照。
- **VER-HY2-020** covers REQ-HY2-020..023. Method：托管证书重载、自签 pin、SNI 不匹配、Ed25519 负例。Pass：新握手使用可用证书，pin 一致，错误 SNI 被拒。
- **VER-HY2-030** covers REQ-HY2-030..032. Method：派生向量、非成员、错误密码、枚举差异。Pass：fail-closed 且响应不可区分。
- **VER-HY2-040** covers REQ-HY2-040..041. Method：Salamander 开/关、错误密码。Pass：开时仅 Hysteria2 客户端可连，关时标准 H3 可探测。
- **VER-HY2-050** covers REQ-HY2-050..053. Method：BBR 默认与 Brutal 近似。Pass：记录控制器选择与可观察吞吐，不宣称未测的精确速率门禁。
- **VER-HY2-060** covers REQ-HY2-060..065. Method：范围校验、逐 UDP 端口绑定、冲突与恢复、客户端跳跃、范围重叠。Pass：端口都由 listener 直接绑定，失败候选不提交。
- **VER-HY2-070** covers REQ-HY2-070..071. Method：未认证 H3 请求、masquerade 配置。Pass：响应与配置一致，无代理特征。
- **VER-HY2-080** covers REQ-HY2-080..083. Method：真实流量计数、封禁、周期滚动、IP usage。Pass：归属正确，封禁在后续 generation 生效，IP 状态 unavailable。
- **VER-HY2-090** covers REQ-HY2-090..097. Method：voter capability gate、运行时守卫、成对升级/回滚、容器、PATCH 与 UI 门控。Pass：状态条件不满足时创建/切换被拒绝。
- **VER-HY2-100** covers REQ-HY2-100..102. Method：出站到官方 server、pin/insecure 负例。Pass：TCP 往返成功，证书策略生效。
- **VER-HY2-110** covers REQ-HY2-110. Method：探测 Hysteria2 端点。Pass：样本 ok，不 spawn Xray。
- **VER-HY2-120** covers REQ-HY2-120..122. Method：raw/Clash/Mihomo 产物与对应客户端验证。Pass：字段与带宽方向正确；只声明已实测 transport。
- **VER-HY2-130** covers REQ-HY2-130..133. Method：loopback/私网目标、连接/流/session 上限、128 MiB 资源运行与文件权限。Pass：安全策略生效，内存有界，self-signed key file-only。
- **VER-HY2-140** covers REQ-HY2-140. Method：文档同步检查。Pass：四份文档保持一致。
- **VER-HY2-150** covers REQ-HY2-150..152. Method：按方向记录三层证据。Pass：未覆盖方向明确标为未覆盖，运行结果与锁定版本/checksum 绑定。

## Acceptance Criteria

- **AC-1 可服务入站**：native 节点上的 Hysteria2 端点可由已验证客户端完成其支持的 TCP/UDP 往返。
- **AC-2 可服务出站**：`xp-proxy --outbound-config` 可经官方服务端完成固定目标 TCP 转发。
- **AC-3 认证正确**：错误密码、非成员、未知用户均被 masquerade 吸收，无差异响应。
- **AC-4 归属一致**：流量落到 `(user_id, endpoint_id)`；membership 从新快照移除后，后续 listener generation 不授权该身份。
- **AC-5 混淆与拥塞**：Salamander 可用；BBR 默认；Brutal 使用固定速率窗口近似。
- **AC-6 跳跃可用**：范围内各 UDP 端口由同一 listener 语义处理；停止后释放绑定。
- **AC-7 证书双模**：managed 走 CA 校验；self_signed 用订阅中的证书 pin 验证，本地私钥不外发。
- **AC-8 版本边界**：v3 与 v4 互不接受；持久状态兼容时完成成对升级与回退。
- **AC-9 容器边界**：容器节点不创建 Hysteria2 端点。
- **AC-10 资源**：单节点多连接下内存与 FD 有界，64 MiB 预算内。

## Risks

- QUIC 栈与 H3 依赖较新，`h3 0.0.8`/`h3-quinn 0.0.10` 的 API 可能随 quinn 升级漂移。缓解：锁定版本，协议层封装在 `xp-proxy-core`，不让 h3 类型泄漏到控制面。
- Rust `h3` 没有 quic-go 的 `StreamHijacker`，而 Hysteria2 依赖首帧 `0x401` 区分代理流。缓解：保留受 L1 向量锁定的 peek/replay 适配器。
- quinn 的 BBR 与官方 quic-go fork 的 BBR 不同；以行为 evidence 记录，不要求实现细节完全一致。
- Brutal 使用固定速率窗口近似；quinn pacer 不读取 controller pacing rate，所以不承诺官方逐包 pacing 精度。
- 自签证书 pin 与 sing-box 稳定版的验证行为不同；仅记录已验证的 client/server 方向，不从一方外推。
- UDP 被整体封锁时 Hysteria2 不可用；部署方须为监听及 hop range 放行防火墙规则。
- 证书私钥文件跨用户共享可能泄露私钥。缓解：`0640 xp:xp-proxy`、目录 `2750 xp:xp-proxy`，不放 `/tmp`。
- managed 证书续期失败最终会让后续握手失败；每次握手重读本地证书文件。

## References

- 官方协议：`https://v2.hysteria.network/docs/developers/Protocol/`
- 官方 URI：`https://v2.hysteria.network/docs/developers/URI-Scheme/`
- 官方服务端配置：`https://v2.hysteria.network/docs/advanced/Full-Server-Config/`
- 官方客户端配置：`https://v2.hysteria.network/docs/advanced/Full-Client-Config/`
- `crates/xp-proxy-core/src/control.rs`：当前 control protocol 与快照分支。
- `crates/xp-proxy/src/main.rs`：当前 listener staging 与 generation lifecycle。
- `src/native_proxy_supervisor.rs`：当前快照构建与 Hysteria2 capability gate。
- `src/endpoint_probe.rs`：当前 Hysteria2 native client 探测。
- `docs/specs/native-ss2022-proxy/SPEC.md`：native 数据面生命周期与自检合同。
