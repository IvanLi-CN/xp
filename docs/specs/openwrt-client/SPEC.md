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

## Context and Scope

XP 目前只有服务端数据面：`xp` 是集群控制面，`xp-proxy` 是节点入口数据面（VLESS + REALITY +
XHTTP、SS2022、Hysteria2）。用户在 OpenWrt 路由器上使用 XP 服务时，只能靠外部客户端（Mihomo、
Sing-box 等）消费订阅，XP 自身没有客户端运行时，也没有面向路由器的管理面。

本主题定义一个 **OpenWrt 客户端产品**：以 `xp-proxy` 的协议实现复用的常驻客户端，配一个本地网页
管理面。对标 Mihomo 类产品，但不引入第二个协议实现。

- In scope：`xp-client` 单二进制的两个角色（`core` 数据面、`daemon` 管理面）；`xp-transport`
  承载库的提取；OpenWrt 打包（`procd`、`uci`、固件体积约束）；可行的主机先行验证路径；
  `AGENTS.md`、`docs/ops/**` 与部署矩阵的同步。
- Out of scope：把客户端接入 Raft 集群（节点精益模式属于后续主题）；在路由器上运行 `xp` 控制面；
  新增协议实现或改写 `xp-proxy-core` 的既有编解码；替换 `endpoint_probe`；容器部署路径的客户端
  形态；向任何防火墙/路由子系统做权限委托。

## 架构总览

### 进程模型

一个二进制、两个角色，由启动参数选定：

| 角色           | 拥有                                            | 不拥有           |
| -------------- | ----------------------------------------------- | ---------------- |
| `core`（root） | TUN、PacketIo、netstack、flow、出站池、全部会话 | 配置、订阅、网页 |
| `daemon`       | 网页、配置、订阅、core 升级编排                 | TUN、任何数据包  |

两条跨进程连线性质不同：**控制协议**（快照 / 状态 / drain）与**进程替换**（重启 / 回滚）。
数据包不跨 socket，热路径完全在 core 进程内。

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
控制：daemon ── unix socket ──► core（快照 / 状态 / drain / stop / rollback）
升级：校验和 → 临时文件 → --check → 停 core → 原子替换（留 .prev）
      → 启 core → 等 ready；失败恢复 .prev 并重启
```

### 已定与未定

- 已定：取包接口与 `/dev/net/tun`（ADR 0046）；client/core 拆分（ADR 0047）；
  用户态栈 `smoltcp` 0.13 + 自建桥接（ADR 0048）；crate 结构；控制协议版本化。
- 未定：daemon 降权方案。

## Terms and Interfaces

- **Core**：`xp-client --role core` 进程，持有 TUN 设备、出站传输池与全部会话，不读配置文件。
- **Daemon**：`xp-client --role daemon` 进程，持有配置、订阅与升级编排，不接触数据包。
- **Transport**：一个可用的出站描述，来自订阅解析或 URI 导入，落为
  `OutboundConfig` 的等价结构。
- **Package**：管理面导入的单位，可以是一条 `vless://` / `ss://` / `hysteria2://` URI，也可以
  是订阅 URL 的解析结果。
- **Subscription Snapshot**：一次拉取得到的不可变 `Package` 集合，带拉取时间与失败原因。
- **TUN Engine**：core 内从虚拟网卡读取 IP 包、按 TCP/UDP 分流、再交给出站会话的组件。
- Interface：出站承载来自新提取的 `crates/xp-transport`（`reality_tls`、`reality_stream`、
  `xhttp_h2`、`hysteria2_h3`、`dial`、`outbound`）；协议原语来自 `crates/xp-proxy-core`
  （`reality`、`vless`、`ss2022`、`hysteria2`）；`PacketIo`、netstack 桥接与 flow 派发位于
  `crates/xp-client` 的 lib target。

## Goals and Non-goals

### Goals

- 在 OpenWrt 路由器上以两个常驻角色提供可用代理，且固件体积与常驻内存显著低于同功能 Go 客户端。
- 复用既有 native 协议实现，不产生第二套 REALITY / SS2022 / Hysteria2 代码路径。
- 用户在本地网页完成导入、切换、状态查看，不依赖云端或 XP 集群在线。
- 每个阶段都有可在路由器之外完成的验证关口，失败不推迟到真机才发现。

### Non-goals

- 取代 Mihomo 的规则引擎、DNS 与 provider 生态。
- 在客户端内实现集群成员管理、加入/退出、Raft 复制。
- 支持非 OpenWrt 的路由器固件作为一等目标。

## 需求（Requirements）

### REQ-S0-FEASIBILITY：S0 可行性关口

- S0 必须在写 TUN 之前给出可复核的数字：musl 二进制的文件体积、常驻 RSS、交叉编译路径、
- 任何一项不成立都作为阶段门禁保持打开，不得以"后续再验证"推迟。
  三种出站协议在 musl 下的可用性，以及 REALITY 客户端与本项目监听的双端互通。

### REQ-S0-EVIDENCE：S0 证据形态

- S0 结论必须来自可重复的运行，而不是静态推断；引用外部二进制的体积时注明版本、目标三元组与
- 工具的度量必须与产品度量分开记录；测试装置自身的错误不得计入产品缺陷。
  构建 tags，因为同产品的不同构建可相差数倍。

### REQ-CORE-REUSE：协议实现复用

- `xp-client` 的出站必须复用 `crates/xp-proxy-core` 的既有实现，不新增协议编解码。
- 客户端不得复制服务端的 listener 解析路径，也不得依赖 `ListenerSnapshot` 形态来表达出站。
- 客户端侧承载模块（`outbound`、`reality_tls`、`reality_stream`、`xhttp_h2`、`hysteria2_h3`、

  `dial`）目前位于仅产二进制的 `xp-proxy` crate；S1 必须先将其提取为库并在库上提供按流目标，
  不能以复制模块的方式交给客户端。

### REQ-TUN-ENGINE：TUN 引擎

- TUN 引擎负责从虚拟网卡读取 IP 包、按方向与协议分流，并把会话交给出站。
- 取包入口是 `PacketIo` 接口（`read_packet` / `write_packet`，整包 IP 数据报），Linux 实现基于
  `/dev/net/tun`；引擎与分流层不得直接持有设备 fd（ADR 0046）。
- 接口创建、MTU 与 `IFF_UP` 由 core 角色负责；TUN 不配置内核地址，DNS VIP 由打包侧用
  路由指向该设备，避免内核把发往 VIP 的查询当作本机流量。
- 路由、`ip rule`、`SO_MARK` 与 nftables 不进入任何客户端进程。
- UDP 与 DNS 的行为由 REQ-UDP-POLICY、REQ-DNS 与 ADR 0049 定义；本主题内没有 UDP 中继。

### REQ-UDP-POLICY：UDP 策略

- v1 出口只有 TCP，不实现 UDP 中继。
- 未被本地处理的 UDP 一律回 ICMP port unreachable，不得静默丢包。
- QUIC 与依赖 UDP 的应用在 v1 不可用，属于已声明的降级，必须在网页与文档中明示。

### REQ-DNS：本地 DNS 解析

- core 在 UDP 53 与 TCP 53 上本地应答，不把查询透传上游。
- 上游解析经隧道内 DNS-over-TCP 到可配置解析器（默认 `1.1.1.1:53`），报文使用 RFC 1035
  两字节长度前缀；隧道已加密，不额外套 TLS。
- 隧道不可用时返回 `SERVFAIL`，禁止任何明文回退。
- 缓存有界并按 TTL 生效；同名并发查询合并为一次上游请求；A 与 AAAA 并发；EDNS0 缓冲 1232。
- 隧道重建后清空缓存，避免返回旧隧道期间的结果。

### REQ-SELF-EGRESS：客户端自身出站

- 客户端到代理服务器的连接必须绑定配置的 WAN 接口（`SO_BINDTODEVICE`），不得回流进 TUN。
- 服务器地址为域名时，引导解析走同一绑定路径、明文、仅针对该主机名，并写入日志。
- WAN 接口名变更后必须重建出站池并重新解析服务器地址，不得沿用旧绑定。

### REQ-PLANE-SPLIT：控制面与数据面分离

- 客户端是单一二进制、两个角色：`core` 持有 TUN 与全部会话，`daemon` 持有配置、订阅与
- 控制 socket 只承载期望状态与状态回报，任何数据包不得跨 socket；数据面热路径完全在 core
  升级编排；角色由启动参数选定，不由构建产物区分。
- core 不读配置文件，只接受控制协议下发的快照；配置只有一个所有者（daemon）。
  进程内，拆分不得引入每包开销。
- 控制协议必须自带版本号，版本不匹配时两个角色都拒绝服务并给出明确错误，不得静默降级。
- daemon 不可用时 core 必须继续转发已建立的会话，不得因为失去控制端而停服。

### REQ-CONFIG-MODEL：配置与状态模型

- 客户端配置是节点本地的：包集合、当前选择、TUN 参数与日志级别，不写入任何集群状态。
- 配置读写必须原子，断电或写满后重启仍返回上一次完整配置或明确错误。

### REQ-WEB-ADMIN：本地管理面

- 管理面只监听回环地址，认证凭据由本地生成或首次写入时设置，没有默认口令。
- 管理面在导入、切换与状态查询上提供稳定 API；状态推送使用 SSE，不引入外部 CDN 依赖。
- 管理面禁止提供能扩大系统权限的操作（防火墙、路由表、系统服务管理）；唯一例外是内核

  升级，且必须走固定流程（见 REQ-UPGRADE），不得提供任意命令执行。

### REQ-UPGRADE：升级与回滚

- 配置与订阅变更必须热生效：新建传输池、原子切换、旧池 drain 后回收，不得为配置变更重启
- 二进制替换允许有界中断，但必须：保留上一版本、启动前自检、自检或首启失败时回滚，不得把
  core。
- 网页触发的内核升级必须在 daemon 侧完成并可持续观察（进度、失败原因、回滚结果）；daemon
  设备留在无流量状态。
- 客户端升级不要求服务端同版本；线协议兼容性由既有能力协商承担，不引入客户端与服务端的
  自身升级不得触碰数据面。
- 用量计数跨重启要么持久化，要么在升级后显式清零并上报，不得静默归零。
  配对切换。

### REQ-SUBSCRIPTION：订阅与导入

- 支持单条 URI 导入与订阅 URL 拉取，两者产出一致的 `Transport` 表示。
- 拉取失败必须保留上一次成功的集合并标注失败原因，不得清空用户已有配置。
- 订阅内容的解析复用既有 Mihomo 兼容面（profile/provider）语义，不新增第三套订阅格式。

### REQ-OPENWRT-PACKAGING：OpenWrt 打包

- 包必须提供 `procd` 服务、`uci` 配置与可回滚的启停语义；不向 `/usr` 写运行期文件。
- 包体积目标以 S0 实测值为基线，超出基线必须重新评估，而不是默认接受。

### REQ-STAGING：分阶段验证

- 每个阶段都必须在路由器之外的等价环境完成验证再进入下一阶段；真机验证只确认已验证行为。
- 阶段推进不得以"先合并再验证"的形式绕过门禁。

## 验收标准（Acceptance Criteria）

1. musl 构建产物在 S0 记录中给出体积与 RSS 数字，且可由命令复现。
2. `xp-client` 的出站在主机上对真实 Xray 服务端完成 REALITY、SS2022、Hysteria2 三种连接。
3. REALITY 双端互通由仓库内测试覆盖：真实客户端发起的 ClientHello 被本项目监听接受。
4. 主机 TUN 形态下，浏览器流量经客户端出站可用；不可用协议显式报错。
5. 管理面导入一条 URI 后，配置原子落盘，刷新页面后选择保持不变。
6. 订阅拉取失败时保留上一份集合并展示原因。
7. OpenWrt 上安装后服务随开机启动，网页可访问，卸载可回滚到无残留。

## 风险（Risks）

- **固件体积**：TUN 引擎与用户态网络栈的增量不可预估，需在 S1 结束后重测；S0 的 5.29 MiB 不含
- **GPL/许可边界**：复用 Mihomo 订阅与资源语义时只做语义兼容，不引入其代码。
  TUN 成本。
- **凭据暴露面**：现有订阅凭据是全局管理员级 token。OpenWrt 设备上任何能访问回环管理面的人都会
- **OpenWrt 内存**：路由器可用内存远低于服务器，资源监控与日志必须在包内默认收敛。
  持有它，因此 REQ-WEB-ADMIN 的本地认证是硬要求，且后续需要一个按用户约束的只读包接口。

## 参考资料（References）

- `docs/specs/native-vless-xhttp-proxy/SPEC.md`
- `docs/specs/native-ss2022-proxy/SPEC.md`
- `docs/specs/native-hysteria2-proxy/SPEC.md`
- `docs/ops/README.md`
