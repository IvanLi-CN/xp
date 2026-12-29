# ADR 0056：桌面与移动端采用 Slint 同进程内嵌界面壳

## 状态

Accepted（2026-12-26）。约束 macOS 与 Android 终端客户端的界面框架、进程模型、构建依赖与
许可证边界；OpenWrt 路由器继续沿用 [ADR 0047](0047-client-core-plane-split.md) 的双进程形态。

## 背景

`xp-client` 已在纯 Rust 中实现 `VLESS + REALITY + XHTTP`、`SS2022`、`Hysteria2` 出站承载、
`smoltcp` 用户态协议栈、DNS 解析与域名关联、Mihomo 风格规则引擎以及
`/api/sub/{subscription_token}/xp-client` 托管投影消费能力。扩展到 macOS 与 Android 后，
需要决定界面框架、客户端运行时边界与分发许可证。

终端设备与 OpenWrt 路由器的运行约束不同：

- **Android** 应用沙箱与 SELinux 禁止从可写数据目录 `exec` 下载的二进制，且隧道必须常驻在
  声明了 `BIND_VPN_SERVICE` 的 `ForegroundService` 进程中，不适用路由器侧的二进制自升级。
- **macOS** 在 `.app` bundle 内自改写二进制会破坏代码签名，应用更新应由 `.app` 替换或
  Homebrew Cask 承担。
- 终端客户端通过图形界面直接操作本机配置与策略，不需要在设备上常驻一个用于远程网页管理的
  `127.0.0.1:6170` HTTP 控制面。

## 决定

1. **Slint + 同进程内嵌 `ClientRuntime`**：桌面与移动端共用同一个 Cargo workspace 内的
   Slint 声明式界面层，直接通过进程内 Rust API 驱动抽取自 `xp-client` 的 `ClientRuntime`
   （沿用代次化 `Prepare` / `Activate` 热切换语义读取指标与状态），不经过跨语言 FFI 或本地
   管理 HTTP 端口。Android 端的 Slint 界面 `Activity`、`VpnService`（`ForegroundService`）
   与 `TileService` 必须运行在**同一默认应用进程**内共享该 `ClientRuntime` 实例，禁止通过
   `android:process` 拆分为独立子进程；`Activity` 销毁与重建仅解绑和重绑视图状态，不中断
   同进程前台服务持有的隧道会话。
2. **保留 OpenWrt 双进程入口**：`xp-client --role daemon|core` 双进程拆分、控制 socket 与
   二进制自升级继续服务 OpenWrt 路由器，不进入 macOS 与 Android 客户端。
3. **目标平台优先级**：以 **macOS + Android** 优先闭环，同时将平台宿主、托盘、系统代理与
   套接字保护封装在清晰接缝之后，为 Windows 与 Linux 桌面扩展预留边界。iOS、UDP 中继与
   应用内自升级不纳入本决定。
4. **交叉编译 C 依赖隔离**：`crates/xp-transport` 中仅服务端入站握手 `reality_tls::accept`
   依赖 `rustls/aws_lc_rs` 与 `rcgen`；将该服务端入站路径及其专属依赖收敛到服务端专用 Cargo
   feature（或将握手签名统一回 `ring`），使客户端构建只依赖纯 `ring`，彻底消除 Android NDK
   与 Apple 多架构构建中的 `aws-lc-sys`（`cmake` / C 工具链）构建负担。
5. **许可证选择**：客户端采用 **Slint Royalty-free Desktop, Mobile, and Web License v2.0**，
   仓库保持自有许可证不变；应用顶层可达的「关于（About）」视图必须内置展示官方 `AboutSlint`
   署名组件与一致的产品版本号。

## 备选方案

- **Tauri WebView 壳（React/TS）**：虽然与管理控制台技术栈同构，但会引入 WebView 运行时，
  且 Android 上 WebView 生命周期与后台 `VpnService` 割裂，不采纳。
- **SwiftUI + Jetpack Compose 双原生壳（UniFFI）**：需要维护两套原生 UI 代码与跨语言绑定，
  不利于后续向 Windows / Linux 桌面扩展，不采纳。
- **GPUI**：上游 `zed-industries/gpui` 处于 `Pre-1.0` 且无官方 `target_os = "android"`
  平台后端，移动端依赖实验社区移植层，维护与输入法风险过高，不采纳。
- **Flutter + `flutter_rust_bridge`**：引入 Dart/Flutter 第三套语言生态与工具链，显著增大
  包体积并抬高长期升级耦合，不采纳。
- **内嵌 `sing-box` / `mihomo`**：与仓库既有原生协议实现重复，且会引入 GPL-3.0 传染风险，
  不采纳。

## 后果

- 界面与数据面共享 Rust 类型系统，减少序列化开销与协议漂移，并保持极小的内存与包体积。
- Android 仍需一层极薄且固定的 Kotlin/Gradle 宿主来注册 `VpnService`、前台通知与权限弹窗，
  但不承载界面或业务路由逻辑。
- Slint `.slint` 在复杂富文本编辑场景下的能力有限；若后续规则文本规模显著增大，需实测多行
  编辑性能并按需优化。
- 顶层「关于」页展示 `AboutSlint` 是 Royalty-free v2.0 许可证的合规义务，不得在裁剪界面时
  移除。
