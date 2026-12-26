#!/bin/sh
# Uninstall residue gate (REQ-PACKAGE).
#
# `opkg remove` deletes only the files the package lists. Everything the package
# creates at install and run time - the firewall zone, the enable link, the
# steering rule, the dnsmasq drop-in, the runtime directory and the credentials -
# has to be undone by the package itself, or it stays on the router forever.
#
# This gate installs the real tree into a real OpenWrt rootfs, brings the core up
# with the command line the procd unit uses, applies steering the way the netdev
# hotplug hook does, uninstalls, and then requires three independent proofs: no
# kernel, uci or dnsmasq artefact survives, no process or TUN survives, and the
# file set equals a pristine extraction again once the package files are gone.
set -eu
ROOT=$(cd "$(dirname "$0")/.." && pwd)
BIN=${BIN:-$ROOT/target/x86_64-unknown-linux-musl/release}
VERSION=${OPENWRT_VERSION:-24.10.4}
URL=${ROOTFS_URL:-https://downloads.openwrt.org/releases/$VERSION/targets/x86/64/openwrt-$VERSION-x86-64-rootfs.tar.gz}
CACHE=${ROOTFS_CACHE:-/tmp/openwrt-$VERSION-x86-64-rootfs.tar.gz}
WORK=${WORK:-$(mktemp -d /tmp/xp-uninstall.XXXXXX)}
exec 9>/tmp/xp-client-gates.lock
flock 9
PRIMARY=$WORK/rootfs
PRISTINE=$WORK/pristine
DAEMON_PID=
BRIDGE_CREATED=0
GATE_OWNED=0
GATE_STATE=/tmp/xp-client-uninstall-gate.state

fail() {
	echo "FAIL: $*" >&2
	exit 1
}
ok() { echo "  ok: $*"; }

# Every mount this gate creates lives under $WORK, and rm refuses to delete a
# mount point. Deriving the list from the mount table - instead of naming the
# nodes again - also reaches mounts a killed run left behind.
release_mounts() {
	mounts=$(awk -v work="$WORK" 'index($5, work) == 1 {print $5}' /proc/self/mountinfo | sort -r)
	[ -z "$mounts" ] || for m in $mounts; do
		umount -l "$m" 2>/dev/null || true
	done
}

cleanup() {
	if [ -n "$DAEMON_PID" ]; then
		kill "$DAEMON_PID" 2>/dev/null || true
	fi
	# A leaked core keeps xp0 and its socket, and the next run's proofs would then pass on
	# those leftovers instead of on the daemon it just started.
	for pid in $(pgrep -f '^/usr/bin/xp-client' 2>/dev/null); do
		kill -KILL "$pid" 2>/dev/null || true
	done
	k=0
	while [ -d /sys/class/net/xp0 ] && [ "$k" -lt 50 ]; do
		sleep 0.1
		k=$((k + 1))
	done
	if [ "$GATE_OWNED" = 1 ]; then
		ip rule del pref 5215 2>/dev/null || true
		ip route flush table 100 2>/dev/null || true
		ip addr del 10.99.0.2/32 dev lo 2>/dev/null || true
		rm -f "$GATE_STATE"
	fi
	release_mounts
	if [ "$BRIDGE_CREATED" = 1 ]; then
		ip link del br-lan 2>/dev/null || true
	fi
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

snapshot() {
	(
		cd "$1"
		# /tmp is tmpfs at runtime (and /var is a symlink to it), so nothing there
		# survives a reboot: a whole-tree comparison has to ignore it while the
		# explicit checks below still prove the runtime artefacts were removed.
		find . \( -path ./proc -o -path ./sys -o -path ./dev -o -path ./tmp \) -prune -o \
			\( -type d -o -type f -o -type l \) -printf '%y %m %p\n' | sort
		find . \( -path ./proc -o -path ./sys -o -path ./dev -o -path ./tmp \) -prune -o \
			-type f ! -path ./etc/config/firewall -exec sha256sum {} + | sort -k2
		# UCI re-serializes /etc/config/firewall whenever the package zone is added or
		# removed; its semantic residue is asserted by uci show firewall above.
	)
}

b64url() {
	python3 -c 'import sys,base64; print(base64.urlsafe_b64encode(bytes.fromhex(sys.argv[1])).decode().rstrip("="))' "$1"
}

# The core opens the TUN before it dials anything, so the endpoint address only has
# to parse. Real X25519 key material keeps the packaged placeholder out of the test.
write_config() {
	keys=$WORK/keys
	mkdir -p "$keys"
	openssl genpkey -algorithm X25519 -out "$keys/server.pem" 2>/dev/null
	openssl genpkey -algorithm X25519 -out "$keys/client.pem" 2>/dev/null
	server_pub=$(openssl pkey -in "$keys/server.pem" -text -noout |
		sed -n '/^pub:/,$p' | grep -v '^pub:' | tr -d ' :\n')
	client_priv=$(openssl pkey -in "$keys/client.pem" -text -noout |
		sed -n '/^priv:/,/^pub:/p' | grep -v '^priv:\|^pub:' | tr -d ' :\n')
	cat > "$PRIMARY/etc/xp-client/config.json" <<EOF
{
  "schema_version": 1,
  "wan_iface": null,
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
      "uuid": "00000000-0000-0000-0000-000000000000"
    }
  }
}
EOF
	chmod 600 "$PRIMARY/etc/xp-client/config.json"
}

# Exactly what the package installs plus the modes build-openwrt-package.sh sets.
install_tree() {
	cp -R "$ROOT/packaging/openwrt/files/." "$PRIMARY/"
	install -m 0755 "$BIN/xp-client" "$PRIMARY/usr/bin/xp-client"
	chmod 755 "$PRIMARY/etc/init.d/xp-client" "$PRIMARY/usr/libexec/xp-client-routing" \
		"$PRIMARY/usr/libexec/xp-client-uninstall" \
		"$PRIMARY/etc/uci-defaults/90-xp-client-firewall" \
		"$PRIMARY/etc/hotplug.d/net/90-xp-client" "$PRIMARY/etc/hotplug.d/iface/90-xp-client"
	chmod 700 "$PRIMARY/etc/xp-client"
	write_config
	# opkg runs the uci-defaults at the end of an install, and the account has to exist
	# before the daemon starts so the core can drop to it (ADR 0052).
	chroot "$PRIMARY" /etc/uci-defaults/60-xp-client-user >>"$WORK/install.log" 2>&1 ||
		fail "the account defaults failed"
}

start_daemon() {
	[ ! -d /sys/class/net/xp0 ] || fail "xp0 existed before the daemon started"
	# start_service does this before procd_open_instance; procd cannot run in a
	# chroot, so the gate repeats the step and the command line verbatim.
	# start_service hands this directory to the core's account; without the account the
	# chown fails and the core stays root, which is exactly the degraded form the package
	# documents.
	chroot "$PRIMARY" /bin/sh -c 'mkdir -p /var/run/xp-client; chown xp-client:xp-client /var/run/xp-client 2>/dev/null; chmod 0750 /var/run/xp-client'
	chroot "$PRIMARY" /usr/bin/xp-client --role daemon \
		--config /etc/xp-client/config.json \
		--control-socket /var/run/xp-client/core.sock \
		--listen 127.0.0.1:6170 \
		--profile auto >>"$WORK/daemon.log" 2>&1 &
	DAEMON_PID=$!
	i=0
	while [ "$i" -lt 100 ]; do
		if [ -d /sys/class/net/xp0 ]; then
			return 0
		fi
		sleep 0.1
		i=$((i + 1))
	done
	cat "$WORK/daemon.log" >&2
	fail "the core did not create xp0"
}

# The two real producers of install-time state: the uci-defaults script, and the
# routing helper the netdev hotplug hook execs when the TUN appears.
apply_state() {
	# The drop-in only exists while the hijack is on, and it is one of the residue
	# surfaces this gate has to prove gone. Operator default is off.
	chroot "$PRIMARY" uci -q set xp-client.main.dns_hijack=1
	chroot "$PRIMARY" uci -q commit xp-client
	chroot "$PRIMARY" /etc/uci-defaults/90-xp-client-firewall >>"$WORK/install.log" 2>&1 ||
		fail "the firewall defaults failed"
	if [ "$GATE_OWNED" = 0 ]; then
		printf 'owned\n' >"$GATE_STATE"
		GATE_OWNED=1
	fi
	if ! chroot "$PRIMARY" /usr/libexec/xp-client-routing apply >>"$WORK/install.log" 2>&1; then
		cat "$WORK/install.log" >&2
		fail "LAN steering was not applied"
	fi
}

expect_installed() {
	if ! ip rule show | grep -q "5215:"; then
		fail "no steering rule was applied"
	fi
	ok "steering rule applied"
	if ! ip route show table 100 | grep -q "default dev xp0"; then
		fail "table 100 carries no default route"
	fi
	ok "table 100 default route present"
	if ! ip -4 addr show dev lo | grep -q "10.99.0.2/32"; then
		fail "the DNS VIP source address is missing"
	fi
	ok "DNS VIP source on lo"
	if [ "$(chroot "$PRIMARY" uci -q get firewall.xp_client.name)" != xp ]; then
		fail "the firewall zone was not created"
	fi
	ok "firewall zone xp created"
	if [ ! -L "$PRIMARY/etc/rc.d/S95xp-client" ]; then
		fail "the service was not enabled"
	fi
	ok "service enabled"
	if [ ! -f "$PRIMARY/tmp/dnsmasq.d/xp-client.conf" ]; then
		fail "the dnsmasq drop-in is missing"
	fi
	ok "dnsmasq drop-in written"
	if [ ! -f "$PRIMARY/etc/xp-client/token" ]; then
		fail "the daemon wrote no admin token"
	fi
	ok "admin token created"
	if [ ! -d "$PRIMARY/var/run/xp-client" ]; then
		fail "the runtime directory is missing"
	fi
	ok "runtime directory present"
	if ! grep -q '^xp-client:' "$PRIMARY/etc/passwd"; then
		fail "the core account was not created"
	fi
	ok "core account created"
	# The account only proves the drop when the running core actually has that uid: a
	# daemon that created the account and then spawned the core as root would look
	# identical from /etc/passwd (ADR 0052).
	want=$(grep '^xp-client:' "$PRIMARY/etc/passwd" | cut -d: -f3)
	core_pattern="^/usr/bin/xp-client( --profile [^ ]+)? --role core --config /etc/xp-client/config.json"
	core_pid=$(pgrep -f "$core_pattern" | head -n 1)
	if [ -z "$core_pid" ]; then
		fail "no core process is running"
	fi
	got=$(ps -o uid= -p "$core_pid" | tr -d ' ')
	if [ "$got" != "$want" ]; then
		fail "the core runs as uid $got instead of $want"
	fi
	ok "core runs under the dedicated account (uid $want)"
}

# $1 is keep to accept the credentials --keep-config preserves.
expect_clean() {
	if ip rule show | grep -q "5215:"; then
		fail "the steering rule survived"
	fi
	ok "steering rule gone"
	if [ -n "$(ip route show table 100)" ]; then
		ip route show table 100 >&2
		fail "table 100 is not empty"
	fi
	ok "table 100 empty"
	if ip -4 addr show dev lo | grep -q "10.99.0.2/32"; then
		fail "the DNS VIP source address survived"
	fi
	ok "DNS VIP source removed"
	if [ -n "$(chroot "$PRIMARY" uci -q show firewall | grep xp_client || true)" ]; then
		chroot "$PRIMARY" uci -q show firewall | grep xp_client >&2
		fail "the firewall zone survived"
	fi
	ok "firewall zone gone"
	if [ -L "$PRIMARY/etc/rc.d/S95xp-client" ]; then
		fail "the enable link survived"
	fi
	ok "enable link gone"
	if [ -e "$PRIMARY/tmp/dnsmasq.d/xp-client.conf" ]; then
		fail "the dnsmasq drop-in survived"
	fi
	ok "dnsmasq drop-in gone"
	if [ -e "$PRIMARY/var/run/xp-client" ]; then
		fail "the runtime directory survived"
	fi
	ok "runtime directory gone"
	if grep -q '^xp-client:' "$PRIMARY/etc/passwd"; then
		fail "the core account survived"
	fi
	ok "core account gone"
	if [ "$1" = keep ]; then
		if [ ! -f "$PRIMARY/etc/xp-client/config.json" ] ||
			[ ! -f "$PRIMARY/etc/xp-client/token" ]; then
			fail "--keep-config dropped the credentials"
		fi
		ok "credentials kept for a reinstall"
	else
		if [ -e "$PRIMARY/etc/xp-client" ]; then
			ls -la "$PRIMARY/etc/xp-client" >&2
			fail "the credentials survived"
		fi
		ok "credentials gone"
	fi
	if pgrep -f "^/usr/bin/xp-client" >/dev/null 2>&1; then
		fail "xp-client is still running"
	fi
	ok "no process left"
	sleep 1
	if [ -d /sys/class/net/xp0 ]; then
		fail "xp0 survived"
	fi
	ok "tun gone"
}

# Removal only takes what the package can prove it wrote. An operator zone that
# happens to be named xp, and a hand-written drop-in that merely shares our
# filename, must both survive it.
create_operator_objects() {
	chroot "$PRIMARY" uci -q set firewall.opxp=zone
	chroot "$PRIMARY" uci -q set firewall.opxp.name='xp'
	chroot "$PRIMARY" uci -q set firewall.opxp.device='xp0'
	chroot "$PRIMARY" uci -q commit firewall
	# No ownership marker on the first line: the file is not ours.
	printf 'server=/#/10.99.0.9\n' >"$PRIMARY/tmp/dnsmasq.d/xp-client.conf"
}

expect_operator_objects_survive() {
	if [ "$(chroot "$PRIMARY" uci -q get firewall.opxp.name)" != xp ]; then
		fail "the operator zone was deleted"
	fi
	ok "operator zone named xp survived"
	if [ -n "$(chroot "$PRIMARY" uci -q get firewall.xp_client_lan_to_xp)" ]; then
		fail "a forwarding the package added survived"
	fi
	ok "package forwardings gone"
	if ! grep -q '10.99.0.9' "$PRIMARY/tmp/dnsmasq.d/xp-client.conf" 2>/dev/null; then
		fail "the hand-written drop-in was deleted"
	fi
	ok "hand-written drop-in survived"
}

# opkg removes what the package lists and nothing else; the same removal is the
# only fair baseline for the file-set comparison.
remove_package_files() {
	(
		cd "$ROOT/packaging/openwrt/files"
		find . -type f -print
	) | while read -r file; do
		rm -f "$PRIMARY/$file"
	done
	rm -f "$PRIMARY/usr/bin/xp-client"
}

[ "$(id -u)" = 0 ] || fail "run as root: chroot, bind mounts and ip rule need it"
[ -x "$BIN/xp-client" ] || fail "missing $BIN/xp-client"
command -v chroot >/dev/null || fail "chroot is required"
command -v python3 >/dev/null || fail "python3 is required"
command -v openssl >/dev/null || fail "openssl is required"

if [ ! -f "$CACHE" ]; then
	echo "downloading $URL"
	curl -fsSL --max-time 600 -o "$CACHE.part" "$URL" || fail "download failed"
	mv "$CACHE.part" "$CACHE"
fi

echo "uninstall gate: OpenWrt $VERSION rootfs"
release_mounts
rm -rf "$WORK" || fail "cannot clear $WORK; a mount is still busy"
mkdir -p "$WORK" "$PRIMARY" "$PRISTINE"
# A marker from an aborted gate proves these host objects are ours; without it, refuse
# to touch steering state an operator or another tool may own.
if [ -f "$GATE_STATE" ]; then
	ip rule del pref 5215 2>/dev/null || true
	ip route flush table 100 2>/dev/null || true
	ip addr del 10.99.0.2/32 dev lo 2>/dev/null || true
	rm -f "$GATE_STATE"
fi
if ip rule show | grep -q '^5215:' || [ -n "$(ip route show table 100)" ] ||
	ip -4 addr show dev lo | grep -q '10.99.0.2/32'; then
	fail "pre-existing steering objects (5215/table 100/10.99.0.2); refusing to remove them"
fi
tar -xzf "$CACHE" -C "$PRIMARY"
tar -xzf "$CACHE" -C "$PRISTINE"

snapshot "$PRISTINE" >"$WORK/pristine.txt"
snapshot "$PRIMARY" >"$WORK/primary-before.txt"
if ! cmp -s "$WORK/pristine.txt" "$WORK/primary-before.txt"; then
	fail "the two extractions differ; the comparison below would be meaningless"
fi

# The daemon opens /dev/urandom for the admin token and /dev/net/tun for the
# interface, and the routing helper probes /sys/class/net. Each device node is
# bound on its own: binding the whole of /dev here hands the chroot an
# unreadable zero-byte shadow of urandom, which only surfaces much later as an
# unrelated "the core did not create xp0".
mkdir -p "$PRIMARY/dev/net"
for node in null zero random urandom; do
	: >"$PRIMARY/dev/$node"
	mount --bind "/dev/$node" "$PRIMARY/dev/$node" || fail "bind /dev/$node"
done
: >"$PRIMARY/dev/net/tun"
mount --bind /dev/net/tun "$PRIMARY/dev/net/tun" || fail "bind /dev/net/tun"
mount --bind /proc "$PRIMARY/proc" || fail "bind mount /proc"
mount --bind /sys "$PRIMARY/sys" || fail "bind mount /sys"

bytes=$(chroot "$PRIMARY" /bin/sh -c 'head -c 8 /dev/urandom | wc -c')
[ "$bytes" = 8 ] || fail "the chroot cannot read /dev/urandom"
ok "chroot device nodes usable"

# /etc/init.d/boot creates this through procd on a real boot; without it the
# enable step cannot take its lock and the service silently stays disabled,
# which would look like a package defect instead of a chroot gap.
mkdir -p "$PRIMARY/var/lock"

# lan_device falls back to br-lan when netifd cannot answer; the rule needs the
# device to exist, and a bridge is what carries it on a real router.
if [ ! -d /sys/class/net/br-lan ]; then
	ip link add name br-lan type bridge || fail "create br-lan"
	ip link set br-lan up
	BRIDGE_CREATED=1
fi

echo "install"
install_tree
start_daemon
apply_state
expect_installed

echo "uninstall"
# An interrupted store::save leaves its staging file beside the document; the
# uninstaller has to remove it so the directory can go away with no credentials left.
: >"$PRIMARY/etc/xp-client/.config.json.4242.tmp"
chroot "$PRIMARY" /usr/libexec/xp-client-uninstall >>"$WORK/uninstall.log" 2>&1 ||
	fail "the uninstall script failed"
expect_clean purge

echo "uninstall again (idempotent)"
chroot "$PRIMARY" /usr/libexec/xp-client-uninstall >>"$WORK/uninstall.log" 2>&1 ||
	fail "a second uninstall failed"
ok "a second uninstall exits zero"

echo "reinstall with --keep-config"
install_tree
start_daemon
apply_state
chroot "$PRIMARY" /usr/libexec/xp-client-uninstall --keep-config >>"$WORK/uninstall.log" 2>&1 ||
	fail "the --keep-config uninstall failed"
expect_clean keep

# The install path reuses an existing zone named xp instead of doubling it, and
# the removal path must not mistake that reused section for its own.
echo "operator objects"
install_tree
create_operator_objects
chroot "$PRIMARY" /etc/uci-defaults/90-xp-client-firewall >>"$WORK/install.log" 2>&1 ||
	fail "the firewall defaults failed on a reused zone"
if [ -n "$(chroot "$PRIMARY" uci -q get firewall.xp_client)" ]; then
	fail "the operator zone was doubled instead of reused"
fi
ok "operator zone reused, not doubled"
chroot "$PRIMARY" /usr/libexec/xp-client-uninstall >>"$WORK/uninstall.log" 2>&1 ||
	fail "the uninstall failed with operator objects present"
expect_operator_objects_survive
# Drop the operator objects again, so the comparison below keeps its baseline.
chroot "$PRIMARY" uci -q delete firewall.opxp
chroot "$PRIMARY" uci -q commit firewall
rm -f "$PRIMARY/tmp/dnsmasq.d/xp-client.conf"
expect_clean purge

echo "final removal"
chroot "$PRIMARY" /usr/libexec/xp-client-uninstall >>"$WORK/uninstall.log" 2>&1 ||
	fail "the final uninstall failed"
remove_package_files
snapshot "$PRIMARY" >"$WORK/primary-after.txt"
if ! diff -u "$WORK/pristine.txt" "$WORK/primary-after.txt" >"$WORK/residue.diff"; then
	cat "$WORK/residue.diff" >&2
	fail "files outside the package survived the uninstall"
fi
ok "file set identical to a pristine rootfs"

echo "uninstall-gate: PASS"
