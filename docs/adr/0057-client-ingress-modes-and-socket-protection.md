# ADR 0057：客户端流量入口分层与跨平台出站套接字保护

## 状态

Accepted（2026-12-26）。扩展 [ADR 0046](0046-tun-entry-as-packet-seam.md) 与
[ADR 0049](0049-client-udp-and-dns-policy.md) 在 macOS 与 Android 上的入口与防回环边界。

## 背景

既有 `xp-client` 只有一条入口（Linux `/dev/net/tun` 经 `PacketIo`）和一种出站防回环实现
（Linux `SO_BINDTODEVICE`），且 `Hysteria2` QUIC UDP 套接字尚未接入接口绑定。将客户端带到
macOS 与 Android 时面临两个约束：

- **macOS 免付费证书分发**：Apple 官方 `NEPacketTunnelProvider` 硬性要求付费 Apple Developer
  账号与 `NetworkExtension` 商业签名公证，会阻碍自托管发布与 Homebrew Cask 分发；而日常桌面
  场景中绝大多数应用已遵循系统 HTTP/SOCKS5 代理。
- **Android 无 root 防回环**：非 root Android 应用禁止调用 `SO_BINDTODEVICE`，必须对每个出站
  套接字在建连或发包前调用 `VpnService.protect(fd)`。

## 决定

1. **双流量入口并存（Client Ingress Mode）**：在既有 `PacketIo` 裸 IP 数据报接缝旁新增回环
   **本地混合代理入口**（默认仅监听 `127.0.0.1` 单端口，按首字节同时识别 `SOCKS5 CONNECT`
   与 `HTTP/1.1 CONNECT` / 普通 HTTP 代理请求，不支持 `SOCKS5 UDP ASSOCIATE`）。
   - 当代理请求携带域名目标时，先将主机名注入 `FlowContext.domain` 参与前置域名与端口规则
     匹配（命中时零 DNS 查询）。
   - 规则引擎必须保留并执行 `IP-CIDR`、`IP-CIDR6`、`IP-SUFFIX`、`GEOIP` 与 `RULE-SET` 的
     `no-resolve` 参数语义：当 `FlowContext.dest` 为空且评估到未声明 `no-resolve` 的目的 IP
     或 `GEOIP` 规则时，经客户端内置 `Resolver`（按当前 `dns_route()` 受控路径，**严禁调用
     宿主系统明文解析器**）惰性解析一次并填入 `FlowContext.dest`；声明 `no-resolve` 的规则
     在无目的 IP 时直接跳过。
   - 最终路由到代理端点（`Endpoint`）时，直接将原始域名编码进 `VLESS` / `SS2022` /
     `Hysteria2` 请求头交由远端连接；最终路由到 `Direct` 且目标为域名时，执行受保护的直连
     域名解析后建立 TCP 连接（解除既有 `direct_connect` 仅接受 IP 字面量的限制）。
   - 经本地混合代理建立的 TCP 会话与 `PacketIo`（TUN）路径共用同一套 `Metrics` 计数器
     （活跃连接数、总连接数、`Direct` / `Proxy` / `Reject` 分流计数与双向字节数），保证
     **System Proxy Mode** 下实时流量观测完整。
2. **跨平台 `SocketProtector` 抽象**：取代分散的 Linux `SO_BINDTODEVICE` 条件编译，由统一的
   `SocketProtector` 钩子覆盖客户端发起的全部上游套接字：`REALITY` TCP、`SS2022` TCP、
   `Hysteria2` QUIC UDP、`Direct` 直连 TCP、策略组健康探测 TCP、服务器域名引导 DNS 套接字，
   以及订阅/投影、规则提供器与 GeoIP 外部资源的 HTTP/HTTPS 拉取连接（`fetch` 模块）。拉取
   客户端必须显式禁用宿主系统代理继承（`no_proxy`），在 **TUN Mode** 下同样经受保护套接字
   （或 Android 自身包名排除）绕过虚拟网卡，确保节点失效断流时仍可直连控制面拉取新投影自愈。
   在 **TUN Mode** 下，任一上游套接字保护失败必须 fail-closed 中止拨号：
   - **策略组健康探测**：探测代理端点成员时，校验测试 URL 非字面量私网或保留地址后直接将
     目标主机名经该候选成员自身隧道发起连接，不预先调用宿主 `lookup_host` 明文解析（避免
     **System Proxy Mode** 受宿主 DNS 污染误判，以及 **TUN Mode** 当前 DNS 端点故障锁死
     `fallback` / `url-test` 故障切换）；仅 `DIRECT` 成员探测走受保护的直连解析。
   - **Android**：通过 JNI 在建连或发包前回调 `VpnService.protect(fd)`。
   - **macOS（TUN Mode）**：通过 `IP_BOUND_IF` / `IPV6_BOUND_IF` 绑定当前默认物理上联接口
     索引，并在物理网络切换或休眠唤醒时自动重绑与刷新连接池。
   - **Linux**：沿用 `SO_BINDTODEVICE`，并同步覆盖 `Hysteria2` QUIC UDP 套接字。
3. **macOS 分层权限边界**：
   - 默认启用免提权的 **System Proxy Mode**，修改前保存当前活跃网络服务的系统代理快照，
     停止、退出或异常重启自检时精确恢复。
   - 全局 **TUN Mode** 作为可选增强，由最小化的 **Privileged TUN Helper** 承载：以 root
     创建 `utun` 并配置宿主机路由与 DNS 后，**通过经过对端身份校验的本地 Unix domain
     socket（`SCM_RIGHTS`）将 `utun` 文件描述符移交给非特权主进程**；Helper 不承载界面、
     配置存储、订阅解析或任意命令执行。macOS `utun` 4 字节协议族头（`AF_INET` /
     `AF_INET6`）的剥离与封装、`PacketIo`、`smoltcp` 以及非特权 `IP_BOUND_IF` /
     `IPV6_BOUND_IF` 出站全部留在非特权主进程的 `ClientRuntime` 内完成，**任何数据包不得
     跨控制 socket 转发**。控制连接断开时，Helper 必须自动回滚路由与 DNS。
4. **维持 TCP 与 DNS 边界**：沿用 [ADR 0049](0049-client-udp-and-dns-policy.md) 策略，
   客户端只代理 TCP，非 DNS UDP 在 `TUN Mode` 下返回 ICMP port unreachable，本地代理拒绝
   UDP 转发。

## 备选方案

- **强制依赖 `NEPacketTunnelProvider`**：虽然由系统托管 VPN 生命周期且可与 iOS 共享，但
  硬性依赖付费 Apple Developer 账号与 `NetworkExtension` 签名公证，不符合零成本分发要求，
  不作为桌面端方案。
- **macOS 仅做系统代理、彻底不留 TUN 接缝**：无法接管不遵循系统代理的命令行与后台程序；
  保留可选 `Privileged TUN Helper` 既让默认安装零提权，又保留全局接管能力。
- **macOS 主界面进程常驻 root**：扩大 GUI 攻击面并违背最小权限原则，不采纳。
- **继续只靠 `Domain Association` 匹配本地代理域名**：会迫使宿主先明文解析域名，产生 DNS
  泄露并丢失精确域名上下文，不采纳。

## 后果

- `System Proxy Mode` 下 macOS 用户无需管理员密码即可通过系统代理完成日常使用，可直接走
  GitHub Release 与 Homebrew Cask 分发。
- `SocketProtector` 统一覆盖 QUIC UDP 后，解除配置校验与导入流程中“启用出站接口绑定/保护
  时拒绝 `Hysteria2`”的互斥限制；Linux/OpenWrt 侧也可复用同一能力评估解除限制。
- `Privileged TUN Helper` 必须实现严格的对端身份校验、有限操作集与崩溃回滚，避免成为宽泛的
  提权代理。
- 物理网络切换（如 Wi-Fi 与蜂窝或睡眠唤醒）必须触发连接池与接口索引刷新，否则既有绑定会失效
  导致断流。
