# Ops: single-image Docker deployment

This guide covers the official single-image runtime for one `xp` cluster node per container.

Owner-facing deployment walkthrough:

- `docs/ops/docker-deployment-guide.md`

## What the image contains

`ghcr.io/ivanli-cn/xp` bundles:

- `xp`
- `xp-ops`
- real embedded `web/dist`
- `xray`
- `cloudflared`
- `tini`

The image entrypoint is fixed to:

```bash
xp-ops container run
```

## Runtime contract

### Required environment variables

| Key                                            | Required when                | Notes                                                                                                                                                                           |
| ---------------------------------------------- | ---------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `XP_NODE_NAME`                                 | always                       | Node display name                                                                                                                                                               |
| `XP_ADMIN_TOKEN` or `XP_ADMIN_TOKEN_HASH`      | bootstrap node               | Required on every bootstrap-node start; a low-memory hash also rotates an existing joined node on restart                                                                       |
| `XP_JOIN_TOKEN`                                | join node first start        | Safe to keep set after join; restart will not re-run `xp join` if data already exists                                                                                           |
| `XP_METRICS_SCRAPE_TOKEN_HASH`                 | optional                     | Argon2id PHC (`m=4096,t=3,p=1`) of the read-only scrape credential; only the hash goes here, the collector holds the plaintext. Empty or not-verifiable disables `/api/metrics` |
| `XP_API_BASE_URL`                              | `XP_ENABLE_CLOUDFLARE=false` | Must be an HTTPS origin                                                                                                                                                         |
| `XP_ENABLE_CLOUDFLARE=true`                    | optional                     | Enables Cloudflare provisioning + local `cloudflared`                                                                                                                           |
| `XP_CLOUDFLARE_ACCOUNT_ID`                     | tunnel enabled               | Cloudflare account id                                                                                                                                                           |
| `XP_CLOUDFLARE_HOSTNAME`                       | tunnel enabled               | Public hostname served by Tunnel                                                                                                                                                |
| `XP_CLOUDFLARE_ZONE_ID`                        | optional                     | Strongly recommended to avoid a zone lookup on startup                                                                                                                          |
| `XP_CLOUDFLARE_TUNNEL_NAME`                    | optional                     | Defaults to `xp-<node-name>`                                                                                                                                                    |
| `XP_ACCESS_HOST`                               | optional                     | Recommended when DDNS is enabled; use the public endpoint hostname (for example `node-1-ep.example.com`)                                                                        |
| `XP_CLOUDFLARE_DDNS_ENABLED=true`              | optional                     | Enables runtime DDNS for `XP_ACCESS_HOST`                                                                                                                                       |
| `XP_CLOUDFLARE_DDNS_ZONE_ID`                   | DDNS enabled                 | Optional when Tunnel and DDNS share the same zone; otherwise provide it explicitly                                                                                              |
| `XP_VLESS_CANARY_BIND`                         | optional                     | Loopback TLS canary bind for xp-managed VLESS fallback; defaults to `127.0.0.1:39043`                                                                                           |
| `XP_VLESS_CANARY_ACME_CONTACT_EMAIL`           | optional                     | ACME contact email for Let's Encrypt DNS-01                                                                                                                                     |
| `XP_VLESS_CANARY_CLOUDFLARE_ZONE_ID`           | optional                     | Overrides the canary DNS-01 zone; when unset, runtime first reuses `XP_CLOUDFLARE_DDNS_ZONE_ID`, then falls back to host-derived lookup                                         |
| `XP_VLESS_CANARY_DNS_PROPAGATION_TIMEOUT_SECS` | optional                     | DNS-01 DoH visibility wait budget; defaults to `180` seconds                                                                                                                    |
| `XP_DEFAULT_VLESS_PORT`                        | optional                     | Bootstrap port used only when the managed default VLESS endpoint is missing; managed SNI is derived from `XP_ACCESS_HOST`                                                       |
| `XP_DEFAULT_VLESS_SERVER_NAMES`                | optional                     | Deprecated bootstrap compatibility input; validated only when `XP_DEFAULT_VLESS_PORT` is set and never chooses managed VLESS SNI                                                |
| `XP_DEFAULT_VLESS_FINGERPRINT`                 | optional                     | Defaults to `chrome`                                                                                                                                                            |
| `XP_DEFAULT_SS_PORT`                           | optional                     | Bootstrap port used only when the managed default SS2022 endpoint is missing                                                                                                    |
| `XP_REVERSE_MESH_ENABLED`                      | legacy compatibility input   | Ignored by the current Native Reverse quarantine; assignments are retained for diagnosis and Direct/Public remains available                                                    |
| `XP_RAFT_ENABLE_ELECT`                         | optional                     | Node-local automatic Raft election switch; defaults to `true` when unset, while empty or invalid values fail startup                                                            |
| `CLOUDFLARE_API_TOKEN`                         | tunnel enabled               | Required on every start when Tunnel is enabled                                                                                                                                  |

### Derived values

- `XP_BIND` defaults to `0.0.0.0:62416`
- `XP_XRAY_API_ADDR` defaults to `127.0.0.1:10085`
- `XP_DATA_DIR` defaults to `/var/lib/xp/data`
- When `XP_ENABLE_CLOUDFLARE=true` and `XP_API_BASE_URL` is unset, it becomes `https://<XP_CLOUDFLARE_HOSTNAME>`
- When `XP_ACCESS_HOST` is unset, it is derived from `XP_CLOUDFLARE_HOSTNAME` or `XP_API_BASE_URL`
- `XP_VLESS_CANARY_BIND` defaults to `127.0.0.1:39043`
- `XP_RAFT_ENABLE_ELECT` defaults to `true` only when unset and is forwarded verbatim by both
  shipped Compose templates (`${XP_RAFT_ENABLE_ELECT-true}`) and `xp-ops container run`, so
  explicit empty or invalid values fail startup. Set `false` on a non-bootstrap voter to suppress
  automatic timeout elections while keeping at least two stable `XP_RAFT_ENABLE_ELECT=true` voters
  and keeping single-node bootstrap clusters enabled. Restarting the current leader with `false`
  does not step it down from a persisted self-committed vote; hand leadership to a stable
  `XP_RAFT_ENABLE_ELECT=true` voter first (manual `xp-ops xp transfer-leader` still works).
- When `XP_CLOUDFLARE_DDNS_ENABLED=true`, `xp-ops container run` writes the runtime DDNS token file before starting `xp` and injects the resolved `XP_CLOUDFLARE_DDNS_ZONE_ID`
- Xray defaults to `GOMEMLIMIT=48MiB` and `GOGC=100`; cloudflared defaults to
  `GOMEMLIMIT=12MiB`, `GOGC=50`, and disabled management diagnostics. The image
  contains the same pinned, checksummed low-memory binaries published with the
  XP Release. Explicit `XP_XRAY_*` and `XP_CLOUDFLARED_*` values override the
  defaults.

### Persistent volumes

Mount all three of these paths:

- `/var/lib/xp/data`
- `/etc/cloudflared`
- `/etc/xp-ops/cloudflare_tunnel`

They persist:

- cluster metadata / raft state / certificates
- the local `local_state.sqlite3` snapshot store, plus `uptime.sqlite3` and
  `tcp_connections.sqlite3` WAL stores with their bounded history buffers
- the local `resource_metrics.sqlite3` WAL store containing bounded 24-hour resource Rollups,
  capture gaps, policy, alert state, and buffer drop statistics
- VLESS HTTPS canary ACME account key / cert / key under `/var/lib/xp/data/vless-https-canary`
- `cloudflared` credentials and config
- Cloudflare Tunnel settings (`settings.json`)

## Automatic reconciliation on restart

The container entrypoint treats the mounted data volume as the source of truth for `cluster_id` / `node_id`, but it also reconciles operator-managed fields from environment variables:

- Existing `metadata.json` is automatically realigned when `XP_NODE_NAME`, `XP_ACCESS_HOST`, or `XP_API_BASE_URL` changes
- After `xp` is running, the same values are synced back into the Raft state machine and membership metadata
- On an existing joined node, an explicit `XP_ADMIN_TOKEN_HASH` replaces the persisted
  administrator hash before XP starts. It must use Argon2id `m=4096,t=3,p=1`; a first join
  always retains the hash returned by its leader.
- On join nodes, the first runtime reconcile reuses the `leader_api_base_url` carried by `XP_JOIN_TOKEN`, so default endpoints and node-meta sync do not depend on the local follower learning leader routing first
- Managed default endpoint bootstrap runs on every start:
  - a missing endpoint is created from its bootstrap env when no same-kind endpoint can be adopted
  - an existing or auto-adopted endpoint keeps the port stored in Raft, even if the env differs or
    is absent
  - changing or removing env does not patch or delete an existing endpoint

The managed default endpoint contract is:

- VLESS bootstrap: set `XP_DEFAULT_VLESS_PORT`; managed SNI is derived from `XP_ACCESS_HOST`
- SS2022 bootstrap: set `XP_DEFAULT_SS_PORT`
- Existing endpoint reconfiguration: use the Admin UI or
  `PATCH /api/admin/endpoints/{endpoint_id}`; use the endpoint delete operation for intentional
  removal
- Intentional rebootstrap: change the bootstrap env, explicitly delete the endpoint through the
  Admin UI/API, ensure no other same-kind endpoint can be adopted, then restart the container;
  retaining the old env after deletion recreates the old port under the same precondition

For managed VLESS REALITY endpoints, `server_names` is fixed to `[XP_ACCESS_HOST]` without a port,
and `reality.dest` is automatically set to `XP_VLESS_CANARY_BIND`.
`XP_DEFAULT_VLESS_SERVER_NAMES` is accepted only as a deprecated bootstrap compatibility input: it
is ignored when `XP_DEFAULT_VLESS_PORT` is absent and, when bootstrap is active, is validated but
does not choose managed SNI. Each managed VLESS endpoint may carry its own `canary_upstream` plus an
`accepted_authorities` alias set; aliases use `host[:port]`, and omitting the port means HTTPS
default `443`. `GET/HEAD /generate_204` is always answered by xp, and other requests route by
canonical `Host`/`:authority` or one of the accepted aliases to the endpoint upstream. Public
misses are exposed as plain text `404 Not Found`.

If the entrypoint needs to take over an existing endpoint and there is exactly one endpoint of that kind on the current node, it adopts that endpoint without changing its port instead of creating a duplicate. Multiple same-kind endpoints are treated as an operator error and must be cleaned up manually.

For a multi-node internal-auth v2 cutover, use a maintenance window and replace every node from
the same immutable image digest. The fixed entrypoint cannot receive a new `container run` flag,
so invoke the target image's marker command against its normal persistent volume before starting
the target image:

```bash
export XP_IMAGE=ghcr.io/ivanli-cn/xp@sha256:<target-image-digest>
export XP_COMPOSE=deploy/docker/compose.bootstrap.yml # or compose.join.yml
docker compose -f "$XP_COMPOSE" pull xp
docker compose -f "$XP_COMPOSE" run --rm --no-deps --entrypoint xp-ops xp \
  container mark-internal-auth-v2-cutover --data-dir /var/lib/xp/data
docker compose -f "$XP_COMPOSE" up -d xp
```

The marker is consumed by the v2 binary before it serves control-plane traffic. If the new
container fails before consumption, restore the prior `XP_IMAGE` digest and cancel the prepared
marker through the target image:

```bash
docker compose -f "$XP_COMPOSE" run --rm --no-deps --entrypoint xp-ops xp \
  container cancel-internal-auth-v2-cutover --data-dir /var/lib/xp/data
```

Once the v2 epoch record is durable, v1 rollback is unsupported. Restore a pre-cutover data backup
or finish recovery with the v2 image. Web upgrade remains unavailable until the v2 epoch is durable.

## Bootstrap node

Reference Compose file:

- `deploy/docker/compose.bootstrap.yml`

Typical flow:

```bash
export XP_IMAGE=ghcr.io/ivanli-cn/xp:latest
export XP_NODE_NAME=node-1
export XP_ADMIN_TOKEN='replace-with-a-strong-secret'
export XP_ENABLE_CLOUDFLARE=true
export XP_CLOUDFLARE_ACCOUNT_ID=...
export XP_CLOUDFLARE_ZONE_ID=...
export XP_CLOUDFLARE_HOSTNAME=node-1.example.com
export XP_ACCESS_HOST=node-1-ep.example.com
export XP_CLOUDFLARE_DDNS_ENABLED=true
export XP_CLOUDFLARE_DDNS_ZONE_ID=...
export XP_VLESS_CANARY_ACME_CONTACT_EMAIL=ops@example.com
export XP_DEFAULT_VLESS_PORT=53842
export XP_DEFAULT_SS_PORT=53843
export CLOUDFLARE_API_TOKEN=...

docker compose -f deploy/docker/compose.bootstrap.yml up -d
```

Local checks:

```bash
curl -fsS http://127.0.0.1:62416/api/health
curl -fsS http://127.0.0.1:62416/
```

Notes:

- The compose example publishes `127.0.0.1:${XP_HOST_PORT:-62416}:62416`; change `XP_HOST_PORT` if you run multiple nodes on one host.
- If you disable Tunnel, set `XP_ENABLE_CLOUDFLARE=false` and provide `XP_API_BASE_URL=https://<public-origin>`.

## Join node

Reference Compose file:

- `deploy/docker/compose.join.yml`

Typical flow:

```bash
export XP_IMAGE=ghcr.io/ivanli-cn/xp:latest
export XP_NODE_NAME=node-2
export XP_JOIN_TOKEN='replace-with-a-real-join-token'
export XP_ENABLE_CLOUDFLARE=true
export XP_CLOUDFLARE_ACCOUNT_ID=...
export XP_CLOUDFLARE_ZONE_ID=...
export XP_CLOUDFLARE_HOSTNAME=node-2.example.com
export XP_ACCESS_HOST=node-2-ep.example.com
export XP_CLOUDFLARE_DDNS_ENABLED=true
export XP_CLOUDFLARE_DDNS_ZONE_ID=...
export XP_VLESS_CANARY_ACME_CONTACT_EMAIL=ops@example.com
export XP_DEFAULT_VLESS_PORT=53842
export XP_DEFAULT_SS_PORT=53843
export CLOUDFLARE_API_TOKEN=...

docker compose -f deploy/docker/compose.join.yml up -d
```

Join sequencing:

1. `xp-ops container run` provisions or reuses Tunnel state
2. it starts `cloudflared`
3. it waits for `https://<hostname>/health` to stop returning Cloudflare `530`
4. it executes `xp join --token ...`
5. it launches `xray` and long-running `xp`

## Cloudflare behavior in container mode

Container mode reuses the same provisioning APIs and file layout as the host-managed flow, but the process model is different:

- `xp-ops container run` owns the `cloudflared` child process
- it also prepares the DDNS runtime token file when `XP_CLOUDFLARE_DDNS_ENABLED=true`
- `xp` is started with `--cloudflared-restart-mode none`
- the Web runtime pages therefore treat `cloudflared` as disabled in container mode
- inspect container logs / orchestrator status for `cloudflared` lifecycle debugging

The persisted Tunnel state prevents duplicate Tunnel / DNS creation on restart as long as these volumes stay attached:

- `/etc/cloudflared`
- `/etc/xp-ops/cloudflare_tunnel`

## Upgrade behavior

Docker / Compose nodes are upgraded from the host by changing `XP_IMAGE` to the desired tag or
digest and restarting the container:

```bash
export XP_IMAGE=ghcr.io/ivanli-cn/xp:vX.Y.Z
docker compose -f deploy/docker/compose.bootstrap.yml up -d
```

The Web UI does not replace binaries inside the container. If an update is available, the Web
upgrade popover reports this deployment shape as unsupported for automatic upgrade and points
operators back to the host-side image / Compose flow.

The History Repository removal (ADR 0062) is a one-way breaking upgrade. After the container is
running the new image, preview and then delete the obsolete database inside the container while
`xp` is running:

```bash
docker exec <container> xp-ops xp cleanup-history-repository --data-dir /var/lib/xp/data
docker exec <container> xp-ops xp cleanup-history-repository \
  --data-dir /var/lib/xp/data --apply --yes
```

Cleanup requires the local-state migration to be complete and removes `history.sqlite3*` without a
backup. Downgrade and mixed-version operation are unsupported.

For the internal-auth v2 boundary, use the maintenance procedure above rather than this ordinary
image replacement. It creates the one-shot marker with the target image and defines the only
pre-consumption rollback path.

## Image publishing

Stable releases publish:

- `ghcr.io/ivanli-cn/xp:vX.Y.Z`
- `ghcr.io/ivanli-cn/xp:X.Y.Z`
- `ghcr.io/ivanli-cn/xp:latest`

Pre-releases publish:

- `ghcr.io/ivanli-cn/xp:vX.Y.Z-...`
- `ghcr.io/ivanli-cn/xp:X.Y.Z-...`

## Corrective release backfill

Normal releases derive their type and channel from the pull request events through its merge event.
Do not edit a merged pull request's labels to trigger a release. When a merged target was skipped or
otherwise needs a corrective release, an owner may dispatch the `release` workflow with the exact
target SHA, `release_type`, `channel`, `expected_version`, and a short non-sensitive `reason`.
The workflow verifies the target is on `main`, waits for successful `ci`, `fixture-policy`, and
`xp-proxy-perf` push runs for that exact SHA, and refuses to tag when the computed version differs
from `expected_version`. Stable backfills publish `latest`; prereleases do not.
If the target commit changes a workflow file, the Actions `GITHUB_TOKEN` cannot create its tag; an
owner must first push the exact annotated tag with a credential that has workflow scope. The workflow
then reuses that tag idempotently.

## Troubleshooting checklist

- Missing bootstrap token/hash: confirm `XP_ADMIN_TOKEN` or `XP_ADMIN_TOKEN_HASH`
- Missing join token: confirm `XP_JOIN_TOKEN`
- Tunnel enabled but startup fails before join: confirm `CLOUDFLARE_API_TOKEN`, account id, hostname, and zone id
- Container restarts with unexpected node identity: inspect logs for the automatic node-meta realignment and verify `XP_NODE_NAME`, `XP_ACCESS_HOST`, and `XP_API_BASE_URL`
- DDNS is enabled but `XP_ACCESS_HOST` does not update: confirm `XP_CLOUDFLARE_DDNS_ENABLED=true`, `XP_CLOUDFLARE_DDNS_ZONE_ID`, and `CLOUDFLARE_API_TOKEN`
- Managed VLESS HTTPS canary fails on `https://<access_host[:vless_port]>/generate_204`: confirm `GET /api/admin/config` shows a healthy `vless_https_canary_status`, then read the managed endpoint's cluster-owned port from the Endpoints Admin UI/API and verify that it matches the provider mapping
- Default endpoint reconcile fails: ensure only one VLESS / one SS2022 endpoint exists on the node before asking the container to adopt them
- Healthcheck fails but container is up: inspect `docker logs` for `xray` or `xp` child-process exits
