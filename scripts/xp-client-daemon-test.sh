#!/bin/sh
# Daemon gate: HTTP API, subscription import, endpoint select, core upgrade and rollback.
set -eu
ROOT=$(cd "$(dirname "$0")/.." && pwd)
BIN=${BIN:-$ROOT/target/x86_64-unknown-linux-musl/release}
NEW=${NEW_BIN:?set NEW_BIN to the version-override build directory}
[ -x "$BIN/xp-client" ] || { echo "missing $BIN/xp-client" >&2; exit 2; }
[ -x "$NEW/xp-client-9.9.9" ] || { echo "missing $NEW/xp-client-9.9.9" >&2; exit 2; }
WORK=/tmp/xpdaemon
rm -rf "$WORK"
mkdir -p "$WORK"
cd "$WORK"

# The core binds the control socket, so its directory belongs to the core's account whenever
# that account exists; a development host without it keeps the core as root and needs no
# ownership at all. The package sets up /var/run/xp-client the same way (ADR 0052).
mkdir -p run
if id xp-client >/dev/null 2>&1; then
  chown xp-client:xp-client run
  chmod 0750 run
fi

cleanup() {
  [ -n "${daemon_pid:-}" ] && kill "$daemon_pid" 2>/dev/null || true
  # The core shares the binary name, so it is identified by the socket it was told to use
  # instead of by name: a name match would also kill an unrelated dev build.
  pkill -f "$WORK/run/core.sock" 2>/dev/null || true
  ip link del xp0 2>/dev/null || true
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

b64url() {
  python3 -c 'import sys,base64; print(base64.urlsafe_b64encode(bytes.fromhex(sys.argv[1])).decode().rstrip("="))' "$1"
}

openssl genpkey -algorithm X25519 -out server.pem 2>/dev/null
openssl genpkey -algorithm X25519 -out client.pem 2>/dev/null
server_priv=$(openssl pkey -in server.pem -text -noout | sed -n '/^priv:/,/^pub:/p' | grep -v '^priv:\|^pub:' | tr -d ' :\n')
server_pub=$(openssl pkey -in server.pem -text -noout | sed -n '/^pub:/,$p' | grep -v '^pub:' | tr -d ' :\n')
client_priv=$(openssl pkey -in client.pem -text -noout | sed -n '/^priv:/,/^pub:/p' | grep -v '^priv:\|^pub:' | tr -d ' :\n')
uuid=$(cat /proc/sys/kernel/random/uuid)

cat > config.json <<EOF
{
  "schema_version": 1,
  "tun": { "name": "xp0", "mtu": 1420 },
  "limits": { "max_connections": 256, "tcp_buffer_kib": 8 },
  "dns": { "upstream": "1.1.1.1:53", "cache_entries": 512 },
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
EOF

cp "$BIN/xp-client" ./xp-client
./xp-client --role daemon --config config.json --control-socket "$WORK/run/core.sock" \
    --listen 127.0.0.1:6170 > daemon.log 2>&1 &
daemon_pid=$!
token=
for _ in $(seq 1 60); do
  # The token is published before the listener binds and before the core starts, so its
  # presence does not mean the API answers. Probe the endpoint itself: otherwise a bind
  # failure or a dead core surfaces as a bare curl abort with no log.
  if [ -s token ] &&
    curl --noproxy '*' -sf -o /dev/null -H "Authorization: Bearer $(cat token)" \
      http://127.0.0.1:6170/api/status; then
    token=$(cat token)
    break
  fi
  kill -0 "$daemon_pid" 2>/dev/null || break
  sleep 1
done
if [ -z "$token" ]; then
  echo "daemon API did not answer within 60s" >&2
  tail -20 daemon.log >&2
  exit 3
fi
base=http://127.0.0.1:6170
auth="Authorization: Bearer $token"

status=$(curl --noproxy '*' -sS -H "$auth" "$base/api/status")
echo "status=$status"
python3 -c 'import json,sys; s=json.loads(sys.argv[1]); assert s["ok"]; assert s["core"]["version"]=="0.1.0"; assert s["counters"]["since"], s; assert s["counters"]["reset_at"] is None, s; assert "rules" not in s["routing"] and "subscription_rules" not in s["routing"], s; print("status_ok")' "$status"
routing=$(curl --noproxy '*' -sS -H "$auth" "$base/api/routing")
python3 -c 'import json,sys; r=json.loads(sys.argv[1]); assert r["ok"] and r["mode"]=="global" and r["rules"]==[], r; print("routing_get_ok")' "$routing"
pid1=$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["core"]["pid"])' "$status")

python3 - <<PY
import json
profile = '''proxies:
  - name: imported
    type: vless
    server: 127.0.0.1
    port: 24443
    uuid: $uuid
    tls: true
    servername: example.com
    network: xhttp
    xhttp-opts:
      path: /xp-xhttp
    reality-opts:
      public-key: $(b64url "$server_pub")
      short-id: "0123456789abcdef"
rules:
  - DOMAIN,example.com,PROXY
'''
open("import.json", "w").write(json.dumps({"kind": "mihomo", "text": profile}))
PY
imported=$(curl --noproxy '*' -sS -H "$auth" -H 'Content-Type: application/json' \
    --data @import.json "$base/api/import")
echo "import=$imported"
selected=$(python3 -c 'import json,sys; s=json.loads(sys.argv[1]); assert s["ok"] and s["imported"]==1; print(s["selected"])' "$imported")
routing=$(curl --noproxy '*' -sS -H "$auth" "$base/api/routing")
python3 -c 'import json,sys; r=json.loads(sys.argv[1]); assert r["subscription_rules_count"]==1, r; print("routing_import_ok")' "$routing"
curl --noproxy '*' -sS -H "$auth" -H 'Content-Type: application/json' \
    --data "{\"id\":\"$selected\"}" "$base/api/select" > select.json
echo "select=$(cat select.json)"
status=$(curl --noproxy '*' -sS -H "$auth" "$base/api/status")
python3 -c 'import json,sys; s=json.loads(sys.argv[1]); assert s["core"]["pid"]==int(sys.argv[2]), s; assert s["config"]["selected"]==sys.argv[3], s; print("hot_swap_ok")' "$status" "$pid1" "$selected"

sha=$(sha256sum "$NEW/xp-client-9.9.9" | cut -d' ' -f1)
upgraded=$(curl --noproxy '*' -sS -H "$auth" -H 'Content-Type: application/json' \
    --data "{\"binary\":\"$NEW/xp-client-9.9.9\",\"sha256\":\"$sha\"}" "$base/api/upgrade")
echo "upgrade=$upgraded"
python3 -c 'import json,sys; s=json.loads(sys.argv[1]); assert s["ok"] and s["report"]["version"]=="9.9.9", s' "$upgraded"

status=$(curl --noproxy '*' -sS -H "$auth" "$base/api/status")
python3 -c 'import json,sys; s=json.loads(sys.argv[1]); assert s["core"]["version"]=="9.9.9", s; assert s["core"]["pid"]!=int(sys.argv[2]), s; assert s["counters"]["reset_at"], s; print("upgraded_status_ok")' "$status" "$pid1"

bad=$(curl --noproxy '*' -sS -H "$auth" -H 'Content-Type: application/json' \
    --data "{\"binary\":\"$NEW/xp-client-9.9.9\",\"sha256\":\"deadbeef\"}" "$base/api/upgrade")
echo "bad_sha=$bad"
python3 -c 'import json,sys; s=json.loads(sys.argv[1]); assert not s["ok"] and not s["report"]["rolled_back"], s' "$bad"

printf '#!/bin/sh\nexit 1\n' > bad-core
chmod +x bad-core
bad_sha=$(sha256sum bad-core | cut -d' ' -f1)
rolled=$(curl --noproxy '*' -sS -H "$auth" -H 'Content-Type: application/json' \
    --data "{\"binary\":\"$WORK/bad-core\",\"sha256\":\"$bad_sha\"}" "$base/api/upgrade")
echo "rollback=$rolled"
python3 -c 'import json,sys; s=json.loads(sys.argv[1]); assert not s["ok"] and s["report"]["rolled_back"], s' "$rolled"

status=$(curl --noproxy '*' -sS -H "$auth" "$base/api/status")
python3 -c 'import json,sys; s=json.loads(sys.argv[1]); assert s["core"]["version"]=="9.9.9", s; print("rollback_status_ok")' "$status"
echo "DAEMON_GATE_OK"
