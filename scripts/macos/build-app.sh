#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
OUT_DIR="$REPO_ROOT/target/macos"
PROFILE="debug"
BUNDLE_BINS=("xp-client-desktop")

while [[ $# -gt 0 ]]; do
  case "$1" in
    --release)
      PROFILE="release"
      shift
      ;;
    --out-dir)
      OUT_DIR="${2:-}"
      shift 2
      ;;
    *)
      echo "unknown argument: $1" >&2
      exit 2
      ;;
  esac
done

if [[ "$(uname -s)" != "Darwin" ]]; then
  echo "build-app.sh must run on macOS" >&2
  exit 2
fi

VERSION="$(python3 - <<'PY'
import tomllib
from pathlib import Path
data = tomllib.loads(Path("crates/xp-client-macos/Cargo.toml").read_text(encoding="utf-8"))
print(data["package"]["version"])
PY
)"

BUILD_ARGS=(-p xp-client-macos)
if [[ "$PROFILE" == "release" ]]; then
  BUILD_ARGS+=(--release)
fi

XP_CLIENT_VERSION="$VERSION" cargo build "${BUILD_ARGS[@]}"

BIN_DIR="$REPO_ROOT/target/$PROFILE"
if [[ -x "$BIN_DIR/xp-tun-helper" ]]; then
  BUNDLE_BINS+=("xp-tun-helper")
fi

APP_DIR="$OUT_DIR/XP.app"
rm -rf "$APP_DIR"
mkdir -p "$APP_DIR/Contents/MacOS" "$APP_DIR/Contents/Resources"

for bin in "${BUNDLE_BINS[@]}"; do
  cp "$BIN_DIR/$bin" "$APP_DIR/Contents/MacOS/$bin"
  chmod 755 "$APP_DIR/Contents/MacOS/$bin"
done

sed "s/@VERSION@/$VERSION/g" "$REPO_ROOT/packaging/macos/Info.plist.in" \
  > "$APP_DIR/Contents/Info.plist"

plutil -lint "$APP_DIR/Contents/Info.plist"
codesign --force --deep --sign - "$APP_DIR"
codesign --verify --deep --strict "$APP_DIR"
"$APP_DIR/Contents/MacOS/xp-client-desktop" --check-bundle

echo "Built and verified: $APP_DIR"
