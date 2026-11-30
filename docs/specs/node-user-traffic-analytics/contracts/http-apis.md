# Traffic HTTP API Contract

## Common response shape

Traffic responses use UTC RFC3339 timestamps and return current and immediately preceding equal-length windows:

```json
{
  "timezone": "UTC",
  "window": "24h|31d",
  "window_start_at": "RFC3339",
  "window_end_at": "RFC3339",
  "summary": {
    "mode": "cycle|rolling_30d",
    "cycle_start_at": "RFC3339|null",
    "cycle_end_at": "RFC3339|null",
    "uplink_bytes": 0,
    "downlink_bytes": 0,
    "total_bytes": 0,
    "complete": false,
    "tracking_since": "RFC3339|null"
  },
  "current": [
    {
      "start_at": "RFC3339",
      "end_at": "RFC3339",
      "uplink_bytes": 0,
      "downlink_bytes": 0,
      "total_bytes": 0,
      "complete": true,
      "is_current_day": false
    }
  ],
  "reference": [],
  "partial": false,
  "sampling": {
    "state": "active|unavailable|unsupported",
    "source": "xray|xp_proxy",
    "detail": "string|null"
  },
  "warnings": [],
  "last_sample_at": "RFC3339|null"
}
```

`sampling` is optional: it is absent on nodes that have never attempted a sample and on backends
that predate it, and a client treats absent as `active`. `sampling.state=active` means the node's
Traffic Source answered; `unavailable` means the source exists but could not be read now;
`unsupported` means that source cannot report per-membership counters at all. Any non-`active` state
implies `partial=true` and null points — a zero `total_bytes` with `complete=true` must never be
produced from a failed sample.

`sampling.state` describes whether the Traffic Source answered, not whether its **Traffic Scope**
covers every membership. A source may be `active` while one or more memberships are outside its
scope (for example SS2022 memberships on an `xp-proxy` runtime). Those memberships are not zero
traffic; the report is partial and carries an endpoint-scoped warning.

`current` and `reference` always contain aligned points for the requested window (`288` five-minute
points for `24h`, `31` daily points for `31d`). A `null` byte field means the value is unknown for
that bucket: a missing sample, an unreadable source, the first tracked sample, a sampling gap, a
counter reset, or a Traffic Source change. Clients must render a gap and must not fill, interpolate,
or carry forward values. A point may instead carry byte fields together with `complete=false` when
the Traffic Source answered but its Traffic Scope excludes one or more memberships. Those bytes are
a **Traffic Lower Bound**: clients must render the value and surface `partial` plus the
corresponding warnings, and must not present it as a complete total. `partial=true` is returned when
either window, the summary, or a remote node is incomplete.

Cross-node user aggregation sums lower-bound points; it only turns a merged bucket into `null` when
a contributing node has no value for that bucket, never merely because that bucket is incomplete.
The merged bucket stays `complete=false` and the report stays `partial=true`.

Scope-gap warnings are recorded with each bucket, so a historical window explains its own
partiality. A node bucket carries one warning per uncounted endpoint, aggregated by membership
count and naming only the endpoint. A user bucket additionally names each uncounted membership key,
which is the `{user_id}::{endpoint_id}` identity of that user's own uncounted membership.

The node response wraps the common shape as `{ "node": {...}, "traffic": {...} }`. The user response wraps it as `{ "user": {"user_id", "display_name"}, "traffic": {...}, "nodes": [{"node_id", "node_name"}], "partial": bool, "unreachable_nodes": [] }`.

## Node endpoint

`GET /api/admin/nodes/{node_id}/traffic?window=24h|31d`

Returns the node aggregate, including endpoint probe traffic, from the panel mirror or the local node.

## User endpoint

`GET /api/admin/users/{user_id}/traffic?window=24h|31d&node_id=<optional>`

Returns user traffic aggregated across all reachable nodes unless `node_id` is supplied. The response additionally contains `partial`, `unreachable_nodes`, and the available node descriptors.

## Internal endpoints

- `GET /api/admin/_internal/nodes/traffic/local?window=24h|31d`
- `GET /api/admin/_internal/users/{user_id}/traffic/local?window=24h|31d`
- `DELETE /api/admin/_internal/users/{user_id}/traffic/local`

All internal traffic endpoints require the existing internal signature authentication. The DELETE
endpoint clears the local user rollup after a replicated cluster-wide user deletion.
