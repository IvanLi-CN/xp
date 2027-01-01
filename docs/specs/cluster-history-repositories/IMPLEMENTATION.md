# 集群长期历史数据仓库实现状态

> 当前有效规范仍以 `./SPEC.md` 为准；这里记录实现覆盖和 rollout 事实。

## Current Status

- 查询候选按完整的时间区间、永久性和原因去重后计算 256 条 gap 上限；有界插入不累积重复恢复证据，仓库与本地候选共享此规则。不同原因仍分别报告，超过 256 条独立 gap 继续拒绝查询。

### Query window and stored metadata (ADR 0037)

- Design: accepted in ADR 0037 and locked in `SPEC.md` as `REQ-QUERY-WINDOW`,
  `REQ-QUERY-PUSHDOWN`, `REQ-QUERY-PAGE-ORDER`, `REQ-QUERY-COVERAGE-SEEK`,
  `REQ-QUERY-GAP-SCOPE` and `REQ-OBSERVATION-SPAN`.
- Implementation: not yet started. No behavior in this section is active.
- Observed defect: repository `101`, the only Ready member, rejected every query window with
  `invalid_request: RangeTooLarge` because a stored epoch-0 permanent gap was validated against the
  request range limit. Callers discarded the peer response and reported `local_only`.
- Measured baseline before the fix, on a synthetic 400k-row store shaped like production:
  subject page 878 ms, global Coverage 1140 ms, record query with a released cache 71.6 s.
- Planned verification: `EXPLAIN QUERY PLAN` assertions for each predicate branch, a zero-length
  query window against a store holding an epoch-0 gap, an intersecting-gap scope test, and an
  ingest rejection test for observations exceeding the span bound.

- Implementation: Repository runtime, administration and rollout integration are active
- Lifecycle: active
- Catalog note: Initiative #248

- Normal history connections release idle WAL at safe reset with a 1 MiB retained-journal limit.
- Active transactions and pinned readers preserve their required frames.
- Physical capacity accounting, source outbox and recovery generation remain unchanged.
- Regression coverage exercises large transactions, reader pinning, small commits and restart.

### Recovery generation and sequence-block summaries

- Ready local standbys remain eligible; non-Ready local fallback stays excluded.
- A failed standby retries the registered primary next cycle without changing the source chain.
- Three successful standby pages restore primary selection; ACK/restart tests cover both paths.
- The final dirty-block page persists completion under the replica lock without an idle tick.
- Continuous-write tests verify v3 publication after commit and across the page limit.

- Consumed recovery generations resume the existing summary checkpoint without re-arming a
  generation or changing the source epoch. Every bounded repair attempt records additive
  `summary_repairs` diagnostics in the existing control snapshot, including pending count/cursors,
  attempt and progress timestamps, a stable result category, error code and retry deadline.
  Transport failures, changed response identities, explicit unavailable IDs, no-progress responses
  and storage failures remain distinguishable after restart; a no-progress response keeps its
  pending IDs for the next tick.
  Pure attempt/result diagnostics are written on the coalesced control-state boundary, while a
  transition that moves a backfill checkpoint, gap or `history_truncated` commits immediately;
  a crash may drop the most recent unflushed diagnostic but never the pending checkpoint or an
  atomic data commit.
- A repair response that contains retained segments but cannot fit one segment under the 256 KiB
  wire budget fails closed as a storage error before any checkpoint or ACK change. A response that
  explicitly marks IDs unavailable removes only those IDs in the same checkpoint transaction.

- Recovery refresh validates repair and summary gaps as two independently bounded wire pages.
- Both gap merges and the checkpoint commit together.
- Oversized or malformed pages preserve the prior durable state.

- Mixed-stream repair selection skips ineligible tombstone gaps before an armed connections
  anchor. Independent handoff completion preserves the consumed generation binding across restart.
- Handoff completion uses the existing history mutation transaction to snapshot the receiver
  watermark with gap evidence and consumption. Injected storage failure restores the previous
  receiver and checkpoint before retry; restart coverage verifies the committed watermark.
- Signed recovery classifies predecessor partial commits with exact completed audit evidence.
  Preview exposes actual watermark and its bounded proposed repair without writing. Apply commits
  the declared watermark and the new generation together and binds the complete peer checkpoint.
- Final tiered export pages retain the existing bounded lease rather than releasing repair anchors
  before the receiver consumes them. Exact expiry restores normal retention.

- Initial peer checkpoints now persist an operator-armed recovery generation. The local signed
  `xp-ops xp history-repository-recover` endpoint returns a zero-write fingerprint and requires
  `--apply --yes --expected-recovery-fingerprint` before arming one in-place retention crossing.
- Recovery fingerprints bind stable repository membership and the configured capacity budget.
- Apply rechecks live capacity without fingerprinting it, so continuous writes remain admissible.
  Legacy completed handoffs remain historical evidence and cannot authorize a second crossing.
- SQLite repositories maintain 4096-sequence summary-block metadata with dirty-block triggers and
  bounded rebuild pages. Record upserts, tombstones, retention deletes, and restart invalidate
  affected blocks without resetting migration. A five-second blocking worker advances bounded
  pages. `dirty=1, append_only=1` is an append-only tail; `append_only=0` is a full rebuild
  required by an update, delete, tombstone, late insert, or unknown predecessor state. An append
  rebuild resumes the committed digest and scans only records above the stored `last_sequence`;
  every ambiguous transition falls back to a full scan. Startup recreates the trigger bodies;
  predecessor rows default `append_only=0`, so they rebuild fully. Dirty selection is
  oldest-first by `dirty_at`; second-resolution ties fall back to source/stream/block order, so a
  re-dirtied active tail moves behind untouched blocks instead of monopolizing the worker.
  Canonical v3 hashes exclude local receive time; existing serialized record wrappers are
  normalized during bounded rebuild after identity validation, while arbitrary
  legacy payloads retain their original bytes. The fast canonical path parses top-level keys and
  raw values without rebuilding the nested payload tree; its output is byte-identical to the
  predecessor `Value` path, so the digest revision stays unchanged. A version column and prefix
  rebuild old metadata in place. The canonical payload revision is persisted in the control
  snapshot and marks predecessor v3 blocks dirty once, so an upgrade cannot publish stale
  pre-normalization digests. Explicit v3 query negotiation preserves the v1 path for older peers;
  new clients opt into the larger page with `sequence_blocks=all`, while absent opt-in keeps the
  1024-block predecessor fallback. The page is bounded at 4096 blocks, and the sender enforces the
  2 MiB direct-response budget by dropping the block page and retrying as v1; a summary that still
  exceeds the budget is rejected instead of sent oversized. The runtime status exposes total/dirty
  block counts and the completion flag.
  Retained verification with permanent gaps never sets complete-history convergence. Source pages
  preserve tombstone-first ordering; retained-gap evidence for a later anchor is merged from the
  first request before the ordered page applies, so the later matching segment can advance its
  declared range without moving a tombstone ahead of the page.
- Summary repair continuation persists per-peer diagnostics in the same control snapshot. Consumed
  generations resume their pending IDs without re-arming; transport, response-change,
  explicit-unavailable, no-progress and storage outcomes remain visible after restart. The serving
  repair endpoint rejects a retained segment that cannot fit the 256 KiB response budget before
  issuing a response identity.
- Source journal and repository receiver status persist cumulative generated, durable-ACK, and
  apply segment/byte counters in the existing SQLite database. Counter writes share the enqueue,
  ACK, and receiver checkpoint transactions; retries and restarts are idempotent. Read-only status
  exposes the counters, attempt/failure categories, progress timestamps, and durable or elapsed
  300-second windows for each source/stream/target scope used by the fixed 10x calculation. The
  durable metric row also retains the highest completed five-minute generated segment and byte
  deltas in the current counter epoch, so a quiet current window cannot lower the denominator.
  Source
  and replication workers run bounded 5-second ticks; each source tick has at most sixteen local
  working pages under the 1 MiB wire budget, and local receiver commits use four segments with a
  50ms yield. The remote protocol retains its 256-segment/1 MiB page bound.
- Repository control snapshots store receiver stream states in `repository_receiver_streams` keyed
  by source/stream; commits upsert only changed streams, delete removed ones, and merge rows back
  on read in their recorded order. The one-time split runs atomically with the snapshot rewrite at
  startup. A pre-split binary fails to deserialize a split replica snapshot with state. `xp-ops`
  restores binaries only and never backs up `${XP_DATA_DIR}`, so take a consistent `history.sqlite3`
  copy with its `-wal`/`-shm` before an upgrade that can split the database, and restore it before
  downgrading.
- If the first consumed-generation retry recorded a non-permanent sequence gap, a later
  `history_truncated=true` response can prove that exact range is permanently expired. The receiver
  promotes only that previously observed range, accepts the anchor atomically, and continues the
  same pending page without changing generation state or scheduling a second handoff. A different
  range remains a storage-boundary failure and is never inferred from the marker alone.

- A delayed consumed-generation retry may encounter a source whose retention window moved after
  the first failed anchor attempt. A truncated repair response may then carry bounded
  `retained_stream_boundaries` derived from the source's durable segment rows. The receiver accepts
  a continuation without a pre-existing transient gap only when the first returned segment equals
  the declared minimum retained sequence for the same source, epoch and stream and the response's
  separate content digest matches. The legacy `response_id` remains unchanged for v1 peers; absent
  or changed boundary metadata remains fail-closed.

- Expired armed-recovery repair pages retain existing IDs and add bounded current IDs.
  Refresh commits gaps and checkpoint atomically, preserves generation, and re-reads the same
  summary cursor after draining so a partial refresh cannot skip current segments.

## Coverage / rollout summary

- Signed container recovery preview is tested with explicit `--data-dir` and absent `xp.env`.

- SQLite storage and JSON migration: provided by the prior Waves.
- Repository control plane and node identity: persisted with the Raft desired state.
- Repository administration and observability: `PUT` / `GET /api/admin/history-repositories`
  validates existing node IDs and replaces Raft-backed membership, deriving pinned identities and
  preserving worker-owned lifecycle, convergence and capacity. It reports lifecycle, capacity,
  SQLite mode, freshness and partial/unreachable status. Repository query responses retain bounded
  pagination and return node-scoped coverage, watermarks, gaps, skew and completeness to the
  existing node runtime, traffic, connection and IP views. Syncing members perform bounded repair
  catch-up and enter `ready` only after five stable minutes; successful deep verification writes
  local convergence back to Raft.
- Runtime status reads exact record and segment counts from a durable singleton row. Insert/delete
  triggers maintain it in the history write transaction, including tombstones; an existing database
  backfills it once at startup. This avoids the per-request B-tree traversal performed even by
  SQLite's `Count` opcode. Runtime status runs on a blocking worker, leaving Tokio request workers
  available while SQLite operations wait. Counts remain exact through mutation, retention, restart
  and upgrade.
- Repository query preparation and reads run on blocking workers, not Tokio request workers.
  One local query at a time may enter the blocking pool; others await an asynchronous permit
  without holding a repository mutex or a blocking thread.
  Node-scoped coverage reads only the covering `repository_history_records_coverage` index;
  incomplete aggregate checks seek the existing completeness index by subject. Both operations
  expose bounded slow-query diagnostics. The covering index is built from existing history at the
  first upgraded start without changing stored records or query results.
- Initial repository bootstrap is deliberately yieldable: each worker tick exports at most one
  local page and one bounded page per peer (128 records / 192 KiB). Before any member is `ready`,
  a syncing repository imports each peer's node-local history, including another configured
  syncing repository. This establishes the complete common baseline without recursively starting
  repository repair. The existing opaque page cursor fixes the initial snapshot's upper time
  bound, so samples created during the transfer do not extend that bootstrap scan. `InProgress`
  keeps the member in `syncing` without writing `CatchUpIncomplete`; capacity refresh, live source
  collection and lifecycle checks continue on their normal cadence. A repository enters the
  existing five-minute stability window only after every page is complete. A local page records
  its pending wire set before delivery and commits all acknowledgements with the page cursor; an
  interrupted tick replays those unchanged wires instead of assigning new source sequences. The
  receiver first caps the JSON response body at four times the semantic page budget and rejects
  record-count overflow before typed decoding, then applies the same 128-record / 192 KiB bound,
  using JSON bytes
  for historical-source pages and the sender's canonical segment bytes for Ready-tiered pages. It
  validates each cursor family for length, format, forward progress and stable snapshot/export state
  before persisting a checkpoint; malformed or regressing pages remain retryable failures. For a
  ready peer, each worker tick drains up to sixteen consecutive summary, repair, or tiered export
  pages per peer within a shared 15-second maintenance budget. The remaining budget is split among
  peers in stable order so a slow peer cannot starve later peers. The summary cursor and pending
  repair IDs are part of the durable peer checkpoint, so a restart resumes the same page instead of
  restarting an unbounded scan. Hitting either bound returns `InProgress` and defers the remaining
  work to the next replication tick. Deep partition mismatches after a segment repair drains mark
  the checkpoint for the single-authority tiered import. A fresh summary verification pass must
  complete before the member can enter the readiness window.
- Wave 1 local baseline backfill now persists an exact in-flight wire page before applying it. The
  backfill uses independent `<stream>-backfill-<source_node_id>` sequence/hash chains for schema
  records and uses `tombstone-backfill-<source_node_id>` for tombstones, and does
  not consume the live source outbox or allocate live source sequences. Restart resumes the stored
  wires only after rechecking cluster binding, derived repository identity, segment ownership,
  signature, epoch, stream, sequence and chain state. Wire receive, record/tombstone import, stream
  state, page cursor and completion are committed together; failures restore the prior snapshot and
  leave unacknowledged wires available. New-format pages clear their in-flight wires only at the
  durable receive/apply ACK boundary; legacy snapshots without embedded wires validate the current
  local identity, verify the original source-journal chain and defer ordinary source ACK deletion
  while that page owns the rows. Recovery first imports known deletion evidence from Ready peers,
  or from version-bound registered sources when no Ready peer exists. It persists bounded recovery
  progress and retains the original page across failures and restarts. Original-stream receive,
  checkpoint and real ACK commit atomically after that evidence is applied. Later source deletions
  follow normal durable delivery. A collected page is discarded if its repository state changes
  before apply. New pending pages persist their creation time; predecessor recovery uses bounded,
  resumable retrieval.
  The bounded page collector traverses every retained Mesh bucket instead of reusing the rotating
  real-time sample window. Source collection
  keeps mesh, IP and endpoint history working sets bounded.
  Coverage includes separate-chain,
  epoch reuse, restart hash-chain continuation, exact-wire retry, commit rollback, tombstone
  protection and multi-segment page replay in `page_replay_tests.rs` and source-delivery tests.
- Ready repository metadata is resolved independently for each member. A stale Ready member with
  no node metadata is retained in the aggregate and keeps catch-up incomplete, while available
  Ready peers continue their bounded pages; source delivery and history queries use the available
  peer targets without treating the stale member as acknowledged.
- Tombstones received while a repository is `syncing` are atomically stored with their local
  cursor and acknowledgement page, but acknowledgement fanout is deferred until the Raft
  membership reports `ready`. The durable page is then retried through the existing all-node
  acknowledgement path, and its delivery cursor advances only after successful fanout.
- Startup lifecycle ticks repair the legacy mutable tombstone metadata where `created_at=0` and
  `expires_at` is the fixed horizon. The repair extends the ledger from the current Unix time and
  persists only the control snapshot; signed segments, cursors, hashes, ready membership and
  acknowledgement state are left unchanged. Operators must not delete `history.sqlite3`, replace
  repository members or change ordinary-node retention settings during rollout.
- Repository segment pages are ordered by tombstone phase and the signed source cursor, rather
  than by content hash. Existing databases persist `order_repair_cursor_id` and
  `order_repair_completed` in the source journal state row. A source collection cycle repairs at
  most sixteen pages, each bounded to 256 rows and the 1 MiB wire budget, by primary-key order,
  decoding `wire` only for rows whose source metadata is still empty; the cursor, metadata and
  epoch high-water are committed together. A failed page leaves the previous cursor intact and
  the next process resumes from it. Ordinary status, epoch and page reads never start repair, and
  no partial index is created because its initial build would scan the complete journal. While
  repair is incomplete, new signed rows are persisted but are not
  offered to a collector; status reports `journal_order_repairing` with the durable backlog count.
  The repair preserves each signed payload and does not rebuild the database or run a full
  `VACUUM`.
- Repository summary pages use a metadata-only SQLite projection of `id` and tombstone phase.
  They do not load or deserialize segment payloads merely to enumerate IDs or advance the
  continuation cursor. Repair and backfill retain the separate full-payload path, so existing
  signed rows and the summary wire shape remain unchanged. When a peer is stuck in `syncing`
  because its summary request times out, keep the serving repository's public HTTPS endpoint healthy
  and let the next lifecycle retry resume the persisted catch-up; do not restart the source or
  delete its backlog as a recovery shortcut.
- Legacy predecessor recovery adds the source node identity to each summary request. SQLite applies
  that predicate through the existing phase/keyset index, so a first historical page does not scan
  unrelated repository sources. Source-scoped continuation cursors use the opaque `s:t:`/`s:r:`
  form; legacy unscoped `t:`/`r:` cursors, cross-source cursors, stale cursors, and phase-mismatched
  cursors discard the cursor, restart from the source's tombstone-first bound, and rely on
  idempotent wire import. Responses carry a source inventory revision that the legacy recovery
  checkpoint echoes; a changed revision restarts the bounded page from that same tombstone-first
  bound, including after a concurrent tombstone write. A bounded unstable read fails closed and
  leaves the recovery checkpoint retryable. A missing filter remains the unscoped summary path for
  existing anti-entropy callers.
- When a serving repository confirms an expired permanent sequence gap, the receiver advances
  its cursor without inventing the skipped segment hash. The first segment after that range
  establishes a new hash-chain head, and subsequent segments resume ordinary continuity checks.
- A repair page may race the seven-day minute-tier segment cache: a segment advertised by summary
  can be pruned before repair reads its payload. The serving repository returns those requested IDs
  in `unavailable_segment_ids`; the syncing peer removes only that explicit set from its bounded
  checkpoint and continues at the saved cursor. This preserves the source outbox and all locally
  durable history while preventing an expired repair page from pinning the member in `syncing`.
- A ready peer's retained segment cache can also begin a source stream at a nonzero sequence when
  its predecessor has already expired. The initial summary-repair path accepts that signed frame
  as an unanchored retained tail and keeps `hash_chain_verified=false`; when the serving repair
  response carries `history_truncated=true`, the same path may advance an existing local watermark
  once per affected source stream during initial backfill, even if wire bounds split a page into
  multiple responses or the stream appears after another stream's completed page. The durable
  `(source, epoch, stream)` allowance set records the consumed historical allowance, while the
  receiver persists a `source_retention_expired` permanent gap and advances its watermark as the
  completion evidence. The completed handoff range is also retained in the peer checkpoint, so a
  later gap-ledger rotation cannot reopen the allowance. A stale allowance marker without an active
  handoff, matching gap/watermark, or completed range is recoverable state: the worker recreates
  the tiered handoff and retries the same response identity instead of rejecting the repair forever.
  The legacy response-complete bit is response-scoped historical state, not per-stream completion
  evidence; current gap/watermark state and the durable completed range decide whether a stream may
  be scheduled. If a crash leaves the active handoff marker after the permanent gap and receiver
  watermark are already durable, handoff completion is idempotent and clears the marker without
  advancing the watermark twice.
  Each completed response clears only its own identity; strict contiguous sequence/hash links apply
  after that stream is anchored and on ordinary source delivery and anti-entropy, so the relaxed
  boundary cannot bypass live fork protection.
  A fork on `(source_node_id, stream)` is terminal, not retryable. The receiver persists the
  quarantined epoch, watermark, and `next_epoch` in the segment receiver checkpoint, keeps it
  across batch rollback and restart, and reports it through `quarantined_streams` on the runtime
  status. The batch endpoint returns `409 history_stream_quarantined` with the same identity in
  `details.quarantine`; it does not add another gap entry on repeats.
  The sender classifies that code separately from gap/hash rejections, persists a per-stream
  quarantine in `LocalSourceState`, stops capturing new records for the stream, excludes its rows
  from the replay window, journal page, and unloaded-tail check, and keeps the unacknowledged rows
  as evidence. `source_delivery.state` becomes `stream_quarantined` and lists the same identities.
  Recovery is an explicit local signed `POST /_internal/history-repository/stream-reset`
  (`xp-ops xp history-stream-reset`). Preview returns the abandoned epoch, receiver watermark,
  target epoch, the per-stream row statistics that apply will delete, and a fingerprint over
  cluster, source identity, stream, both epochs, the receiver watermark, and those statistics.
  Apply re-derives the same values inside the delete transaction; if the quarantine identity or
  the row set moved since the preview it fails closed with a conflict and deletes nothing.
  Apply requires `--apply --yes --expected-fingerprint`, deletes every row of that stream below
  `next_epoch` and writes the new control snapshot in one SQLite transaction, then sets the stream
  epoch override to `next_epoch` with sequence zero and no predecessor hash. Live source streams
  and `tombstone` are accepted; resetting `tombstone` also clears the durable marker mapping so the
  next capture re-emits every deletion intent in the new epoch. Backfill streams keep their own
  handoff path. The receiver accepts a fresh chain at sequence zero with no predecessor hash,
  clears the quarantine, and records one permanent `stream_fork_reset` gap instead of the
  retention-expiry reason. A collector that missed an intermediate epoch accepts the forward jump
  the same way; the retained-anchor handoff keeps its strict single step. Old-epoch records remain
  readable; recovery never rewrites or deletes them.
  A replayed wire whose exact SHA-256 segment ID is already durable and whose complete cursor range
  is at or below the receiver watermark gets an idempotent acknowledgement even while the retained
  anchor remains unverified; the payload is not applied again, including after runtime restart, and
  a different ID at the same cursor remains a fork candidate.
  The checkpoint records a content-derived repair response identity while that response is
  incomplete. New peers return the identity; compatibility with older peers derives it from the
  received batch. If the serving response changes while the same pending page is durable, the
  worker clears only the stale identity and retries that page without it; pending IDs, cursors,
  gaps, tombstones, and tiered handoff state are preserved. A response/content digest mismatch,
  unknown segment, or non-advancing response remains rejected. A completed bounded response does
  not consume another stream's allowance before its page drains.
- Deep-verification partition summaries are persisted in the replica control snapshot and rebuilt
  from SQLite in bounded keyset pages of up to 2048 rows; the five-second replication worker
  drains up to 16 pages inside a local two-second slice, while query and catch-up paths advance
  one page. A retention backlog pauses the rebuild; the barrier is derived from the durable
  `retention_compaction_cursor` at startup, so a restart cannot let the rebuild race retention.
  A dedicated five-second worker advances up to eight retention pages per two-second slice,
  independent of historical ingest and source backfill; each page is capped at 1024 rows and
  8 MiB of decoded payload. The rebuild starts only after the cursor clears and then rebuilds the
  empty cache once, so changed pages cannot restart it repeatedly. Their control snapshot is
  written on the coalesced boundary.
  Until the rebuild reaches
  the end of the row set, a summary returns segment and gap metadata with
  `partitions_included=false`; this keeps catch-up available
  without making an HTTP request deserialize the retained payload window. The worker does not mark
  daily deep verification successful for such a response. Ordered appends update a completed cache;
  late rows, tombstone deletion, and retention replacement reset it for another bounded rebuild.
  A malformed row defers cache progress while allowing ordinary segment/gap replication to continue.
  If startup cannot create the additive summary keyset index for an external-history database,
  XP preserves its durable rows, exposes history storage as unavailable, and rejects history reads
  and writes rather than selecting a potentially stale JSON fallback.
- Retention sweep generations: only a segment below the retention cutoff (the minute-retention
  window) or behind the persisted sweep cursor marks a late follow-up generation; a delayed
  segment inside the minute-detail window never marks retention dirty and never resets an
  in-progress sweep. This keeps a draining source journal from restarting the sweep before it
  reaches the cutoff and frees pages.
- Incremental sync transport: accepted signed segment state is restored from the repository SQLite
  boundary. Summary, repair, initial-backfill and anti-entropy direct requests always use the target
  node's public HTTPS `api_base_url`; they do not select or probe a configured Mesh endpoint and do
  not enter the Reverse Mesh path. Source delivery uses the same public endpoint. A failed public
  request leaves the durable checkpoint or outbox unchanged for the next bounded retry; history
  synchronization never opens a Mesh relay.
- 初始来源 worker 在仓库运行时锁内选择每轮最多三个来源，按持久导入进度排序，并使用
  process-local attempted 集合保证一轮遍历中不重复尝试；每次 pull 前单独记录该来源，
  前序导入错误提前退出时，尚未请求的来源保留资格。失败来源不会阻塞其他待回填来源。
  集合随待处理成员裁剪，遍历完成后清空；重启不恢复调度集合，持久 checkpoint 和真实 ACK
  仍是数据推进的唯一依据。回归覆盖失败来源占位、成员变化、小集合重试和零预算。
- During initial catch-up, an unavailable Ready peer is recorded as unavailable for that tick while
  other Ready peers continue to receive their bounded public pages. Any unavailable or stale Ready
  peer keeps the aggregate catch-up incomplete, so the worker does not start the local stability
  window until every Ready peer has been covered. Stale membership remains visible for explicit
  operator cleanup and is never removed or treated as an ACK.
- Every node produces bounded one-minute signed source segments for runtime, traffic, Mesh path
  health, inbound-IP and connection summaries. Each schema family has its own durable outbox,
  cursor, sequence and hash chain; pending segments retry unchanged until the rendezvous primary
  acknowledges them. Every unacknowledged segment is also persisted in the SQLite source delivery
  journal; the journal is replayed oldest-first after restart and released incrementally only after
  a continuous acknowledgement. Transport failures and legacy queue pressure remain recoverable
  backlog, never a permanent gap. The source enters `source_storage_guard` rather than advancing a
  cursor when available space drops below the 64 MiB source-side filesystem guard
  (`SOURCE_DELIVERY_LOW_SPACE_GUARD_BYTES`), while repository-side writes retain the 256 MiB guard
  (`HISTORY_REPOSITORY_LOW_SPACE_GUARD_BYTES`). The SQLite outbox also enforces a
  fixed 128 MiB or 20,000-segment cap with a durable `capacity_suspended` marker: at 80% either
  dimension it reports `journal_capacity_guard`, rejects new source rows before the transaction
  writes, and resumes only after both dimensions fall below 60%; no unacknowledged row is deleted.
  Backpressure ranges retained in snapshots from the pre-journal queue implementation remain
  unproven loss evidence rather than a promise of recoverability and are replayed through the
  persisted gap-page cursor; the current SQLite capacity
  guard rejects capture before allocating a source cursor and therefore creates no new such range.
  A bounded replay window may leave durable journal tails on disk after restart. New source segments
  remain appendable in that state, but are persisted behind the durable tail and trigger another
  bounded window hydration before delivery; only the capacity or filesystem guards suspend capture.
  `path_health.v1` reads a bounded telemetry source view directly from runtime state: rotating
  through at most 16 peers, with each peer's latest one-minute bucket, rather than cloning complete
  local 24-hour telemetry series. It bounds copied strings and latency samples before adding each
  peer only when the serialized source view still fits the 32 KiB source-record budget.
  After three failed primary delivery cycles, a source selects its rendezvous
  standby; both collectors accept the signed segment so that the transition has no coordination
  race. When the public direct path fails, the pending-source page remains durable and is retried on
  the next bounded cycle; no history relay or alternate Mesh path is opened.
  If persisted failover state selects the local repository as standby while the primary is remote,
  the worker retries that registered public-HTTPS primary instead of sending the already-advanced
  source chain through the local receiver and looping on `HashChainMismatch`.
  A target returns the signed source-delivery receipt once the segment is durable. Tombstone
  acknowledgement fanout to other repositories is best-effort and logged for retry; a transient
  fanout failure never converts an already persisted source delivery into a 5xx response.
  The SQLite source delivery journal maintains transactionally updated pending-count, pending-byte
  and epoch high-water statistics plus the last successful acknowledgement path/time. The
  order-repair cursor and completion marker are initialized idempotently in the schema transaction
  without decoding payloads; a journal with no legacy rows is marked complete in constant time
  after the initialization aggregate. Replay pages contain at most 256 segments and 1 MiB of wire
  data, so a large backlog cannot inflate the XP process working set. A capacity-suspended source
  skips only new capture and continues replaying existing rows; each source worker cycle processes
  at most four successful replay pages and stops immediately on a failed page.
  Capacity and lifecycle Raft maintenance run concurrently with source capture and each has the
  repository request budget as a deadline. A failed or timed-out maintenance write is logged and
  retried on the next cycle; it never blocks source delivery, advances a source cursor, or removes
  an unacknowledged journal row.
  Direct repository requests are limited to four in flight per repository peer. Queue wait counts
  against the same repository request budget; the shared public HTTP/2 pool then multiplexes
  admitted requests over one connection per origin, while an HTTP/1.1 fallback remains bounded.
  When a bounded source page has pending segments, the gap page first includes any permanent gap
  whose end sequence immediately precedes a segment on that page, then fills the remaining slots
  from the persisted rotating gap cursor. This preserves the 64-gap bound and cursor ordering while
  preventing a pending segment from being rejected indefinitely behind gap-page rotation.
  The predecessor may be an existing durable `source_retention_expired` gap rather than a local
  backpressure gap. If a retained anchor is present later in a rotated page, the source keeps
  tombstone-first ordering and puts the matching retained evidence on the first request; the
  receiver merges it before applying the ordered page, then advances that declared range once at the
  later matching anchor. It is included only when its source, epoch, stream and end sequence exactly
  match a pending segment; retries remain idempotent and later segments stay hash-chain strict. The
  source never creates or removes gap evidence as part of this delivery page.
  Page construction stops before a 65th distinct retained or required backpressure gap evidence
  entry; ordinary segments that consume no evidence continue to use the 256-segment bound.
  The receiver canonicalizes duplicate evidence for one source range, with permanent evidence taking
  precedence. When its 64-entry ledger is full, incoming permanent ranges come first, followed by
  existing permanent evidence, then incoming recoverable ranges and older recoverable evidence. This
  keeps permanent gaps from being evicted by recoverable evidence while retaining the source's
  repair predecessor.
  Presence checks against summary pages query only segment IDs through the SQLite primary-key
  index. This compares the retained segment set, not the integrity of each stored payload; a
  malformed local payload does not block segment/gap synchronization but is rejected if selected
  for an actual repair batch. Full signed payloads are loaded only for that repair batch.
  Summary responses carry the additive `history_truncated` marker. A peer persists the marker when
  observed and keeps its affected queries partial; summaries from older peers omit it and decode as
  false.
  The follow-up hk2 canary must observe ten consecutive 300-second throughput windows with CPU at
  below the 10% node quota, bounded journal reads, and no loss of Direct/Public or control-plane
  health. The shared resource test measures journal CPU/read/RSS/PSS diagnostics in isolation
  under the 128 MiB/no-swap cgroup; the canary
  is the evidence for listener and control-plane availability. Any failed window stops rollout
  and preserves the journal for rollback.
  The additive `repository_history_segments_sync_order_v2` index serves tombstone-priority
  summary pages without a temporary sort. Continuation first resolves its opaque ID to the five
  persistent ordering columns, then binds a row-value range directly; it does not use a nullable
  cursor predicate or a scalar cursor subquery that prevents the SQLite planner from seeking.
  Existing databases create the v2 index idempotently without deleting the legacy index or
  rewriting signed segment payloads. If that startup creation fails for an existing external
  history database, the process retains SQLite and propagates the storage error instead of
  selecting the JSON fallback.
  Restart hydration reads at most 256 rows and the persisted epoch high-water instead of decoding
  the entire journal. When stream heads compete for the 1 MiB window, tombstones are selected first
  and live heads rotate from the replay stream cursor, which is persisted in the same transaction
  that deletes an acknowledged window; an unacknowledged in-memory window is retained across
  failed delivery cycles and its cursor cannot advance before ACK.
  The `resource-evidence` GitHub Actions workflow uses the summary-only resource path to start the
  release `xp run` binary with 257 near-limit SQLite segments, call the signed summary endpoint
  repeatedly, and sample `smaps_rollup` under the 128 MiB/no-swap cgroup without a concurrent peer
  workload. The source-journal workload resolves the release binary from the candidate build,
  verifies the same clean commit, and uses a run-scoped systemd unit so the workload cannot share a
  cgroup with another run or mask a resource result. The resource harness forwards its successful
  child metrics to the uploaded workload log for auditability.
  Existing databases initialize these fields idempotently without deleting or rewriting signed
  pending segments.
  Live receivers require the complete pinned identity: repository senders must match their current
  Raft member identity, while ordinary cluster-node sources use the same server-derived pinned
  identity. History replay from an already-serving repository also accepts a retired source node
  when its identity exactly matches the deterministic cluster-derived identity; ready-repository
  repair batches use that replay check, while legacy relay payloads remain receive-only and still
  reject substituted public keys before signature verification.
- Replica, retention and query selection: ready repositories run bounded five-minute repair and
  daily deep verification scheduling, preserve gaps/forks/unknown schemas/tombstones across
  restart, retain source segment repair state, transform older repository history into aggregates,
  anonymize IP identifiers after seven days, and select the healthiest most complete ready response.
  An unchanged bounded retention page skips row replacement and partition-summary invalidation,
  writes no history rows, and still prunes expired repair-cache segments; the sweep cursor is
  persisted by the next control-state commit (the page does not trigger its own write), while
  expiration deletes and legacy aggregate-metadata backfill still run.
  Actual expiration still invalidates the summary. Invalid aggregate metadata is rewritten during
  compaction. Query completeness and aggregate payload interpretation remain unchanged.
- History control state commits by urgency: capture, receive, tombstone, gap and backfill state
  commits with its rows, while maintenance cursors and delivery observability coalesce to a
  five-minute boundary. A delivery ACK deletes journal rows and updates the delivery state
  without rewriting the full snapshot, while a terminal stream quarantine or original-source
  identity binding rides the same ACK transaction. Pending-head status reads indexed cursor
  columns; a legacy head with an empty cursor keeps one wire fallback.
- The proxy configuration, proxy client, proxy listener, proxy status, compatibility path, and
  history synchronization relay path are not used by the repository worker. Legacy relay payload
  types remain wire-compatible for the receive boundary, but normal source delivery and
  anti-entropy never construct or send them.
- Deployment parity: systemd, OpenRC and the single-image container keep the same persistent
  `${XP_DATA_DIR}/history.sqlite3` replica database. SQLite performs bounded incremental release;
  low disk or quota stops only history writes, and normal node-data retention behavior is unchanged.

## Remaining Gaps

- Aggregate acceptance must bind the final integration SHA after all serialized Wave PRs land.
- Production 101 summary repair still requires the merged release and a live observation proving the
  pending set drains to zero; the diagnostic path alone does not mark a repository ready.
- Production recovery still requires the signed consumed-generation checkpoint continuation and five
  minutes of stable Ready; a consumed generation must never be re-armed.
- Production delivery still requires a continuous 300-second counter window, bounded by two
  read-only status samples, proving both source-to-ACK and repository-to-apply capacity at 10x the
  peak generated segment and byte rates. Queue depth alone is not acceptance evidence.
- The resource runner must compile both the candidate binary and the resource workload with the
  `resource-fixture` feature so the bounded live enqueue fixture is exercised; a runtime
  environment variable alone is not sufficient to enable a Cargo feature.
- Release readiness requires a JSON resource attestation bound to the exact target SHA and log
  digest. It must identify the 300-second window, 128 MiB/no-swap limits, and all four segment/
  byte 10x gates; missing, expired, or mismatched evidence fails closed before artifact
  publication. The owner-triggered release directly verifies and consumes the unexpired
  `resource-evidence-<run_id>` artifact from `.github/workflows/resource-evidence.yml` on `main`
  matching `head_sha` (`push` or owner `workflow_dispatch`, optionally pinned via
  `resource_evidence_run_id`; because `resource-evidence.yml` pins
  `github.workflow_sha == TARGET_SHA`, `workflow_dispatch` on `main` can regenerate an expired
  artifact only while `head_sha` is still `main` tip, otherwise release from a newer `main` commit),
  safely extracts exactly the attestation and workload log, recomputes the log digest, and retains
  both files plus `resource-evidence-manifest.txt` as release assets.
- Fixed retained-range deep verification under writes remains a delivery gate after CI and release.

## Recovery validation

- Signed preflight tests use catalog node IDs and reject auth, quorum or cluster-binding drift.
- SQLite tests cover handoff rollback/restart, audited recovery, fingerprints and lease expiry.
- User-deletion and node-removal interleaving tests use catalog fixtures and cover committed and
  unsaved removals, saved-proof failures, retained peers, real ACK and restart recovery.

## Tiered keyset recovery

- Storage, sender and receiver share the canonical retention-start decoder.
- Wire sample timestamps, payloads and source identities remain unchanged.
- Version-2 cursors reject started predecessor exports before seeking.
- Existing bounded application-error restart replays imports without rearming recovery.
- Regressions cover descending raw times, complete multi-page exports and strict ordering.
- Compatibility tests cover unknown cursor versions and version downgrade rejection.

## Related Changes

- Issue #248: https://github.com/IvanLi-CN/xp/issues/248

Recovery 入口新增只读 signed voter preflight，经注册公网 HTTPS 校验版本与 membership 一致性及 leader quorum。

完整 checkpoint 绑定 fingerprint，提交前复核 Ready peer。缺少新路由的旧 voter fail closed，须完成滚动升级后操作。

## References

- `./SPEC.md`
- `./HISTORY.md`

A refreshed first summary page persists an explicit revisit marker, so its absent cursor is not
interpreted as end-of-export after one bounded repair. An all-expired page with no missing current
IDs persists gaps and the serving page continuation atomically without consuming its generation.
Legacy consumed-generation checkpoints created before that marker existed are migrated in place at
the beginning of a ready-peer catch-up tick only when they contain exactly one bounded pending
batch and a distinct next cursor. The migration points the pending cursor back to the saved summary
cursor, persists the marker atomically, and never re-arms the generation or changes the receiver
watermark.

## Explicit source prefix recovery

- 当前分支实现显式 `history-prefix-recovery` 的源签名清单、有界聚合证据、精确缺口与原始队列头事务接收；尚未部署或应用到生产。
- 证据检查不参与普通统计，删除事务同时清除对应证据副本。源队列仍由普通真实 ACK 删除。
- 编译、事务失败回归、HTTP/CLI 边界、资源门禁与六节点验收尚在验证中；不能据此声明上报恢复。

保留聚合另有逐条域隔离的源签名，绑定原清单摘要与完整记录内容。

重启后只凭持久证据即可验签；删除只移除对应记录和证明，剩余记录仍可独立核验。

完整删除基线在遍历阶段限制记录数及内存预算；超限失败，不把部分基线标记为完整。

`ops/upgrade/history_compatibility.rs` 通过只读 SQLite 检查恢复账本。

正式升级目标及自动回滚的实际 XP 备份应用 3.47.9 reader 下限；不兼容或无法验证时保留事务备份与当前运维程序。
