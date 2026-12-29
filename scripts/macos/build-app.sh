#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
OUT_DIR="$REPO_ROOT/target/macos"
PROFILE="debug"
ARCHIVE=0
BUNDLE_BINS=("xp-client-desktop")

while [[ $# -gt 0 ]]; do
  case "$1" in
    --release)
      PROFILE="release"
      shift
      ;;
    --archive)
      ARCHIVE=1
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

VERSION="$(python3 - "$REPO_ROOT/crates/xp-client-macos/Cargo.toml" <<'PY'
import sys
import tomllib
from pathlib import Path
data = tomllib.loads(Path(sys.argv[1]).read_text(encoding="utf-8"))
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

python3 "$SCRIPT_DIR/generate-app-icon.py" "$APP_DIR/Contents/Resources/AppIcon.icns"

sed "s/@VERSION@/$VERSION/g" "$REPO_ROOT/packaging/macos/Info.plist.in" \
  > "$APP_DIR/Contents/Info.plist"

plutil -lint "$APP_DIR/Contents/Info.plist"
codesign --force --deep --sign - "$APP_DIR"
codesign --verify --deep --strict "$APP_DIR"
"$APP_DIR/Contents/MacOS/xp-client-desktop" --check-bundle

echo "Built and verified: $APP_DIR"

if [[ "$ARCHIVE" -eq 1 ]]; then
  ZIP_PATH="$OUT_DIR/XP-$VERSION-macos.zip"
  rm -f "$ZIP_PATH"
  ditto -c -k --sequesterRsrc --keepParent "$APP_DIR" "$ZIP_PATH"
  shasum -a 256 "$ZIP_PATH"
  echo "Archived: $ZIP_PATH"
fi
