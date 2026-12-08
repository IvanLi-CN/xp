# Rust 原生 Hysteria2 数据面 实现状态

> 当前有效规范仍以 `./SPEC.md` 为准；这里记录实现覆盖、交付进度与 rollout 相关事实，避免这些
> 细节散落到 PR / Git 历史里。

## Current Status

- Implementation: 未开始（设计已锁定）
- Lifecycle: active
- Catalog note: None

## Implementation Coverage

- 协议原语、认证、TCP/UDP 帧、Salamander、BBR/Brutal：计划落在
  `crates/xp-proxy-core/src/hysteria2/**`。
- 控制协议 v4 与 `ListenerSnapshot::Hysteria2`：计划落在
  `crates/xp-proxy-core/src/control.rs` 与 `control_tests.rs`。
- 数据面 listener、出站、nftables 跳跃：计划落在
  `crates/xp-proxy/src/hysteria2_listener.rs`、`hysteria2_outbound.rs`、`hop.rs`。
- XP 控制面：`src/domain/mod.rs`、`src/protocol.rs`、`src/state/endpoint_meta.rs`、
  `src/native_proxy_supervisor.rs`、`src/native_proxy_hysteria2.rs`、`src/reconcile/**`。
- 订阅与探测：`src/subscription.rs`、`src/subscription/clash_proxy.rs`、
  `src/endpoint_probe.rs`。
- 运维：`src/ops/{init,runtime,deploy,upgrade}`、`docs/ops/systemd/xp-proxy.service`、
  `docs/ops/openrc/xp-proxy`。
- 验收：`tests/hysteria2_e2e.rs`、`tests/hysteria2_interop.rs`、
  `scripts/e2e/hysteria2/**`、`.github/workflows/hysteria2-e2e.yml`。

## Coverage / rollout summary

- 尚未交付。首个实现 PR 必须同时给出 L1 协议向量，不能只交 listener。
- 交付前必须完成 `AGENTS.md`、`docs/ops/README.md`、`COMPATIBILITY.md`、`GLOSSARY.md` 同步。
- 交付前必须产生 v3↔v4 成对升级与回滚证据；回滚证据要包含“先删 Hysteria2 端点”的前置步骤。

## Remaining Gaps

- 全部。
