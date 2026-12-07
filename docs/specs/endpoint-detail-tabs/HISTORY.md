# Endpoint Panel 与 Panel Tab 主题历史

> 这里记录主题局部生命周期、替换、兼容性与必要背景；完整 ADR 取舍保留在 `docs/adr/`。

## Lifecycle / Compatibility

- 主题于 2026-12-06 新建，替代“endpoint 详情页 + endpoint probe 统计页”两个独立路由的形态。
- 与 `docs/specs/node-service-observability` 的 tab 契约同族：两处都使用合法 `tab` 查询参数
  恢复视图，并在资源列表切换同类对象时保留该参数。
- 兼容性：`/endpoints/{endpoint_id}/probe` 被移除且不重定向；旧书签与旧 PWA 会话直达该路径时
  落到 not-found 视图。
- 该主题不涉及后端 API、探针采集或留存语义，因此没有接口兼容窗口。

## Replacements / Background

- 背景：同一 endpoint 的配置与探针证据被拆在两个页面，页头、加载状态与返回入口重复，
  侧栏列表也无法在两视图之间保持状态。
- 未新增 ADR：URL 形态可逆、重定向可随时补回，且取舍已由 tab URL 的既有同族契约固定，
  不构成难逆且意外的决定。

## Related Changes

2026-12-07：

- 按管理员反馈把 Panel Tab 顺序改为 `Probe`、`Details`，并将 `Probe` 设为缺省选中；
  缺失或非法 `tab` 一并回退到 `probe`。
- 合并探针 tab 内过于稀疏的 “Selected hour” 与 “Probe config” 卡片：单卡内联小时汇总 + 节点表，
  集群探针触发入口并入 24 小时卡片标题行，节点表新增 Config 列（hash 前 8 位，`title` 给全值）。
- 按管理员反馈按“只读 / 可写”拆 tab：`Details` 只留 Overview 与 Configuration，
  新增 `Settings` 承载 Update endpoint 表单、canary、Rotate shortId 与 Danger zone；
  顺序定为 `Probe`、`Details`、`Settings`，缺省仍 `Probe`。
- 纠正为管理员要求的两个 tab：`Details` 承载基础信息与探针证据，`Settings` 承载可编辑与
  危险操作；缺省 `Details`，旧 `probe` 取值不再合法。列表与探针运行页链接不再写 `?tab=`。
- 基础信息改为对齐的事实网格（`EndpointBasicsCard`）：字段名 + 等宽值 + 复制列，node 变可点链接，
  宽屏下身份列与 Reality 配置列并排，取消两张近乎空白的卡片。
- 新建主题 Spec、IMPLEMENTATION 与 HISTORY，冻结 URL 形态、tab 顺序与懒加载口径。
- 合并 `/endpoints/{endpoint_id}` 与 `/endpoints/{endpoint_id}/probe` 为单一 Endpoint Panel；
  旧路径从应用与 Storybook 路由表移除且不重定向，未匹配路径改由 `AppNotFound` 兜底。
- 集群探针触发入口从 details 卡片迁入 probe tab；details 卡片改名为 `Canary probe`。
- 侧栏 endpoint 子链接开始携带当前合法 `tab`；列表页与探针运行页入口改写为 `?tab=probe`。

## References

- `./SPEC.md`
- `./IMPLEMENTATION.md`
