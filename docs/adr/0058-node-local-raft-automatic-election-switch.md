# Keep Raft automatic election control node-local

Status: accepted

## Context

Operators sometimes need a specific **Raft Voter** (for example, a high-latency or WAN-marginal
node) to stay in the quorum and continue forwarding traffic without campaigning for leadership on
election timeouts. `xp-ops xp transfer-leader` (**Leader Election Handoff**) is a one-shot local
election trigger and does not stop a voter from starting another **Automatic Election** later.

## Decision

XP exposes the node-local boolean `XP_RAFT_ENABLE_ELECT` (`--raft-enable-elect <BOOL>`, default
`true`) and forwards it directly to OpenRaft `Config::enable_elect` across systemd, OpenRC, and
Docker/Compose.

XP runs OpenRaft 0.10.2 with Pre-Vote enabled (`Config::enable_pre_vote = Some(true)`) for
timeout-driven **Automatic Election**. Before incrementing its term or persisting a vote, a voter
asks peers whether they would grant a vote via the signed internal `POST /raft/pre-vote` RPC;
peers evaluate the leader lease, quorum-ack lease, and last-log-id without changing their term or
vote. A lagging or one-way-partitioned voter therefore cannot inflate its term and disrupt a
healthy leader.

- Startup validation is strict and rejects empty, whitespace-padded, or invalid boolean values.
- Host-managed `/etc/xp/xp.env` regeneration preserves an existing `XP_RAFT_ENABLE_ELECT` entry.
- Shipped Docker Compose templates use `${XP_RAFT_ENABLE_ELECT-true}` (without a colon) and
  `xp-ops container run` forwards `XP_RAFT_ENABLE_ELECT` verbatim without trimming or dropping
  empty strings, so unset defaults to `true` while explicit empty or whitespace values fail startup.
- Disabling **Automatic Election** leaves the node a full **Raft Voter** for quorum, voting,
  replication, and explicit **Leader Election Handoff**. Manual handoff uses
  `Trigger::elect(false)` (skip Pre-Vote) so it still campaigns immediately even while the local
  leader lease is valid; Pre-Vote applies only to timeout-driven automatic elections.
- XP pins OpenRaft `Config::enable_leader_restore = Some(true)` (the 0.10 default): a restarted
  former leader starts a higher-term election immediately, independent of `enable_elect`.
  Leadership still requires quorum approval; OpenRaft 0.10 no longer restores a Leader directly
  from a persisted self-committed vote.
- Rolling upgrade compatibility: 0.10 peers send signed `/raft/pre-vote` and
  `/raft/transfer-leader` RPCs. A 0.9 peer lacking `/raft/pre-vote` answers 404, which XP treats as
  granting so the cluster stays live during a rolling upgrade, including the unsigned 404 from a
  0.9 outer SPA fallback on the production signed/Mesh path; a transport failure is never a
  grant. Full Pre-Vote protection applies only after every voter runs 0.10. Named-field JSON
  `VoteRequest`, `AppendEntriesRequest`, and `ForwardToLeader` remain cross-version compatible
  (new fields are optional), while serialized error bodies are not compatible; XP keeps the
  chunked v1 snapshot and append wire through `openraft-legacy` and normalizes the legacy
  snapshot transfer id to the payload's derived `snapshot-{index}` identity.
- `GET /api/cluster/info` exposes follower `state`, `last_applied`, `last_log_index`, and
  `leaderless_for_secs` (null only for a leader; stale committed leader votes still report contact
  age); `xp-infra audit` fails persistent leaderless/stale-contact followers, older followers with
  empty `leader_api_base_url` and no additive `leaderless_for_secs`, and local apply lag while
  preserving `cluster_role` and `cluster_sync`.

## Considered Options

- **Persistent Learner demotion**: rejected because XP's voter invariant requires every active
  **DesiredState Node** to be a **Raft Voter**, and learner demotion reduces voting quorum and
  complicates membership lifecycle flows.
- **Cluster-replicated `DesiredState` flag or dynamic priority**: rejected because it would add
  Raft schema and state-machine changes, mixed-version capability barriers, and distributed
  priority coupling even though OpenRaft already exposes node-local `Config::enable_elect`.
- **Per-node election-timeout tuning**: rejected because OpenRaft WAN timeouts also govern
  replication RPC TTLs and liveness margins, and longer timeouts still permit unwanted campaigns.

## Consequences

- A restarted former leader campaigns in a higher term regardless of `enable_elect` because
  `enable_leader_restore` is enabled. Setting `XP_RAFT_ENABLE_ELECT=false` and restarting the
  current leader does not force step-down; move leadership to a stable
  `XP_RAFT_ENABLE_ELECT=true` voter via **Leader Election Handoff** first so the former leader's
  persisted vote becomes a follower vote at a higher term and restart does not trigger leader
  restore.
- Multi-node clusters must keep at least two stable `XP_RAFT_ENABLE_ELECT=true` voters, and
  single-node bootstrap clusters must stay enabled.
- Fail-closed env forwarding ensures an explicit `XP_RAFT_ENABLE_ELECT=""` fails startup instead
  of silently falling back to `true`.
- Pre-Vote and the signed `/raft/transfer-leader` RPC are new 0.10 peer capabilities. Mixed
  clusters remain available during a rolling upgrade, but term-inflation protection and prompt
  removed-leader transfer require every voter upgraded. Local Raft snapshot metadata preserves the
  derived `snapshot_id` slot and named-field JSON remains 0.9-readable, so binary rollback can
  read data written by 0.10 without restoring the data directory.
- A follower that stays leaderless or without fresh leader contact for 300 seconds, or falls more
  than 1000 entries behind local applied state, now fails `xp-infra audit` instead of reporting a
  healthy cluster role.
