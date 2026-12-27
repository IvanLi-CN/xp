# Prometheus 可观测性历史

> 本主题把 XP 的长期可观测性历史从自建 History Repository 迁移到外部
> Prometheus，并定义导出、查询、回放和切换契约。

## Context and Scope

- Context: XP 当前用 History Repository、Source Delivery Journal 和本地历史库保存 Resource、Service
  Monitor、TCP、Traffic、Runtime、Endpoint Probe、Inbound IP 与 Resource Alert
  历史；这些数据是可观测性历史，不是控制面真值。
- In scope: 固定指标族与质量指标导出、节点故障回放缓冲、Prometheus 查询
  BFF、保留与放弃的历史视图、两阶段切换和兼容边界。
- Out of scope: Prometheus 的部署位置、HA、retention
  与容量管理；Raft/DesiredState、配额/封禁等控制与强制状态；旧历史迁移；per-IP、per-user 和 TCP
  per-subject 明细历史。

## Terms and Interfaces

- `Observability History`: 存储在外部 Prometheus TSDB、由 XP 查询的长期节点与集群观测记录。
- `Replay Buffer`: 节点保留最近 60 分钟窗口的有界缓冲，用于抓取恢复后按原始时间戳重放，
  不是历史存储；仅 resource 额外保留 1 个闭合桶用于溢出检测（resource 最多 61 个分钟
  rollup、traffic 最多 12 个 5 分钟桶、inbound IP 最多 60 分钟）。
- `Observation Gap`: 因节点宕机、采样失败或抓取未送达而不存在观测的时间范围；不等于零值。
- `Query Quality`: `complete` 或 `partial`，表示查询窗口是否只包含已观测值。
- Prometheus query endpoint: 节点本地配置的 Prometheus 兼容查询入口与凭据，XP 不假设其部署位置。
- Scrape paths: `/api/metrics`（节点级固定指标族）、`/api/metrics/endpoints`（Endpoint
  Probe）、`/api/metrics/monitors`（Service Monitor）。

## Requirements

### REQ-PROMHIST-001

- XP MUST treat Prometheus as the sole long-term Observability History store and MUST NOT introduce
  new long-term history storage inside XP.
- Phase 1 MUST keep the existing History Repository running while the exporter and Prometheus BFF
  are delivered; Web switch and cleanup are Phase 2 work. Phase 2 removes the repository.
- Phase 1 enabling `XP_PROMETHEUS_QUERY_URL` is an explicit opt-in per-node switch for the retained
  backend history views: when unset the legacy paths remain; when set, those views query Prometheus
  immediately without migrating old history, so ranges before Prometheus data are unavailable.
- Inputs: existing history streams and node-local observations.
- Outputs: retained backend history views are served from Prometheus when configured in Phase 1,
  except node-level unique IP and Resource Alert admin views, which remain on local paths until
  Phase 2; no new local history table is added.

### REQ-PROMHIST-002

- XP MUST retain Resource history, Runtime state timeline, Traffic node total/daily, TCP total and
  class history, Service Monitor availability, Endpoint Probe history with `endpoint_id`, node-level
  unique IP trend, and Resource Alert state history.
- XP MUST drop per-IP timeline/list and Geo cache, per-user traffic history (current-cycle quota
  usage remains local), and TCP per-subject detail.
- Inputs: retained feature list.
- Outputs: retained admin APIs and UI views; dropped views return not found or are removed from the
  UI.
- Phase 1 publishes node-level unique IP and Resource Alert metrics, but their admin views remain on
  the existing local paths until Phase 2; Phase 1 keeps dropped views on legacy paths while the
  History Repository remains. Phase 2 removes dropped views from the UI and API.

### REQ-PROMHIST-003

- The exporter MUST publish fixed metric families for every retained stream with explicit
  observation timestamps and bounded labels.
- Labels MUST be limited to fixed enumerations plus the existing bounded `mount` label on
  `/api/metrics` resource families, `source` on `xp_traffic_source_state`, `endpoint_id` on
  `/api/metrics/endpoints` and `monitor_id` on `/api/metrics/monitors`; the bounded history/status
  label set also includes `metric`, `stat`, `capability`, `component`, `status`, `kind`, `scope`,
  `severity`, `mode`, `resolution`, `class`, `stream`, and `result`. User, membership, IP, error
  text and target URL MUST NOT be exported as labels. Prometheus-backed Endpoint Probe history
  returns optional `target_id`, `target_url`, `error` and `config_hash` fields empty because those
  values are not exported.
- Inputs: in-memory and locally sampled observations.
- Outputs: Prometheus text exposition with original sample timestamps and fixed label sets.

### REQ-PROMHIST-004

- Every retained stream MUST publish its applicable quality metrics: capability or source state,
  sample timestamp, expected/captured sample counts where applicable, and capture suspended state.
- An unreadable measurement MUST NOT be published as zero; it MUST be omitted and described by its
  quality metric.
- Inputs: sampler capability and capture state.
- Outputs: quality series consumed by the BFF to compute Query Quality.

### REQ-PROMHIST-005

- Each node MUST retain bounded replay state for closed resource minute rollups (61 buckets),
  traffic five-minute buckets (12 buckets, 60 minutes) and inbound-IP minutes (60).
  Phase 1 persists resource rollups and watermarks in `metrics-replay.json`; traffic and
  inbound-IP replay buckets are derived from the existing local history stores until Phase 2
  replaces them with a persisted buffer.
- Latest-observation streams (Runtime, Endpoint Probe, Service Monitor, Resource Alert and the TCP
  latest closed minute) re-emit their current samples; Runtime status gauges and Resource Alert
  status use scrape/rollup sample timestamps so Prometheus lookback does not drop unchanged states,
  while event-like values (restart and opened timestamps) preserve their original occurrence time
  as values. TCP has no replay buffer in Phase 1; Phase 2 must source its latest closed minute from
  the in-memory collector, and scrape outages produce observation gaps.
- After a scrape outage, the exporter MUST replay missed buckets with their original timestamps
  before the current bucket; Prometheus MUST be configured with `out_of_order_time_window` of at
  least two hours. Service Monitor capture-gap expected slots MUST be emitted only for the last 90
  minutes; older gaps MUST set `xp_service_monitor_capture_gap_truncated` instead of emitting
  samples older than the out-of-order window.
- Host-down periods have no samples and are not replayed; timestamp gaps from host-down or
  unsampled periods MUST NOT emit `xp_metrics_replay_overflow`. Buffer overflow MUST drop the
  oldest buckets and mark affected results `partial` via `xp_metrics_replay_overflow`. Resource and
  traffic BFF queries MUST consult that marker; inbound IP replay MUST publish only sampled minutes
  rather than synthesizing zeroes for unsampled host-down gaps.
- `xp_metrics_replay_overflow{stream="resource|traffic|inbound_ip"} 1` is emitted for one scrape
  when that stream's replay buffer overflowed. The marker is a scrape-time sample without an
  explicit observation timestamp; BFF queries use `max_over_time` over the requested window and
  report `partial` when the marker falls inside that window.
- Inputs: closed observation buckets and last successful scrape watermark.
- Outputs: replayed samples that fill the gap in Prometheus.

### REQ-PROMHIST-006

- The BFF MUST query Prometheus through a node-local configurable query endpoint and credential; it
  MUST NOT accept arbitrary PromQL from the browser.
- The BFF MUST use fixed query templates, keep existing admin API paths and response shapes for
  retained features, enforce a 90-day default maximum window (configurable to retention), at most
  2000 points per query, a 10-second per-query deadline, an 8 MiB response body bound, a
  10-second result cache with a 32 MiB byte budget and at most 4 concurrent queries. A configured
  query token MUST NOT be sent over plaintext HTTP outside loopback.
- `GET /api/metrics`, `GET /api/metrics/endpoints` and `GET /api/metrics/monitors` MUST accept only
  the configured read-only scrape credential; admin tokens, login JWTs and internal signatures MUST
  be rejected, and an unconfigured node MUST answer 404 without advertising the scrape capability.
- When Prometheus is unavailable, times out, returns 5xx/401/403/404/405/408/429, or fails while
  reading a response body with a transport error, retained history APIs MUST return a structured
  `prometheus_unavailable`
  error without affecting real-time views, data plane, quota or ban. Only query-rejection responses
  such as 400/422 and malformed payloads map to `prometheus_query_rejected`.
- Inputs: admin history requests and Prometheus HTTP API responses.
- Outputs: existing JSON response shapes with `partial` or quality reasons where the legacy shape
  exposes them, or `prometheus_unavailable`.
- `GET /api/metrics/targets` MUST advertise `/api/metrics/endpoints` and `/api/metrics/monitors`
  only to nodes reporting `admin.metrics-scrape-history-v1`; legacy `admin.metrics-scrape-v1` nodes
  keep only `/api/metrics` so a rolling upgrade never publishes a path an older node cannot serve.
- Scrape target groups MUST carry a retained `metrics_path` label in addition to the reserved
  `__metrics_path__` label so the three paths for one address remain distinct after Prometheus
  relabeling; BFF `up` queries MUST filter by that label instead of matching every path.

### REQ-PROMHIST-007

- XP MUST retain Raft, DesiredState, quota/ban state (`usage.json`), current-cycle usage, current
  in-memory snapshots, SSE, local alert evaluation, scrape credentials and target directory.
- Quota, ban, data-plane enforcement and local alert evaluation MUST NOT depend on Prometheus
  availability.
- Inputs: existing control and forced-state paths.
- Outputs: unchanged enforcement and live views when Prometheus is unavailable.

### REQ-PROMHIST-008

- Endpoint Probe and Service Monitor history MUST use `endpoint_id` and `monitor_id` respectively;
  deleted endpoints and monitors MUST be hidden by the BFF using the current registry, and deleted
  TCP endpoints MUST be reported through `deleted_subjects`.
- The BFF MUST NOT call Prometheus `delete_series`; TSDB physical retention until retention expiry
  is accepted and documented.
- Inputs: registry state and Prometheus series.
- Outputs: query views hide deleted identities while raw TSDB retention remains.

### REQ-PROMHIST-009

- The cutover MUST be two-phase and MUST NOT migrate old history: Phase 1 adds exporter and BFF
  while the old repository and Web paths remain; Phase 2 removes repository code, outbox, local
  history stores, Raft history fields, ops commands and dropped Web views.
- Phase 2 MUST introduce capability `history.prometheus-v1`, bump schema, stop reading old history
  files without automatically deleting them, and leave cleanup to the operator.
- Before Phase 2 starts, the operator MUST take a consistent backup of `history.sqlite3` with its
  `-wal`/`-shm` files and any remaining local history stores, verify the Prometheus query endpoint
  and retention, and stop history writes. Because `history.sqlite3` also carries control state,
  the backup MUST either be taken while all XP writers are quiesced or with SQLite's online backup
  API; restoring it reverts control state too, so rollback MUST be limited to a quiesced window or
  preserve and restore control state separately. Rollback requires restoring those backups
  together with the previous XP binary; old binaries cannot read the bumped schema. The preserved
  history files remain untouched until the operator confirms cleanup.
- Inputs: deployment version and existing data files.
- Outputs: new capability and schema; old history files preserved on disk.

### REQ-PROMHIST-010

- XP MUST provide recording rule templates for 5m/15m/1h/daily aggregation and MUST NOT generate
  collector configuration. Phase 1 BFF queries use bounded raw-series range functions; operators
  may deploy the templates for dashboards or future BFF use. The templates live in the same
  Prometheus retention window and MUST NOT be described as extending retention or reducing Phase 1
  BFF query cost.
- The first release MUST assume one active Prometheus scraper per target; HA multi-scraper support
  requires `out_of_order_time_window` plus idempotent replay or active/passive. Single
  active-scraper replay of missed buckets also requires `out_of_order_time_window` of at least two
  hours.
- Inputs: Prometheus scrape configuration and templates.
- Outputs: templates cover the required resolutions; single active scraper semantics documented.

## Verification

### VER-PROMHIST-001

- Method: exporter unit and integration tests render every retained family with explicit
  timestamps, bounded labels and quality metrics; assert unreadable values are omitted, not zero.
- covers: `REQ-PROMHIST-003`, `REQ-PROMHIST-004`
- Pass condition: golden exposition output and label allowlist tests pass.

### VER-PROMHIST-002

- Method: replay buffer tests simulate missed scrapes, overflow and XP restart; assert original
  timestamps, ordering, oldest-drop and `partial` behavior.
- covers: `REQ-PROMHIST-005`
- Pass condition: replayed exposition contains missed buckets in ascending timestamp order and
  marks overflow.

### VER-PROMHIST-003

- Method: BFF tests use a mock Prometheus HTTP server; assert fixed query templates, limit
  enforcement, existing response shapes, `prometheus_unavailable`, and no arbitrary PromQL path.
- covers: `REQ-PROMHIST-006`
- Pass condition: retained admin endpoints return expected JSON and structured error on Prometheus
  failure.

### VER-PROMHIST-004

- Method: quota/ban/alert tests run with Prometheus unavailable; assert enforcement and local alert
  evaluation still work.
- covers: `REQ-PROMHIST-007`
- Pass condition: no control or forced-state test depends on the Prometheus client.

### VER-PROMHIST-005

- Method: registry tests assert deleted endpoints/monitors are hidden or return not found, TCP
  deleted subjects are reported, and the exporter never calls `delete_series`.
- covers: `REQ-PROMHIST-008`
- Pass condition: deleted identity absent from response; Prometheus admin API never invoked.

### VER-PROMHIST-006

- Method: upgrade tests cover Phase 1 compatibility and Phase 2 capability/schema/file handling;
  assert old history files remain and old binaries are rejected by the new schema.
- covers: `REQ-PROMHIST-001`, `REQ-PROMHIST-009`
- Pass condition: phase-specific compatibility and preservation assertions pass.

### VER-PROMHIST-007

- Method: recording rule template inspection test asserts the required resolutions are present;
  single-scraper semantics are documented.
- covers: `REQ-PROMHIST-010`
- Pass condition: templates cover required resolutions and no generated collector config is emitted.

### VER-PROMHIST-008

- Method: BFF and exporter tests assert retained views use Prometheus when configured, node-level
  unique IP and Resource Alert admin views remain local in Phase 1, dropped views stay on legacy
  paths, and TCP Prometheus responses keep legacy per-subject fields where Phase 1 still exposes
  them.
- covers: `REQ-PROMHIST-002`
- Pass condition: retained and dropped views follow the Phase 1 matrix without dropping required
  response fields.

## Related ADRs

- [ADR 0009](../../adr/0009-bounded-resource-monitoring-history.md)
- [ADR 0046](../../adr/0046-bounded-metrics-publication.md)
- [ADR 0054](../../adr/0054-prometheus-observability-history.md)

## Visual Evidence

- None

## References

- `./IMPLEMENTATION.md`
- `./HISTORY.md`
- `../metrics-publication/SPEC.md`
- `../cluster-history-repositories/SPEC.md`
