# Coalesce history control-state persistence by urgency instead of committing every tick

A production repository with a large replica rewrote its whole signed control snapshot on every
bounded maintenance page: about 304 GB written in 11 hours, with each commit serializing a signed
control snapshot of about 20.75 MiB for a payload of a few hundred MB. The same shape existed on
source nodes, where each delivery page wrote a roughly 1.7 MiB control snapshot while the data
written was under 100 KB. The snapshot is dominated by the durable outbox index and partition
summaries, so its cost grows with
the retained history, not with the change. The partition-summary rebuild additionally read a full
page of payloads per commit and attempted 256 keyset rows per tick, which amplified both reads and
writes on the same tables.

Control state is now committed by urgency rather than uniformly:

- Capture progress, receive watermarks, tombstones, gaps and backfill checkpoints commit in the
  same transaction as their rows, so crash recovery never loses delivered or accepted data.
- Maintenance cursors (retention sweep, sequence-block rebuild progress, partition-summary
  rebuild, legacy migration, summary repair diagnostics, relay observability,
  deep-verification checks) coalesce to a five-minute control-state boundary. A crash replays
  only bounded idempotent work. Sequence-summary completion is the exception: the page that
  clears the last dirty block writes the flag immediately, so continuous writes cannot starve
  v3 publication. A deep-verification membership removal is also eager: a lost invalidation
  would reload the peer as verified instead of re-deriving it.
- Repository-collector failover hysteresis still commits on a real state transition, because a
  restart must not silently forget that a primary failed; the steady state writes nothing.
- An unchanged retention page whose expiry probe is empty writes no history rows and does not
  refresh the partition-summary fingerprint; it still prunes expired repair-cache segments,
  while the sweep cursor is persisted by the next control-state commit.
- A delivery ACK deletes journal rows and updates the persisted delivery state in one transaction;
  it no longer rewrites the control snapshot per page, and the bounded in-memory replay window is
  rebuilt from SQLite instead of being serialized into the snapshot. A terminal stream quarantine
  or original-source identity binding still rides that transaction so the accepted segments and
  the control change commit together.
- Pending-head status reads only the columns of the source-delivery stream index, so status does
  not re-expand the snapshot; a legacy head with an empty cursor falls back to its wire once.
- Partition summaries rebuild in pages of up to 2048 keyset rows; the five-second replication
  worker drains up to 16 pages inside a local two-second slice, while query and catch-up paths
  advance one page. Ordered appends still update a completed cache incrementally.
- A retention backlog pauses the partition-summary rebuild. Changed retention pages invalidate
  the cache, so rebuilding concurrently would restart from the durable cursor on every changed
  page; the cache stays unfilled until retention catches up.

## Considered options

- Moving partition summaries into an additive SQLite table: rejected for this change because it
  widens the schema, migration and downgrade surface, while the dominant cost is the per-tick
  commit frequency and the snapshot's unrelated outbox payload. A dedicated table remains a
  possible follow-up if summaries still dominate after coalescing.
- Committing all maintenance state only on a timer without critical exceptions: rejected because
  capture and receive progress, tombstones, gaps and backfill checkpoints must stay atomic with
  their rows for correct recovery and ACK accounting.
- Rebuilding the whole summary cache and persisting it in one commit: rejected because it stalls
  the worker and folds many changed segments into one unbounded transaction; bounded pages keep
  progress and failure paths observable.
- Lowering the five-minute interval: rejected because the outbox and partition summaries make a
  single commit expensive; the interval is the amortization boundary, and correctness does not
  depend on it.

## Consequences

- Control snapshot writes drop to one bounded commit per five minutes plus critical commits,
  quarantines, and sequence-summary completion pages, while the replication worker advances at
  most 16 pages of 2048 rows per tick (a query or catch-up path advances one). The metadata
  written is still the same format, and
  every existing atomic data path keeps its transaction, so a running older binary can read the
  state and a rollback does not require a migration. The trade-off is a bounded window in which
  maintenance progress and delivery observability are newer in memory than on disk; a crash
  repeats at most five minutes of idempotent maintenance and re-reads the same counters from
  SQLite. Steady-state primary success still commits nothing on the collector-delivery path.
