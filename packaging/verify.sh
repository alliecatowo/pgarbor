#!/bin/sh
set -eu
out=$(cd "$1" && pwd)
version=$(cat "$(dirname "$0")/VERSION")
export PGARBOR_PACKAGE_VERSION="$version"
wheel_version=$(printf '%s' "$version" | sed 's/-pre-alpha[.]/a/')
export PGARBOR_WHEEL_VERSION="$wheel_version"
unset PGARBOR_LIB
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cp THIRD_PARTY_NOTICES.md "$work/"
cd "$work"
tar -xzf "$out"/pgarbor-*.tar.gz
test "$(cat pgarbor/VERSION)" = "$version"
cmp THIRD_PARTY_NOTICES.md pgarbor/THIRD_PARTY_NOTICES.md
./pgarbor/pgarbor version
npm install --no-fund --no-audit "$out"/*.tgz
cmp THIRD_PARTY_NOTICES.md node_modules/pgarbor/THIRD_PARTY_NOTICES.md
node <<'JS'
const db = require('pgarbor').connect('js.pga')
const assert = require('node:assert/strict')
assert.equal(require('pgarbor/package.json').version,process.env.PGARBOR_PACKAGE_VERSION)
db.exec('CREATE TABLE handoff (id int); INSERT INTO handoff VALUES (42)')
assert.deepEqual(db.exec('SELECT 42, NULL').rows,[['42',null]])
db.createBranch('fork')
assert.ok(db.branches().includes('fork'))
db.close()
JS
uv venv .venv
uv pip install "$out"/pgarbor-"$wheel_version"-*.whl
.venv/bin/python - <<'PY'
import os
from importlib.metadata import files, version
from pathlib import Path
notice, = [p for p in files("pgarbor") if p.name == "THIRD_PARTY_NOTICES.md"]
assert notice.read_binary() == Path("THIRD_PARTY_NOTICES.md").read_bytes()
import pgarbor
assert version("pgarbor") == os.environ["PGARBOR_WHEEL_VERSION"]
with pgarbor.connect("js.pga", create=False, branch="fork") as fork:
    assert fork.execute("SELECT id FROM handoff").fetchall() == [('42',)]
    fork.execute("UPDATE handoff SET id=91")
with pgarbor.connect("py.pga") as db:
    assert db.execute("SELECT 42, NULL").fetchall() == [('42', None)]
    db.create_branch("fork")
PY
./pgarbor/pgarbor verify js.pga
for branch in main fork; do
  ./pgarbor/pgarbor --json exec js.pga -b "$branch" -c "SELECT id FROM handoff" > "$branch.json"
done
.venv/bin/python - <<'PY'
import json
from pathlib import Path
for branch, expected in [('main', 42), ('fork', 91)]:
    assert json.loads(Path(branch + '.json').read_text())['statements'][0]['rows'] == [[expected]]
print("Node → Python → CLI branch isolation passed")
PY
