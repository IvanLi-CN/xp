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

- None. Record PR, commit, review, and compatibility references here; do not add task history to
  `SPEC.md`.

## References

- `./SPEC.md`
- `./IMPLEMENTATION.md`
