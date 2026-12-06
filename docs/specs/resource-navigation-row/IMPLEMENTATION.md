# Implementation

> 当前有效规范仍以 `./SPEC.md` 为准；这里记录实现覆盖、交付进度与 rollout 相关事实。

## Current Status

- Implementation: 未开始
- Lifecycle: active
- Catalog note: 主侧栏父行点击语义与当前 section 默认展开

## Implementation Coverage

- Requirement coverage: 待实现。预计落点：`web/src/components/ResourceNavigation.tsx`
  （父行点击处理、默认展开判定改为索引页或子路径、手动收起存续）。
- Verification commands: `cd web && bun run lint`；`cd web && bun run typecheck`；
  `cd web && bun run test`。
- Rollout facts: 现有断言 “starts collapsed at the exact index route” 与本次契约冲突，
  必须改为索引页默认展开并补父行点击用例。

## Coverage / rollout summary

- 当前尚未记录额外 rollout 事实。

## Remaining Gaps

- 待实现：REQ-NAV-ROW-CLICK、REQ-NAV-ROW-TOGGLE、REQ-NAV-ROW-ACTIVE-SECTION、
  REQ-NAV-ROW-SCOPE 全部条目。

## Related Changes

- None

## References

- `./SPEC.md`
- `./HISTORY.md`
