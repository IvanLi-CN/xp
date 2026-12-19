# Publish bounded metrics by pull, driven by cluster node records

XP exposes a fixed, bounded metric family from each node's existing in-memory Resource
Sample over a read-only scrape credential, and advertises scrape targets from the cluster's
DesiredState node records, so Prometheus can collect without XP becoming a time-series database.
Resource
Monitoring keeps its own Rollups and History Repository; XP never serves trend history to a
collector through this export. An online replay endpoint would be a separate decision with its own
endpoint and credential.

## Considered Options

- A maintained static target list: nodes join, rejoin and are evicted, so a hand-written list
  drifts from the recorded node set and silently drops new nodes.
- A leader-side aggregated endpoint: it would put a control-plane Mesh fan-out inside every
  scrape and collapse per-node series identity.
- `remote_write` from XP: it needs protobuf/snappy and unbounded retry buffering on nodes with
  a 128 MiB no-swap budget, and it hides the target liveness a scrape makes explicit.
- A generic exporter with arbitrary label or query selection: unbounded cardinality, which is
  one of the four concerns the original prohibition covered, alongside retention, privilege and
  deployment ownership.
- Reusing the cluster admin token as the scrape credential: the collector would hold the
  cluster root credential, so a leaked collector configuration could read and mutate every API
  surface, and rotating the admin token would break console and collection together.
- A per-node scrape credential: one collector configuration would need one secret per target,
  and a node rebuild would rotate it, so `http_sd_configs` could no longer authenticate every
  dynamic target with one `credentials_file`.

## Consequences

- One read-only cluster-wide credential is distributed to every node as a node-local argon2id
  hash and is never stored in Raft; only the collector holds the plaintext. A leaked node
  environment therefore yields no usable scrape credential. A leaked collector credential does
  reveal the bounded Resource Sample gauges plus the node identities and registered admin addresses
  listed in the target directory, which target discovery cannot avoid; it reveals no user,
  endpoint, IP or traffic series and grants no write path.
- Verification is cached per process as `SHA-256(token)`, four entries for 60 seconds, so
  repeated scrapes do not pay Argon2 each time. The hash is read at process start, so changing
  the credential takes the restart the CLI already asks for: a restarted process starts with an
  empty cache and rejects the old credential immediately. Revocation still requires that
  restart, because the hash is read once at start; until then the old credential remains valid
  on that node.
- A target address is the registered `api_base_url` origin: its host and its port, 443 when the
  origin omits one. Rewriting every target to 443 would point a node registered on another port
  at a closed listener and would collapse two nodes behind one host into a duplicate address.
- Node identity lives in scrape target labels, not in series. A node rebuilt under a new id
  starts a new series identity instead of merging with its predecessor's history.
- An unreadable measurement is omitted and described by a capability series; the exporter never
  reports a missing measurement value as zero. The only synthesized samples are `xp_metrics_info`
  and `xp_metrics_capture_suspended`, the latter 0 until the node has produced a first Resource
  Sample.
- The structural bound is a fixed family set. Series labels are limited to `version`, `role`,
  `mount`, `state` and `metric`; `cluster` and `node` are attached only as scrape target
  labels, so one response stays within 128 series. A `mount` label carries only the fixed token
  `root` or `data`, never a filesystem path; the renderer still caps any mount string at 128 bytes
  plus a digest suffix, truncated before presentation escaping so it never exceeds 265 rendered
  bytes, which keeps the body under a frozen 13.5 KiB even for an input the collector cannot
  produce. Every value is bounded too: a finite `f64` at or above 1e18, or non-zero and below 1e-4,
  prints in exponent form, so no sample spends hundreds of bytes on digits in either tail.
  Maximizing the mounts, the widest state label and every value together measures 13543 bytes.
  Cluster-wide it is the scrapeable node
  count times 128 series.
- The specs that prohibited Prometheus now exempt this bounded export; Loki, external TSDBs, cloud
  monitoring, arbitrary labels, queries and scripts remain prohibited, and none of them exports
  their history through it.
- Prometheus and its retention stay operator-owned: XP adds no resident collector, scrape
  scheduler or generated scrape configuration, so deployment ownership remains outside XP.
