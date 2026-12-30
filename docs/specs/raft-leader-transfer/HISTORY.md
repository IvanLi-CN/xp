# Raft leader election handoff history

## Lifecycle / Compatibility

- This is a new active topic. Existing Raft membership and snapshot formats are unchanged.
- A target must run a build with the signed `/_internal/raft/elect` route. Older targets fail
  closed instead of attempting a raw Raft edit.
- Node-local `XP_RAFT_ENABLE_ELECT` (`--raft-enable-elect <BOOL>`) controls **Automatic Election**
  via OpenRaft `Config::enable_elect` with no Raft protocol, schema, membership, or snapshot format
  changes. Both shipped Compose templates default to `true` only when unset
  (`${XP_RAFT_ENABLE_ELECT-true}`), and `xp-ops container run` forwards the value verbatim so empty
  or whitespace-padded values fail startup.
- OpenRaft `startup()` restores Leader from a persisted self-committed vote regardless of
  `enable_elect`. Setting `XP_RAFT_ENABLE_ELECT=false` and restarting the current leader does not
  force step-down; hand leadership to a stable `XP_RAFT_ENABLE_ELECT=true` voter first so the
  former leader transitions to follower at a higher term.

## Replacements / Background

- OpenRaft 0.9 does not expose a target-directed leadership-transfer API. The safe available
  primitive is a local election trigger on the intended target, followed by an observed leader
  metric check.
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
