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

- Startup validation is strict and rejects empty, whitespace-padded, or invalid boolean values.
- Host-managed `/etc/xp/xp.env` regeneration preserves an existing `XP_RAFT_ENABLE_ELECT` entry.
- Shipped Docker Compose templates use `${XP_RAFT_ENABLE_ELECT-true}` (without a colon) and
  `xp-ops container run` forwards `XP_RAFT_ENABLE_ELECT` verbatim without trimming or dropping
  empty strings, so unset defaults to `true` while explicit empty or whitespace values fail startup.
- Disabling **Automatic Election** leaves the node a full **Raft Voter** for quorum, voting,
  replication, and explicit **Leader Election Handoff** (`Trigger::elect()`). No Raft protocol,
  schema, capability barrier, WAN timeout, or membership invariant changes.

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

- OpenRaft `startup()` restores Leader from a persisted self-committed vote regardless of
  `enable_elect`. Setting `XP_RAFT_ENABLE_ELECT=false` and restarting the current leader does not
  force step-down; move leadership to a stable `XP_RAFT_ENABLE_ELECT=true` voter via
  **Leader Election Handoff** first so the former leader transitions to follower at a higher term.
- Multi-node clusters must keep at least two stable `XP_RAFT_ENABLE_ELECT=true` voters, and
  single-node bootstrap clusters must stay enabled.
- Fail-closed env forwarding ensures an explicit `XP_RAFT_ENABLE_ELECT=""` fails startup instead
  of silently falling back to `true`.
