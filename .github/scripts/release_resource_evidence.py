#!/usr/bin/env python3
"""Resolve, verify, and extract GitHub Actions resource-evidence artifacts."""

from __future__ import annotations

import argparse
from dataclasses import dataclass
import hashlib
import io
import json
import os
from pathlib import Path, PurePosixPath
import re
import shutil
import stat
import sys
import tempfile
from typing import Any
from urllib import error, parse, request
import zipfile
import zlib

try:
    import release_readiness
except ImportError:
    sys.path.insert(0, str(Path(__file__).resolve().parent))
    import release_readiness

EXPECTED_WORKFLOW_PATH = ".github/workflows/resource-evidence.yml"
EXPECTED_BRANCH = "main"
EXPECTED_ARTIFACT_FILES = frozenset({"resource-evidence.json", "resource-workload.log"})
SHA_RE = re.compile(r"^[0-9a-f]{40}$")
RUN_ID_RE = re.compile(r"^[1-9][0-9]*$")
DIGEST_RE = re.compile(r"^sha256:[0-9a-f]{64}$")
REPO_RE = re.compile(r"^[^/\s]+/[^/\s]+$")
WIN_DRIVE_RE = re.compile(r"^[A-Za-z]:")
MAX_ZIP_BYTES = 32 * 1024 * 1024
MAX_ENTRY_BYTES = 32 * 1024 * 1024
MAX_REDIRECTS = 5
MAX_API_PAGES = 20
REDIRECT_CODES = frozenset({301, 302, 303, 307, 308})
USER_AGENT = "xp-release-resource-evidence"


class EvidenceError(RuntimeError):
    """A fail-closed resource-evidence provenance or extraction error."""


@dataclass(frozen=True)
class ResolvedEvidence:
    repository: str
    workflow_path: str
    run_id: int
    run_attempt: int
    run_url: str
    event: str
    head_branch: str
    head_sha: str
    target_sha: str
    actor: str
    triggering_actor: str
    artifact_id: int
    artifact_name: str
    artifact_sha256: str
    artifact_digest_verified: bool
    log_sha256: str
    selection_mode: str
    evidence_bytes: bytes
    log_bytes: bytes


class _NoRedirectHandler(request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


def _sanitize_url(url: str) -> str:
    parsed = parse.urlsplit(url)
    if not parsed.scheme or not parsed.netloc:
        return parsed.path
    host = parsed.hostname or ""
    if ":" in host and not host.startswith("["):
        host = f"[{host}]"
    netloc = f"{host}:{parsed.port}" if parsed.port is not None else host
    return parse.urlunsplit((parsed.scheme, netloc, parsed.path, "", ""))


def _positive_int(value: Any) -> int | None:
    if isinstance(value, bool) or not isinstance(value, int) or value <= 0:
        return None
    return value


def _created_id_sort_key(item: dict[str, Any]) -> tuple[str, int]:
    return (str(item.get("created_at") or ""), _positive_int(item.get("id")) or 0)


def _login(actor_obj: Any) -> str:
    if isinstance(actor_obj, dict):
        login = actor_obj.get("login")
        if isinstance(login, str):
            return login
    return ""


def _is_missing_or_expired_artifact_error(exc: EvidenceError) -> bool:
    message = str(exc)
    return message.startswith(
        ("resource_evidence_artifact_expired:", "resource_evidence_artifact_missing:")
    )


class GitHubEvidenceApi:
    def __init__(self, root: str, token: str, timeout: int = 30):
        self.root = root.rstrip("/")
        self.token = token
        self.timeout = timeout
        self._root_parsed = parse.urlsplit(self.root)
        self._opener = request.build_opener(_NoRedirectHandler())

    def _same_origin(self, url: str) -> bool:
        parsed = parse.urlsplit(url)
        return (parsed.scheme, parsed.netloc) == (
            self._root_parsed.scheme,
            self._root_parsed.netloc,
        )

    def _build_headers(self, url: str, *, accept: str) -> dict[str, str]:
        headers = {"Accept": accept, "User-Agent": USER_AGENT}
        if self._same_origin(url):
            headers["Authorization"] = f"Bearer {self.token}"
            headers["X-GitHub-Api-Version"] = "2022-11-28"
        return headers

    def _prepare_request(
        self,
        path: str,
        *,
        accept: str = "application/vnd.github+json",
    ) -> tuple[request.Request, str]:
        url = path if path.startswith(("http://", "https://")) else f"{self.root}{path}"
        parsed = parse.urlsplit(url)
        allow_http = self._root_parsed.scheme == "http"
        if parsed.scheme != "https" and not (allow_http and parsed.scheme == "http"):
            raise EvidenceError(
                f"github_api_failure:{_sanitize_url(url)}:unsupported_scheme"
            )
        req = request.Request(url, headers=self._build_headers(url, accept=accept))
        return req, url

    def get_json_with_headers(self, path: str) -> tuple[Any, dict[str, str]]:
        req, url = self._prepare_request(path)
        label = _sanitize_url(url) if path.startswith(("http://", "https://")) else path
        try:
            with self._opener.open(req, timeout=self.timeout) as response:
                payload = json.loads(response.read().decode("utf-8"))
                headers = {
                    str(key).lower(): str(value)
                    for key, value in response.headers.items()
                }
                return payload, headers
        except error.HTTPError as exc:
            exc.close()
            raise EvidenceError(f"github_api_failure:{label}:HTTP{exc.code}") from exc
        except (OSError, ValueError) as exc:
            raise EvidenceError(f"github_api_failure:{label}:{type(exc).__name__}") from exc

    def get_json(self, path: str) -> Any:
        payload, _ = self.get_json_with_headers(path)
        return payload

    def get_paginated_items(
        self,
        path: str,
        *,
        item_key: str,
        max_pages: int = MAX_API_PAGES,
    ) -> list[Any]:
        separator = "&" if "?" in path else "?"
        label = _sanitize_url(path)
        values: list[Any] = []
        page = 1
        while True:
            if page > max_pages:
                raise EvidenceError(f"github_api_pagination_limit_exceeded:{label}")
            payload, headers = self.get_json_with_headers(
                f"{path}{separator}per_page=100&page={page}"
            )
            if not isinstance(payload, dict) or not isinstance(payload.get(item_key), list):
                raise EvidenceError(f"github_api_shape_failure:{item_key}")
            items = payload[item_key]
            values.extend(items)
            link = headers.get("link", "")
            has_next = any('rel="next"' in part for part in link.split(","))
            if has_next:
                page += 1
                continue
            if len(items) >= 100:
                raise EvidenceError(f"github_api_pagination_incomplete:{label}:page={page}")
            if not link or 'rel="last"' in link or 'rel="prev"' in link:
                return values
            raise EvidenceError(f"github_api_pagination_incomplete:{label}:link={link}")

    def download_bytes(self, path: str, *, max_bytes: int = MAX_ZIP_BYTES) -> bytes:
        url = path
        for attempt in range(MAX_REDIRECTS + 1):
            req, url = self._prepare_request(url)
            try:
                with self._opener.open(req, timeout=self.timeout) as response:
                    data = response.read(max_bytes + 1)
            except error.HTTPError as exc:
                location = exc.headers.get("Location") if exc.headers else None
                code = exc.code
                exc.close()
                if code in REDIRECT_CODES:
                    if not location:
                        raise EvidenceError(
                            f"github_api_failure:{_sanitize_url(url)}:missing_redirect_location"
                        ) from exc
                    if attempt >= MAX_REDIRECTS:
                        raise EvidenceError(
                            f"github_api_failure:{_sanitize_url(url)}:too_many_redirects"
                        ) from exc
                    url = parse.urljoin(url, location)
                    continue
                raise EvidenceError(
                    f"github_api_failure:{_sanitize_url(url)}:HTTP{code}"
                ) from exc
            except OSError as exc:
                raise EvidenceError(
                    f"github_api_failure:{_sanitize_url(url)}:{type(exc).__name__}"
                ) from exc
            if len(data) > max_bytes:
                raise EvidenceError("resource_evidence_zip_too_large")
            return data
        raise EvidenceError("github_api_failure:too_many_redirects")


def validate_run_provenance(
    run: Any,
    *,
    repository: str,
    owner: str,
    target_sha: str,
    expected_run_id: int | None = None,
) -> tuple[bool, str]:
    if not isinstance(run, dict):
        return False, "resource_evidence_run_shape_invalid"
    run_id = _positive_int(run.get("id"))
    if run_id is None:
        return False, "resource_evidence_run_id_invalid"
    if expected_run_id is not None and run_id != expected_run_id:
        return False, f"resource_evidence_run_id_mismatch:{run_id}"
    workflow_path = run.get("path")
    if workflow_path != EXPECTED_WORKFLOW_PATH:
        shown = workflow_path or "<missing>"
        return False, f"resource_evidence_workflow_path_mismatch:{shown}"
    repo_obj = run.get("repository")
    repo_name = repo_obj.get("full_name") if isinstance(repo_obj, dict) else None
    if not isinstance(repo_name, str) or not repo_name:
        return False, "resource_evidence_repository_mismatch"
    if repo_name.lower() != repository.lower():
        return False, "resource_evidence_repository_mismatch"
    head_repo_obj = run.get("head_repository")
    head_repo_name = (
        head_repo_obj.get("full_name") if isinstance(head_repo_obj, dict) else None
    )
    if not isinstance(head_repo_name, str) or not head_repo_name:
        return False, "resource_evidence_head_repository_mismatch"
    if head_repo_name.lower() != repository.lower():
        return False, "resource_evidence_head_repository_mismatch"
    repo_id = repo_obj.get("id")
    head_repo_id = head_repo_obj.get("id")
    if repo_id is not None and head_repo_id is not None:
        parsed_repo_id = _positive_int(repo_id)
        if parsed_repo_id is None or parsed_repo_id != _positive_int(head_repo_id):
            return False, "resource_evidence_head_repository_mismatch"
    status = run.get("status")
    if status != "completed":
        return False, f"resource_evidence_run_not_completed:{run_id}:{status or 'unknown'}"
    conclusion = run.get("conclusion")
    if conclusion != "success":
        return False, f"resource_evidence_run_not_successful:{run_id}:{conclusion or 'none'}"
    head_branch = run.get("head_branch")
    if head_branch != EXPECTED_BRANCH:
        return False, f"resource_evidence_branch_mismatch:{head_branch or '<missing>'}"
    head_sha = run.get("head_sha")
    if not isinstance(head_sha, str) or not SHA_RE.fullmatch(head_sha):
        return False, "resource_evidence_run_head_sha_invalid"
    event = run.get("event")
    if event == "push":
        if head_sha != target_sha:
            return False, f"resource_evidence_push_sha_mismatch:{head_sha}"
    elif event == "workflow_dispatch":
        if _login(run.get("actor")).lower() != owner.lower():
            return False, "resource_evidence_dispatch_actor_not_owner"
        if _login(run.get("triggering_actor")).lower() != owner.lower():
            return False, "resource_evidence_dispatch_triggering_actor_not_owner"
        if head_sha != target_sha:
            return False, f"resource_evidence_dispatch_sha_mismatch:{head_sha}"
    else:
        return False, f"resource_evidence_event_not_allowed:{event or '<missing>'}"
    return True, "ok"


def select_artifact(
    payload: Any,
    run_id: int,
    run_head_sha: str,
    *,
    expected_repo_id: int | None = None,
) -> dict[str, Any]:
    if isinstance(payload, list):
        artifacts = payload
    elif isinstance(payload, dict) and isinstance(payload.get("artifacts"), list):
        artifacts = payload["artifacts"]
    else:
        raise EvidenceError("resource_evidence_artifacts_shape_invalid")
    expected_name = f"resource-evidence-{run_id}"
    matching = [
        item
        for item in artifacts
        if isinstance(item, dict) and item.get("name") == expected_name
    ]
    if not matching:
        raise EvidenceError(f"resource_evidence_artifact_missing:{expected_name}")
    matching.sort(key=_created_id_sort_key, reverse=True)
    artifact = matching[0]
    if artifact.get("expired") is not False:
        raise EvidenceError(f"resource_evidence_artifact_expired:{expected_name}")
    if _positive_int(artifact.get("id")) is None:
        raise EvidenceError("resource_evidence_artifact_id_invalid")
    wf_run = artifact.get("workflow_run")
    if not isinstance(wf_run, dict):
        raise EvidenceError("resource_evidence_artifact_workflow_run_missing")
    if _positive_int(wf_run.get("id")) != run_id:
        raise EvidenceError("resource_evidence_artifact_run_mismatch")
    if wf_run.get("head_branch") != EXPECTED_BRANCH:
        raise EvidenceError("resource_evidence_artifact_branch_mismatch")
    if wf_run.get("head_sha") != run_head_sha:
        raise EvidenceError("resource_evidence_artifact_sha_mismatch")
    repo_id = _positive_int(wf_run.get("repository_id"))
    head_repo_id = _positive_int(wf_run.get("head_repository_id"))
    if repo_id is None or head_repo_id is None:
        raise EvidenceError("resource_evidence_artifact_repository_missing")
    if repo_id != head_repo_id:
        raise EvidenceError("resource_evidence_artifact_fork_mismatch")
    if expected_repo_id is not None and repo_id != expected_repo_id:
        raise EvidenceError("resource_evidence_artifact_repository_mismatch")
    return artifact


def verify_artifact_digest(artifact: dict[str, Any], zip_bytes: bytes) -> tuple[str, bool]:
    actual_sha256 = hashlib.sha256(zip_bytes).hexdigest()
    declared = artifact.get("digest")
    if declared is None:
        return actual_sha256, False
    if not isinstance(declared, str) or not DIGEST_RE.fullmatch(declared):
        raise EvidenceError("resource_evidence_artifact_digest_invalid")
    if declared != f"sha256:{actual_sha256}":
        raise EvidenceError("resource_evidence_artifact_digest_mismatch")
    return actual_sha256, True


def extract_evidence_zip(zip_bytes: bytes) -> tuple[bytes, bytes]:
    if not zip_bytes:
        raise EvidenceError("resource_evidence_zip_empty")
    if len(zip_bytes) > MAX_ZIP_BYTES:
        raise EvidenceError("resource_evidence_zip_too_large")
    try:
        zf = zipfile.ZipFile(io.BytesIO(zip_bytes))
    except (zipfile.BadZipFile, zipfile.LargeZipFile, zlib.error, EOFError) as exc:
        raise EvidenceError("resource_evidence_zip_invalid") from exc
    files: dict[str, bytes] = {}
    with zf:
        for info in zf.infolist():
            raw_name = info.filename
            if not raw_name or "\x00" in raw_name:
                raise EvidenceError("resource_evidence_zip_invalid_path")
            if "\\" in raw_name:
                raise EvidenceError(f"resource_evidence_zip_path_traversal:{raw_name}")
            posix = PurePosixPath(raw_name)
            if raw_name.startswith("/") or posix.is_absolute() or WIN_DRIVE_RE.match(raw_name):
                raise EvidenceError(f"resource_evidence_zip_path_traversal:{raw_name}")
            parts = posix.parts
            if ".." in parts or "." in parts or raw_name.startswith("./"):
                raise EvidenceError(f"resource_evidence_zip_path_traversal:{raw_name}")
            unix_mode = info.external_attr >> 16
            file_type = stat.S_IFMT(unix_mode)
            if file_type != 0 and file_type != stat.S_IFREG:
                if stat.S_ISLNK(unix_mode):
                    raise EvidenceError(f"resource_evidence_zip_symlink:{raw_name}")
                raise EvidenceError(f"resource_evidence_zip_non_regular_entry:{raw_name}")
            if unix_mode == 0 and (info.external_attr & 0x10):
                raise EvidenceError(f"resource_evidence_zip_non_regular_entry:{raw_name}")
            if info.is_dir() or raw_name.endswith("/"):
                raise EvidenceError(f"resource_evidence_zip_unexpected_entry:{raw_name}")
            if raw_name in files:
                raise EvidenceError(f"resource_evidence_zip_duplicate_entry:{raw_name}")
            if raw_name not in EXPECTED_ARTIFACT_FILES:
                raise EvidenceError(f"resource_evidence_zip_unexpected_entry:{raw_name}")
            if info.flag_bits & 0x1:
                raise EvidenceError(f"resource_evidence_zip_encrypted:{raw_name}")
            if info.file_size > MAX_ENTRY_BYTES:
                raise EvidenceError(f"resource_evidence_zip_entry_too_large:{raw_name}")
            try:
                with zf.open(info, "r") as member:
                    data = member.read(MAX_ENTRY_BYTES + 1)
            except (
                RuntimeError,
                zipfile.BadZipFile,
                zipfile.LargeZipFile,
                zlib.error,
                EOFError,
            ) as exc:
                raise EvidenceError("resource_evidence_zip_invalid") from exc
            if len(data) > MAX_ENTRY_BYTES:
                raise EvidenceError(f"resource_evidence_zip_entry_too_large:{raw_name}")
            files[raw_name] = data
    missing = sorted(EXPECTED_ARTIFACT_FILES - set(files.keys()))
    if missing:
        raise EvidenceError(f"resource_evidence_zip_missing_files:{','.join(missing)}")
    return files["resource-evidence.json"], files["resource-workload.log"]


def _verify_and_build(
    api: GitHubEvidenceApi,
    *,
    repository: str,
    run: dict[str, Any],
    target_sha: str,
    selection_mode: str,
) -> ResolvedEvidence:
    run_id = int(run["id"])
    artifacts = api.get_paginated_items(
        f"/repos/{repository}/actions/runs/{run_id}/artifacts",
        item_key="artifacts",
    )
    expected_repo_id = _positive_int(run["repository"].get("id"))
    artifact = select_artifact(
        artifacts,
        run_id,
        run["head_sha"],
        expected_repo_id=expected_repo_id,
    )
    artifact_id = int(artifact["id"])
    zip_bytes = api.download_bytes(f"/repos/{repository}/actions/artifacts/{artifact_id}/zip")
    artifact_sha256, artifact_digest_verified = verify_artifact_digest(artifact, zip_bytes)
    evidence_bytes, log_bytes = extract_evidence_zip(zip_bytes)
    with tempfile.TemporaryDirectory() as tmp_dir:
        evidence_path = Path(tmp_dir) / "evidence.json"
        log_path = Path(tmp_dir) / "workload.log"
        evidence_path.write_bytes(evidence_bytes)
        log_path.write_bytes(log_bytes)
        try:
            release_readiness.validate_resource_evidence_files(
                evidence_path,
                log_path,
                target_sha,
            )
        except release_readiness.ReadinessError as exc:
            raise EvidenceError(str(exc)) from exc
    return ResolvedEvidence(
        repository=repository,
        workflow_path=str(run["path"]),
        run_id=run_id,
        run_attempt=_positive_int(run.get("run_attempt")) or 1,
        run_url=str(run.get("html_url") or ""),
        event=str(run["event"]),
        head_branch=str(run["head_branch"]),
        head_sha=str(run["head_sha"]),
        target_sha=target_sha,
        actor=_login(run.get("actor")),
        triggering_actor=_login(run.get("triggering_actor")),
        artifact_id=artifact_id,
        artifact_name=str(artifact["name"]),
        artifact_sha256=artifact_sha256,
        artifact_digest_verified=artifact_digest_verified,
        log_sha256=hashlib.sha256(log_bytes).hexdigest(),
        selection_mode=selection_mode,
        evidence_bytes=evidence_bytes,
        log_bytes=log_bytes,
    )


def resolve_resource_evidence(
    api: GitHubEvidenceApi,
    *,
    repository: str,
    owner: str,
    target_sha: str,
    run_id: str = "",
) -> ResolvedEvidence:
    if not SHA_RE.fullmatch(target_sha):
        raise EvidenceError("resource_evidence_target_sha_invalid")
    if not REPO_RE.fullmatch(repository):
        raise EvidenceError("resource_evidence_repository_invalid")
    repo_owner = repository.split("/", 1)[0]
    if not owner or owner.lower() != repo_owner.lower():
        raise EvidenceError("resource_evidence_owner_invalid")

    if run_id != "":
        if not RUN_ID_RE.fullmatch(run_id):
            raise EvidenceError("resource_evidence_run_id_invalid")
        pinned_id = int(run_id)
        run = api.get_json(f"/repos/{repository}/actions/runs/{pinned_id}")
        ok, reason = validate_run_provenance(
            run,
            repository=repository,
            owner=owner,
            target_sha=target_sha,
            expected_run_id=pinned_id,
        )
        if not ok:
            raise EvidenceError(reason)
        return _verify_and_build(
            api,
            repository=repository,
            run=run,
            target_sha=target_sha,
            selection_mode="explicit_run_id",
        )

    wf_name = Path(EXPECTED_WORKFLOW_PATH).name
    raw_runs: list[Any] = []
    for event in ("push", "workflow_dispatch"):
        raw_runs.extend(
            api.get_paginated_items(
                f"/repos/{repository}/actions/workflows/{wf_name}/runs"
                f"?branch={EXPECTED_BRANCH}&event={event}&head_sha={target_sha}",
                item_key="workflow_runs",
            )
        )

    seen_ids: set[int] = set()
    candidates: list[dict[str, Any]] = []
    for raw_run in raw_runs:
        if not isinstance(raw_run, dict):
            continue
        rid = _positive_int(raw_run.get("id"))
        if rid is None or rid in seen_ids:
            continue
        seen_ids.add(rid)
        ok, _ = validate_run_provenance(
            raw_run,
            repository=repository,
            owner=owner,
            target_sha=target_sha,
        )
        if ok:
            candidates.append(raw_run)

    candidates.sort(key=_created_id_sort_key, reverse=True)
    last_artifact_error: EvidenceError | None = None
    for candidate in candidates:
        try:
            return _verify_and_build(
                api,
                repository=repository,
                run=candidate,
                target_sha=target_sha,
                selection_mode="auto",
            )
        except EvidenceError as exc:
            if _is_missing_or_expired_artifact_error(exc):
                last_artifact_error = exc
                continue
            raise

    if last_artifact_error is not None:
        raise last_artifact_error
    raise EvidenceError(f"resource_evidence_run_not_found:{target_sha}")


def write_evidence_outputs(
    resolved: ResolvedEvidence,
    output_dir: Path,
    summary_path: Path | None = None,
) -> None:
    digest_verified_str = "true" if resolved.artifact_digest_verified else "false"
    digest_source = "github_declared" if resolved.artifact_digest_verified else "local_only"
    manifest_lines = [
        "evidence_source=github_actions_artifact",
        f"evidence_selection={resolved.selection_mode}",
        f"evidence_repository={resolved.repository}",
        f"evidence_workflow_path={resolved.workflow_path}",
        f"evidence_run_id={resolved.run_id}",
        f"evidence_run_attempt={resolved.run_attempt}",
        f"evidence_run_url={resolved.run_url}",
        f"evidence_event={resolved.event}",
        f"evidence_head_branch={resolved.head_branch}",
        f"evidence_head_sha={resolved.head_sha}",
        f"evidence_target_sha={resolved.target_sha}",
        f"evidence_actor={resolved.actor}",
        f"evidence_triggering_actor={resolved.triggering_actor}",
        f"evidence_artifact_id={resolved.artifact_id}",
        f"evidence_artifact_name={resolved.artifact_name}",
        f"evidence_artifact_sha256={resolved.artifact_sha256}",
        f"evidence_artifact_digest_verified={digest_verified_str}",
        f"evidence_artifact_digest_source={digest_source}",
        f"evidence_log_sha256={resolved.log_sha256}",
    ]
    manifest_text = "\n".join(manifest_lines) + "\n"
    target_dir = output_dir.resolve() if not output_dir.is_absolute() else output_dir
    target_dir.parent.mkdir(parents=True, exist_ok=True)
    staging_dir = Path(
        tempfile.mkdtemp(prefix=f".{target_dir.name}.tmp.", dir=target_dir.parent)
    )
    try:
        (staging_dir / "evidence.json").write_bytes(resolved.evidence_bytes)
        (staging_dir / "workload.log").write_bytes(resolved.log_bytes)
        (staging_dir / "manifest.txt").write_text(manifest_text, encoding="utf-8")
        if not target_dir.exists():
            os.replace(staging_dir, target_dir)
        else:
            for name in ("evidence.json", "workload.log", "manifest.txt"):
                os.replace(staging_dir / name, target_dir / name)
            shutil.rmtree(staging_dir, ignore_errors=True)
    except Exception:
        shutil.rmtree(staging_dir, ignore_errors=True)
        raise
    if summary_path is not None:
        summary_lines = [
            "### Resource evidence provenance",
            f"- evidence_source: github_actions_artifact ({resolved.selection_mode})",
            f"- evidence_workflow_path: {resolved.workflow_path}",
            f"- evidence_run_id: {resolved.run_id}",
            f"- evidence_run_url: {resolved.run_url}",
            f"- evidence_event: {resolved.event}",
            f"- evidence_head_sha: {resolved.head_sha}",
            f"- evidence_artifact_id: {resolved.artifact_id}",
            f"- evidence_artifact_name: {resolved.artifact_name}",
            f"- evidence_artifact_sha256: {resolved.artifact_sha256}",
            f"- evidence_artifact_digest_source: {digest_source}",
            f"- evidence_log_sha256: {resolved.log_sha256}",
        ]
        with summary_path.open("a", encoding="utf-8") as handle:
            handle.write("\n".join(summary_lines) + "\n")


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--repository", default=os.environ.get("GITHUB_REPOSITORY", ""))
    parser.add_argument("--owner", default=os.environ.get("GITHUB_REPOSITORY_OWNER", ""))
    parser.add_argument(
        "--token",
        default=os.environ.get("GITHUB_TOKEN") or os.environ.get("GH_TOKEN") or "",
    )
    parser.add_argument(
        "--api-root",
        default=os.environ.get("GITHUB_API_URL", "https://api.github.com"),
    )
    parser.add_argument("--sha", default=os.environ.get("RELEASE_HEAD_SHA", ""))
    parser.add_argument("--run-id", default=os.environ.get("RESOURCE_EVIDENCE_RUN_ID", ""))
    parser.add_argument("--output-dir", default=".release-evidence", type=Path)
    parser.add_argument("--step-summary", default=os.environ.get("GITHUB_STEP_SUMMARY", ""))
    args = parser.parse_args()

    try:
        if not args.repository or not args.owner or not args.token:
            raise EvidenceError("missing_github_context")
        api = GitHubEvidenceApi(args.api_root, args.token)
        resolved = resolve_resource_evidence(
            api,
            repository=args.repository,
            owner=args.owner,
            target_sha=args.sha,
            run_id=args.run_id,
        )
        summary_path = Path(args.step_summary) if args.step_summary else None
        write_evidence_outputs(resolved, args.output_dir, summary_path=summary_path)
    except EvidenceError as exc:
        print(f"release-resource-evidence: {exc}", file=sys.stderr)
        return 1

    print(
        "release-resource-evidence: verified "
        f"run_id={resolved.run_id} event={resolved.event} "
        f"artifact={resolved.artifact_name} target_sha={resolved.target_sha}"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
