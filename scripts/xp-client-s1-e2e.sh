#!/bin/sh
# S1 end-to-end gate: TUN -> smoltcp -> REALITY -> xp-proxy -> local HTTP server.
set -eu
ROOT=$(cd "$(dirname "$0")/.." && pwd)
BIN=${BIN:-$ROOT/target/x86_64-unknown-linux-musl/release}
[ -x "$BIN/xp-client" ] || { echo "missing $BIN/xp-client" >&2; exit 2; }
[ -x "$BIN/xp-proxy" ] || { echo "missing $BIN/xp-proxy" >&2; exit 2; }
WORK=$(mktemp -d /tmp/s1e2e.XXXXXX)
exec 9>/tmp/xp-client-gates.lock
flock 9
cd "$WORK"

wait_for_http() {
  for _ in $(seq 1 100); do
    ip netns exec xp-s1 python3 - "$1" "$2" 2>/dev/null <<'PY' && return 0
import socket, sys
sock = socket.socket()
sock.settimeout(0.5)
sock.connect((sys.argv[1], int(sys.argv[2])))
PY
    sleep 0.1
  done
  return 1
}

b64url() {
  python3 -c 'import sys,base64; print(base64.urlsafe_b64encode(bytes.fromhex(sys.argv[1])).decode().rstrip("="))' "$1"
}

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

wait_for_tun() {
  for _ in $(seq 1 100); do
    [ -d "/sys/class/net/$1" ] && return 0
    sleep 0.1
  done
  return 1
}

openssl genpkey -algorithm X25519 -out server.pem 2>/dev/null
openssl genpkey -algorithm X25519 -out client.pem 2>/dev/null
server_priv=$(openssl pkey -in server.pem -text -noout | sed -n '/^priv:/,/^pub:/p' | grep -v '^priv:\|^pub:' | tr -d ' :\n')
server_pub=$(openssl pkey -in server.pem -text -noout | sed -n '/^pub:/,$p' | grep -v '^pub:' | tr -d ' :\n')
client_priv=$(openssl pkey -in client.pem -text -noout | sed -n '/^priv:/,/^pub:/p' | grep -v '^priv:\|^pub:' | tr -d ' :\n')
uuid=$(cat /proc/sys/kernel/random/uuid)
short_id=0123456789abcdef

cat > snapshot.json <<EOF
{
  "protocol_version": 4,
  "generation": 1,
  "listeners": [
    {
      "protocol": "vless_xhttp",
      "bind": "10.99.1.2:24443",
      "endpoint_id": "e1",
      "path": "/xp-xhttp",
      "reality": {
        "dest": "10.99.0.1:18080",
        "server_names": ["example.com"],
        "short_ids": ["$short_id"],
        "private_key": "$(b64url "$server_priv")"
      }
    }
  ],
  "users": [{ "uuid": "$uuid", "user_id": "u1" }],
  "memberships": [{ "user_id": "u1", "endpoint_id": "e1" }]
}
EOF

cat > client.json <<EOF
{
  "schema_version": 1,
  "wan_iface": null,
  "tun": { "name": "xp0", "mtu": 1420 },
  "limits": { "max_connections": 256, "tcp_buffer_kib": 8 },
  "dns": { "upstream": "1.1.1.1:53", "cache_entries": 512 },
  "server": {
    "address": "10.99.1.2:24443",
    "transport": {
      "kind": "reality",
      "server_name": "example.com",
      "server_public_key": "$(b64url "$server_pub")",
      "private_key": "$(b64url "$client_priv")",
      "short_id": "$short_id",
      "path": "/xp-xhttp",
      "uuid": "$uuid"
    }
  }
}
EOF

cleanup() {
  kill ${CL:-} ${PX:-} ${HTTP:-} 2>/dev/null || true
  wait 2>/dev/null || true
  ip link del xp0 2>/dev/null || true
  ip netns del xp-s1 2>/dev/null || true
  ip link del veth-root 2>/dev/null || true
  # Host-global and shared with the gates that run after this one, so it goes back.
  if [ -n "${saved_rp_filter_all:-}" ]; then
    sysctl -qw "net.ipv4.conf.all.rp_filter=$saved_rp_filter_all" 2>/dev/null || true
  fi
  rm -rf "$WORK"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

printf 's1-e2e-ok\n' > hello.txt

# The server lives in its own netns: 10.99.0.1 is the fake internet address the
# client routes into xp0, while xp-proxy reaches it locally inside the namespace.
ip netns del xp-s1 2>/dev/null || true
ip link del veth-root 2>/dev/null || true
ip link del xp0 2>/dev/null || true
ip addr del 10.99.0.1/32 dev lo 2>/dev/null || true
ip netns add xp-s1
ip link add veth-root type veth peer name veth-srv
ip link set veth-srv netns xp-s1
ip addr add 10.99.1.1/24 dev veth-root
ip link set veth-root up
ip -n xp-s1 addr add 10.99.1.2/24 dev veth-srv
ip -n xp-s1 link set veth-srv up
ip -n xp-s1 link set lo up
ip -n xp-s1 addr add 10.99.0.1/32 dev lo
ip netns exec xp-s1 python3 -m http.server 18080 --bind 10.99.0.1 > http.log 2>&1 &
HTTP=$!
wait_for_http 10.99.0.1 18080 || { echo "origin HTTP server did not start" >&2; exit 3; }
ip netns exec xp-s1 "$BIN/xp-proxy" --snapshot "$WORK/snapshot.json" \
    --control-socket "$WORK/px.sock" > px.log 2>&1 &
PX=$!
wait_for_tcp 10.99.1.2 24443 || { echo "xp-proxy did not start listening" >&2; cat px.log >&2; exit 3; }
"$BIN/xp-client" --role core --config client.json --control-socket "$WORK/client.sock" > client.log 2>&1 &
CL=$!
wait_for_tun xp0 || { echo "xp0 did not appear" >&2; tail -20 client.log >&2; exit 3; }
ip route replace 10.99.0.1/32 dev xp0
saved_rp_filter_all=$(sysctl -n net.ipv4.conf.all.rp_filter)
sysctl -qw net.ipv4.conf.all.rp_filter=0 net.ipv4.conf.xp0.rp_filter=0 2>/dev/null || true
ip route get 10.99.0.1 | grep -q 'dev xp0' || { echo "route does not use xp0" >&2; exit 3; }

status=0
body=$(curl --noproxy '*' -sS --max-time 15 http://10.99.0.1:18080/hello.txt) || status=$?
echo "curl_status=$status body=$body"
echo "--- client.log ---"
tail -5 client.log || true
echo "--- px.log ---"
tail -5 px.log || true
python3 - "$WORK/client.sock" <<'PY'
import json, socket, struct, sys
sock = socket.socket(socket.AF_UNIX)
sock.settimeout(10)
sock.connect(sys.argv[1])
body = json.dumps({"protocol_version": 1, "request_id": 1,
                   "operation": {"kind": "status"}}).encode()
sock.sendall(struct.pack(">I", len(body)) + body)
def read_exact(count):
    data = b""
    while len(data) < count:
        chunk = sock.recv(count - len(data))
        if not chunk:
            raise AssertionError("control socket closed")
        data += chunk
    return data
size = struct.unpack(">I", read_exact(4))[0]
data = read_exact(size)
reply = json.loads(data)
print("status=" + json.dumps(reply))
assert reply["ok"] and reply["metrics"]["connections_total"] >= 1
assert reply["metrics"]["bytes_to_lan"] > 0
PY

[ "$status" = 0 ] && [ "$body" = "s1-e2e-ok" ]
