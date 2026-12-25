#!/bin/sh
set -eu
out=$(cd "$1" && pwd)
unset PGARBOR_LIB
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cd "$work"
tar -xzf "$out"/pgarbor-*.tar.gz
./pgarbor/pgarbor version
npm install --no-fund --no-audit "$out"/*.tgz
node <<'JS'
const db = require('pgarbor').connect('js.pga')
const assert = require('node:assert/strict')
assert.deepEqual(db.exec('SELECT 42, NULL').rows,[['42',null]])
db.createBranch('fork')
assert.ok(db.branches().includes('fork'))
db.close()
JS
uv venv .venv
uv pip install "$out"/*.whl
.venv/bin/python - <<'PY'
import pgarbor
with pgarbor.connect("py.pga") as db:
    assert db.execute("SELECT 42, NULL").fetchall() == [('42', None)]
    db.create_branch("fork")
PY
