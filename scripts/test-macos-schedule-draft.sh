#!/bin/bash
# Compile and run the pure Swift schedule-draft default test.
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

for cmd in xcrun mktemp; do
  command -v "$cmd" >/dev/null || { echo "Missing test tool: $cmd" >&2; exit 1; }
done

ARCH="$(uname -m)"
case "$ARCH" in
  arm64|x86_64) ;;
  *) echo "Unsupported macOS arch: $ARCH" >&2; exit 1 ;;
esac

TEST_ROOT="$(mktemp -d)"
trap 'rm -rf -- "$TEST_ROOT"' EXIT

xcrun swiftc -O -target "$ARCH-apple-macos13.0" \
  platform/macos/QADREN/ScheduleDraft.swift \
  platform/macos/Tests/ScheduleDraftDefaultsTests.swift \
  -o "$TEST_ROOT/schedule-draft-defaults-tests"
"$TEST_ROOT/schedule-draft-defaults-tests"
