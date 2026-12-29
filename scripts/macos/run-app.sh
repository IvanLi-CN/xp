#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
APP_BIN="$REPO_ROOT/target/macos/XP.app/Contents/MacOS/xp-client-desktop"

if [[ ! -x "$APP_BIN" ]]; then
  "$SCRIPT_DIR/build-app.sh"
fi

if [[ "${1:-}" == "--demo" ]]; then
  DEMO_DIR="$(mktemp -d -t xp-client-demo)"
  echo "Launching isolated demo fixture in $DEMO_DIR"
  exec "$APP_BIN" --demo-fixture "$DEMO_DIR"
fi

exec "$APP_BIN" "$@"
