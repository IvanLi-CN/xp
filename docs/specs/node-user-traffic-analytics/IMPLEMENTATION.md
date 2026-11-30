# 节点与用户 Traffic 统计实现状态（#r26nc）

> 当前有效规范仍以 `./SPEC.md` 为准；这里记录实现覆盖、交付进度与 rollout 相关事实。

## Current Status

- Implementation: 已完成
- Lifecycle: active
- Catalog note: Node/User traffic rollups and detail tabs

## Coverage / rollout summary

- Backend sampling, retention, lifecycle cleanup, mirror/fan-out APIs and schema v2 are implemented.
- Sampling now selects a Traffic Source from the node's Ingress Runtime (`xray` stats or
  `xp-proxy` per-membership counters over the control socket) and persists the Sampling State, so a
  failed source yields gaps plus an explicit `sampling` object instead of zero buckets.
- Traffic Scope is the data-plane counter set. An uncounted membership no longer becomes a
  complete zero: node and user buckets carry the counted lower bound with `complete=false`,
  per-endpoint warnings name the gap, and `sampling.state` stays `active`. VLESS memberships
  inside the scope keep true-zero semantics; retained buckets are not backfilled.
- Node/User Traffic tabs share `TrafficView`; UTC range preference and fixed previous-period comparison are covered by Storybook stories.
- Gap and partial states are covered by the same Storybook stories.
- Traffic and TCP now share an ECharts SVG palette hook, themed tooltip surface,
  dashed axis pointer and static line emphasis guard. The palette re-resolves token
  colors when UiPrefs changes the resolved theme and after a persisted theme is first
  applied to the document root.
- Traffic tooltip content has a unit test, a deterministic Storybook preview and
  Playwright pointer-hover coverage in dark/light plus a 320px boundary check.
  TCP retains its hover regression coverage through the same helper and the same narrow viewport
  constraint; both charts use ECharts confinement and formatter content uses responsive widths
  rather than fixed minimums.
- IP usage was audited but intentionally remains outside the helper: its linked pointer
  events and custom-series interaction are distinct from the static Traffic/TCP contract.

## Remaining Gaps

- No implementation or evidence delivery gaps remain. Owner approved the final page-fallback visual evidence for commit and PR convergence.

## Related Changes

- `node-history-fallback`

## References

- `./SPEC.md`
- `./HISTORY.md`
- `../../solutions/web/echarts-svg-tooltip-theming-hover-stability.md`
