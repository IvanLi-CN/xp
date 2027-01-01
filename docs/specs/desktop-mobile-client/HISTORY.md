# 桌面与移动端客户端主题历史

> 这里记录主题局部生命周期、替换、兼容性与必要背景；完整架构取舍保留在 `docs/adr/`。规范正文
> 仍以 `./SPEC.md` 为准。

## Lifecycle / Compatibility

- 2026-12-26：新增主题 `desktop-mobile-client`（`active`、`not started`），在既有
  `openwrt-client` 与 `managed-client` 合同之上扩展 macOS 与 Android 终端客户端边界。
- 2027-01-01：合同更新，新增 [ADR 0062](../../adr/0062-client-mihomo-dns-and-sniffing.md) 并同步 `REQ-DMC-DNS`/
  `VER-DMC-DNS`；`dns` 字段改为 Mihomo 语义（旧 `upstream`/`bootstrap_upstream`/`cache_entries` 仅迁移读取），
  `sniffer`、`diagnostics.flow_decisions` 与 `subscription.import_profile_network` 为新合同。实现尚未交付，当前行为仍以
  ADR 0049/0054 旧契约运行；降级到旧版客户端前需恢复旧 `dns.upstream`/`dns.bootstrap_upstream`/`dns.cache_entries` 字段，
  旧二进制同时要求 `dns.upstream` 与 `dns.cache_entries`。
- 保持 OpenWrt `--role daemon|core` 双进程、控制协议与自升级模型不变，不破坏既有路由器交付。
- 保持 `GET /api/sub/{subscription_token}/xp-client` 投影契约不变，终端客户端直接作为既有
  `Managed Client` 消费者接入。

## Replacements / Background

- 经过候选方案对比，排除 WebView 壳（Tauri）、双原生 UI（SwiftUI + Jetpack Compose +
  UniFFI）、无官方 Android 后端的 `GPUI`、引入第三生态的 Flutter 以及 GPL 传染风险的第三方
  内核，收敛为纯 Rust `xp-client` + **Slint** 同进程形态。
- 相关架构决策已固化至：
  - [ADR 0056](../../adr/0056-in-process-slint-client-shell.md)：同进程 Slint 界面壳、
    `aws_lc_rs` 服务端 feature 隔离与 Royalty-free v2.0 许可义务。
  - [ADR 0057](../../adr/0057-client-ingress-modes-and-socket-protection.md)：本地混合代理与
    `TUN Mode` 分层入口、跨平台 `SocketProtector` 与 macOS 可选 `Privileged TUN Helper`。
  - [ADR 0062](../../adr/0062-client-mihomo-dns-and-sniffing.md)：rule 模式 DNS 上游默认直连与分流解析、
    `enhanced-mode`（`fake-ip`/`redir-host`/`normal`）、映射与 TTL 解耦、规则匹配前 TCP 嗅探、解析器三角色、Mihomo profile
    `dns`/`sniffer` 显式导入与流级诊断；取代 ADR 0049 第 3/4 条、第 6 条引导路径、第 7 条与 ADR 0054 第 6 条及第 2 条
    中的 `Reject` 时序约束。
- 同步在 `GLOSSARY.md` 新增 `Client Ingress Mode`、`Socket Protection` 与
  `Privileged TUN Helper` 术语定义；ADR 0062 同步新增 `DNS Enhanced Mode`、`Redir-Host Mapping`、`Fake-IP`、
  `Sniffer`、`Rule Host` 与三种解析器角色术语。

## Related Changes

- 合同更新（2027-01-01）：新增 ADR 0062，同步 `desktop-mobile-client` 与 `openwrt-client` 的
  SPEC/IMPLEMENTATION/HISTORY 及 `GLOSSARY.md`；实现待后续阶段交付。
- Commit `04642117`：提交 ADR `0056`/`0057`、`GLOSSARY.md` 术语及本主题初始规范。
- 交互设计稿迭代至方向 A「静谧青岚」v5 并获批准：去除「保护 / 安全 / 智能」等包装词，补齐
  Mihomo 策略组 DAG（含 `GLOBAL`）、无损本地原始规则编辑器、`rule-providers`、诊断视图与
  `MATCH` 遮蔽提示。
- Commit `94ddd7b3`（第 1 阶段核心底座）：隔离 `xp-transport/server` 依赖与 `tokio-rustls`
  纯 `ring` 特性，新增 `xp-proxy-core::socket_protect` 与 `Hysteria2`
  `connect_with_protector`，落地 `xp-client` 的 `fetch_protected.rs`、`local_proxy.rs`、
  `runtime.rs` 及 `ProjectionQuota` 持久化缓存。
- Commit `1f950a51`（第 2 阶段共享 UI 与 macOS 系统代理）：新增 `xp-client-ui`（Slint
  `1.19.1` 共享界面、`AboutSlint` 署名与 `SystemTrayIcon`）与 `xp-client-macos`（免提权
  `networksetup` 系统代理快照保存/恢复、Keychain 封装与 `.app`/Cask 打包脚本），导出
  `xp-client` 的 `unix_packet_io.rs` 与 `session.rs`。
- Commit `7d88e8a3`（第 3 阶段 macOS `Privileged TUN Helper`）：拆分 `xp-client-ui` 的
  `actions.rs`，新增 `xp-tun-helper`、`scm_rights.rs`、`net_route.rs`、`dock.rs` 与
  `launchd` plist，经 `SCM_RIGHTS` 将 `utun` fd 移交主进程并在断开时确定性回滚。
- Commit `92ef98c4`（Android 单进程 `VpnService` 宿主）：新增 `crates/xp-client-android`、
  `android/` Kotlin/Gradle 工程与 `scripts/android/build-apk.sh`，保持 `MainActivity`、
  `XpVpnService` 与 `XpTileService` 共享默认应用进程。
- Commit `82c468d2` / `7e401740` / `03a39e18` / `311d889d`：客户端基本功能加固（分离引导
  DNS（默认 `223.5.5.5:53`）与隧道内 DNS（默认 `1.1.1.1:53`）并持久化桌面/移动端壳偏好；通过
  `SS2022` 端到端测试验证系统代理与 `UtunPacketIo` `10.0.0.2/30 <-> 10.0.0.1/30` DNS 域名
  关联分流；`xp-client-ui` 在每次构建校验双端 `.slint` 入口；macOS 修复 `OsRouteDnsOps` 的
  `lo0` 路由毒化并补齐系统 DNS 快照接管/回滚、`PrivilegedHelperTools` 安装闭环、
  `LaunchAgents` 与物理上联切换监听；Android 补齐宿主编译 JNI 桥接、`AndroidPlatformHooks`、
  后台 `ExecutorService` 建连、`NET_CAPABILITY_NOT_VPN` 网络回调去重、矢量图标与 ProGuard
  规则）。
- Android `bindgen` 锁定与 APK 实测构建：解决 `skia-bindings v0.157.0` 经 `bindgen v0.73.2`
  拉起 `prettyplease 0.2.37`（`syn 2`）与 `syn 3.0.10` 的版本冲突（在 `Cargo.lock` 新增
  `prettyplease 0.3.1`），修复 `android_main` 缺少 `slint::ComponentHandle` 导入，加固
  `scripts/android/build-apk.sh`（`--target aarch64-linux-android` 依赖隔离、`ANDROID_JAR`
  自动探测、`--locked`），并在 `agent-vm` 完成 `arm64-v8a` / `x86_64` 双 ABI release 与
  debug APK 构建。
- Android 真机问题修复与验证：升级 `agent-vm` NDK 至 `30.0.16248370`（Clang 21）
  以满足 `skia-bindings v0.157.0` 对 `std::__ndk1::__hash_memory` 的链接要求并在构建脚本加入
  NDK r30+ 与 `llvm-nm` C++ ABI 符号门禁；补齐 `Window.safe-area-insets`、损坏配置隔离回退、
  JNI 异常清理、`XPClient` 日志、API 34+ `FOREGROUND_SERVICE_TYPE_SPECIAL_USE` 与
  `XpTileService` `PendingIntent` 重载及通知栏「断开」按钮；修复点击连接时 `tokio-rt-worker`
  触发 `emit_snapshot()` 嵌套 `block_on` 的 `SIGABRT`，并通过 Android 13 实机 `VpnService` +
  `SS2022` 分流与后台保活验证。
- Commit `1a08af05`（Android 返回导航与真实 Mihomo 配置体验修复）：在 `app_android.slint` 补齐
  `Key.Back` 成对消费与焦点恢复（避免子页返回直接退出 `Activity`），对齐桌面端 `return-screen`，
  未配置冷启动路由至 `OnboardView`；跳过 `dialer-proxy` 链式节点，在策略组列表、目标芯片和计数中
  过滤 `hidden: true` 内部组，移除 `compile_group` 预固定首项使未固定组跳过空 `REJECT` 子组并在
  首页 `Rule` 模式展示主 `Select` 入口组。
- Commit `9ca69cc5`（REALITY H2 断流风暴、Rule 模式 DNS 故障转移与 ColorOS 字体修复）：根因定位为
  `health.rs` 丢弃未读 XHTTP H2 流触发 `xp-proxy` `h2` 的 `too_many_resets` `GOAWAY`（并把离线
  Reality 误报为健康），叠加 `RealityPool` 缺少 `PING` 心跳与 `GOAWAY`/IO 坏连接摘除、`Rule`
  模式隧道 DNS 固定至离线首节点以及转发 `QTYPE 65`（`HTTPS`）导致浏览器尝试 UDP:443 QUIC；另在
  `SessionView` 复用运行态 `CompiledRouting`/`HealthRegistry` 避免 1 Hz 全量重编并展示
  `https://` 探测延迟。在 Android 16（API 36）实机排查确认 `fontique 0.12` 仅登记 `zh-Hant`
  作为 `Hani` 回退，而部分 OEM `SysSans-Hant-Regular.ttf` 缺少简体专属字；在
  `NativeBridge.kt` 加载原生库前设置 `SLINT_FONT_PATH`（优先 `Roboto` 与简体/泛 CJK 字体）并由
  `resolve_android_slint_font_path` 单元测试固化。已在 Android 16 实机通过线上格式 Mihomo 配置
  实测（`tun0` `VALIDATED`，零 `too_many_resets`）。
- Commit `56fb5444`（Android VPN 回环 `HttpProxy` 覆盖与并行引导 DNS 修复）：核验出口 IP 时发现
  底层 Wi-Fi 手动代理会导致浏览器绕过选中节点命中 `LocalAreaNetwork` 直连规则，同时顺序未去重
  的 UDP 引导 DNS 对 IPv4-only 节点 `AAAA` `NODATA` 持续重试，造成启动阻塞 `46.3s`。通过在
  API 29+ `VpnService.Builder.setHttpProxy` 注册预绑定的 `127.0.0.1:0` 回环混合代理，并为引导
  DNS 增加 `NODATA`/`NXDOMAIN` 短路、受保护 TCP:53 与备用公网 DNS 回退及 `JoinSet` 并行去重
  解析，启动缩至 `~2.0s–3.8s`，代理与国内 `DIRECT` 出口均与所选策略一致且零旁路连接。
- Commit `0c28b2d5`（Fallback 冷探活防抖与 Android 通知/磁贴/漫游验收）：定位 4 处真实缺陷——
  `health.rs` 固定 `chunks(8)` 队头阻塞与 `active_selected_endpoints()` 混入未固定地区 `Select`
  组导致冷启动抢占；`MainActivity.kt` 未在 Android 13+ 申请 `POST_NOTIFICATIONS`；
  `XpTileService.kt` 缺少 `nativeInit`、`connecting` 感知与常开面板刷新；`XpVpnService.kt` 在
  `onLost` 置空句柄导致 Wi-Fi → 蜂窝切换跳过 `nativeOnNetworkChanged()`。全部修复并补齐
  `config.rs` 按 hostname 去重缓存后，在 Android 16 实机通过通知「断开」、快捷磁贴热态常开翻转、
  Wi-Fi ↔ 蜂窝漫游与 `45s` `Dozing` 息屏及稳定选路验收。
- Commit `86d3e62f`（macOS 桌面端加固、图标归档与沙盒 E2E 冒烟）：修复 `TUN Mode` 上行探测
  失败吞错导致的回环风险（改为 `FailClosedSocketProtector`）、`networksetup` 全量扫描误触
  `Tailscale` 虚拟服务与缺少陈旧分流路由清理、Keychain `-w` 命令行泄密、缺少
  `AppIcon.icns`/单实例/重开前台激活、以及损坏配置启动退出与缺 `SIGTERM` 清理；补齐
  `--no-host-network`、`--connect-on-start`、`generate-app-icon.py` 与 `build-app.sh --archive`，
  在 `macOS 15.7.9 (x86_64)` 不触碰宿主真实代理/Keychain/提权服务的前提下完成
  `open -a XP.app` 端到端冒烟验证。
- Commit `c7c0b27b`（macOS 分流 `utun` 冲突防护与 root `xp-tun-helper` 实机安装）：首次安装
  实机探测发现第三方分流 `utun`（`198.18.0.1`）在 `default` 仍指向 `en0` 时接管分流路由，且
  macOS BSD `/sbin/route -n delete -net 128.0.0.0/1 10.0.0.1` 忽略不匹配网关导致失败分支
  `rollback` 短暂误删 `128.0/1`（约 2 秒自动恢复）。随后在 `net_route.rs` 与 `tun_helper.rs`
  补齐只读 `RouteDnsOps::preflight()`、`detect_foreign_tun_route` 与基于 `route -n get`
  归属核验的 `delete_owned_split_route`，重新授权安装 `cc.ivanli.xp.tun-helper` 后复测
  `open_tun` 返回 `route_apply_failed` 且 `1.1.1.1`/`128.0.0.1` 瞬时均保持原分流 `utun`
  零闪断。
- Commit `2e80536c`（macOS 15 Dock 重开 `SIGABRT`、状态恢复弹窗与异步信号清理修复）：手动打开
  `XP.app` 后点击 Dock 图标闪退，通过崩溃报告偏移与统一日志确认根因为
  `activate_foreground_app` 对 `[NSApp windows][0]`（状态栏 / 输入法内部窗口）调用
  `deminiaturize:` 抛出 `NSInvalidArgumentException`，跨 FFI 解栈跳过 `winit` `EventHandler`
  `RefCell` 释放并在 148ms 后 `SIGABRT`；同时在审计中发现 `SIGINT`/`SIGTERM` 任务调用了
  `rt.block_on`，并在复现崩溃后观察到 CrashReporter 残留 plist 触发 AppKit 阻塞式重开弹窗。全部
  修复并通过 5 次连续 Dock `reopen` 与保留残留 plist 的 `macos_smoke.py` 端到端回归。
- Commit `3eac3d8e` / `c6aca08a`（macOS `TUN Mode` 断网、引导 DNS `9s` 停滞与菜单栏勾选失步修复）：
  实机切换 `TUN Mode` 时统一日志与内核日志证实 `0.0.0.0/1` 与 `default` 冲突导致 `IP_BOUND_IF`
  出站报 `ENETUNREACH (51)` 且 `networksetup -setdnsservers` 将 `10.0.0.1` 限制在 `en0` 作用域
  导致 `utun` 收到零 `:53` 报文；同时 `resolve_host_protected` 在 `A` 已返回后仍等待 `AAAA`
  超时约 `9s`，`muda` `CheckMenuItem` 提前翻转且失败未重连原模式。修复为 8 段 Darwin 非零前缀
  路由、`SCDynamicStoreAddTemporaryValue` 临时通配解析器、`Netstack` 默认路由、`TUN Mode`
  回环监听连续性、helper 二进制差异自动升级、`A` 优先短路与托盘勾选重同步/完整回退。
- 复刻 Mihomo 官方 `Fallback`/`HealthCheck` 语义并修复断流与可观测性缺口：实机 `TUN Mode`
  内核日志捕获频繁回退跳节点、多次 `:443` `10s` 超时与 `FD 2` 丢弃报错。经对照上游
  `MetaCubeX/mihomo` 源码对齐 `lazy: true`、`interval: 300s`、
  `max-failed-times: 5`、`alive = true` 初始态、组级独立 `touch` 懒探活与直接成员探测、以及
  `onDialFailed`/`onDialSuccess` 被动触发重测（移除探测重试与冷启动屏障）；新增
  `Resolver::clear_cache()` 保留 `DomainAssociation`；修复 `Direct` 域名经引导 DNS 直连拨号；
  新增 `0600` 滚动日志 `client_log.rs` 与 `xp-tun-helper` 并发状态查询。
- `DIRECT` 探测对齐、Android 滚动日志接线与发布包复核：将 `health.rs` 中 `DIRECT` 健康探测由
  裸 TCP 建连对齐为完整 TLS/HTTP `HEAD`（`probe_direct_address`）并补齐全部动态组的间接切换
  日志；在 `jni_bridge.rs` 接入 `<files_dir>/xp-client.log` 滚动日志并在 `.gitignore` 忽略
  Android 生成产物。经 NDK r30 构建并签名双 ABI release APK 后在 Android 16（`arm64-v8a`）完成
  原位覆盖安装与验证；macOS `TUN Mode` 国内分流稳定性调优延后至后续阶段，`System Proxy Mode`
  已实机验证可用。
- 代码审查修复与历史卫生清理：修复 PR #594 并行审查全部 `P0/P1/P2/P3` 项，消除特权安装
  `/tmp` 竞态与注入、订阅 token URL 错误泄露、代理 shutdown 与转发方向泄露、导入重载非原子、
  IP 字面量 HTTPS 假健康、macOS `recover_stale` 失效与前缀遮蔽、Keychain `-i` 传参缺陷、
  `system_proxy` 部分回滚与已拔出网卡阻塞、共享 `UiController` 托盘同步与 1 Hz `connecting`
  覆盖、Android 主线程阻塞与 `tunFd`/Activity 生命周期竞态、底层 `scm_rights`/`dock`/JNI FFI
  缺陷、版本不一致及 `openwrt-client/SPEC.md` 漂移，并清除仓库与分支历史中的私人节点与设备记录。

## References

- `./SPEC.md`
- `./IMPLEMENTATION.md`
- `../openwrt-client/SPEC.md`
- `../managed-client/SPEC.md`
