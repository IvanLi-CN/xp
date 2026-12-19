#!/bin/sh
# Assembles the OpenWrt package tree from a cross-compiled musl binary.
set -eu
ROOT=$(cd "$(dirname "$0")/.." && pwd)
BIN=${1:-${BIN:-$ROOT/target/aarch64-unknown-linux-musl/release/xp-client}}
[ -x "$BIN" ] || { echo "missing binary: $BIN" >&2; exit 2; }
OUT=${OUT:-$ROOT/dist/openwrt-xp-client}
FILES=$ROOT/packaging/openwrt/files
rm -rf "$OUT"
mkdir -p "$OUT/usr/bin" "$OUT/usr/libexec" "$OUT/etc/init.d" "$OUT/etc/config" \
    "$OUT/etc/xp-client" "$OUT/etc/uci-defaults" "$OUT/etc/hotplug.d/net" \
    "$OUT/etc/hotplug.d/iface" "$OUT/usr/lib/lua/luci/controller" \
    "$OUT/usr/share/luci/menu.d" "$OUT/usr/share/rpcd/acl.d" \
    "$OUT/www/luci-static/resources/view"

cp "$BIN" "$OUT/usr/bin/xp-client"
cp "$FILES/etc/init.d/xp-client" "$OUT/etc/init.d/xp-client"
cp "$FILES/usr/libexec/xp-client-routing" "$OUT/usr/libexec/xp-client-routing"
cp "$FILES/usr/libexec/xp-client-uninstall" "$OUT/usr/libexec/xp-client-uninstall"
cp "$FILES/etc/uci-defaults/90-xp-client-firewall" "$OUT/etc/uci-defaults/90-xp-client-firewall"
cp "$FILES/etc/uci-defaults/60-xp-client-user" "$OUT/etc/uci-defaults/60-xp-client-user"
cp "$FILES/etc/hotplug.d/net/90-xp-client" "$OUT/etc/hotplug.d/net/90-xp-client"
cp "$FILES/etc/hotplug.d/iface/90-xp-client" "$OUT/etc/hotplug.d/iface/90-xp-client"
cp "$FILES/etc/config/xp-client" "$OUT/etc/config/xp-client"
cp "$FILES/etc/xp-client/config.json" "$OUT/etc/xp-client/config.json"
chmod 755 "$OUT/usr/bin/xp-client" "$OUT/etc/init.d/xp-client" \
    "$OUT/usr/libexec/xp-client-routing" "$OUT/usr/libexec/xp-client-uninstall" \
    "$OUT/etc/uci-defaults/90-xp-client-firewall" \
    "$OUT/etc/uci-defaults/60-xp-client-user" \
    "$OUT/etc/hotplug.d/net/90-xp-client" "$OUT/etc/hotplug.d/iface/90-xp-client"
chmod 600 "$OUT/etc/xp-client/config.json"
# The document carries the endpoint credentials, so the directory it lives in is not
# world-readable either.
chmod 700 "$OUT/etc/xp-client"

cp "$ROOT/packaging/openwrt/luci/luasrc/controller/xp-client.lua" \
    "$OUT/usr/lib/lua/luci/controller/xp-client.lua"
cp "$ROOT/packaging/openwrt/luci/root/usr/share/luci/menu.d/luci-app-xp-client.json" \
    "$OUT/usr/share/luci/menu.d/luci-app-xp-client.json"
cp "$ROOT/packaging/openwrt/luci/root/usr/share/rpcd/acl.d/luci-app-xp-client.json" \
    "$OUT/usr/share/rpcd/acl.d/luci-app-xp-client.json"
cp "$ROOT/packaging/openwrt/luci/root/htdocs/luci-static/resources/view/xp-client.js" \
    "$OUT/www/luci-static/resources/view/xp-client.js"
chmod 644 "$OUT/usr/lib/lua/luci/controller/xp-client.lua" \
    "$OUT/usr/share/luci/menu.d/luci-app-xp-client.json" \
    "$OUT/usr/share/rpcd/acl.d/luci-app-xp-client.json" \
    "$OUT/www/luci-static/resources/view/xp-client.js"

for script in "$OUT/etc/init.d/xp-client" "$OUT/usr/libexec/xp-client-routing" \
    "$OUT/usr/libexec/xp-client-uninstall" \
    "$OUT/etc/uci-defaults/90-xp-client-firewall" \
    "$OUT/etc/uci-defaults/60-xp-client-user" \
    "$OUT/etc/hotplug.d/net/90-xp-client" \
    "$OUT/etc/hotplug.d/iface/90-xp-client"; do
    sh -n "$script"
done
echo "sh-n=ok"

# A truncated JSON asset is a silently dead menu entry or an unreadable ACL, so the
# documents are parsed before the tree is handed out.
command -v python3 >/dev/null 2>&1 || {
    echo "python3 is required to validate the JSON assets" >&2
    exit 3
}
for doc in "$OUT/usr/share/luci/menu.d/luci-app-xp-client.json" \
    "$OUT/usr/share/rpcd/acl.d/luci-app-xp-client.json" \
    "$OUT/etc/xp-client/config.json"; do
    python3 -c 'import json,sys; json.load(open(sys.argv[1]))' "$doc"
done
echo "json=ok"
command -v luac >/dev/null 2>&1 || {
    echo "luac is required to validate the LuCI controller" >&2
    exit 3
}
luac -p "$OUT/usr/lib/lua/luci/controller/xp-client.lua"
echo "luac=ok"
find "$OUT" -type f | sort
echo "PACKAGE_OK $OUT"
