#!/bin/sh
# Build the wasm demo into demo/web/pkg. Needs: rustup target wasm32-unknown-unknown,
# wasm-bindgen 0.2.129. From a checkout run mise run wasm.
set -e
cd "$(dirname "$0")/.."
cargo build --locked -p pgarbor-wasm --target wasm32-unknown-unknown --release
wasm-bindgen --target web --out-dir demo/web/pkg --out-name pgarbor_wasm \
  "${CARGO_TARGET_DIR:-target}/wasm32-unknown-unknown/release/pgarbor_wasm.wasm"
echo "built demo/web/pkg; serve with: python3 -m http.server -d demo/web 8000"
