#!/usr/bin/env bash
# Cross-compiles ios-builder into NXBuilderIOS.xcframework (iOS arm64 device + iOS arm64 simulator)
# for embedding in DmShell.app via frontend-ios / project-shell.yml.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")" && pwd)"
OUT="${1:-$ROOT/build/NXBuilderIOS.xcframework}"
BUILD_SIM="${NXBUILDER_BUILD_SIM:-1}"

cd "$ROOT"

rustup target add aarch64-apple-ios
if [ "$BUILD_SIM" = "1" ]; then
    rustup target add aarch64-apple-ios-sim
fi

# Ensure iOS deployment floor matches frontend-ios (iOS 26.0)
export IPHONEOS_DEPLOYMENT_TARGET="${IPHONEOS_DEPLOYMENT_TARGET:-26.0}"

cargo build --release --target aarch64-apple-ios
ARGS=(
    -library "$ROOT/target/aarch64-apple-ios/release/libnxbuilder_ios.a"
    -headers "$ROOT/include"
)

if [ "$BUILD_SIM" = "1" ]; then
    cargo build --release --target aarch64-apple-ios-sim
    ARGS+=(
        -library "$ROOT/target/aarch64-apple-ios-sim/release/libnxbuilder_ios.a"
        -headers "$ROOT/include"
    )
fi

rm -rf "$OUT"
mkdir -p "$(dirname "$OUT")"
xcodebuild -create-xcframework "${ARGS[@]}" -output "$OUT"
echo "Built $OUT"
