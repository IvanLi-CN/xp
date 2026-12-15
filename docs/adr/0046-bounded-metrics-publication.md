# Publish bounded metrics by pull, driven by cluster membership

XP exposes a fixed, bounded metric family from each node's existing in-memory Resource
Snapshot over a read-only scrape credential, and advertises scrape targets from cluster
membership, so Prometheus can collect without XP becoming a time-series database. Resource
Monitoring keeps its own Rollups and History Repository; XP never serves trend history to a
collector.

## Considered Options

- A maintained static target list: nodes join, rejoin and are evicted, so a hand-written list
  drifts from Raft membership and silently drops new nodes.
- A leader-side aggregated endpoint: it would put a control-plane Mesh fan-out inside every
  scrape and collapse per-node series identity.
- `remote_write` from XP: it needs protobuf/snappy and unbounded retry buffering on nodes with
  a 128 MiB no-swap budget, and it hides the target liveness a scrape makes explicit.
- A generic exporter with arbitrary label or query selection: unbounded cardinality, which is
  what the original prohibition actually protected.

## Consequences

- One read-only cluster-wide secret is distributed to every node as a node-local hash and is
  never stored in Raft. A leaked node environment therefore exposes cluster-wide read-only
  metrics: bounded, and containing no user, membership or IP data.
- Verification is cached for 60 seconds, so revocation can lag up to 60 seconds and rotation
  must refresh the local cache.
- Node identity lives in scrape target labels, not in series. A node rebuilt under a new id
  starts a new series identity instead of merging with its predecessor's history.
- An unreadable measurement is omitted and described by a capability series; the exporter never
  reports zero for missing data.
- The specs that prohibited Prometheus now prohibit only an unrestricted metrics platform.
