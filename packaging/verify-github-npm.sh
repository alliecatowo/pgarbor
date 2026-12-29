#!/usr/bin/env bash
# SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
# Pack first so the SQL tests exercise exactly the bytes sent to GitHub.
set -euo pipefail
unset PGARBOR_LIB
stage=$(cd "$1" && pwd)
version=$(cat packaging/VERSION)
out="$stage/packed"
mkdir "$out"
for name in pgarbor pgarbor-wasm; do
  (cd "$stage/$name"; npm pack --silent --ignore-scripts --pack-destination "$out")
  tar -xOzf "$out/alliecatowo-$name-$version.tgz" package/THIRD_PARTY_NOTICES.md | cmp - THIRD_PARTY_NOTICES.md
done
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cd "$work"
echo '{"private":true}' > package.json
npm install --ignore-scripts --no-audit --no-fund "$out"/*.tgz
node --input-type=module <<'JS'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import native from '@alliecatowo/pgarbor'
import init, { exec_params } from '@alliecatowo/pgarbor-wasm'
const db = native.connect('orchard.pga')
try {
  assert.deepEqual(db.exec('SELECT 6*7, NULL').rows, [['42', null]])
} finally {
  db.close()
}
const wasm = import.meta.resolve('@alliecatowo/pgarbor-wasm/pgarbor_wasm_bg.wasm')
await init({module_or_path: readFileSync(new URL(wasm))})
assert.deepEqual(JSON.parse(exec_params('SELECT $1::int*7, NULL', ['6'])).results[0].rows, [['42', null]])
console.log('GitHub native and WASM npm archives passed SQL and notice checks')
JS
