#!/usr/bin/env python3
"""Exercise v3/v4 cutover on an empty, disposable systemd Linux guest."""

import contextlib
import functools
import hashlib
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request

BIN = Path("/usr/local/bin")
DATA = Path("/var/lib/xp/data")
ETC = Path("/etc/xp")
SOCKET = Path("/run/xp-proxy/xp-proxy.sock")
SNAPSHOT = Path("/var/lib/xp-proxy/last-successful-snapshot.json")
CORE = ("xp", "xp-ops", "xp-proxy")
SERVICE = ("xp", "xp-proxy", "xray")
API = "http://127.0.0.1:26146"
HTTP = urllib.request.build_opener(urllib.request.ProxyHandler({}))


def run(*args, **kwargs):
    return subprocess.run(args, text=True, timeout=120, **kwargs)


def checked(*args, **kwargs):
    return run(*args, check=True, **kwargs)


def sha256(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def control(version, operation, generation=0, *, expect_eof=False, **fields):
    body = json.dumps({
        "protocol_version": version, "request_id": "pair-evidence", "generation": generation,
        "operation": {"operation": operation, **fields},
    }).encode()
    with socket.socket(socket.AF_UNIX) as stream:
        stream.settimeout(1)
        stream.connect(str(SOCKET))
        stream.sendall(len(body).to_bytes(4, "big") + body)
        with stream.makefile("rb") as response:
            header = response.read(4)
            if expect_eof:
                assert header == b"", "foreign protocol received a reply"
                return None
            assert len(header) == 4, "incomplete control response header"
            size = int.from_bytes(header, "big")
            assert 0 < size <= 1024 * 1024, size
            status = json.loads(response.read(size))
    assert status["request_id"] == "pair-evidence", status
    return status


def api(path, token=None, method="GET", value=None):
    headers = {"Authorization": f"Bearer {token}"} if token else {}
    body = json.dumps(value).encode() if value is not None else None
    if body is not None:
        headers["Content-Type"] = "application/json"
    request = urllib.request.Request(API + path, body, headers, method=method)
    with HTTP.open(request, timeout=2) as response:
        return json.load(response) if "json" in response.headers.get_content_type() else None


def listeners(version, required=(), forbidden=(), *, tested_member=None):
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        try:
            api("/health")
            status = control(version, "status")
            snapshot = json.loads(SNAPSHOT.read_text())
        except (OSError, ValueError, urllib.error.URLError):
            time.sleep(0.25)
            continue
        kinds = {item["protocol"] for item in snapshot["listeners"]}
        tested = tested_member is None or (
            tested_member in snapshot.get("memberships", [])
            and tested_member["endpoint_id"] not in status.get("self_test_skipped", [])
        )
        if (status["state"].lower() == "active" and status["error"] is None and tested
                and status["protocol_version"] == snapshot["protocol_version"] == version
                and status["generation"] == snapshot["generation"]
                and set(required) <= kinds and not kinds.intersection(forbidden)):
            assert run("systemctl", "is-active", "--quiet", "xray.service").returncode != 0
            return snapshot
        time.sleep(0.25)
    raise AssertionError(f"v{version} did not publish an active snapshot {required=} {forbidden=}")


def assert_foreign_wire(snapshot, foreign):
    protocol = snapshot["protocol_version"]
    generation = snapshot["generation"]
    control(foreign, "status", expect_eof=True)
    candidate = dict(snapshot, protocol_version=foreign, generation=generation + 1)
    rejected = control(protocol, "prepare", generation + 1, snapshot=candidate)
    assert f"unsupported snapshot protocol version: {foreign}" in (rejected["error"] or ""), (
        rejected
    )
    after = control(protocol, "status")
    assert (after["state"].lower(), after["generation"]) == ("active", generation), after
    print(f"PASS v{protocol} rejects v{foreign} status and snapshot; generation unchanged",
          flush=True)


def processes():
    return {
        name: int(checked(
            "systemctl", "show", "-p", "MainPID", "--value", name, capture_output=True
        ).stdout)
        for name in SERVICE[:2]
    }


def assert_pair(sources):
    for name, source in sources.items():
        assert sha256(BIN / name) == sha256(source), name
    for name, pid in processes().items():
        assert pid > 0 and sha256(Path(f"/proc/{pid}/exe")) == sha256(sources[name]), name
    assert not [
        path.name for name in CORE for glob in (f"{name}.bak.*", f"{name}.failed.*")
        for path in BIN.glob(glob)
    ]


@contextlib.contextmanager
def release_fixture(root, variants, runtime):
    handler = functools.partial(SimpleHTTPRequestHandler, directory=root)
    with ThreadingHTTPServer(("127.0.0.1", 0), handler) as server:
        base = f"http://127.0.0.1:{server.server_port}"
        tags = root / "repos/xp-fixture/pair/releases/tags"
        tags.mkdir(parents=True)
        for version, sources in variants.items():
            assets_dir = root / version
            assets_dir.mkdir()
            assets = {f"{name}-linux-x86_64": source for name, source in sources.items()}
            assets.update(runtime)
            for name, source in assets.items():
                (assets_dir / name).symlink_to(source)
            (assets_dir / "checksums.txt").write_text(
                "".join(f"{sha256(source)}  {name}\n" for name, source in assets.items())
            )
            (tags / f"v{version}").write_text(json.dumps({
                "tag_name": f"v{version}", "prerelease": False,
                "published_at": "2026-01-01T00:00:00Z",
                "assets": [
                    {"name": name, "browser_download_url": f"{base}/{version}/{name}"}
                    for name in ("checksums.txt", *assets)
                ],
            }))
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            # Avoid leaking a caller's API token to the local release fixture.
            env = {key: os.environ[key] for key in ("PATH", "HOME") if key in os.environ}
            yield dict(env, XP_OPS_GITHUB_API_BASE_URL=base)
        finally:
            server.shutdown()
            thread.join()


def refused_cutover(target, installed_sources, env, reason):
    args = ("upgrade", "--repo", "xp-fixture/pair", "--version", target, "--data-dir", DATA)
    before = processes()
    refused = run(BIN / "xp-ops", *args, env=env, capture_output=True)
    assert refused.returncode == 7 and reason in refused.stderr, refused.stderr
    assert processes() == before, "protocol mismatch restarted a service"
    assert_pair(installed_sources)
    print(f"PASS installed driver refuses v{target}: {reason}", flush=True)
    return args


def cutover(target, target_sources, installed_sources, env):
    args = refused_cutover(target, installed_sources, env, "pair_cutover_required:")
    driver = BIN / f"xp-ops-v{target}"
    assert sha256(driver) == sha256(target_sources["xp-ops"]), "unverified target driver"
    checked(driver, *args, env=env)
    assert_pair(target_sources)


def bootstrap(sources, runtime):
    for name, source in sources.items():
        shutil.copyfile(source, BIN / name)
        (BIN / name).chmod(0o755)
    for asset, source in runtime.items():
        name = asset.removesuffix("-linux-x86_64")
        shutil.copyfile(source, BIN / name)
        (BIN / name).chmod(0o755)
    checked(BIN / "xp-ops", "init", "--init-system", "systemd")
    access = {"XP_ACCESS_HOST": "pair.test", "XP_API_BASE_URL": "https://127.0.0.1:26146"}
    (ETC / "xp.env").write_text("".join(f"{key}={value}\n" for key, value in {
        **access, "XP_BIND": "127.0.0.1:26146", "XP_DEFAULT_SS_PORT": "26443",
        "XP_NATIVE_PROXY_ENABLED": "true",
    }.items()))
    token = secrets.token_hex(32)
    checked(BIN / "xp-ops", "admin-token", "set", "--quiet", "--token-stdin", input=token)
    checked(BIN / "xp", "init", "--data-dir", DATA, env={**os.environ, **access})
    checked("chown", "-R", "xp:xp", DATA)
    (ETC / "runtime.json").write_text('{"runtime":"xp-proxy","state":"active"}\n')
    checked("systemctl", "daemon-reload")
    checked("systemctl", "start", "xp-proxy")
    checked("systemctl", "start", "xp")
    return token


def main(old, new, assets):
    if (not __debug__ or os.environ.get("XP_DISPOSABLE_CI_HOST") != "1"
            or os.geteuid() != 0 or os.uname().machine != "x86_64"
            or Path("/proc/1/comm").read_text().strip() != "systemd"):
        raise SystemExit("requires an empty, disposable x86_64 systemd Linux guest with assertions")
    if any(path.exists() or path.is_symlink() for path in (
        ETC, DATA.parent, SNAPSHOT.parent, SOCKET.parent, Path("/var/lib/xp-hysteria2-tls"),
        Path("/etc/xray"),
        Path("/etc/cloudflared"),
        *(BIN / name for name in (*CORE, "xray", "cloudflared")),
        *(Path("/etc/systemd/system") / f"{name}.service"
          for name in (*SERVICE, "cloudflared", "xp-upgrade")),
    )):
        raise SystemExit("refusing to overwrite an installed XP node")
    versions = []
    for protocol, source in ((3, old), (4, new)):
        xp_version = checked(source / "xp", "--version", capture_output=True).stdout.split()[-1]
        assert re.fullmatch(r"\d+\.\d+\.\d+", xp_version), xp_version
        status = json.loads(checked(source / "xp-ops", "status", "--json",
                                    capture_output=True).stdout)
        assert status["control_protocol_version"] == protocol, xp_version
        versions.append(xp_version)
        for name in CORE:
            print(f"v{protocol} {name} sha256={sha256(source / name)}", flush=True)
    assert versions[0] != versions[1]
    old_set, new_set = ({name: source / name for name in CORE} for source in (old, new))
    runtime = {f"{name}-linux-x86_64": assets / f"{name}-linux-x86_64"
               for name in ("xray", "cloudflared")}
    for name, source in runtime.items():
        print(f"{name} sha256={sha256(source)}", flush=True)
    try:
        token = bootstrap(old_set, runtime)
        v3 = listeners(3, required=("ss2022",))
        assert_foreign_wire(v3, 4)
        with tempfile.TemporaryDirectory(prefix="xp-pair-") as temp, release_fixture(
            Path(temp), dict(zip(versions, (old_set, new_set))), runtime,
        ) as env:
            cutover(versions[1], new_set, old_set, env)
            v4 = listeners(4, required=("ss2022",))
            assert_foreign_wire(v4, 3)
            print("PASS v3 → v4 paired upgrade; native SS2022 still active", flush=True)

            cutover(versions[0], old_set, new_set, env)
            restored = listeners(3, required=("ss2022",), forbidden=("hysteria2",))
            before = [item["endpoint_id"] for item in v3["listeners"] if item["protocol"] == "ss2022"]
            after = [item["endpoint_id"] for item in restored["listeners"]
                     if item["protocol"] == "ss2022"]
            assert before == after
            print("PASS v4 → v3 paired rollback before any Hysteria2 write", flush=True)

            cutover(versions[1], new_set, old_set, env)
            listeners(4, required=("ss2022",))
            node = api("/api/admin/nodes", token)["items"][0]["node_id"]
            endpoint = api("/api/admin/endpoints", token, "POST", {
                "node_id": node, "kind": "hysteria2", "port": 26444, "tls_mode": "self_signed",
            })
            endpoint_id = endpoint["endpoint_id"]
            user = api("/api/admin/users", token, "POST", {"display_name": "Pair fixture"})
            user_id = user["user_id"]
            api(f"/api/admin/users/{user_id}/access", token, "PUT",
                {"items": [{"endpoint_id": endpoint_id}]})
            active = listeners(4, required=("ss2022", "hysteria2"),
                               tested_member={"user_id": user_id, "endpoint_id": endpoint_id})
            hy2 = next(item for item in active["listeners"] if item["endpoint_id"] == endpoint_id)
            assert hy2["cert_pin_sha256"] == endpoint["meta"]["cert_pin_sha256"]
            assert Path(hy2["key_path"]).stat().st_mode & 0o777 == 0o640
            assert "xp-proxy" in checked("ss", "-Hlunp", "sport = :26444",
                                         capture_output=True).stdout
            print("PASS self-signed Hysteria2 activation with a real membership", flush=True)
            state_block = "remove Hysteria2 endpoints and automatic assignments"
            refused_cutover(versions[0], new_set, env, state_block)
            api(f"/api/admin/endpoints/{endpoint_id}", token, "DELETE")
            assert all(item["kind"] != "hysteria2"
                       for item in api("/api/admin/endpoints", token)["items"])
            listeners(4, required=("ss2022",), forbidden=("hysteria2",))

            refused_cutover(versions[0], new_set, env, state_block)
            api(f"/api/admin/users/{user_id}/access", token, "PUT", {"items": []})
            refused_cutover(versions[0], new_set, env, "hysteria2_downgrade_not_ready:")
            prepare = (BIN / "xp-ops", "xp", "prepare-hysteria2-downgrade",
                       "--data-dir", DATA, "--api-base-url", API)
            wal = DATA / "raft/wal/log.json"
            before_preview = sha256(wal)
            preview = json.loads(checked(*prepare, capture_output=True).stdout)
            assert preview == {"ready": False, "hysteria2_desired_state_present": False}
            assert sha256(wal) == before_preview
            assert run(*prepare, "--apply", capture_output=True).returncode != 0
            assert sha256(wal) == before_preview
            ready = json.loads(checked(*prepare, "--apply", "--yes", capture_output=True).stdout)
            assert ready == {"ready": True, "hysteria2_desired_state_present": False}
            assert sha256(wal) != before_preview
            cutover(versions[0], old_set, new_set, env)
            restored = listeners(3, required=("ss2022",), forbidden=("hysteria2",))
            assert before == [item["endpoint_id"] for item in restored["listeners"]
                              if item["protocol"] == "ss2022"]
            assert api(f"/api/admin/users/{user_id}", token)["user_id"] == user_id
            print("PASS v4 → v3 after Hysteria2 deletion and Raft compaction", flush=True)
    finally:
        run("systemctl", "stop", *SERVICE)


if __name__ == "__main__":
    main(*(Path(path).resolve(strict=True) for path in sys.argv[1:]))
