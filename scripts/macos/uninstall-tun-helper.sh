#!/usr/bin/env bash
set -euo pipefail

if [[ "$(uname -s)" != "Darwin" ]]; then
  echo "uninstall-tun-helper.sh must run on macOS" >&2
  exit 2
fi

sudo launchctl bootout system/cc.ivanli.xp.tun-helper >/dev/null 2>&1 || true
sudo rm -f /Library/LaunchDaemons/cc.ivanli.xp.tun-helper.plist
sudo rm -f /Library/PrivilegedHelperTools/cc.ivanli.xp.tun-helper
sudo rm -f /var/run/xp-tun-helper.sock

echo "Removed cc.ivanli.xp.tun-helper"
