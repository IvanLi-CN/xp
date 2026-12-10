# Rust 原生 Hysteria2 数据面 主题历史

> 这里记录主题局部生命周期、替换、兼容性与必要背景；完整 ADR 取舍保留在 `docs/adr/`。
> 单次任务流水账不放这里，规范正文仍以 `./SPEC.md` 为准。

## Lifecycle / Compatibility

- 主题首次落地：`xp-proxy` 原生服务 Hysteria2 入站与固定目标出站，覆盖 QUIC/H3、userpass、
  TCP/UDP、托管/自签证书、Salamander、BBR/Brutal、masquerade 与端口跳跃。control protocol 由
  3 升到 4。
- control protocol v4 是硬边界：`xp` 与 `xp-proxy` 必须同版本成对替换与回滚。回滚到 v4 之前的
  版本前必须删除所有 Hysteria2 端点，因为旧 `xp` 无法反序列化未知 `EndpointKind`。
- 与 [native-ss2022-proxy](../native-ss2022-proxy/SPEC.md) 的关系：数据面生命周期、generation、
  control socket、升级与回滚合同沿用；本主题扩展协议范围、listener 联合体、证书模式、拥塞控制
  与端口跳跃。
- 容器仍为 Xray-only；runtime 选择不进入 Raft；Mesh 走 Hysteria2 明确推迟。

## Replacements / Background

- 采用自研协议层 + quinn 内置 BBR 的取舍见
  [ADR 0045](../../adr/0045-native-hysteria2-in-xp-proxy.md)。
- 端口跳跃最终采用 `xp-proxy` 直接绑定范围内每个 UDP 端口（单范围上限 128），不需要
  `CAP_NET_ADMIN` 或 nftables；早期 ADR 中的 redirect 方案未落地。

## Related Changes

- None. Record PR, commit, review, and compatibility references here; do not add task history to
  `SPEC.md`.

## References

- `./SPEC.md`
- `./IMPLEMENTATION.md`
