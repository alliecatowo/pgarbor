#!/usr/bin/env bash
# Runs the unmodified apps in tests/apps against a live `pgarbor serve`, each on a fresh database.
#   bash scripts/app-fixtures.sh [sqlx] [node-pg] [drizzle] [prisma]     (default: all four)
# PGARBOR_BIN overrides the server binary; otherwise the release CLI is built first.
# Needs cargo, and for the Node apps node and pnpm (each app installs its own dependencies).
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
# Prefix that puts the tools pinned in mise.toml and rust-toolchain.toml first; run it from $ROOT.
PINNED=(env)
command -v mise >/dev/null 2>&1 && PINNED=(mise exec --)

apps=("$@")
[ ${#apps[@]} -gt 0 ] || apps=(sqlx node-pg drizzle prisma)
for app in "${apps[@]}"; do
  [ -f "$ROOT/tests/apps/$app/run.sh" ] || { echo "app-fixtures: no app named '$app'" >&2; exit 2; }
done

BIN="${PGARBOR_BIN:-}"
if [ -z "$BIN" ]; then
  (cd "$ROOT" && "${PINNED[@]}" cargo build --release --locked --quiet -p pgarbor-cli) || exit 2
  target_dir="${CARGO_TARGET_DIR:-$ROOT/target}"
  case "$target_dir" in
    /*) ;;
    *) target_dir="$ROOT/$target_dir" ;;
  esac
  BIN="$target_dir/release/pgarbor"
else
  case "$BIN" in
    /*) ;;
    */*) BIN="$(cd "$(dirname "$BIN")" && pwd)/$(basename "$BIN")" ;;
  esac
fi

work="$(mktemp -d)" || { echo "app-fixtures: failed to create temporary directory" >&2; exit 2; }
server=""
stop_server() {
  if [ -n "$server" ]; then
    kill "$server" 2>/dev/null || true
    wait "$server" 2>/dev/null || true
    server=""
  fi
}
trap 'stop_server; [ -n "${work:-}" ] && rm -rf "$work"' EXIT

status=0
results=()
# An app that never got to run still gets a result line, and the apps after it still run.
not_run() { # app reason
  results+=("FIXTURE_RESULT {\"name\":\"$1\",\"passed\":0,\"failed\":1,\"steps\":1,\"first_failure\":\"$2\"}")
  status=1
}
for app in "${apps[@]}"; do
  echo "#### $app"
  "$BIN" create --quiet "$work/$app.pga" >/dev/null || { not_run "$app" "create failed"; continue; }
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
    not_run "$app" "server did not start"
    stop_server
    continue
  fi
  if ! (cd "$ROOT" && DATABASE_URL="postgres://postgres@127.0.0.1:$port/postgres" \
    "${PINNED[@]}" bash "tests/apps/$app/run.sh") 2>&1 | tee "$work/$app.log"; then
    status=1
  fi
  # drizzle-kit leaves a spinner on the line, so the marker is not always at its start.
  line="$(grep -o 'FIXTURE_RESULT {.*' "$work/$app.log" | tail -1 || true)"
  if [ -n "$line" ]; then results+=("$line"); else not_run "$app" "no result line"; fi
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
