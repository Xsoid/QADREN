#!/bin/bash
# Compile and run the native Scenario source-wins confirmation test.
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

for cmd in cargo xcrun mktemp; do
  command -v "$cmd" >/dev/null || { echo "Missing test tool: $cmd" >&2; exit 1; }
done

ARCH="$(uname -m)"
case "$ARCH" in
  arm64) TARGET="aarch64-apple-darwin" ;;
  x86_64) TARGET="x86_64-apple-darwin" ;;
  *) echo "Unsupported macOS arch: $ARCH" >&2; exit 1 ;;
esac

export MACOSX_DEPLOYMENT_TARGET=13.0
cargo build --release --manifest-path core/Cargo.toml --target "$TARGET" --lib
TEST_ROOT="$(mktemp -d)"
trap 'rm -rf -- "$TEST_ROOT"' EXIT
mkdir -p "$TEST_ROOT/data-root"
export QADREN_DATA_ROOT="$(cd "$TEST_ROOT/data-root" && pwd -P)"

SOURCES=()
for source in platform/macos/QADREN/*.swift platform/macos/QADREN/Widgets/*.swift; do
  [[ "$source" == "platform/macos/QADREN/QADRENApp.swift" ]] || SOURCES+=("$source")
done

xcrun swiftc -O -target "$ARCH-apple-macos13.0" \
  -framework SwiftUI -framework AppKit -framework Foundation -framework ServiceManagement \
  -framework NetFS -framework Network -framework UserNotifications \
  "${SOURCES[@]}" \
  platform/macos/Tests/ScenarioSourceWinsConfirmationTests.swift \
  "$ROOT/core/target/$TARGET/release/libqadren_core.a" \
  -o "$TEST_ROOT/scenario-source-wins-confirmation-tests"
"$TEST_ROOT/scenario-source-wins-confirmation-tests"
