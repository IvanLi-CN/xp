# Raft leader election handoff history

## Lifecycle / Compatibility

- This is a new active topic. Raft membership invariants are unchanged; OpenRaft 0.10 adds
  Pre-Vote and transfer-leader RPCs while preserving 0.9-readable local snapshot metadata.
- A target must run a build with the signed `/_internal/raft/elect` route. Older targets fail
  closed instead of attempting a raw Raft edit.
- Node-local `XP_RAFT_ENABLE_ELECT` (`--raft-enable-elect <BOOL>`) controls **Automatic Election**
  via OpenRaft `Config::enable_elect`; the switch itself adds no membership or storage format
  change, while the OpenRaft 0.10 upgrade below changes protocol and storage behavior. Both shipped
  Compose templates default to `true` only when unset
  (`${XP_RAFT_ENABLE_ELECT-true}`), and `xp-ops container run` forwards the value verbatim so empty
  or whitespace-padded values fail startup.
- OpenRaft 0.10.2 is used with Pre-Vote enabled (`Config::enable_pre_vote = Some(true)`) for
  timeout-driven **Automatic Election**. The signed internal `POST /raft/pre-vote` route evaluates
  leader lease, quorum-ack lease, and last-log-id without persisting a vote or changing term, so a
  lagging or one-way-partitioned voter cannot inflate its term and disrupt a healthy leader. Manual
  handoff uses `Trigger::elect(false)` to skip Pre-Vote and still campaigns on a voter with
  `XP_RAFT_ENABLE_ELECT=false`.
- OpenRaft `Config::enable_leader_restore = Some(true)` (the 0.10 default) starts a higher-term
  election when a former leader restarts, independent of `enable_elect`; leadership still requires
  quorum approval. Setting `XP_RAFT_ENABLE_ELECT=false` and restarting the current leader does not
  force step-down; hand leadership to a stable `XP_RAFT_ENABLE_ELECT=true` voter first so the
  former leader's persisted vote becomes a follower vote at a higher term.
- Rolling upgrade compatibility: 0.10 peers send signed `/raft/pre-vote` and
  `/raft/transfer-leader` RPCs. A 0.9 peer lacking `/raft/pre-vote` answers an unsigned 404 and XP
  treats it as granting to keep a mixed cluster live, including the unsigned 404 from a 0.9 outer
  SPA fallback on the production Mesh/public and `CircuitOpen` direct-recovery paths; signed 404
  responses and transport failures are never grants. Full Pre-Vote protection requires every
  voter upgraded. Named-field JSON Vote, AppendEntries, and
  ForwardToLeader messages are cross-version compatible (new fields optional); serialized error
  bodies are not. XP keeps the chunked v1 snapshot and append wire through `openraft-legacy`, and
  rewrites the v1 `SnapshotMeta.snapshot_id` to the payload's derived `snapshot-{index}` identity
  so 0.9 receivers accept 0.10 leader snapshots. Local snapshot metadata persists the derived
  `snapshot_id` slot (including after `recover-single-node` rewrites `current_meta.json`) and
  named-field JSON Vote, Entry, membership, and snapshot payloads remain 0.9-readable, so binary
  rollback does not require restoring the Raft data directory.
- `/api/cluster/info` exposes `state`, `last_applied`, `last_log_index`, and
  `leaderless_for_secs` (null only for a leader; stale committed leader votes still report contact
  age). `xp-infra audit` fails persistent leaderless/stale-contact followers, older followers with
  empty `leader_api_base_url` and no additive `leaderless_for_secs`, and local apply-lag while
  keeping the existing `cluster_role` and `cluster_sync` checks.

## Replacements / Background

- OpenRaft 0.10 provides an internal removed-leader `TransferLeader` RPC, but XP's operator-facing
  handoff remains a local election trigger on the intended target followed by an observed leader
  metric check; the internal RPC is used only by OpenRaft's removed-leader step-down path.
- Stopping the current leader was rejected because it makes the next leader nondeterministic and
  can select a different voter.
- Persistent learner demotion and cluster-replicated leader priority controls were rejected in favor
  of node-local OpenRaft `Config::enable_elect`; see
  `docs/adr/0058-node-local-raft-automatic-election-switch.md`.

## Related Changes

- None.

## References

- `./SPEC.md`
- `./IMPLEMENTATION.md`
