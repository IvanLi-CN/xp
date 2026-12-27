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

# Verify pure-ring dependency isolation before cross-compiling Android .so libraries.
if cargo tree -p xp-client-android -i aws-lc-sys >/dev/null 2>&1; then
  echo "error: aws-lc-sys leaked into xp-client-android dependency graph" >&2
  exit 1
fi

cd "$REPO_ROOT"
cargo ndk \
  -t arm64-v8a \
  -t x86_64 \
  -o android/app/src/main/jniLibs \
  build --release -p xp-client-android

cd "$REPO_ROOT/android"
if [[ -x "./gradlew" ]]; then
  ./gradlew assembleRelease
elif command -v gradle >/dev/null 2>&1; then
  gradle assembleRelease
else
  echo "missing gradle/gradlew in PATH or android/" >&2
  exit 2
fi
