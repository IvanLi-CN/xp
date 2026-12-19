#!/bin/sh
# Real-device gate: installs the package tree on a live OpenWrt router, proves the admin page
# and the schedule API answer there, then uninstalls and requires the persistent file set to
# come back unchanged.
#
# HOST=root@<router> sh scripts/xp-client-device-gate.sh
#
# PKG=<tar.gz> skips the local assembly and ships an already-cut package tree; without it the
# tree is cut by scripts/build-openwrt-package.sh, which needs python3 and luac on this host.
#
# The router-side script disarms the steering glue before starting the daemon: its rule
# matches `iif br-lan`, which is the interface the operator session arrives on, so a live rule
# would cut the connection that verifies the removal. The steering objects are covered by
# scripts/xp-client-uninstall-gate.sh in an isolated namespace instead.
set -eu
ROOT=$(cd "$(dirname "$0")/.." && pwd)
HOST=${HOST:-}
[ -n "$HOST" ] || {
	echo "set HOST=root@<router>" >&2
	exit 2
}
PKG=${PKG:-}
if [ -z "$PKG" ]; then
	BIN=${BIN:-$ROOT/target/x86_64-unknown-linux-musl/release}
	[ -x "$BIN/xp-client" ] || {
		echo "missing $BIN/xp-client" >&2
		exit 2
	}
	OUT=$ROOT/dist/openwrt-xp-client sh "$ROOT/scripts/build-openwrt-package.sh" \
		"$BIN/xp-client" >/dev/null || {
		echo "the package tree did not assemble" >&2
		exit 1
	}
	# The tree has to unpack into the router's real layout, so it is cut root-relative rather
	# than under the directory name the builder uses locally.
	TREE=$(mktemp -d)
	trap 'rm -rf "$TREE"' EXIT INT TERM
	PKG=$TREE/pkg.tgz
	tar -czf "$PKG" -C "$ROOT/dist/openwrt-xp-client" .
fi
[ -f "$PKG" ] || {
	echo "missing package tree: $PKG" >&2
	exit 2
}
scp -q "$PKG" "$HOST:/tmp/pkg.tgz" || {
	echo "could not copy the package tree to $HOST" >&2
	exit 1
}
scp -q "$ROOT/scripts/xp-client-device-gate.remote" "$HOST:/tmp/" || {
	echo "could not copy the router-side script to $HOST" >&2
	exit 1
}
# Not `exec`: replacing this shell discards the EXIT trap that removes the temp tree.
ssh "$HOST" 'sh /tmp/xp-client-device-gate.remote'
