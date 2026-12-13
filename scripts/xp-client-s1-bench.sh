#!/bin/sh
# S1 exit gates: single-flow throughput, RSS at 256 connections, 1% loss.
set -eu
ROOT=$(cd "$(dirname "$0")/.." && pwd)
BIN=${BIN:-$ROOT/target/x86_64-unknown-linux-musl/release}
[ -x "$BIN/xp-client" ] || { echo "missing $BIN/xp-client" >&2; exit 2; }
[ -x "$BIN/xp-proxy" ] || { echo "missing $BIN/xp-proxy" >&2; exit 2; }
WORK=/tmp/s1bench
rm -rf "$WORK"
mkdir -p "$WORK"
cd "$WORK"

cleanup() {
  kill ${CL:-} ${PX:-} ${HTTP:-} ${SOCKLOAD:-} 2>/dev/null || true
  wait 2>/dev/null || true
  ip netns del xp-s1 2>/dev/null || true
  ip link del veth-root 2>/dev/null || true
}
trap cleanup EXIT INT TERM

b64url() {
  python3 -c 'import sys,base64; print(base64.urlsafe_b64encode(bytes.fromhex(sys.argv[1])).decode().rstrip("="))' "$1"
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

dd if=/dev/zero of=payload.bin bs=1M count=100 2>/dev/null
dd if=/dev/zero of=payload20.bin bs=1M count=20 2>/dev/null

ip netns del xp-s1 2>/dev/null || true
ip link del veth-root 2>/dev/null || true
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
ip netns exec xp-s1 "$BIN/xp-proxy" --snapshot "$WORK/snapshot.json" \
    --control-socket "$WORK/px.sock" > px.log 2>&1 &
PX=$!
sleep 1
"$BIN/xp-client" --role core --config client.json --control-socket "$WORK/client.sock" > client.log 2>&1 &
CL=$!
sleep 2
ip route add 10.99.0.1/32 dev xp0 2>/dev/null || true
sysctl -qw net.ipv4.conf.all.rp_filter=0 net.ipv4.conf.xp0.rp_filter=0 2>/dev/null || true
ip route get 10.99.0.1 | grep -q 'dev xp0' || { echo "route does not use xp0" >&2; exit 3; }

start_ns=$(date +%s%N)
curl --noproxy '*' -sS -o /dev/null --max-time 180 http://10.99.0.1:18080/payload.bin
end_ns=$(date +%s%N)
mbps=$(python3 -c "print(round(838860800*1e9/($end_ns-$start_ns)/1e6, 2))")
echo "throughput_mbps=$mbps"

python3 - <<'PY' &
import socket, time
socks = []
for _ in range(256):
    sock = socket.socket()
    sock.connect(("10.99.0.1", 18080))
    socks.append(sock)
time.sleep(30)
PY
SOCKLOAD=$!
sleep 6
rss_kib=$(awk '/VmRSS/{print $2}' "/proc/$CL/status")
hwm_kib=$(awk '/VmHWM/{print $2}' "/proc/$CL/status")
echo "rss_kib_256=$rss_kib"
echo "hwm_kib=$hwm_kib"
kill $SOCKLOAD 2>/dev/null || true
sleep 3

start_ns=$(date +%s%N)
curl --noproxy '*' -sS -o /dev/null --max-time 180 http://10.99.0.1:18080/payload20.bin
end_ns=$(date +%s%N)
base20_mbps=$(python3 -c "print(round(167772160*1e9/($end_ns-$start_ns)/1e6, 2))")
echo "baseline20_mbps=$base20_mbps"

tc qdisc add dev xp0 root netem loss 1%
tc qdisc show dev xp0 | head -1
start_ns=$(date +%s%N)
curl --noproxy '*' -sS -o /dev/null --max-time 180 http://10.99.0.1:18080/payload20.bin
loss_status=$?
end_ns=$(date +%s%N)
loss_mbps=$(python3 -c "print(round(167772160*1e9/($end_ns-$start_ns)/1e6, 2))")
echo "loss_1pct_mbps=$loss_mbps loss_curl_status=$loss_status"
tc qdisc del dev xp0 root 2>/dev/null || true

python3 - "$WORK/client.sock" <<'PY'
import json, socket, struct, sys
sock = socket.socket(socket.AF_UNIX)
sock.connect(sys.argv[1])
body = json.dumps({"protocol_version": 1, "request_id": 1,
                   "operation": {"kind": "status"}}).encode()
sock.sendall(struct.pack(">I", len(body)) + body)
size = struct.unpack(">I", sock.recv(4))[0]
data = b""
while len(data) < size:
    data += sock.recv(size - len(data))
print("status=" + data.decode())
PY
