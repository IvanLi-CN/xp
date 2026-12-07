# Implementation

> 当前有效规范仍以 `./SPEC.md` 为准；这里记录实现覆盖、交付进度与 rollout 相关事实。

## Current Status

- Implementation: 完成
- Lifecycle: active
- Catalog note: Endpoint 详情页与探针统计页合并为带 Panel Tab 的单一 Panel

## Implementation Coverage

- REQ-ENDPOINT-TAB-URL：`web/src/views/endpointPanelTabs.ts`（取值、标签与断言）、
  `web/src/router.tsx`（`tab` 校验与旧路由删除）、`web/src/views/EndpointDetailsPage.tsx`
  （`useSearch` 恢复与写回）。
- REQ-ENDPOINT-TAB-CONTINUITY：`web/src/components/AppResourceNavigation.tsx`
  将合法 `tab` 拼入 endpoint 子链接；`web/src/views/EndpointProbeRunPage.tsx` 的 “View stats”
  返回 Details tab。
- REQ-ENDPOINT-TAB-CONTENT：`details` 面板 = `EndpointBasicsCard`（对齐的只读事实网格：
  endpoint_id / node / listen_port / kind + Reality 配置，机器值带复制入口，node 为链接）
  - `EndpointProbeTab`；`settings` 面板 = Update endpoint 表单、canary 卡片、Rotate shortId
    与 Danger zone。
- REQ-ENDPOINT-TAB-ORDER / HEADER / LAZY / PROBE-ACTION：
  `web/src/views/EndpointDetailsPage.tsx`（`ModuleTabsLayout` 外壳、唯一身份页头、按 active tab
  门控的探针查询与 Refresh、离线无缓存数据时 `PageState` 的不可用态）与
  `web/src/views/EndpointProbeTab.tsx`（探针历史、节点名称排序、canary 之外的集群探针触发入口）。
- REQ-ENDPOINT-TAB-CONTINUITY：`web/src/views/EndpointDetailsPage.tsx` 的 tab 切换写 URL 时传
  `ignoreBlocker: true`，未保存修改拦截器不会取消同一 endpoint 内的 tab 切换。
- REQ-ENDPOINT-TAB-REMOVAL：`web/src/components/AppNotFound.tsx` 挂在根路由与 `app` 路由的
  `notFoundComponent`（`/endpoints/*` 未匹配时命中后者）；`web/.storybook/preview.tsx` 同步删除
  旧路由并挂载同一兜底。
- canary 卡片：`web/src/views/EndpointCanaryProbeCard.tsx` 自含 mutation 与结果状态，
  由 settings tab 在 managed-default 时渲染。
- 列表入口改写：`web/src/components/EndpointsTable.tsx` 的两个探针链接改为
  `/endpoints/$endpointId`（不携带 `tab`，落默认 `Details`）。
- Verification commands: `cd web && bun run typecheck`；`cd web && bun run lint`；
  `cd web && bunx vitest run src/views/EndpointProbeTab.test.tsx`；
  `cd web && bunx vitest run src/views/EndpointDetailsPage.test.tsx`
  （tab 切换忽略拦截器、离线不可用态、Refresh 门控）；
  `cd web && bunx vitest run src/views/EndpointProbeRunPage.test.tsx`；
  `cd web && bun run test-storybook`（tag `endpoint-panel-tabs`）。
- Rollout facts: 旧路径 `/endpoints/{endpoint_id}/probe` 已从应用与 Storybook 路由表移除，
  不提供重定向；未匹配路径由 `AppNotFound` 呈现。

## 验证结果

- `tsc -b`：通过（exit 0）。
- `biome check`（本主题改动文件）：通过，无修复项。
- 单元测试：`EndpointProbeTab.test.tsx` 8 passed；`EndpointDetailsPage.test.tsx` 15 passed
  （默认 Details、`?tab=details` 渲染基础信息与探针证据、`?tab=settings` 只渲染表单且不发起
  探针历史请求、非法值回退 Details、tab 顺序 `Details`/`Settings` 与写回 URL）。
- Storybook play：`endpoint-panel-tabs` 4 passed、`managed-vless-autocomplete` 8 passed、
  `endpoint-vless-xhttp` 6 passed、`endpoint-mihomo-smux` 5 passed。
- Playwright E2E：`managed-vless-autocomplete.spec.ts` 2 passed（已改走 `?tab=settings`）。

## Remaining Gaps

- 无。探针采集、留存与参与节点分母语义未改动。

## Related Changes

- 见 `./HISTORY.md`。

## References

- `./SPEC.md`
- `./HISTORY.md`
