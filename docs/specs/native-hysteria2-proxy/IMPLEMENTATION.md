# Rust 原生 Hysteria2 数据面 实现状态

> 当前有效规范仍以 `./SPEC.md` 为准；这里记录实现覆盖、交付进度与 rollout 相关事实，避免这些
> 细节散落到 PR / Git 历史里。

## Current Status

- Implementation: 已交付（release gate 未全部完成）
- Lifecycle: active
- Catalog note: listener、native client、探测、固定目标 TCP 出站、端口跳跃、Brutal 近似、
  masquerade proxy、managed/self-signed 证书与逐握手重载已可用。

## Implementation Coverage

- 协议原语：`crates/xp-proxy-core/src/hysteria2/{varint,frame,udp,obfs,auth,client}.rs`。
- 控制协议 v4 与 `ListenerSnapshot::Hysteria2`：`crates/xp-proxy-core/src/control.rs`。
- 数据面 listener：`crates/xp-proxy/src/hysteria2_listener.rs`、`hysteria2_h3.rs`、
  `brutal.rs`。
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
- 端点创建要求所有 voter 广告 `admin.endpoint-hysteria2`。
- 端口跳跃：listener 直接绑定范围内每个 UDP 端口，单范围最多 128 个；不需要
  `CAP_NET_ADMIN` 或 nftables。
- 拥塞控制：默认 BBR；配置 `bandwidth` 时使用 Brutal 固定速率窗口近似。
- masquerade：`not_found`、`string`、`file`、`proxy` 均可用，proxy 响应体上限 2 MiB。
- 证书：managed 证书在每次握手重新读取；self-signed 在端点创建时生成，pin 写入端点元数据，
  私钥随元数据进入 Raft。
- `xp-ops init` 创建 `/var/lib/xp-proxy/tls/hysteria2` 并把 `xp` 加入 `xp-proxy` 组。

## Remaining Gaps

- **Brutal 精度**：quinn 的 pacer 不读取控制器 pacing rate，当前是固定速率窗口近似，不是官方
  Brutal 的逐包 pacing；未做吞吐门禁。
- **端口跳跃范围**：单范围上限 128；每个端口一个 QUIC endpoint，范围过大时资源开销线性增长。
- **masquerade proxy**：只转发路径与响应体，不转发客户端请求头；响应体上限 2 MiB。
- **self-signed 私钥**：私钥保存在端点元数据中，能读取 Raft 状态或管理 API 的主体可见。
- **Generation swap**：当前沿用 stop-all/start-all；每次快照变更会重建 QUIC endpoint 并断开现有
  连接，尚未实现 ADR 中的长连接热更新。
- **互操作矩阵**：官方 `app/v2.14.0` 双向、sing-box `v1.14.8`、Mihomo `v1.19.29`、
  `shoes 0.3.8` 与 `rsteria2 0.1.1` 已产生证据；外部二进制通过 `HYSTERIA_BIN`、
  `SING_BOX_BIN`、`MIHOMO_BIN`、`SHOES_BIN` 启用，`rsteria2` 以 dev-dependency 运行。
- **升级/回滚**：尚未产生 v3↔v4 成对升级与回滚证据；回滚前必须先删除 Hysteria2 端点。
- **容器**：容器继续 Xray-only，不服务 Hysteria2。
- **Mesh**：Hysteria2 不作为控制面 Mesh 传输。
