# 桌面与移动端客户端主题历史

> 这里记录主题局部生命周期、替换、兼容性与必要背景；完整架构取舍保留在 `docs/adr/`。规范正文
> 仍以 `./SPEC.md` 为准。

## Lifecycle / Compatibility

- 2026-12-26：新增主题 `desktop-mobile-client`（`active`、`not started`），在既有
  `openwrt-client` 与 `managed-client` 合同之上扩展 macOS 与 Android 终端客户端边界。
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
- 同步在 `GLOSSARY.md` 新增 `Client Ingress Mode`、`Socket Protection` 与
  `Privileged TUN Helper` 术语定义。

## Related Changes

- None

## References

- `./SPEC.md`
- `./IMPLEMENTATION.md`
- `../openwrt-client/SPEC.md`
- `../managed-client/SPEC.md`
