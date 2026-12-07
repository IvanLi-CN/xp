# Implementation

> 当前有效规范仍以 `./SPEC.md` 为准；这里记录实现覆盖、交付进度与 rollout 相关事实。

## Current Status

- Implementation: 完成
- Lifecycle: active
- Catalog note: 主侧栏父行点击语义与当前 section 默认展开

## Implementation Coverage

- REQ-NAV-ROW-ACTIVE-SECTION：`web/src/components/ResourceNavigation.tsx` 的 `isRouteMatch`
  只比较 href 的路径部分（忽略 `tab` 等查询串）；`defaultExpanded` 以同一判定选择默认展开的
  section，路径变化时才重置，并在同一 effect 内按既有 `onResourceRequested` 请求子项数据。
- REQ-NAV-ROW-CLICK：父行容器统一处理点击，先走既有 `followLink`（保留 ⌘/Ctrl 新标签页语义），
  再对该 section 幂等展开；结构上不存在由父行触发的收起。
- REQ-NAV-ROW-TOGGLE：展开/折叠按钮 `stopPropagation` 后，对当前页所属 section 调用
  `toggleItem`（不导航）；对其他 section 调用 `openItem` + `onNavigate`，与父行点击同结果。
- REQ-NAV-ROW-SCOPE：非资源条目只导航，不渲染展开按钮。
- Verification commands: `cd web && bun run typecheck`；`cd web && bun run lint`；
  `cd web && bunx vitest run src/components/ResourceNavigation.test.tsx`；
  `cd web && bunx vitest run src/components/AppResourceNavigation.test.tsx`。
- Rollout facts: `ResourceNavigation.stories.tsx` 的场景由 `IndexCollapsed` 更名为 `IndexExpanded`
  （索引页现在默认展开），Storybook public id 随之变化。

## 验证结果

- 单元测试：`ResourceNavigation.test.tsx` 与 `AppResourceNavigation.test.tsx` 共 16 passed
  （索引页默认展开并请求子项数据、带查询串的子链接仍判定为当前项、父行点击展开并导航、
  重复点击不收起、当前 section 按钮只切换、非当前 section 按钮导航并展开、
  手动收起在同路径下保持、非资源条目只导航、endpoint 子链接携带合法 tab 且非法值不携带）。
- `tsc -b`：通过；`biome check`：通过。
- Storybook play（`resource-navigation-polish`）：`ResourceNavigation.stories.tsx` 通过
  （`test-storybook --includeTags resource-navigation-polish`）。
- E2E：`web/tests/e2e/sidebar-navigation.spec.ts` 验证索引路由下侧栏请求并列出当前 section
  的子项，而不是渲染空态。

## Remaining Gaps

- 无。子项列表的滚动模型仍归 `docs/specs/scroll-containers`。

## Related Changes

- 见 `./HISTORY.md`。

## References

- `./SPEC.md`
- `./HISTORY.md`
