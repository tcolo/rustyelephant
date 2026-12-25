#!/bin/sh
# Build web/rustyelephant.wasm. It takes the target once:
#   rustup target add wasm32-wasip1
set -e
cd "$(dirname "$0")"
cargo build --release --locked -p rustyelephant-wasm --target wasm32-wasip1 --config profile.release.strip=true "$@"
target=${CARGO_TARGET_DIR:-../../target}
cp "$target/wasm32-wasip1/release/rustyelephant_wasm.wasm" web/rustyelephant.wasm
ls -l web/rustyelephant.wasm
