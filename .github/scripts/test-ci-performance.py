#!/usr/bin/env python3
"""Deterministic tests for workflow performance acceptance."""

from __future__ import annotations

import importlib.util
import json
from pathlib import Path
import re
import sys
import tempfile
import unittest
from unittest import mock

sys.dont_write_bytecode = True

SCRIPT_DIR = Path(__file__).parent
spec = importlib.util.spec_from_file_location("performance_assert", SCRIPT_DIR / "performance_assert.py")
if spec is None or spec.loader is None:
    raise RuntimeError("performance_assert")
performance = importlib.util.module_from_spec(spec)
sys.modules["performance_assert"] = performance
spec.loader.exec_module(performance)


def job(name: str, seconds: int = 60, conclusion: str = "success") -> dict[str, str]:
    result = {
        "name": name,
        "started_at": "2026-09-05T00:00:00Z",
        "completed_at": f"2026-09-05T00:{seconds // 60:02d}:{seconds % 60:02d}Z",
        "conclusion": conclusion,
    }
    match = re.fullmatch(r"sample-[1-3] / (?:cold|warm) / (.+)", name)
    if match is not None:
        step_names = performance.CI_WORKLOAD_STEPS.get(match.group(1), ())
        result["steps"] = [
            {
                "name": step_name,
                "started_at": "2026-09-05T00:00:00Z",
                "completed_at": (
                    result["completed_at"] if index == 0 else "2026-09-05T00:00:00Z"
                ),
                "conclusion": conclusion,
            }
            for index, step_name in enumerate(step_names)
        ]
    return result


class CiPerformanceTests(unittest.TestCase):
    def test_workflows_stream_paginated_jobs_into_jq(self):
        workflows = SCRIPT_DIR.parent / "workflows"
        for name in ("ci-performance.yml", "release-performance.yml"):
            workflow = (workflows / name).read_text()
            self.assertIn('gh api --paginate "${jobs_url}" | jq -s', workflow)
            self.assertIn('gh api --paginate "${artifacts_url}"', workflow)
            self.assertIn('.artifacts | type == "array"', workflow)
            self.assertIn('gh api --paginate "${caches_url}"', workflow)
            self.assertIn('.actions_caches | type == "array"', workflow)
            self.assertNotIn("--jq -s", workflow)

    def test_cache_heavy_workflows_share_a_per_ref_concurrency_group(self):
        # All three write far more than the 10 GiB repository cache pool, so runs that
        # can overlap must queue instead of evicting each other. The group is keyed by
        # ref rather than shared globally: a pull_request sync carries
        # cancel-in-progress=true, and a global group let it cancel the main-branch
        # resource gate mid-measurement, which is what run 46157450319 recorded.
        workflows = SCRIPT_DIR.parent / "workflows"
        for name in (
            "ci-performance.yml",
            "release-performance.yml",
            "resource-evidence.yml",
        ):
            workflow = (workflows / name).read_text()
            self.assertIn("concurrency:", workflow)
            self.assertIn("heavy-cache-measurement-${{ github.ref }}", workflow)

    def test_performance_concurrency_only_cancels_pull_request_runs(self):
        workflows = SCRIPT_DIR.parent / "workflows"
        for name in ("ci-performance.yml", "release-performance.yml"):
            workflow = (workflows / name).read_text()
            self.assertIn("concurrency:", workflow)
            self.assertIn("cancel-in-progress: ${{ github.event_name == 'pull_request' }}", workflow)

    def test_performance_triggers_cover_build_inputs(self):
        workflows = SCRIPT_DIR.parent / "workflows"
        for name in ("ci-performance.yml", "release-performance.yml"):
            workflow = (workflows / name).read_text()
            for path in (
                "Dockerfile", "build.rs", ".xp-source-marker", "Cargo.toml", "Cargo.lock",
                "src/**", "proto/**", "web/**", "tests/**", "scripts/**", ".bun-version",
                "bun.lock", "package.json", "dprint.json", "'**/*.md'", "rustfmt.toml",
                "rust-toolchain.toml", "fixture-policy/**", "test-fixtures/**", ".dockerignore",
                "edgeone.json",
            ):
                self.assertIn(f"      - {path}\n", workflow)

    def test_pr_performance_targets_the_head_sha_and_stabilizes_cargo_marker_time(self):
        workflows = SCRIPT_DIR.parent / "workflows"
        for name in ("ci-performance.yml", "release-performance.yml"):
            workflow = (workflows / name).read_text()
            self.assertIn("github.event.pull_request.head.sha || github.sha", workflow)
            self.assertIn(
                'with: {ref: "${{ inputs.target_sha || github.event.pull_request.head.sha || github.sha }}"}',
                workflow,
            )
            self.assertIn(
                'if [[ "${GITHUB_EVENT_NAME}" = "pull_request" ]]',
                workflow,
            )
        ci = (workflows / "ci.yml").read_text()
        self.assertEqual(ci.count("name: normalize Cargo input timestamps\n"), 3)
        self.assertEqual(ci.count("normalize Cargo input timestamps after Web build"), 2)
        timestamp_script = SCRIPT_DIR / "normalize-cargo-input-timestamps.sh"
        self.assertTrue(timestamp_script.is_file())
        timestamp_source = timestamp_script.read_text()
        self.assertIn('git log -1 --format=%ct HEAD', timestamp_source)
        self.assertIn('git ls-files -z', timestamp_source)
        self.assertIn('find web/dist -type f -print0', timestamp_source)
        release_build = (workflows / "release-build.yml").read_text()
        resource = (workflows / "resource-evidence.yml").read_text()
        self.assertIn("normalize Cargo input timestamps", release_build)
        self.assertIn("normalize Cargo input timestamps before toolchain setup", resource)
        self.assertIn("normalize Cargo input timestamps after Web build", resource)
        fallback = "if [[ -x .github/scripts/normalize-cargo-input-timestamps.sh ]]"
        self.assertEqual(ci.count(fallback), 5)
        self.assertEqual(release_build.count(fallback), 1)
        self.assertEqual(resource.count(fallback), 2)
        mihomo = (SCRIPT_DIR / "test-mihomo-fixture.sh").read_text()
        self.assertIn('readonly api_asset_id="481454521"', mihomo)
        self.assertIn('Accept: application/octet-stream', mihomo)
        self.assertIn('Authorization: Bearer $token', mihomo)
        self.assertIn("if grep -Fq 'readonly api_asset_id='", ci)
        self.assertIn("GITHUB_TOKEN: ${{ github.token }}", ci)
        self.assertIn("env.TARGET_SHA", ci)
        self.assertIn("if: always()", (workflows / "ci-performance.yml").read_text())
        self.assertIn("if: always()", (workflows / "release-performance.yml").read_text())

    def test_web_and_storybook_share_the_same_cache_key(self):
        workflow = (SCRIPT_DIR.parent / "workflows" / "ci.yml").read_text()
        self.assertGreaterEqual(
            workflow.count("${{ runner.os }}-web-${{ env.CACHE_NAMESPACE }}-${{"),
            2,
        )
        self.assertNotIn("${{ runner.os }}-storybook-${{ env.CACHE_NAMESPACE }}", workflow)
        self.assertEqual(workflow.count("actions/cache/restore@0057852bfaa89a56745cba8c7296529d2fc39830"), 2)
        self.assertIn("actions/cache/save@0057852bfaa89a56745cba8c7296529d2fc39830", workflow)
        self.assertIn("storybook:" + chr(10) + "    needs: web", workflow)

    def test_contract_job_reuses_the_xp_ops_build_for_dry_runs(self):
        workflow = (SCRIPT_DIR.parent / "workflows" / "ci.yml").read_text()
        self.assertEqual(workflow.count("cargo build --locked --bin xp-ops"), 1)
        self.assertGreaterEqual(workflow.count("target/debug/xp-ops"), 5)

    def test_docker_workload_step_matches_performance_contract(self):
        workflow = (SCRIPT_DIR.parent / "workflows" / "ci.yml").read_text()
        self.assertIn("- name: docker build smoke", workflow)
        self.assertIn("docker build smoke", performance.CI_WORKLOAD_STEPS["docker-smoke"])

    def test_ci_samples_run_as_serial_cold_warm_pairs(self):
        workflows = SCRIPT_DIR.parent / "workflows"
        parent = (workflows / "ci-performance.yml").read_text()
        sample = (workflows / "ci-performance-sample.yml").read_text()
        self.assertIn("max-parallel: 1", parent)
        self.assertIn("needs: cold", sample)

    def valid_jobs(self):
        components = ("rust", "rust-clippy", "rust-contracts", "docs", "web", "storybook", "docker-smoke")
        return [job(f"sample-{sample} / {phase} / {component}") for sample in range(1, 4) for phase in ("cold", "warm") for component in components]

    def valid_receipts(self):
        components = ("rust", "rust-clippy", "rust-contracts", "docs", "web", "storybook", "docker-smoke")
        return [{"sample": str(sample), "phase": phase, "component": component, "cache_hit": phase == "warm"} for sample in range(1, 4) for phase in ("cold", "warm") for component in components]

    def valid_ci_jobs(self):
        return self.valid_jobs() + [job("verify", 5), job("assert", 7)]

    def test_ci_accepts_three_exact_cold_warm_pairs(self):
        result = performance.assert_ci(self.valid_ci_jobs(), self.valid_receipts())
        self.assertEqual(result["status"], "pass")
        self.assertEqual(result["critical_path_seconds"], 732)

    def test_ci_fails_closed_for_missing_job_or_bad_cache_state(self):
        with self.assertRaises(performance.PerformanceError):
            performance.assert_ci(self.valid_ci_jobs()[:-1], self.valid_receipts())
        receipts = self.valid_receipts()
        receipts[0]["cache_hit"] = True
        with self.assertRaises(performance.PerformanceError):
            performance.assert_ci(self.valid_ci_jobs(), receipts)

    def test_ci_reports_a_cache_receipt_before_the_warm_ceiling(self):
        receipts = self.valid_receipts()
        for receipt in receipts:
            if (
                receipt["sample"] == "1"
                and receipt["phase"] == "warm"
                and receipt["component"] == "rust"
            ):
                receipt["cache_hit"] = False
        jobs = self.valid_ci_jobs()
        for candidate in jobs:
            # A warm phase that restored nothing runs as long as a cold one and is the
            # ceiling breach the receipt above explains.
            if candidate["name"] == "sample-1 / warm / rust":
                candidate["completed_at"] = "2026-09-05T00:05:01Z"
                candidate["steps"][0]["completed_at"] = "2026-09-05T00:05:01Z"
        with self.assertRaises(performance.PerformanceError) as raised:
            performance.assert_ci(jobs, receipts)
        self.assertIn("cache receipt mismatch", str(raised.exception))
        self.assertIn("cache_hit=False, expected true", str(raised.exception))
        self.assertNotIn("critical path", str(raised.exception))

    def test_sample_attempt_guard_rejects_jobs_from_two_attempts(self):
        # The jobs endpoint filters to the latest attempt, so carried-over jobs keep
        # reporting the current run_attempt; their original start is the real signal.
        jobs = self.valid_ci_jobs()
        for candidate in jobs:
            candidate["run_attempt"] = 2
            if candidate["name"].startswith("sample-1 / cold / "):
                candidate["started_at"] = "2026-09-05T00:10:00Z"
            if candidate["name"].startswith("sample-1 / warm / "):
                candidate["started_at"] = "2026-09-05T00:40:00Z"
        boundary = performance.parse_time("2026-09-05T00:30:00Z")
        with self.assertRaises(performance.PerformanceError) as raised:
            performance.assert_single_sample_attempt(jobs, 1, boundary)
        message = str(raised.exception)
        self.assertIn("sample-1 mixes workflow attempts around", message)
        self.assertIn("re-run the entire workflow", message)

    def test_sample_attempt_guard_accepts_one_attempt_per_sample(self):
        jobs = self.valid_ci_jobs()
        for candidate in jobs:
            if candidate["name"].startswith("sample-"):
                candidate["started_at"] = "2026-09-05T00:40:00Z"
        boundary = performance.parse_time("2026-09-05T00:30:00Z")
        for sample in range(1, 4):
            performance.assert_single_sample_attempt(jobs, sample, boundary)

    def test_main_rejects_a_mixed_sample_before_reading_receipts(self):
        target_sha = "a" * 40
        jobs = self.valid_ci_jobs()
        for candidate in jobs:
            candidate["run_attempt"] = 2
            if candidate["name"].startswith("sample-1 / cold / "):
                candidate["started_at"] = "2026-09-05T00:10:00Z"
            if candidate["name"].startswith("sample-1 / warm / "):
                candidate["started_at"] = "2026-09-05T00:40:00Z"
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "jobs.json").write_text(json.dumps({"jobs": jobs}))
            (root / "run.json").write_text(
                json.dumps(
                    {"head_sha": target_sha, "run_started_at": "2026-09-05T00:30:00Z"}
                )
            )
            (root / "artifacts.json").write_text(json.dumps({"artifacts": []}))
            (root / "caches.json").write_text(json.dumps({"actions_caches": []}))
            receipts = root / "receipts"
            receipts.mkdir()
            output = root / "output.json"
            argv = [
                "performance_assert.py",
                "--kind", "ci",
                "--target-sha", target_sha,
                "--jobs", str(root / "jobs.json"),
                "--run", str(root / "run.json"),
                "--receipts", str(receipts),
                "--artifacts", str(root / "artifacts.json"),
                "--caches", str(root / "caches.json"),
                "--output", str(output),
            ]
            with mock.patch.object(sys, "argv", argv):
                self.assertEqual(performance.main(), 1)
            error = json.loads(output.read_text())["error"]
        self.assertIn("sample-1 mixes workflow attempts around", error)
        self.assertNotIn("cache receipt", error)

    def test_ci_workload_metric_is_observational_only(self):
        workload_job = job("sample-1 / warm / rust", 900)
        workload_job["steps"] = [
            {
                "name": name,
                "started_at": "2026-09-05T00:00:00Z",
                "completed_at": "2026-09-05T00:00:01Z",
                "conclusion": "success",
            }
            for name in performance.CI_WORKLOAD_STEPS["rust"]
        ]
        self.assertEqual(performance.ci_workload_duration(workload_job), 3)

        workload_job["steps"][1]["completed_at"] = "2026-09-05T00:04:57Z"
        self.assertLess(performance.ci_workload_duration(workload_job), 300)

    def test_ci_rejects_incomplete_timestamps_and_threshold_regressions(self):
        jobs = self.valid_ci_jobs()
        jobs[0]["completed_at"] = None
        with self.assertRaises(performance.PerformanceError):
            performance.assert_ci(jobs, self.valid_receipts())
        jobs = self.valid_ci_jobs()
        jobs[0] = job(jobs[0]["name"], 541)
        with self.assertRaises(performance.PerformanceError):
            performance.assert_ci(jobs, self.valid_receipts())
        jobs[0] = job(jobs[0]["name"], 540)
        self.assertEqual(performance.assert_ci(jobs, self.valid_receipts())["status"], "pass")

    def test_ci_models_serial_web_storybook_cache_owner_path(self):
        jobs = self.valid_jobs()
        for candidate in jobs:
            if candidate["name"] == "sample-1 / cold / web":
                candidate["completed_at"] = "2026-09-05T06:40:00Z"
                candidate["steps"][0]["completed_at"] = "2026-09-05T06:40:00Z"
            if candidate["name"] == "sample-1 / cold / storybook":
                candidate["completed_at"] = "2026-09-05T03:20:00Z"
                candidate["steps"][0]["completed_at"] = "2026-09-05T03:20:00Z"
        with self.assertRaises(performance.PerformanceError):
            performance.assert_ci(jobs, self.valid_receipts())

    def test_workflow_queue_is_reported_separately(self):
        payload = {
            "created_at": "2026-09-05T00:00:00Z",
            "run_started_at": "2026-09-05T00:00:07Z",
        }
        self.assertEqual(performance.workflow_queue_seconds(payload), 7)

    def test_observability_reports_job_artifact_and_cache_metrics(self):
        run = {
            "id": 123,
            "run_attempt": 1,
            "created_at": "2026-09-05T00:00:00Z",
            "run_started_at": "2026-09-05T00:00:07Z",
        }
        artifacts = [
            {
                "size_in_bytes": 7,
                "created_at": "2026-09-05T00:00:00Z",
                "expires_at": "2026-09-05T00:01:00Z",
            }
        ]
        caches = [
            {"key": "Linux-rust-perf-123-1-1", "size_in_bytes": 11},
            {"key": "Linux-rust-ci-1", "size_in_bytes": 99},
        ]
        result = performance.observability_metrics(
            self.valid_jobs(), run, artifacts, caches
        )
        self.assertEqual(result["run_count"], 1)
        self.assertEqual(result["job_count"], 42)
        self.assertEqual(result["artifact_size_bytes"], 7)
        self.assertEqual(result["cache"]["size_bytes"], 11)
        self.assertEqual(result["cache"]["size_by_key"]["Linux-rust-perf-123-1-1"], 11)
        self.assertEqual(result["artifact_retention_seconds"]["status"], "available")
        self.assertEqual(result["artifact_retention_seconds"]["min_seconds"], 60)
        self.assertEqual(result["cache"]["retention_seconds"]["status"], "unavailable")

        caches[0]["created_at"] = "2026-09-05T00:00:00Z"
        self.assertEqual(
            performance.observability_metrics(
                self.valid_jobs(), run, artifacts, caches
            )["cache"]["retention_seconds"]["status"],
            "unavailable",
        )

        caches[0]["created_at"] = "2026-09-05T00:00:00Z"
        caches[0]["expires_at"] = "2026-09-05T00:01:00Z"
        caches.append({"key": "Linux-rust-perf-123-1-2", "size_in_bytes": 13})
        with self.assertRaises(performance.PerformanceError):
            performance.observability_metrics(self.valid_jobs(), run, artifacts, caches)

    def test_observability_materializes_the_running_assertion_job(self):
        run = {"id": 123, "run_attempt": 1}
        jobs = self.valid_jobs() + [job("assert")]
        jobs[-1]["completed_at"] = None
        jobs[-1]["conclusion"] = None
        effective = performance.materialize_current_job(
            jobs, observed_at="2026-09-05T01:00:00Z"
        )
        self.assertEqual(effective[-1]["conclusion"], "success")
        self.assertEqual(effective[-1]["completed_at"], "2026-09-05T01:00:00Z")
        artifacts = [{"size_in_bytes": 1}]
        caches = [{"key": "Linux-rust-perf-123-1", "size_in_bytes": 1}]
        result = performance.observability_metrics(effective, run, artifacts, caches)
        self.assertEqual(result["job_count"], 43)

    def test_observability_fails_closed_without_artifact_or_cache_evidence(self):
        run = {"id": 123, "run_attempt": 1}
        with self.assertRaises(performance.PerformanceError):
            performance.observability_metrics(self.valid_jobs(), run, [], [])

    def test_observability_rejects_boolean_sizes_and_unrelated_cache_scopes(self):
        run = {"id": 123, "run_attempt": 1}
        artifacts = [{"size_in_bytes": 1}]
        caches = [{"key": "Linux-rust-perf-1234-1", "size_in_bytes": 1}]
        with self.assertRaises(performance.PerformanceError):
            performance.observability_metrics(
                self.valid_jobs(), run, artifacts, caches, "perf-123-1"
            )
        with self.assertRaises(performance.PerformanceError):
            performance.observability_metrics(
                self.valid_jobs(), run, [{"size_in_bytes": True}],
                [{"key": "perf-123-1", "size_in_bytes": 1}],
            )

    def test_partial_retention_metadata_fails_closed(self):
        with self.assertRaises(performance.PerformanceError):
            performance.retention_seconds(
                [
                    {
                        "created_at": "2026-09-05T00:00:00Z",
                        "expires_at": "2026-09-05T00:01:00Z",
                    },
                    {},
                ]
            )

    def test_known_workload_without_steps_fails_closed(self):
        jobs = self.valid_jobs()
        jobs[0].pop("steps")
        with self.assertRaises(performance.PerformanceError):
            performance.assert_ci(jobs, self.valid_receipts())

    def test_malformed_timestamp_is_a_performance_error(self):
        with self.assertRaises(performance.PerformanceError):
            performance.parse_time("2026-99-99T00:00:00Z")

    def test_malformed_workload_steps_fail_closed(self):
        jobs = self.valid_jobs()
        jobs[0]["steps"] = [jobs[0]["steps"][0], "malformed"]
        with self.assertRaises(performance.PerformanceError):
            performance.assert_ci(jobs, self.valid_receipts())

        jobs = self.valid_ci_jobs()
        jobs[0]["steps"].append(
            {
                "name": "conditional cache save",
                "conclusion": "skipped",
            }
        )
        self.assertEqual(performance.assert_ci(jobs, self.valid_receipts())["status"], "pass")
        jobs = self.valid_jobs()
        jobs[0]["steps"].append(dict(jobs[0]["steps"][0]))
        with self.assertRaises(performance.PerformanceError):
            performance.assert_ci(jobs, self.valid_receipts())

    def test_non_object_job_is_rejected_before_assertion(self):
        with self.assertRaises(performance.PerformanceError):
            performance.materialize_current_job(["malformed"])


class ReleasePerformanceTests(unittest.TestCase):
    def valid_jobs(self):
        return [
            job("build / build-web", 60),
            job("build / build-musl (x86_64, x86_64-unknown-linux-musl)", 500),
            job("build / build-musl (aarch64, aarch64-unknown-linux-musl)", 500),
            job("build / build-runtime (x86_64, amd64)", 120),
            job("build / build-runtime (aarch64, arm64)", 120),
            job("assemble", 240),
        ]

    def required_jobs(self, jobs):
        return jobs + [job("verify", 5), job("assert", 7)]

    def test_release_computes_declared_critical_path(self):
        result = performance.assert_release(self.required_jobs(self.valid_jobs()))
        self.assertEqual(result["critical_path_seconds"], 812)

    def test_release_rejects_failed_or_slow_jobs(self):
        jobs = self.required_jobs(self.valid_jobs())
        jobs[1] = job(jobs[1]["name"], 781)
        with self.assertRaises(performance.PerformanceError):
            performance.assert_release(jobs)

    def test_release_rejects_critical_path_above_ceiling(self):
        # Components individually stay inside their budgets; only the composed
        # critical path crosses the ceiling, so this pins that separate guard.
        jobs = [
            job("build / build-web", 120),
            job("build / build-musl (x86_64, target)", 780),
            job("build / build-musl (aarch64, target)", 780),
            job("build / build-runtime (x86_64, amd64)", 180),
            job("build / build-runtime (aarch64, arm64)", 180),
            job("assemble", 300),
        ]
        jobs = jobs + [job("verify", 5), job("assert", 7)]
        with self.assertRaises(performance.PerformanceError):
            performance.assert_release(jobs)

    def test_release_accepts_critical_path_at_ceiling(self):
        # 12 + max(120 + 528, 180) + 300 = 960 lands exactly on the ceiling.
        jobs = [
            job("build / build-web", 120),
            job("build / build-musl (x86_64, target)", 528),
            job("build / build-musl (aarch64, target)", 528),
            job("build / build-runtime (x86_64, amd64)", 180),
            job("build / build-runtime (aarch64, arm64)", 180),
            job("assemble", 300),
        ]
        jobs = jobs + [job("verify", 5), job("assert", 7)]
        result = performance.assert_release(jobs)
        self.assertEqual(result["critical_path_seconds"], 960)

    def test_release_critical_path_includes_runtime_branch(self):
        jobs = [
            job("build / build-web", 10),
            job("build / build-musl (x86_64, target)", 10),
            job("build / build-musl (aarch64, target)", 10),
            job("build / build-runtime (x86_64, amd64)", 120),
            job("build / build-runtime (aarch64, arm64)", 120),
            job("assemble", 10),
        ]
        result = performance.assert_release(self.required_jobs(jobs))
        self.assertEqual(result["critical_path_seconds"], 142)

    def test_release_reports_partial_cache_coverage_without_failing(self):
        caches = [
            {"key": f"Linux-{prefix}release-1-sha", "size_in_bytes": 1}
            for prefix in (
                "release-web-",
                "release-musl-x86_64-unknown-linux-musl-",
                "release-musl-aarch64-unknown-linux-musl-",
                "release-go-amd64-",
            )
        ]
        result = performance.assert_release(
            self.required_jobs(self.valid_jobs()), caches, "release-1"
        )
        self.assertEqual(result["status"], "pass")
        self.assertEqual(result["release_cache"]["status"], "partial")
        self.assertEqual(
            result["release_cache"]["missing_prefixes"], ["release-go-arm64-"]
        )
        self.assertEqual(result["release_cache"]["observed_prefixes"], 4)

        caches.append({"key": "Linux-release-go-arm64-release-1-sha", "size_in_bytes": 1})
        complete = performance.assert_release(
            self.required_jobs(self.valid_jobs()), caches, "release-1"
        )
        self.assertEqual(complete["release_cache"]["status"], "complete")
        self.assertEqual(complete["release_cache"]["missing_prefixes"], [])

    def test_release_fails_closed_when_no_cache_entry_matches_the_scope(self):
        with self.assertRaises(performance.PerformanceError):
            performance.assert_release(
                self.required_jobs(self.valid_jobs()),
                [{"key": "Linux-release-web-release-9-sha", "size_in_bytes": 1}],
                "release-1",
            )


class WorkflowContractTests(unittest.TestCase):
    def test_performance_workflows_are_manual_and_read_only(self):
        workflows = Path(__file__).parents[1] / "workflows"
        for name in ("ci-performance.yml", "release-performance.yml"):
            text = (workflows / name).read_text()
            self.assertIn("workflow_dispatch:", text)
            self.assertIn("pull_request:", text)
            self.assertIn("contents: read", text)
            self.assertNotIn("contents: write", text)
            self.assertNotIn("packages: write", text)

    def test_release_perf_cache_scope_is_reusable_across_runs(self):
        # A per-run scope can only ever miss: actions/cache restore-keys match
        # only keys the current run already wrote. That made every measurement a
        # guaranteed cold build while still reporting the caches as evidence.
        workflows = Path(__file__).parents[1] / "workflows"
        text = (workflows / "release-performance.yml").read_text()
        self.assertNotIn("cache_scope: release-${{ github.run_id }}", text)
        self.assertNotIn("--cache-scope release-${{ github.run_id }}", text)
        self.assertIn("cache_scope: release-perf", text)
        self.assertIn("--cache-scope release-perf", text)
        self.assertEqual(text.count("cache_scope: release-perf"), 1)
        self.assertEqual(text.count("--cache-scope release-perf"), 1)

    def test_resource_gate_harness_skips_fat_lto_but_candidate_keeps_it(self):
        # The candidate binaries are the measured artifact, so they must keep the
        # full release profile. The test harness only launches that candidate with
        # Command::new, so its own fat LTO and panic=abort cost dominates its build
        # without changing any measurement. Measured on a scaled crate: 4.84s of
        # harness build under release against 0.44s under the resource-gate profile.
        root = Path(__file__).parents[2]
        manifest = (root / "Cargo.toml").read_text()
        self.assertIn('[profile.resource-gate]', manifest)
        gate = manifest.split('[profile.resource-gate]', 1)[1].split('\n[', 1)[0]
        self.assertIn('inherits = "release"', gate)
        self.assertIn("lto = false", gate)
        # Every extra difference adds another dependency fingerprint set on top of
        # the rebuild a separate profile already forces.
        self.assertNotIn("panic", gate)
        self.assertNotIn("opt-level", gate)
        release = manifest.split('[profile.release]', 1)[1].split('\n[', 1)[0]
        self.assertIn('lto = "fat"', release, "the measured candidate must keep fat LTO")

        workflow = (root / ".github/workflows/resource-evidence.yml").read_text()
        self.assertIn('cargo build --locked --release', workflow)
        self.assertNotIn('cargo test --locked --release', workflow)
        self.assertEqual(workflow.count('--profile resource-gate'), 6)

    def test_resource_evidence_restore_prefix_ignores_lockfile_hash(self):
        # The restore prefix used to repeat hashFiles(Cargo.lock, web/bun.lock), so
        # any dependency change made it point at a key that did not exist yet and
        # the 30-minute job compiled from scratch. Seven of the last eight runs
        # missed for this reason. A stable prefix lets Cargo revalidate a warmer
        # starting point instead.
        workflows = Path(__file__).parents[1] / "workflows"
        text = (workflows / "resource-evidence.yml").read_text()
        self.assertIn("${{ runner.os }}-resource-evidence-${{ hashFiles(", text)
        restore = text.split("restore-keys:", 1)[1].split("\n      - name:", 1)[0]
        self.assertNotIn("hashFiles", restore)

    def test_musl_cache_key_is_not_per_commit(self):
        # Keying by target_sha guarantees a cold build for every commit, because
        # the only run that writes the key is the run that would restore it.
        workflows = Path(__file__).parents[1] / "workflows"
        text = (workflows / "release-build.yml").read_text()
        self.assertIn("release-musl-${{ matrix.target }}", text)
        self.assertIn("hashFiles('Cargo.lock')", text)
        self.assertNotIn("inputs.cache_scope }}-${{ inputs.target_sha }}", text)

    def test_ci_declares_three_cold_warm_samples_and_hard_limits(self):
        workflows = Path(__file__).parents[1] / "workflows"
        text = (workflows / "ci-performance.yml").read_text()
        self.assertEqual(text.count('sample: ["1", "2", "3"]'), 1)
        self.assertIn("max-parallel: 1", text)
        sample = (workflows / "ci-performance-sample.yml").read_text()
        self.assertIn("cache_phase: cold", sample)
        self.assertIn("cache_phase: warm", sample)
        self.assertIn("github.run_attempt", sample)
        assertions = (SCRIPT_DIR / "performance_assert.py").read_text()
        self.assertIn('(\"cold\", 540)', assertions)
        self.assertIn('(\"warm\", 300)', assertions)

        ci = (workflows / "ci.yml").read_text()
        self.assertIn("path: .buildx-cache", ci)
        self.assertIn("cache-from:", ci)
        self.assertIn("type=local,src=.buildx-cache", ci)
        self.assertNotIn("docker-cache-marker", ci)

    def test_rust_cache_tracks_stable_web_fingerprint(self):
        root = Path(__file__).parents[2]
        build = (root / "build.rs").read_text()
        package = (root / "web/package.json").read_text()
        vite_config = (root / "web/vite.config.ts").read_text()
        workflow = (root / ".github/workflows/ci.yml").read_text()
        release_workflow = (root / ".github/workflows/release-build.yml").read_text()
        dockerfile = (root / "Dockerfile").read_text()
        self.assertIn("web/.xp-dist-fingerprint", build)
        self.assertNotIn('cargo:rerun-if-changed=web/dist', build)
        self.assertIn("update-web-dist-fingerprint.sh", package)
        self.assertIn('".xp-dist-fingerprint"', vite_config)
        self.assertIn("web/.xp-dist-fingerprint", workflow)
        self.assertIn('CARGO_BUILD_JOBS: "4"', workflow)
        self.assertIn("fingerprint embedded web assets", release_workflow)
        self.assertIn("COPY scripts/update-web-dist-fingerprint.sh", dockerfile)
        self.assertIn("COPY --from=web-builder /app/web/.xp-dist-fingerprint", dockerfile)
        fingerprint_script = (root / "scripts/update-web-dist-fingerprint.sh").read_text()
        self.assertIn("find . -type f -print0", fingerprint_script)
        self.assertIn("sort -z", fingerprint_script)
        self.assertIn("${{ env.TARGET_SHA }}", workflow)

    def test_release_and_measurement_share_the_build_workflow(self):
        workflows = Path(__file__).parents[1] / "workflows"
        release = (workflows / "release.yml").read_text()
        measurement = (workflows / "release-performance.yml").read_text()
        self.assertIn("uses: ./.github/workflows/release-build.yml", release)
        self.assertIn("needs: [prepare, build, publish-static-web, publish-image, package-skill]", release)
        self.assertIn("uses: ./.github/workflows/release-build.yml", measurement)
        self.assertIn("push: false", measurement)
        self.assertNotIn("ncipollo/release-action", measurement)
        self.assertNotIn("docker/login-action", measurement)

    def test_changed_workflows_pin_external_actions(self):
        workflows = Path(__file__).parents[1] / "workflows"
        for name in (
            "ci.yml",
            "ci-performance.yml",
            "release.yml",
            "release-build.yml",
            "release-performance.yml",
        ):
            text = (workflows / name).read_text()
            for reference in re.findall(r"uses:\s+([^\s]+)", text):
                if reference.startswith("./"):
                    continue
                self.assertRegex(reference, r"@[0-9a-f]{40}$", f"mutable action in {name}")


if __name__ == "__main__":
    unittest.main()
