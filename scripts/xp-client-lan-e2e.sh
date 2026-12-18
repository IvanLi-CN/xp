#!/bin/sh
# Transparent-proxy gate: a separate LAN namespace reaches the tunnel through the
# router's policy routing, and its DNS queries are answered by the client core.
set -eu
ROOT=$(cd "$(dirname "$0")/.." && pwd)
BIN=${BIN:-$ROOT/target/x86_64-unknown-linux-musl/release}
[ -x "$BIN/xp-client" ] || { echo "missing $BIN/xp-client" >&2; exit 2; }
[ -x "$BIN/xp-proxy" ] || { echo "missing $BIN/xp-proxy" >&2; exit 2; }
WORK=/tmp/lan-e2e
rm -rf "$WORK"
mkdir -p "$WORK"
cd "$WORK"

b64url() {
  python3 -c 'import sys,base64; print(base64.urlsafe_b64encode(bytes.fromhex(sys.argv[1])).decode().rstrip("="))' "$1"
}

# A fixed sleep before the client starts would make this gate fail on a slow host for
# reasons unrelated to the code, so the proxy listener is polled instead.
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
  "wan_iface": "veth-root",
  "tun": { "name": "xp0", "mtu": 1420 },
  "limits": { "max_connections": 256, "tcp_buffer_kib": 8 },
  "dns": { "upstream": "10.99.0.1:53", "cache_entries": 512 },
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

cat > dns_tcp_server.py <<'PY'
import socket, struct, threading

def handle(conn):
    try:
        header = conn.recv(2)
        if len(header) < 2:
            return
        size = struct.unpack(">H", header)[0]
        query = b""
        while len(query) < size:
            chunk = conn.recv(size - len(query))
            if not chunk:
                return
            query += chunk
        pos = 12
        while query[pos] != 0:
            pos += 1 + query[pos]
        question = query[12:pos + 5]
        qid = struct.unpack(">H", query[:2])[0]
        answer = b"\xc0\x0c" + struct.pack(">HHIH", 1, 1, 60, 4) + socket.inet_aton("10.99.0.1")
        response = struct.pack(">HHHHHH", qid, 0x8180, 1, 1, 0, 0) + question + answer
        conn.sendall(struct.pack(">H", len(response)) + response)
    finally:
        conn.close()

server = socket.socket()
server.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
server.bind(("10.99.0.1", 53))
server.listen(16)
while True:
    conn, _ = server.accept()
    threading.Thread(target=handle, args=(conn,), daemon=True).start()
PY

cat > lan_check.py <<'PY'
import socket, struct

def build_query(name, qid=0x4321):
    qname = b"".join(bytes([len(p)]) + p.encode() for p in name.split(".")) + b"\x00"
    return struct.pack(">HHHHHH", qid, 0x0100, 1, 0, 0, 0) + qname + struct.pack(">HH", 1, 1)

def parse_first_a(data):
    ancount = struct.unpack(">H", data[6:8])[0]
    assert ancount >= 1, data.hex()
    pos = 12
    while data[pos] != 0:
        pos += 1 + data[pos]
    pos += 5
    for _ in range(ancount):
        if data[pos] & 0xC0 == 0xC0:
            pos += 2
        else:
            while data[pos] != 0:
                pos += 1 + data[pos]
            pos += 1
        rtype, _, _, rdlen = struct.unpack(">HHIH", data[pos:pos + 10])
        pos += 10
        if rtype == 1 and rdlen == 4:
            return socket.inet_ntoa(data[pos:pos + 4])
        pos += rdlen
    raise AssertionError("no A record")

def dns_udp(name, server):
    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    sock.settimeout(8)
    sock.sendto(build_query(name), (server, 53))
    data, _ = sock.recvfrom(4096)
    return parse_first_a(data)

def dns_tcp(name, server):
    sock = socket.create_connection((server, 53), timeout=8)
    query = build_query(name)
    sock.sendall(struct.pack(">H", len(query)) + query)
    header = sock.recv(2)
    size = struct.unpack(">H", header)[0]
    data = b""
    while len(data) < size:
        chunk = sock.recv(size - len(data))
        if not chunk:
            raise AssertionError("short tcp dns")
        data += chunk
    return parse_first_a(data)

address = dns_udp("hello.test", "10.0.0.1")
print("dns_udp_answer", address)
assert address == "10.99.0.1", address
sock = socket.create_connection((address, 18080), timeout=10)
sock.sendall(b"GET /hello.txt HTTP/1.1\r\nHost: hello.test\r\nConnection: close\r\n\r\n")
body = b""
while True:
    chunk = sock.recv(4096)
    if not chunk:
        break
    body += chunk
assert b"s1-e2e-ok" in body, body
print("dns_http_ok")

tcp_address = dns_tcp("tcp.test", "10.0.0.1")
print("dns_tcp_answer", tcp_address)
assert tcp_address == "10.99.0.1", tcp_address
print("lan_ok")
PY

cleanup() {
  kill ${CL:-} ${PX:-} ${HTTP:-} ${DNS:-} 2>/dev/null || true
  wait 2>/dev/null || true
  ip rule del from 10.20.0.0/24 lookup 100 2>/dev/null || true
  ip route flush table 100 2>/dev/null || true
  iptables -D FORWARD -i lan-root -j ACCEPT 2>/dev/null || true
  iptables -D FORWARD -o lan-root -j ACCEPT 2>/dev/null || true
  ip netns del xp-s1 2>/dev/null || true
  ip netns del xp-lan 2>/dev/null || true
  ip link del veth-root 2>/dev/null || true
  ip link del lan-root 2>/dev/null || true
  if [ -n "${saved_ip_forward:-}" ]; then
    sysctl -qw "net.ipv4.ip_forward=$saved_ip_forward" 2>/dev/null || true
  fi
  if [ -n "${saved_rp_filter_all:-}" ]; then
    sysctl -qw "net.ipv4.conf.all.rp_filter=$saved_rp_filter_all" 2>/dev/null || true
  fi
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

printf 's1-e2e-ok\n' > hello.txt

# Server namespace: the HTTP origin and the DNS-over-TCP upstream the resolver dials.
ip netns del xp-s1 2>/dev/null || true
ip netns del xp-lan 2>/dev/null || true
ip link del veth-root 2>/dev/null || true
ip link del lan-root 2>/dev/null || true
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
ip netns exec xp-s1 python3 "$WORK/dns_tcp_server.py" > dns.log 2>&1 &
DNS=$!
ip netns exec xp-s1 "$BIN/xp-proxy" --snapshot "$WORK/snapshot.json" \
    --control-socket "$WORK/px.sock" > px.log 2>&1 &
PX=$!

# LAN namespace: one client host behind the router, default route via 10.20.0.1.
ip netns add xp-lan
ip link add lan-root type veth peer name lan-cli
ip link set lan-cli netns xp-lan
ip addr add 10.20.0.1/24 dev lan-root
ip link set lan-root up
ip -n xp-lan addr add 10.20.0.2/24 dev lan-cli
ip -n xp-lan link set lan-cli up
ip -n xp-lan link set lo up
ip -n xp-lan route add default via 10.20.0.1
# The two host-global sysctls are recorded first and restored by cleanup.
saved_ip_forward=$(sysctl -n net.ipv4.ip_forward)
saved_rp_filter_all=$(sysctl -n net.ipv4.conf.all.rp_filter)
sysctl -qw net.ipv4.ip_forward=1
sysctl -qw net.ipv4.conf.all.rp_filter=0
sysctl -qw net.ipv4.conf.xp0.rp_filter=0 2>/dev/null || true
sysctl -qw net.ipv4.conf.lan-root.rp_filter=0 2>/dev/null || true

# The test host ships Docker, whose FORWARD policy drops unrelated traffic.
iptables -I FORWARD 1 -i lan-root -j ACCEPT
iptables -I FORWARD 1 -o lan-root -j ACCEPT

wait_for_tcp 10.99.1.2 24443 || { echo "xp-proxy did not start listening" >&2; cat px.log >&2; exit 3; }
"$BIN/xp-client" --role core --config client.json --control-socket "$WORK/client.sock" > client.log 2>&1 &
CL=$!

for _ in $(seq 1 50); do
  [ -d /sys/class/net/xp0 ] && break
  sleep 0.1
done
[ -d /sys/class/net/xp0 ] || { echo "xp0 did not appear" >&2; tail -20 client.log; exit 3; }

sysctl -qw net.ipv4.conf.xp0.rp_filter=0 2>/dev/null || true

if ip -4 addr show xp0 | grep -q 'inet '; then
  echo "xp0 must not carry a kernel address" >&2
  exit 3
fi

ip rule del from 10.20.0.0/24 lookup 100 2>/dev/null || true
ip route flush table 100 2>/dev/null || true
ip rule add from 10.20.0.0/24 lookup 100
ip route add default dev xp0 table 100
ip -n xp-lan route get 10.0.0.1 | grep -q 'via 10.20.0.1' || {
  echo "lan route is wrong" >&2
  exit 3
}

status=0
body=$(ip netns exec xp-lan curl --noproxy '*' -sS --max-time 15 http://10.99.0.1:18080/hello.txt) || status=$?
echo "lan_curl_status=$status body=$body"
[ "$status" = 0 ] && [ "$body" = "s1-e2e-ok" ] || { tail -20 client.log; exit 4; }

ip netns exec xp-lan python3 "$WORK/lan_check.py" || { tail -20 client.log; exit 5; }

echo "--- client.log ---"
tail -5 client.log || true
echo "lan-e2e: PASS"
