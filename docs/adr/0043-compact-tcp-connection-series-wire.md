# Ship TCP connection history as sparse columnar series behind a query parameter

A 24h/1m `GET /api/admin/nodes/{node_id}/tcp-connections` answered 2.1 MB, and the shipping
panel read almost none of it: `TcpConnectionHistoryChart` maps `point.max` only, and the
`subjects` points were not read at all. Every bucket spent about 150 bytes on an RFC3339
timestamp, `min`/`avg`/`max` that are equal by construction at 1m, a `samples_expected` implied
by the resolution, and two per-point booleans whose bucket sets already exist at the top level.
The cost was paid twice: the browser download, and an XP-to-XP peer read whose client sends no
`Accept-Encoding` at all, which is why an oversized 90 s peer budget and a 100 s Web read bound
were the workaround.

The endpoint keeps its legacy shape byte-identical unless the request asks for
`series=compact`, which is gated by `admin.node-tcp-connections-compact-v1`. In that projection
buckets live in one grid (`window_start` plus `step_seconds`), and each series carries sparse
`at[]` indices with parallel columns: 1m emits only `max`, while 5m/daily emit
`min`/`max`/`avg`/`actual`, plus `expected` as a scalar when uniform and as a parallel array
otherwise. In the compact projection,
`per_endpoint_series` honors the resolved resolution and folds each bucket to its `max`; the
legacy shape keeps its per-minute zero fill. Equality is defined by decoding both shapes into
one bucket model, not by JSON bytes.

## Considered options

- A new `/tcp-connections/v2` path: rejected because it duplicates route, error, and capability
  surface for the same handler while the 3.22/3.21/3.20 Web still has to parse the legacy shape;
  both shapes exist either way, so the second path buys nothing.
- Cut the default over to the compact shape: rejected because the compatibility-window Web schema
  requires `points`, so the tab would fail to parse against a newer node until every PWA cache
  turned over.
- Paging the response: rejected as the primary fix because the window is bounded (1,440 or about
  2,016 buckets); the waste is per-point encoding, and `subjects` already has a count limit and a
  cursor in the target contract (the cursor itself is not shipped yet).
- Compression (gzip/brotli/zstd) as the fix: rejected as primary because the node would still
  construct and serialize 2 MB on a 1-vCPU, 128 MiB LXC, and the peer hop decodes nothing today.
  It stays a separate, size-gated safety net rather than a contract change.
- Dropping `total` because it is the sum of `classes`: rejected because `class_filter` keeps the
  unfiltered total, so a filtered client cannot reconstruct it.
