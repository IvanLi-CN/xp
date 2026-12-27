#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"

if ! command -v cargo-ndk >/dev/null 2>&1; then
  echo "missing cargo-ndk; install with: cargo install cargo-ndk" >&2
  exit 2
fi

if [[ -z "${ANDROID_NDK_HOME:-}" ]]; then
  echo "missing ANDROID_NDK_HOME pointing at the Android NDK root" >&2
  exit 2
fi

if [[ -z "${ANDROID_JAR:-}" ]]; then
  ANDROID_SDK_DIR="${ANDROID_HOME:-${ANDROID_SDK_ROOT:-}}"
  if [[ -n "$ANDROID_SDK_DIR" && -d "$ANDROID_SDK_DIR/platforms" ]]; then
    if [[ -n "${ANDROID_PLATFORM:-}" && -f "$ANDROID_SDK_DIR/platforms/android-${ANDROID_PLATFORM}/android.jar" ]]; then
      export ANDROID_JAR="$ANDROID_SDK_DIR/platforms/android-${ANDROID_PLATFORM}/android.jar"
    else
      LATEST_JAR="$(find "$ANDROID_SDK_DIR/platforms" -mindepth 2 -maxdepth 2 -name android.jar | sort -V | tail -n 1)"
      if [[ -n "$LATEST_JAR" ]]; then
        export ANDROID_JAR="$LATEST_JAR"
      fi
    fi
  fi
fi

# Verify pure-ring dependency isolation before cross-compiling Android .so libraries.
if cargo tree -p xp-client-android --target aarch64-linux-android -i aws-lc-sys >/dev/null 2>&1; then
  echo "error: aws-lc-sys leaked into xp-client-android dependency graph" >&2
  exit 1
fi

cd "$REPO_ROOT"
VERSION="$(python3 - <<'PY'
import tomllib
from pathlib import Path
data = tomllib.loads(Path("crates/xp-client-android/Cargo.toml").read_text(encoding="utf-8"))
print(data["package"]["version"])
PY
)"
export XP_CLIENT_VERSION="$VERSION"

cargo ndk \
  -t arm64-v8a \
  -t x86_64 \
  -o android/app/src/main/jniLibs \
  build --locked --release -p xp-client-android

cd "$REPO_ROOT/android"
if [[ -x "./gradlew" ]]; then
  ./gradlew assembleRelease
elif command -v gradle >/dev/null 2>&1; then
  gradle assembleRelease
else
  echo "missing gradle/gradlew in PATH or android/" >&2
  exit 2
fi
