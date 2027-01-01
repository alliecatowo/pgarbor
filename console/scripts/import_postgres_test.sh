#!/usr/bin/env bash
# SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
# Test only an isolated, short-lived cluster in a private socket directory.
set -euo pipefail
root=$(mktemp -d /tmp/pgarbor-snapshot.XXXXXXXX)
cleanup() {
  if [[ -f "$root/db/postmaster.pid" ]]; then
    pg_ctl -D "$root/db" -m fast -w stop
  fi
  rm -rf "$root"
}
trap cleanup EXIT
unset PGHOST PGHOSTADDR PGUSER PGSERVICE PGPORT PGDATABASE PGOPTIONS PGPASSWORD
initdb -U postgres --no-locale -E UTF8 -D "$root/db" --auth-local=trust --auth-host=reject >/dev/null
pg_ctl -D "$root/db" -l "$root/log" -o "-k $root -c listen_addresses=''" -w start
export PGSERVICEFILE="$root/services"
cat > "$PGSERVICEFILE" <<CONFIG
[sample]
host=$root
user=reader
dbname=postgres
CONFIG
psql -X -h "$root" -U postgres -d postgres -v ON_ERROR_STOP=1 <<'SQL'
CREATE ROLE reader LOGIN;
ALTER ROLE reader SET default_transaction_read_only=on;
CREATE SCHEMA demo;
CREATE TABLE demo.customers (id int PRIMARY KEY, name text NOT NULL, active boolean);
INSERT INTO demo.customers VALUES (42, 'test-secret', true), (43, 'June',false), (44, 'Ari',NULL);
CREATE TABLE demo.orders (id bigint, line smallint, note varchar(16), PRIMARY KEY(line,id));
INSERT INTO demo.orders VALUES (9223372036854775807,1,'☀'),(1,1,NULL);
CREATE TABLE demo.empty (i int);
CREATE TABLE demo.hidden (id int);
ALTER TABLE demo.hidden ENABLE ROW LEVEL SECURITY;
CREATE TABLE demo.derived (id int, value int GENERATED ALWAYS AS (id+1) STORED);
CREATE TABLE demo.unsupported (x numeric);
CREATE TABLE demo.parent (id int);
CREATE TABLE demo.child () INHERITS (demo.parent);
CREATE TABLE demo.large (id int);
INSERT INTO demo.large SELECT generate_series(1,1001);
CREATE TABLE demo.wide (val text);
INSERT INTO demo.wide SELECT repeat('x',1048577);
CREATE VIEW demo.summary AS SELECT * FROM demo.orders;
CREATE TABLE demo.restricted (id int PRIMARY KEY, secret text, visible text);
INSERT INTO demo.restricted VALUES (1, 'never-copy-this-value', 'public-value');
GRANT USAGE ON SCHEMA demo TO reader;
GRANT SELECT ON ALL TABLES IN SCHEMA demo TO reader;
REVOKE SELECT ON demo.restricted FROM reader;
GRANT SELECT(id, visible) ON demo.restricted TO reader;
SQL
snapshot() {
  bash .mise/tasks/import-postgres sample --schema demo "$@"
}
snapshot customers orders empty >"$root/report"
grep -q "Inspection only" "$root/report"
snapshot customers orders empty --output "$root/copy.pga" >>"$root/report"
grep "Verified 3 tables and 5 rows" "$root/report"
if grep -q "test-secret" "$root/report"; then exit 1; fi
snapshot restricted --list-columns >"$root/catalog"
grep -q '"name": "secret"' "$root/catalog"
snapshot restricted --columns restricted=id,visible --output "$root/selected.pga"
if grep -aFq 'never-copy-this-value' "$root/selected.pga"; then exit 1; fi
if snapshot restricted --output "$root/invalid.pga"; then exit 1; fi
for table in hidden derived unsupported parent child large wide summary missing 'x;'; do
  if snapshot customers "$table" --output "$root/invalid.pga"; then exit 1; fi
  test ! -e "$root/invalid.pga"
done
echo "Read-only PostgreSQL snapshot and rejection checks passed"
# Commit a source change between table reads and check both snapshots.
uv run --no-project --with 'psycopg[binary]==3.3.6' python -I - "$root" <<'PY'
import sys
from pathlib import Path
from unittest.mock import patch
import psycopg

sys.path.insert(0, str(Path("console/scripts").resolve()))
import import_snapshot as importer

read = importer.postgres_table
def concurrent_change(db, schema, table, selected):
    if table == "orders":
        assert db.execute("SHOW transaction_read_only").fetchone() == ("on",)
        with psycopg.connect(host=sys.argv[1], user="postgres", dbname="postgres") as writer:
            writer.execute("INSERT INTO demo.orders VALUES (2, 1, 'after')")
    return read(db, schema, table, selected)

with patch.object(importer, "postgres_table", concurrent_change):
    during = importer.postgres("sample", "demo", ["customers", "orders"])
assert during[1][2].total() == 2
assert importer.postgres("sample", "demo", ["orders"])[0][2].total() == 3
print("Concurrent write excluded until the next snapshot")
PY
