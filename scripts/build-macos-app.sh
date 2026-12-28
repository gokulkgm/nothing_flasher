#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
APP_DIR="$ROOT/target/release/Nothing Flasher.app"
BINARY_DIR="$APP_DIR/Contents/MacOS"
UNIVERSAL=0

if [[ "${1:-}" == "--universal" ]]; then
    UNIVERSAL=1
fi

if [[ "$(uname -s)" != "Darwin" ]]; then
    echo "This script must run on macOS." >&2
    exit 1
fi

mkdir -p "$BINARY_DIR" "$APP_DIR/Contents/Resources"

if [[ "$UNIVERSAL" == 1 ]]; then
    rustup target add aarch64-apple-darwin x86_64-apple-darwin
    cargo build --release --bin nothing-flasher --target aarch64-apple-darwin --manifest-path "$ROOT/Cargo.toml"
    cargo build --release --bin nothing-flasher --target x86_64-apple-darwin --manifest-path "$ROOT/Cargo.toml"
    lipo -create \
        "$ROOT/target/aarch64-apple-darwin/release/nothing-flasher" \
        "$ROOT/target/x86_64-apple-darwin/release/nothing-flasher" \
        -output "$BINARY_DIR/nothing-flasher"
else
    cargo build --release --bin nothing-flasher --manifest-path "$ROOT/Cargo.toml"
    cp "$ROOT/target/release/nothing-flasher" "$BINARY_DIR/nothing-flasher"
fi

cp "$ROOT/packaging/macos/Info.plist" "$APP_DIR/Contents/Info.plist"
chmod +x "$BINARY_DIR/nothing-flasher"

echo "Created $APP_DIR"
echo "The bundle is unsigned and unnotarized; sign and notarize it before public distribution."
