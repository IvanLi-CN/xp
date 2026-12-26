#!/bin/sh
# Routing gate: TUN -> smoltcp -> {PROXY, DIRECT, REJECT} through real xp-client/xp-proxy.
#
# Runs the client behind a LAN namespace so the policy rule steers LAN traffic into xp0 while
# the core's own direct dials follow the main route to the origin. A real xp-proxy listener
# remains the proxy path; the origin reports the peer address so proxy and direct are distinct.
set -eu
exec 9>/tmp/xp-client-gates.lock
flock 9
ROOT=$(cd "$(dirname "$0")/.." && pwd)
BIN=${BIN:-$ROOT/target/x86_64-unknown-linux-musl/release}
[ -x "$BIN/xp-client" ] || { echo "missing $BIN/xp-client" >&2; exit 2; }
[ -x "$BIN/xp-proxy" ] || { echo "missing $BIN/xp-proxy" >&2; exit 2; }
WORK=$(mktemp -d /tmp/routing-e2e.XXXXXX)
cd "$WORK"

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

wait_for_control() {
  for _ in $(seq 1 100); do
    [ -S "$1" ] && python3 "$WORK/ctl.py" "$1" status >/dev/null 2>&1 && return 0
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
server_json="{
  \"kind\": \"reality\",
  \"server_name\": \"example.com\",
  \"server_public_key\": \"$(b64url "$server_pub")\",
  \"private_key\": \"$(b64url "$client_priv")\",
  \"short_id\": \"$short_id\",
  \"path\": \"/xp-xhttp\",
  \"uuid\": \"$uuid\"
}"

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

write_config() {
  file=$1
  mode=$2
  include_server=$3
  rules=$4
  {
    printf '{\n'
    printf '  "schema_version": 1,\n'
    printf '  "wan_iface": null,\n'
    printf '  "tun": { "name": "xp0", "mtu": 1420 },\n'
    printf '  "limits": { "max_connections": 256, "tcp_buffer_kib": 8 },\n'
    printf '  "dns": { "upstream": "1.1.1.1:53", "cache_entries": 512 },\n'
    if [ "$include_server" = yes ]; then
      printf '  "server": { "address": "10.99.1.2:24443", "transport": %s },\n' "$server_json"
    fi
    printf '  "routing": { "mode": "%s", "rules": %s }\n' "$mode" "$rules"
    printf '}\n'
  } > "$file"
}

write_config client-global.json global yes '[]'
write_config client-rule-first.json rule yes '["IP-CIDR,10.99.0.0/24,DIRECT", "IP-CIDR,10.99.0.0/24,PROXY"]'
write_config client-rule-reject.json rule no '["IP-CIDR,10.99.0.0/24,REJECT"]'
write_config client-rule-proxy.json rule yes '["IP-CIDR,10.99.0.0/24,PROXY"]'
cat > client-direct.json <<'EOF'
{
  "schema_version": 1,
  "wan_iface": null,
  "tun": { "name": "xp0", "mtu": 1420 },
  "limits": { "max_connections": 256, "tcp_buffer_kib": 8 },
  "dns": { "upstream": "1.1.1.1:53", "cache_entries": 512 },
  "routing": { "mode": "direct", "rules": [] }
}
EOF

cat > client-rule-group-direct.json <<EOF
{
  "schema_version": 1,
  "wan_iface": null,
  "tun": { "name": "xp0", "mtu": 1420 },
  "limits": { "max_connections": 256, "tcp_buffer_kib": 8 },
  "dns": { "upstream": "1.1.1.1:53", "cache_entries": 512 },
  "server": { "address": "10.99.1.2:24443", "transport": $server_json },
  "routing": {
    "mode": "rule",
    "rules": ["IP-CIDR,10.99.0.0/24,Choose"],
    "proxy_groups": [
      { "name": "Choose", "type": "select", "proxies": ["PROXY", "DIRECT"] }
    ],
    "group_selections": { "Choose": "DIRECT" }
  }
}
EOF
cat > client-rule-group-proxy.json <<EOF
{
  "schema_version": 1,
  "wan_iface": null,
  "tun": { "name": "xp0", "mtu": 1420 },
  "limits": { "max_connections": 256, "tcp_buffer_kib": 8 },
  "dns": { "upstream": "1.1.1.1:53", "cache_entries": 512 },
  "server": { "address": "10.99.1.2:24443", "transport": $server_json },
  "routing": {
    "mode": "rule",
    "rules": ["IP-CIDR,10.99.0.0/24,Choose"],
    "proxy_groups": [
      { "name": "Choose", "type": "select", "proxies": ["PROXY", "DIRECT"] }
    ],
    "group_selections": { "Choose": "PROXY" }
  }
}
EOF

cat > origin.py <<'PY'
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def do_GET(self):
        body = f"peer={self.client_address[0]}\n".encode()
        self.send_response(200)
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(body)
    def log_message(self, *_args):
        pass

server = ThreadingHTTPServer(("10.99.0.1", 18080), Handler)
server.serve_forever()
PY

cat > ctl.py <<'PY'
import json, socket, struct, sys

path = sys.argv[1]
mode = sys.argv[2]

def frame(payload):
    return struct.pack(">I", len(payload)) + payload

def read_frame(sock):
    def exact(n):
        data = b""
        while len(data) < n:
            chunk = sock.recv(n - len(data))
            if not chunk:
                raise AssertionError("control socket closed")
            data += chunk
        return data
    size = struct.unpack(">I", exact(4))[0]
    return json.loads(exact(size))

def request(operation):
    sock = socket.socket(socket.AF_UNIX)
    sock.settimeout(20)
    sock.connect(path)
    sock.sendall(frame(json.dumps({
        "protocol_version": 1,
        "request_id": 1,
        "operation": operation,
    }).encode()))
    reply = read_frame(sock)
    sock.close()
    if not reply.get("ok"):
        raise AssertionError(reply)
    return reply

if mode == "status":
    print(json.dumps(request({"kind": "status"})))
elif mode == "prepare":
    with open(sys.argv[3]) as source:
        snapshot = json.load(source)
    prepared = request({"kind": "prepare", "snapshot": snapshot})
    activated = request({"kind": "activate", "generation": prepared["generation"]})
    print(json.dumps({"prepare": prepared["generation"], "activate": activated["state"]}))
else:
    raise SystemExit(f"unknown mode {mode}")
PY

cleanup() {
  kill ${CL:-} ${PX:-} ${HTTP:-} 2>/dev/null || true
  wait 2>/dev/null || true
  while ip rule del from 10.20.0.0/24 lookup 100 2>/dev/null; do :; done
  ip route flush table 100 2>/dev/null || true
  ip route del 10.99.0.1/32 2>/dev/null || true
  iptables -D FORWARD -i lan-root -j ACCEPT 2>/dev/null || true
  iptables -D FORWARD -o lan-root -j ACCEPT 2>/dev/null || true
  ip netns del xp-s1 2>/dev/null || true
  ip netns del xp-lan 2>/dev/null || true
  ip link del veth-root 2>/dev/null || true
  ip link del lan-root 2>/dev/null || true
  ip link del xp0 2>/dev/null || true
  if [ -n "${saved_ip_forward:-}" ]; then
    sysctl -qw "net.ipv4.ip_forward=$saved_ip_forward" 2>/dev/null || true
  fi
  if [ -n "${saved_rp_filter_all:-}" ]; then
    sysctl -qw "net.ipv4.conf.all.rp_filter=$saved_rp_filter_all" 2>/dev/null || true
  fi
  rm -rf "$WORK"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

# Server namespace: the origin and the real xp-proxy listener.
ip netns del xp-s1 2>/dev/null || true
ip netns del xp-lan 2>/dev/null || true
ip link del veth-root 2>/dev/null || true
ip link del lan-root 2>/dev/null || true
ip link del xp0 2>/dev/null || true
ip netns add xp-s1
ip link add veth-root type veth peer name veth-srv
ip link set veth-srv netns xp-s1
ip addr add 10.99.1.1/24 dev veth-root
ip link set veth-root up
ip -n xp-s1 addr add 10.99.1.2/24 dev veth-srv
ip -n xp-s1 link set veth-srv up
ip -n xp-s1 link set lo up
ip -n xp-s1 addr add 10.99.0.1/32 dev lo
ip route del 10.99.0.1/32 2>/dev/null || true
ip route add 10.99.0.1/32 via 10.99.1.2 dev veth-root
ip netns exec xp-s1 python3 "$WORK/origin.py" > http.log 2>&1 &
HTTP=$!
wait_for_tcp 10.99.0.1 18080 || { echo "origin did not start" >&2; cat http.log >&2; exit 3; }
ip netns exec xp-s1 "$BIN/xp-proxy" --snapshot "$WORK/snapshot.json" \
    --control-socket "$WORK/px.sock" > px.log 2>&1 &
PX=$!
wait_for_tcp 10.99.1.2 24443 || { echo "xp-proxy did not start" >&2; cat px.log >&2; exit 3; }

# LAN namespace.
ip netns add xp-lan
ip link add lan-root type veth peer name lan-cli
ip link set lan-cli netns xp-lan
ip addr add 10.20.0.1/24 dev lan-root
ip link set lan-root up
ip -n xp-lan addr add 10.20.0.2/24 dev lan-cli
ip -n xp-lan link set lan-cli up
ip -n xp-lan link set lo up
ip -n xp-lan route add default via 10.20.0.1
saved_ip_forward=$(sysctl -n net.ipv4.ip_forward)
saved_rp_filter_all=$(sysctl -n net.ipv4.conf.all.rp_filter)
sysctl -qw net.ipv4.ip_forward=1
sysctl -qw net.ipv4.conf.all.rp_filter=0
sysctl -qw net.ipv4.conf.lan-root.rp_filter=0 2>/dev/null || true
iptables -I FORWARD 1 -i lan-root -j ACCEPT
iptables -I FORWARD 1 -o lan-root -j ACCEPT

"$BIN/xp-client" --role core --config client-global.json --control-socket "$WORK/client.sock" > client.log 2>&1 &
CL=$!
for _ in $(seq 1 100); do
  [ -d /sys/class/net/xp0 ] && break
  sleep 0.1
done
[ -d /sys/class/net/xp0 ] || { echo "xp0 did not appear" >&2; tail -20 client.log >&2; exit 3; }
sysctl -qw net.ipv4.conf.xp0.rp_filter=0 2>/dev/null || true
while ip rule del from 10.20.0.0/24 lookup 100 2>/dev/null; do :; done
ip route flush table 100 2>/dev/null || true
ip rule add from 10.20.0.0/24 lookup 100
ip route add default dev xp0 table 100
wait_for_control "$WORK/client.sock" || { echo "control socket did not become ready" >&2; tail -20 client.log >&2; exit 3; }

fetch() {
  ip netns exec xp-lan curl --noproxy '*' -sS --max-time 10 http://10.99.0.1:18080/
}

control_status() {
  python3 "$WORK/ctl.py" "$WORK/client.sock" status
}

status_pid() {
  control_status | python3 -c 'import json,sys; print(json.load(sys.stdin)["pid"])'
}

assert_metric() {
  metric=$1
  expected_min=$2
  body=$(control_status)
  python3 - "$metric" "$expected_min" "$body" <<'PY'
import json, sys
metrics = json.loads(sys.argv[3])["metrics"]
value = metrics[sys.argv[1]]
minimum = int(sys.argv[2])
assert value >= minimum, f"{sys.argv[1]}={value} < {minimum}"
print(f"{sys.argv[1]}={value}")
PY
}

expect_peer() {
  expected=$1
  body=$(fetch) || { echo "curl failed for $expected" >&2; exit 4; }
  echo "body=$body"
  case "$body" in
    *"peer=$expected"*) ;;
    *) echo "expected peer=$expected, got $body" >&2; exit 4 ;;
  esac
}

# Global mode: the selected endpoint carries the flow; xp-proxy reaches the origin locally.
expect_peer 10.99.0.1
assert_metric proxy_flows 1
initial_pid=$(status_pid)

# Rule mode: first match wins. The first rule is DIRECT, the second (same CIDR) PROXY.
python3 "$WORK/ctl.py" "$WORK/client.sock" prepare "$WORK/client-rule-first.json" >/dev/null
expect_peer 10.99.1.1
assert_metric direct_flows 1

# Direct mode with no endpoint at all still runs and dials the WAN directly.
python3 "$WORK/ctl.py" "$WORK/client.sock" prepare "$WORK/client-direct.json" >/dev/null
expect_peer 10.99.1.1
assert_metric direct_flows 2

# REJECT closes the flow without opening an origin connection.
python3 "$WORK/ctl.py" "$WORK/client.sock" prepare "$WORK/client-rule-reject.json" >/dev/null
if body=$(fetch 2>/dev/null); then
  echo "reject flow unexpectedly succeeded: $body" >&2
  exit 5
else
  rc=$?
fi
case "$rc" in
  52|56) ;;
  *) echo "reject flow did not close promptly: curl exit $rc" >&2; exit 5 ;;
esac
assert_metric rejected_flows 1

# Rule mode can select PROXY again after switching without restarting the core.
python3 "$WORK/ctl.py" "$WORK/client.sock" prepare "$WORK/client-rule-proxy.json" >/dev/null
expect_peer 10.99.0.1
assert_metric proxy_flows 2
# Policy group: a rule targets a named select group and switches member without restart.
python3 "$WORK/ctl.py" "$WORK/client.sock" prepare "$WORK/client-rule-group-direct.json" >/dev/null
expect_peer 10.99.1.1
assert_metric direct_flows 3
python3 "$WORK/ctl.py" "$WORK/client.sock" prepare "$WORK/client-rule-group-proxy.json" >/dev/null
expect_peer 10.99.0.1
assert_metric proxy_flows 3
[ "$(status_pid)" = "$initial_pid" ] || { echo "core restarted during routing switches" >&2; exit 6; }

echo "routing-e2e: PASS"
