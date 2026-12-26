# Prometheus 可观测性历史主题历史

> 这里记录主题局部生命周期、替换、兼容性与必要背景；完整 ADR 取舍保留在 `docs/adr/`。

## Lifecycle / Compatibility

- Active. Phase 1 is additive: exporter and Prometheus-backed BFF land while the existing History
  Repository, local history paths and Web stay unchanged; configuring `XP_PROMETHEUS_QUERY_URL`
  opts retained backend history views into Prometheus without migrating old history, so ranges
  before Prometheus data are unavailable. Phase 2 switches/cleans the Web and removes the
  repository with a schema bump and `history.prometheus-v1` capability.

## Replacements / Background

- Created from ADR 0054 to make Prometheus the sole long-term Observability History store while
  retaining local control and forced state.
- Partially supersedes the History Repository boundary in ADR 0046; scrape credential, target
  discovery and bounded publication remain in force.

## Related Changes

- None

## References

- `./SPEC.md`
- `./IMPLEMENTATION.md`
- `../../adr/0054-prometheus-observability-history.md`
