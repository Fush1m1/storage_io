#!/bin/sh
# Builds build/CFlashIO.xcframework (Rust staticlib + include/flashio.h) for
# macOS, iOS and the iOS Simulator. Package.swift links it as a binaryTarget.
set -eu
cd "$(dirname "$0")/.."

MACOS="aarch64-apple-darwin x86_64-apple-darwin"
IOS="aarch64-apple-ios"
SIM="aarch64-apple-ios-sim x86_64-apple-ios"

rustup target add $MACOS $IOS $SIM >/dev/null
for t in $MACOS $IOS $SIM; do
    cargo build --release --lib --target "$t"
done

lib() { for t in "$@"; do printf 'target/%s/release/libflashio.a ' "$t"; done; }
OUT=build
rm -rf "$OUT/CFlashIO.xcframework" "$OUT/macos" "$OUT/sim"
mkdir -p "$OUT/macos" "$OUT/sim"
lipo -create $(lib $MACOS) -output "$OUT/macos/libflashio.a"
lipo -create $(lib $SIM) -output "$OUT/sim/libflashio.a"

xcodebuild -create-xcframework \
    -library "$OUT/macos/libflashio.a" -headers include \
    -library "target/$IOS/release/libflashio.a" -headers include \
    -library "$OUT/sim/libflashio.a" -headers include \
    -output "$OUT/CFlashIO.xcframework"
