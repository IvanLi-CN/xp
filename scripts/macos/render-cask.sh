#!/usr/bin/env bash
set -euo pipefail

VERSION=""
SHA256=""
OUTPUT=""

while [[ $# -gt 0 ]]; do
  case "$1" in
    --version)
      VERSION="${2:-}"
      shift 2
      ;;
    --sha256)
      SHA256="${2:-}"
      shift 2
      ;;
    --output)
      OUTPUT="${2:-}"
      shift 2
      ;;
    *)
      echo "unknown argument: $1" >&2
      exit 2
      ;;
  esac
done

if [[ ! "$VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  echo "invalid stable version (expected X.Y.Z): $VERSION" >&2
  exit 2
fi

if [[ ! "$SHA256" =~ ^[0-9a-f]{64}$ ]]; then
  echo "invalid sha256 (expected 64 lowercase hex chars): $SHA256" >&2
  exit 2
fi

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
TEMPLATE="$REPO_ROOT/packaging/macos/xp-client.rb.in"

rendered="$(sed -e "s/@VERSION@/$VERSION/g" -e "s/@SHA256@/$SHA256/g" "$TEMPLATE")"

if [[ -n "$OUTPUT" ]]; then
  mkdir -p "$(dirname "$OUTPUT")"
  printf '%s\n' "$rendered" > "$OUTPUT"
else
  printf '%s\n' "$rendered"
fi
