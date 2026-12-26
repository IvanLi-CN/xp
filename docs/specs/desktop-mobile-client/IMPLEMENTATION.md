# 桌面与移动端客户端实现状态

> 当前有效规范仍以 `./SPEC.md` 为准；这里记录实现覆盖、分阶段交付规划、已知边界与风险，
> 避免将执行进度写入规范正文。

## Current Status

- Implementation: not started
- Lifecycle: active
- Catalog note: macOS/Android

## Implementation Coverage

- `REQ-DMC-RUNTIME`：未开始（计划隔离 `xp-transport` 服务端 `reality_tls::accept` 及其专属依赖
  `rustls/aws_lc_rs` 与 `rcgen`，并在 `crates/xp-client` 提取同进程 `ClientRuntime`）。
- `REQ-DMC-UI-LICENSE`：未开始（计划新增共享 Slint crate，统一界面与顶层「关于」页
  `AboutSlint` 署名组件）。
- `REQ-DMC-LOCAL-PROXY`：未开始（计划在 `crates/xp-client` 新增回环 `HTTP/SOCKS5` 混合代理
  入口，保留 `routing_parse.rs`/`routing.rs` 的 `no-resolve` 语义、补齐内置 `Resolver` 惰性
  解析、`direct_connect` 域名直连及共享 `Metrics` 记账）。
- `REQ-DMC-SOCKET-PROTECT`：未开始（计划在 `xp-transport` / `xp-proxy-core` / `xp-client`
  抽象统一 `SocketProtector`，覆盖 `Hysteria2` QUIC UDP 与 `fetch.rs` 的 `no_proxy` 受保护
  拉取，解除 `config.rs` 中 `Hysteria2` 绑定互斥，并调整 `health.rs` 使代理成员探测直接经
  候选隧道传主机名、仅 `DIRECT` 探测走受保护直连解析）。
- `REQ-DMC-MACOS`：未开始（计划提供 macOS `.app` 菜单栏打包脚本、Homebrew Cask 配方、
  `networksetup` 系统代理快照管理器及经 `SCM_RIGHTS` 移交 `utun` fd 的可选
  `Privileged TUN Helper`）。
- `REQ-DMC-ANDROID`：未开始（计划新增 `cargo-ndk` 构建流与单应用进程内共享
  `ClientRuntime` 的薄 Kotlin/Gradle `VpnService` 前台服务宿主工程）。
- `REQ-DMC-CONFIG-SUB`：未开始（`crates/xp-client` 虽已落地投影 `endpoints`/`policy` 与
  Mihomo 订阅解析，但当前 `ProjectionDocument` 与 `ProjectionState` 丢弃了 `quota{}`；需补齐
  反序列化、持久化缓存及切换 Mihomo 时清空，并接入向后兼容的终端配置存储与 Keychain 封装）。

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

- 全部 `VER-DMC-*` 验证项尚未运行，待各实现阶段落地后补充命令与证据记录。

## Related Changes

- None

## References

- `./SPEC.md`
- `./HISTORY.md`
- `../../adr/0056-in-process-slint-client-shell.md`
- `../../adr/0057-client-ingress-modes-and-socket-protection.md`
