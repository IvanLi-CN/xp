# Implementation

> 当前有效规范仍以 `./SPEC.md` 为准；这里记录实现覆盖、交付进度与 rollout 相关事实。

## Current Status

- Implementation: 未开始
- Lifecycle: active
- Catalog note: Endpoint 详情页与探针统计页合并为带 Panel Tab 的单一 Panel

## Implementation Coverage

- Requirement coverage: 待实现。预计落点：`web/src/router.tsx`（路由与 `tab` 校验）、
  `web/src/views/endpointPanelTabs.ts`（取值与断言）、`web/src/views/EndpointDetailsPage.tsx`
  （Panel 外壳与两个 tab）、`web/src/views/EndpointProbeStatsPage.tsx`（并入 probe tab 后
  移除独立路由组件）、`web/src/components/AppResourceNavigation.tsx`（子链接携带合法 tab）、
  `web/src/components/EndpointsTable.tsx` 与 `web/src/views/EndpointProbeRunPage.tsx`
  （入口链接改写）。
- Verification commands: `cd web && bun run lint`；`cd web && bun run typecheck`；
  `cd web && bun run test`；`cd web && bun run test-storybook`。
- Rollout facts: 尚未实现；旧路径 `/endpoints/{endpoint_id}/probe` 将直接从路由表移除，
  不提供重定向。

## Coverage / rollout summary

- 当前尚未记录额外 rollout 事实。

## Remaining Gaps

- 待实现：REQ-ENDPOINT-TAB-URL、CONTINUITY、ORDER、HEADER、LAZY、PROBE-ACTION、REMOVAL
  全部条目。
- 待同步：`docs/ops/endpoint-probe.md` 中探针触发入口与 canary 卡片的页面位置描述。

## Related Changes

- None

## References

- `./SPEC.md`
- `./HISTORY.md`
