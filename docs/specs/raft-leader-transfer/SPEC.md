# Raft leader election handoff

## Context and Scope

- Context: XP needs an explicit way to move Raft leadership to a chosen voter without editing Raft
  files or forcing an uncontrolled election by stopping the current leader, plus a node-local way
  to prevent a designated voter from automatically campaigning for leadership while preserving its
  vote and traffic forwarding, and protection against lagging or one-way-partitioned voters
  inflating their term and disrupting a healthy leader.
- In scope: a signed local election request, the matching `xp-ops xp transfer-leader` command, the
  node-local `XP_RAFT_ENABLE_ELECT` automatic election switch, OpenRaft 0.10 Pre-Vote through the
  signed internal `/raft/pre-vote` RPC, the signed `/raft/transfer-leader` RPC used by OpenRaft
  when a removed leader steps down, `/api/cluster/info` follower health signals, `xp-infra audit`
  leaderless/apply-lag checks, and operator documentation.
- Out of scope: operator-facing target-directed leadership transfer, Web actions, bulk election,
  election-timeout tuning, membership changes, permanent learners, and automatic retries.

## Terms and Interfaces

- **Leader Election Handoff**: a request that makes one current **Raft Voter** campaign
  immediately and waits until that voter reports itself as leader.
- **Automatic Election**: timeout-driven Raft campaigning started by a **Raft Voter** when it
  stops hearing from a leader; controlled node-locally via OpenRaft `Config::enable_elect`.
- **Pre-Vote**: the OpenRaft 0.10 pre-election round in which a voter asks peers whether they
  would grant a vote without incrementing its term or persisting a vote; enabled by
  `Config::enable_pre_vote = Some(true)` and carried over the signed internal
  `POST /raft/pre-vote` RPC.
- Interface: signed internal `POST /api/admin/_internal/raft/elect` on the target node.
- Interface: `xp-ops xp transfer-leader --api-base-url <origin> [--data-dir <path>]`.
- Interface: node-local `XP_RAFT_ENABLE_ELECT` / `--raft-enable-elect <BOOL>` (default `true`).

## Requirements

### REQ-LEADER-HANDOFF-001

- The request MUST be accepted only on a node that is a current Raft voter.
- The request MUST be rejected while the local membership is in joint consensus, while an active
  membership operation exists, or while the local applied log is behind its last log index.
- Inputs: local signed internal request with no body.
- Outputs: the local node becomes leader, or the request fails without changing membership or data.

### REQ-LEADER-HANDOFF-002

- The node MUST trigger a local OpenRaft election and wait up to 30 seconds for its own
  `state=leader` and `current_leader=local` metrics.
- No membership operation, snapshot edit, raw Raft file write, retry loop, or fallback election on a
  different node is permitted.
- On timeout or an invalid election result the command returns a nonzero result and does not claim
  success.

### REQ-LEADER-HANDOFF-003

- `xp-ops xp transfer-leader` MUST run on the intended target, use the target's local cluster CA
  identity to sign the request, and print the resulting cluster identity.
- The command MUST accept an explicit local API origin and `XP_DATA_DIR`; it MUST NOT require an
  administrator Bearer token.
- A target running a version without the signed route MUST fail closed and instruct the operator to
  upgrade that target.

### REQ-LEADER-HANDOFF-004

- The operations documentation MUST state the target-local invocation, preconditions, timeout and
  failure semantics.
- An old target without the route, a non-voter, joint consensus, an active membership operation or
  unapplied log MUST be reported as an unsupported/refused handoff, never as success.

### REQ-LEADER-HANDOFF-005

- XP MUST expose the node-local boolean configuration `XP_RAFT_ENABLE_ELECT` (CLI
  `--raft-enable-elect <BOOL>`) defaulting to `true` and strictly rejecting empty or invalid
  boolean values at startup.
- XP MUST forward the value into OpenRaft `Config::enable_elect` without changing membership
  invariants or WAN election/heartbeat timeouts; the OpenRaft 0.10 protocol, storage, and
  capability changes are governed by REQ-LEADER-HANDOFF-006.
- Setting `XP_RAFT_ENABLE_ELECT=false` MUST keep the node a full Raft voter (voting quorum, log
  replication, and traffic forwarding) while suppressing timeout-driven automatic elections.
- Setting `XP_RAFT_ENABLE_ELECT=false` does not alter initial `initialize()` bootstrap or force a
  current leader to step down on restart. OpenRaft 0.10 with `enable_leader_restore` enabled
  starts a higher-term election when a former leader restarts, independent of `enable_elect`;
  leadership still requires quorum approval. Move leadership to a stable
  `XP_RAFT_ENABLE_ELECT=true` voter so the former leader transitions to follower at a higher term
  before stopping it.
- Manual `Trigger::elect(false)` via `xp-ops xp transfer-leader` MUST continue to work on a voter
  with `XP_RAFT_ENABLE_ELECT=false` and MUST skip Pre-Vote so an intentional handoff campaigns
  even while the local leader lease is valid.
- Host-managed `/etc/xp/xp.env` regeneration and upgrade paths MUST preserve an existing
  `XP_RAFT_ENABLE_ELECT` entry without dropping it. Shipped Docker/Compose templates MUST default
  to `true` only when unset (`${XP_RAFT_ENABLE_ELECT-true}`), and `xp-ops container run` MUST
  forward `XP_RAFT_ENABLE_ELECT` verbatim so explicit empty, whitespace-padded, or invalid values
  fail startup.
- Operator documentation MUST state that multi-node clusters keep at least two stable
  `XP_RAFT_ENABLE_ELECT=true` voters and that single-node bootstrap clusters stay enabled.

### REQ-LEADER-HANDOFF-006

- XP MUST run OpenRaft 0.10.x with `Config::enable_pre_vote = Some(true)` and
  `Config::enable_leader_restore = Some(true)` across production and test configurations.
- Timeout-driven Automatic Election MUST perform a Pre-Vote round through the signed internal
  `POST /raft/pre-vote` RPC. Handling Pre-Vote MUST evaluate leader lease, quorum-ack lease, and
  last-log-id without persisting a vote or changing the receiver's term, and MUST reject a lagging
  candidate without granting.
- A lagging or one-way-partitioned voter MUST NOT inflate its term or disrupt a healthy leader
  while its Pre-Vote requests are rejected. After connectivity heals, the voter MUST catch up
  without forcing a leader step-down or term change.
- `HttpNetworkV2::pre_vote` MUST treat an old peer's unsigned HTTP 404 (missing route from a 0.9
  node's outer SPA fallback) as a Pre-Vote grant so a mixed-version rolling upgrade stays live,
  and MUST treat signed 404 responses or transport failures as `RPCError::Unreachable`, never as
  a grant. The legacy 404 allowance MUST accept the unsigned 404 on the production signed/Mesh
  path and the `CircuitOpen` direct-recovery path without recording a protocol failure or
  opening a peer circuit breaker.
- OpenRaft 0.10 removed-leader step-down MUST use the signed internal
  `POST /raft/transfer-leader` RPC when available; an old peer's 404 or transport failure MUST be
  reported unreachable and fall back to normal lease expiry; the legacy-404 allowance MUST NOT
  open a peer circuit breaker on the first attempt.
- Named-field JSON Vote, AppendEntries, and ForwardToLeader messages MUST remain compatible with
  0.9 peers (new fields optional); serialized error bodies are not cross-version compatible.
  Chunked snapshot and append v1 wire compatibility MUST be preserved through
  `openraft-legacy`. When a 0.10 leader sends a legacy v1 snapshot to a 0.9 follower, the legacy
  `SnapshotMeta.snapshot_id` MUST equal the payload's derived `snapshot-{last_log_id.index or 0}`
  identity so the 0.9 receiver's payload validation succeeds.

### REQ-LEADER-HANDOFF-007

- `GET /api/cluster/info` MUST expose the actual OpenRaft `state`, `last_applied` index,
  `last_log_index`, and `leaderless_for_secs` (null only while leader; otherwise elapsed seconds
  since last accepted leader contact, or since process start when no contact has ever been
  observed, including while the local committed vote still names a stale leader).
- `xp-infra audit` MUST fail `cluster_leader` for a follower once `leaderless_for_secs` reaches
  300 seconds, even when `leader_api_base_url` still names the stale leader, while reporting a
  shorter empty-URL startup transient as `INFO cluster_leader_startup_transient`. A follower with
  an absent `leaderless_for_secs` field and empty `leader_api_base_url` MUST also fail. It MUST fail
  `cluster_applied` when local `last_log_index - (last_applied or 0)` exceeds 1000 entries,
  treating asymmetric null or missing applied/log indices as transient unless the available
  numeric value proves excess lag or contradicts the other index (for example numeric
  `last_applied` with null/missing `last_log_index` fails).
- Additive fields absent from an older server MUST preserve the prior audit behavior only when
  `leader_api_base_url` is non-empty; an older follower with empty `leader_api_base_url` MUST fail
  `cluster_leader` because it cannot prove a live leader. Explicit malformed values MUST fail
  normalization.
- The existing `cluster_role` and `cluster_sync` checks and `/api/health` readiness contract MUST
  remain unchanged.
- `cluster_applied` compares only local `last_log_index` and `last_applied`; cross-node
  replication lag is surfaced through the `cluster_leader` stale-contact threshold rather than a
  cross-node index comparison.

## Verification

### VER-LEADER-HANDOFF-001

- Method: signed internal route integration/unit test with an eligible voter and an ineligible
  target matrix.
- covers: `REQ-LEADER-HANDOFF-001`
- Pass condition: eligible request dispatches one local election; ineligible requests write no
  membership or Raft state.

### VER-LEADER-HANDOFF-002

- Method: local election facade test with a non-leader target and timeout/failure fixture.
- covers: `REQ-LEADER-HANDOFF-002`
- Pass condition: success requires observed local leader metrics; timeout returns an error.

### VER-LEADER-HANDOFF-003

- Method: `xp-ops` preflight/CLI test and signed request parser test.
- covers: `REQ-LEADER-HANDOFF-003`
- Pass condition: command builds a signed request against the local origin and does not read an
  admin token.

### VER-LEADER-HANDOFF-004

- Method: docs review plus unsupported-version/route 404 fixture.
- covers: `REQ-LEADER-HANDOFF-004`
- Pass condition: operator copy distinguishes target-local usage, refusal and timeout.

### VER-LEADER-HANDOFF-005

- Method: CLI/env parsing tests, OpenRaft config and runtime behavior tests, `xp.env` and deploy
  regeneration preservation tests, container env forwarding test, and ops docs review.
- covers: `REQ-LEADER-HANDOFF-005`
- Pass condition: default is `true`, `false` suppresses timer-driven election while manual
  `RaftFacade::elect` succeeds, invalid/empty values fail parsing, and `xp.env`/container paths
  preserve or forward the setting.

### VER-LEADER-HANDOFF-006

- Method: OpenRaft config assertions, three-voter in-process runtime tests for one-way inbound
  partition and leader-loss failover, network tests for legacy signed/unsigned 404 and unreachable
  Pre-Vote, and a legacy snapshot transfer-id test.
- covers: `REQ-LEADER-HANDOFF-006`
- Pass condition: `enable_pre_vote` and `enable_leader_restore` are `Some(true)`; the lagging
  voter's term and vote do not change across multiple election timeouts and after healing; the
  healthy leader remains leader at the same term; a surviving voter wins a higher-term leader
  election through the counted `/raft/pre-vote` RPC after leader shutdown; an unsigned legacy
  404 grants Pre-Vote while signed 404 and transport failure are unreachable; the normalized
  legacy snapshot id equals `snapshot-{index}`.

### VER-LEADER-HANDOFF-007

- Method: HTTP `/api/cluster/info` leader/follower tests and `xp-infra` audit normalization and
  decision tests.
- covers: `REQ-LEADER-HANDOFF-007`
- Pass condition: follower response exposes `state`, `last_applied`, `last_log_index`, and
  `leaderless_for_secs`; stale leader contact and vote-change tests retain leaderless age;
  transient empty-URL leaderless followers pass with INFO, persistent leaderless/stale-contact
  followers fail even with a non-empty stale URL; applied-lag followers fail and asymmetric null
  applied/log indices are handled per REQ-LEADER-HANDOFF-007; leader fixture remains compatible.

## Related ADRs

- [ADR 0058: Automatic election](../../adr/0058-node-local-raft-automatic-election-switch.md)

## Visual Evidence

- None

## References

- `./IMPLEMENTATION.md`
- `./HISTORY.md`
