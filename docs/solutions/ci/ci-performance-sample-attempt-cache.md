# ci-performance: partial reruns invalidate a sample's warm measurement

## Symptoms

Pull-request run `47783388804` failed the `assert performance` job twice with different messages:

1. attempt 1: `expected one job matching 'sample-1 / warm / rust', got []`
2. attempt 2 (after `gh run rerun --failed`): `warm-1 critical path 309.0s exceeds 300s`

The second message looks like a warm-phase performance regression, but the branch changed only
Web and Markdown files.

## What the receipts show

Cache receipts uploaded by the same run, attempt 2:

| Phase / sample | Component      | `cache_hit` |
| -------------- | -------------- | ----------- |
| cold-1         | rust           | false       |
| warm-1         | rust           | false       |
| warm-1         | rust-clippy    | false       |
| warm-1         | rust-contracts | false       |
| warm-1         | docs           | false       |
| warm-1         | web            | false       |
| warm-1         | storybook      | false       |
| warm-1         | docker-smoke   | false       |
| warm-2         | rust           | true        |

All seven `warm-1` components missed, and the measured workload matches a cold phase (`rust` 209s
against 207-232s cold, `docker-smoke` 272s against 326-344s cold). Successful runs of the same
workflow measured warm critical paths of 129-185s against the 300s ceiling, so the 309s was a cold
build wearing the warm ceiling.

## Why it happened

`ci-performance-sample.yml` runs `cold` then `warm` from `ci.yml` with
`cache_namespace: perf-${{ github.run_id }}-${{ github.run_attempt }}-${{ inputs.sample }}`. The
attempt in the namespace is deliberate: a rerun must not reuse the previous attempt's cold cache,
or the cold phase would not measure a cold build.

`gh run rerun --failed` re-runs only the failed and skipped jobs. In this run the flaky
`sample-1 / cold / xp-proxy` job and the skipped `warm` phase were re-run under attempt 2, while the
other `sample-1 / cold` components kept their attempt-1 results. The warm phase of attempt 2 then
restored a namespace that only one cold component had written, so it restored nothing.

The jobs endpoint filters to the latest attempt, so every job in that list reports
`run_attempt: 2` — including `sample-1 / cold / rust`, which started at `08:48:04`, before
attempt 2 began at `09:17:58`. Each job's original start is the signal that separates the
attempts: the re-run `sample-1 / cold / xp-proxy` and `sample-1 / warm / rust` started at
`09:18:05` and `09:19:53`. The terminal `release-caches` job also deleted only 6 entries for
`perf-47783388804-2` instead of the three samples' worth of cold caches.

## Decision rule now used

- Cache receipts are compared before the wall-clock ceilings, so a phase that restored nothing
  reports `cache receipt mismatch ... cache_hit=false, expected true` instead of the longer duration
  it produced.
- A sample whose jobs started on both sides of the current attempt fails closed with
  `sample-N mixes workflow attempts around <start>` and the operator instruction: re-run the
  entire workflow, not its failed jobs.
- The ceilings themselves are unchanged. The workflow topology, cache boundaries and job set stay as
  they were, so `runner_total` and the critical-path definition are untouched.

## Related flake

The same run's first failure was a genuine flake in
`crates/xp-proxy/src/ss2022_tests.rs`: `reserved_port()` bound an ephemeral TCP port, then a UDP
socket on that port, then released both for the listener. An ephemeral TCP port is not private to
UDP, so the UDP bind could lose the race (`Os { code: 98, kind: AddrInUse }` at `128:70`). The
helper now retries the reservation until one port is free for both protocols.

## Where the change lives

- `.github/scripts/performance_assert.py` (`assert_single_sample_attempt`, receipt order)
- `.github/scripts/test-ci-performance.py` (policy tests for both rules)
- `crates/xp-proxy/src/ss2022_tests.rs` (`reserved_port`)
- `docs/specs/release-intent-governance/SPEC.md` (REQ-PERFORMANCE, acceptance criterion)
- `docs/ops/README.md` (operator rule for red performance runs)
