# Rust 原生 Shadowsocks 2022 数据面（xp-proxy）

> 本文是当前有效的主题合同。实现覆盖、交付状态与 rollout 事实见
> [IMPLEMENTATION.md](./IMPLEMENTATION.md)，主题生命周期与兼容性记录见
> [HISTORY.md](./HISTORY.md)。

## Related ADRs

- [ADR 0031：Rust 原生 VLESS XHTTP 数据面](../../adr/0031-native-vless-xhttp-data-plane.md)
- [ADR 0035：xp-proxy 独占节点入口 runtime](../../adr/0035-xp-proxy-exclusive-node-runtime.md)
- [ADR 0042：在 xp-proxy 内实现 Shadowsocks 2022](../../adr/0042-native-ss2022-in-xp-proxy.md)

## Context and Scope

`xp-proxy` 最初只承载 VLESS + REALITY + XHTTP。端点种类是集群状态，节点 runtime 是节点本地状态，
二者之间没有约束，因此 runtime 为 `xp-proxy` 的节点上，SS2022 端点既不会被 native 数据面发布
（`build_snapshot` 只收 VLESS），也不会被 Xray 服务（Xray 在 native runtime 下被 boot-disable
并停止，reconcile 的 `xray::connect` 每轮失败后退避）。订阅照常渲染该端点，用户拿到没有任何告警的
死链。`#527` 记录了这条路径。

本主题把 SS2022 变成 native 数据面的一等协议，使该状态从"不可服务但不报错"变成"可服务"，而不是靠
拒绝切换来绕开。

- In scope：`2022-blake3-aes-128-gcm` 的服务端与最小客户端；EIH 多用户；TCP 与 UDP；按协议打标签
  的 control protocol v3；按端点 membership 的 fail-closed 授权；重放防护；激活自检；
  per-membership 流量归属；真实 Xray/Mihomo/shadowsocks-rust 互操作验收；`AGENTS.md`、
  `docs/ops/**` 与 VLESS 主题兼容矩阵的同步。
- Out of scope：其他 SS 方法或新增 `EndpointKind`；UDP-over-TCP；通用客户端能力（SOCKS、DNS、
  Happy Eyeballs、任意拨号）；用 native 客户端替换 `endpoint_probe` 的 SS 探测（后续 issue 复用
  本主题模块）；反向 Mesh 改用 SS 出站；容器 native runtime；把 runtime 选择写入 Raft；任何
  traffic/quota 语义变更（`#518` 已关闭，语义保持）。

## Terms and Interfaces

- **SS2022 Endpoint**：`EndpointKind::Ss2022_2022Blake3Aes128Gcm` 的端点，方法固定
  `2022-blake3-aes-128-gcm`，PSK 为 base64.StdEncoding 的 16 字节。
- **Server PSK (iPSK)**：端点级密钥，存放在 listener snapshot 中。
- **User PSK (uPSK)**：用户级密钥，由集群 CA、`user_id`、`credential_epoch` 派生，与端点无关。
- **EIH**：sip022 Extensible Identity Headers，客户端携带 iPSK 与 uPSK，服务端据此定位用户。
- **Listener Protocol**：listener 在快照中的协议标签，决定 accept 后的解析路径。
- **Listener Self-test**：数据面激活时用客户端身份对 listener 做一次本机认证往返。
- Interface：`crates/xp-proxy-core/src/ss2022/`（server 与 client 共享 EIH 与地址头编解码）；
  `CONTROL_PROTOCOL_VERSION = 3` 的 `ListenerSnapshot` 联合体；`xp-proxy --snapshot` 与
  `--validate-snapshot` 作为协议级验证入口。

## Goals and Non-goals

### Goals

- 让 `xp-proxy` 节点上的 SS2022 端点成为真实可服务的入口，消除 `#527` 的死链路径。
- 保持单端口单一协议 owner、fail-closed 授权与可验证的激活边界。
- 让 SS2022 会话进入既有 per-membership 流量与配额路径，不新增第二套计数。
- 用参考实现双向互连证明协议正确性，而不是自测自洽。

### Non-goals

- 扩展 SS2022 方法集合或引入新的端点种类。
- 让 `xp-proxy` 成为通用代理客户端。
- 改变 Xray 节点上 SS2022 的任何行为、订阅渲染格式或端点创建 API 契约。
- 在本主题内改写 `endpoint_probe` 的探测实现。

## Requirements

### 协议范围

#### REQ-SS2022-001

- `xp-proxy` MUST 只服务 `2022-blake3-aes-128-gcm`，并拒绝其他 method；iPSK 与 uPSK 均按
  base64.StdEncoding 解码为 16 字节。
- Inputs：listener snapshot 的 method 与 PSK，客户端首包声明的 method。
- Outputs：method 不匹配或 PSK 长度非法时快照校验失败或握手失败，不建立会话。

#### REQ-SS2022-002

- `xp-proxy` MUST 实现 EIH 多用户：客户端用 iPSK 加密封装 uPSK 身份，服务端以 O(1) 哈希查找
  定位用户，不得对每个用户线性尝试解密。
- Inputs：客户端 EIH、端点 iPSK、该端点的授权 uPSK 集合。
- Outputs：命中时得到 `user_id`；未命中、未知 uPSK 或 EIH 畸形时静默拒绝，且不因用户数量增加
  线性放大单连接开销。

#### REQ-SS2022-003

- `xp-proxy` MUST 实现 TCP 线格式：随机 salt、加密的目标地址头（含 padding）、2 字节长度分块与
  AEAD 标签；响应头 MUST 回显请求 salt，并拒绝超出 30 秒时间戳窗口的请求。
- Inputs：客户端首包与后续分块。
- Outputs：合法会话得到与目标之间的双向字节流；越界时间戳、错误标签或畸形分块被拒绝。

#### REQ-SS2022-004

- `xp-proxy` MUST 实现原生 UDP：每包独立 salt 与地址头，按同一方法加解密；不支持 UDP-over-TCP。
- Inputs：SS2022 UDP 数据包。
- Outputs：合法包转发到目标并回包；重放或畸形包被丢弃。

### 快照与控制协议

#### REQ-SS2022-010

- 快照 MUST 把 `ListenerSnapshot` 改为带协议标签的联合体（公共 `bind`，`vless_xhttp` 与
  `ss2022` 分支），并把 `CONTROL_PROTOCOL_VERSION` 升到 3；双向版本不匹配 MUST 以声明式错误
  失败，不得退回 v2 语义。
- Inputs：v3 快照或 v2 快照。
- Outputs：同版本时按分支校验（SS 变体只表达 bind、endpoint_id、method 与 server PSK，
  不表达 REALITY、path、fallbacks 或 XMUX；JSON 中的未知键被忽略且 XP 不得发布；VLESS
  校验保持现状）；异版本时整个 Prepare/Activate 失败。

#### REQ-SS2022-011

- accept 之后 MUST 按 listener 协议标签分发；SS listener MUST NOT 进入 TLS、h2 或 HTTP
  fallback 解析路径，VLESS listener 保留现有探测逻辑。
- Inputs：任意首字节的入站连接。
- Outputs：SS 端口上的连接只按 SS2022 解析，随机 salt 首字节不会改变处理器。

#### REQ-SS2022-012

- 快照 MUST 以全局 `users[]` 加可选 `ss2022_psk_b64` 表达用户凭据，端点级 iPSK 属于 listener；
  `Status` 响应 MUST NOT 返回任何 PSK、私钥或完整快照。
- Inputs：本地节点端点与 membership 集合。
- Outputs：仅被 SS listener 引用的用户必须带 uPSK，否则快照校验失败；状态接口只暴露 capability
  与计数。

#### REQ-SS2022-013

- SS2022 授权 MUST 按端点 membership fail-closed：uPSK 认证成功但用户不是该端点成员时必须拒绝
  握手；该强度不得回退为"节点级用户列表"。
- Inputs：EIH 解析出的 `user_id`、listener 的 `endpoint_id`、快照 memberships。
- Outputs：成员建立会话并归属该 membership；非成员静默拒绝且不产生 membership 计数。

#### REQ-SS2022-014

- generation 语义 MUST 保持不变：任何快照变化（含 `credential_epoch` 轮换）都以整份快照替换
  listener，不存在按用户热更新。
- Inputs：新的完整快照。
- Outputs：旧 generation 释放监听端口，新 generation 绑定；轮换只作用于新握手与新的 UDP
  association，已建立的 SS TCP 会话继续转发到客户端或目标端关闭为止，这一点必须写入实现与
  运维文档。

### 安全与资源

#### REQ-SS2022-020

- TCP 与 UDP MUST 做 salt 重放防护：60 秒窗口（时间戳容差的 2 倍）、命中即拒、每 listener 有界
  的 FIFO + TTL 缓存（上限 8192 条），超出容量时淘汰最旧条目不阻塞请求；淘汰与重复计数只作为
  诊断量保留，尚未对外透出为告警。
- Inputs：同一 salt 的重复请求、洪泛请求。
- Outputs：重复 salt 被拒；缓存占用有界且计入节点内存预算，不因洪泛无限增长。

#### REQ-SS2022-021

- 未认证、畸形或探测性输入 MUST 静默丢弃：不返回任何字节，不进入 fallback、canary 或 Mesh
  路径；错误日志按每 listener 1 秒节流。
- Inputs：错误 PSK、错误 method、随机字节、明文 HTTP 请求。
- Outputs：连接被关闭且无可观测响应；日志量与扫描流量解耦。

#### REQ-SS2022-022

- SS2022 数据面 MUST 保持有界内存与既有连接上限：每连接缓冲、分块大小、重放缓存和自检连接都
  计入托管节点内存预算；不得引入无上限队列。
- Inputs：并发会话、异常大包。
- Outputs：资源占用符合既有预算与释放检查，超限输入被拒绝而不是排队放大。

### 就绪与自检

#### REQ-SS2022-030

- 每个 SS listener MUST 在激活时完成一次本机自检：通过该端点第一个授权 membership 的 uPSK
  完成 EIH 握手，连到数据面自有的 loopback 丢弃 sink，验证双向短数据；超时 2 秒；失败时整次
  activation 失败并保留旧 generation。
- Inputs：已绑定端口、授权用户集合。
- Outputs：自检通过才进入 active；无任何 membership 时只做 bind 校验并在状态中说明；自检流量
  不计入任何 membership，也不改变授权状态。

#### REQ-SS2022-031

- 自检所用客户端 MUST 只存在于 `xp-proxy-core` 的公共模块内并被进程内调用：不新增 control
  operation、不暴露 SOCKS/HTTP 代理入口、不实现 DNS 或 Happy Eyeballs、不被反向 Mesh 使用，
  除自检 sink 外不新增监听端口。
- Inputs：调用方给出的目标 `SocketAddr` 与凭据。
- Outputs：仅自检与测试路径可用；任何外部按客户端能力使用它的入口都不存在。

### 流量与可观测性

#### REQ-SS2022-040

- SS2022 会话 MUST 以 EIH 解析出的身份写入既有 `MembershipTrafficRegistry`，按
  `(user_id, endpoint_id)` 归属；自检与未归属会话只进全局计数。
- Inputs：已认证会话的上下行字节。
- Outputs：`traffic_stats_v1` 采样与配额判定与 VLESS 同等可用，不新增计数维度、不改变 quota
  语义。

#### REQ-SS2022-041

- 订阅与端点元数据 MUST 保持不变：SS 端点一旦可服务，现有 `ss://` 与 Mihomo 渲染即为真实可用
  链接；不得为此新增 runtime 字段、规则或每节点开关。
- Inputs：既有订阅请求。
- Outputs：同一订阅产物在 Xray 与 `xp-proxy` 节点上语义一致。

### 归属、切换与部署

#### REQ-SS2022-050

- `Ingress Owner` MUST 按"节点 **Ingress Runtime** × 端点协议"推导：`xp-proxy` 节点上的
  SS2022 端点由 native 数据面拥有；runtime 仍是节点本地事实，不进入 Raft。
- Inputs：本地 runtime 状态、端点 kind 与 transport。
- Outputs：SS listener 出现在 native 快照中；`#527` 描述的 dead-link 状态不再由归属推导产生。

#### REQ-SS2022-051

- `xp-ops runtime switch` 与 `deploy --runtime` MUST 在停止任何服务前用目标 `xp-proxy` 的
  `Status` 探针确认协议版本兼容；不匹配时以明确错误失败且不改变 runtime 状态。
- Inputs：当前持久化 runtime、目标 runtime。
- Outputs：无需枚举端点种类、不引入 `--accept-unsupported-endpoints`；版本不匹配在切换前暴露。

#### REQ-SS2022-052

- `xp` 与 `xp-proxy` MUST 作为同版本对替换与回滚；协议 v3 只允许与同版本对成对存在，
  持久化快照与状态响应跨版本 MUST 被拒绝并报错。
- 本地状态迁移完成后，若升级前 `xp` 早于 `local_storage_meta_text.min_rollback_version`，
  local-state rollback gate MUST 阻止恢复旧 `xp` 与旧 `xp-proxy`，保留目标二进制与事务 backup
  并停止 `xp` 供人工恢复。
- Inputs：升级、回滚、崩溃重启。
- Outputs：混合版本对不激活新快照；但旧 proxy 可能继续以旧 generation 服务，而新 `xp` 读其
  状态会被拒，per-membership 采样随之中断。升级与回滚不存在跨两个二进制的原子事务；运维
  MUST 把停止 proxy 与替换或恢复两个二进制视为同一步骤。`xp-ops upgrade` 在任何服务停止或
  二进制替换前校验目标 `xp-ops` 的 control protocol；不一致时 MUST 以 `pair_cutover_required`
  失败并由目标驱动完成成对升级。v2 与 v3 的升级/回滚证据见 VER-SS2022-052。

#### REQ-SS2022-053

- 交付 MUST 同步 `AGENTS.md`、`docs/ops/README.md`、
  `docs/specs/native-vless-xhttp-proxy/COMPATIBILITY.md` 与 `GLOSSARY.md`，使部署真值与协议
  版本矩阵保持一致。
- Inputs：本主题的协议与部署变更。
- Outputs：文档不再声称 native 仅支持 VLESS，也不再声称 `xp-proxy` 节点不能承载 SS2022。

### 验收与互操作

#### REQ-SS2022-060

- 验收 MUST 覆盖三层：L1 协议级（`shadowsocks` crate 客户端 + 畸形/重放/错误凭据负例）；
  L2 真实互连门禁（Xray 作为客户端、Xray 作为服务端、Mihomo 使用真实订阅产物，TCP 与 UDP）；
  L3 全栈（`xp` 发布真实快照 → `xp-proxy`，断言 per-membership 流量与配额封禁路径）。
- Inputs：固定基线资产与脚本。
- Outputs：每层都有可复现断言；任一层缺失即视为未完成。

#### REQ-SS2022-061

- 证据 MUST 包含至少一个"参考实现作为对端"的方向，禁止只以自研客户端连自研服务端作为协议正确性
  证明。
- Inputs：互操作矩阵。
- Outputs：客户端到 Xray 与 Xray 到服务端两个方向都通过，才可声明协议实现正确。

#### REQ-SS2022-062

- 互操作 MUST 使用锁定的 Xray `26.3.27` 与 Mihomo `v1.19.29`；未锁定版本不得替代基线证据，
  也不得据旧版本结果放宽验收。
- Inputs：基线与候选。
- Outputs：结果与版本绑定，性能与协议证据分离。

## Compatibility and Acceptance

协议正确性由以下四条路径共同证明，缺一不可：

```text
Xray client          -> xp-proxy SS listener      (主验收方向)
Mihomo client        -> xp-proxy SS listener      (订阅产物真实性)
xp-proxy-core client -> Xray SS inbound           (参考实现作为服务端)
xp-proxy-core client -> xp-proxy SS listener      (自检与回归)
```

各层覆盖范围不同，不能互相替代：

- L1（`tests/ss2022_e2e.rs`，参考 crate 客户端 → 原生 listener）：TCP 大包与分块流式 echo、
  UDP echo、配额封禁后的 membership 移除 fail-closed、错误 server PSK/未知用户/非成员静默
  拒绝、抓包握手重放、伪装成其它协议前缀的 salt，以及明文 HTTP 与 TLS 探测零响应。
- L2（`tests/ss2022_interop.rs`）：Xray 作为客户端经 SOCKS5 完成原生 listener 的 TCP 与 UDP
  往返，Mihomo 经真实订阅产物同样完成 TCP 与 UDP 往返，原生客户端到参考 Xray 服务端完成 TCP
  与 UDP 往返，另有错误凭据的 Xray 客户端与未知用户的参考服务端两个 TCP 负例。
- L3（同一 e2e 文件中的 `xp_published_snapshot_attributes_traffic_through_the_native_proxy`）：
  `xp` 发布真实快照、真实流量经过后，per-membership 计数可见。

`#527` 的原始建议（存在 SS 端点时拒绝切换并逐条列出端点）被本主题取代：协议本身可服务后该
守卫不再有意义，保留的前置检查只针对协议版本不匹配。

## Verification

- **VER-SS2022-001** covers: REQ-SS2022-001, REQ-SS2022-002.
  Method: 单测覆盖方法/PSK 校验、EIH 命中与未命中。
  Pass: 协议向量与 `shadowsocks` crate 客户端一致。
- **VER-SS2022-002** covers: REQ-SS2022-003, REQ-SS2022-004.
  Method: TCP 分块与时间戳窗口、UDP 往返。
  Pass: 合法会话双向字节一致，越界与畸形输入被拒。
- **VER-SS2022-010** covers: REQ-SS2022-010, REQ-SS2022-011.
  Method: v2/v3 双向拒绝、SS 变体不含 VLESS 字段、按协议分发。
  Pass: 无跨协议误路由，也无静默降级。
- **VER-SS2022-012** covers: REQ-SS2022-012, REQ-SS2022-014.
  Method: 快照凭据校验、状态泄漏检查、整份替换语义。
  Pass: 缺 uPSK 的快照被拒，Status 不含 PSK。
- **VER-SS2022-013** covers: REQ-SS2022-013.
  Method: 非成员 uPSK 握手。
  Pass: 拒绝且不产生 membership 计数。
- **VER-SS2022-020** covers: REQ-SS2022-020, REQ-SS2022-021, REQ-SS2022-022.
  Method: 重放、静默丢弃、日志节流、缓存上限与内存。
  Pass: 零响应字节，占用有界。
- **VER-SS2022-030** covers: REQ-SS2022-030, REQ-SS2022-031.
  Method: 自检成功与失败、无 membership 的 bind-only 分支。
  Pass: 失败保留旧 generation，且无新增监听或 control operation。
- **VER-SS2022-040** covers: REQ-SS2022-040, REQ-SS2022-041.
  Method: 配额封禁路径与订阅产物对比。
  Pass: 计数归属正确，两种 runtime 语义一致。
- **VER-SS2022-050** covers: REQ-SS2022-050, REQ-SS2022-051.
  Method: 归属推导矩阵与切换前置探针。
  Pass: 推导正确，版本不匹配在切换前失败。
- **VER-SS2022-052** covers: REQ-SS2022-052, REQ-SS2022-053.
  Method: v2/v3 快照与状态响应拒绝、切换/部署前置探针、目标驱动 cutover 门禁、文档同步检查。
  Pass: 协议版本不匹配的 proxy 在切换/部署停止服务前被拒绝；已运行的混合版本对不会激活新快照，
  但旧 generation 可继续服务而 per-membership 采样中断。成对的 v2↔v3 升级与回滚证据尚未
  产生，在 `./IMPLEMENTATION.md` 的 Remaining Gaps 中记为 OUTSTANDING。
- **VER-SS2022-060** covers: REQ-SS2022-060, REQ-SS2022-061, REQ-SS2022-062.
  Method: L1/L2/L3 三层证据与双向参考实现。
  Pass: 基线版本绑定，负例全覆盖。

## Acceptance Criteria

- **AC-1 Servable SS endpoint**：native runtime 节点上的 SS2022 端点可由真实 Xray 客户端与
  真实 Mihomo 订阅配置完成 TCP 与 UDP 往返。
- **AC-2 No dead-link path**：在版本兼容的部署中，节点拥有的端点要么可服务，要么以显式协议
  错误阻止 activation；不再出现"订阅渲染但端口无服务"的静默状态，reconcile 也不再因 SS
  端点进入连接失败退避。
- **AC-3 Fail-closed auth**：未知 PSK、非成员用户、错误 method、重放与畸形输入全部被拒绝且
  无可观测响应。
- **AC-4 Attribution parity**：SS2022 流量与 VLESS 一样落到 `(user_id, endpoint_id)` 计数
  并驱动既有配额路径。
- **AC-5 Verified activation**：自检失败时激活失败且旧 generation 继续服务；自检通过才进入
  active。
- **AC-6 Version boundary**：v2 与 v3 互不接受对方快照；升级与回滚均成对完成，并在证据中体现。
- **AC-7 Interop evidence**：L1/L2/L3 证据齐全，且包含参考实现作为对端的双向方向；仅自测
  自洽不构成验收。

## Risks

- 自研 EIH/分帧可能引入协议细节错误。缓解：复用 `shadowsocks-crypto` v2 原语、以既有
  `shadowsocks` crate 客户端做协议向量、并要求参考实现双向互连。
- EIH 身份查找若实现为线性试探会放大单连接开销并引入时序差异。缓解：REQ-SS2022-002 的 O(1)
  哈希查找与负例测试。
- 重放缓存可能被洪泛撑爆。缓解：有界 FIFO + TTL 缓存、淘汰最旧条目、纳入内存预算。
- 协议版本升到 3 后，半升级或手工替换二进制会让整份快照不可用。缓解：成对升级回滚合同 + 切换
  前置探针 + 显式错误。
- 范围蔓延：自检客户端可能被误当通用客户端。缓解：REQ-SS2022-031 的边界与"无新增入口"验收。

## References

- `#527`：xp-proxy runtime 节点上 SS2022 端点不可达、订阅仍渲染。
- `#518`：traffic 采样只读 Xray stats 的既有缺陷，本主题不得重演。
- `crates/xp-proxy-core/src/control.rs`：当前快照与控制协议实现。
- `crates/xp-proxy/src/main.rs`：当前 listener 分发与 activation 实现。
- `src/native_proxy_supervisor.rs`：当前快照构建与能力探针。
- `src/xray/builder.rs`：Xray SS2022 `MultiUserServerConfig` 与 per-user account 参考语义。
- `src/protocol.rs`：iPSK/uPSK 生成与 `server:user` 密码形式。
- `tests/xray_e2e.rs`、`scripts/e2e/run-local-xray-e2e.sh`：现有 SS2022 往返与 E2E 入口。
- `docs/specs/native-vless-xhttp-proxy/SPEC.md`：数据面生命周期、快照与 harness 合同。
