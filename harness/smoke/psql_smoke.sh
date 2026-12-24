#!/usr/bin/env bash
# Disposable loopback psql smoke check against `pgarbor serve`.
#
# Env overrides:
#   PGARBOR_BIN  Path to pgarbor CLI binary (default: <repo>/target/debug/pgarbor)
#   PSQL_BIN     Path/name of psql client binary (default: psql on PATH)
#
# Fail-closed policy: if PSQL_BIN is missing, exits 2 (never reports PASS on skip).

set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
PGARBOR_BIN="${PGARBOR_BIN:-${ROOT_DIR}/target/debug/pgarbor}"
PSQL_BIN="${PSQL_BIN:-psql}"
PINNED_PG_IMAGE="docker.io/library/postgres@sha256:ee424c089b6914364967a22e5a14775073126c4ac9e6b4b2e377d48dfea46f4f"

if ! command -v "${PGARBOR_BIN}" >/dev/null 2>&1; then
  echo "ERROR: pgarbor binary not found or not executable: ${PGARBOR_BIN}" >&2
  echo "Build it first with: cargo build -p pgarbor-cli" >&2
  exit 2
fi

if ! command -v "${PSQL_BIN}" >/dev/null 2>&1; then
  cat >&2 <<EOF
ERROR: local psql client not found (PSQL_BIN=${PSQL_BIN}).
Refusing to skip silently (fail-closed exit 2).
Install postgresql-client locally or run disposable psql via the exact pinned PG 18.7 image:
  docker run --rm -i --security-opt no-new-privileges --network host \\
    ${PINNED_PG_IMAGE} \\
    psql "postgres://postgres@127.0.0.1:<PORT>/postgres?sslmode=disable" -v ON_ERROR_STOP=1
EOF
  exit 2
fi

TMPDIR_WORK="$(mktemp -d "${TMPDIR:-/tmp}/pgarbor-psql-smoke.XXXXXX")"
SERVE_PID=""
PORT=""

cleanup() {
  if [ -n "${SERVE_PID:-}" ] && kill -0 "${SERVE_PID}" 2>/dev/null; then
    kill -TERM "${SERVE_PID}" 2>/dev/null || true
    wait "${SERVE_PID}" 2>/dev/null || true
  fi
  rm -rf "${TMPDIR_WORK}"
}
trap cleanup EXIT INT TERM

DB="${TMPDIR_WORK}/smoke.pga"
LOG1="${TMPDIR_WORK}/serve-1.log"
LOG2="${TMPDIR_WORK}/serve-2.log"

start_serve() {
  local log_file="$1"
  : > "${log_file}"
  "${PGARBOR_BIN}" serve "${DB}" --host 127.0.0.1 --port 0 --auth trust >"${log_file}" 2>&1 &
  SERVE_PID=$!
  PORT=""
  local deadline=$((SECONDS + 15))
  while [ "${SECONDS}" -lt "${deadline}" ]; do
    if ! kill -0 "${SERVE_PID}" 2>/dev/null; then
      echo "ERROR: pgarbor serve exited before announcing a listening port:" >&2
      cat "${log_file}" >&2
      return 1
    fi
    PORT="$(sed -n 's/^pgarbor: listening on 127\.0\.0\.1:\([0-9][0-9]*\)$/\1/p' "${log_file}" | head -n 1)"
    if [ -n "${PORT}" ]; then
      return 0
    fi
    sleep 0.1
  done
  echo "ERROR: timed out waiting for pgarbor serve listening line:" >&2
  cat "${log_file}" >&2
  return 1
}

stop_serve_clean() {
  local log_file="$1"
  local pid="${SERVE_PID}"
  SERVE_PID=""
  kill -TERM "${pid}"
  local rc=0
  wait "${pid}" || rc=$?
  if [ "${rc}" -ne 0 ]; then
    echo "ERROR: pgarbor serve exited with status ${rc} on SIGTERM (expected 0):" >&2
    cat "${log_file}" >&2
    return 1
  fi
}

assert_eq() {
  local label="$1"
  local got="$2"
  local want="$3"
  if [ "${got}" != "${want}" ]; then
    echo "FAIL [${label}]: got '${got}', want '${want}'" >&2
    return 1
  fi
  echo "OK   ${label}: ${got}"
}

echo "==> Initializing database and creating feature branch"
"${PGARBOR_BIN}" init "${DB}"
"${PGARBOR_BIN}" branch create feature --db "${DB}"

echo "==> Starting pgarbor serve (run 1, strictly loopback 127.0.0.1)"
start_serve "${LOG1}"
DSN="postgres://postgres@127.0.0.1:${PORT}/postgres?sslmode=disable"
echo "OK   listening on 127.0.0.1:${PORT}"

echo "==> Running normal SQL path through psql"
VERSION_OUT="$("${PSQL_BIN}" "${DSN}" -X -At -v ON_ERROR_STOP=1 -c "SELECT version()" </dev/null)"
if [ -z "${VERSION_OUT}" ]; then
  echo "FAIL [SELECT version()]: empty version output" >&2
  exit 1
fi
echo "OK   SELECT version(): ${VERSION_OUT}"

"${PSQL_BIN}" "${DSN}" -X -v ON_ERROR_STOP=1 </dev/null \
  -c "CREATE TABLE items (id int PRIMARY KEY, label text NOT NULL)" \
  -c "INSERT INTO items VALUES (1, 'alpha'), (2, 'beta')" \
  -c "UPDATE items SET label = 'alpha-updated' WHERE id = 1"

ROWS_OUT="$("${PSQL_BIN}" "${DSN}" -X -At -v ON_ERROR_STOP=1 -c "SELECT id, label FROM items ORDER BY id" </dev/null)"
EXPECTED_ROWS="$(printf '1|alpha-updated\n2|beta')"
assert_eq "initial rows after INSERT/UPDATE" "${ROWS_OUT}" "${EXPECTED_ROWS}"

"${PSQL_BIN}" "${DSN}" -X -v ON_ERROR_STOP=1 <<'SQL'
BEGIN;
INSERT INTO items VALUES (99, 'rolled-back');
ROLLBACK;
SQL

COUNT_OUT="$("${PSQL_BIN}" "${DSN}" -X -At -v ON_ERROR_STOP=1 -c "SELECT count(*) FROM items" </dev/null)"
assert_eq "row count after ROLLBACK" "${COUNT_OUT}" "2"

echo "==> Running error and recovery path (duplicate key 23505)"
ERR_FILE="${TMPDIR_WORK}/dup-err.log"
set +e
"${PSQL_BIN}" "${DSN}" -X -v ON_ERROR_STOP=1 -v VERBOSITY=verbose \
  -c "INSERT INTO items VALUES (1, 'dup')" </dev/null >"${ERR_FILE}" 2>&1
DUP_RC=$?
set -e
if [ "${DUP_RC}" -eq 0 ]; then
  echo "FAIL [duplicate key 23505]: statement unexpectedly succeeded" >&2
  cat "${ERR_FILE}" >&2
  exit 1
fi
if ! grep -q "23505" "${ERR_FILE}"; then
  echo "FAIL [duplicate key 23505]: expected SQLSTATE 23505 in psql output:" >&2
  cat "${ERR_FILE}" >&2
  exit 1
fi
echo "OK   duplicate key failed with SQLSTATE 23505"

# Verify recovery in the very same psql session after a 23505 error.
RECOVERY_LOG="${TMPDIR_WORK}/recovery.log"
RECOVERY_ROWS="$(
  "${PSQL_BIN}" "${DSN}" -X -At -v VERBOSITY=verbose 2>"${RECOVERY_LOG}" <<'SQL'
INSERT INTO items VALUES (1, 'dup-in-session');
SELECT count(*) FROM items;
SQL
)"
if ! grep -q "23505" "${RECOVERY_LOG}"; then
  echo "FAIL [same-session 23505 recovery]: expected 23505 on stderr:" >&2
  cat "${RECOVERY_LOG}" >&2
  exit 1
fi
assert_eq "same-session query after 23505" "${RECOVERY_ROWS}" "2"

POST_ERR_COUNT="$("${PSQL_BIN}" "${DSN}" -X -At -v ON_ERROR_STOP=1 -c "SELECT count(*) FROM items" </dev/null)"
assert_eq "subsequent query after error" "${POST_ERR_COUNT}" "2"

echo "==> Stopping pgarbor serve cleanly with SIGTERM (assert exit 0)"
stop_serve_clean "${LOG1}"
echo "OK   clean SIGTERM shutdown (exit 0)"

echo "==> Reopening pgarbor serve on same .pga (run 2)"
start_serve "${LOG2}"
DSN2="postgres://postgres@127.0.0.1:${PORT}/postgres?sslmode=disable"
echo "OK   reopened on 127.0.0.1:${PORT}"

REOPEN_ROWS="$("${PSQL_BIN}" "${DSN2}" -X -At -v ON_ERROR_STOP=1 -c "SELECT id, label FROM items ORDER BY id" </dev/null)"
assert_eq "committed rows survived restart" "${REOPEN_ROWS}" "${EXPECTED_ROWS}"

ROLLED_BACK_COUNT="$("${PSQL_BIN}" "${DSN2}" -X -At -v ON_ERROR_STOP=1 -c "SELECT count(*) FROM items WHERE id = 99" </dev/null)"
assert_eq "rolled-back row absent after restart" "${ROLLED_BACK_COUNT}" "0"

echo "==> Stopping reopened pgarbor serve cleanly with SIGTERM (assert exit 0)"
stop_serve_clean "${LOG2}"
echo "OK   clean SIGTERM shutdown after reopen (exit 0)"

echo "==> Verifying feature branch isolation via pgarbor exec --branch feature"
FEATURE_TBL_COUNT="$("${PGARBOR_BIN}" exec "${DB}" --branch feature --format csv \
  -c "SELECT count(*) AS n FROM information_schema.tables WHERE table_schema = 'public' AND table_name = 'items'" | tail -n 1 | tr -d '\r')"
assert_eq "items table absent on feature branch" "${FEATURE_TBL_COUNT}" "0"

set +e
"${PGARBOR_BIN}" exec "${DB}" --branch feature -c "SELECT count(*) FROM items" >/dev/null 2>&1
FEATURE_SELECT_RC=$?
set -e
if [ "${FEATURE_SELECT_RC}" -eq 0 ]; then
  echo "FAIL [feature branch isolation]: SELECT from main's table unexpectedly succeeded on feature branch" >&2
  exit 1
fi
echo "OK   feature branch rejects SELECT on main-only table (exit ${FEATURE_SELECT_RC})"

MAIN_COUNT="$("${PGARBOR_BIN}" exec "${DB}" --branch main --format csv \
  -c "SELECT count(*) AS n FROM items" | tail -n 1 | tr -d '\r')"
assert_eq "main branch retains 2 rows" "${MAIN_COUNT}" "2"

echo "==> Running pgarbor verify"
"${PGARBOR_BIN}" verify "${DB}"
echo "OK   pgarbor verify passed"
echo "PASS psql_smoke.sh"
