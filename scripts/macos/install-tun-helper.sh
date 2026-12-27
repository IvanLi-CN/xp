#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
HELPER_SRC="${1:-/Applications/XP.app/Contents/MacOS/xp-tun-helper}"
ALLOWED_UID="${2:-$(id -u)}"
HELPER_DST="/Library/PrivilegedHelperTools/cc.ivanli.xp.tun-helper"
PLIST_SRC="$REPO_ROOT/packaging/macos/cc.ivanli.xp.tun-helper.plist"
PLIST_DST="/Library/LaunchDaemons/cc.ivanli.xp.tun-helper.plist"

if [[ "$(uname -s)" != "Darwin" ]]; then
  echo "install-tun-helper.sh must run on macOS" >&2
  exit 2
fi

if [[ ! -x "$HELPER_SRC" ]]; then
  echo "helper binary not executable: $HELPER_SRC" >&2
  exit 2
fi

if [[ ! "$ALLOWED_UID" =~ ^[0-9]+$ ]]; then
  echo "invalid allowed UID: $ALLOWED_UID" >&2
  exit 2
fi

TMP_PLIST="$(mktemp)"
trap 'rm -f "$TMP_PLIST"' EXIT
sed "s/@ALLOWED_UID@/$ALLOWED_UID/g" "$PLIST_SRC" > "$TMP_PLIST"

sudo install -d -o root -g wheel -m 0755 /Library/PrivilegedHelperTools
sudo install -o root -g wheel -m 0755 "$HELPER_SRC" "$HELPER_DST"
sudo install -o root -g wheel -m 0644 "$TMP_PLIST" "$PLIST_DST"
sudo launchctl bootout system/cc.ivanli.xp.tun-helper >/dev/null 2>&1 || true
sudo launchctl bootstrap system "$PLIST_DST"

echo "Installed and bootstrapped cc.ivanli.xp.tun-helper for UID $ALLOWED_UID"
