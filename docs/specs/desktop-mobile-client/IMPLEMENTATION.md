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
  `1.19.1` 提供统一界面与平台钩子，`build.rs` 每次构建同时校验 `app.slint` 与
  `app_android.slint`，`ui/about.slint` 顶层「关于」页内置官方 `AboutSlint` 组件并展示构建版本；
  `theme_mode`、`close_to_tray`、`hide_dock_icon`、`launch_at_login` 与 `low_memory_hard` 均通过
  `ingress` 块持久化落盘并联动宿主钩子；界面文案清零「保护 / 安全 / 智能」等包装词，无默认本地
  管理 HTTP 端口；无头软件渲染测试通过，真实窗口截图尚未取得逐次授权）。
- `REQ-DMC-LOCAL-PROXY`：已完成核心实现（`crates/xp-client/src/local_proxy.rs` 落地回环
  `SOCKS5 CONNECT`、`HTTP/1.1 CONNECT` 与普通 HTTP 混合代理，显式以 `0x07` 拒绝
  `UDP ASSOCIATE`；`routing_parse.rs`/`routing.rs` 保留 `no-resolve` 并由
  `CompiledRouting::decide_async` 按规则顺序惰性调用受控 `Resolver`；
  `dispatch::direct_connect` 支持受保护域名拨号并共享 `Metrics` 记账）。
- `REQ-DMC-SOCKET-PROTECT`：已完成协议栈与平台桥接代码（`xp-proxy-core::socket_protect` 提供
  `SocketProtector`、`FnSocketProtector`、`InterfaceSocketProtector` 与
  `IfIndexSocketProtector`，覆盖 `xp-transport` TCP、`xp-proxy-core` `Hysteria2` QUIC UDP
  （`Client::connect_with_protector`）、引导 DNS、`direct_connect` 及
  `fetch.rs`/`fetch_protected.rs` 的 `no_proxy` 受保护拉取；终端 `DnsConfig` 使用 Mihomo 字段：
  `nameserver` 默认 `223.5.5.5:53`，终端默认配置显式设置 `fallback: 1.1.1.1:53`，
  `proxy-server-nameserver`/`direct-nameserver` 默认 `223.5.5.5:53`；旧 `upstream`/
  `bootstrap_upstream` 仅作迁移输入；解除 `config.rs`/`daemon_util.rs` 中 `Hysteria2` 与
  `wan_iface` 互斥；`health.rs` 代理成员探测直接经候选隧道传主机名、仅 `DIRECT` 探测走受保护
  直连解析；macOS `net_route` `IfIndexSocketProtector`（含 3 秒物理上联变化监听与连接池刷新）
  与 Android `AndroidSocketProtector`（fail-closed 调用 `VpnService.protect(fd)`）已落地；待
  真实 Wi-Fi/Android 设备联调）。
- `REQ-DMC-MACOS`：已完成代码加固、打包、隔离沙盒 E2E 冒烟、Dock 重开崩溃修复、
  `System Proxy Mode` 实机运行验证与 root `xp-tun-helper` 实机安装校验；`TUN Mode`
  实机国内分流稳定性仍属实验阶段，已延后至后续迭代（`crates/xp-client-macos` 落地
  `SystemTrayIcon` 菜单栏常驻、关窗隐藏、托盘与重开前台激活
  （`activateIgnoringOtherApps` + `applicationShouldHandleReopen:hasVisibleWindows:` 返回 `NO`
  且窗口恢复交由 Slint/winit + `LSMultipleInstancesProhibited` + 禁用 AppKit
  `NSPersistentUIRestorer` 状态恢复）、Dock 策略切换、`LaunchAgents` 开机自启（自定义
  `--config` 与沙盒参数下跳过写入）、损坏 `config.json` 隔离回退默认配置、异步
  `SIGINT`/`SIGTERM` 清理退出（避免 Tokio 工作线程嵌套 `block_on`）、
  `networksetup -listnetworkserviceorder` 活跃物理硬件服务解析（排除 `Tailscale` 等空设备虚拟
  服务）、`keychain.rs` `security -i` stdin 传密（无 `argv` 泄密）与 `delete_secret`、
  `xp-tun-helper` 最小化 `launchd` helper 经 `SCM_RIGHTS` 移交 `utun` fd；`TUN Mode` 上行绑定
  失败或检测到其他分流 `utun*`（即使 `default` 仍指向物理网卡）时均通过
  `FailClosedSocketProtector` 与 `RouteDnsOps::preflight()` 提前拒绝建链且不分配 `utun`；
  `OsRouteDnsOps` 采用 `10.0.0.2 <-> 10.0.0.1`（`netmask 255.255.255.252`）点对点地址，安装
  Darwin 安全的 8 段非零前缀路由（`1.0.0.0/8`..`128.0.0.0/1`，规避 `0.0.0.0/1` 在 XNU 基数树
  碰撞 `0.0.0.0/0` 导致 `IP_BOUND_IF` 返回 `ENETUNREACH`）；DNS 改为通过
  `macos_dns::ScDynamicStoreDnsRegistrar` 向 `SCDynamicStore` 写入非作用域临时通配解析器
  （随连接/进程退出 `CFRelease` 自动撤除），仅在 `recover_stale()` 保留旧版
  `dns-snapshot.json` 恢复兼容；所有 `route -n delete` 均经 `delete_owned_split_route` 先通过
  `route -n get` 校验归属 `10.0.0.1`/自身 `utun`（规避 macOS BSD `route delete` 忽略不匹配
  网关误删他人分流路由）并移除错误的 `lo0` 主机路由；`TUN Mode` 下同步尽力监听
  `127.0.0.1:7890`（不启系统代理）保持既有代理客户端连续性；`helper_install.rs` 自动检测已
  安装 helper 二进制差异并在启动 `TUN Mode` 时提示升级，`xp-client-ui` 在切换期间锁定菜单并
  强制重同步原生 `CheckMenuItem` 勾选态、任意失败步骤回退并恢复原已连接模式；
  `--install-tun-helper`/`--tun-helper-status` 与 `scripts/macos/{install,uninstall}-tun-helper.sh`
  （非 TTY 回退 `osascript`）将 helper 安装至 `/Library/PrivilegedHelperTools`
  （`root:wheel 0755`）；`scripts/macos/generate-app-icon.py` 与 `build-app.sh --release --archive`
  生成 `AppIcon.icns`、`XP.app` 与 zip 归档并配合 `render-cask.sh` 输出 Homebrew Cask；未在自动
  测试中修改宿主真实代理/路由/DNS/Keychain）。
- `REQ-DMC-ANDROID`：已完成单进程 Rust/Kotlin 宿主、JNI 全链路接线、滚动日志初始化、NDK r30 双
  ABI APK 构建与 Android 13（API 33、`arm64-v8a`）/ Android 16（API 36、`arm64-v8a`）真机运行验证
  （`crates/xp-client-android` 无条件编译 `jni_bridge.rs` 与 `AndroidPlatformHooks`，由
  `UiController` 通过 `MainActivity` JNI 回调拉起 VPN 授权、启停、重载与剪贴板，在
  `android_main` 与 `nativeInit` 初始化 `<files_dir>/xp-client.log` 滚动日志，并在
  `jni_bridge.rs` 中清理待处理 Java 异常及输出 `nativeStartVpn` 错误日志；
  `SingleProcessAndroidEngine` 隔离损坏 `config.json` 为 `config.json.corrupt` 并回退默认配置，
  通过 `block_on_session` 与 worker 异步 `emit_snapshot` 避免 Tokio 工作线程嵌套 `block_on`
  触发 `SIGABRT`，冷启动遵循持久化 `low_memory_hard`；`xp-client-ui` `actions_prefs.rs` 在
  `on_save_disallowed_apps` 回调前释放会话锁，且 `app_android.slint` 遵循
  `Window.safe-area-insets` 避让状态栏与挖孔，并通过 `FocusScope` 处理 Android `Key.Back`
  按下/抬起成对消费及子页/标签切页焦点恢复（仅根页或未配置引导页退回桌面）；
  `NativeBridge.kt` 在加载原生库前设置 `SLINT_FONT_PATH`（优先 `Roboto` 与简体/泛 CJK 字体，
  避开 ColorOS 等 ROM 将 `zh-Hant` 指向繁体子集导致 `fontique 0.12` 漏显简体字），并在
  `jni_bridge.rs` 的 `resolve_android_slint_font_path` 保持同一候选列表供单测校验；
  `XpVpnService` 在 API 29+ 通过 `NativeBridge.nativeReserveLocalProxyPort` 预绑定
  `127.0.0.1:0` 回环混合代理并在 `VpnService.Builder.setHttpProxy` 注册（排除
  `localhost`/`127.0.0.1`/`::1`），防止底层 Wi-Fi 手动 `HttpProxy` 旁路节点分流；采用后台单线程
  `ExecutorService` + 代次号避免主线程 ANR，在 API 34+ 传递
  `FOREGROUND_SERVICE_TYPE_SPECIAL_USE`，常驻通知提供应用内 `PendingIntent`「断开」按钮，使用
  `10.0.0.2/30` 与 DNS `10.0.0.1`，并在 `NetworkCallback` 中过滤 `NET_CAPABILITY_NOT_VPN`
  去重防风暴；`XpTileService` 在 API 34+ 改用 `PendingIntent` 版 `startActivityAndCollapse`；
  `scripts/android/build-apk.sh` 强制 NDK r30+ 与 `llvm-nm` 未定义 C++ ABI 符号检查）。
- `REQ-DMC-CONFIG-SUB`：已完成核心与 macOS/Android 接线（`ProjectionDocument`/`ProjectionState`
  补齐 `quota{}` 反序列化、持久化缓存与切换 Mihomo 时清空；`ClientConfig` 保持
  `schema_version: 1` 兼容并支持可选 `ingress` 块；`store::ensure_device_id` 落地原子 `0600`
  持久化；macOS Keychain 与 Android 应用私有沙箱路径已接入，Keychain 实机读写待人工确认）。
- `REQ-DMC-DNS`：核心已实现（ADR 0062：Mihomo 字段与旧字段迁移、三角色解析器与上游直连/
  `#RULES`/代理 TCP、`redir-host` 映射与 `fake-ip` 池、TUN/本地代理 `preHandle` 与
  TLS/HTTP1/HTTP2 嗅探、`RuleHost`、热重载、profile 显式导入、流级日志与 `client_log` 路径重建）。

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
5. **Mihomo DNS 与嗅探对齐（ADR 0062）**：落地 Mihomo 字段配置与旧字段迁移、`DefaultResolver`/`DirectHostResolver`/
   `ProxyServerHostResolver` 三角色、上游默认直连与 `#RULES`/代理 DNS-over-TCP、`redir-host` 映射与 `fake-ip` 池、TUN/混
   合代理 `preHandle` 与 TCP TLS/HTTP 嗅探、`RuleHost` 与 GEOIP 解析语义、DNS/嗅探热重载、Mihomo profile `dns`/
   `sniffer` 显式导入、流级决策日志与 `client_log` 路径重建。

## Known Boundaries and Risks

- **仅代理 TCP，不做非 DNS UDP 中继与 QUIC 嗅探**：沿用 OpenWrt 客户端策略，非 DNS UDP 不中继（强依赖原生 UDP 的游戏与实时语音暂不可用）；DNS 上游与
  域名还原按 ADR 0062 的 preHandle/嗅探执行，后续如需 UDP 中继应作为独立主题设计。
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

- `VER-DMC-DNS`（ADR 0062）：已实现并通过 `cargo test -p xp-client --lib`（377 passed）、
  `cargo clippy --all-targets -D warnings` 与 style budget；覆盖 fallback-filter、三角色解析器、
  fake-ip/redir-host、TUN/本地代理嗅探、profile 导入、热重载与流级日志/路径重建。
  降级到不支持 ADR 0062 的旧客户端前需恢复 `dns.upstream`/`dns.bootstrap_upstream`/
  `dns.cache_entries` 并移除 `sniffer`/`diagnostics.flow_decisions`/
  `subscription.import_profile_network`。
- 已在 macOS `x86_64` 宿主通过的验证：
  - `VER-DMC-BUILD-DEPS`：`cargo tree -p <crate> -i aws-lc-sys` 与 `rcgen` 在 `xp-client`、
    `xp-client-ui`、`xp-client-macos` 与 `xp-client-android` 均返回无匹配包；
    `xp-transport --no-default-features` 及 7 个 crate 的 `clippy --all-targets -- -D warnings`
    零告警通过；`ui/about.slint` 内置 `AboutSlint`，`xp-client-ui`（3/3，含无头软件渲染、
    未配置冷启动进入 `OnboardView` 及直接加载 `app_android.slint` 的 `Key.Back` 回归测试）与
    `XP.app` `--check-bundle`（`0.2.0`）通过。
  - `VER-DMC-INGRESS-PROTECT`：`xp-proxy-core`（116/116）、`xp-transport`（17/17，含 `GOAWAY`
    坏连接摘除与 35 次完成探测零 `too_many_resets` 回归）与 `xp-client`（198/198）覆盖回环混合
    代理（`SOCKS5`/`HTTP` 及预绑定 `spawn_with_listener` 移交）、`UDP ASSOCIATE` `0x07` 拒绝、
    域名规则零 DNS 命中、`no-resolve` 惰性内置 `Resolver`、`Direct` 域名拨号、共享 `Metrics`、
    隧道内真实 HTTP/HTTPS `HEAD` + `END_STREAM` 健康探测、流式并发探测与冷启动/健康节点单次
    确认重试、仅限手动固定 `Select` 组参与的冷启动优先级屏障（消除 `Fallback` 瞬时抢占）、
    `RealityPool` XMUX 并发/心跳（`4` 连接 × `16` 并发、`10s` `PING`、OS TCP keepalive）及坏
    连接重拨、`Rule` 模式健康感知 `dns_route()` 与 `1.8s` 备用节点池故障转移（不回退直连）、
    `SVCB`/`HTTPS`（`QTYPE 64`/`65`）即时空 `NOERROR`、引导 DNS `AAAA` `NODATA` 短路与受保护
    TCP:53/备用 DNS 回退、按 hostname 并行去重节点解析、运行态 `SessionView` 复用
    `CompiledRouting`/`HealthRegistry` 与 `https://` 探测延迟展示、`Hysteria2` 与
    `SocketProtector` 共存、`no_proxy` fail-closed 受保护拉取、Mihomo `dialer-proxy` 链式节点
    过滤、`hidden: true` 内部组筛选、未固定策略组跳过空 `REJECT` 子组（保留显式 `REJECT`）及
    首页主 `Select` 组摘要、进程内 `SS2022` 系统代理端到端往返、`UtunPacketIo`
    `10.0.0.2/30 <-> 10.0.0.1/30` 隧道 DNS `DomainAssociation` + `SS2022` 端到端往返，以及
    持久化壳偏好与 `hard` 档位切换校验。
  - `VER-DMC-CONFIG-PROJECTION`：`xp-client` 验证 `0600` 原子 `config.json`/`device-id`、
    `X-XP-Client-Device`/`X-XP-Client-Version` 请求头、失败保留旧集合、空集合权威停流、
    `quota.limits[]` 持久化与切换 Mihomo 清空及旧版 `schema_version: 1` 兼容。
  - `VER-DMC-MACOS-HOST`（宿主自动化、沙盒冒烟与 root helper 实机安装子集）：`xp-client-macos`
    （21/21）验证 mock runner 下的 `networksetup -listnetworkserviceorder` 活跃物理服务解析
    （跳过 `Tailscale` 与禁用项）、快照保存/恢复、`FailClosedSocketProtector` 与 `utun*` 提示、
    跨分流 `utun` 检测（`detect_foreign_tun_route`）、`security -i` stdin 凭据读写删（无 `argv`
    泄密）与控制字符拒绝、损坏 `config.json` 隔离回退、reopen selector 类型编码校验、
    `xp-tun-helper` 对端 UID 拒绝、`SCM_RIGHTS` fd 移交、无 `lo0` 错误路由、归属校验后清理
    陈旧 `10.0.0.1` 分流路由、`preflight` 在分配 `utun` 前拒绝冲突且 `rollback`/`recover_stale`
    零误删他人 `route delete`、`10.0.0.2 <-> 10.0.0.1` 系统 DNS 接管/回滚与启动陈旧快照恢复、
    `helper_install` 提权脚本与取消错误映射以及 `LaunchAgents` 启停；
    `build-app.sh --release --archive`、`generate-app-icon.py`（`AppIcon.icns`、`icns` 魔数）、
    `plutil -lint`（`CFBundleIconFile=AppIcon`、`LSMultipleInstancesProhibited=true`）、
    `codesign --verify --deep --strict`、`XP-0.2.0-macos.zip` 与 `render-cask.sh`（`ruby -c`）
    均通过；在 `macOS 15.7.9 (x86_64)` 以 `open -a target/macos/XP.app --args --config ...`
    `SIGTERM` `0.05s` 优雅退出，且 `Wi-Fi` 代理与 `LaunchAgents` 均未被改动。已完成 root
    `launchd` `cc.ivanli.xp.tun-helper` 授权安装验证：
    `/Library/PrivilegedHelperTools/cc.ivanli.xp.tun-helper`（`root:wheel 0755`，与 `XP.app`
    内置二进制 SHA-256 一致）、`/Library/LaunchDaemons/cc.ivanli.xp.tun-helper.plist`
    （`root:wheel 0644`）、`/var/run/xp-tun-helper.sock`（`0600` 归属 `<allowed_uid>`）、
    `--tun-helper-status` 返回 `active: false`；在第三方分流 `utun`（`198.18.0.1`）运行下探测
    `open_tun` 立即返回 `route_apply_failed`，`1.1.1.1` 与 `128.0.0.1` 瞬时均保持原分流 `utun`
    零闪断，`Wi-Fi` 代理（`Enabled: No`）、DNS 与快照文件均未改动。修复 Dock 重开崩溃后复测：
    `"hide_dock_icon": false` 下连续 5 次 AppleEvent `reopen` 与 `open -a` 保持单 PID 且统一日志
    零 `NSInvalidArgumentException`/`HIExceptions`；在存在 CrashReporter 异常退出历史 plist
    条件下重跑隔离冒烟脚本（含 2 次 `reopen`），无阻塞弹窗并完整通过
    `PROXY`/`DIRECT`/`REJECT`/`SIGTERM`（`0.25s`）与宿主零改动校验。
  - `VER-DMC-ANDROID-DEVICE`（已通过构建门禁与多机型真机链路）：`xp-client-android`（9/9）
    覆盖 `AndroidSocketProtector` fail-closed、`AndroidPlatformHooks` 启停/恢复/排除列表重载/
    剪贴板委托、持久化 `low_memory_hard` 冷启动继承、损坏 `config.json` 隔离回退默认配置、
    Tokio worker 线程调用 `PlatformHooks`（含已挂载 `ui_observer` 与无回调回退 `stop_vpn`）无
    嵌套 `block_on` panic、单进程 Activity 解绑/重绑与 `onRevoke` 生命周期、预绑定回环代理
    端口移交 `ClientSession` 并在 `stop_vpn` 时回收、`AndroidManifest.xml` 无
    `android:process` 子进程声明，以及 ColorOS/AOSP 简体中文 `SLINT_FONT_PATH` 候选解析；已在
    `agent-vm` 与 macOS `x86_64` 本地工具链（Rust `1.96.0`，`cargo-ndk 4.1.2`，NDK
    `30.0.16248370` Clang 21，SDK 35，Gradle `8.11.1`，Temurin JDK 17）通过
    `scripts/android/build-apk.sh`（含 NDK r30+ 与 `llvm-nm` 未定义 C++ ABI 符号门禁）与
    `gradle assembleDebug` 产出双 ABI APK（`arm64-v8a` `LOAD` 段均为 16 KB `2**14` 对齐）。
    在 Android 13（API 33、`arm64-v8a`）完成端到端校验：单进程冷启动、Slint `Skia (OpenGL)` 触控
    拉起 `VpnService.prepare` 与 `tun0`（`10.0.0.2/30`，DNS `10.0.0.1`，`mtu=1420`）、
    `xp_vpn_channel` 前台通知、真实 `xp-proxy` `SS2022` 三域名规则分流与回桌面保活。随后在
    Android 16（API 36、`arm64-v8a`）完成线上格式 Mihomo 配置验证：多策略组与规则集零诊断错误
    冷启动、单进程上屏，加载 `SLINT_FONT_PATH` 简体/泛 CJK 字体，VPN 启动由 `46.3s` 降至
    `~2.0s–3.8s` 且节点域名并行解析无跳过；在底层 Wi-Fi 保留手动 `HttpProxy` 条件下，`tun0`
    注册回环 `HttpProxy: [127.0.0.1] <port>` 并通过 `VALIDATED` 校验，底层代理零旁路连接；
    交叉核验 `rule`/`global` 出口与国内 `DIRECT` 出口均与所选策略一致且零回退抖动。另完成系统
    集成闭环验证：
    - 通知权限与「断开」：冷启动弹出 `POST_NOTIFICATIONS` 授权框，授权后常驻 `id=1001` 通知
      （`category=service`、`vis=PUBLIC`），展开卡片点击「断开」即触发 `ACTION_STOP` 销毁
      `tun0` 并移除通知。
    - 控制中心快捷磁贴：添加 `XpTileService` 后热态面板常开连续点击完成 `XP · 已连接` →
      `XP · 未连接` → `XP · 已连接` 实时翻转与隧道启停。
    - Wi-Fi ↔ 蜂窝漫游与息屏保活：切至蜂窝网络与切回 Wi-Fi 后触发物理网络句柄切换并在毫秒级
      重解析唯一域名（零重复跳过）；`45s` `Dozing` 息屏后单进程与 `tun0` 存活，唤醒即恢复连通。
      长时间漫游重连后复核单进程与 `tun0`（`VALIDATED`、回环 `HttpProxy`）持续健康。
  - 待外部环境或授权后补齐的验证：
    - macOS 真实 `networksetup` Wi-Fi 系统代理切换与崩溃恢复、关闭其他分流 `utun` 后的
      `xp-tun-helper` 完整 `utun` 路由/DNS 接管与真实 Keychain 弹窗验证（`VER-DMC-MACOS-HOST`）：
      自动化测试与本次验证未修改宿主网络、其他 TUN 或 Keychain。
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
- Commit `92ef98c4`：Android 单进程 `VpnService` 宿主与规范同步（新增 `crates/xp-client-android`、
  `android/` Kotlin/Gradle 工程与 `scripts/android/build-apk.sh`）。
- Commit `82c468d2` / `7e401740` / `03a39e18` / `311d889d`：客户端基本功能加固（分离
  `bootstrap_upstream` 与隧道内 `dns.upstream`、持久化终端壳偏好与动态 `ResourceProfile`、
  将 `ClientRuntime` 切至 `10.0.0.1/30` 并新增 `SS2022` 系统代理与 `UtunPacketIo` TUN+DNS
  端到端测试；`xp-client-ui` 双端 `.slint` 编译检查与完整偏好/钩子接线；修复 macOS
  `OsRouteDnsOps` `lo0` 路由与 DNS 接管/回滚、补齐 `LaunchAgents`、`helper_install` 与
  物理上联监听；补齐 Android 宿主编译 JNI、`AndroidPlatformHooks`、`XpVpnService` 异步启动、
  `NET_CAPABILITY_NOT_VPN` 过滤、应用图标与 ProGuard 规则）。
- Android `bindgen` 锁定与 APK 构建验证：在 `Cargo.lock` 将 `bindgen 0.73.2` 的 `prettyplease`
  依赖升级为 `0.3.1`（匹配 `syn 3.0.10`，保留 `prost-build` 等使用的 `0.2.37`），
  `scripts/android/build-apk.sh` 增加 `--target aarch64-linux-android` `aws-lc-sys` 隔离校验、
  `ANDROID_JAR` 自动探测与 `cargo ndk ... build --locked`，修复 `jni_bridge.rs` `android_main`
  缺少 `slint::ComponentHandle` 导入。
- Android 真机加固与端到端验证：针对 `skia-bindings v0.157.0` 预编译
  库依赖 NDK r30 Clang 21 `std::__ndk1::__hash_memory` 的问题，在
  `scripts/android/build-apk.sh` 强制 NDK r30+ 与 `llvm-nm` 未定义 C++ ABI 符号门禁；修复
  `app_android.slint` `Window.safe-area-insets` 避让、损坏 `config.json` 隔离回退默认配置、
  Tokio worker 线程调用 `emit_snapshot()` 嵌套 `block_on` 导致的 `SIGABRT`（新增
  `block_on_session` 与异步 `emit_snapshot` 并补充回归单测）、`actions_prefs.rs` 提前释放会话
  锁、JNI 待处理异常清理、API 34+ `FOREGROUND_SERVICE_TYPE_SPECIAL_USE` 与 `XpTileService`
  `PendingIntent` 重载及通知栏「断开」操作，并在 Android 13（API 33）通过真实 `xp-proxy`
  `SS2022` 分流与后台保活验证。
- Android 返回手势与真实 Mihomo 配置修复（Commit `1a08af05`）：修复 `app_android.slint`
  `Key.Back` 按下/抬起消费与焦点恢复（含 `alt_platform_check.rs` 无头事件分发回归测试）及
  `app.slint` `return-screen` 语义对齐；无节点冷启动默认进入 `OnboardView`；过滤
  `dialer-proxy` 链式节点、在 UI/标签/计数中隐藏 `hidden: true` 内部策略组、修复 `compile_group`
  预固定首项导致未固定组落入空 `REJECT` 子组的问题（通过 `chosen_member_readonly` 同步 UI
  选中态与解析链）并在首页 `Rule` 模式下展示主 `Select` 入口策略组。
- REALITY H2 断流风暴、Rule 模式 DNS 故障转移、运行态健康视图与 ColorOS 字体修复（Commit
  `9ca69cc5`）：`health.rs` 改为隧道内真实 HTTP/HTTPS `HEAD` + `END_STREAM` 收尾并读响应 EOF，
  消除 `xp-proxy` `h2` 的 `too_many_resets` `GOAWAY` 与离线 Reality 假绿；`outbound.rs`/
  `config.rs` 补齐 OS TCP keepalive、`5s` H2 `PING` 超时、`GOAWAY`/IO 坏连接摘除与重拨、XMUX
  `4` 连接 × `16` 并发与 `10s` `PING`；`dispatch.rs`/`policy_probe.rs`/`routing.rs` 使 `Rule`
  模式隧道 DNS 跟随主策略组并跳过已知不健康节点，`connect_dns` 在 `1.8s` 超时/失败时切备用节点
  池（不回退直连）；`dns.rs` 对 `SVCB`/`HTTPS`（`QTYPE 64`/`65`）即时返回空 `NOERROR` 并在查询
  后半关闭；`session.rs`/`session_view.rs` 复用运行态 `CompiledRouting`/`HealthRegistry`（消除
  1 Hz 全量重编）并支持无 `url` 的 `Select` 组读取 `https://` 探测延迟；`NativeBridge.kt` 与
  `jni_bridge.rs` 在加载 Rust 库前设置 `SLINT_FONT_PATH` 规避 ColorOS `SysSans-Hant` 漏显简体字。
  已通过线上格式 Mihomo 配置压测与 Android 16（API 36）实机验证。
- Android VPN 回环 `HttpProxy` 覆盖与并行引导 DNS 修复（Commit `56fb5444`）：在
  `local_proxy.rs`/`runtime.rs`/`session.rs` 增加预绑定回环监听器移交，在 `engine.rs`/
  `jni_bridge.rs`/`NativeBridge.kt`/`XpVpnService.kt` 于 API 29+ `builder.establish()` 前预留
  `127.0.0.1:0` 并调用 `setHttpProxy`，消除底层 Wi-Fi 代理旁路节点分流；在 `dns.rs` 对 `AAAA`
  `NODATA` 与 `NXDOMAIN` 即时短路、收紧引导 UDP 超时至 `1.5s` 并补齐受保护 TCP:53 与备用公网
  DNS 回退，在 `config.rs` 以 `JoinSet` 并行去重解析端点地址。Android 16 实机验证代理与国内
  `DIRECT` 出口均与所选策略一致，零 Wi-Fi 代理旁路。
- Fallback 冷探活防抖与 Android 通知/磁贴/漫游修复（Commit `0c28b2d5`）：`policy_probe.rs` 仅将手动
  固定（`selected.is_some()`）的非 `GLOBAL` `Select` 组纳入优先探测集合，`health.rs` 改为
  `16` 并发流式 `JoinSet`、对冷启动/健康节点增加单次确认重试，并在冷启动屏障期间缓冲非优先
  结果；`config.rs` 改按小写 hostname 缓存并复用引导解析结果；`MainActivity.kt` 在 API 33+
  申请 `POST_NOTIFICATIONS`；`XpTileService.kt` 补充 `nativeInit`、`connecting` 状态及面板
  常开时 `activeInstance` 即时刷新；`XpVpnService.kt` 改用基于 `VALIDATED` 与传输优先级的物理
  网络表追踪 Wi-Fi ↔ 蜂窝切换并在建链/断开时联动磁贴。已在 Android 16 实机完成闭环验收。
- macOS 桌面端加固、`AppIcon.icns` 打包与隔离沙盒 E2E 冒烟（Commit `86d3e62f`）：针对审计发现的
  6 项缺口落地修复——`TUN Mode` 上行探测失败改用 `FailClosedSocketProtector` 阻断建链；
  `networksetup -listnetworkserviceorder` 仅选中活跃物理硬件服务（跳过 `Tailscale` 等空设备
  虚拟服务）并在 `route -n add` 前清理陈旧 `0.0.0.0/1`/`128.0.0.0/1`；`MacosKeychain` 改为
  `security -i` stdin 传密并补齐 `delete_secret` 与单测；`xp-client-ui`/`dock.rs` 补齐托盘
  前台激活与 `applicationShouldHandleReopen:hasVisibleWindows:` 重开回调；`xp-client-desktop`
  补齐损坏 `config.json` 隔离回退、`--no-host-network`/`--connect-on-start`、`SIGTERM` 清理
  及自定义 `--config` 跳过写入 `LaunchAgents`；新增 `scripts/macos/generate-app-icon.py`、
  `CFBundleIconFile=AppIcon`、`LSMultipleInstancesProhibited=true` 与 `build-app.sh --archive`
  归档。已在 `macOS 15.7.9 (x86_64)` 通过打包校验与隔离沙盒 `open -a XP.app` 冒烟测试。
- macOS 分流 `utun` 冲突防护、BSD `route delete` 归属校验与 root helper 实机安装（Commit
  `c7c0b27b`）：在 `net_route.rs` 新增 `parse_route_lookup` 与 `detect_foreign_tun_route`，识别
  `default` 仍指向物理网卡但 `1.1.1.1`/`128.0.0.1` 被他人 `utun*` 接管的情况；在
  `tun_helper.rs` 新增 `RouteDnsOps::preflight()`（分配 `utun` 前拒绝冲突且不触发 `rollback`）
  与 `delete_owned_split_route()`（仅在 `route -n get` 证明归属 `10.0.0.1`/自身 `utun` 时执行
  `route delete`，规避 macOS BSD `route delete` 忽略不匹配网关误删他人分流路由）；新增
  `TunHelperClient::status`、`--install-tun-helper`、`--tun-helper-status` 与
  `install-tun-helper.sh` 非 TTY `osascript` 回退。完成 `cc.ivanli.xp.tun-helper` 实机授权
  安装与第三方分流 `utun` 零闪断冲突拒绝验证。
- macOS 15 Dock 重开 `SIGABRT`、窗口恢复弹窗与异步信号清理修复（Commit `2e80536c`）：定位点击
  Dock 图标闪退根因——`dock::activate_foreground_app()` 对 `[NSApp windows][0]`
  （macOS 15 状态栏 / 输入法内部窗口）调用 `deminiaturize:` 抛出
  `NSInvalidArgumentException` 并跨 FFI 解栈跳过 `winit` `EventHandler` `RefCell` 的 `Drop`，
  下一帧触发 `SIGABRT`。修复改为仅调用 `activateIgnoringOtherApps:` 并使 `handle_reopen` 返回
  `OBJC_NO`（`ObjCBool` 适配 `arm64`/`x86_64`），窗口恢复统一经 Slint `set_minimized(false)` +
  `show()` 交由 `winit`；在 `MainWindow::new()` 前调用 `disable_window_state_restoration()`
  （`ApplePersistenceIgnoreState=YES`、`NSQuitAlwaysKeepsWindows=NO`）防止异常退出历史触发阻塞
  模态框；将 `SIGINT`/`SIGTERM` 清理改为 `Send` 安全的 `cleanup_before_exit_async` 避免嵌套
  `rt.block_on`。已通过 5 次连续 `reopen` 与保留 CrashReporter plist 的全套 `macos_smoke.py`。
- macOS `TUN Mode` 断网、10s 连接延迟与菜单栏勾选失步修复（Commit `c6aca08a` / `3eac3d8e`）：
  经实时统一日志与内核日志定位，（1）`0.0.0.0/1` 与 `default`（`0.0.0.0/0`）在 Darwin IPv4
  radix tree 键冲突，使 `IP_BOUND_IF = en0` 出站返回 `error: 51`（`ENETUNREACH`）；改用 8 段
  非零前缀路由 `1.0.0.0/8`..`128.0.0.0/1` 及 `netmask 255.255.255.252`。
  （2）`networksetup -setdnsservers` 将 `10.0.0.1` 绑定至 `en0` 作用域导致 `mDNSResponder`
  未向 `utun` 发任何 `:53` 包；新增 `crates/xp-client-macos/src/macos_dns.rs` 通过
  `SCDynamicStoreAddTemporaryValue` 注册非作用域临时通配解析器，并保留旧版
  `dns-snapshot.json` 的 `recover_stale()` 兼容清理。（3）`Netstack::new` 补充默认路由以回传
  非 `10.0.0.0/30` 源 IP 流量，`xp-client-desktop` 在 `TUN Mode` 尽力保留 `127.0.0.1:7890`
  回环监听，`helper_install.rs` 支持二进制差异自动提示升级。（4）`resolve_host_protected`
  改为并发查询 `A`/`AAAA` 并在 `A` 非空返回时即时短路（消除 `AAAA` 超时导致的约 `9s` 停滞），
  `tray.slint`/`apply.rs`/`actions.rs` 在切换中禁用变更项、强制重同步 `CheckMenuItem`
  勾选态并在任意切换失败时回退重连原模式。
- 复刻 Mihomo 官方策略组健康检查、`Direct` 域名直连解析、滚动日志与并发 helper 状态查询：
  经核对上游 `MetaCubeX/mihomo`（`Meta` 分支 `adapter/outboundgroup/`、
  `adapter/provider/healthcheck.go`、`adapter/adapter.go`）与内核日志定位断流
  根因——此前 `lazy` 缺省 `false`、`interval` 缺省 `30s`、跨组 `.min()` 拍平周期且缺少
  `onDialFailed` 与初始 `alive = true`；同时上游路由切换调用 `resolver.clear()` 误清空了
  `DomainAssociation`，`Direct` 域名误拨隧道 `1.1.1.1` 返回的海外 GeoDNS IP。修复涵盖：
  （1）`policy_groups.rs`/`policy_probe.rs`/`subscription_groups.rs`/`health.rs` 严格对齐
  `lazy: true`、`interval: 300s`、`max-failed-times: 5`、`alive_for_url` 默认 `true`、启动首测与
  `touch` 懒探活、仅探测直接成员当前出口（并发 10，移除探测重试与冷启动屏障）以及
  `onDialFailed`/`onDialSuccess` 触发重测。（2）`dns.rs` 新增 `clear_cache()`，在
  `health.rs`/`runtime.rs` 切换上游路由时保留未过期的 `DomainAssociation`。（3）`dispatch.rs`/
  `netstack.rs`/`local_proxy.rs` 对已知域名命中 `Direct` 优先经受保护引导 DNS 解析直连，仅在
  解析失败时回退既有 IP。（4）新增 `client_log.rs`（`0700` 目录/`0600` 文件、2 MiB 单备份轮转，
  未初始化时回退 stderr）接入 `xp-client-desktop`（`~/Library/Logs/xp-client/xp-client.log`），
  并将 `tun_helper.rs::run_helper_server` 改为多线程共享会话状态以支持 `TUN` 活跃期非阻塞
  `--tun-helper-status` 与 `already_open` 拒绝。已通过 4 个客户端 crate 测试（`xp-client`
  207/207、`xp-client-macos` 23/23、`xp-client-android` 9/9、`xp-client-ui` 3/3）及
  `check-style-budget.py`。
- `DIRECT` HTTP/HTTPS 健康探测对齐、Android 滚动日志接线与发布包复核：`health.rs` 新增
  `probe_direct_address`，使 `DIRECT` 成员与代理成员同样完成完整 TLS/HTTP `HEAD` 探测
  （对齐官方 Mihomo `Direct.URLTest`，避免裸 TCP SYN-ACK 误判国内网络直连健康），并在 `run()`
  中快照全部动态策略组以记录共享测试 URL 引发的间接切换；`jni_bridge.rs` 在 `android_main` 与
  `nativeInit` 接入 `xp-client.log` 滚动日志；`.gitignore` 忽略 Android 构建产物。已通过 NDK
  r30 构建双 ABI release APK（含 `aws-lc-sys` 隔离与 `llvm-nm` C++ ABI 检查），在 Android 16
  （`arm64-v8a`）完成原位安装与快捷磁贴、`tun0`/`HttpProxy`、`PROXY`/`DIRECT`/`REJECT`、
  返回退出 `Activity` 后进程与隧道存活及零崩溃日志验证。macOS `TUN Mode` 国内分流稳定性保持
  实验标记并延后至后续阶段。
- 代码审查安全、并发、FFI 与仓库卫生加固：完成 PR #594 并行审查全部发现项修复——
  `helper_install.rs` 移除可预测 `/tmp` plist 与 heredoc，改用路径控制字符校验、XML 转义及
  `/Library/LaunchDaemons` 下 `mktemp` + Base64 原子安装（`xp-client-desktop` 同步校验
  `XP_TUN_HELPER_SOCK`）；`fetch.rs` 对全部 `reqwest::Error` 调用 `without_url` 并于
  `actions_prefs.rs`/`.slint` 退出或导入成功后清空 `import-input`；`local_proxy.rs` 用
  `JoinSet` 跟踪并中止活跃 handler，将双向转发改为 `try_join!` 错误即时取消；`runtime.rs`
  延迟 spawn `health_task` 至本地代理绑定成功后；`session.rs` 的 `apply_imported_document`
  在 `runtime.reload` 失败时回滚磁盘并保留内存配置；`health.rs` 移除 IP 字面量 `https://`
  裸 TCP 短路，统一走完整 TLS + `HEAD` 校验；`tun_helper.rs` 的 `recover_stale()` 无条件执行
  归属核验清理并改用 `route -n get -net <cidr>` 精确前缀核验，`xp-client-desktop` 监测
  helper 控制流 EOF 并用 `spawn_blocking` 追踪 `(interface, ifindex, gateway)` 及休眠唤醒；
  `keychain.rs` 改用 `xphex:` 十六进制编码经 `security -i` 传密且区分未找到与锁定/权限错误；
  `system_proxy.rs` 支持 `enable_for` 部分失败自动回滚与恢复时跳过已拔出网卡；
  `xp-client-ui` 以共享 `Arc<Mutex<Option<Weak<AppTray>>>>` 同步托盘、1 Hz 刷新改为
  `try_lock` 并保留实时 `connecting`，且将交互式 `on_prepare_ingress` 移出 `session.lock()`；
  Android `jni_bridge.rs`/`engine.rs`/`XpVpnService.kt` 立即接管 `OwnedFd`、以 `is_same_object`
  保护 `nativeDetachActivity`、将启停/关闭序列化至 `vpnExecutor` 并消除主线程 ANR、守卫
  `RejectedExecutionException` 与后台 `startForeground`、补齐 `onLinkPropertiesChanged` 与
  `GLOBAL_ENGINE_INIT` 初始化互斥、JNI `with_local_frame` 与非空状态回退；`scm_rights.rs`
  补齐 `cmsg_len`/`MSG_CTRUNC`/`EINTR`/`xucred` 长度校验、`run_helper_server` 加 `umask(0o177)`
  并检查 `lchown` 返回值；`dock.rs` 对齐 `ObjCBool` 与 `objc_autoreleasePool`；统一
  `xp-client` 与 Gradle `versionName` 至 `0.2.0`，同步 `docs/specs/openwrt-client/SPEC.md`，
  清理测试与文档中的私人地址及验收记录，并在 `check-style-budget.py` 跳过 Android 生成目录。

## References

- `./SPEC.md`
- `./HISTORY.md`
- `../../adr/0056-in-process-slint-client-shell.md`
- `../../adr/0057-client-ingress-modes-and-socket-protection.md`
