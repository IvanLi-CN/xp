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
- 2027-01-01：按产品反馈把局域网共享从逐 Entry 开关改为本地入站配置区域顶部唯一的全局开关；每个
  Entry 只保留一个启用开关。
- 2027-01-01：按产品反馈补充系统代理入站端口：支持设置/随机端口与独立局域网共享开关；
  局域网共享开启时仅监听地址改为通配，系统代理与终端命令仍使用回环地址。
- 2027-01-01：按产品反馈将局域网共享统一为本地入站配置区域顶部唯一全局开关，同时控制系统代理入站端口
  与全部本地入站端口，不再保留系统代理或本地入站卡片内的重复开关。
- 2027-01-01：补充全局 LAN Sharing 端到端网络验证，覆盖系统代理与 Access Point/落地组
  本地入站入口的真实监听与代理转发；修复未选中入口缺少传输池导致 403 的问题。
- 2027-01-02：按评审修复 Android 连接态配置切换、未变更/非法端口断开、设置行焦点保持、IPv6
  回环绑定、传输池覆盖、TUN 绑定错误传播与测试/文档一致性问题。
- 2027-01-02：按评审修复订阅刷新后的 Access Point 入口重映射、逐 Entry 目标错误隔离、LAN
  开关竞态、Android 重载 connecting 状态、系统代理编辑会话代次、PortEditor 自动聚焦、LAN 端到端
  逐出口验证与并发覆盖、测试端口共享辅助及 TUN/LAN 文档一致性。
- 2027-01-02：按净室复审修复运行时网络变化后重算本地入站、Android VpnService 按配置端口与
  LAN 地址绑定、TUN 本地代理复用监听、本地入站编辑会话代次、同端口无操作保存、LAN E2E 缺失
  接口默认失败及 CI UI/Android 测试覆盖。
- 2027-01-02：按最终净室评审修复 Android host-reload 端口回滚校验与失败后不重发 reload、
  结构化本地入站错误分类、共享 Slint PortControl、移除测试专用混合监听 API 与重载探测兜底。
- 2027-01-02：CI 将 UI/Android 检查拆入不写 target cache 的 `client-ui` job，并将
  `docker-smoke` 超时提升到 15 分钟以容纳冷构建收尾。

## Replacements / Background

- 本主题只定义本地端口的配置与使用行为，不改变 `🛬 {base}` 落地组、**Access Point** 或订阅语义。
- 与 [ADR 0057](../../adr/0057-client-ingress-modes-and-socket-protection.md) 的客户端本地混合
  代理入口背景一致；本主题新增逐入口端口与 **LAN Sharing** 需求。
- 已确认的产品约束：逐入口默认关闭；首次启用自动分配端口；全局 **LAN Sharing** 默认关闭且
  仅限局域网；随机端口立即生效；目标不可用时保留配置并停用；系统代理入站端口也支持编辑/
  随机，并与全部本地入站共用唯一全局局域网共享开关。
- `🛬 {base}` 落地组按可见的 `🛬` 前缀分组枚举，**Access Point** 按直接、非链式 endpoint
  单点分类。LAN Sharing 使用 IPv4 通配监听并由接受阶段的对端过滤限制在局域网地址范围。

## Related Changes

- 2027-01-01：实现逐 Entry 本地混合代理入站端口、端口分配/校验、LAN Sharing、运行时状态与
  两行紧凑设置页交互；已生成并随规范提交 headless Slint 渲染快照（`assets/settings-light.png`
  与 `assets/settings-dark.png`）供审查。

## References

- `./SPEC.md`
- `./IMPLEMENTATION.md`
