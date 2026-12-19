#!/bin/sh
# Refresh gate: the daemon pulls its subscription on schedule, and a pull that fails keeps
# the endpoint set it already installed.
# The last phase serves a cluster projection instead of a feed, where an empty answer is
# authoritative and must stop the core rather than keep a withdrawn exit.
set -eu
ROOT=$(cd "$(dirname "$0")/.." && pwd)
BIN=${BIN:-$ROOT/target/x86_64-unknown-linux-musl/release}
FEED_PORT=${FEED_PORT:-18099}
# The schedule floor is 60 s, so this gate spends two windows of that length.
INTERVAL=60
[ -x "$BIN/xp-client" ] || { echo "missing $BIN/xp-client" >&2; exit 2; }
WORK=$(mktemp -d /tmp/xprefresh.XXXXXX)
mkdir -p "$WORK/feed" "$WORK/run"
exec 9>/tmp/xp-client-gates.lock
flock 9
cd "$WORK"

wait_for_tcp() {
  for _ in $(seq 1 100); do
    python3 - "$1" "$2" 2>/dev/null <<'PY' && return 0
import socket, sys
sock = socket.socket()
sock.settimeout(0.5)
sock.connect((sys.argv[1], int(sys.argv[2])))
PY
    sleep 0.1
  done
  return 1
}

# The core binds the control socket, so its directory belongs to the core's account whenever
# that account exists (the package creates /var/run/xp-client the same way, ADR 0052).
if id xp-client >/dev/null 2>&1; then
  chown xp-client:xp-client "$WORK/run"
  chmod 0750 "$WORK/run"
fi

cleanup() {
  [ -n "${daemon_pid:-}" ] && kill "$daemon_pid" 2>/dev/null || true
  [ -n "${http_pid:-}" ] && kill "$http_pid" 2>/dev/null || true
  # The core shares the binary name, so it is matched by the socket it was told to use.
  pkill -f "$WORK/run/core.sock" 2>/dev/null || true
  ip link del xp0 2>/dev/null || true
  rm -rf "$WORK"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

b64url() {
  python3 -c 'import sys,base64; print(base64.urlsafe_b64encode(bytes.fromhex(sys.argv[1])).decode().rstrip("="))' "$1"
}

openssl genpkey -algorithm X25519 -out server.pem 2>/dev/null
openssl genpkey -algorithm X25519 -out client.pem 2>/dev/null
server_pub=$(openssl pkey -in server.pem -text -noout | sed -n '/^pub:/,$p' | grep -v '^pub:' | tr -d ' :\n')
client_priv=$(openssl pkey -in client.pem -text -noout | sed -n '/^priv:/,/^pub:/p' | grep -v '^priv:\|^pub:' | tr -d ' :\n')
uuid=$(cat /proc/sys/kernel/random/uuid)

# One feed entry per name. A grow that reorders the list proves the selection follows the
# endpoint name and address rather than the ordinal that happened to be first.
profile() {
  {
    echo "proxies:"
    for name in "$@"; do
      cat <<EOF
  - name: $name
    type: vless
    server: 127.0.0.1
    port: 24443
    uuid: $uuid
    tls: true
    network: xhttp
    servername: example.com
    reality-opts:
      public-key: $(b64url "$server_pub")
      short-id: 0123456789abcdef
    xhttp-opts:
      path: /xp-xhttp
EOF
    done
  } > feed/sub.yaml
}

profile alpha
(cd feed && exec python3 -m http.server "$FEED_PORT" --bind 127.0.0.1) > http.log 2>&1 &
http_pid=$!
wait_for_tcp 127.0.0.1 "$FEED_PORT" || { echo "feed server did not start" >&2; exit 3; }

cat > config.json <<EOF
{
  "schema_version": 1,
  "wan_iface": null,
  "tun": { "name": "xp0", "mtu": 1420 },
  "limits": { "max_connections": 64, "tcp_buffer_kib": 8 },
  "dns": { "upstream": "1.1.1.1:53", "cache_entries": 64 },
  "endpoints": [
    {
      "id": "seed",
      "name": "alpha",
      "server": {
        "address": "127.0.0.1:24443",
        "transport": {
          "kind": "reality",
          "server_name": "example.com",
          "server_public_key": "$(b64url "$server_pub")",
          "private_key": "$(b64url "$client_priv")",
          "short_id": "0123456789abcdef",
          "path": "/xp-xhttp",
          "uuid": "$uuid"
        }
      }
    }
  ],
  "selected": "seed",
  "subscription": {
    "url": "http://127.0.0.1:$FEED_PORT/sub.yaml",
    "updated_at": "2026-01-01T00:00:00Z",
    "interval_secs": $INTERVAL
  }
}
EOF

# The core drops to its own account and must be able to exec the installed path, so the gate
# stages the binary somewhere that account can reach instead of running it out of the
# root-only build tree (the daemon gate does the same).
cp "$BIN/xp-client" ./xp-client
ip link del xp0 2>/dev/null || true
./xp-client --role daemon --config config.json --control-socket "$WORK/run/core.sock" \
    --listen 127.0.0.1:6170 > daemon.log 2>&1 &
daemon_pid=$!

token=
for _ in $(seq 1 60); do
  if [ -s token ]; then
    token=$(cat token)
    break
  fi
  kill -0 "$daemon_pid" 2>/dev/null || break
  sleep 1
done
if [ -z "$token" ]; then
  echo "daemon did not publish its API token within 60s" >&2
  tail -20 daemon.log >&2
  exit 3
fi
base=http://127.0.0.1:6170
auth="Authorization: Bearer $token"

status_body() {
  curl --noproxy '*' -sS --max-time 5 --connect-timeout 2 -H "$auth" "$base/api/status"
}

# `wait_for <label> <python condition> <seconds> [extra argv]`: the condition sees the
# status document as `status` and an optional `extra`.
wait_for() {
  label=$1
  condition=$2
  budget=$3
  extra=${4:-}
  i=0
  body=
  while [ "$i" -lt "$budget" ]; do
    body=$(status_body || true)
    if [ -n "$body" ] && python3 -c "
import json, sys
status = json.loads(sys.argv[1])
extra = sys.argv[2] if len(sys.argv) > 2 else ''
sys.exit(0 if ($condition) else 1)
" "$body" "$extra"; then
      echo "  ok: $label"
      return 0
    fi
    i=$((i + 1))
    sleep 1
  done
  echo "timed out after ${budget}s: $label" >&2
  echo "$body" >&2
  tail -20 daemon.log >&2
  exit 1
}

names='[e["name"] for e in status["config"]["endpoints"]]'
stamp='status["config"]["subscription"]["updated_at"]'

# The stored document is stale, so the timer fires at startup instead of a whole interval in.
wait_for "stale feed pulled at startup" "$stamp != '2026-01-01T00:00:00Z'" 30
wait_for "startup pull left one endpoint" "len(status['config']['endpoints']) == 1" 5

# A second tug of the feed replaces the set, which is what a schedule is for. Beta is first,
# so a selection reset to the first entry would not land on alpha.
profile beta alpha
wait_for "grown feed installed" "len(status['config']['endpoints']) == 2" $((INTERVAL + 30))
wait_for "selection survived the pull" \
  "[e['name'] for e in status['config']['endpoints'] if e['id'] == status['config']['selected']] == ['alpha']" 5

# With the feed gone the next attempt must fail and leave the installed set alone.
# The stamp is read here, after the last success, or the check below compares against the
# startup pull instead of the one the failure has to preserve.
installed=$(status_body | python3 -c 'import json, sys
print(json.load(sys.stdin)["config"]["subscription"]["updated_at"])')
kill "$http_pid"
http_pid=
wait_for "failed pull reported" "status['config']['subscription']['last_error']" $((INTERVAL + 30))
wait_for "failed pull kept the endpoints" "sorted($names) == ['alpha', 'beta']" 5
wait_for "failed pull kept the stamp" "$stamp == '$installed'" 5
wait_for "core still active" "status['core']['ok'] and status['core']['state'] == 'active'" 5

# The page stores the cycle over the API, so the floor and the replan are gate material too.
code=$(curl --noproxy '*' -sS -o interval.json -w '%{http_code}' -X PUT \
  -H "$auth" -H 'Content-Type: application/json' \
  -d '{"interval_secs": 30}' "$base/api/subscription")
if [ "$code" != 400 ]; then
  echo "  FAIL: a 30 s cycle was accepted ($code): $(cat interval.json)" >&2
  exit 1
fi
echo "  ok: a cycle below the floor is rejected"

before_due=$(status_body | python3 -c 'import json, sys; print(json.load(sys.stdin)["config"]["subscription"]["next_due_at"] or "")')
code=$(curl --noproxy '*' -sS -o interval.json -w '%{http_code}' -X PUT \
  -H "$auth" -H 'Content-Type: application/json' \
  -d '{"interval_secs": 7200}' "$base/api/subscription")
if [ "$code" != 200 ]; then
  echo "  FAIL: a stored cycle was refused ($code): $(cat interval.json)" >&2
  exit 1
fi
echo "  ok: a stored cycle is accepted"
wait_for "the cycle reaches the status" \
  "status['config']['subscription']['interval_secs'] == 7200" 5
wait_for "a deadline follows the stored cycle" \
  "status['config']['subscription']['next_due_at'] and status['config']['subscription']['next_due_at'] != '$before_due'" 5

# A cluster projection is authoritative about the set: it replaces the feed's entries, the
# operator's stored cycle still wins over the cluster's suggestion, and an empty answer stops
# the core instead of keeping an exit the cluster just withdrew.
psk=$(python3 -c 'import base64; print(base64.b64encode(bytes(range(16))).decode())')
projection() {
  generation=$1
  body=$2
  cat > feed/projection.json <<EOF
{"schema_version": 1, "generation": "$generation", "endpoints": [$body],
 "policy": {"interval_secs": 1800, "preferred_selected": "$3", "names": {}},
 "quota": {"read_only": true, "usage_included": false, "limits": []}}
EOF
}
entry() {
  echo "{\"id\": \"$1\", \"name\": \"$2\", \"address\": \"127.0.0.1:65000\", \"transport\": {\"kind\": \"ss2022\", \"server_psk\": \"$psk\", \"user_psk\": \"$psk\"}}"
}

projection g1 "$(entry proj-1 proj-one)" proj-1
(cd feed && exec python3 -m http.server "$FEED_PORT" --bind 127.0.0.1) > http.log 2>&1 &
http_pid=$!
if ! wait_for_tcp 127.0.0.1 "$FEED_PORT" ||
  ! curl --noproxy '*' -sf --max-time 5 "http://127.0.0.1:$FEED_PORT/projection.json" > /dev/null 2>&1; then
  echo "the feed is not serving the projection" >&2
  exit 4
fi

install_projection() {
  code=$(curl --noproxy '*' -sS -o install.json -w '%{http_code}' -X POST \
    -H "$auth" -H 'Content-Type: application/json' \
    -d "{\"url\": \"http://127.0.0.1:$FEED_PORT/projection.json\"}" "$base/api/subscription")
  if [ "$code" != 200 ]; then
    echo "projection install failed with $code" >&2
    cat install.json >&2
    exit 5
  fi
}

install_projection
wait_for "projection replaced the feed set" "$names == ['proj-one']" 10
wait_for "projection generation is reported" \
  "status['config']['subscription']['generation'] == 'g1'" 5
wait_for "the operator cycle still wins over the cluster's" \
  "status['config']['subscription']['interval_secs'] == 7200" 5
wait_for "the core runs on the projection" \
  "status['core']['ok'] and status['core']['state'] == 'active'" 10

projection g2 "" ""
install_projection
wait_for "an empty projection emptied the set" "status['config']['endpoints'] == []" 10
if ! python3 -c 'import json; raise SystemExit(0 if json.load(open("install.json"))["imported"] == 0 else 1)'; then
  echo "an empty projection did not install as an empty set" >&2
  cat install.json >&2
  exit 6
fi
echo "  ok: an empty projection installs as an empty set"
wait_for "an empty projection stopped the core" "not status['core']" 20

# The projection prefers the second entry, so a client that pins the first would be caught.
projection g3 "$(entry proj-first first),$(entry proj-2 proj-two)" proj-2
install_projection
wait_for "endpoints came back" "sorted($names) == ['first', 'proj-two']" 20
wait_for "cluster preference chose its endpoint" \
  "status['config']['selected'] == 'proj-2'" 5
wait_for "the restarted core is active" \
  "status['core']['ok'] and status['core']['state'] == 'active'" 20

echo "refresh-e2e: PASS"
