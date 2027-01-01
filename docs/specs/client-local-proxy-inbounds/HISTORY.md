# 客户端本地混合代理入站端口主题历史

> 这里记录主题局部生命周期、替换、兼容性与必要背景；完整 ADR 取舍保留在 `docs/adr/`。规范正文仍以 `./SPEC.md` 为准。

## Lifecycle / Compatibility

- 2027-01-01：新增主题 `client-local-proxy-inbounds`（`active`、`not started`），定义客户端为
  每个当前 `🛬 {base}` 落地组与每个 **Access Point** 提供本地混合代理入站端口的能力。
- 2027-01-01：主题进入实现与自动化验证阶段（`in progress`）。`ingress.local_inbounds`
  向后兼容旧配置；本地入站监听器与系统代理端口独立，随客户端 runtime 启停。
- 2027-01-01：按产品反馈修正入口范围：`🛬 *` 表示全部当前 `🛬 {base}` 落地组，为这些
  落地组与每个 **Access Point** 分别提供入站端口，不生成字面 `🛬 *` 占位行；设置行压缩为
  两行紧凑布局。
- 2027-01-01：按产品反馈把局域网共享从逐 Entry 开关改为列表顶部唯一的全局开关；每个 Entry
  只保留一个启用开关。
- 2027-01-01：按产品反馈补充系统代理入站端口：支持设置/随机端口与独立局域网共享开关；
  局域网共享开启时仅监听地址改为通配，系统代理与终端命令仍使用回环地址。

## Replacements / Background

- 本主题只定义本地端口的配置与使用行为，不改变 `🛬 {base}` 落地组、**Access Point** 或订阅语义。
- 与 [ADR 0057](../../adr/0057-client-ingress-modes-and-socket-protection.md) 的客户端本地混合
  代理入口背景一致；本主题新增逐入口端口与 **LAN Sharing** 需求。
- 已确认的产品约束：逐入口默认关闭；首次启用自动分配端口；全局 **LAN Sharing** 默认关闭且
  仅限局域网；随机端口立即生效；目标不可用时保留配置并停用；系统代理入站端口也支持编辑/
  随机与独立的局域网共享开关。
- `🛬 {base}` 落地组按可见的 `🛬` 前缀分组枚举，**Access Point** 按直接、非链式 endpoint
  单点分类。LAN Sharing 使用 IPv4 通配监听并由接受阶段的对端过滤限制在局域网地址范围。

## Related Changes

- 2027-01-01：实现逐 Entry 本地混合代理入站端口、端口分配/校验、LAN Sharing、运行时状态与
  两行紧凑设置页交互；已生成 headless Slint 渲染快照供审查。

## References

- `./SPEC.md`
- `./IMPLEMENTATION.md`
