# 发布意图治理实现状态

> 当前有效规范仍以 `./SPEC.md` 为准；这里记录实现覆盖、交付进度与 rollout
> 相关事实。

## Current Status

- Implementation: complete
- Lifecycle: active
- Catalog note: governance is merged and the corrective `v3.33.0` release is verified

## Coverage / rollout summary

- `release_intent.py` replays PR events through the unique merge event and validates type/channel.
- `release_readiness.py` evaluates exact-SHA main push workflow runs and reports all run
  diagnostics.
- `workflow_dispatch` requires explicit release type, channel, expected version, and reason.
- PR label gating reads the current label API, while automatic intent remains merge-event-only.
- `release-build.yml` runs Web, architecture-specific musl, and managed-runtime builds as parallel
  jobs and transfers run-scoped artifacts to the publisher.
- `release-performance.yml` reuses that graph with read-only permissions and machine-readable
  duration assertions; image assembly uses `push=false` and cache-only output.
- `performance_assert.py` reports a cache-receipt conflict before the wall-clock ceilings and
  rejects a sample whose jobs started on both sides of the current workflow attempt, because the
  attempt-scoped cache namespace cannot be half-restored.
- `crates/xp-proxy/src/ss2022_tests.rs` reserves its loopback port pair with retry, so a reservation
  collision no longer fails a cold performance sample.
- `release_readiness.py` requires exact-SHA main push success for `ci`, `fixture-policy`, and
  `xp-proxy-perf`; the workflow name and the required check name differ on purpose, so readiness
  matches the workflow name.
- Formal Release relies on exact-SHA readiness instead of repeating format, lint, and tests before
  artifact compilation.

## Delivery Evidence

- Governance PR #268 merged as `a633e02bac6ea6fe3098a349b76e46d9f9d102e2`; its automatic
  release run ended with `type:skip` and no artifacts.
- Target SHA `bd1defe4f211273b5ba925bfcf6673795583c484` passed `ci`, `fixture-policy`, and
  `xray-e2e` main push readiness; manual run `32342456887` completed successfully.
- Tag `v3.33.0`, GitHub Release assets/checksums, and GHCR `v3.33.0`, `3.33.0`, and `latest`
  multi-architecture manifests were verified.

## Operational Boundary

- When the release target changes a workflow file, the Actions `GITHUB_TOKEN` cannot push that
  tag without `workflow` scope. An owner must create the exact annotated tag with an authorized
  credential; the manual workflow then reuses it idempotently before building artifacts.

## Related Changes

- `.github/workflows/release.yml`
- `.github/workflows/release-build.yml`
- `.github/workflows/release-performance.yml`
- `.github/scripts/performance_assert.py`
- `.github/workflows/label-gate.yml`
- `.github/scripts/release_intent.py`
- `.github/scripts/release_readiness.py`

## References

- `./SPEC.md`
- `./HISTORY.md`

## 实现里程碑（Milestones）

- 唯一 type/channel label gate 和 merge-time event replay 可独立验证。
- 精确 SHA readiness 与 Manual Backfill expected-version guard 可独立验证。
- 治理 PR 合并后，目标 SHA 的 stable Release、checksums 和 GHCR 镜像完成验证。
