#!/usr/bin/env python3
"""Deterministic tests for release intent and readiness contracts."""

from __future__ import annotations

import contextlib
import fnmatch
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import importlib.util
import io
import json
from pathlib import Path
import re
import stat
import sys
import tempfile
import threading
import unittest
from unittest import mock
from urllib import error
import warnings
import zipfile

sys.dont_write_bytecode = True


SCRIPT_DIR = Path(__file__).parent


def load(name: str):
    spec = importlib.util.spec_from_file_location(name, SCRIPT_DIR / f"{name}.py")
    if spec is None or spec.loader is None:
        raise RuntimeError(name)
    module = importlib.util.module_from_spec(spec)
    sys.modules[name] = module
    spec.loader.exec_module(module)
    return module


intent = load("release_intent")
readiness = load("release_readiness")
resource_evidence_resolver = load("release_resource_evidence")


def make_evidence_bundle(
    target_sha: str,
    *,
    metric_overrides: dict[str, int] | None = None,
    workload_results: dict[str, str | None] | None = None,
    extra_log_tail: str = "",
    **evidence_overrides,
) -> tuple[bytes, bytes, dict]:
    metrics = {
        "max_read_bytes": 1,
        "max_cycle_read_bytes": 1,
        "max_rss_delta": 1,
        "peak_pss_kib": 1,
        "memory_limit_bytes": 134217728,
        "swap_limit_bytes": 0,
        "backlog_segments": 20000,
        "backlog_bytes": 134217728,
        "sample_window_seconds": 303,
        "generated_segments": 12,
        "generated_bytes": 58258,
        "peak_generated_segments": 12,
        "peak_generated_bytes": 58258,
        "acknowledged_segments": 15300,
        "acknowledged_bytes": 51237772,
        "applied_segments": 15348,
        "applied_bytes": 51398620,
    }
    if metric_overrides:
        metrics.update(metric_overrides)
    results = {
        "xp_source_delivery_journal_memory_e2e": "ok",
        "xp_repository_summary_memory_e2e": "ok",
    }
    if workload_results:
        results.update(workload_results)
    metric_tokens = " ".join(f"{key}={value}" for key, value in metrics.items())
    log_lines = [f"source_journal_resource {metric_tokens}"]
    for workload, status in results.items():
        if status is not None:
            log_lines.append(f"test {workload} ... {status}")
    log_lines.append("test result: ok")
    log_text = "\n".join(log_lines) + "\n" + extra_log_tail
    log_bytes = log_text.encode("utf-8")
    evidence = {
        "schema": readiness.RESOURCE_EVIDENCE_SCHEMA,
        "target_sha": target_sha,
        "candidate_target": "x86_64-unknown-linux-musl",
        "candidate_digests": {"xp": "3" * 64, "xp-ops": "4" * 64},
        "log_sha": hashlib.sha256(log_bytes).hexdigest(),
        "window_seconds": 300,
        "memory_limit_mib": 128,
        "swap_limit_mib": 0,
        **metrics,
        "source_ack_meets_ten_x_segments": True,
        "source_ack_meets_ten_x_bytes": True,
        "repository_apply_meets_ten_x_segments": True,
        "repository_apply_meets_ten_x_bytes": True,
    }
    evidence.update(evidence_overrides)
    evidence_bytes = (json.dumps(evidence, indent=2, sort_keys=True) + "\n").encode("utf-8")
    return evidence_bytes, log_bytes, evidence


class ReleaseIntentTests(unittest.TestCase):
    def test_pagination_requires_link_for_full_page(self) -> None:
        class FakeApi(intent.GitHubApi):
            def __init__(self, responses):
                super().__init__("https://example.invalid", "token")
                self.responses = iter(responses)

            def get_json_with_headers(self, path):
                return next(self.responses)

        full_page = [{"id": number} for number in range(100)]
        with self.assertRaises(intent.IntentError):
            FakeApi([(full_page, {})]).get_pages("/events")

        paged = FakeApi(
            [
                (full_page, {"link": '<https://example.invalid/events?page=2>; rel="next"'}),
                ([{"id": 100}], {"link": '<https://example.invalid/events?page=2>; rel="last"'}),
            ]
        )
        self.assertEqual(len(paged.get_pages("/events")), 101)

    def test_labels_are_replayed_only_until_merge_event(self) -> None:
        events = [
            {"id": 1, "event": "labeled", "label": {"name": "type:minor"}},
            {"id": 2, "event": "labeled", "label": {"name": "channel:stable"}},
            {"id": 3, "event": "merged"},
            {"id": 4, "event": "unlabeled", "label": {"name": "type:minor"}},
            {"id": 5, "event": "labeled", "label": {"name": "type:major"}},
        ]
        labels = intent.labels_at_merge(events, "a" * 40)
        self.assertEqual(labels, {"type:minor", "channel:stable"})
        self.assertEqual(intent.validate_labels(labels)[:3], ("minor", "stable", True))

    def test_closed_merge_event_is_supported_when_merged_event_is_absent(self) -> None:
        events = [
            {"id": 1, "event": "labeled", "label": {"name": "type:patch"}},
            {"id": 2, "event": "labeled", "label": {"name": "channel:prerelease"}},
            {"id": 3, "event": "closed", "commit_id": "a" * 40},
        ]
        self.assertEqual(intent.labels_at_merge(events, "a" * 40), {"type:patch", "channel:prerelease"})

    def test_event_history_does_not_require_pull_request_open_event(self) -> None:
        pull_request = intent.PullRequest(
            number=1,
            url="",
            merge_commit_sha="a" * 40,
            created_at="2026-08-01T00:00:00Z",
            merged_at="2026-08-02T00:00:00Z",
            base_ref="main",
        )
        intent.verify_event_history(
            [{"id": 1, "event": "merged", "created_at": "2026-08-02T00:00:00Z"}],
            pull_request,
        )

    def test_event_history_requires_timestamps_and_merge_event(self) -> None:
        pull_request = intent.PullRequest(
            number=1,
            url="",
            merge_commit_sha="a" * 40,
            created_at="2026-08-01T00:00:00Z",
            merged_at="2026-08-02T00:00:00Z",
            base_ref="main",
        )
        with self.assertRaises(intent.IntentError):
            intent.verify_event_history([{"id": 1, "event": "labeled"}], pull_request)
        with self.assertRaises(intent.IntentError):
            intent.verify_event_history(
                [{"id": 1, "event": "closed", "created_at": "2026-08-02T00:00:00Z"}],
                pull_request,
            )

    def test_duplicate_and_unknown_labels_fail_closed(self) -> None:
        with self.assertRaises(intent.IntentError):
            intent.validate_labels({"type:minor", "type:patch", "channel:stable"})
        with self.assertRaises(intent.IntentError):
            intent.validate_labels({"type:minor", "channel:unknown"})

    def test_manual_version_and_reason_are_strict(self) -> None:
        intent.validate_manual_inputs("minor", "stable", "3.33.0", "owner approved correction")
        with self.assertRaises(intent.IntentError):
            intent.validate_manual_inputs("minor", "stable", "3.33.1", "bad\nreason")
        with self.assertRaises(intent.IntentError):
            intent.validate_manual_inputs("minor", "stable", "3.33.0-rc.1", "bad channel")


class ReadinessTests(unittest.TestCase):
    def test_exact_sha_success_is_ready(self) -> None:
        sha = "b" * 40
        payload = {"workflow_runs": [
            {"id": 1, "name": "ci", "head_sha": sha, "event": "push", "head_branch": "main", "status": "completed", "conclusion": "success"},
            {"id": 2, "name": "fixture-policy", "head_sha": sha, "event": "push", "head_branch": "main", "status": "completed", "conclusion": "success"},
            {"id": 3, "name": "xp-proxy-perf", "head_sha": sha, "event": "push", "head_branch": "main", "status": "completed", "conclusion": "success"},
        ]}
        self.assertEqual(readiness.evaluate(payload, sha), ("ready", "all_required_workflows_success"))

    def test_resource_evidence_is_bound_to_target_sha(self) -> None:
        sha = "1" * 40
        _, log_bytes, valid = make_evidence_bundle(sha)
        detail = readiness.validate_resource_evidence(json.dumps(valid), sha)
        self.assertIn("resource_evidence_verified", detail)

        invalid = dict(valid, target_sha="3" * 40)
        with self.assertRaises(readiness.ReadinessError):
            readiness.validate_resource_evidence(json.dumps(invalid), sha)

        with tempfile.TemporaryDirectory() as directory:
            evidence_path = Path(directory) / "evidence.json"
            log_path = Path(directory) / "workload.log"
            log_path.write_bytes(log_bytes)
            evidence_path.write_text(json.dumps(valid), encoding="utf-8")
            self.assertIn(
                "resource_evidence_verified",
                readiness.validate_resource_evidence_files(evidence_path, log_path, sha),
            )
            tampered = dict(valid, acknowledged_segments=1)
            evidence_path.write_text(json.dumps(tampered), encoding="utf-8")
            with self.assertRaises(readiness.ReadinessError):
                readiness.validate_resource_evidence_files(evidence_path, log_path, sha)

            for workload in (
                "xp_source_delivery_journal_memory_e2e",
                "xp_repository_summary_memory_e2e",
            ):
                for result in ("FAILED", "ignored", "missing"):
                    with self.subTest(workload=workload, result=result):
                        status = None if result == "missing" else result
                        ev_b, log_b, _ = make_evidence_bundle(
                            sha, workload_results={workload: status}
                        )
                        log_path.write_bytes(log_b)
                        evidence_path.write_bytes(ev_b)
                        with self.assertRaises(readiness.ReadinessError):
                            readiness.validate_resource_evidence_files(
                                evidence_path, log_path, sha
                            )

            ev_b, log_b, _ = make_evidence_bundle(sha, extra_log_tail="test result: FAILED\n")
            log_path.write_bytes(log_b)
            evidence_path.write_bytes(ev_b)
            with self.assertRaises(readiness.ReadinessError):
                readiness.validate_resource_evidence_files(evidence_path, log_path, sha)

    def test_readiness_names_workflows_not_required_checks(self) -> None:
        # Readiness filters GitHub workflow runs by the workflow `name:` field. `xp-proxy-perf`
        # publishes the check `xp-proxy-perf-gate`, which only runs on pull requests, so a
        # regression that swapped one for the other would never match a push run.
        sha = "a" * 40
        workflow_name = "xp-proxy-perf"
        check_name = "xp-proxy-perf-gate"
        self.assertIn(workflow_name, readiness.REQUIRED_WORKFLOWS)
        self.assertNotIn(check_name, readiness.REQUIRED_WORKFLOWS)
        payload = {"workflow_runs": [
            {"id": 1, "name": workflow_name, "head_sha": sha, "event": "push",
             "head_branch": "main", "status": "completed", "conclusion": "success"},
        ]}
        self.assertEqual(readiness.evaluate(payload, sha), ("pending", "ci:missing; fixture-policy:missing; xp-proxy-perf:completed/success:1"))
        payload["workflow_runs"][0]["name"] = check_name
        status, detail = readiness.evaluate(payload, sha)
        self.assertEqual(status, "pending")
        self.assertIn("xp-proxy-perf:missing", detail)

    def test_missing_and_failed_runs_are_distinguished(self) -> None:
        sha = "c" * 40
        payload = {"workflow_runs": [
            {"id": 1, "name": "ci", "head_sha": sha, "event": "push", "status": "completed", "conclusion": "success"},
            {"id": 2, "name": "fixture-policy", "head_sha": sha, "event": "push", "head_branch": "main", "status": "completed", "conclusion": "failure"},
        ]}
        status, detail = readiness.evaluate(payload, sha)
        self.assertEqual(status, "failed")
        self.assertIn("fixture-policy:completed/failure:2", detail)

        pending, pending_detail = readiness.evaluate({"workflow_runs": []}, sha)
        self.assertEqual(pending, "pending")
        self.assertIn("xp-proxy-perf", pending_detail)

    def test_wrong_sha_or_event_does_not_satisfy_gate(self) -> None:
        sha = "d" * 40
        payload = {"workflow_runs": [
            {"id": 1, "name": "ci", "head_sha": sha, "event": "pull_request", "status": "completed", "conclusion": "success"},
        ]}
        status, _ = readiness.evaluate(payload, sha)
        self.assertEqual(status, "pending")

    def test_missing_main_branch_is_not_accepted(self) -> None:
        sha = "e" * 40
        payload = {
            "workflow_runs": [
                {"id": 1, "name": name, "head_sha": sha, "event": "push",
                 "status": "completed", "conclusion": "success"}
                for name in readiness.REQUIRED_WORKFLOWS
            ]
        }
        status, detail = readiness.evaluate(payload, sha)
        self.assertEqual(status, "pending")
        self.assertIn("ci:missing", detail)

    def test_readiness_diagnostics_include_every_workflow(self) -> None:
        sha = "f" * 40
        payload = {
            "workflow_runs": [
                {"id": 1, "name": "ci", "head_sha": sha, "event": "push",
                 "head_branch": "main", "status": "completed", "conclusion": "failure"},
            ]
        }
        status, detail = readiness.evaluate(payload, sha)
        self.assertEqual(status, "failed")
        self.assertIn("ci:completed/failure:1", detail)
        self.assertIn("fixture-policy:missing", detail)
        self.assertIn("xp-proxy-perf:missing", detail)


def make_zip(
    entries: list[tuple[str, bytes, int]],
    *,
    allow_duplicate_warning: bool = False,
) -> bytes:
    buf = io.BytesIO()
    with warnings.catch_warnings():
        if allow_duplicate_warning:
            warnings.simplefilter("ignore", UserWarning)
        with zipfile.ZipFile(buf, "w", compression=zipfile.ZIP_DEFLATED) as zf:
            for name, data, unix_mode in entries:
                info = zipfile.ZipInfo(name)
                info.external_attr = unix_mode << 16
                zf.writestr(info, data)
    return buf.getvalue()


def make_run(
    run_id: int,
    head_sha: str,
    *,
    event: str = "push",
    path: str = ".github/workflows/resource-evidence.yml",
    status: str = "completed",
    conclusion: str = "success",
    head_branch: str = "main",
    actor: str = "example-owner",
    triggering_actor: str | None = "example-owner",
    repo: str = "example-owner/example-repo",
    head_repo: str = "example-owner/example-repo",
    repo_id: int = 1001,
    head_repo_id: int = 1001,
    created_at: str = "2026-12-30T08:00:00Z",
    run_attempt: int = 1,
) -> dict:
    run = {
        "id": run_id,
        "name": "resource-evidence",
        "path": path,
        "event": event,
        "status": status,
        "conclusion": conclusion,
        "head_branch": head_branch,
        "head_sha": head_sha,
        "run_attempt": run_attempt,
        "created_at": created_at,
        "html_url": f"https://example.invalid/{repo}/actions/runs/{run_id}",
        "repository": {"id": repo_id, "full_name": repo},
        "head_repository": {"id": head_repo_id, "full_name": head_repo},
        "actor": {"login": actor},
    }
    if triggering_actor is not None:
        run["triggering_actor"] = {"login": triggering_actor}
    return run


def make_artifact(
    run_id: int,
    artifact_id: int,
    head_sha: str,
    zip_bytes: bytes,
    *,
    expired: bool = False,
    name: str | None = None,
    digest: str | int | None = "auto",
    created_at: str = "2026-12-30T08:20:00Z",
    repo_id: int = 1001,
    head_repo_id: int = 1001,
    head_branch: str = "main",
) -> dict:
    artifact = {
        "id": artifact_id,
        "name": f"resource-evidence-{run_id}" if name is None else name,
        "expired": expired,
        "created_at": created_at,
        "workflow_run": {
            "id": run_id,
            "head_branch": head_branch,
            "head_sha": head_sha,
            "repository_id": repo_id,
            "head_repository_id": head_repo_id,
        },
    }
    if digest == "auto":
        artifact["digest"] = f"sha256:{hashlib.sha256(zip_bytes).hexdigest()}"
    elif digest is not None:
        artifact["digest"] = digest
    return artifact


class FakeEvidenceApi(resource_evidence_resolver.GitHubEvidenceApi):
    def __init__(self, json_map: dict, bytes_map: dict[str, bytes] | None = None):
        super().__init__("https://api.example.invalid", "token")
        self.json_map = json_map
        self.bytes_map = bytes_map or {}
        self.calls: list[str] = []

    def get_json_with_headers(self, path: str) -> tuple[object, dict[str, str]]:
        self.calls.append(f"JSON:{path}")
        if path not in self.json_map:
            raise resource_evidence_resolver.EvidenceError(f"unexpected_get_json:{path}")
        entry = self.json_map[path]
        if isinstance(entry, tuple) and len(entry) == 2 and isinstance(entry[1], dict):
            return entry[0], {str(k).lower(): str(v) for k, v in entry[1].items()}
        return entry, {}

    def download_bytes(
        self,
        path: str,
        *,
        max_bytes: int = resource_evidence_resolver.MAX_ZIP_BYTES,
    ) -> bytes:
        self.calls.append(f"BYTES:{path}")
        if path not in self.bytes_map:
            raise resource_evidence_resolver.EvidenceError(f"unexpected_download:{path}")
        data = self.bytes_map[path]
        if len(data) > max_bytes:
            raise resource_evidence_resolver.EvidenceError("resource_evidence_zip_too_large")
        return data


class ResourceEvidenceResolverTests(unittest.TestCase):
    REPO = "example-owner/example-repo"
    OWNER = "example-owner"

    def _bundle_zip(
        self,
        target_sha: str,
        *,
        metric_overrides: dict[str, int] | None = None,
        **evidence_overrides,
    ) -> tuple[bytes, bytes, bytes]:
        ev, log, _ = make_evidence_bundle(
            target_sha,
            metric_overrides=metric_overrides,
            **evidence_overrides,
        )
        archive = make_zip(
            [
                ("resource-evidence.json", ev, 0o100644),
                ("resource-workload.log", log, 0o100644),
            ]
        )
        return archive, ev, log

    def _runs_url(self, event: str, sha: str, page: int = 1) -> str:
        return (
            f"/repos/{self.REPO}/actions/workflows/resource-evidence.yml/runs"
            f"?branch=main&event={event}&head_sha={sha}&per_page=100&page={page}"
        )

    def _artifacts_url(self, run_id: int, page: int = 1) -> str:
        return f"/repos/{self.REPO}/actions/runs/{run_id}/artifacts?per_page=100&page={page}"

    def test_push_run_on_main_resolves_and_writes_outputs(self) -> None:
        sha = "a" * 40
        zip_bytes, ev_bytes, log_bytes = self._bundle_zip(sha)
        run = make_run(101, sha, event="push")
        artifact = make_artifact(101, 201, sha, zip_bytes)
        api = FakeEvidenceApi(
            {
                self._runs_url("push", sha): {"workflow_runs": [run]},
                self._runs_url("workflow_dispatch", sha): {"workflow_runs": []},
                self._artifacts_url(101): {"artifacts": [artifact]},
            },
            {f"/repos/{self.REPO}/actions/artifacts/201/zip": zip_bytes},
        )
        resolved = resource_evidence_resolver.resolve_resource_evidence(
            api,
            repository=self.REPO,
            owner=self.OWNER,
            target_sha=sha,
        )
        self.assertEqual(resolved.selection_mode, "auto")
        self.assertEqual(resolved.run_id, 101)
        self.assertEqual(resolved.artifact_id, 201)
        self.assertEqual(resolved.event, "push")
        self.assertTrue(resolved.artifact_digest_verified)
        with tempfile.TemporaryDirectory() as tmp:
            out_dir = Path(tmp) / "out"
            summary = Path(tmp) / "summary.md"
            resource_evidence_resolver.write_evidence_outputs(resolved, out_dir, summary)
            self.assertEqual((out_dir / "evidence.json").read_bytes(), ev_bytes)
            self.assertEqual((out_dir / "workload.log").read_bytes(), log_bytes)
            manifest = (out_dir / "manifest.txt").read_text(encoding="utf-8")
            self.assertIn(
                "evidence_workflow_path=.github/workflows/resource-evidence.yml\n",
                manifest,
            )
            self.assertIn("evidence_run_id=101\n", manifest)
            self.assertIn("evidence_artifact_id=201\n", manifest)
            self.assertIn("evidence_artifact_name=resource-evidence-101\n", manifest)
            self.assertIn("evidence_artifact_digest_verified=true\n", manifest)
            self.assertIn("evidence_artifact_digest_source=github_declared\n", manifest)
            self.assertIn("evidence_event=push\n", manifest)
            self.assertIn(f"evidence_head_sha={sha}\n", manifest)
            self.assertIn(f"evidence_target_sha={sha}\n", manifest)
            summary_text = summary.read_text(encoding="utf-8")
            self.assertIn("### Resource evidence provenance", summary_text)
            self.assertIn("evidence_artifact_digest_source: github_declared", summary_text)

    def test_owner_dispatch_run_on_main_matches_head_and_rejects_drift(self) -> None:
        target = "b" * 40
        other_tip = "c" * 40
        match_zip, _, _ = self._bundle_zip(target)
        match_run = make_run(301, target, event="workflow_dispatch")
        api = FakeEvidenceApi(
            {
                self._runs_url("push", target): {"workflow_runs": []},
                self._runs_url("workflow_dispatch", target): {"workflow_runs": [match_run]},
                self._artifacts_url(301): {
                    "artifacts": [make_artifact(301, 401, target, match_zip)]
                },
            },
            {f"/repos/{self.REPO}/actions/artifacts/401/zip": match_zip},
        )
        resolved = resource_evidence_resolver.resolve_resource_evidence(
            api,
            repository=self.REPO,
            owner=self.OWNER,
            target_sha=target,
        )
        self.assertEqual(resolved.run_id, 301)
        self.assertEqual(resolved.event, "workflow_dispatch")
        self.assertEqual(resolved.head_sha, target)
        self.assertEqual(resolved.target_sha, target)

        drifted = make_run(302, other_tip, event="workflow_dispatch")
        ok, reason = resource_evidence_resolver.validate_run_provenance(
            drifted,
            repository=self.REPO,
            owner=self.OWNER,
            target_sha=target,
        )
        self.assertFalse(ok)
        self.assertIn("dispatch_sha_mismatch", reason)

    def test_selects_newest_run_and_newest_artifact_on_rerun(self) -> None:
        sha = "e" * 40
        old_zip, _, _ = self._bundle_zip(sha)
        new_zip, _, _ = self._bundle_zip(sha, metric_overrides={"max_rss_delta": 2})
        old_run = make_run(500, sha, created_at="2026-12-30T07:00:00Z")
        new_run = make_run(501, sha, created_at="2026-12-30T08:00:00Z", run_attempt=2)
        api = FakeEvidenceApi(
            {
                self._runs_url("push", sha): {"workflow_runs": [old_run, new_run]},
                self._runs_url("workflow_dispatch", sha): {"workflow_runs": []},
                self._artifacts_url(501): {
                    "artifacts": [
                        make_artifact(
                            501, 600, sha, old_zip, expired=True, created_at="2026-12-30T08:05:00Z"
                        ),
                        make_artifact(
                            501, 601, sha, new_zip, expired=False, created_at="2026-12-30T08:30:00Z"
                        ),
                    ]
                },
            },
            {f"/repos/{self.REPO}/actions/artifacts/601/zip": new_zip},
        )
        resolved = resource_evidence_resolver.resolve_resource_evidence(
            api,
            repository=self.REPO,
            owner=self.OWNER,
            target_sha=sha,
        )
        self.assertEqual(resolved.run_id, 501)
        self.assertEqual(resolved.run_attempt, 2)
        self.assertEqual(resolved.artifact_id, 601)

    def test_rejects_invalid_run_provenance_variants(self) -> None:
        sha = "1" * 40
        other_sha = "2" * 40
        missing_repo = make_run(1, sha)
        del missing_repo["repository"]
        null_repo = make_run(1, sha)
        null_repo["repository"] = None
        empty_repo = make_run(1, sha, repo="")
        missing_head_repo = make_run(1, sha)
        del missing_head_repo["head_repository"]
        null_head_repo = make_run(1, sha)
        null_head_repo["head_repository"] = None
        empty_head_repo = make_run(1, sha, head_repo="")
        mismatched_repo_id = make_run(1, sha, repo_id=1001, head_repo_id=2002)

        cases = [
            (
                "wrong_path",
                make_run(1, sha, path=".github/workflows/fake.yml"),
                "workflow_path_mismatch",
            ),
            ("pull_request", make_run(1, sha, event="pull_request"), "event_not_allowed"),
            ("non_main_branch", make_run(1, sha, head_branch="feat/test"), "branch_mismatch"),
            ("wrong_repo", make_run(1, sha, repo="evil/repo"), "repository_mismatch"),
            ("missing_repo", missing_repo, "repository_mismatch"),
            ("null_repo", null_repo, "repository_mismatch"),
            ("empty_repo", empty_repo, "repository_mismatch"),
            ("fork_head_repo", make_run(1, sha, head_repo="fork/repo"), "head_repository_mismatch"),
            ("missing_head_repo", missing_head_repo, "head_repository_mismatch"),
            ("null_head_repo", null_head_repo, "head_repository_mismatch"),
            ("empty_head_repo", empty_head_repo, "head_repository_mismatch"),
            ("mismatched_repo_id", mismatched_repo_id, "head_repository_mismatch"),
            (
                "in_progress",
                make_run(1, sha, status="in_progress", conclusion=""),
                "run_not_completed",
            ),
            ("failure", make_run(1, sha, conclusion="failure"), "run_not_successful"),
            ("cancelled", make_run(1, sha, conclusion="cancelled"), "run_not_successful"),
            (
                "non_owner_actor",
                make_run(1, sha, event="workflow_dispatch", actor="stranger"),
                "dispatch_actor_not_owner",
            ),
            (
                "non_owner_trigger",
                make_run(1, sha, event="workflow_dispatch", triggering_actor="stranger"),
                "dispatch_triggering_actor_not_owner",
            ),
            (
                "missing_trigger",
                make_run(1, sha, event="workflow_dispatch", triggering_actor=None),
                "dispatch_triggering_actor_not_owner",
            ),
            (
                "dispatch_wrong_sha",
                make_run(1, other_sha, event="workflow_dispatch"),
                "dispatch_sha_mismatch",
            ),
            ("push_wrong_sha", make_run(1, other_sha, event="push"), "push_sha_mismatch"),
        ]
        for label, run, expected in cases:
            with self.subTest(case=label):
                ok, reason = resource_evidence_resolver.validate_run_provenance(
                    run,
                    repository=self.REPO,
                    owner=self.OWNER,
                    target_sha=sha,
                )
                self.assertFalse(ok)
                self.assertIn(expected, reason)

    def test_explicit_run_id_pins_and_fails_closed_without_fallback(self) -> None:
        sha = "3" * 40
        other_sha = "4" * 40
        zip_bytes, _, _ = self._bundle_zip(sha)
        other_zip, _, _ = self._bundle_zip(other_sha)
        good_run = make_run(700, sha, event="push")
        api = FakeEvidenceApi(
            {
                f"/repos/{self.REPO}/actions/runs/700": good_run,
                self._artifacts_url(700): {
                    "artifacts": [make_artifact(700, 800, sha, zip_bytes)]
                },
            },
            {f"/repos/{self.REPO}/actions/artifacts/800/zip": zip_bytes},
        )
        resolved = resource_evidence_resolver.resolve_resource_evidence(
            api,
            repository=self.REPO,
            owner=self.OWNER,
            target_sha=sha,
            run_id="700",
        )
        self.assertEqual(resolved.selection_mode, "explicit_run_id")
        self.assertEqual(resolved.run_id, 700)

        for bad_id in ("0", "abc", " 700 ", "-1", "01"):
            with self.subTest(bad_id=bad_id):
                with self.assertRaisesRegex(
                    resource_evidence_resolver.EvidenceError, "resource_evidence_run_id_invalid"
                ):
                    resource_evidence_resolver.resolve_resource_evidence(
                        api,
                        repository=self.REPO,
                        owner=self.OWNER,
                        target_sha=sha,
                        run_id=bad_id,
                    )

        bad_runs = [
            ("api_run_id_mismatch", make_run(799, sha, event="push"), "run_id_mismatch"),
            (
                "wrong_path",
                make_run(701, sha, path=".github/workflows/other.yml"),
                "workflow_path_mismatch",
            ),
            ("wrong_branch", make_run(701, sha, head_branch="topic"), "branch_mismatch"),
            ("pending", make_run(701, sha, status="queued", conclusion=""), "run_not_completed"),
            (
                "non_owner_dispatch",
                make_run(701, sha, event="workflow_dispatch", actor="other"),
                "dispatch_actor_not_owner",
            ),
            (
                "dispatch_sha_mismatch",
                make_run(701, other_sha, event="workflow_dispatch"),
                "dispatch_sha_mismatch",
            ),
            ("push_sha_mismatch", make_run(701, other_sha, event="push"), "push_sha_mismatch"),
        ]
        for label, bad_run, expected in bad_runs:
            with self.subTest(bad_run=label):
                fail_api = FakeEvidenceApi({f"/repos/{self.REPO}/actions/runs/701": bad_run})
                with self.assertRaisesRegex(resource_evidence_resolver.EvidenceError, expected):
                    resource_evidence_resolver.resolve_resource_evidence(
                        fail_api,
                        repository=self.REPO,
                        owner=self.OWNER,
                        target_sha=sha,
                        run_id="701",
                    )
                self.assertEqual(fail_api.calls, [f"JSON:/repos/{self.REPO}/actions/runs/701"])

        for label, artifacts, expected in [
            ("expired", [make_artifact(702, 802, sha, zip_bytes, expired=True)], "expired"),
            ("missing", [], "missing"),
        ]:
            with self.subTest(pinned_artifact=label):
                pin_api = FakeEvidenceApi(
                    {
                        f"/repos/{self.REPO}/actions/runs/702": make_run(702, sha, event="push"),
                        self._artifacts_url(702): {"artifacts": artifacts},
                    }
                )
                with self.assertRaisesRegex(resource_evidence_resolver.EvidenceError, expected):
                    resource_evidence_resolver.resolve_resource_evidence(
                        pin_api,
                        repository=self.REPO,
                        owner=self.OWNER,
                        target_sha=sha,
                        run_id="702",
                    )
                self.assertEqual(
                    pin_api.calls,
                    [
                        f"JSON:/repos/{self.REPO}/actions/runs/702",
                        f"JSON:{self._artifacts_url(702)}",
                    ],
                )

        mismatch_dispatch = make_run(703, sha, event="workflow_dispatch")
        mismatch_api = FakeEvidenceApi(
            {
                f"/repos/{self.REPO}/actions/runs/703": mismatch_dispatch,
                self._artifacts_url(703): {
                    "artifacts": [make_artifact(703, 803, sha, other_zip)]
                },
            },
            {f"/repos/{self.REPO}/actions/artifacts/803/zip": other_zip},
        )
        with self.assertRaisesRegex(
            resource_evidence_resolver.EvidenceError, "resource_evidence_sha_mismatch"
        ):
            resource_evidence_resolver.resolve_resource_evidence(
                mismatch_api,
                repository=self.REPO,
                owner=self.OWNER,
                target_sha=sha,
                run_id="703",
            )

    def test_artifact_selection_and_digest_validation(self) -> None:
        sha = "5" * 40
        zip_bytes, _, _ = self._bundle_zip(sha)
        with self.assertRaisesRegex(
            resource_evidence_resolver.EvidenceError, "resource_evidence_artifact_missing"
        ):
            resource_evidence_resolver.select_artifact({"artifacts": []}, 10, sha)
        with self.assertRaisesRegex(
            resource_evidence_resolver.EvidenceError, "resource_evidence_artifact_missing"
        ):
            resource_evidence_resolver.select_artifact(
                {"artifacts": [make_artifact(10, 20, sha, zip_bytes, name="wrong-name")]},
                10,
                sha,
            )
        with self.assertRaisesRegex(
            resource_evidence_resolver.EvidenceError, "resource_evidence_artifact_expired"
        ):
            resource_evidence_resolver.select_artifact(
                {"artifacts": [make_artifact(10, 20, sha, zip_bytes, expired=True)]},
                10,
                sha,
            )

        missing_wf_run = make_artifact(10, 20, sha, zip_bytes)
        del missing_wf_run["workflow_run"]
        null_wf_run = make_artifact(10, 20, sha, zip_bytes)
        null_wf_run["workflow_run"] = None
        missing_branch = make_artifact(10, 20, sha, zip_bytes)
        del missing_branch["workflow_run"]["head_branch"]
        missing_sha = make_artifact(10, 20, sha, zip_bytes)
        del missing_sha["workflow_run"]["head_sha"]
        missing_repo_id = make_artifact(10, 20, sha, zip_bytes)
        del missing_repo_id["workflow_run"]["repository_id"]
        missing_head_repo_id = make_artifact(10, 20, sha, zip_bytes)
        del missing_head_repo_id["workflow_run"]["head_repository_id"]
        wrong_run_id = make_artifact(10, 20, sha, zip_bytes)
        wrong_run_id["workflow_run"]["id"] = 99
        fork_artifact = make_artifact(10, 20, sha, zip_bytes, repo_id=1001, head_repo_id=2002)

        for label, bad_art, expected in [
            ("missing_workflow_run", missing_wf_run, "workflow_run_missing"),
            ("null_workflow_run", null_wf_run, "workflow_run_missing"),
            ("missing_branch", missing_branch, "branch_mismatch"),
            ("missing_sha", missing_sha, "sha_mismatch"),
            ("missing_repo_id", missing_repo_id, "repository_missing"),
            ("missing_head_repo_id", missing_head_repo_id, "repository_missing"),
            ("wrong_run_id", wrong_run_id, "run_mismatch"),
            ("fork_artifact", fork_artifact, "fork_mismatch"),
        ]:
            with self.subTest(artifact_case=label):
                with self.assertRaisesRegex(resource_evidence_resolver.EvidenceError, expected):
                    resource_evidence_resolver.select_artifact(
                        {"artifacts": [bad_art]}, 10, sha, expected_repo_id=1001
                    )

        with self.assertRaisesRegex(
            resource_evidence_resolver.EvidenceError, "resource_evidence_artifact_repository_mismatch"
        ):
            resource_evidence_resolver.select_artifact(
                {"artifacts": [make_artifact(10, 20, sha, zip_bytes, repo_id=2002, head_repo_id=2002)]},
                10,
                sha,
                expected_repo_id=1001,
            )

        valid = make_artifact(10, 20, sha, zip_bytes)
        self.assertEqual(
            resource_evidence_resolver.verify_artifact_digest(valid, zip_bytes),
            (hashlib.sha256(zip_bytes).hexdigest(), True),
        )
        undigested = make_artifact(10, 20, sha, zip_bytes, digest=None)
        self.assertEqual(
            resource_evidence_resolver.verify_artifact_digest(undigested, zip_bytes),
            (hashlib.sha256(zip_bytes).hexdigest(), False),
        )
        for label, bad_digest, expected in [
            ("empty", "", "digest_invalid"),
            ("non_string", 123, "digest_invalid"),
            ("malformed", "md5:abc", "digest_invalid"),
            ("mismatch", f"sha256:{'0' * 64}", "digest_mismatch"),
        ]:
            with self.subTest(digest_case=label):
                art = make_artifact(10, 20, sha, zip_bytes, digest=bad_digest)
                with self.assertRaisesRegex(resource_evidence_resolver.EvidenceError, expected):
                    resource_evidence_resolver.verify_artifact_digest(art, zip_bytes)

        run = make_run(10, sha, event="push")
        api = FakeEvidenceApi(
            {
                f"/repos/{self.REPO}/actions/runs/10": run,
                self._artifacts_url(10): {"artifacts": [undigested]},
            },
            {f"/repos/{self.REPO}/actions/artifacts/20/zip": zip_bytes},
        )
        resolved = resource_evidence_resolver.resolve_resource_evidence(
            api, repository=self.REPO, owner=self.OWNER, target_sha=sha, run_id="10"
        )
        with tempfile.TemporaryDirectory() as tmp:
            out_dir = Path(tmp) / "out"
            resource_evidence_resolver.write_evidence_outputs(resolved, out_dir)
            manifest = (out_dir / "manifest.txt").read_text(encoding="utf-8")
            self.assertIn("evidence_artifact_digest_verified=false\n", manifest)
            self.assertIn("evidence_artifact_digest_source=local_only\n", manifest)

    def test_pagination_follows_link_next_and_fails_closed(self) -> None:
        sha = "7" * 40
        zip_bytes, _, _ = self._bundle_zip(sha)
        filler_runs = [make_run(i, sha, event="push") for i in range(1, 101)]
        target_push = make_run(200, sha, event="push", created_at="2026-12-30T10:00:00Z")
        filler_artifacts = [make_artifact(200, i, sha, zip_bytes, name=f"other-{i}") for i in range(1, 101)]
        target_artifact = make_artifact(200, 999, sha, zip_bytes)
        api = FakeEvidenceApi(
            {
                self._runs_url("push", sha, 1): (
                    {"workflow_runs": filler_runs},
                    {"Link": '<https://api.example.invalid/next>; rel="next"'},
                ),
                self._runs_url("push", sha, 2): (
                    {"workflow_runs": [target_push]},
                    {"Link": '<https://api.example.invalid/prev>; rel="prev"'},
                ),
                self._runs_url("workflow_dispatch", sha, 1): (
                    {"workflow_runs": [make_run(150, sha, event="workflow_dispatch")]},
                    {"Link": '<https://api.example.invalid/next>; rel="next"'},
                ),
                self._runs_url("workflow_dispatch", sha, 2): (
                    {"workflow_runs": []},
                    {"Link": '<https://api.example.invalid/last>; rel="last"'},
                ),
                self._artifacts_url(200, 1): (
                    {"artifacts": filler_artifacts},
                    {"Link": '<https://api.example.invalid/art-2>; rel="next"'},
                ),
                self._artifacts_url(200, 2): (
                    {"artifacts": [target_artifact]},
                    {"Link": '<https://api.example.invalid/art-2>; rel="last"'},
                ),
            },
            {f"/repos/{self.REPO}/actions/artifacts/999/zip": zip_bytes},
        )
        resolved = resource_evidence_resolver.resolve_resource_evidence(
            api, repository=self.REPO, owner=self.OWNER, target_sha=sha
        )
        self.assertEqual(resolved.run_id, 200)
        self.assertEqual(resolved.artifact_id, 999)

        truncated_api = FakeEvidenceApi(
            {self._runs_url("push", sha, 1): {"workflow_runs": filler_runs}}
        )
        with self.assertRaisesRegex(
            resource_evidence_resolver.EvidenceError, "github_api_pagination_incomplete"
        ):
            resource_evidence_resolver.resolve_resource_evidence(
                truncated_api, repository=self.REPO, owner=self.OWNER, target_sha=sha
            )

        loop_map = {
            self._runs_url("push", sha, page): (
                {"workflow_runs": []},
                {"Link": '<https://api.example.invalid/next>; rel="next"'},
            )
            for page in range(1, resource_evidence_resolver.MAX_API_PAGES + 1)
        }
        loop_api = FakeEvidenceApi(loop_map)
        with self.assertRaisesRegex(
            resource_evidence_resolver.EvidenceError, "github_api_pagination_limit_exceeded"
        ):
            resource_evidence_resolver.resolve_resource_evidence(
                loop_api, repository=self.REPO, owner=self.OWNER, target_sha=sha
            )

    def test_download_redirects_scheme_and_url_sanitization(self) -> None:
        observed: dict[str, dict[str, str]] = {}
        payload = b"zip-payload-bytes"

        class BlobHandler(BaseHTTPRequestHandler):
            def do_GET(self):
                observed["blob"] = {k.lower(): v for k, v in self.headers.items()}
                if self.path.startswith("/fail"):
                    self.send_response(403)
                    self.end_headers()
                    return
                self.send_response(200)
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)

            def log_message(self, format, *args):  # noqa: A002
                pass

        blob_server = ThreadingHTTPServer(("127.0.0.1", 0), BlobHandler)
        blob_port = blob_server.server_port

        class ApiHandler(BaseHTTPRequestHandler):
            def do_GET(self):
                observed["api"] = {k.lower(): v for k, v in self.headers.items()}
                if self.path == "/relative-src":
                    self.send_response(302)
                    self.send_header("Location", "/relative-dst")
                    self.end_headers()
                    return
                if self.path == "/relative-dst":
                    self.send_response(200)
                    self.send_header("Content-Length", str(len(payload)))
                    self.end_headers()
                    self.wfile.write(payload)
                    return
                if self.path.startswith("/loop/"):
                    count = int(self.path.rsplit("/", 1)[1])
                    self.send_response(302)
                    self.send_header("Location", f"/loop/{count + 1}")
                    self.end_headers()
                    return
                code = 302
                for candidate in ("301", "303", "307", "308"):
                    if f"/r{candidate}" in self.path:
                        code = int(candidate)
                        break
                target = "/fail?sig=secret-value" if "fail" in self.path else "/blob?sig=secret-value"
                self.send_response(code)
                self.send_header("Location", f"http://127.0.0.1:{blob_port}{target}")
                self.end_headers()

            def log_message(self, format, *args):  # noqa: A002
                pass

        api_server = ThreadingHTTPServer(("127.0.0.1", 0), ApiHandler)
        api_port = api_server.server_port
        threads = [
            threading.Thread(target=blob_server.serve_forever, daemon=True),
            threading.Thread(target=api_server.serve_forever, daemon=True),
        ]
        for thread in threads:
            thread.start()
        try:
            api = resource_evidence_resolver.GitHubEvidenceApi(
                f"http://127.0.0.1:{api_port}", "secret-gh-token"
            )
            for code in (301, 302, 303, 307, 308):
                with self.subTest(redirect_code=code):
                    observed.clear()
                    data = api.download_bytes(f"/repos/{self.REPO}/actions/artifacts/r{code}/zip")
                    self.assertEqual(data, payload)
                    self.assertEqual(observed["api"].get("authorization"), "Bearer secret-gh-token")
                    self.assertNotIn("authorization", observed["blob"])
                    self.assertNotIn("x-github-api-version", observed["blob"])

            self.assertEqual(api.download_bytes("/relative-src"), payload)
            self.assertEqual(observed["api"].get("authorization"), "Bearer secret-gh-token")

            with self.assertRaisesRegex(
                resource_evidence_resolver.EvidenceError, "too_many_redirects"
            ):
                api.download_bytes("/loop/0")

            with self.assertRaisesRegex(resource_evidence_resolver.EvidenceError, "HTTP302"):
                api.get_json("/relative-src")

            with self.assertRaises(resource_evidence_resolver.EvidenceError) as ctx:
                api.download_bytes(f"/repos/{self.REPO}/actions/artifacts/fail/zip")
            self.assertNotIn("secret-value", str(ctx.exception))
            self.assertIn("HTTP403", str(ctx.exception))
        finally:
            api_server.shutdown()
            blob_server.shutdown()
            api_server.server_close()
            blob_server.server_close()

        https_api = resource_evidence_resolver.GitHubEvidenceApi(
            "https://api.example.invalid", "token"
        )
        with self.assertRaisesRegex(
            resource_evidence_resolver.EvidenceError, "unsupported_scheme"
        ):
            https_api.get_json("http://api.example.invalid/repos/a/b")

        class FakeRedirectResp(error.HTTPError):
            def __init__(self):
                super().__init__(
                    "https://api.example.invalid/artifact",
                    302,
                    "Found",
                    {"Location": "http://blob.example.invalid/zip"},
                    None,
                )

        with mock.patch.object(https_api._opener, "open", side_effect=FakeRedirectResp()):
            with self.assertRaisesRegex(
                resource_evidence_resolver.EvidenceError, "unsupported_scheme"
            ):
                https_api.download_bytes("/repos/a/b/actions/artifacts/1/zip")

        self.assertEqual(
            resource_evidence_resolver._sanitize_url(
                "https://user:super-secret@example.invalid:8443/path?sig=abc#frag"
            ),
            "https://example.invalid:8443/path",
        )
        self.assertEqual(
            resource_evidence_resolver._sanitize_url("https://user:pass@[::1]:8443/p?x=1"),
            "https://[::1]:8443/p",
        )

    def test_extract_evidence_zip_rejects_unsafe_and_malformed_entries(self) -> None:
        ev = b"{}"
        log = b"ok\n"
        with self.assertRaisesRegex(
            resource_evidence_resolver.EvidenceError, "resource_evidence_zip_empty"
        ):
            resource_evidence_resolver.extract_evidence_zip(b"")
        with self.assertRaisesRegex(
            resource_evidence_resolver.EvidenceError, "resource_evidence_zip_invalid"
        ):
            resource_evidence_resolver.extract_evidence_zip(b"not a zip")

        cases = [
            (
                "dotdot",
                [("../resource-evidence.json", ev, 0o100644), ("resource-workload.log", log, 0o100644)],
                "path_traversal",
                False,
            ),
            (
                "absolute",
                [("/resource-evidence.json", ev, 0o100644), ("resource-workload.log", log, 0o100644)],
                "path_traversal",
                False,
            ),
            (
                "drive_colon",
                [("C:resource-evidence.json", ev, 0o100644), ("resource-workload.log", log, 0o100644)],
                "path_traversal",
                False,
            ),
            (
                "drive_slash",
                [("C:/resource-evidence.json", ev, 0o100644), ("resource-workload.log", log, 0o100644)],
                "path_traversal",
                False,
            ),
            (
                "backslash",
                [("sub\\resource-evidence.json", ev, 0o100644), ("resource-workload.log", log, 0o100644)],
                "path_traversal",
                False,
            ),
            (
                "dot_prefix",
                [("./resource-evidence.json", ev, 0o100644), ("resource-workload.log", log, 0o100644)],
                "path_traversal",
                False,
            ),
            (
                "symlink",
                [
                    ("resource-evidence.json", b"/etc/passwd", stat.S_IFLNK | 0o777),
                    ("resource-workload.log", log, 0o100644),
                ],
                "symlink",
                False,
            ),
            (
                "fifo",
                [
                    ("resource-evidence.json", b"", stat.S_IFIFO | 0o644),
                    ("resource-workload.log", log, 0o100644),
                ],
                "non_regular_entry",
                False,
            ),
            (
                "directory",
                [
                    ("resource-evidence.json/", b"", stat.S_IFDIR | 0o755),
                    ("resource-workload.log", log, 0o100644),
                ],
                "non_regular_entry",
                False,
            ),
            (
                "duplicate",
                [
                    ("resource-evidence.json", ev, 0o100644),
                    ("resource-evidence.json", ev, 0o100644),
                    ("resource-workload.log", log, 0o100644),
                ],
                "duplicate_entry",
                True,
            ),
            ("missing_log", [("resource-evidence.json", ev, 0o100644)], "missing_files", False),
            (
                "extra_file",
                [
                    ("resource-evidence.json", ev, 0o100644),
                    ("resource-workload.log", log, 0o100644),
                    ("extra.txt", b"x", 0o100644),
                ],
                "unexpected_entry",
                False,
            ),
        ]
        for label, entries, expected, allow_dup in cases:
            with self.subTest(case=label):
                archive = make_zip(entries, allow_duplicate_warning=allow_dup)
                with self.assertRaisesRegex(resource_evidence_resolver.EvidenceError, expected):
                    resource_evidence_resolver.extract_evidence_zip(archive)

        # Test metadata flags that ZipFile.writestr normalizes away when creating archives.
        base_zip = make_zip(
            [
                ("resource-evidence.json", ev, 0o100644),
                ("resource-workload.log", log, 0o100644),
            ]
        )
        real_infolist = zipfile.ZipFile.infolist

        def mutate_first_info(mutator):
            def patched(self_zf):
                infos = real_infolist(self_zf)
                mutator(infos[0])
                return infos

            return patched

        for label, mutator, expected in [
            ("nul_byte", lambda info: setattr(info, "filename", "resource-\x00evidence.json"), "invalid_path"),
            ("dos_directory", lambda info: setattr(info, "external_attr", 0x10), "non_regular_entry"),
            ("encrypted", lambda info: setattr(info, "flag_bits", info.flag_bits | 0x1), "encrypted"),
        ]:
            with self.subTest(case=label):
                with mock.patch.object(zipfile.ZipFile, "infolist", mutate_first_info(mutator)):
                    with self.assertRaisesRegex(resource_evidence_resolver.EvidenceError, expected):
                        resource_evidence_resolver.extract_evidence_zip(base_zip)

        valid_zip = make_zip(
            [
                ("resource-evidence.json", b"x" * 64, 0o100644),
                ("resource-workload.log", b"y" * 64, 0o100644),
            ]
        )
        with mock.patch.object(resource_evidence_resolver, "MAX_ZIP_BYTES", 10):
            with self.assertRaisesRegex(
                resource_evidence_resolver.EvidenceError, "resource_evidence_zip_too_large"
            ):
                resource_evidence_resolver.extract_evidence_zip(valid_zip)
        with mock.patch.object(resource_evidence_resolver, "MAX_ENTRY_BYTES", 10):
            with self.assertRaisesRegex(
                resource_evidence_resolver.EvidenceError, "resource_evidence_zip_entry_too_large"
            ):
                resource_evidence_resolver.extract_evidence_zip(valid_zip)

        class FakeMember:
            def __enter__(self):
                return self

            def __exit__(self, *args):
                return False

            def read(self, _limit):
                raise zipfile.LargeZipFile("zip64 required")

        with mock.patch.object(zipfile, "ZipFile", side_effect=zipfile.LargeZipFile("too big")):
            with self.assertRaisesRegex(
                resource_evidence_resolver.EvidenceError, "resource_evidence_zip_invalid"
            ):
                resource_evidence_resolver.extract_evidence_zip(valid_zip)
        with mock.patch.object(zipfile.ZipFile, "open", return_value=FakeMember()):
            with self.assertRaisesRegex(
                resource_evidence_resolver.EvidenceError, "resource_evidence_zip_invalid"
            ):
                resource_evidence_resolver.extract_evidence_zip(valid_zip)

    def test_write_evidence_outputs_cleans_staging_on_failure(self) -> None:
        sha = "8" * 40
        ev_bytes, log_bytes, _ = make_evidence_bundle(sha)
        resolved = resource_evidence_resolver.ResolvedEvidence(
            repository=self.REPO,
            workflow_path=".github/workflows/resource-evidence.yml",
            run_id=1,
            run_attempt=1,
            run_url=f"https://example.invalid/{self.REPO}/actions/runs/1",
            event="push",
            head_branch="main",
            head_sha=sha,
            target_sha=sha,
            actor=self.OWNER,
            triggering_actor=self.OWNER,
            artifact_id=2,
            artifact_name="resource-evidence-1",
            artifact_sha256="a" * 64,
            artifact_digest_verified=True,
            log_sha256=hashlib.sha256(log_bytes).hexdigest(),
            selection_mode="auto",
            evidence_bytes=ev_bytes,
            log_bytes=log_bytes,
        )
        with tempfile.TemporaryDirectory() as tmp:
            out_dir = Path(tmp) / "out"
            real_write_text = Path.write_text

            def fail_manifest(self_path: Path, *args, **kwargs):
                if self_path.name == "manifest.txt":
                    raise OSError("disk full")
                return real_write_text(self_path, *args, **kwargs)

            with mock.patch.object(Path, "write_text", fail_manifest):
                with self.assertRaises(OSError):
                    resource_evidence_resolver.write_evidence_outputs(resolved, out_dir)
            self.assertFalse(out_dir.exists())
            self.assertEqual(list(Path(tmp).iterdir()), [])

    def test_validation_failure_propagates_and_writes_no_output(self) -> None:
        sha = "6" * 40
        bad_cases = [
            ("tampered_metric", {"acknowledged_segments": 1}, "metric_mismatch"),
            ("log_sha_mismatch", {"log_sha": "0" * 64}, "log_sha_mismatch"),
            ("failed_gate", {"source_ack_meets_ten_x_segments": False}, "ten_x_gate_failed"),
            ("bad_target", {"candidate_target": "aarch64-unknown-linux-musl"}, "target_invalid"),
            (
                "bad_digest",
                {"candidate_digests": {"xp": "bad", "xp-ops": "4" * 64}},
                "candidate_digest_invalid",
            ),
            ("bad_memory", {"memory_limit_mib": 256}, "resource_limit_invalid"),
        ]
        for label, overrides, expected in bad_cases:
            with self.subTest(case=label):
                zip_bytes, _, _ = self._bundle_zip(sha, **overrides)
                run = make_run(900, sha, event="push")
                api = FakeEvidenceApi(
                    {
                        f"/repos/{self.REPO}/actions/runs/900": run,
                        self._artifacts_url(900): {
                            "artifacts": [make_artifact(900, 901, sha, zip_bytes)]
                        },
                    },
                    {f"/repos/{self.REPO}/actions/artifacts/901/zip": zip_bytes},
                )
                with self.assertRaisesRegex(resource_evidence_resolver.EvidenceError, expected):
                    resource_evidence_resolver.resolve_resource_evidence(
                        api,
                        repository=self.REPO,
                        owner=self.OWNER,
                        target_sha=sha,
                        run_id="900",
                    )

        with tempfile.TemporaryDirectory() as tmp:
            out_dir = Path(tmp) / "should-not-exist"
            zip_bytes, _, _ = self._bundle_zip(sha, acknowledged_segments=1)
            run_path = f"/repos/{self.REPO}/actions/runs/900"
            artifacts_path = self._artifacts_url(900)
            zip_path = f"/repos/{self.REPO}/actions/artifacts/901/zip"

            class LocalHandler(BaseHTTPRequestHandler):
                def do_GET(self):
                    if self.path == run_path:
                        body = json.dumps(make_run(900, sha, event="push")).encode("utf-8")
                        self.send_response(200)
                        self.send_header("Content-Type", "application/json")
                        self.end_headers()
                        self.wfile.write(body)
                    elif self.path == artifacts_path:
                        body = json.dumps(
                            {"artifacts": [make_artifact(900, 901, sha, zip_bytes)]}
                        ).encode("utf-8")
                        self.send_response(200)
                        self.send_header("Content-Type", "application/json")
                        self.end_headers()
                        self.wfile.write(body)
                    elif self.path == zip_path:
                        self.send_response(200)
                        self.end_headers()
                        self.wfile.write(zip_bytes)
                    else:
                        self.send_response(404)
                        self.end_headers()

                def log_message(self, format, *args):  # noqa: A002
                    pass

            server = ThreadingHTTPServer(("127.0.0.1", 0), LocalHandler)
            thread = threading.Thread(target=server.serve_forever, daemon=True)
            thread.start()
            stderr_buf = io.StringIO()
            old_argv = sys.argv
            try:
                sys.argv = [
                    "release_resource_evidence.py",
                    "--repository",
                    self.REPO,
                    "--owner",
                    self.OWNER,
                    "--token",
                    "test-token",
                    "--api-root",
                    f"http://127.0.0.1:{server.server_port}",
                    "--sha",
                    sha,
                    "--run-id",
                    "900",
                    "--output-dir",
                    str(out_dir),
                ]
                with contextlib.redirect_stderr(stderr_buf):
                    code = resource_evidence_resolver.main()
            finally:
                sys.argv = old_argv
                server.shutdown()
                server.server_close()
            self.assertEqual(code, 1)
            self.assertIn("resource_evidence_metric_mismatch", stderr_buf.getvalue())
            self.assertFalse(out_dir.exists())


class WorkflowIntegrationTests(unittest.TestCase):
    def test_release_workflow_exposes_backfill_contract(self) -> None:
        workflow = (Path(__file__).parents[1] / "workflows" / "release.yml").read_text()
        for input_name in (
            "head_sha",
            "release_type",
            "channel",
            "expected_version",
            "reason",
            "resource_evidence_run_id",
        ):
            self.assertIn(f"      {input_name}:", workflow)
        self.assertIn("resource_evidence_run_id:\n        description:", workflow)
        run_id_block = workflow.split("resource_evidence_run_id:", 1)[1].split("permissions:", 1)[0]
        self.assertIn("required: false", run_id_block)
        self.assertIn("actions: read", workflow)
        self.assertIn("GITHUB_ACTOR", workflow)
        self.assertIn("GITHUB_TRIGGERING_ACTOR", workflow)
        self.assertIn("release_resource_evidence.py", workflow)
        self.assertIn("release_readiness.py", workflow)
        self.assertIn("resource-evidence.json", workflow)
        self.assertIn("resource-workload.log", workflow)
        self.assertEqual(readiness.RESOURCE_EVIDENCE_SCHEMA, "xp-history-throughput-v2")
        self.assertEqual(
            resource_evidence_resolver.EXPECTED_WORKFLOW_PATH,
            ".github/workflows/resource-evidence.yml",
        )
        self.assertIn("resource-evidence-${{ github.run_id }}", workflow)
        self.assertIn("include-hidden-files: true", workflow)
        self.assertIn("if-no-files-found: error", workflow)
        self.assertIn("resource-evidence-manifest.txt", workflow)
        for forbidden in (
            "resource_evidence_ref",
            "39CE251C234BA4C727C5BEA061F8690632D072E2",
            "trusted_fingerprint",
            "git verify-commit",
            "commit.verification.verified",
            "resource-evidence-commit.txt",
            ".gpg",
        ):
            self.assertNotIn(forbidden, workflow)
        self.assertNotIn("Agent VM", workflow)
        self.assertNotIn("agent-vm", workflow)
        self.assertNotIn("workflow_run:", workflow)
        self.assertIn("verify expected backfill version", workflow)
        self.assertIn("uses: ./.github/workflows/release-build.yml", workflow)
        self.assertNotIn("cargo clippy", workflow)
        self.assertNotIn("cargo test", workflow)

    def test_ci_runs_testbox_launcher_contracts(self) -> None:
        workflow = (Path(__file__).parents[1] / "workflows" / "ci.yml").read_text()
        self.assertIn('for script in scripts/testbox/*.sh; do bash -n "$script"; done', workflow)
        self.assertIn("python3 -m py_compile scripts/testbox/remote-run-guard.py", workflow)
        self.assertIn("scripts/testbox/test-shared-quota-xray-e2e-guards.sh", workflow)

    def test_label_gate_requires_unique_type_and_channel(self) -> None:
        workflow = (Path(__file__).parents[1] / "workflows" / "label-gate.yml").read_text()
        self.assertIn("listLabelsOnIssue", workflow)
        self.assertIn("exactly one release type label", workflow)
        self.assertIn("exactly one release channel label", workflow)

    def test_project_skill_packages_the_locked_release_source(self) -> None:
        workflow = (Path(__file__).parents[1] / "workflows" / "release.yml").read_text()
        package = workflow.split("  package-skill:", 1)[1].split("  publish-release:", 1)[0]
        self.assertIn('with: {ref: "${{ inputs.head_sha }}"}', package)
        self.assertIn("VERSION: ${{ needs.prepare.outputs.version }}", package)
        self.assertIn("python3 scripts/package-xp-infra-skill.py", package)
        self.assertIn('name: "xp-infra-skill-${{ github.run_id }}-bundle"', package)

    def test_static_web_gate_precedes_image_and_release(self) -> None:
        workflow = (Path(__file__).parents[1] / "workflows" / "release.yml").read_text()
        helper = (Path(__file__).parents[1] / "scripts" / "deploy-edgeone.sh").read_text()
        self.assertIn("publish-static-web:", workflow)
        self.assertIn("needs: [prepare, build]", workflow)
        self.assertIn("needs: [prepare, build, publish-static-web]", workflow)
        self.assertIn("needs: [prepare, build, publish-static-web, publish-image, package-skill]", workflow)
        self.assertIn("bash .github/scripts/deploy-edgeone.sh", workflow)
        self.assertIn('with: {ref: "${{ github.workflow_sha }}"}', workflow)
        self.assertIn('manifest.get("artifact") != expected_archive', workflow)
        self.assertIn('cli_version="1.6.33"', helper)
        self.assertIn('npx_bin="npx"', helper)
        for failure_class in (
            "credential_rejected",
            "project_or_permission",
            "endpoint_unavailable",
            "deployment_ambiguous",
            "auth_or_endpoint_ambiguous",
        ):
            self.assertIn(failure_class, helper)
        self.assertIn("static_web_smoke.py", workflow)
        self.assertIn("test \"${EDGEONE_MAKERS_PROJECT}\" = \"xp-web\"", workflow)

    def test_release_downloads_every_required_publication_artifact(self) -> None:
        workflow = (Path(__file__).parents[1] / "workflows" / "release.yml").read_text()
        publication = workflow.split("  publish-release:", 1)[1]
        selectors = re.findall(r'(?:name|pattern):\s*"([^"]+)"', publication)
        selectors = [value.replace("${{ github.run_id }}", "123456") for value in selectors]
        required = ["web-release-release-123456", "resource-evidence-123456"]
        required += [f"{kind}-release-123456-{arch}" for kind in ("musl", "runtime") for arch in ("x86_64", "aarch64")]
        for artifact in required:
            self.assertTrue(any(fnmatch.fnmatchcase(artifact, selector) for selector in selectors), f"unpublished release artifact: {artifact}")

    def test_web_archive_has_manifest_and_is_built_from_target_sha(self) -> None:
        workflow = (Path(__file__).parents[1] / "workflows" / "release-build.yml").read_text()
        self.assertIn("package static web release", workflow)
        self.assertIn("xp-web-manifest.json", workflow)
        self.assertIn("sha256sum \"${archive}\"", workflow)
        self.assertIn("target_sha", workflow)

    def test_static_web_rollback_is_release_only(self) -> None:
        workflow = (Path(__file__).parents[1] / "workflows" / "static-web-rollback.yml").read_text()
        self.assertIn("workflow_dispatch:", workflow)
        self.assertIn("gh release download", workflow)
        self.assertIn("supported API compatibility window", workflow)
        self.assertIn("bash .github/scripts/deploy-edgeone.sh", workflow)
        self.assertIn('with: {ref: "${{ github.workflow_sha }}"}', workflow)
        self.assertIn('expected_archive = f"xp-web-{build_id}-{target_sha}.tar.gz"', workflow)
        self.assertNotIn("git push", workflow)
        self.assertNotIn("docker", workflow)

    def test_edgeone_static_shell_headers_apply_to_rewrites(self) -> None:
        config = json.loads((Path(__file__).parents[2] / "edgeone.json").read_text())
        header_rules = {rule["source"]: rule["headers"] for rule in config["headers"]}
        shell_headers = header_rules["/*"]
        header_values = {
            header["key"]: header["value"]
            for header in shell_headers
        }

        self.assertIn("no-store", header_values["Cache-Control"])
        self.assertEqual(
            [header["key"] for header in shell_headers].count("Content-Security-Policy"),
            1,
        )
        self.assertIn(
            "connect-src 'self' https://101-xp.ivanli.cc",
            header_values["Content-Security-Policy"],
        )
        self.assertIn("immutable", header_rules["/assets/*"][0]["value"])


if __name__ == "__main__":
    unittest.main()
