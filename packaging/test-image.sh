#!/bin/sh
set -eu
image=${1:-pgarbor:delivery}
docker run --rm --entrypoint cat "$image" /usr/share/doc/pgarbor/THIRD_PARTY_NOTICES.md | cmp - THIRD_PARTY_NOTICES.md
volume=$(docker volume create)
name=pgarbor-test-$$
cleanup() {
  docker rm -f "$name" >/dev/null 2>&1 || true
  docker volume rm "$volume" >/dev/null
}
trap cleanup EXIT
export POSTGRES_PASSWORD="local-fixture-$$"
export PGPASSWORD=$POSTGRES_PASSWORD
start() {
  docker run -d --name "$name" -v "$volume:/data" "$@" "$image" >/dev/null
  for _ in $(seq 1 30); do
    if docker logs "$name" 2>&1 | grep -q 'listening on'; then return; fi
    sleep 1
  done
  docker logs "$name"
  exit 1
}
query() {
  docker run --rm --network "container:$name" -e PGPASSWORD postgres:18 psql -X -h 127.0.0.1 -U postgres -d postgres -v ON_ERROR_STOP=1 -Atc "$1"
}
start -e POSTGRES_PASSWORD
query 'CREATE TABLE inventory(id int); INSERT INTO inventory VALUES (42);'
docker stop "$name" >/dev/null
docker rm "$name" >/dev/null
start
test "$(query 'SELECT id FROM inventory')" = 42
echo 'PostgreSQL client connected and data survived restart'
