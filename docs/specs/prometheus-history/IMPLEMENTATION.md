# Prometheus 可观测性历史实现状态

> 当前有效规范仍以 `./SPEC.md` 为准；这里记录实现覆盖、交付进度与 rollout 相关事实。

## Current Status

- Implementation: in progress
- Lifecycle: active
- Catalog note: Phase 1 exporter and Prometheus-backed BFF landed; Web cleanup and Phase 2 removal
  remain.

## Implementation Coverage

- `REQ-PROMHIST-003` and `REQ-PROMHIST-004` cover the resource minute rollup
  family (`xp_resource_minute`, per-metric `xp_resource_samples_expected`,
  `xp_resource_samples_captured` and `xp_resource_metric_capability`), runtime status gauges and
  latest restart lifecycle event timestamps,
  Endpoint Probe metrics on `/api/metrics/endpoints`, Service Monitor metrics on
  `/api/metrics/monitors` (including per-slot `xp_service_monitor_expected_slot`), Resource Alert
  gauges, traffic bucket/cycle/source-state metrics, TCP connection gauges/quality flags and
  node-level inbound unique IP counts.
- `REQ-PROMHIST-005` covers bounded replay state with watermarks and resource minute rollups
  (61 buckets) in `${XP_DATA_DIR}/metrics-replay.json`, plus `xp_metrics_replay_overflow` markers
  for actual buffer overflow. Phase 1 traffic five-minute buckets (12 buckets / 60 minutes) and
  sampled inbound-IP minutes (60) are derived from the existing local history stores; persisting
  them before Phase 2 removes those stores remains a gap. Timestamp gaps from host-down or
  unsampled periods do not mark overflow; inbound-IP replay does not synthesize zeroes for
  unsampled gaps. Closed resource rollups are seeded back into replay state from
  `resource_metrics.sqlite3` on restart, so a restart before the next scrape does not lose the
  latest closed bucket. Service Monitor capture-gap expected slots are emitted only for the last
  90 minutes; older gaps set `xp_service_monitor_capture_gap_truncated`.
- `REQ-PROMHIST-006` covers Prometheus-backed resource, node history, node traffic, TCP connections,
  Service Monitor history and Endpoint Probe history BFF queries with fixed PromQL, closed-bucket
  alignment, bounded windows/points, byte-bounded caching, `no_proxy` loopback client isolation and
  `prometheus_unavailable`; 5xx/401/403/404/405/408/429 and response-body transport failures map
  to unavailable. Scrape target groups carry `metrics_path` and BFF `up` queries filter by it.
- `REQ-PROMHIST-007` keeps existing control and forced-state paths untouched.
- `REQ-PROMHIST-010` provides `contracts/recording-rules.yaml` for 5m/15m/1h/daily aggregation;
  Phase 1 BFF queries use bounded raw-series range functions and do not consume the templates.
  The templates live in the same Prometheus retention window and do not extend retention or reduce
  Phase 1 BFF query cost. The template uses per-selector `offset` and stays compatible with
  Prometheus 2.45+; bucket-start resource/TCP selectors use `offset 2m`, bucket-end traffic and
  latest service-monitor selectors use `offset 1m`.
- Phase 1 keeps the existing Web UI and legacy API paths unchanged; node-level unique IP and
  Resource Alert admin views remain on local paths until Phase 2. Dropped views and dead code are
  removed in Phase 2.
- `/api/metrics/targets` advertises `/api/metrics/endpoints` and `/api/metrics/monitors` only to
  nodes reporting `admin.metrics-scrape-history-v1`; legacy `admin.metrics-scrape-v1` nodes keep
  receiving only `/api/metrics`.
- Verification commands:
  ```sh
  cargo fmt --check
  cargo clippy --lib -- -D warnings
  cargo test --lib metrics_publication
  cargo test --lib prometheus_history
  cargo test --lib service_monitors::history::prometheus::prometheus_tests
  cd web && bun run typecheck
  cd web && bun run lint
  cd web && bun run test -- src/views/NodeDetailsPage.test.tsx src/views/UserDetailsPage.test.tsx
  ```
- Rollout facts: Phase 1 keeps the existing History Repository and local history stores active; the
  BFF uses Prometheus only when `XP_PROMETHEUS_QUERY_URL` is configured, otherwise existing history
  paths remain available. Setting the URL switches retained backend views immediately without
  migrating old history, so pre-enable ranges are unavailable until Prometheus has data.

## Coverage / rollout summary

- ADR 0054 records the architecture decision.
- Existing `docs/specs/metrics-publication` remains the owner of scrape credential, target
  discovery, bounded Resource Sample publication and the scrape endpoints that carry the bounded
  history observation families; `prometheus-history` owns the history query/export contracts.
- Operators MUST configure Prometheus `out_of_order_time_window` of at least two hours for
  single-active-scraper replay; HA multi-scraper support needs idempotent replay or active/passive.
- Recording rule templates are provided in `./contracts/recording-rules.yaml`; XP never generates
  Prometheus scrape or rule configuration.

## Remaining Gaps

- Persist Phase 1 traffic and inbound-IP replay buffers before Phase 2 removes the local history
  stores, and define the Phase 2 TCP latest-minute source without `tcp_connections.sqlite3`.
- Add Prometheus BFF query paths for node-level unique IP trend and Resource Alert state history, or
  keep them on legacy paths until Phase 2 as documented in `REQ-PROMHIST-002`.
- Prometheus `out_of_order_time_window` integration validation against a real Prometheus instance.
- Remove dropped IP usage, per-user traffic and TCP subject Web views, dead panels/hooks and legacy
  API paths in Phase 2.
- Phase 2 repository, outbox, local history store, Raft field and ops command removal.

## Related Changes

- None

## References

- `./SPEC.md`
- `./HISTORY.md`
- `./contracts/recording-rules.yaml`
- `../../adr/0054-prometheus-observability-history.md`
