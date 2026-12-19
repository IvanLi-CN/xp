#!/bin/sh
# Protocol gate: TUN -> smoltcp -> flow -> {REALITY, SS2022, Hysteria2} -> xp-proxy -> HTTP.
#
# The S1 gate proves the whole data plane over REALITY. This one exists because a pool that
# could only ever dial REALITY would still pass it: SS2022 owns a different framing and
# Hysteria2 is the only QUIC upstream. Either regression would otherwise surface on a router
# instead of here. Each round is the same client binary, the same TUN and the same flow
# dispatcher; only the upstream differs.
set -eu
ROOT=$(cd "$(dirname "$0")/.." && pwd)
BIN=${BIN:-$ROOT/target/x86_64-unknown-linux-musl/release}
[ -x "$BIN/xp-client" ] || { echo "missing $BIN/xp-client" >&2; exit 2; }
[ -x "$BIN/xp-proxy" ] || { echo "missing $BIN/xp-proxy" >&2; exit 2; }
WORK=$(mktemp -d /tmp/proto-e2e.XXXXXX)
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

cat > b64url.py <<'PY'
import base64, sys
print(base64.urlsafe_b64encode(bytes.fromhex(sys.argv[1])).decode().rstrip("="))
PY
b64url() { python3 b64url.py "$1"; }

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

wait_for_udp() {
  for _ in $(seq 1 100); do
    ip netns exec xp-s1 ss -lun 2>/dev/null | grep -q ":$1 " && return 0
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

priv_of() {
  openssl pkey -in "$1" -text -noout |
    sed -n '/^priv:/,/^pub:/p' | grep -v '^priv:\|^pub:' | tr -d ' :\n'
}

pub_of() {
  openssl pkey -in "$1" -text -noout |
    sed -n '/^pub:/,$p' | grep -v '^pub:' | tr -d ' :\n'
}

openssl genpkey -algorithm X25519 -out server.pem 2>/dev/null
openssl genpkey -algorithm X25519 -out client.pem 2>/dev/null
server_priv=$(priv_of server.pem)
server_pub=$(pub_of server.pem)
client_priv=$(priv_of client.pem)
uuid=$(cat /proc/sys/kernel/random/uuid)
short_id=0123456789abcdef

# SS2022 keys are 16 raw bytes, base64 standard: the same material the panel hands out.
server_psk=$(openssl rand -base64 16)
user_psk=$(openssl rand -base64 16)

# Hysteria2 serves TLS. The client trusts the certificate by pin, which is what a
# self-signed managed endpoint does in production; the name never leaves the certificate.
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes \
    -keyout cert.key -out cert.pem -days 2 -subj "/CN=example.com" \
    -addext "subjectAltName=DNS:example.com" >/dev/null 2>&1
cert_pin=$(openssl x509 -in cert.pem -outform der | sha256sum | cut -d' ' -f1)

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

printf 'proto-e2e-ok\n' > hello.txt

ip netns del xp-s1 2>/dev/null || true
ip link del veth-root 2>/dev/null || true
ip link del xp0 2>/dev/null || true
ip route del 10.99.0.1/32 dev xp0 2>/dev/null || true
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

cat > snapshot-reality.json <<EOF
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

# 0.0.0.0 rather than the veth address on purpose: activation runs its loopback
# self-test against 127.0.0.1:<port>, which a listener bound to one address never sees.
cat > snapshot-ss2022.json <<EOF
{
  "protocol_version": 4,
  "generation": 1,
  "listeners": [
    {
      "protocol": "ss2022",
      "bind": "0.0.0.0:24444",
      "endpoint_id": "e2",
      "method": "2022-blake3-aes-128-gcm",
      "server_psk_b64": "$server_psk"
    }
  ],
  "users": [{ "uuid": "$uuid", "user_id": "u1", "ss2022_psk_b64": "$user_psk" }],
  "memberships": [{ "user_id": "u1", "endpoint_id": "e2" }]
}
EOF

cat > snapshot-hysteria2.json <<EOF
{
  "protocol_version": 4,
  "generation": 1,
  "listeners": [
    {
      "protocol": "hysteria2",
      "bind": "0.0.0.0:24445",
      "endpoint_id": "e3",
      "cert_path": "$WORK/cert.pem",
      "key_path": "$WORK/cert.key",
      "cert_pin_sha256": "$cert_pin"
    }
  ],
  "users": [{ "uuid": "$uuid", "user_id": "u1", "hysteria2_password": "secret" }],
  "memberships": [{ "user_id": "u1", "endpoint_id": "e3" }]
}
EOF

cat > client-reality.json <<EOF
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

cat > client-ss2022.json <<EOF
{
  "schema_version": 1,
  "wan_iface": null,
  "tun": { "name": "xp0", "mtu": 1420 },
  "limits": { "max_connections": 256, "tcp_buffer_kib": 8 },
  "dns": { "upstream": "1.1.1.1:53", "cache_entries": 512 },
  "server": {
    "address": "10.99.1.2:24444",
    "transport": { "kind": "ss2022", "server_psk": "$server_psk", "user_psk": "$user_psk" }
  }
}
EOF

cat > client-hysteria2.json <<EOF
{
  "schema_version": 1,
  "wan_iface": null,
  "tun": { "name": "xp0", "mtu": 1420 },
  "limits": { "max_connections": 256, "tcp_buffer_kib": 8 },
  "dns": { "upstream": "1.1.1.1:53", "cache_entries": 512 },
  "server": {
    "address": "10.99.1.2:24445",
    "transport": {
      "kind": "hysteria2",
      "server_name": "example.com",
      "auth": "u1:secret",
      "cert_pin_sha256": "$cert_pin"
    }
  }
}
EOF

fail() {
  echo "$1: FAILED" >&2
  tail -n 8 "core-$1.log" 2>/dev/null || true
  tail -n 8 "px-$1.log" 2>/dev/null || true
  exit 4
}

run_round() {
  name=$1
  # 10.99.0.1 stands in for the internet and is therefore private, which the Hysteria2
  # relay policy rejects unless this node-local allowlist names it. REALITY and SS2022
  # ignore the variable; keeping it here means one server command for all three rounds.
  ip netns exec xp-s1 env XP_HY2_ALLOWED_PRIVATE_CIDRS=10.99.0.0/16 \
      "$BIN/xp-proxy" --snapshot "snapshot-$name.json" \
      --control-socket "$WORK/px-$name.sock" > "px-$name.log" 2>&1 &
  PX=$!
  case $name in
    reality) wait_for_tcp 10.99.1.2 24443 ;;
    ss2022) wait_for_tcp 10.99.1.2 24444 ;;
    hysteria2) wait_for_udp 24445 ;;
  esac || { echo "$name: xp-proxy did not start listening" >&2; cat "px-$name.log" >&2; exit 3; }
  "$BIN/xp-client" --role core --config "client-$name.json" \
      --control-socket "$WORK/core-$name.sock" > "core-$name.log" 2>&1 &
  CL=$!
  wait_for_tun xp0 || { echo "$name: xp0 did not appear" >&2; tail -8 "core-$name.log" >&2; exit 3; }
  ip route del 10.99.0.1/32 dev xp0 2>/dev/null || true
  ip route add 10.99.0.1/32 dev xp0
  if [ -z "${saved_rp_filter_all:-}" ]; then
    saved_rp_filter_all=$(sysctl -n net.ipv4.conf.all.rp_filter)
  fi
  sysctl -qw net.ipv4.conf.all.rp_filter=0 net.ipv4.conf.xp0.rp_filter=0 2>/dev/null || true
  ip route get 10.99.0.1 | grep -q 'dev xp0' ||
    { echo "$name: route does not use xp0" >&2; exit 3; }
  status=0
  body=$(curl --noproxy '*' -sS --max-time 20 http://10.99.0.1:18080/hello.txt) || status=$?
  echo "$name: curl_status=$status body=$body"
  python3 - "$WORK/core-$name.sock" "$name" <<'PY'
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
assert reply["ok"], reply
metrics = reply["metrics"]
assert metrics["connections_total"] >= 1, metrics
assert metrics["bytes_to_lan"] > 0, metrics
print(sys.argv[2] + ": control " + json.dumps(metrics))
PY
  [ "$status" = 0 ] || fail "$name"
  [ "$body" = "proto-e2e-ok" ] || fail "$name"
  echo "$name: PASS"
  kill "$CL" "$PX" 2>/dev/null || true
  wait "$CL" 2>/dev/null || true
  wait "$PX" 2>/dev/null || true
  CL=
  PX=
  ip route del 10.99.0.1/32 dev xp0 2>/dev/null || true
  ip link del xp0 2>/dev/null || true
  sleep 1
}

run_round reality
run_round ss2022
run_round hysteria2

echo "protocol-e2e: PASS"
