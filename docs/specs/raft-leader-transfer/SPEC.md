# Raft leader election handoff

## Context and Scope

- Context: XP needs an explicit way to move Raft leadership to a chosen voter without editing Raft
  files or forcing an uncontrolled election by stopping the current leader, plus a node-local way
  to prevent a designated voter from automatically campaigning for leadership while preserving its
  vote and traffic forwarding.
- In scope: a signed local election request, the matching `xp-ops xp transfer-leader` command, the
  node-local `XP_RAFT_ENABLE_ELECT` automatic election switch, and operator documentation.
- Out of scope: target-directed OpenRaft transfer (not provided by OpenRaft 0.9), Web actions,
  bulk election, election-timeout tuning, membership changes, permanent learners, and automatic
  retries.

## Terms and Interfaces

- **Leader Election Handoff**: a request that makes one current **Raft Voter** campaign
  immediately and waits until that voter reports itself as leader.
- **Automatic Election**: timeout-driven Raft campaigning started by a **Raft Voter** when it
  stops hearing from a leader; controlled node-locally via OpenRaft `Config::enable_elect`.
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
- XP MUST forward the value into OpenRaft `Config::enable_elect` without changing Raft protocol,
  schema, capability barriers, WAN election/heartbeat timeouts, or membership invariants.
- Setting `XP_RAFT_ENABLE_ELECT=false` MUST keep the node a full Raft voter (voting quorum, log
  replication, and traffic forwarding) while suppressing timeout-driven automatic elections.
- Setting `XP_RAFT_ENABLE_ELECT=false` does not alter initial `initialize()` bootstrap or force a
  current leader to step down on restart from a persisted self-committed vote; move leadership to a
  stable `XP_RAFT_ENABLE_ELECT=true` voter so the former leader transitions to follower at a higher
  term.
- Manual `Trigger::elect()` via `xp-ops xp transfer-leader` MUST continue to work on a voter with
  `XP_RAFT_ENABLE_ELECT=false`.
- Host-managed `/etc/xp/xp.env` regeneration and upgrade paths MUST preserve an existing
  `XP_RAFT_ENABLE_ELECT` entry without dropping it. Shipped Docker/Compose templates MUST default
  to `true` only when unset (`${XP_RAFT_ENABLE_ELECT-true}`), and `xp-ops container run` MUST
  forward `XP_RAFT_ENABLE_ELECT` verbatim so explicit empty, whitespace-padded, or invalid values
  fail startup.
- Operator documentation MUST state that multi-node clusters keep at least two stable
  `XP_RAFT_ENABLE_ELECT=true` voters and that single-node bootstrap clusters stay enabled.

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

## Related ADRs

- [ADR 0058: Automatic election](../../adr/0058-node-local-raft-automatic-election-switch.md)

## Visual Evidence

- None

## References

- `./IMPLEMENTATION.md`
- `./HISTORY.md`
