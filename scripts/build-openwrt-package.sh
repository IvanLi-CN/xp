#!/bin/sh
# Assembles the OpenWrt package tree from a cross-compiled musl binary.
set -eu
ROOT=$(cd "$(dirname "$0")/.." && pwd)
BIN=${1:-${BIN:-$ROOT/target/aarch64-unknown-linux-musl/release/xp-client}}
[ -x "$BIN" ] || { echo "missing binary: $BIN" >&2; exit 2; }
OUT=${OUT:-$ROOT/dist/openwrt-xp-client}
rm -rf "$OUT"
mkdir -p "$OUT/usr/bin" "$OUT/etc/init.d" "$OUT/etc/config" "$OUT/etc/xp-client"
cp "$BIN" "$OUT/usr/bin/xp-client"
chmod 755 "$OUT/usr/bin/xp-client"
cp "$ROOT/packaging/openwrt/files/etc/init.d/xp-client" "$OUT/etc/init.d/xp-client"
chmod 755 "$OUT/etc/init.d/xp-client"
cp "$ROOT/packaging/openwrt/files/etc/config/xp-client" "$OUT/etc/config/xp-client"
cp "$ROOT/packaging/openwrt/files/etc/xp-client/config.json" "$OUT/etc/xp-client/config.json"
mkdir -p "$OUT/usr/lib/lua/luci/controller"
mkdir -p "$OUT/usr/share/luci/menu.d"
mkdir -p "$OUT/www/luci-static/resources/view"
cp "$ROOT/packaging/openwrt/luci/luasrc/controller/xp-client.lua" \
    "$OUT/usr/lib/lua/luci/controller/xp-client.lua"
cp "$ROOT/packaging/openwrt/luci/root/usr/share/luci/menu.d/luci-app-xp-client.json" \
    "$OUT/usr/share/luci/menu.d/luci-app-xp-client.json"
cp "$ROOT/packaging/openwrt/luci/root/htdocs/luci-static/resources/view/xp-client.js" \
    "$OUT/www/luci-static/resources/view/xp-client.js"

sh -n "$OUT/etc/init.d/xp-client"
if command -v luac >/dev/null 2>&1; then
    luac -p "$OUT/usr/lib/lua/luci/controller/xp-client.lua"
    echo "luac=ok"
else
    echo "luac=not-installed (controller syntax not checked)"
fi
find "$OUT" -type f | sort
echo "PACKAGE_OK $OUT"
