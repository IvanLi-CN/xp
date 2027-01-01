# 客户端本地混合代理入站端口主题历史

> 这里记录主题局部生命周期、替换、兼容性与必要背景；完整 ADR 取舍保留在 `docs/adr/`。规范正文仍以 `./SPEC.md` 为准。

## Lifecycle / Compatibility

- 2027-01-01：新增主题 `client-local-proxy-inbounds`（`active`、`not started`），定义客户端为
  `🛬 *` 与每个 **Access Point** 提供本地混合代理入站端口的能力。

## Replacements / Background

- 本主题只定义本地端口的配置与使用行为，不改变 `🛬 *`、**Access Point** 或订阅语义。
- 与 [ADR 0057](../../adr/0057-client-ingress-modes-and-socket-protection.md) 的客户端本地混合
  代理入口背景一致；本主题新增逐入口端口与 **LAN Sharing** 需求。
- 已确认的产品约束：逐入口默认关闭；首次启用自动分配端口；**LAN Sharing** 默认关闭且仅限
  局域网；随机端口立即生效；目标不可用时保留配置并停用。

## Related Changes

- None.

## References

- `./SPEC.md`
- `./IMPLEMENTATION.md`
