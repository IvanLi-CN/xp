# Raft leader election handoff implementation

> Current behavior is defined by `./SPEC.md`.

## Current Status

- Implementation: implemented for the local signed route, `xp-ops` command, and node-local
  `XP_RAFT_ENABLE_ELECT` switch.
- Lifecycle: active.
- Catalog note: requires the target to run this build or newer.

## Implementation Coverage

- `RaftFacade::elect` triggers a local OpenRaft election and waits for local leader metrics with a
  30-second bound.
- The signed internal route validates the sender identity, local voter membership, non-joint
  membership, no active membership operation, and applied log progress before election.
- `xp-ops xp transfer-leader` uses the target's local cluster CA identity and the signed internal
  route; it does not read an administrator token.
- `XP_RAFT_ENABLE_ELECT` (`--raft-enable-elect <BOOL>`, default `true`) is strictly parsed in
  `src/config.rs`, passed through `RaftRuntimeOptions` into OpenRaft `Config::enable_elect` in
  `src/raft/runtime.rs`, preserved in `/etc/xp/xp.env`, and forwarded verbatim by container
  runtime env (`xp-ops container run`) and shipped Docker Compose templates
  (`${XP_RAFT_ENABLE_ELECT-true}`).
- The operator-facing command, automatic election control, and failure boundaries are documented in
  `docs/ops/README.md`, `docs/ops/docker.md`, `docs/ops/env/xp.env.example`, `GLOSSARY.md`, and
  `docs/adr/0058-node-local-raft-automatic-election-switch.md`.

## Verification

- `cargo fmt --check`: passed
- `dprint check`: passed
- `python3 scripts/check-style-budget.py`: passed
- `cargo test --lib config::tests`: 29 passed, 0 failed (includes `ops::cloudflare*`)
- `cargo test --lib raft::runtime::tests`: 4 passed, 0 failed (10/10 runs with
  `start_paused = true`)
- `cargo test --lib ops::xp_env::tests`: 2 passed, 0 failed
- `cargo test --lib ops::deploy`: 33 passed, 0 failed
- `cargo test --lib ops::container::tests`: 28 passed, 0 failed
- `cargo test --lib reconcile::tests`: 21 passed, 0 failed
- `cargo clippy --lib --bin xp-ops -- -D warnings`: passed
- `cargo clippy` (`-- -D warnings`) on `raft_enable_elect_env`, `raft_replication_smoke`, and
  `forwarding_raft_facade_forwarding`: passed
- lib unit test filters ran against the single compiled `xp` lib test binary built by
  `cargo test --lib raft::runtime::tests --no-run` (plus 10 repeated `cargo test` runs for
  `raft::runtime::tests`)
- integration binaries (`raft_enable_elect_env`, `raft_replication_smoke`,
  `forwarding_raft_facade_forwarding`) require `web/dist` to run locally and run in CI
- manual signed-route invocation on a disposable multi-voter cluster is required before production
  use

## Remaining Gaps

- No integration test against a live multi-voter Raft cluster is recorded here. Current local
  verification covers the targeted unit suites and clippy checks above; the `web/dist`-dependent
  integration binaries are clippy-checked locally and execute in CI.
- Older targets without the route cannot be used; upgrade the target first.

## Related Changes

- None.

## References

- `./SPEC.md`
- `./HISTORY.md`
