# 桌面与移动端客户端实现状态

> 当前有效规范仍以 `./SPEC.md` 为准；这里记录实现覆盖、分阶段交付规划、已知边界与风险，
> 避免将执行进度写入规范正文。

## Current Status

- Implementation: in progress
- Lifecycle: active
- Catalog note: macOS/Android

## Implementation Coverage

- `REQ-DMC-RUNTIME`：进行中（已完成第 1 阶段底座：`crates/xp-transport` 通过 `server` feature
  隔离 `reality_tls::accept`、`rustls/aws_lc_rs` 与 `rcgen`，`xp-client` 依赖树已消除
  `aws-lc-sys` 与 `rcgen`；`crates/xp-client/src/runtime.rs` 提供同进程 `ClientRuntime` 的
  `start`/`prepare`/`activate`/`reload`/`notify_network_changed`/`attach_packet_io`/
  `detach_packet_io`/`fetch_options`/`pull_headers`/`status`/`shutdown`；macOS 与 Android 宿主
  装配待第 2–4 阶段落地）。
- `REQ-DMC-UI-LICENSE`：未开始（计划新增共享 Slint crate，统一界面与顶层「关于」页
  `AboutSlint` 署名组件）。
- `REQ-DMC-LOCAL-PROXY`：已完成核心实现（`crates/xp-client/src/local_proxy.rs` 落地回环
  `SOCKS5 CONNECT`、`HTTP/1.1 CONNECT` 与普通 HTTP 混合代理，显式以 `0x07` 拒绝
  `UDP ASSOCIATE`；`routing_parse.rs`/`routing.rs` 保留 `no-resolve` 并由
  `CompiledRouting::decide_async` 按规则顺序惰性调用受控 `Resolver`；
  `dispatch::direct_connect` 支持受保护域名拨号并共享 `Metrics` 记账）。
- `REQ-DMC-SOCKET-PROTECT`：进行中（已完成协议栈底座：`xp-proxy-core::socket_protect` 提供
  `SocketProtector`、`FnSocketProtector`、`InterfaceSocketProtector` 与
  `IfIndexSocketProtector`，覆盖 `xp-transport` TCP、`xp-proxy-core` `Hysteria2` QUIC UDP
  （`Client::connect_with_protector`）、`xp-client` 引导 DNS、`direct_connect` 及
  `fetch.rs`/`fetch_protected.rs` 的 `no_proxy` 受保护拉取；解除 `config.rs`/`daemon_util.rs`
  中 `Hysteria2` 与 `wan_iface` 互斥；`health.rs` 代理成员探测直接经候选隧道传主机名、仅
  `DIRECT` 探测走受保护直连解析；Android `VpnService.protect(fd)` JNI 与 macOS `utun` 物理
  网卡切换联动待第 3–4 阶段落地）。
- `REQ-DMC-MACOS`：未开始（计划提供 macOS `.app` 菜单栏打包脚本、Homebrew Cask 配方、
  `networksetup` 系统代理快照管理器及经 `SCM_RIGHTS` 移交 `utun` fd 的可选
  `Privileged TUN Helper`）。
- `REQ-DMC-ANDROID`：未开始（计划新增 `cargo-ndk` 构建流与单应用进程内共享
  `ClientRuntime` 的薄 Kotlin/Gradle `VpnService` 前台服务宿主工程）。
- `REQ-DMC-CONFIG-SUB`：进行中（已完成底座部分：`ProjectionDocument`/`ProjectionState` 补齐
  `quota{}` 反序列化、持久化缓存与切换 Mihomo 时清空；`ClientConfig` 兼容可选 `ingress`
  回环地址校验与既有配置缺省加载；`store::ensure_device_id` 落地原子 `0600` 持久化；macOS
  Keychain 与 Android Keystore 凭据封装待第 2–3 阶段落地）。

## Planned Delivery Phases

1. **核心底座准备**：隔离 `xp-transport` 的服务端 `reality_tls::accept`（`rustls/aws_lc_rs`
   与 `rcgen`），抽象并接入 `SocketProtector`（覆盖 TCP、QUIC UDP、引导 DNS、健康探测与
   `fetch.rs` `no_proxy` 拉取），调整 `health.rs` 使代理成员探测直接经候选隧道传主机名
   （仅 `DIRECT` 探测走受保护直连解析），解除 `config.rs` 中 `Hysteria2` 绑定互斥；补齐
   `ProjectionDocument`/`ProjectionState` 的 `quota{}` 持久化；从 `xp-client` 提取同进程
   `ClientRuntime`；新增回环 `HTTP/SOCKS5` 混合代理入口并补齐 `no-resolve` 保留、惰性受控
   解析、`direct_connect` 域名拨号及共享 `Metrics` 记账。
2. **Slint 共享界面与 macOS 系统代理闭环**：创建跨平台 Slint UI crate（含「关于」页
   `AboutSlint`），完成 macOS `.app` 菜单栏常驻、关窗隐藏、系统代理快照保存/恢复以及
   GitHub Release / Homebrew Cask 打包脚本。
3. **Android 宿主与后台 VPN 闭环**：接入 `cargo-ndk` + Gradle 工程（`minSdk 26`），实现与
   界面同应用进程共享 `ClientRuntime` 的薄 Kotlin `VpnService` `ForegroundService`、JNI
   `tunFd` 与 `protect(fd)` 桥接、可选分应用排除列表、快捷磁贴与 `NetworkCallback` 网络漫游
   刷新。
4. **macOS 可选 `Privileged TUN Helper`**：实现最小化 `launchd` root helper、对端身份校验
   与经 `SCM_RIGHTS` 移交 `utun` fd（4 字节协议族头与 `PacketIo` / `smoltcp` 留主进程）、
   `IP_BOUND_IF` / `IPV6_BOUND_IF` 绑定及控制断开确定性回滚。

## Known Boundaries and Risks

- **仅代理 TCP 与隧道内 DNS**：沿用 OpenWrt 客户端策略，非 DNS UDP 不中继（强依赖原生 UDP
  的游戏与实时语音暂不可用）；后续如需补齐，应作为独立主题设计。
- **Slint 多行大文本规则编辑**：大量 Mihomo 本地规则文本的编辑与滚动性能需在实现阶段实测，
  必要时提供分页、筛选或外部编辑器协同兜底。
- **Android 厂商后台省电策略**：不同厂商 ROM 可能激进回收后台进程，需在界面内提供明确的前台
  通知说明与电池优化豁免引导。
- **macOS 系统代理异常残留恢复**：若主进程被 `SIGKILL` 强制结束，系统代理可能停留在回环端口；
  下次启动自检与独立恢复动作必须作为必测路径落地。
- **macOS 无付费签名与 Gatekeeper**：免 Apple Developer 证书分发时用户首次打开需通过
  Homebrew Cask 或系统提示确认，打包文档需如实写明该行为。
- **物理网络切换与睡眠唤醒**：`utun` 与 `IP_BOUND_IF` 在 Wi-Fi 切换、VPN 重连或合盖唤醒后
  必须重建绑定并重置失效连接池。

## Remaining Gaps

- 已在第 1 阶段通过验证：
  - `VER-DMC-SERVER-DEPS`：`cargo tree -p xp-client -i aws-lc-sys` 与 `rcgen` 均返回无匹配包；
    `cargo clippy -p xp-transport --no-default-features --all-targets -- -D warnings` 通过。
  - `VER-DMC-NO-RESOLVE`：`xp-client` 的
    `local_proxy::tests::lazy_no_resolve_honors_domain_first_and_flag` 等测试通过（176/176）。
  - `VER-DMC-SOCKET-PROTECT` 协议栈层：`xp-proxy-core`（116/116，含 `socket_protect` 与
    `Hysteria2` fail-closed 单测）、`xp-transport`（15/15）与 `xp-client` 受保护 DNS、
    `direct_connect`、`fetch` 及 `health` 探测单测通过；平台级 Android `protect(fd)` 与
    macOS `utun` 物理网卡切换联动待第 3–4 阶段补齐。
  - `LocalProxy` 混合代理、`ClientRuntime` 生命周期与 `ProjectionQuota` 持久化缓存测试均在
    `xp-client` 通过。
  - `xp-proxy` 单测 59/60 通过（失败项
    `ss2022_tests::udp_failed_association_setup_releases_its_pending_slot` 仅因开发机 Clash fake-IP
    将 `does-not-exist.invalid` 解析至 `198.18.16.246`，与本阶段改动无关）。
- 待第 2–4 阶段落地并验证：`VER-DMC-MACOS-PROXY-RESTORE`、`VER-DMC-ANDROID-LIFECYCLE`、
  `VER-DMC-MACOS-HELPER-TEARDOWN`、`VER-DMC-SLINT-ATTRIBUTION`、Keychain/Keystore 凭据封装
  及 `VER-DMC-SOCKET-PROTECT` 的平台宿主集成验证。

## Related Changes

- Commit `04642117`：提交 ADR `0056`/`0057`、`GLOSSARY.md` 术语及本主题初始规范。
- 第 1 阶段核心底座（工作区待提交）：隔离 `xp-transport/server` 依赖，新增
  `xp-proxy-core::socket_protect` 与 `Hysteria2` `connect_with_protector`，落地
  `xp-client` 的 `fetch_protected.rs`、`local_proxy.rs`、`runtime.rs` 及 `ProjectionQuota`
  持久化缓存。

## References

- `./SPEC.md`
- `./HISTORY.md`
- `../../adr/0056-in-process-slint-client-shell.md`
- `../../adr/0057-client-ingress-modes-and-socket-protection.md`
