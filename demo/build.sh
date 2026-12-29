#!/bin/sh
# Build the wasm demo into demo/web/pkg. Needs: rustup target wasm32-unknown-unknown,
# wasm-bindgen 0.2.129. From a checkout run mise run wasm.
set -e
cd "$(dirname "$0")/.."
cargo build --locked -p pgarbor-wasm --target wasm32-unknown-unknown --release
# Keep in-progress writes out of the directory read by the console build.
mkdir -p demo/web/pkg
stage=$(mktemp -d demo/web/pkg/.build.XXXXXXXX)
trap 'rm -rf "$stage"' EXIT
wasm-bindgen --target web --out-dir "$stage" --out-name pgarbor_wasm \
  "${CARGO_TARGET_DIR:-target}/wasm32-unknown-unknown/release/pgarbor_wasm.wasm"
wasm_file="$stage/pgarbor_wasm_bg.wasm"
if command -v wasm-opt >/dev/null 2>&1; then
  echo "running wasm-opt -Oz..."
  wasm-opt -Oz --enable-bulk-memory --enable-nontrapping-float-to-int \
    -o "$wasm_file.opt" "$wasm_file"
  mv -f "$wasm_file.opt" "$wasm_file"
else
  echo "info: wasm-opt not found on PATH; skipping wasm-opt -Oz optimization"
fi
for file in "$stage"/pgarbor_wasm*; do
  mv -f "$file" demo/web/pkg/
done
report_size() {
  label="$1"
  bytes="$2"
  mib=$(awk -v b="$bytes" 'BEGIN { printf "%.2f", b / 1048576 }')
  printf "  %-10s %10s bytes (%s MiB)\n" "$label:" "$bytes" "$mib"
}
final_wasm="demo/web/pkg/pgarbor_wasm_bg.wasm"
raw_bytes=$(wc -c < "$final_wasm" | tr -d ' ')
gzip_bytes=$(gzip -9 -c "$final_wasm" | wc -c | tr -d ' ')
echo "wasm bundle sizes ($final_wasm):"
report_size "raw" "$raw_bytes"
report_size "gzip -9" "$gzip_bytes"
if command -v brotli >/dev/null 2>&1; then
  brotli_bytes=$(brotli -q 9 -c "$final_wasm" | wc -c | tr -d ' ')
  report_size "brotli" "$brotli_bytes"
else
  echo "  brotli:    (not installed; skipping)"
fi
echo "built demo/web/pkg; serve with: python3 -m http.server -d demo/web 8000"
