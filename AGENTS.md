# Repository Guidelines

## Project Structure & Module Organization

- `src/`: Rust cluster manager service (`xp`) and core logic (e.g., cycle calculation).
- `web/`: Vite + React admin UI (TanStack Router/Query, Tailwind + DaisyUI).
- DaisyUI theme prompt: `https://daisyui.com/llms.txt give me a light daisyUI 5 theme with tropical color palette`
- `docs/desgin/`: design specs (requirements, architecture, API, quota, cluster, workflows).
- `docs/specs/`: durable topic contracts with `SPEC.md`, `IMPLEMENTATION.md`, and `HISTORY.md`.
- `scripts/`: repo tooling and helper scripts.
- Build artifacts: `target/`, `web/dist/` (generated; don’t edit).

## Project-owned Skills

- `xp-infra` 的唯一维护来源为本仓库 `skills/xp-infra/`，与 XP 同版本通过 GitHub Release 发布。
- 本项目专用 Skill 不适用通用可复用 Skills 由 `agent-toolkit` 维护的路由规则。
- 私人配置和节点验收记录保持在仓库外。

## Deployment Contract

- Owner-facing deployment truth lives in `docs/ops/README.md` and the active `docs/specs/**/SPEC.md` files, not in ad hoc chat decisions.
- The project must keep these deployment environments first-class:
- Host-managed `xp + xray + cloudflared` on `systemd` Linux nodes.
- Host-managed `xp + xray + cloudflared` on `OpenRC` Linux nodes.
- Single-image Docker / Compose nodes driven by `xp-ops container run`.
- Host-managed nodes install both `xray` and `xp-proxy` but run exactly one ingress runtime.
  Runtime selection is node-local, never Raft state. A fresh host-managed deployment selects
  `xp-proxy` by default; an existing node keeps its persisted runtime, and a node without
  persisted state keeps the legacy implicit Xray choice. `xp-ops deploy --runtime` accepts only
  `auto`/`xray`/`xp-proxy`; a conflicting explicit choice on an existing node fails and points at
  `xp-ops runtime switch --to <target> --yes`. Deploy, runtime switch, and upgrade must keep
  init-system boot enablement exclusive to the selected runtime, and a failed activation must
  never silently fall back to the other runtime. Containers stay Xray-only.
- `XP_RAFT_ENABLE_ELECT` (`--raft-enable-elect <BOOL>`, default `true`) is a node-local OpenRaft
  `enable_elect` switch across systemd, OpenRC, and Docker/Compose. Invalid or empty values fail
  startup. Setting `false` keeps the node a full Raft voter for quorum, replication, and traffic
  forwarding while disabling timeout-driven automatic elections; manual `xp-ops xp transfer-leader`
  (`Trigger::elect()`) still works. No Raft protocol, schema, capability barrier, timeout, or
  membership invariant changes. Multi-node clusters must keep at least two stable `true` voters.
  Host-managed `/etc/xp/xp.env` regeneration preserves the entry; shipped Compose templates forward
  it defaulting to `true`.
- Quota usage is sampled only from the selected Ingress Runtime's Traffic Source. A missing
  counter is never applied as a zero delta; cycle rollover and auto-unban continue while the
  source is unreadable; a membership's previous-cycle usage is zeroed at the boundary so it is
  never charged to the new cycle. Quota bans stay node-local: Xray applies them per inbound,
  while the native data plane expresses them by omitting the membership from the Proxy
  Snapshot, and `xp-proxy` authorizes only named `(user_id, endpoint_id)` memberships (legacy
  snapshots without `memberships` keep uuid-only admission). Online IP usage is Xray-only; an
  unreadable or native source freezes the minute watermark and reports unavailable instead of
  recording zero-IP minutes. See `docs/specs/node-quota-enforcement/SPEC.md`.
- Host-managed upgrades must not be treated as a compatibility afterthought for container-only features. If a managed-default VLESS / Mihomo relay / canary behavior is shipped, the expected host-managed upgrade path must be explicit and tested.
- Host-managed `xp-proxy` nodes serve managed-default and custom SS2022 endpoints
  (`2022-blake3-aes-128-gcm`, TCP and UDP) from the native data plane. Containers remain Xray-only
  and must not advertise native capability. Runtime selection stays node-local and never enters
  Raft; subscription rendering and endpoint metadata are semantically identical on both runtimes.
- Native control protocol v5 is a hard boundary: neither `xp` nor `xp-proxy` accepts the other
  version's snapshot or status, so both must be replaced and rolled back as a same-version pair.
  Host-managed `xp-ops upgrade` installs and restarts `xp` first, then replaces the managed
  runtime, so a running old proxy keeps its generation and listeners while the new `xp` rejects
  its status response and per-membership sampling stops until both binaries match. A partially
  replaced pair is therefore an unsampled ingress, not a stopped one. The upgrade transaction is
  not atomic across the two binaries: operators must treat stopping the proxy and replacing or
  restoring both binaries as one step. A downgrade also requires Raft state readable by the
  target, including retained log entries. Before downgrading below v5, freeze Virtual LAN writes,
  remove all Virtual LANs and peers, and run the local signed
  `xp-ops xp prepare-virtual-lan-downgrade --apply --yes` on each v5 node (incompatible state,
  snapshot or WAL blocks with `virtual_lan_downgrade_not_ready`). Before downgrading below v4,
  freeze Hysteria2 writes, remove Hysteria2 endpoints and auto-assign kinds, and run the local
  signed `xp-ops xp prepare-hysteria2-downgrade --apply --yes` on each v4 node. Both commands use
  Raft snapshot and purge, not a WAL rewrite. An incompatible state, snapshot or WAL blocks the
  old driver handoff before services change.
- Host-managed `xp-proxy` nodes advertising `ingress.vlan-hub-v1` may also be designated as
  Virtual LAN Hubs: containers and Xray-runtime nodes never serve Virtual LANs, and the native
  snapshot publishes `virtual_lans` only when the node's selected runtime is `xp-proxy`.
  `xp-ops runtime switch --to xray` and `xp-ops deploy --runtime xray` check the node's persisted
  desired Virtual LAN state before stopping services and fail with `virtual_lan_hub_assigned` if
  this node is still assigned as a Hub; unreadable state fails closed as
  `virtual_lan_state_unreadable`.
- `xp-ops upgrade` verifies the target release's `xp-ops` control protocol before any service
  stop or binary replacement. A mismatch fails with `pair_cutover_required` and points at the
  checksum-verified target driver, which must perform the pair upgrade itself.
- `xp-ops runtime switch --to xp-proxy` and `xp-ops deploy --runtime xp-proxy` probe a running
  proxy's control protocol before stopping any service. A mismatch fails with
  `runtime_protocol_mismatch` and leaves runtime state untouched; there is no
  `--accept-unsupported-endpoints` escape.
- SS2022 authorization is fail-closed per endpoint membership, and traffic is attributed to
  `(user_id, endpoint_id)` exactly like VLESS. Each SS listener with at least one authorized
  member runs a loopback self-test at activation; a zero-member bind-only listener skips it and
  reports `Status.self_test_skipped`. Replay protection holds a 60-second window with a bounded
  per-listener cache, and malformed or unauthenticated input receives no response bytes.
- Host-managed `xp-proxy` nodes also serve Hysteria2 endpoints over QUIC/UDP. Endpoint creation
  requires every voter to advertise `admin.endpoint-hysteria2` and the owning node to advertise
  `ingress.hysteria2-v1`. Containers and Xray-runtime nodes
  never serve it, and the native snapshot publishes a Hysteria2 listener only when the node's
  selected runtime is `xp-proxy`.
  `xp-ops runtime switch --to xray` and `xp-ops deploy --runtime xray` check the node's persisted
  desired endpoint state before stopping services and fail with `hysteria2_endpoints_present` if a
  Hysteria2 endpoint is configured; unreadable state fails closed as
  `hysteria2_endpoint_state_unreadable`.
  Hysteria2 `userpass` is scoped per `(user_id, endpoint_id)` membership, traffic uses the existing
  membership counters, and a quota ban omits the membership from the snapshot. Salamander
  obfuscates every QUIC UDP packet, not only application datagrams. The native client is used for
  activation self-test, endpoint probing, and the fixed-target TCP `--outbound-config` mode.
  Port hopping binds every UDP port in the endpoint range directly (at most 128 ports); it does
  not use nftables or CAP_NET_ADMIN. Hopping affects new QUIC connections only; established
  connections keep their port and are not migrated. Brutal is a fixed-rate window approximation
  because quinn's pacer ignores controller pacing rates. Masquerade `proxy` is available with a
  2 MiB response cap. Managed certificates are re-read per handshake. A self-signed certificate is
  issued on the owning node from its local key; only the certificate and pin travel back, so private
  keys are not distributed in endpoint metadata, snapshots or status. XP provisions certificates
  under `/var/lib/xp-hysteria2-tls/<endpoint_id>` with `2750 xp:xp-proxy` directories and
  `0640 xp:xp-proxy` files. Snapshot activation stops and rebinds listeners, dropping existing QUIC
  connections; a failed candidate attempts to restore the previous snapshot.
  Relay targets reject loopback, link-local, multicast, unspecified, CGNAT and reserved addresses;
  private targets need the node-local `XP_HY2_ALLOWED_PRIVATE_CIDRS` allowlist. Loopback targets are
  allowed only for a loopback-bound listener or the authenticated self-test.
- Endpoint probing uses a spawned Xray client for SS and VLESS traffic; Hysteria2 uses the native
  client.
- Metrics publication is read-only and node-local: `GET /api/metrics` renders the current Resource
  Sample, fixed local history-buffer metrics (2 counters, 5 gauges), and
  `GET /api/metrics/targets` the scrape directory derived from the cluster's node
  records. Both accept only a Bearer plaintext whose argon2id hash is the one configured in
  `XP_METRICS_SCRAPE_TOKEN_HASH` (that hash never authenticates), not the admin token, a login
  JWT or an internal signature, and they carry no browser CORS headers. A hash this build cannot
  verify — anything outside `m<=4096, t<=3, p=1`, an Argon2 version the verifier rejects (it
  accepts `v=16` and `v=19`, and an omitted version means `v=19`), or a salt or digest the
  verifier refuses — counts as unconfigured. A host-managed
  node reads the hash from `/etc/xp/xp.env` (`xp-ops metrics-token set`); a container node reads
  it from the `environment:` entry both shipped Compose templates forward, so a credential change
  needs the same restart or recreate as the admin token. An unconfigured or unparseable hash
  answers 404, advertises no `admin.metrics-scrape-v1`, and stays out of every target directory.
  The export serves no Rollup or history range query; local history-buffer metrics are bounded
  status reads, not business history.
- A scrape credential that duplicates the admin credential is refused in both directions:
  `xp-ops metrics-token set` rejects the identical hash and the admin plaintext behind it, and
  `xp-ops admin-token set` refuses a scrape secret, so neither command installs a read-only
  credential as the admin token. Both commands read the other credential from `/etc/xp/xp.env`
  and from the service environment, so a container node's `environment:` block cannot switch the
  guard off. A node configured with the identical hash warns and keeps
  publication off. A re-hash of the admin plaintext under a different salt is invisible at
  runtime; rotate the credential if that is suspected.
- Managed runtime memory defaults are part of every deployment path: Xray uses
  `GOMEMLIMIT=48MiB`, `GOGC=100`, and level-0 `bufferSize=0`; cloudflared uses
  `GOMEMLIMIT=12MiB`, `GOGC=50`, and `TUNNEL_MANAGEMENT_DIAGNOSTICS=false`.
  Release assets use the pinned low-memory Go build, and upgrade backfill must
  preserve operator overrides.
- Host-managed XP-generated systemd/OpenRC Xray services may opt into the root-only
  `xp-ops ingress-guard` admission guard. It owns only `table inet xp_ingress_guard`,
  matches initial non-loopback TCP SYNs by the current Xray cgroup v2, and does not
  enumerate ports or add a resident root process. Docker/Compose, custom Xray assets,
  and unsupported kernels remain out of scope. `enable`, `observe`, `set-limits`, and
  `disable` require root plus `--yes`; no xp/Web/API/polkit/sudo/doas firewall
  delegation may be added. Enforced service preparation failure must keep Xray stopped.
- Managed VLESS HTTPS canary certificates use Cloudflare DNS-01. Propagation checks query
  Cloudflare and Google over DoH; supported nodes require outbound HTTPS to those resolvers, but
  do not require direct authority access on UDP/TCP port 53.
  A missing or unprepared canary is reported as a degraded managed TLS fallback
  (`managed_tls_fallback_ready=false` plus a bounded reason) and must never gate deploy,
  runtime switch, upgrade or rollback; those confirm the active native generation instead.
- Managed-default VLESS/REALITY endpoints also provide the control-plane Mesh ingress: signed
  `health-v2` and `mesh-v2` traffic is routed by the canary only to fixed local XP loopback paths;
  public `/generate_204` and authority-based camouflage remain separate. All outbound Mesh users
  share one process-wide HTTP/2-only client with one idle connection per origin and a 120-second
  idle bound; public direct uses a separate client. XHTTP endpoints use their Reality
  fallback for the existing signed HTTP/2 control-plane protocol; Native Reverse is dormant
  and cannot be selected for generic requests.
  The Raft `PersistedState.mesh_enabled` field is the cluster-level Mesh switch (default `true`);
  when disabled, control-plane requests use only each peer's registered public HTTPS
  `api_base_url` and do not substitute a private or Reverse Mesh route.
  Public signed health probes, including Mesh-disabled and standby probes, use a fixed
  30-second budget aligned with the production Raft RPC TTL. Direct Mesh probes retain five
  seconds. An expired public circuit closes only after a verified signed health response;
  no probe resets a breaker or changes routing policy without that response.
  An internal-auth v2 cluster upgrade requires a one-shot maintenance marker: host-managed nodes
  bootstrap from a verified target `xp-ops` binary using
  `upgrade --allow-internal-auth-v2-cutover`, while containers use the
  target image's `container mark-internal-auth-v2-cutover` command. Web upgrade must return
  `coordinated_upgrade_required` until the durable epoch has been established; once consumed, v1
  rollback is unsupported.
  Linux/glibc XP startup caps allocator arenas at two before creating Tokio workers unless
  the operator supplies MALLOC_ARENA_MAX. musl and other allocators retain their native behavior.
  SQLite releases idle WAL at normal reset with a 1 MiB retained-journal limit.
  The former History Repository resource-evidence gate
  (`.github/workflows/resource-evidence.yml` and `release_resource_evidence.py`) was retired with
  ADR 0062 because its workloads exercised removed repository paths. Releases no longer require a
  resource-evidence artifact; the 50-peer Mesh resource workload remains an explicit shared-testbox
  run (`XP_RUN_MESH_RESOURCE=1`) and is not synthesized by GitHub CI or release jobs.
  musl 修复候选必须选择 `candidate_target=x86_64-unknown-linux-musl`，通过 Linux 原生
  musl 工具链构建并测试实际候选，再部署该 run 保留的校验和绑定二进制；GNU 门禁结果
  不覆盖另行本地交叉构建的 musl 二进制。资源流程同时验证较大格式化 Node History JSON
  的删除版本检查耗时，避免 libc 字符串扫描退化阻塞服务。
- History Repository is removed (ADR 0062): no repository roles, Raft membership or capacity
  state, replica database, delivery outbox, sync/backfill/repair protocol, `history.sqlite3`
  replica, repository CLI/API/Web surface, or history streams exist. Old repository APIs answer
  404; legacy repository Raft commands are ignored as no-ops; snapshots formerly stored in
  `history.sqlite3` live in `${XP_DATA_DIR}/local_state.sqlite3` and the legacy file is migrated
  once and ignored afterwards. Per-node cleanup is the local signed
  `xp-ops xp cleanup-history-repository` command; see
  [docs/ops/README.md](docs/ops/README.md#history-repository-cleanup-adr-0062) for preview/apply,
  `--data-dir`, `--api-base-url`, and migration prerequisites.
- Local history windows replace repository queries. Resource Monitoring keeps 24-hour local
  minute rollups in `${XP_DATA_DIR}/resource_metrics.sqlite3` (UI default 24 hours; XP UI never
  queries Prometheus). TCP connection history keeps 1m raw/5m rollups for 7 days and daily
  rollups for 90 days in `${XP_DATA_DIR}/tcp_connections.sqlite3`; 30d/90d windows are served
  from reachable nodes through the existing signed mesh/internal path, while unreachable nodes
  return no history or partial. Service Monitoring keeps 24-hour local observations in
  `${XP_DATA_DIR}/uptime.sqlite3`; multi-observer current status fans out to observer nodes
  through a signed mesh internal endpoint and reports `partial` plus `unreachable_node_ids`
  when any observer is unreachable. Traffic, IP usage and runtime JSON windows are unchanged.
- Local history buffers have no history-delivery enqueued/delivered/ACK or delivery-driven
  capture-suspension semantics; uptime has no capture suspension, while real Resource capture
  failures still report `capture_state=suspended` and `resource_capture_suspended`. Each
  store trims by its time window and, when full, drops oldest entries and keeps capturing:
  uptime 100,000 entries/64 MiB, resource 1,440 entries/64 MiB, TCP 1,000,000 entries/64 MiB.
  Eviction is not a capture gap; uptime/TCP queries mark `partial` from actual coverage while
  resource queries mark `partial` from real capture gaps. Each store keeps
  drop statistics in `history_buffer_stats` and exposes status through
  `GET /api/admin/history-buffers` plus the signed internal local endpoint, with
  `unreachable_node_ids` and `partial` for fan-out failures.
- `/api/metrics` keeps the existing Resource Sample and target-directory contract and adds only
  fixed low-cardinality local buffer families with `store` in `{uptime, resource, tcp}`:
  `xp_history_buffer_entries`, `xp_history_buffer_bytes`,
  `xp_history_buffer_capacity_entries`, `xp_history_buffer_capacity_bytes`,
  `xp_history_buffer_dropped_oldest_total`, `xp_history_buffer_dropped_oldest_bytes_total`, and
  `xp_history_buffer_last_drop_timestamp_seconds`. Buffer metrics are not business history;
  no uptime/TCP/traffic business history metrics are added.
- The 1 GiB per-node budget is a soft target only: no hard quota and no automatic history
  deletion beyond each bounded local buffer's oldest-entry eviction. For `srv-101` include XP data
  plus same-host Prometheus; set Prometheus
  `--storage.tsdb.retention.size` to about 600 MiB as an ops step, not XP code. Other nodes count
  only XP data. No new Web history-buffer page is added; Service Monitor details show current
  buffer occupancy pressure and partial status, while cumulative drop counters stay in
  `/api/admin/history-buffers` and `/api/metrics`; the Web never queries Prometheus.
- Service Monitoring persists observations and capture gaps locally in
  `${XP_DATA_DIR}/uptime.sqlite3`; systemd, OpenRC, and Docker/Compose upgrades preserve that
  file. No monitor sidecar or external `ping` command is supported. Linux ICMP datagram/raw
  capability is optional and fail-closed as `unsupported`, while HTTP/HTTPS/TCPING remain
  available. Local `uptime.sqlite3` runs bounded background retention cleanup for observations,
  gaps, ad-hoc runs, expired draft tests (plus `interrupted` tombstone overflow), and expired
  idempotency keys; see `docs/specs/uptime-monitoring/SPEC.md`.
- Resource Monitoring reads only fixed XP, active ingress runtime, cloudflared, and canary
  identities: configured systemd cgroups, fixed OpenRC supervisor PID files and direct children,
  or the official container entrypoint's private PID/start-time identity file. The ingress role
  is `xray` or `xp_proxy` selected by node-local runtime state; the two are mutually exclusive
  and containers stay Xray-only. Legacy consumers receive the four-role snapshot unless they opt
  into `role_set=ingress-runtime-v1`; `xp_proxy` keys and policy overrides use the existing
  `admin.resource-monitoring.xp-proxy-role-v1` capability/voter barrier. It never enumerates
  arbitrary processes, starts a helper, or treats XP-internal canary work as a separate process.
  Upgrades preserve the Resource Store.
- TCP connection history imports the legacy 7-day `tcp_connection_usage.json` inbound mirror once
  behind `legacy_import_v1`, never overwriting a fully classified minute; new versions stop
  writing that mirror and do not support downgrade. Endpoint deletions remain in the Raft
  `deleted_endpoints` registry, filtering subject
  detail at query time while node totals and class series stay immutable historical facts.
  systemd, OpenRC, and Docker/Compose upgrades preserve `tcp_connections.sqlite3` and the legacy
  migration input.
- Node-local `uptime.sqlite3`, `resource_metrics.sqlite3`, `tcp_connections.sqlite3`, and
  `local_state.sqlite3` use the baseline WAL and incremental-vacuum defaults and run the
  one-time space-guarded legacy `NONE -> INCREMENTAL` conversion; per-store triggers, budgets,
  and limits live in `docs/ops/README.md` and each topic's `SPEC.md`.
  The Resource Alert path reports fixed XP PSS
  warning/critical thresholds at 28/32 MiB
  for one minute and never restarts XP. Generated OpenRC XP services use `supervise-daemon`,
  `respawn_delay=2`, and `respawn_max=0`; systemd and container supervision remain unchanged.
- Reality Mesh Reverse topology remains persisted for diagnosis, but Native Reverse is
  `disabled_pending_rework` in this release: no assignment reconcile, health probe, Xray dynamic
  outbound/rule, public listener, or generic request route is active. Direct/Public and membership
  remain available. During an owner-authorized upgrade maintenance window, Xray is restarted once
  to clear legacy Reverse artifacts and matching sockets must be verified at zero. Status APIs and
  System Status expose the dormant state and keep any internal Reverse socket accounting separate
  from external user inbound sessions.
- VLESS XMUX settings are cluster-backed client subscription policy.
  Custom settings require every Raft member to advertise `admin.endpoint-vless-xmux-settings-v1`.
  Changes must be made on the current leader and cannot run during a membership operation.
  While any custom policy exists, joining XP must declare `xmux_settings_v1`.
  Restore also requires signed verification of the target's XMUX capability
  before registration or promotion.
  Before downgrading to unsupported XP, clear every custom policy with `mihomo_xmux: null`.
  Verify cluster convergence before proceeding.
- Managed-default endpoint ports become cluster-owned after creation or auto-adoption.
  `XP_DEFAULT_VLESS_PORT` and `XP_DEFAULT_SS_PORT` are bootstrap inputs only; normal `xp` startup,
  `xp-ops xp sync-node-meta`, container restart, and upgrade must preserve the port stored in Raft.
  Existing ports are intentionally changed or endpoints deleted through the Admin UI/API. Keeping
  a bootstrap env value after an explicit deletion recreates the endpoint on the next reconcile
  when no same-kind endpoint remains available for conservative adoption.
- Web-triggered automatic upgrade is supported only for host-managed `systemd` / `OpenRC` nodes via
  the restricted `xp-ops _upgrade-runner` one-shot delegation installed by `xp-ops init`. systemd
  nodes must include the root-owned fixed `/usr/local/libexec/xp-upgrade-trigger` helper and narrow
  `/etc/sudoers.d/91-xp-upgrade` policy; the polkit rule is only a compatibility supplement because
  CentOS 7-class polkit does not reliably expose `unit` / `verb` details. OpenRC nodes must include
  the root-owned fixed `/usr/local/libexec/xp-openrc-upgrade-trigger` helper and narrow
  `/etc/doas.conf` rules for its `--check` probe and fixed `start` action; the helper may only
  inspect, zap a crashed `xp-upgrade`, and start that fixed service. The unprivileged service
  verifies readiness through the helper and must not read root-only `doas.conf` directly.
  This helper cannot be installed by the already-running pre-helper `xp-ops` binary: when an
  existing OpenRC host crosses this release boundary, the root operator must run `xp-ops init`
  after `xp-ops upgrade` completes. Missing or removed helper assets remain unsupported until that
  explicit reinitialization; do not make readiness checks start the one-shot service as a fallback.
  Docker / Compose nodes
  must keep using host-side image / Compose replacement and must be documented as Web-upgrade
  unsupported. The systemd `xp-upgrade.service` must invoke `xp-ops _upgrade-runner` directly and
  pass `XP_DATA_DIR` through the unit environment, not through shell-expanded `--data-dir` command
  text. If the one-shot runner fails before writing a terminal status, the admin upgrade status API
  must reconcile the durable `running` / `restarting` status to `failed`. The Web start guard uses
  an advisory process lock rather than lock-file existence and releases it before invoking the host
  trigger. OpenRC backgrounds the one-shot and zaps its service state after every runner exit.
- All host-managed upgrade paths share one disk-retention contract: transaction-local binary
  backups only, zero `.bak.*`/`.failed.*` binaries after success or successful rollback; a
  `rollback_failed` filesystem error preserves the affected transaction backup for manual recovery
  and rejects a later upgrade until that backup has been recovered;
  no capacity-tiered offline fallback. Before any download or replacement, managed stale artifacts
  and the exact `/tmp/xp-ops` workspace are cleaned without following symlinks, then both write
  filesystems must have at least `128 MiB` free. Existing `/var/backups/xp`, configuration,
  credentials, certificates, Raft/WAL, and unknown files are out of scope. The latest failure may
  retain only bounded `${XP_DATA_DIR}/upgrade/diagnostics.json`; success removes it.
  After service readiness and artifact cleanup, a synced bounded diagnostics guard precedes
  backup unlink. Cleanup never reads binary contents into RAM. A late unlink failure reports
  `cleanup_incomplete: committed_upgrade`, keeps the ready installed binaries and remaining
  backups, and blocks another upgrade until exact manual cleanup; it never attempts rollback
  through already-unlinked backups. Earlier activation failures retain the rollback contract.
  Once `local_state.sqlite3` migration has completed, rollback to an `xp` binary older than
  `local_storage_meta_text.min_rollback_version` is blocked: the upgrade leaves target binaries in
  place (stopping `xp` when the service phase fails), preserves the transaction backup, and
  rejects later upgrades until manual recovery as documented in `docs/ops/README.md`.
- The Web client must treat an unstructured start 5xx or a restart-boundary network interruption as
  an unknown result, not a terminal failure: maintain a same-tab 60-second status observation with
  2.5-second polling, preserve only the remaining window through refresh, and end only on a
  terminal status, a structured rejection, or timeout. During that observation, duplicate Upgrade
  remains disabled even if the popover is manually closed; timeout stays locked until a manual
  status query proves an active job (new window) or idle/terminal state (unlock).
  `upgrade_already_running` remains observable only when the immediate status refresh finds an
  active job. An older idle/terminal status is an explicit stale conflict: report it immediately
  and unlock Upgrade instead of waiting for the observation timeout.
- The Web PWA must keep each build's complete static app shell in a build-versioned precache. New
  workers wait for explicit user confirmation; `xp_sw_metadata` owns cross-tab
  `clientId -> buildId` records. Old app-shell caches remain until reconciliation proves that no
  controlled client uses them.
  The only exception is a one-time Workbox legacy migration: after a complete precache, an exact
  same-scope `workbox-precache-v2-<scope>` plus no valid XP owner after a bounded 1-second probe may
  `skipWaiting()` in the background. It must not `clients.claim()` or refresh open pages.
  It may only later remove recorded legacy and orphan XP app-shell caches after all live
  clients declare valid ownership.
  Navigation and static subresources must never be assembled from mixed builds.
- Web/API compatibility is independent of PWA build IDs. The supported window is the immutable
  3.22/3.21/3.20 release inventory; Web probes additive capabilities first, then a strict stable
  release tag and local endpoint fingerprints. Missing profile capabilities degrade only their
  feature, while declared capability 404/schema failures remain regressions.
- The embedded Web/PWA may manually select one verified same-cluster Primary Backend from the
  AppShell header. Browser `/api/*` and SSE requests use that origin while static app-shell
  assets, Service Worker control, and existing full-page `Open on node` navigation remain on the
  page origin.
  Browser CORS allows only exact HTTPS origins from the current registered `Node.api_base_url` set;
  no wildcard, arbitrary URL, cross-cluster profile, automatic failover, or mutation replay is
  supported. A pending mutation blocks switching until terminal or a 60-second unknown timeout.
- The independent static Web console is published to EdgeOne Makers project `xp-web` at
  `https://xp.ivanli.cc` from the exact same-SHA `web/dist` archive used by the release. Its initial
  CSP allows only `https://101-xp.ivanli.cc`; after Bearer-authenticated
  `GET /api/admin/console/runtime-policy`, a per-client Service Worker grant rewrites only the next
  navigation's exact `connect-src`. No Edge Function, KV, static policy JSON, anonymous topology
  discovery, or API proxy is supported. The release workflow must pass the public five-minute static
  smoke gate before publishing image or GitHub Release artifacts; the protected static rollback
  workflow accepts only checksum-valid archives in the `3.22/3.21/3.20` compatibility window.
  Both workflows load the deployment helper from `github.workflow_sha` and require the manifest
  artifact name `xp-web-<web_build_id>-<target_sha>.tar.gz`. The helper emits only the five
  non-secret EdgeOne failure classes; it retries at most three complete preflight transport
  failures, never retries after a possible remote side effect, and keeps incomplete evidence
  `auth_or_endpoint_ambiguous`.
- Host-managed `systemd` deployments with provider NAT / DDNS / Tunnel in front of the node are first-class supported environments.
- An owner-approved private Docker follower may omit the managed-default VLESS/REALITY endpoint.
  It remains a voter and must expose its registered private `api_base_url` to the serving voters
  for signed lifecycle-capability verification; this exception never permits skipping that voter
  or falling back from a configured Mesh endpoint.
- Host-managed initial joins provision Tunnel/DNS without starting `cloudflared`, then join the
  cluster and write `/etc/xp/xp.env` before enabling then starting or restarting the selected
  ingress runtime (`xray` or `xp-proxy`), `xp`, and optional `cloudflared` in order with
  readiness checks. A joined node is successful only
  after its public `api_base_url/health` returns HTTP `200`; post-join health failure preserves
  membership and metadata for retry. Geo remains disabled by default and is written only by explicit
  host-managed `--ip-geo` / TUI opt-in, never by automatic backfill.
- Raft member roles are only `voter`, transient `learner`, and `absent`; “non-voter member” is a
  set description, never a promotable role. Every voter maps to one DesiredState Node. An unexpected
  learner or orphan voter is reported; the unexpected learner blocks only lifecycle operations that
  require a clean membership shape, never an unrelated fresh join. Neither is automatically
  promoted, deleted, rolled back, or repaired by periodic work. A permanently decommissioned,
  exactly mapped learner may be retired only through the signed leader-local `xp-ops xp retire-stale-learner` flow after every voter exposes `cluster.stale-learner-retirement-v1`;
  it uses `RemoveNodes(..., false)` and the existing durable cleanup operation.
- Single-node quorum recovery is never destructive: `xp-ops xp recover-single-node` rewrites only
  Raft membership and never deletes a DesiredState Node or Endpoint. Retired nodes may still serve
  user traffic, and the xp-proxy data plane reads its snapshot locally rather than from Raft, so
  pruning them would trade control-plane consistency for a data-plane outage. Each
  `missing_desired_members` entry is resolved explicitly afterwards: a running node rejoins under
  its existing identity and endpoints (`xp-ops xp rejoin-node`, which records the durable `Restore`
  lifecycle and issues an identity-bound join token), and a permanently absent node is removed
  through `xp-ops xp evict-unreachable-voter --confirmed-absent`. Absence mode tolerates the whole
  absent set — the work queue — but rejects every other incident shape, including orphan voters. A
  rejoin host's stale local Raft state is cleared by `xp join` before the runtime starts, because
  its old WAL and vote would otherwise campaign against the recovered cluster. The fresh-join
  admission exemption stays limited to `unexpected_learners`.
- Fresh joins use a durable two-stage protocol: the leader records a Join membership operation and
  reservation, registers the learner, and returns bootstrap identity before catch-up. Fresh-join
  admission still requires a quorum-backed linearizable, non-joint membership view, an absent target
  identity, and no active membership operation; it does not use an unrelated learner as a
  precondition. After the authenticated runtime starts, the leader coordinator waits for the
  recorded log index and promotes only that recorded learner. Same-request retries replay the
  reservation without extending its 10-minute activation deadline. Expiry cleanup for a recorded
  Join operation removes its owned learner and DesiredState node; an expired legacy `Reserved`
  session whose learner remains is only terminalized as `Expired`, retaining that learner and node
  for explicit recovery. If a crash leaves that recorded Join active after its learner, DesiredState
  node, and endpoints are already absent, the current leader may terminalize it as `Expired` only
  after a linearizable exact-shape check; if the learner remains, the operation is `Blocked` and
  requires explicit stale-learner recovery.
- Fresh join, restore and delete require every current voter to expose
  `cluster.membership-lifecycle-v1`. Orphan-voter repair first proves one exact non-leader orphan,
  then requires that capability only from every retained DesiredState-mapped voter; the proven
  orphan is excluded only from its own repair preflight. Retained voters use signed Mesh capability
  reads, with the predecessor's legacy public capability endpoint only after the signed capability
  probe receives that predecessor's `404` from the missing new route. Other missing or invalid
  acknowledgements remain terminal. Operators must finish the XP rolling upgrade one voter at a
  time while maintaining quorum before lifecycle writes resume. The pristine learner accepts only
  signed internal-auth v2
  Raft traffic, but any elected leader in the authenticated cluster may complete its initial
  replication after failover.
  Each retained voter is classified `Supported`, `Unsupported`, or `Unreachable`. Only
  `Unreachable` may fall back to that node's persisted signed capability report, and only while the
  report is at most 24 hours old; `Unsupported` is terminal. `xp-ops xp evict-unreachable-voter`
  accepts additional `--confirmed-unreachable` voters that the leader itself re-classifies as
  `Unreachable`, so two permanently gone voters no longer block each other; each operation still
  removes exactly one voter and must leave at least three.
- A host-managed upgrade must complete the locked `xp` and managed runtime phase before
  replacing `xp-ops`; an `xp-ops` self-update must never be allowed to skip that service phase.
  The managed runtime activation window must confirm `xp` is stopped before restarting Xray or
  cloudflared, then start `xp` only after both runtime services are ready. A rollback follows the
  same order; if the prior runtime pair cannot be confirmed ready, it restores the XP binary but
  leaves XP stopped rather than starting it into an unknown runtime state.
  When local-state migration blocks rollback to the previous `xp`, the upgrade skips managed-runtime
  rollback, leaves target binaries in place (stopping `xp` when the service phase fails), preserves
  the transaction backup, and reports
  `rollback_failed: transaction_backup_unrestored: local_state_rollback_blocked` for manual
  recovery.
  Native readiness is the active generation, not the optional managed TLS fallback. An
  unavailable fallback is only reported as degraded; if a restored snapshot never becomes
  active, both services stay running and the upgrade reports `rollback_failed` with the last
  control status instead of stopping the node.
- A successful service restart requires the selected systemd or OpenRC manager to report the
  service ready after restart; OpenRC must report ready twice successively. Managed OpenRC runtime
  activation is `stop -> exact stopped twice -> start -> ready twice`; `stopping` and unknown
  statuses are nonterminal. A zero exit status from an asynchronous restart command is not enough.
- Docker Compose deployments using the official single-image runtime are first-class supported environments.
- Cloudflare Tunnel provisioning preserves shared-Tunnel configuration outside the XP hostname.
  It reuses the existing single `cloudflared` process and validates before an atomic replacement.
  Moving an XP hostname automatically runs ownership preflight and rollback.
  A freshly created remote-config Tunnel may return Cloudflare `1055` before any configuration
  exists; XP treats that exact response as an empty remote configuration and writes the owned
  ingress. Other configuration failures remain terminal.
  A matching persisted XP Tunnel with a credentials payload naming that Tunnel ID is reused by
  non-interactive deploy; it is not treated as a name collision that can generate a suffixed
  Tunnel name.
  A matching persisted DNS record ID is also reused only when the remote CNAME still targets that
  verified Tunnel; unrelated records remain conflicts.
  A legacy Tunnel with additional hostnames is rejected before writes because one cloudflared
  process cannot keep both Tunnel connectors alive.
- If an environment is only partially supported or blocked by current implementation limits, the limitation must be stated concretely in specs and ops docs together with the required operator intervention.
- When deployment or upgrade behavior changes, update `AGENTS.md`, `docs/ops/**`, and the owning spec together so the supported-environment matrix stays aligned.

Raft WAL persistence borrows entries under its existing lock and transfers the serialized buffer
to the blocking writer. It must preserve the JSON format and atomic replacement while avoiding
deep copies of the retained log and serialized bytes on small-memory nodes.

## Build, Test, and Development Commands

- Install repo tooling (commitlint + dprint): `bun install`
- Install Git hooks (required): `lefthook install`
- Style budget: `bun run check:style-budget`
- Run backend locally: `cargo run` (default bind `127.0.0.1:62416`)
- Sanitize Mihomo subscriptions/configs before sharing: `xp-ops mihomo redact [SOURCE]` (`SOURCE` supports URL, file path, `-` for stdin, or omit for stdin)
- Mihomo mirror private targets are authorized per node by `XP_MIHOMO_ALLOWED_PRIVATE_CIDRS`
  and the node-local `${XP_DATA_DIR}/mihomo-resource-policy.json` Web override; all policy
  inputs accept bare private IPs and canonicalize them to `/32` or `/128`; policy state is
  never stored in Raft.
- DDNS is up when a family has a successful probe and DNS sync in the current round.
  Other family errors remain visible and do not establish universal client reachability.
  Uncertain observations interrupt the missing count and never authorize record deletion.
- Backend checks: `cargo test`, `cargo fmt`, `cargo clippy -- -D warnings`
- Install frontend deps: `cd web && bun install`
- Run frontend dev server: `cd web && bun run dev` (binds `127.0.0.1:60080`)
- Client page dev server: `cd client-web && bun run dev` (binds `127.0.0.1:6173`, proxies
  `/api/*` to `XP_CLIENT_DAEMON`, logs in from `XP_CLIENT_TOKEN`; `XP_CLIENT_PAGE_PORT`
  overrides the port). The page is built into the binary by `bun scripts/build-client-page.mjs`;
  never edit a generated document by hand.
- Client page checks: `cd client-web && bun run typecheck`, and
  `bun scripts/build-client-page.mjs --check` for a stale embedded page.
- `client-web/bun.lock` must be written by the bun version in `.bun-version`. A newer bun writes
  `lockfileVersion: 2`, which the pinned version cannot read back, so CI's frozen install fails
  with `lockfile had changes` while a local install still reports no changes.
- Frontend checks: `cd web && bun run lint`, `cd web && bun run typecheck`, `cd web && bun run test`
- UI regression: `cd web && bun run storybook`, `cd web && bun run test-storybook`
- E2E: `cd web && bun run test:e2e` (Playwright)

For remote runs on a shared test host, pass `TESTBOX` and
`XP_TESTBOX_REMOTE_ROOT` explicitly. For Mesh resource runs, also use the
project cache contract in `docs/ops/cargo-cache.md`: share only the compatible
Cargo download cache, keep candidate and baseline targets in the current Agent
Directory, and pass both `XP_TESTBOX_CARGO_CACHE_ROOT` and
`XP_TESTBOX_CARGO_HOME` explicitly.

## Coding Style & Naming Conventions

- Rust: format with rustfmt (`cargo fmt`); keep Clippy clean (warnings are errors).
- TypeScript/React: Biome handles formatting + linting (`web/` scripts `format` / `lint`).
- Markdown: formatted via `bunx --no-install dprint fmt` (see `dprint.json`).
- Line and source-file budgets are enforced by `scripts/check-style-budget.py`.
- Naming: Rust modules/functions `snake_case`, types `CamelCase`; React components `PascalCase`.

## Testing Guidelines

- Rust unit tests live next to code (e.g., `src/cycle.rs`); prefer pure functions where possible.
- Web unit tests use Vitest; use `*.test.ts(x)` or `web/tests/` for higher-level tests.
- Keep unit tests deterministic; reserve Playwright E2E for critical user flows.

## Commit & Pull Request Guidelines

- Commits follow Conventional Commits (types enforced by commitlint), e.g. `docs: update plan`.
- Commit subject/body must be English-only; subject must start lowercase; header ≤72 chars.
- Prefer a short commit body explaining “why” for non-trivial changes.
- PRs: include a summary, testing notes (commands run), and screenshots for UI changes; update `docs/` when behavior changes.
