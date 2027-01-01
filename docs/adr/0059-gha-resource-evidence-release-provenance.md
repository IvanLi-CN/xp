# Consume GitHub Actions resource-evidence artifacts directly in releases

Status: superseded by ADR 0062 (History Repository resource-evidence gate retired)

## Context

Under ADR 0026, release publication requires a schema `xp-history-throughput-v2` resource
attestation bound to the exact target SHA, workload-log digest, 300-second window, 128 MiB/no-swap
limits, and four 10x throughput gates. Previously, owners had to download the two-file artifact
from the `resource-evidence` workflow, wrap it in a manual single-parent commit, GPG-sign it with
a hardcoded owner GPG fingerprint, and pass `resource_evidence_ref` when dispatching `release.yml`.

That manual commit transport added friction and duplicated provenance already enforced by GitHub
Actions, while requiring a hardcoded GPG fingerprint inside `release.yml`.

## Decision

`release.yml` resolves, verifies, and extracts the GitHub Actions `resource-evidence` artifact
directly via `.github/scripts/release_resource_evidence.py`, removing `resource_evidence_ref`, the
manual GPG-signed evidence commit flow, and the hardcoded owner GPG fingerprint.

- Pin workflow provenance by exact path `.github/workflows/resource-evidence.yml`, never by display
  name alone.
- Require `status == "completed"`, `conclusion == "success"`, `head_branch == "main"`, and both
  `repository` and `head_repository` non-null dicts matching the current repository. Accept only
  `push` or owner `workflow_dispatch` runs (`actor` and `triggering_actor` both equal the repository
  owner) whose `head_sha` matches `RELEASE_HEAD_SHA`, with `target_sha == RELEASE_HEAD_SHA` also
  proved by the extracted JSON.
- Add an optional `resource_evidence_run_id` input (`required: false`). Leaving it blank resolves
  the newest qualifying run automatically; specifying it pins that exact run ID and fails closed on
  any mismatch without falling back to auto-discovery.
- Require an unexpired artifact named exactly `resource-evidence-<run_id>` with non-null
  `workflow_run` metadata bound to the run (`id`, `head_branch`, `head_sha`, `repository_id`, and
  `head_repository_id`), fail closed on empty or malformed `digest`, verify its declared `sha256`
  digest when present, record `evidence_artifact_digest_verified` and
  `evidence_artifact_digest_source` in `manifest.txt`, and strip `Authorization` headers across
  cross-origin artifact redirects. Paginate workflow-run and artifact listings fail-closed.
- Extract the zip in memory with strict safety checks: reject empty, corrupt, encrypted, or
  oversized archives; absolute paths, backslashes, `..`, and `.` segments; symlinks, directories,
  and non-regular files; duplicate entries; and missing or extra files. Require exactly
  `resource-evidence.json` and `resource-workload.log`.
- Validate the extracted files with `release_readiness.py` (`xp-history-throughput-v2`,
  `target_sha`, `candidate_target`, candidate digests, 300s / 128 MiB / 0 swap limits, all four 10x
  gates, and recomputed `log_sha`) before writing `.release-evidence/`.
- Retain `resource-evidence.json`, `resource-workload.log`, and `resource-evidence-manifest.txt`
  (recording workflow path, run ID/attempt/URL, event, branch, head/target SHA, actors, artifact ID/
  name/SHA256, and log SHA256) as GitHub Release assets; drop `resource-evidence-commit.txt`.
- Keep `release.yml` owner-triggered (`GITHUB_ACTOR` and `GITHUB_TRIGGERING_ACTOR` equal
  `GITHUB_REPOSITORY_OWNER`) with `actions: read`.

## Considered Options

- **Keep manual GPG-signed evidence commits**: rejected because the hardcoded owner GPG fingerprint
  coupled release automation to manual local signing and duplicated provenance that GitHub Actions
  already records per workflow path, run ID, actor, and artifact digest.
- **Match `resource-evidence` by display name or allow PR/branch runs**: rejected because workflow
  names are spoofable and non-`main` runs bypass the repository's protected branch boundary.
- **Synthesize evidence inside `release.yml`**: rejected because ADR 0026 separates measurement
  (`--features resource-fixture`) from artifact publication.

## Consequences

- Ordinary releases no longer need a manual evidence commit or extra `resource_evidence_ref` input;
  the `main` push run supplies evidence directly.
- Because `.github/workflows/resource-evidence.yml` pins `github.workflow_sha == TARGET_SHA`, a
  `workflow_dispatch` run on `main` can regenerate an expired artifact only while `target_sha` is
  still the tip of `main`; if `main` has moved on, release from a newer `main` commit instead.
- All ADR 0026 throughput, cgroup memory/swap, and log-digest invariants remain intact; only the
  evidence transport and provenance verification change.
- Because the change introducing this flow edits `.github/workflows/release.yml`, releasing that
  exact merge commit with `GITHUB_TOKEN` cannot create a tag (GitHub blocks default tokens without
  `workflow` scope from pushing tags on commits that touch workflow files). An owner must push the
  annotated tag manually with a `workflow`-scoped credential so the idempotent tag step reuses it,
  or cut the release from a subsequent commit.
