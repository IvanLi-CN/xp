# Rust 原生 Hysteria2 数据面 实现状态

> 当前有效规范仍以 `./SPEC.md` 为准；这里记录实现覆盖、交付进度与 rollout 相关事实，避免这些
> 细节散落到 PR / Git 历史里。

## Current Status

- Implementation: 部分交付
- Lifecycle: active
- Catalog note: listener、native client、探测与固定目标 TCP 出站已可用；Brutal、端口跳跃、
  masquerade proxy 与托管证书热重载未交付。

## Implementation Coverage

- 协议原语：`crates/xp-proxy-core/src/hysteria2/{varint,frame,udp,obfs,auth,client}.rs`。
- 控制协议 v4 与 `ListenerSnapshot::Hysteria2`：`crates/xp-proxy-core/src/control.rs`。
- 数据面 listener：`crates/xp-proxy/src/hysteria2_listener.rs`、`hysteria2_h3.rs`。
- 固定目标 TCP 出站：`crates/xp-proxy/src/outbound.rs` 的 `protocol: hysteria2`。
- XP 控制面：`src/domain/mod.rs`、`src/protocol.rs`、`src/state/endpoint_meta.rs`、
  `src/native_proxy_supervisor.rs`、`src/native_proxy_hysteria2.rs`。
- 订阅与探测：`src/subscription.rs`、`src/subscription/clash_proxy.rs`、`src/endpoint_probe.rs`。
- runtime 守卫：`src/ops/runtime.rs` 与 `src/ops/deploy.rs` 阻止带 Hysteria2 端点的节点切到
  Xray；`src/native_proxy_supervisor.rs` 只在 native runtime 下发布 Hysteria2 listener。
- 验收：`crates/xp-proxy/src/hysteria2_tests.rs` 覆盖 native client ↔ native listener 的
  TCP/UDP、Salamander、流量归属；设置 `HYSTERIA_BIN` 后运行官方 `app/v2.14.0` 双向互操作
  （官方 client → native listener、native client → 官方 server），均覆盖 TCP、UDP 与
  Salamander。

## Delivered

- QUIC v1 + TLS 1.3 + HTTP/3 + QUIC datagrams，ALPN `h3`。
- `userpass` 认证；按 `(user_id, endpoint_id)` fail-closed 授权、流量归属与封禁省略。
- TCP `0x401` stream relay 与 UDP datagram relay，含 UDP 分片重组。
- Salamander 在 QUIC UDP 包层生效；native client 与 listener 共用实现。
- 激活自检：有成员的 listener 走真实 QUIC/H3 认证、TCP echo 与 UDP echo；零成员 listener
  只 bind 并在 `Status.self_test_skipped` 报告。
- native client 用于激活自检与端点探测；`--outbound-config` 支持固定目标 TCP 出站。
- `xp-ops runtime switch --to xray` 与 `xp-ops deploy --runtime xray` 在存在 Hysteria2 端点时
  以 `hysteria2_endpoints_present` 失败且不改变 runtime。

## Remaining Gaps

- **Brutal**：默认已启用 quinn BBR；`brutal` 字段尚未实现，配置带宽时仍使用 BBR。
- **端口跳跃**：`ports` 元数据可保存并渲染订阅，但 listener activation 以
  `Hysteria2 port hopping is not implemented in this build` 失败；没有 nftables redirect 或
  `CAP_NET_ADMIN` 路径。
- **masquerade proxy**：`not_found`、`string`、`file` 可用；`proxy` 模式当前返回 404。
- **证书**：`managed` 证书由 `xp` 复制并在 activation 时读取；续期需要新 generation，未实现
  逐握手热重载。`self_signed` 未交付，activation 会失败。
- **证书目录**：`xp-ops init` 尚未创建 `/var/lib/xp-proxy/tls/hysteria2` 或配置 `xp` 用户组；
  需要运维预先创建。
- **Generation swap**：当前沿用 stop-all/start-all；每次快照变更会重建 QUIC endpoint 并断开现有
  连接，尚未实现 ADR 中的长连接热更新。
- **互操作矩阵**：只运行了官方 `app/v2.14.0` 双向；sing-box、Mihomo、shoes、rsteria2 尚未
  产生证据。
- **升级/回滚**：尚未产生 v3↔v4 成对升级与回滚证据；回滚前必须先删除 Hysteria2 端点。
- **容器**：容器继续 Xray-only，不服务 Hysteria2。
- **Mesh**：Hysteria2 不作为控制面 Mesh 传输。
