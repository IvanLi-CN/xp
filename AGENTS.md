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
  (`Trigger::elect(false)`, skip Pre-Vote) still works. XP runs OpenRaft 0.10.2 with Pre-Vote
  enabled (`Config::enable_pre_vote = Some(true)`): timeout automatic elections ask peers over the
  signed `/raft/pre-vote` RPC without persisting a vote or changing term, so a lagging or
  one-way-partitioned voter cannot inflate its term and disrupt a healthy leader. A 0.9 peer's
  unsigned legacy 404 on `/raft/pre-vote` is treated as granting for rolling-upgrade liveness;
  signed 404 responses and transport failures are never grants, and full protection requires
  every voter upgraded.
  `Config::enable_leader_restore = Some(true)` means a restarted former leader campaigns in a
  higher term regardless of `enable_elect` (quorum approval still required), so hand leadership to
  a stable `true` voter before stopping the former leader. Multi-node clusters must keep at least
  two stable `true` voters. Host-managed `/etc/xp/xp.env` regeneration preserves the entry;
  shipped Compose templates forward it defaulting to `true`.
- `GET /api/cluster/info` exposes `state`, `last_applied`, `last_log_index`, and
  `leaderless_for_secs` (null only for a leader; non-leaders report time since last leader
  contact or process start, including stale committed leader votes); `xp-infra audit` fails a
  follower at 300 seconds leaderless or stale leader contact, fails an older follower with empty
  `leader_api_base_url` when the additive `leaderless_for_secs` field is absent, and fails local
  apply-lag above 1000 entries while keeping `/api/health` readiness semantics unchanged.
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
  Sample and `GET /api/metrics/targets` the scrape directory derived from the cluster's node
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
  The export serves no Rollup, history range or retention; history replay needs its own endpoint
  and credential.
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
- Cluster history repositories persist their replica state in `${XP_DATA_DIR}/history.sqlite3` on
  each configured repository node. Membership, lifecycle and capacity are Raft-backed; repository
  summary, repair, initial-backfill and anti-entropy direct requests use the peer's registered
  public HTTPS `api_base_url` only and do not select or probe Mesh or Reverse Mesh. Source delivery
  also uses only that public HTTPS path; a transport failure leaves the durable outbox pending for
  the next bounded retry and never opens a history Mesh relay.
  Receiver repair gaps inferred from local repository state are local-replay evidence only; remote
  source delivery never treats a missing local receiver baseline as a gap at its collector.
  Background sequence summaries and payload encoding run only on configured repository members;
  former repositories keep their retained archive readable without recurring metadata rewrites.

  A legacy initial-backfill page already queued in the live source journal retains its original
  signed stream. Recovery verifies and durably imports missing predecessors over registered public
  HTTPS before atomically accepting the original page, advancing its checkpoint and recording a real
  ACK. New backfill pages use independent signed streams; unavailable predecessors remain retryable.
  If a receiver is stale and a legacy page is pending, Ready peers first supply a deletion baseline
  bound to the page, peer identities, addresses and membership. Recovery retains the original data
  and resumes the committed generation after restart; a missing peer or changed binding retries.
  Without Ready peers, recovery scans the registered sources' version-bound deletion intent before
  replay. Later deletions follow the durable source delivery path when a repository becomes Ready.
  Repeated deletion intents have durable generations bound to tombstones and cleanup ACKs; an older
  ACK cannot clear a newer deletion. Deletion export counts complete JSON arrays in its page limit.
  ACK completion removes receipt mappings before intent; a bounded version-checked scan reclaims
  orphan mappings from older versions without changing unacknowledged journal rows.

  Signed membership capabilities never wait for the history replica lock.
  A busy replica withholds only its optional ready-summary capability.

  Bounded incremental vacuum drains every returned SQLite row to completion, reclaiming up to
  64 pages after ordinary commits when free pages exist, and 512 pages after each payload migration
  page. A zero budget performs no work; it never enables SQLite's unbounded zero-budget behavior.

  History control state is persisted by urgency. Capture progress, receiver checkpoints,
  tombstones, gaps and backfill cursors commit immediately with their rows. Maintenance cursors
  and delivery observability are coalesced to a bounded five-minute flush; a crash replays only
  idempotent maintenance. A retention page whose rows and aggregate metadata are unchanged and
  whose expiry probe is empty writes no history rows and leaves the sweep cursor to the next
  coalesced flush; it still prunes expired repair-cache segments. Delivery ACKs delete journal rows
  and update the durable journal state without rewriting the control snapshot per page; hydration
  reconstructs the bounded replay window, while a terminal stream quarantine or original-source
  identity binding rides the ACK transaction. Pending-head status reads indexed cursor columns
  only; a legacy head with an empty
  cursor may read its signed wire once. Partition-summary rebuild advances 2048-row pages; the
  five-second replication worker drains up to 16 pages inside a local two-second slice, while
  query and catch-up paths advance one page, and the control snapshot follows the same flush.

  Repository receiver stream states are stored per `(source, stream)` in
  `repository_receiver_streams` and merged into the control snapshot on read; commits rewrite only
  changed streams. A pre-split binary fails to deserialize a split replica snapshot that still has
  stream state instead of starting empty. `xp-ops` restores binaries only and never backs up
  `${XP_DATA_DIR}`; before an upgrade that can split the database, take a consistent
  `history.sqlite3` copy with its `-wal`/`-shm`, and restore that copy before downgrading.

  Linux/glibc XP startup caps allocator arenas at two before creating Tokio workers unless
  the operator supplies MALLOC_ARENA_MAX. musl and other allocators retain their native behavior.

  The root-operated `xp-ops xp history-repository-quota --quota-bytes BYTES` command previews a
  local physical database/WAL admission quota; persistence requires `--apply --yes` and a request
  signed by that same node. Containers without xp.env use `--data-dir /var/lib/xp/data`.
  systemd, OpenRC and Docker/Compose preserve this local admission quota across restart. The
  existing Raft capacity patch publishes usage and free space only; it preserves the configured
  membership quota. Runtime capacity is authoritative for the local guard. Lowering quota never
  evicts retained history or outbox rows;
  at or above quota, new history writes stop. Reserve WAL/transaction headroom below an external
  file-size limit: this admission setting is not an operating-system filesystem hard quota.

  SQLite releases idle WAL at normal reset with a 1 MiB retained-journal limit.

  Repository record and signed-segment BLOBs use a checksummed Zstandard level-1 envelope when
  smaller.
  Reads decode before hashing or export, preserving original bytes and signed wires.
  Existing JSON rows migrate in bounded, transactional rowid pages with durable cursors.
  Restart resumes; failed pages preserve rows and cursor. New and legacy rows may coexist.
  systemd, OpenRC and Docker/Compose share this codec and incremental space release.
  Builds without the decoder cannot read migrated repositories and must not be deployed over them.

  Active frames and readers remain safe; capacity admission still counts the full WAL.

  systemd, OpenRC and Docker/Compose share this setting; manual checkpointing stays prohibited.

  Summary continuation resolves its opaque segment ID to the durable five-column keyset and seeks
  the additive `repository_history_segments_sync_order_v2` SQLite index; an existing database
  creates that index idempotently at startup without replacing the legacy index or signed payloads.
  An external-history database whose startup index creation fails preserves its durable rows on
  disk and returns a storage failure; it never falls back to a potentially stale JSON snapshot.
  Canonical v3 sequence-block summaries exclude local receive time and require explicit
  `summary_version=3`; older requests retain v1 fallback. A five-second blocking worker advances
  bounded metadata pages without resetting migration on late writes and publishes completion on
  the page that clears the last dirty block, without waiting for an idle tick. Dirty `1` with
  `append_only=1` resumes the committed digest over only newer records; `append_only=0` forces a
  full rebuild after an update, delete, tombstone, late insert, or predecessor ambiguity. Startup
  recreates the trigger bodies; predecessor rows default `append_only=0`, so they rebuild fully.
  Dirty blocks are served oldest-first by first-dirty time; second-resolution ties fall back to
  source order, so an active tail cannot starve later sources. Canonical payload normalization
  keeps nested values raw and is byte-identical to the predecessor path. Sequence blocks are
  included only for explicit deep-verification requests. New clients opt in with
  `sequence_blocks=all`; without it, a page above 1024 blocks keeps the predecessor v1 fallback.
  The page is bounded at 4096 blocks and the sender enforces the 2 MiB direct-response budget by
  falling back to v1, rejecting a summary that still exceeds the budget instead of sending it.
  Ready local source
  standbys remain eligible; a failed standby returns the next cycle to the registered public HTTPS
  primary without changing the outbox or source epoch. Old metadata is rebuilt
  in place; predecessor rollback cannot consume v3-prefixed digests. Permanent gaps keep
  queries partial and replica convergence false even after retained-data verification.
  Deep-verification retained partition summaries rebuild under the same 2048-row page and
  16-page worker slice limits stated above. A retention backlog pauses the rebuild; the barrier
  is derived from the durable retention cursor at startup, and a dedicated five-second worker
  advances byte-bounded retention pages independently of historical ingest. The rebuild starts
  only after the cursor clears, so changed pages cannot restart it repeatedly. The cached
  snapshot is written on the coalesced control-state boundary, and a summary whose cache is not
  rebuilt returns
  `partitions_included=false` without reading payloads.
  Prefix tombstones block matching subject, observer, schema and key prefixes across sources and
  epochs; exact tombstones protect the affected target and backfill streams. Repository transactions
  apply deletions after record upserts so a batch cannot resurrect a record it also deletes.
  Historical recovery and repair retain verified original wires while suppressing records covered by
  known tombstones; ordinary live delivery continues to reject resurrection.
  Source deletion capture uses bounded complete-intent batches, retains every node's five schema
  markers together, and resumes from durable intent and real ACK after restart. Partial batches do
  not authorize orphan-map cleanup; failed capture rolls back staged source state.
  User deletion persists its full cleanup fanout as an inactive prepared operation before Raft
  deletion; a five-second worker resumes it and activates all destinations atomically only after a
  successful Raft response. Remove-node cleanup records every destination before the
  membership operation completes.
  Durable node removal also prunes active and prepared user-cleanup destinations; remote cleanup
  retries until the receiving node's in-memory and saved membership both reflect removal.
  Before pruning a prepared target at activation, the saved node set and matching saved removal
  operation must both prove removal; unavailable proof preserves the target for later cleanup.
  Before downgrading to a build without prepared-deletion recovery, the node must first drain its
  `prepared_user_deletions` state.
  Tombstone expiry is committed atomically with the corresponding receiver state and history writes.
  Repository runtime status reads exact record and segment counts from a durable singleton updated
  by insert/delete triggers in each history transaction; existing databases backfill it once at
  startup. Status requests do not traverse retained history tables and run off Tokio workers.
  Capacity synchronization checks configured repository membership before locking the replica or
  querying SQLite; ordinary sources and former repositories do not advertise archive capacity.
  Request windows and stored metadata are separate contracts: a query window is bounded to two
  years, while stored Coverage, gaps and watermarks only require an ordered range. An
  operator-confirmed permanent gap may start at the Unix epoch and keeps affected queries
  `partial`; it never rejects the query itself. Record pages keep the published
  `(observed_start, source_node_id, source_epoch, stream, sequence)` continuation order and are
  served by a `subject_node_id`-leading page index. Query SQL must stay sargable: no
  `(?N IS NULL OR column ...)` forms, and every time filter also supplies an `observed_start`
  lower bound widened by `MAX_OBSERVED_SPAN_SECONDS`, which ingestion enforces. Whole-repository
  Coverage uses independent index boundary seeks rather than a full index aggregate. The
  response body and the `complete`/`partial` decision share one predicate. Intersecting gaps are
  reported and counted, and a prefix gap starting at the Unix epoch is always reported and counted:
  its lower bound is unprovable, so filtering it by intersection would let a narrow window claim
  `complete` while records are still missing.
  A `history_truncated=true` initial-backfill repair page may cross an existing source watermark
  once per stream over an expired retained prefix. One page may require multiple wire-bounded
  responses; each response has its own content digest, while the per-stream allowance remains until
  that page drains. XP records a permanent `source_retention_expired` gap and keeps later pages,
  ordinary anti-entropy, and live delivery sequence-strict. Interrupted responses are bound to a
  digest of their actual contents; older peers that omit the digest are checked locally. When a
  serving batch changes during an interrupted pending page, XP clears only the stale response
  identity and retries the same durable segment set; malformed or non-advancing responses fail
  closed.
  History recovery checks signed public-HTTPS voter preflight, equal versions and leader quorum.

  Missing or changed cluster facts fail closed before recovery apply.

  Recovery refresh validates each gap page at the existing 64-gap limit.
  Tiered backfill uses the canonical retention-start five-column SQLite key for ordering and
  continuation while preserving original wire observation times. Version-2 keyset cursors reject
  predecessor continuations before seeking and use bounded idempotent export restart; this does
  not rearm recovery generations.

  Both pages merge with the checkpoint atomically without rearming the generation.
  Tiered handoff completion snapshots the receiver watermark in the same history transaction as
  its permanent gap, completed range and generation consumption; failed commits restore all state.
  Initial source backfill attempts at most three pending sources per cycle. A process-local sweep
  gives every pending source one attempt before retrying earlier sources, ordered by durable
  import progress within each sweep. Record each attempt only when processing that source begins;
  an earlier import error leaves unrequested peers eligible. Failed requests never advance
  checkpoints or ACKs. Restart resets scheduling order only.
  Initial-source baseline prioritization applies only to configured repository members. Ordinary
  source nodes and former repositories keep replaying their own durable outbox when a new node
  joins; missing repository-import checkpoints on those sources must never suspend source delivery.
  Signed recovery may finish an exactly audited predecessor partial commit while arming a new
  generation; dry-run exposes the proposed watermark repair and remains read-only. Final export
  pages retain the existing 15-minute lease until natural expiry to protect the repair handoff.
  Initial backfill receivers cap the JSON response body at four times the semantic page budget,
  reject record-count overflow before typed decoding, then enforce the 128-record / 192 KiB page
  bound. They validate both historical-source and Ready-tiered opaque cursor formats for length,
  forward progress, page-tail binding and stable snapshot/export state before checkpointing;
  tiered pages use the sender's canonical segment-byte budget.
  The 128 MiB/no-swap actual-XP summary resource run is a required SHA-bound GitHub Actions
  source/release-candidate gate before rollout. The dedicated
  `.github/workflows/resource-evidence.yml` workflow binds the clean commit and generated Web shell
  by SHA, runs the candidate in a 128 MiB/no-swap cgroup, and uploads `resource-evidence-<run_id>`.
  The owner-triggered `release.yml` workflow verifies and consumes that artifact directly from
  `main` (auto-resolved for `head_sha` or pinned with optional `resource_evidence_run_id`), safely
  extracts the two evidence files, validates v2 readiness, and retains
  `resource-evidence-manifest.txt`. Ordinary GitHub CI and release jobs do not synthesize or
  replace that evidence.
  musl 修复候选必须选择 `candidate_target=x86_64-unknown-linux-musl`，通过 Linux 原生
  musl 工具链构建并测试实际候选，再部署该 run 保留的校验和绑定二进制；GNU 门禁结果
  不覆盖另行本地交叉构建的 musl 二进制。资源流程同时验证较大格式化 Node History JSON
  的删除版本检查耗时，避免 libc 字符串扫描退化阻塞服务。
  Reverse uses XP-owned loopback `127.0.0.1:10086` with authenticated TCP-only SOCKS and does
  not add a public listener. No static Mesh proxy environment or compatibility path exists.
- Container history recovery requires `--data-dir /var/lib/xp/data` when `xp.env` is absent.
- Service Monitoring persists each node's bounded capture journal in
  `${XP_DATA_DIR}/uptime.sqlite3` and delivers observations through the existing signed History
  Repository path. systemd, OpenRC, and Docker/Compose upgrades must preserve that file together
  with `history.sqlite3`; no monitor sidecar or external `ping` command is supported. Linux ICMP
  datagram/raw capability is optional and fail-closed as `unsupported`, while HTTP/HTTPS/TCPING
  remain available. Local `uptime.sqlite3` runs bounded background retention cleanup for
  already-enqueued observations/gaps, ad-hoc runs, expired draft tests (plus `interrupted`
  tombstone overflow), and expired idempotency keys without touching pending rows; see
  `docs/specs/uptime-monitoring/SPEC.md`.
- Resource Monitoring persists bounded minute Rollups in `${XP_DATA_DIR}/resource_metrics.sqlite3`.
  It reads only fixed XP, active ingress runtime, cloudflared, and canary identities: configured
  systemd cgroups, fixed OpenRC supervisor PID files and direct children, or the official container
  entrypoint's private PID/start-time identity file. The ingress role is `xray` or `xp_proxy`
  selected by node-local runtime state; the two are mutually exclusive and containers stay
  Xray-only. Legacy consumers receive the four-role snapshot unless they opt into
  `role_set=ingress-runtime-v1`; `xp_proxy` history keys are delivered only after every Raft
  member and every ready history repository advertises
  `admin.resource-monitoring.xp-proxy-role-v1`, and policy overrides for that role use a voter
  barrier. Once the local Resource Store contains `xp_proxy` history keys, do not
  downgrade to a build without the role decoder. It never enumerates arbitrary processes, starts
  a helper, or treats XP-internal canary work as a separate process. Upgrades preserve the
  Resource Store.
- TCP connection history persists 1m raw samples and 5m/daily rollups for the local node in
  `${XP_DATA_DIR}/tcp_connections.sqlite3`, with a 7-day raw/5m and 90-day daily retention on the
  node and daily-only retention on a History Repository. The legacy 7-day
  `tcp_connection_usage.json` inbound mirror stays readable by older XP but is imported only once,
  guarded by the `legacy_import_v1` marker, and never overwrites a fully classified minute.
  Endpoint deletions are recorded in the Raft `deleted_endpoints` registry, which filters
  subject detail at query time while node totals and class series stay immutable historical
  facts. systemd, OpenRC, and Docker/Compose upgrades must preserve both files.
- Node-local `uptime.sqlite3`, `resource_metrics.sqlite3`, and `tcp_connections.sqlite3` use the
  same baseline WAL and incremental-vacuum defaults as `history.sqlite3` on new databases and run
  a one-time space-guarded legacy `NONE -> INCREMENTAL` `VACUUM` conversion; per-store triggers,
  budgets, and limits live in `docs/ops/README.md` and each topic's `SPEC.md`.
- XP source-delivery history is a durable SQLite outbox with a fixed 128 MiB or 20,000-segment cap.
  Live capture and replay release their duplicate in-memory wire window before receiver rollback
  checkpoints; SQLite retains unacknowledged wires until real ACK, while JSON fallback keeps them.
  Local replay proofs decode one original wire at a time and retain only chain metadata;
  every wire must decode successfully, including entries beyond the receiver watermark.
  At 80% either dimension it persists `capacity_suspended`, reports `journal_capacity_guard`, and
  stops source capture without advancing the cursor or deleting unacknowledged rows; ACK drain
  clears the marker only below 60% on both dimensions. Replay pages are limited to 256 segments and
  1 MiB wire data, with tombstone-first live-stream rotation through a replay cursor that is
  written durably in the ACK transaction and a stable unacknowledged window across retries. The
  public source batch receiver stays atomic. A signed sequence-gap or hash-chain rejection may
  trigger at most eight independent stream retries from that rejected batch within the shared
  60-second repository request budget, only when no gap evidence is attached. Tombstones run first
  and a failed tombstone,
  ambiguous transport, authentication or storage failure stops recovery. Only real receipts
  remove source rows; missing prefixes remain pending without creating permanent gaps.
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

序列汇总维护每次持有 replica 锁最多处理一个 4096 序号块，并在块间释放锁、让出调度。

后台每轮最多处理 16 个切片，达到两秒调度预算后停止安排新切片；已开始的 SQLite 事务正常完成。

查询与反熵准备最多推进一个块，不在同一次持锁期间重建整页摘要。

摘要完成前继续使用既有版本回退，保持原始数据、接收顺序和真实 ACK 规则。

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

旧身份历史恢复仅允许本机签名的正式运维入口。普通上报认证不放宽，仓库仅导入已离开集群的原始来源身份。

源端使用 `xp-ops xp history-original-source`，仓库使用 `xp-ops xp history-original-import`。

两个命令默认只预览，提交需 `--apply --yes --expected-fingerprint`。指纹绑定原始页与集群事实。

原始 wire 保持签名、严格链与删除语义，整页事务提交后才生成收据。导入保留现有 15 分钟交接租约。

源端通过注册仓库公网 HTTPS 的签名查询确认逐段持久 wire 和接收链，再由现有 ACK 事务清理队列。

新身份必须等旧队列、背压和删除映射清空，再启动独立 epoch 与零序号。最后一页 ACK 原子保存旧身份。

systemd、OpenRC、Docker/Compose 共用实现。无 xp.env 的容器必须指定 `--data-dir /var/lib/xp/data`。

已提交的历史页若原始观测时间早于当前 15 分钟，派生摘要维护让行最多 30 秒。仅成功提交可开启窗口；持续历史提交不能续期。

窗口到期后，下一个维护检查消费该窗口并允许有界维护尝试；后续成功历史提交才可开启新窗口，避免摘要维护饥饿。此进程内状态重启即清除；实时上报不触发窗口，配额、提交后保留期清理与载荷压缩继续执行。

## Explicit source-prefix history recovery

- `xp-ops xp history-prefix-recovery` is an explicit local signed recovery operation.
- Source exports bind their first durable pending heads, retained aggregates and deletion version.
- The Ready collector re-attests over registered public HTTPS and requires quorum/version preflight.
- Apply requires `--apply --yes --expected-fingerprint`; evidence, deletion baseline, explicit
  unrecoverable gaps and original-head receipts commit atomically.
- Overlapping aggregates stay inspectable in bounded evidence, outside ordinary statistics.
- Existing and later tombstones govern evidence copies; only real ACK drains the source journal.
- Historical loss stays partial. No source identity, epoch or repository membership changes.

- A source stream rejected by a collector as a fork is terminal for that `(source, stream)`.
  The receiver persists the quarantined epoch, its watermark and `next_epoch`, keeps that state
  across batch rollback and restart, and reports it in `quarantined_streams`; the batch endpoint
  answers `409 history_stream_quarantined` once per stream, not with a growing gap ledger.
  A fork records one permanent `stream_fork_reset` gap; repeats add no evidence.
  The source records the same identity, stops capturing that stream, leaves producer buffers
  (uptime/resource pending rows) untouched so their only copy survives, excludes its rows from
  replay and delivery pages, and keeps the unacknowledged rows as evidence. Only the local signed
  `xp-ops xp history-stream-reset` (`--apply --yes --expected-fingerprint`) may abandon them: one
  SQLite transaction deletes that stream's rows below the target epoch, writes the new control
  snapshot, and continues the stream at the receiver-suggested epoch with sequence zero and no
  predecessor hash.
  Any collector that missed an intermediate epoch accepts the same signed fresh chain as a
  declared forward loss instead of retrying forever; retained-anchor handoff keeps one strict step.
  The receiver clears the quarantine on that chain and never deletes or rewrites old-epoch
  records. A tombstone reset also clears the durable marker mapping so the next capture re-emits
  every deletion intent in the new epoch; `*-backfill-*` streams keep their own handoff path.
- A persisted prefix recovery ledger requires XP 3.47.9 or newer.
  Host upgrades reject older targets before downloads; rollback verifies the actual XP backup.
  An incompatible or unverifiable backup preserves installed binaries, transaction backups,
  diagnostics and current xp-ops protection. Container replacements honor the same reader floor.
