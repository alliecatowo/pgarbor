#!/usr/bin/env bash
# Runs the unmodified apps in tests/apps against a live `pgarbor serve`, each on a fresh database.
#   bash scripts/app-fixtures.sh [sqlx] [node-pg] [drizzle] [prisma]     (default: all four)
# PGARBOR_BIN overrides the server binary; otherwise the release CLI is built first.
# Needs cargo, and for the Node apps node and pnpm (each app installs its own dependencies).
set -uo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
CARGO=(cargo)
command -v mise >/dev/null 2>&1 && CARGO=(mise exec -- cargo)

apps=("$@")
[ ${#apps[@]} -gt 0 ] || apps=(sqlx node-pg drizzle prisma)
for app in "${apps[@]}"; do
  [ -f "$ROOT/tests/apps/$app/run.sh" ] || { echo "app-fixtures: no app named '$app'" >&2; exit 2; }
done

BIN="${PGARBOR_BIN:-}"
if [ -z "$BIN" ]; then
  (cd "$ROOT" && "${CARGO[@]}" build --release --locked --quiet -p pgarbor-cli) || exit 2
  BIN="${CARGO_TARGET_DIR:-$ROOT/target}/release/pgarbor"
fi

work="$(mktemp -d)"
server=""
stop_server() {
  [ -n "$server" ] && kill "$server" 2>/dev/null && wait "$server" 2>/dev/null
  server=""
}
trap 'stop_server; rm -rf "$work"' EXIT

status=0
results=()
for app in "${apps[@]}"; do
  echo "#### $app"
  "$BIN" create --quiet "$work/$app.pga" >/dev/null || { echo "app-fixtures: create failed" >&2; exit 2; }
  "$BIN" serve "$work/$app.pga" --host 127.0.0.1 --port 0 >"$work/$app.server.log" 2>&1 &
  server=$!
  port=""
  for _ in $(seq 1 100); do
    port="$(sed -n 's/.*listening on 127\.0\.0\.1:\([0-9]*\).*/\1/p' "$work/$app.server.log" | head -1)"
    [ -n "$port" ] && break
    kill -0 "$server" 2>/dev/null || break
    sleep 0.1
  done
  if [ -z "$port" ]; then
    cat "$work/$app.server.log" >&2
    results+=("FIXTURE_RESULT {\"name\":\"$app\",\"passed\":0,\"failed\":1,\"steps\":1,\"first_failure\":\"server did not start\"}")
    status=1
    stop_server
    continue
  fi
  DATABASE_URL="postgres://postgres@127.0.0.1:$port/postgres" bash "$ROOT/tests/apps/$app/run.sh" 2>&1 | tee "$work/$app.log"
  [ "${PIPESTATUS[0]}" -eq 0 ] || status=1
  # drizzle-kit leaves a spinner on the line, so the marker is not always at its start.
  line="$(grep -o 'FIXTURE_RESULT {.*' "$work/$app.log" | tail -1)"
  if [ -z "$line" ]; then
    line="FIXTURE_RESULT {\"name\":\"$app\",\"passed\":0,\"failed\":1,\"steps\":1,\"first_failure\":\"no result line\"}"
    status=1
  fi
  results+=("$line")
  if ! kill -0 "$server" 2>/dev/null; then
    echo "app-fixtures: the server died while running $app:" >&2
    tail -20 "$work/$app.server.log" >&2
    status=1
  fi
  stop_server
done

echo "#### results"
printf '%s\n' "${results[@]}"
exit "$status"
