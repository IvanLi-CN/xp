#!/usr/bin/env sh
# SS2022 acceptance runner: L1 harness, L2 reference-implementation interop, L3 stack.
#
#   L1/L3  cargo test --test ss2022_e2e -- --ignored --test-threads=1
#   L2     cargo test --test ss2022_interop -- --ignored --test-threads=1
#
# This script builds both binaries, starts the peers, and runs both suites. It
# fails closed: a missing peer or binary is an error, never a skipped layer.
#
# Prerequisites:
#   - Rust toolchain; the `xp` crate embeds web/dist, so build it first
#     (`cd web && bun install && bun run build`) unless it already exists.
#   - Docker with Compose v2 on a Linux host (the peers use host networking), or
#     XP_E2E_XRAY_BIN pointing at a local Xray 26.3.27 binary (macOS works then).
#   - Mihomo v1.19.29; downloaded and checksum-verified when XP_E2E_MIHOMO_BIN is
#     unset.
#
# Overrides: XP_E2E_SS_PORT, XP_E2E_XRAY_SS_SERVER_PORT, XP_E2E_XRAY_CLIENT_SOCKS,
#   XP_E2E_XRAY_CLIENT_BAD_SOCKS, XP_E2E_MIHOMO_MIXED_PORT, XP_E2E_MIHOMO_BIN,
#   XP_E2E_XRAY_BIN, XP_E2E_PROXY_BIN, XP_E2E_SS2022_LOG_DIR, XRAY_DOCKER_TAG.
#
# CI: the `ss2022-interop` job in .github/workflows/xray-e2e.yml runs this script.

set -eu

SCRIPT_DIR="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"
REPO_DIR="$(CDPATH= cd -- "$SCRIPT_DIR/../.." && pwd)"
ASSETS_DIR="$SCRIPT_DIR/ss2022"
cd "$REPO_DIR"

XRAY_DOCKER_TAG="${XRAY_DOCKER_TAG:-26.3.27}"
export XRAY_DOCKER_TAG

WORKDIR="$(mktemp -d "${TMPDIR:-/tmp}/xp-ss2022-interop.XXXXXX")"
COMPOSE_PROJECT="${XP_E2E_COMPOSE_PROJECT:-xp-ss2022-interop}"
export XP_E2E_COMPOSE_PROJECT="$COMPOSE_PROJECT"
XP_E2E_COMPOSE_STARTED=0
ALLOCATED_PORTS=" "

free_port() {
  python3 - <<'PY'
import socket
s = socket.socket()
s.bind(("127.0.0.1", 0))
print(s.getsockname()[1])
s.close()
PY
}

new_psk() {
  python3 -c 'import base64, os; print(base64.b64encode(os.urandom(16)).decode())'
}

# Assigns PORT with a loopback port no earlier call used.
assign_port() {
  while :; do
    candidate="$(free_port)"
    case "$ALLOCATED_PORTS" in
      *" $candidate "*) continue ;;
    esac
    ALLOCATED_PORTS="$ALLOCATED_PORTS$candidate "
    PORT="$candidate"
    return 0
  done
}

compose() {
  if docker compose version >/dev/null 2>&1; then
    docker compose -p "$COMPOSE_PROJECT" -f "$ASSETS_DIR/docker-compose.ss2022.yml" "$@"
  else
    docker-compose -p "$COMPOSE_PROJECT" -f "$ASSETS_DIR/docker-compose.ss2022.yml" "$@"
  fi
}

port_open() {
  python3 - "$1" <<'PY'
import socket
import sys
s = socket.socket()
s.settimeout(0.2)
try:
    s.connect(("127.0.0.1", int(sys.argv[1])))
except OSError:
    sys.exit(1)
else:
    sys.exit(0)
finally:
    s.close()
PY
}

# Fails when one allocated port is no longer free for both the TCP and UDP half
# of the listener that will bind it.
port_free() {
  python3 - "$1" <<'PY'
import socket
import sys

port = int(sys.argv[1])
for kind in (socket.SOCK_STREAM, socket.SOCK_DGRAM):
    probe = socket.socket(socket.AF_INET, kind)
    try:
        probe.bind(("127.0.0.1", port))
    except OSError:
        sys.exit(1)
    finally:
        probe.close()
PY
}

recheck_ports() {
  for port in "$XP_E2E_SS_PORT" "$XP_E2E_XRAY_SS_SERVER_PORT" \
    "$XP_E2E_XRAY_CLIENT_SOCKS" "$XP_E2E_XRAY_CLIENT_BAD_SOCKS" \
    "$XP_E2E_MIHOMO_MIXED_PORT"; do
    if ! port_free "$port"; then
      echo "allocated port 127.0.0.1:$port is no longer free for TCP and UDP" >&2
      exit 1
    fi
  done
}

wait_for_port() {
  name="$1"
  port="$2"
  attempt=0
  while ! port_open "$port"; do
    attempt=$((attempt + 1))
    if [ "$attempt" -gt 200 ]; then
      echo "$name did not listen on 127.0.0.1:$port" >&2
      exit 1
    fi
    sleep 0.1
  done
}

# Renders one template; extra arguments are KEY=VALUE overrides.
render() {
  template="$1"
  output="$2"
  shift 2
  python3 - "$template" "$output" "$@" <<'PY'
import os
import re
import sys

template, output = sys.argv[1], sys.argv[2]
overrides = dict(argument.split("=", 1) for argument in sys.argv[3:])
text = open(template, encoding="utf-8").read()


def replace(match):
    key = match.group(1)
    value = overrides.get(key, os.environ.get(key))
    if value is None:
        raise SystemExit(f"missing template value {key} for {template}")
    return value


open(output, "w", encoding="utf-8").write(
    re.sub(r"\$\{([A-Z0-9_]+)\}", replace, text)
)
PY
}

cleanup() {
  status=$?
  set +e
  if [ "$status" -ne 0 ]; then
    echo "ss2022 interop failed; peer logs follow" >&2
    for log in "$WORKDIR"/*.log; do
      [ -f "$log" ] || continue
      echo "==== $log" >&2
      tail -n 40 "$log" >&2
    done
    if [ "$XP_E2E_COMPOSE_STARTED" -eq 1 ]; then
      compose logs --no-color >"$WORKDIR/xray-compose.log" 2>&1 || true
    fi
    if [ -n "${XP_E2E_SS2022_LOG_DIR:-}" ]; then
      mkdir -p "$XP_E2E_SS2022_LOG_DIR"
      cp "$WORKDIR"/*.log "$XP_E2E_SS2022_LOG_DIR"/ 2>/dev/null
    fi
  fi
  if [ -n "${MIHOMO_PID:-}" ]; then
    kill "$MIHOMO_PID" 2>/dev/null
  fi
  if [ -f "$WORKDIR/xray.pids" ]; then
    while read -r pid; do
      kill "$pid" 2>/dev/null
    done <"$WORKDIR/xray.pids"
  fi
  if [ "$XP_E2E_COMPOSE_STARTED" -eq 1 ]; then
    compose down || true
  fi
  rm -rf "$WORKDIR"
  exit "$status"
}
trap cleanup EXIT INT TERM

echo "allocating peer ports..."
assign_port
XP_E2E_SS_PORT="$PORT"
assign_port
XP_E2E_XRAY_SS_SERVER_PORT="$PORT"
assign_port
XP_E2E_XRAY_CLIENT_SOCKS="$PORT"
assign_port
XP_E2E_XRAY_CLIENT_BAD_SOCKS="$PORT"
assign_port
XP_E2E_MIHOMO_MIXED_PORT="$PORT"
export XP_E2E_SS_PORT XP_E2E_XRAY_SS_SERVER_PORT XP_E2E_XRAY_CLIENT_SOCKS
export XP_E2E_XRAY_CLIENT_BAD_SOCKS XP_E2E_MIHOMO_MIXED_PORT

XP_E2E_SS_SERVER_PSK="${XP_E2E_SS_SERVER_PSK:-$(new_psk)}"
XP_E2E_SS_USER1_PSK="${XP_E2E_SS_USER1_PSK:-$(new_psk)}"
XP_E2E_SS_USER2_PSK="${XP_E2E_SS_USER2_PSK:-$(new_psk)}"
XP_E2E_SS_BAD_PSK="$(new_psk)"
XP_E2E_SS_PASSWORD="${XP_E2E_SS_SERVER_PSK}:${XP_E2E_SS_USER1_PSK}"
XP_E2E_XRAY_CLIENT_BAD_PASSWORD="${XP_E2E_SS_SERVER_PSK}:${XP_E2E_SS_BAD_PSK}"
export XP_E2E_SS_SERVER_PSK XP_E2E_SS_USER1_PSK XP_E2E_SS_USER2_PSK
export XP_E2E_SS_PASSWORD XP_E2E_XRAY_CLIENT_BAD_PASSWORD

echo "rendering peer configuration..."
recheck_ports
render "$ASSETS_DIR/xray-server.json" "$WORKDIR/xray-server.json"
render "$ASSETS_DIR/xray-client.json" "$WORKDIR/xray-client.json"
render "$ASSETS_DIR/xray-client.json" "$WORKDIR/xray-client-bad.json" \
  "XP_E2E_XRAY_CLIENT_SOCKS=$XP_E2E_XRAY_CLIENT_BAD_SOCKS" \
  "XP_E2E_SS_PASSWORD=$XP_E2E_XRAY_CLIENT_BAD_PASSWORD"
render "$ASSETS_DIR/mihomo.yaml" "$WORKDIR/mihomo.yaml"
python3 - "$WORKDIR/xray-server.json" "$WORKDIR/xray-client.json" \
  "$WORKDIR/xray-client-bad.json" <<'PY'
import json
import sys

for path in sys.argv[1:]:
    with open(path, encoding="utf-8") as handle:
        json.load(handle)
    print(f"rendered config is valid JSON: {path}")
PY
export XP_E2E_XRAY_SERVER_CONFIG="$WORKDIR/xray-server.json"
export XP_E2E_XRAY_CLIENT_CONFIG="$WORKDIR/xray-client.json"
export XP_E2E_XRAY_CLIENT_BAD_CONFIG="$WORKDIR/xray-client-bad.json"

echo "building xp and xp-proxy..."
cargo build --locked -p xp --bin xp
cargo build --locked -p xp-proxy --bin xp-proxy
PROXY_BIN="${XP_E2E_PROXY_BIN:-${CARGO_TARGET_DIR:-$REPO_DIR/target}/debug/xp-proxy}"
if [ ! -x "$PROXY_BIN" ]; then
  echo "missing xp-proxy binary at $PROXY_BIN" >&2
  exit 1
fi
XP_E2E_PROXY_BIN="$PROXY_BIN"
export XP_E2E_PROXY_BIN

echo "building the SS2022 test binaries..."
MANIFEST="$WORKDIR/cargo.json"
BUILD_LOG="$WORKDIR/cargo-build.log"
cargo test --locked --test ss2022_e2e --test ss2022_interop --no-run \
  --message-format=json >"$MANIFEST" 2>"$BUILD_LOG" || {
  cat "$BUILD_LOG" >&2
  exit 1
}
python3 - "$MANIFEST" "$WORKDIR" <<'PY'
import json
import pathlib
import sys

manifest = pathlib.Path(sys.argv[1])
output_dir = pathlib.Path(sys.argv[2])
wanted = {"ss2022_e2e", "ss2022_interop"}
paths = {}
for line in manifest.read_text().splitlines():
    try:
        record = json.loads(line)
    except json.JSONDecodeError:
        continue
    if record.get("reason") != "compiler-artifact":
        continue
    target = record.get("target", {})
    name = target.get("name")
    executable = record.get("executable")
    if name in wanted and "test" in target.get("kind", []) and executable:
        paths[name] = executable

missing = sorted(wanted - paths.keys())
if missing:
    raise SystemExit(f"missing compiled SS2022 test binaries: {', '.join(missing)}")
for name, executable in paths.items():
    (output_dir / name).write_text(executable)
PY
SS2022_E2E_BIN="$(cat "$WORKDIR/ss2022_e2e")"
SS2022_INTEROP_BIN="$(cat "$WORKDIR/ss2022_interop")"

run_suite() {
  suite="$1"
  shift
  started_at="$(date +%s)"
  echo "running ${suite}..."
  "$@"
  finished_at="$(date +%s)"
  echo "completed ${suite} in $((finished_at - started_at))s"
}

# L1/L3 need no reference peer: run them before anything external starts.
export RUST_TEST_THREADS="${RUST_TEST_THREADS:-1}"
run_suite ss2022-l1-l3 "$SS2022_E2E_BIN" --ignored --test-threads=1

echo "resolving reference implementations..."
if [ -n "${XP_E2E_XRAY_BIN:-}" ]; then
  XRAY_VERSION="$("$XP_E2E_XRAY_BIN" version 2>&1 | head -n 1)"
  case "$XRAY_VERSION" in
    *"$XRAY_DOCKER_TAG"*) ;;
    *)
      echo "XP_E2E_XRAY_BIN must be Xray $XRAY_DOCKER_TAG, got: $XRAY_VERSION" >&2
      exit 1
      ;;
  esac
  XRAY_MODE=local
else
  if docker compose version >/dev/null 2>&1 ||
    command -v docker-compose >/dev/null 2>&1; then
    XRAY_MODE=docker
  else
    echo "install Docker with Compose, or set XP_E2E_XRAY_BIN to Xray $XRAY_DOCKER_TAG" >&2
    exit 1
  fi
fi

if [ -z "${XP_E2E_MIHOMO_BIN:-}" ]; then
  XP_E2E_MIHOMO_BIN="$("$SCRIPT_DIR/install-mihomo-v1.19.29.sh")"
fi
if ! "$XP_E2E_MIHOMO_BIN" -v 2>&1 | grep -F "v1.19.29" >/dev/null; then
  echo "XP_E2E_MIHOMO_BIN must be Mihomo v1.19.29" >&2
  exit 1
fi
export XP_E2E_MIHOMO_BIN

echo "starting reference peers (${XRAY_MODE})..."
recheck_ports
if [ "$XRAY_MODE" = local ]; then
  "$XP_E2E_XRAY_BIN" run -c "$WORKDIR/xray-server.json" \
    >"$WORKDIR/xray-server.log" 2>&1 &
  echo "$!" >>"$WORKDIR/xray.pids"
  "$XP_E2E_XRAY_BIN" run -c "$WORKDIR/xray-client.json" \
    >"$WORKDIR/xray-client.log" 2>&1 &
  echo "$!" >>"$WORKDIR/xray.pids"
  "$XP_E2E_XRAY_BIN" run -c "$WORKDIR/xray-client-bad.json" \
    >"$WORKDIR/xray-client-bad.log" 2>&1 &
  echo "$!" >>"$WORKDIR/xray.pids"
else
  compose up -d
  XP_E2E_COMPOSE_STARTED=1
fi

mkdir -p "$WORKDIR/mihomo"
"$XP_E2E_MIHOMO_BIN" -d "$WORKDIR/mihomo" -f "$WORKDIR/mihomo.yaml" \
  >"$WORKDIR/mihomo.log" 2>&1 &
MIHOMO_PID=$!

wait_for_port xray-ss-server "$XP_E2E_XRAY_SS_SERVER_PORT"
wait_for_port xray-client "$XP_E2E_XRAY_CLIENT_SOCKS"
wait_for_port xray-client-bad "$XP_E2E_XRAY_CLIENT_BAD_SOCKS"
wait_for_port mihomo "$XP_E2E_MIHOMO_MIXED_PORT"

run_suite ss2022-l2 "$SS2022_INTEROP_BIN" --ignored --test-threads=1
echo "ss2022 interop passed"
