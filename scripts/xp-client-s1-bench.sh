#!/bin/sh
# S1 exit gates: single-flow throughput, RSS at 256 connections, 1% loss.
# Set PROFILE=soft or PROFILE=hard to run the core under a resource profile.
set -eu
ROOT=$(cd "$(dirname "$0")/.." && pwd)
BIN=${BIN:-$ROOT/target/x86_64-unknown-linux-musl/release}
[ -x "$BIN/xp-client" ] || { echo "missing $BIN/xp-client" >&2; exit 2; }
[ -x "$BIN/xp-proxy" ] || { echo "missing $BIN/xp-proxy" >&2; exit 2; }
WORK=$(mktemp -d /tmp/s1bench.XXXXXX)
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

cleanup() {
  kill ${CL:-} ${PX:-} ${HTTP:-} ${SOCKLOAD:-} 2>/dev/null || true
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

b64url() {
  python3 -c 'import sys,base64; print(base64.urlsafe_b64encode(bytes.fromhex(sys.argv[1])).decode().rstrip("="))' "$1"
}

# Decimal thresholds do not compare in the shell; gate_ge exits 0 when the
# measured value reaches the threshold.
gate_ge() {
  python3 -c 'import sys; sys.exit(0 if float(sys.argv[1]) >= float(sys.argv[2]) else 1)' "$1" "$2"
}

# Readiness polls instead of fixed sleeps: on a loaded build host a sleep that is too
# short turns a timing difference into a gate failure that says nothing about the code.
wait_for_tcp() {
  for _ in $(seq 1 100); do
    # stderr is dropped: a refused attempt is expected until the peer is up, and a
    # hundred tracebacks would bury the gate's own output.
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

dd if=/dev/zero of=payload.bin bs=1M count=100 2>/dev/null
dd if=/dev/zero of=payload20.bin bs=1M count=20 2>/dev/null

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
set -- --role core --config client.json --control-socket "$WORK/client.sock"
[ -z "${PROFILE:-}" ] || set -- --profile "$PROFILE" "$@"
"$BIN/xp-client" "$@" > client.log 2>&1 &
CL=$!
wait_for_tun xp0 || { echo "xp0 did not appear" >&2; tail -20 client.log >&2; exit 3; }
ip route replace 10.99.0.1/32 dev xp0
saved_rp_filter_all=$(sysctl -n net.ipv4.conf.all.rp_filter)
sysctl -qw net.ipv4.conf.all.rp_filter=0 net.ipv4.conf.xp0.rp_filter=0 2>/dev/null || true
ip route get 10.99.0.1 | grep -q 'dev xp0' || { echo "route does not use xp0" >&2; exit 3; }

start_ns=$(date +%s%N)
curl --noproxy '*' -sS -o payload.out --max-time 180 http://10.99.0.1:18080/payload.bin
end_ns=$(date +%s%N)
# A 200 with a short body exits 0, so the byte count is the only proof of the transfer.
[ "$(wc -c < payload.out)" = 104857600 ] || {
  echo "throughput transfer returned $(wc -c < payload.out) bytes, expected 104857600" >&2
  exit 4
}
mbps=$(python3 -c "print(round(838860800*1e9/($end_ns-$start_ns)/1e6, 2))")
echo "throughput_mbps=$mbps"
gate_ge "$mbps" 100 || {
  echo "single-flow throughput gate failed: ${mbps} Mbps < 100 Mbps" >&2
  exit 4
}

python3 - <<'PY' > sockload.log 2>&1 &
import socket, time
socks = []
for _ in range(256):
    sock = socket.socket()
    sock.connect(("10.99.0.1", 18080))
    socks.append(sock)
print("established=%d" % len(socks), flush=True)
time.sleep(30)
PY
SOCKLOAD=$!
established=0
for _ in $(seq 1 60); do
  if grep -q '^established=256$' sockload.log 2>/dev/null; then
    established=1
    break
  fi
  kill -0 "$SOCKLOAD" 2>/dev/null || break
  sleep 1
done
if [ "$established" != 1 ]; then
  echo "256-connection load generator did not establish all sockets" >&2
  cat sockload.log >&2
  exit 8
fi
rss_kib=0
previous_rss=0
same=0
for _ in $(seq 1 40); do
  rss_kib=$(awk '/VmRSS/{print $2}' "/proc/$CL/status")
  [ -n "$rss_kib" ] || break
  if [ "$rss_kib" -le $((previous_rss + 64)) ] && [ "$rss_kib" -ge $((previous_rss - 64)) ]; then
    same=$((same + 1))
    [ "$same" -ge 4 ] && break
  else
    same=0
  fi
  previous_rss=$rss_kib
  sleep 0.5
done
hwm_kib=$(awk '/VmHWM/{print $2}' "/proc/$CL/status")
echo "rss_kib_256=$rss_kib"
echo "hwm_kib=$hwm_kib"
# The design costs ~24 KiB per idle connection (two smoltcp socket buffers plus two rings)
# over a ~3.5 MiB base, so 256 connections land near 9.6 MiB; the gate allows 12 MiB.
RSS_LIMIT_KIB=12288
[ "$rss_kib" -le "$RSS_LIMIT_KIB" ] || {
  echo "RSS gate failed at 256 connections: ${rss_kib} KiB > ${RSS_LIMIT_KIB} KiB" >&2
  exit 5
}
sockload_status=0
wait "$SOCKLOAD" || sockload_status=$?
if [ "$sockload_status" -ne 0 ]; then
  echo "256-connection load generator exited with status $sockload_status" >&2
  cat sockload.log >&2
  exit 8
fi

start_ns=$(date +%s%N)
curl --noproxy '*' -sS -o payload.out --max-time 180 http://10.99.0.1:18080/payload20.bin
end_ns=$(date +%s%N)
[ "$(wc -c < payload.out)" = 20971520 ] || {
  echo "baseline20 transfer returned $(wc -c < payload.out) bytes, expected 20971520" >&2
  exit 4
}
base20_mbps=$(python3 -c "print(round(167772160*1e9/($end_ns-$start_ns)/1e6, 2))")
echo "baseline20_mbps=$base20_mbps"

# 1% random loss with an explicit queue limit; the 1/10 throughput floor matches the
# "no order-of-magnitude drop" contract in ADR 0048 rather than an arbitrary cutoff.
tc qdisc add dev xp0 root netem loss 1% limit 1000
tc qdisc show dev xp0 | head -1
start_ns=$(date +%s%N)
loss_status=0
curl --noproxy '*' -sS -o payload.out --max-time 180 http://10.99.0.1:18080/payload20.bin ||
  loss_status=$?
end_ns=$(date +%s%N)
if [ "$loss_status" -eq 0 ] && [ "$(wc -c < payload.out)" != 20971520 ]; then
  echo "loss-phase transfer returned $(wc -c < payload.out) bytes, expected 20971520" >&2
  loss_status=9
fi
loss_mbps=0
if [ "$loss_status" -eq 0 ]; then
  loss_mbps=$(python3 -c "print(round(167772160*1e9/($end_ns-$start_ns)/1e6, 2))")
fi
echo "loss_1pct_mbps=$loss_mbps loss_curl_status=$loss_status"
tc qdisc del dev xp0 root 2>/dev/null || true
if [ "$loss_status" -ne 0 ]; then
  echo "loss-phase transfer failed with curl status $loss_status" >&2
  exit 7
fi
min_loss_mbps=$(python3 -c "print(round($base20_mbps/10, 2))")
gate_ge "$loss_mbps" "$min_loss_mbps" || {
  echo "1% loss gate failed: ${loss_mbps} Mbps < ${min_loss_mbps} Mbps (1/10 of ${base20_mbps} Mbps baseline)" >&2
  exit 6
}

python3 - "$WORK/client.sock" <<'PY'
import json, socket, struct, sys
sock = socket.socket(socket.AF_UNIX)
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
print("status=" + data.decode())
PY
