#!/usr/bin/env bash
# SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
# Pack first so the SQL tests exercise exactly the bytes sent to GitHub.
set -euo pipefail
unset PGARBOR_LIB
version=$(cat packaging/VERSION)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
if [[ "$1" == --registry ]]; then
  : "${NODE_AUTH_TOKEN:?GitHub Packages read token required}"
  out="$work/downloads"
  mkdir "$out"
  export npm_config_userconfig="$work/registry.npmrc"
  export npm_config_cache="$work/cache"
  echo '//npm.pkg.github.com/:_authToken=${NODE_AUTH_TOKEN}' > "$npm_config_userconfig"
  for name in pgarbor pgarbor-wasm; do
    npm pack --silent --ignore-scripts --prefer-online --registry=https://npm.pkg.github.com \
      --pack-destination "$out" "@alliecatowo/$name@$version"
  done
  unset NODE_AUTH_TOKEN npm_config_userconfig
else
  stage=$(cd "$1" && pwd)
  out="$stage/packed"
  mkdir "$out"
  for name in pgarbor pgarbor-wasm; do
    (cd "$stage/$name"; npm pack --silent --ignore-scripts --pack-destination "$out")
  done
fi
for name in pgarbor pgarbor-wasm; do
  tar -xOzf "$out/alliecatowo-$name-$version.tgz" package/THIRD_PARTY_NOTICES.md | cmp - THIRD_PARTY_NOTICES.md
done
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
