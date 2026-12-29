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

if [[ -t 0 ]]; then
  sudo install -d -o root -g wheel -m 0755 /Library/PrivilegedHelperTools
  sudo install -o root -g wheel -m 0755 "$HELPER_SRC" "$HELPER_DST"
  sudo install -o root -g wheel -m 0644 "$TMP_PLIST" "$PLIST_DST"
  sudo launchctl bootout system/cc.ivanli.xp.tun-helper >/dev/null 2>&1 || true
  sudo launchctl bootstrap system "$PLIST_DST"
else
  chmod 0644 "$TMP_PLIST"
  SHELL_CMD="$(python3 - "$HELPER_SRC" "$HELPER_DST" "$TMP_PLIST" "$PLIST_DST" <<'PY'
import shlex
import sys
src, dst, tmp_plist, plist_dst = (shlex.quote(arg) for arg in sys.argv[1:5])
print(
    "install -d -o root -g wheel -m 0755 /Library/PrivilegedHelperTools && "
    f"install -o root -g wheel -m 0755 {src} {dst} && "
    f"install -o root -g wheel -m 0644 {tmp_plist} {plist_dst} && "
    "(launchctl bootout system/cc.ivanli.xp.tun-helper >/dev/null 2>&1 || true) && "
    f"launchctl bootstrap system {plist_dst}"
)
PY
)"
  OSA_ARG="$(python3 - "$SHELL_CMD" <<'PY'
import sys
escaped = sys.argv[1].replace("\\", "\\\\").replace('"', '\\"')
print(f'do shell script "{escaped}" with administrator privileges')
PY
)"
  /usr/bin/osascript -e "$OSA_ARG"
fi

echo "Installed and bootstrapped cc.ivanli.xp.tun-helper for UID $ALLOWED_UID"
