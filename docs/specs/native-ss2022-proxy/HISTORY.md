# Rust 原生 Shadowsocks 2022 数据面 主题历史

> 这里记录主题局部生命周期、替换、兼容性与必要背景；完整 ADR 取舍保留在 `docs/adr/`。
> 单次任务流水账不放这里，规范正文仍以 `./SPEC.md` 为准。

## Lifecycle / Compatibility

- 主题首次落地：`xp-proxy` 原生服务 `2022-blake3-aes-128-gcm`，覆盖 TCP/UDP、EIH 多用户、
  按端点 membership 的 fail-closed 授权、重放防护、激活自检与 per-membership 流量归属。
  control protocol 由 2 升到 3，SS2022 listener、快照凭据与按协议分发随同进入实现。
- control protocol v3 是硬边界：`xp` 与 `xp-proxy` 必须同版本成对替换与回滚，混合版本对不
  激活新快照；但混合对可能继续以旧 generation 服务而 per-membership 采样中断，因此停止
  proxy 与替换/恢复两个二进制属于同一步骤。`xp-ops runtime switch` 与
  `deploy --runtime xp-proxy` 在停止服务前探测协议，不匹配返回
  `runtime_protocol_mismatch` 且不改变 runtime 状态。
- 与 [native-vless-xhttp-proxy](../native-vless-xhttp-proxy/SPEC.md) 的关系：数据面生命周期、
  generation、control socket、升级与回滚合同沿用该主题；协议范围、listener 联合体与互操作
  矩阵由本主题扩展。
- 订阅格式、端点创建 API、Xray 侧 SS2022 行为均不改变；容器仍为 Xray-only，runtime 选择不
  进入 Raft。

## Replacements / Background

- 本主题为 `#527` 的新处置：原 issue 建议的"存在 SS2022 端点时拒绝 `runtime switch` 并逐条
  列出端点、可选 `--accept-unsupported-endpoints`、订阅跳过不可服务端点"方案不再采用。协议由
  native 数据面真实服务后，该状态不再需要守卫或渲染过滤；保留的前置检查只针对协议版本不匹配。
- 采用自研 EIH/分帧并复用 `shadowsocks-crypto` v2 原语的取舍见
  [ADR 0042](../../adr/0042-native-ss2022-in-xp-proxy.md)。核心原因是 `shadowsocks` crate 的
  服务端流没有任何公开访问器交出认证用户（其分帧与 UDP payload helper 也在私有模块），即使
  采用其服务端流仍需自建记录层，且无法维持 `#518` 修复后的 per-membership 流量与配额路径。

## Related Changes

- None. Record PR, commit, review, and compatibility references here; do not add task history to
  `SPEC.md`.

## References

- `./SPEC.md`
- `./IMPLEMENTATION.md`
