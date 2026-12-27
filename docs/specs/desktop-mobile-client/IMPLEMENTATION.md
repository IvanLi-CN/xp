# 桌面与移动端客户端实现状态

> 当前有效规范仍以 `./SPEC.md` 为准；这里记录实现覆盖、分阶段交付规划、已知边界与风险，
> 避免将执行进度写入规范正文。

## Current Status

- Implementation: in progress
- Lifecycle: active
- Catalog note: macOS/Android

## Implementation Coverage

- `REQ-DMC-RUNTIME`：已完成核心与双端库接线（`crates/xp-transport` 通过 `server` feature 隔离
  `reality_tls::accept`、`rustls/aws_lc_rs` 与 `rcgen`，`crates/xp-client` 禁用 `tokio-rustls`
  默认特征改用纯 `ring`；`xp-client`、`xp-client-ui`、`xp-client-macos`、`xp-client-android`
  依赖树均已消除 `aws-lc-sys` 与 `rcgen`；`crates/xp-client/src/runtime.rs` 提供同进程
  `ClientRuntime`，`session.rs` 与 `unix_packet_io.rs` 提供共享会话与 Unix fd 数据面）。
- `REQ-DMC-UI-LICENSE`：已完成实现，待真机/窗口截图验证（`crates/xp-client-ui` 基于 Slint
  `1.19.1` 提供统一界面与平台钩子，`ui/about.slint` 顶层「关于」页内置官方 `AboutSlint` 组件并
  展示构建版本；界面文案清零「保护 / 安全 / 智能」等包装词，无默认本地管理 HTTP 端口；无头
  软件渲染测试通过，真实窗口截图尚未取得逐次授权）。
- `REQ-DMC-LOCAL-PROXY`：已完成核心实现（`crates/xp-client/src/local_proxy.rs` 落地回环
  `SOCKS5 CONNECT`、`HTTP/1.1 CONNECT` 与普通 HTTP 混合代理，显式以 `0x07` 拒绝
  `UDP ASSOCIATE`；`routing_parse.rs`/`routing.rs` 保留 `no-resolve` 并由
  `CompiledRouting::decide_async` 按规则顺序惰性调用受控 `Resolver`；
  `dispatch::direct_connect` 支持受保护域名拨号并共享 `Metrics` 记账）。
- `REQ-DMC-SOCKET-PROTECT`：已完成协议栈与平台桥接代码（`xp-proxy-core::socket_protect` 提供
  `SocketProtector`、`FnSocketProtector`、`InterfaceSocketProtector` 与
  `IfIndexSocketProtector`，覆盖 `xp-transport` TCP、`xp-proxy-core` `Hysteria2` QUIC UDP
  （`Client::connect_with_protector`）、引导 DNS、`direct_connect` 及
  `fetch.rs`/`fetch_protected.rs` 的 `no_proxy` 受保护拉取；解除 `config.rs`/`daemon_util.rs`
  中 `Hysteria2` 与 `wan_iface` 互斥；`health.rs` 代理成员探测直接经候选隧道传主机名、仅
  `DIRECT` 探测走受保护直连解析；macOS `net_route` `IfIndexSocketProtector` 与 Android
  `AndroidSocketProtector`（fail-closed 调用 `VpnService.protect(fd)`）已落地；待真实 Wi-Fi/
  Android 设备联调）。
- `REQ-DMC-MACOS`：已完成代码与本地打包，待实机提权与窗口验证（`crates/xp-client-macos` 落地
  `SystemTrayIcon` 菜单栏常驻与关窗隐藏、Dock 策略切换、`networksetup` 系统代理快照保存与
  恢复、`keychain.rs` 凭据封装、`xp-tun-helper` 最小化 `launchd` helper 经 `SCM_RIGHTS` 移交
  `utun` fd 与断连回滚；`packaging/macos/` 与 `scripts/macos/{build-app,run-app,render-cask}`
  提供 `.app` 与 Homebrew Cask 打包；未在自动测试中修改宿主真实代理/路由/DNS/Keychain）。
- `REQ-DMC-ANDROID`：已完成单进程 Rust/Kotlin 宿主代码，待 NDK 构建与真机验证
  （`crates/xp-client-android` 提供 `SingleProcessAndroidEngine`、`AndroidSocketProtector` 与
  JNI `android_main`，`android/` Gradle 工程包含无 `android:process` 的 `MainActivity`、
  `XpVpnService`（含 `onStartCommand` 幂等 `nativeInit`、`onRevoke` 与 `NetworkCallback`）及
  `XpTileService`，`scripts/android/build-apk.sh` 提供 `cargo-ndk` 构建流与 `aws-lc-sys`
  防泄漏门禁；当前 macOS 构建机缺少 `cargo-ndk`、`ANDROID_NDK_HOME` 与 `gradle`）。
- `REQ-DMC-CONFIG-SUB`：已完成核心与 macOS/Android 接线（`ProjectionDocument`/`ProjectionState`
  补齐 `quota{}` 反序列化、持久化缓存与切换 Mihomo 时清空；`ClientConfig` 保持
  `schema_version: 1` 兼容并支持可选 `ingress` 块；`store::ensure_device_id` 落地原子 `0600`
  持久化；macOS Keychain 与 Android 应用私有沙箱路径已接入，Keychain 实机读写待人工确认）。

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

- 已在 macOS `x86_64` 宿主通过的验证：
  - `VER-DMC-BUILD-DEPS`：`cargo tree -p <crate> -i aws-lc-sys` 与 `rcgen` 在 `xp-client`、
    `xp-client-ui`、`xp-client-macos` 与 `xp-client-android` 均返回无匹配包；
    `xp-transport --no-default-features` 及 7 个 crate 的 `clippy --all-targets -- -D warnings`
    零告警通过；`ui/about.slint` 内置 `AboutSlint`，`xp-client-ui` 无头软件渲染测试（1/1）与
    `XP.app` `--check-bundle`（`0.2.0`）通过。
  - `VER-DMC-INGRESS-PROTECT`：`xp-proxy-core`（116/116）、`xp-transport`（15/15）与
    `xp-client`（183/183）覆盖回环混合代理（`SOCKS5`/`HTTP`）、`UDP ASSOCIATE` `0x07` 拒绝、
    域名规则零 DNS 命中、`no-resolve` 惰性内置 `Resolver`、`Direct` 域名拨号、共享
    `Metrics`、隧道内候选健康探测、`Hysteria2` 与 `SocketProtector` 共存及 `no_proxy`
    fail-closed 受保护拉取。
  - `VER-DMC-CONFIG-PROJECTION`：`xp-client` 验证 `0600` 原子 `config.json`/`device-id`、
    `X-XP-Client-Device`/`X-XP-Client-Version` 请求头、失败保留旧集合、空集合权威停流、
    `quota.limits[]` 持久化与切换 Mihomo 清空及旧版 `schema_version: 1` 兼容。
  - `VER-DMC-MACOS-HOST`（宿主自动化子集）：`xp-client-macos`（5/5）验证 mock runner 下的
    `networksetup` 快照保存/恢复、`net_route` 接口解析、`xp-tun-helper` 对端 UID 拒绝及
    `SCM_RIGHTS` fd 移交与断连回滚；`scripts/macos/build-app.sh` 与 `render-cask.sh` 通过。
  - `VER-DMC-ANDROID-DEVICE`（宿主单测子集）：`xp-client-android`（3/3）验证
    `AndroidSocketProtector` fail-closed、单进程 Activity 解绑/重绑与 `onRevoke` 生命周期及
    `AndroidManifest.xml` 无 `android:process` 子进程。
- 待外部环境或授权后补齐的验证：
  - Android 交叉编译（`scripts/android/build-apk.sh`）与 API 26+ 真机/模拟器验证
    （`VER-DMC-ANDROID-DEVICE`）：当前 macOS 构建机缺少 `cargo-ndk`、`ANDROID_NDK_HOME` 与
    `gradle`。
  - macOS 真实 `networksetup` Wi-Fi 系统代理切换与崩溃恢复、root `launchd` `xp-tun-helper`
    实机 `utun` 路由/DNS 切换及真实 Keychain 弹窗验证（`VER-DMC-MACOS-HOST`）：自动化测试未
    修改宿主网络或 Keychain。
  - macOS 真实 WindowServer 界面截图（`XP.app` 主窗口 / 菜单栏）：需主人逐次明确授权
    `target_program` 与 `capture_scope`。

## Related Changes

- Commit `04642117`：提交 ADR `0056`/`0057`、`GLOSSARY.md` 术语及本主题初始规范。
- Commit `94ddd7b3`：第 1 阶段核心底座（`xp-transport/server` 隔离、`socket_protect`、
  `local_proxy`、`runtime` 与 `ProjectionQuota` 持久化）。
- Commit `1f950a51`：第 2 阶段 Slint 共享界面、`xp-client-macos` 系统代理壳与 `.app`/Cask
  打包脚本。
- Commit `7d88e8a3`：第 3 阶段 macOS `Privileged TUN Helper`、`SCM_RIGHTS` `utun` fd 移交与
  `net_route` 上联保护。
- Android 单进程 `VpnService` 宿主与规范同步：新增 `crates/xp-client-android`、`android/`
  Kotlin/Gradle 工程与 `scripts/android/build-apk.sh`。

## References

- `./SPEC.md`
- `./HISTORY.md`
- `../../adr/0056-in-process-slint-client-shell.md`
- `../../adr/0057-client-ingress-modes-and-socket-protection.md`
