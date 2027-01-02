# Raft leader election handoff implementation

> Current behavior is defined by `./SPEC.md`.

## Current Status

- Implementation: implemented for the local signed route, `xp-ops` command, and node-local
  `XP_RAFT_ENABLE_ELECT` switch on OpenRaft 0.10.2 with Pre-Vote enabled.
- Lifecycle: active.
- Catalog note: requires the target to run this build or newer.

## Implementation Coverage

- `RaftFacade::elect` triggers a local OpenRaft election and waits for local leader metrics with a
  30-second bound.
- `RaftFacade::elect` uses `Trigger::elect(false)` to skip Pre-Vote for intentional manual
  handoff, so it campaigns even while the local leader lease is valid and when
  `XP_RAFT_ENABLE_ELECT=false`.
- The signed internal route validates the sender identity, local voter membership, non-joint
  membership, no active membership operation, and applied log progress before election.
- `xp-ops xp transfer-leader` uses the target's local cluster CA identity and the signed internal
  route; it does not read an administrator token.
- `XP_RAFT_ENABLE_ELECT` (`--raft-enable-elect <BOOL>`, default `true`) is strictly parsed in
  `src/config.rs`, passed through `RaftRuntimeOptions` into OpenRaft `Config::enable_elect` in
  `src/raft/runtime.rs`, preserved in `/etc/xp/xp.env`, and forwarded verbatim by container
  runtime env (`xp-ops container run`) and shipped Docker Compose templates
  (`${XP_RAFT_ENABLE_ELECT-true}`).
- OpenRaft `Config::enable_pre_vote = Some(true)` and
  `Config::enable_leader_restore = Some(true)` are set in production and test configs. Timeout
  automatic elections run a Pre-Vote round over the signed internal `POST /raft/pre-vote` route;
  the handler calls `Raft::pre_vote` so a peer rejects a lagging candidate without persisting a
  vote or changing its term. `HttpNetworkV2::pre_vote` treats a 0.9 peer's unsigned legacy 404
  as a grant for rolling-upgrade liveness and treats signed 404 responses or transport failures
  as `RPCError::Unreachable`. The production Mesh/public and `CircuitOpen` direct-recovery paths
  use a narrow unsigned-404 allowance for `/raft/pre-vote` and
  `/raft/transfer-leader` so a 0.9 node's outer SPA fallback does not record a protocol failure or
  open a circuit breaker; all other paths still require a signed acknowledgement.
- OpenRaft 0.10 removed-leader step-down uses the signed internal `POST /raft/transfer-leader`
  route; a 0.9 peer's 404 or transport failure is unreachable and falls back to lease expiry.
- The legacy snapshot sender rewrites `SnapshotMeta.snapshot_id` to the derived
  `snapshot-{last_log_id.index or 0}` identity before POSTing, so a 0.10 leader's snapshot passes
  a 0.9 follower's payload metadata validation.
- The storage port uses OpenRaft 0.10 v2 `RaftLogStorage`/`RaftStateMachine` with `io::Error`,
  stream `apply` responses sent after durable metadata persistence, `truncate_after`, non-boxed
  `SnapshotData = Cursor<Vec<u8>>`, and derived snapshot identity
  `snapshot-{last_log_id.index or 0}` because 0.10 `SnapshotMeta` no longer stores `snapshot_id`.
  Existing JSON WAL, vote, state-machine, and snapshot data remain readable.
- `openraft-legacy` preserves the chunked v1 snapshot and append wire protocol and converts
  follower append results to the legacy `AppendEntriesResponse`.
- `GET /api/cluster/info` reports `state`, `last_applied`, `last_log_index`, and
  `leaderless_for_secs` from live Raft metrics and XP-tracked last leader contact (surviving
  OpenRaft clearing `last_leader_contact` on vote change) or process start. `xp-infra` normalizes
  and audits `cluster_leader` (300-second persistent leaderless/stale-contact threshold with
  transient INFO, and failing an older follower with empty `leader_api_base_url` when the additive
  `leaderless_for_secs` field is absent) and `cluster_applied` (1000-entry local apply-lag
  threshold, treating asymmetric null/missing indices as transient unless a numeric side proves
  excess lag or contradiction).
- Local Raft snapshot metadata persists the derived `snapshot_id` slot and named-field JSON Vote,
  Entry, membership, and snapshot payloads remain 0.9-readable; binary rollback can read
  0.10-written Raft data without a data-dir restore, including after `recover-single-node`
  rewrites `current_meta.json`.
- The operator-facing command, automatic election control, and failure boundaries are documented in
  `docs/ops/README.md`, `docs/ops/docker.md`, `docs/ops/env/xp.env.example`, `GLOSSARY.md`, and
  `docs/adr/0058-node-local-raft-automatic-election-switch.md`.

## Verification

- Rust: `cargo fmt --all -- --check`, `cargo check --lib --tests`, `cargo clippy -- -D warnings`,
  and targeted `cargo test` suites for `raft`, `raft::storage::file` (including
  `snapshot_migration` and persisted legacy snapshot metadata), `raft::network_http::tests`
  (signed/unsigned legacy 404 and CircuitOpen direct recovery),
  `control_plane_mesh::mesh_fallback_tests`, `pre_vote`, `cluster_info`,
  `raft_replication_smoke`, `forwarding_raft_facade_forwarding`, and
  `raft_recovery_retired_tests` (snapshot metadata rewrite).
- Pre-Vote one-way-partition regression and multi-voter failover run under a serialized cluster
  test lock and are repeated ten times to verify zero timing flake.
- Skill and repository gates: `bun test` in `skills/xp-infra`,
  `python3 scripts/check-style-budget.py`, `bun run check:fixture-policy`, and
  `bunx --no-install dprint check`.
- Integration binaries need `web/dist/index.html`; local runs used a temporary ignored placeholder
  because the fresh worktree had no built web assets, and CI builds the real web bundle first.
- Manual signed-route invocation on a disposable multi-voter cluster is required before production
  use.

## Remaining Gaps

- Mixed-version rolling upgrade against a live 0.9 peer is not end-to-end tested; named-field JSON
  compatibility and the 404 Pre-Vote grant fallback are unit-tested, but full Pre-Vote protection
  and prompt removed-leader transfer require every voter upgraded to 0.10. Legacy snapshot
  transfer-id normalization is unit-tested against the v1 wire metadata.
- Older targets without the route cannot be used; upgrade the target first.

## Related Changes

- None.

## References

- `./SPEC.md`
- `./HISTORY.md`
