# Rust 原生 Shadowsocks 2022 数据面 实现状态

> 当前有效规范仍以 `./SPEC.md` 为准；这里记录实现覆盖、交付进度与 rollout 相关事实，避免这些
> 细节散落到 PR / Git 历史里。

## Current Status

- Implementation: 完成（本主题范围：核心协议、数据面、XP 控制面、验收与文档）
- Lifecycle: active
- Catalog note: None

## Implementation Coverage

- 协议原语、EIH 与重放（REQ-SS2022-001..004、020）：
  `crates/xp-proxy-core/src/ss2022/**` 实现 EIH 多用户命中、TCP/UDP 地址头与分帧、salt
  重放缓存、地址与随机数处理；cipher 原语复用 `shadowsocks-crypto` v2。
- 控制协议 v3（REQ-SS2022-010..014）：`crates/xp-proxy-core/src/control.rs` 与
  `control_tests.rs` 定义带协议标签的 `ListenerSnapshot` 联合体，按分支校验；SS 变体只
  携带 `bind`、`endpoint_id`、method 与 server PSK，用户 uPSK 由全局 `users[]` 携带。
- 数据面（REQ-SS2022-011、030..031、040）：`crates/xp-proxy/src/ss2022_listener.rs`、
  `main.rs`、`listen.rs`、`traffic.rs` 实现按 listener 协议分发、TCP relay、独立 UDP
  任务与有界 pending association、激活自检，以及按 `(user_id, endpoint_id)` 的流量归属。
- XP 控制面与切换（REQ-SS2022-050..052）：`src/native_proxy_supervisor.rs`、
  `src/native_proxy_ss2022.rs` 构建快照；`src/reconcile.rs` 与
  `src/reconcile/ownership.rs` 提供归属判定并按 runtime 门控 Xray reconcile；
  `src/ops/{runtime,runtime_activation,deploy,cli}.rs` 覆盖 switch/deploy 的协议前置探测。
- 验收层（REQ-SS2022-060..062）：`tests/ss2022_e2e.rs`、`tests/ss2022_interop.rs`、
  `tests/support/ss2022_harness.rs`、`scripts/e2e/ss2022/**`、
  `scripts/e2e/run-ss2022-interop.sh` 与 `.github/workflows/xray-e2e.yml` 的
  `ss2022-interop` job 组成 L1/L2/L3 验收。

验收命令与观察结果：

- `cargo test -p xp-proxy-core` → 77 passed。
- `cargo test -p xp-proxy` → 54 passed。
- `cargo test -p xp --lib` → 2254 passed，4 ignored。
- `cargo build -p xp-proxy && cargo test --test ss2022_e2e -- --ignored --test-threads=1`
  → 10 passed。
- 互操作（L2）：以 `XP_E2E_XRAY_BIN=<Xray 26.3.27 macos-arm64 binary>` 运行
  `scripts/e2e/run-ss2022-interop.sh` → L1/L3 suite 10 passed；L2 suite 5 passed（Xray 客户端、
  Mihomo 订阅入口与原生客户端到参考 Xray 服务端均为 TCP + UDP）：
  `xray_client_reaches_the_native_listener`、
  `mihomo_subscription_entry_reaches_the_native_listener`、
  `our_client_reaches_the_reference_xray_server_tcp_and_udp`、
  `reference_xray_server_rejects_an_unknown_user`、
  `xray_client_with_wrong_credentials_cannot_escape`。runner 另经
  `scripts/e2e/install-mihomo-v1.19.29.sh` 下载 Mihomo `v1.19.29` 并校验 checksum。
- `cargo clippy -p xp-proxy-core -p xp-proxy --all-targets -- -D warnings` 与
  `cargo clippy -p xp --lib -- -D warnings` 均无告警；`cargo fmt --all --check` 与
  `python3 scripts/check-style-budget.py` 均通过。
- 验证环境事实（非本主题缺口）：`cargo clippy -p xp --all-targets` 仍会因未改动的
  history/resource 测试模块与缺少 `web/dist` 的 `compile_error!` 失败，属既有基线限制。

## Coverage / rollout summary

- control protocol v3 把 `xp` 与 `xp-proxy` 绑定为同版本对：混合版本对不会激活新快照，但
  `xp-ops upgrade` 先安装并重启 `xp`、之后才替换托管运行时，旧 proxy 在窗口内仍以旧
  generation 服务，而新 `xp` 读其状态会被拒，per-membership 采样中断。升级与回滚不存在跨两个
  二进制的原子事务；运维必须把停止 proxy 与替换/恢复两个二进制视为同一步骤。
- `xp-ops runtime switch` 与 `deploy --runtime xp-proxy` 在停止任何服务前探测运行中的
  proxy；协议不匹配以 `runtime_protocol_mismatch` 失败，且不改变 runtime 状态。
- 容器保持 Xray-only；runtime 选择始终是节点本地事实，不进入 Raft；订阅渲染与端点元数据
  在两种 runtime 上语义不变。
- 端点探测仍使用 spawned Xray client；`ss2022-interop` workflow job 已存在但尚未在
  GitHub Actions 上运行，本地证据使用固定版本二进制在 Docker 之外执行。

## Remaining Gaps

- 用 native 客户端替换 `endpoint_probe` 的 SS 探测（独立后续事项，复用本主题模块）。
- 向 `shadowsocks-rust` 上游请求 `ProxyServerStream` 级别的公开认证用户访问器（`user_key()`
  本身已公开，但流不暴露它）与服务端分帧/UDP payload API，以最终删除自研 EIH 与分帧。
- `xp-ops upgrade` 已在任何服务停止或二进制替换前下载并校验目标 `xp-ops`，通过
  `status --json` 的 control protocol 字段探测目标协议；不一致时以 `pair_cutover_required` 失败并指向
  目标驱动。跨协议的成对升级由目标驱动执行，不再由旧驱动进入服务阶段。
- OUTSTANDING：成对的 v2↔v3 升级与回滚验收证据（REQ-SS2022-052、AC-6）仍待生成；当前只有
  快照/状态响应拒绝、cutover 门禁与单测。回滚在代理无法激活快照时同时恢复 `xp` 的加固仍
  由 #548 跟踪。
- 已知限制：`credential_epoch` 轮换只影响新握手与新的 UDP association；已建立的 SS TCP 会话
  继续转发，直到客户端或目标端关闭。
- VLESS 侧 per-endpoint membership 授权与激活自检的对齐另行跟踪；当前 SS 路径更严格。
- XP 在每个 reconcile tick（默认 30 秒）都会用新 generation 重新发布快照（既有行为，非本主题
  引入），会重建 listener 并重置 SS UDP association。发布去重/复用属于独立的控制面事项。

## Related Changes

- None

## References

- `./SPEC.md`
- `./HISTORY.md`
- `../../adr/0042-native-ss2022-in-xp-proxy.md`
