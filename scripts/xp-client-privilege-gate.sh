#!/bin/sh
# Privilege gate (ADR 0052): the core runs as the dedicated account with exactly CAP_NET_RAW,
# and its outbound dial still binds the WAN interface with it.
#
# The binding is what makes the capability observable: SO_BINDTODEVICE is gated by CAP_NET_RAW
# alone, so a core that lost it fails every dial with EPERM instead of silently routing back
# into its own TUN.
set -eu
ROOT=$(cd "$(dirname "$0")/.." && pwd)
BIN=${BIN:-$ROOT/target/x86_64-unknown-linux-musl/release}
[ -x "$BIN/xp-client" ] || { echo "missing $BIN/xp-client" >&2; exit 2; }
[ -x "$BIN/xp-proxy" ] || { echo "missing $BIN/xp-proxy" >&2; exit 2; }
[ "$(id -u)" = 0 ] || { echo "this gate needs root" >&2; exit 2; }

ACCOUNT=xp-client
created_account=0
WORK=/tmp/privgate
cleanup() {
  [ -n "${http_pid:-}" ] && kill "$http_pid" 2>/dev/null || true
  pkill -f "^$WORK/bin/xp-client --role" 2>/dev/null || true
  pkill -f "^$WORK/bin/xp-proxy --snapshot" 2>/dev/null || true
  ip netns del xp-priv 2>/dev/null || true
  ip link del veth-root 2>/dev/null || true
  # Host-global and shared with the gates that run after this one, so it goes back.
  if [ -n "${saved_rp_filter_all:-}" ]; then
    sysctl -qw "net.ipv4.conf.all.rp_filter=$saved_rp_filter_all" 2>/dev/null || true
  fi
  if [ "$created_account" = 1 ]; then
    userdel "$ACCOUNT" 2>/dev/null || true
    created_account=0
  fi
}
trap cleanup EXIT
cleanup
rm -rf "$WORK"; mkdir -p "$WORK"; cd "$WORK"

# The device installs the pair where the core's own account can execute it. A build tree is
# not that place: /workspace and everything below it is root-only 0700, so exec'ing from
# there fails with EACCES the moment the core drops to its account. Staging reproduces the
# installed layout instead of testing a path the unprivileged core could never use.
mkdir -p bin
cp "$BIN/xp-client" "$BIN/xp-proxy" bin/
chmod 755 bin bin/xp-client bin/xp-proxy
BIN=$WORK/bin

if ! id "$ACCOUNT" >/dev/null 2>&1; then
  useradd -r -s /sbin/nologin -M "$ACCOUNT"
  created_account=1
fi
account_uid=$(id -u "$ACCOUNT")
echo "account_uid=$account_uid"

# The core binds its own control socket, so that directory has to belong to its account or
# the bind fails with EACCES the moment the core drops privileges. The package creates
# /run/xp-client for exactly this reason; the gate reproduces it instead of handing the core
# a root-only path it could never use on a device.
mkdir -p run
chown "$ACCOUNT:$ACCOUNT" run
chmod 0750 run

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
        "dest": "10.98.0.1:18080",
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
chmod 600 client.json

ip netns add xp-priv
ip link add veth-root type veth peer name veth-srv
ip link set veth-srv netns xp-priv
ip addr add 10.99.1.1/24 dev veth-root
ip link set veth-root up
ip -n xp-priv addr add 10.99.1.2/24 dev veth-srv
ip -n xp-priv link set veth-srv up
ip -n xp-priv link set lo up
ip -n xp-priv addr add 10.98.0.1/32 dev lo
printf 'privgate-ok' > hello.txt
ip netns exec xp-priv python3 -m http.server 18080 --bind 10.98.0.1 --directory "$WORK" > http.log 2>&1 &
http_pid=$!
ip netns exec xp-priv "$BIN/xp-proxy" --snapshot "$WORK/snapshot.json" \
    --control-socket "$WORK/px.sock" > px.log 2>&1 &
sleep 1

"$BIN/xp-client" --role daemon --config client.json \
    --control-socket "$WORK/run/client.sock" --listen 127.0.0.1:6170 > daemon.log 2>&1 &
daemon_pid=$!
core_pid=
for _ in $(seq 1 40); do
  core_pid=$(pgrep -P "$daemon_pid" -f 'role core' || true)
  [ -n "$core_pid" ] && break
  kill -0 "$daemon_pid" 2>/dev/null || break
  sleep 1
done
if [ -z "$core_pid" ]; then
  echo "core did not start" >&2
  tail -20 daemon.log >&2
  exit 3
fi
echo "core_pid=$core_pid"
grep -E '^(Uid|Gid|CapInh|CapPrm|CapEff|CapBnd|CapAmb):' "/proc/$core_pid/status"
echo "daemon_uid=$(awk '/^Uid:/{print $2}' "/proc/$daemon_pid/status")"

core_uid=$(awk '/^Uid:/{print $2}' "/proc/$core_pid/status")
core_eff=$(awk '/^CapEff:/{print $2}' "/proc/$core_pid/status")
core_amb=$(awk '/^CapAmb:/{print $2}' "/proc/$core_pid/status")
[ "$core_uid" = "$account_uid" ] || { echo "core uid $core_uid is not $account_uid" >&2; exit 4; }
[ "$core_eff" = "0000000000002000" ] || { echo "core CapEff $core_eff is not CAP_NET_RAW" >&2; exit 4; }
[ "$core_amb" = "0000000000002000" ] || { echo "core CapAmb $core_amb is not CAP_NET_RAW" >&2; exit 4; }

ip route add 10.98.0.1/32 dev xp0 2>/dev/null || true
saved_rp_filter_all=$(sysctl -n net.ipv4.conf.all.rp_filter)
sysctl -qw net.ipv4.conf.all.rp_filter=0 net.ipv4.conf.xp0.rp_filter=0 2>/dev/null || true
ip route get 10.98.0.1 | grep -q 'dev xp0' || { echo "route does not use xp0" >&2; exit 5; }

body=$(curl -sS --max-time 20 http://10.98.0.1:18080/hello.txt) || {
  echo "curl failed" >&2; tail -20 daemon.log >&2; exit 5;
}
echo "body=$body"
[ "$body" = "privgate-ok" ] || { echo "unexpected body" >&2; exit 5; }
echo "PRIVILEGE_GATE_OK"
