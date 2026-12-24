#!/usr/bin/env bash
# PGArbor cloud setup for Claude Code on the web (cloud environment "Setup script" field,
# or a SessionStart hook). Idempotent: every step checks first, so rerunning is cheap.
#
# Usage:  bash scripts/cloud-setup.sh
# Env:    BUILD=1            also run `cargo build --workspace --locked` (slow; warm-up only)
#         STRICT=1           exit 1 if a required step failed (default: exit 0, read the summary)
#         ORACLE_PORTS="..." oracle ports (default "54319 54318": 54319 = harness, 54318 = dev port)
#         SKIP_PG_SOURCE=1   skip the PostgreSQL source clone
#
# Snapshots keep files only: running Postgres/containers do NOT survive into a new session.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"
export PATH="$HOME/.local/bin:$PATH"

# Harness oracle identity (harness/pgarbor_harness/config.py); the password is a throwaway test value.
PG_IMAGE="docker.io/library/postgres@sha256:ee424c089b6914364967a22e5a14775073126c4ac9e6b4b2e377d48dfea46f4f"
PG_PASS="oracle"
PG_WANT="18.7"
# BEGIN oracle-fixture: single source for the oracle config; it feeds docker run, the reuse
# id and oracle_native. The password is deliberately not part of the id (throwaway value).
PG_SERVER_FLAGS=(TimeZone=UTC "DateStyle=ISO,MDY" IntervalStyle=postgres extra_float_digits=1
  autovacuum=off lc_messages=C.UTF-8 max_connections=200 fsync=off synchronous_commit=off
  full_page_writes=off)
PG_INITDB_ARGS="--encoding=UTF8 --locale-provider=builtin --locale=C.UTF-8"
PG_TZ="UTC"
PG_AUTH_METHOD="trust"
PG_SHM_SIZE="256m"
# END oracle-fixture
PG_SRC_DIR="${PGARBOR_PG_SOURCE:-$HOME/develop/reference/postgres-18}"
ORACLE_PORTS="${ORACLE_PORTS:-54319 54318}"
STATE_DIR="$HOME/.local/state/pgarbor-setup"
mkdir -p "$STATE_DIR"

REQUIRED_FAILED=0
SUMMARY=()
say()  { printf '\n== %s\n' "$*"; }
ok()   { SUMMARY+=("[ok]   $*"); printf '   ok: %s\n' "$*"; }
warn() { SUMMARY+=("[warn] $*"); printf '   WARN: %s\n' "$*"; }
fail() { SUMMARY+=("[FAIL] $*"); printf '   FAIL: %s\n' "$*"; REQUIRED_FAILED=1; }

# --- privileges: root, or passwordless sudo; otherwise apt steps are skipped ----------------
HAVE_ROOT=0; SUDO=""
if [ "$(id -u)" -eq 0 ]; then HAVE_ROOT=1
elif command -v sudo >/dev/null 2>&1 && sudo -n true 2>/dev/null; then HAVE_ROOT=1; SUDO="sudo"
fi

APT_UPDATED=0
apt_install() {  # apt_install <pkg>...  (needs HAVE_ROOT)
  [ "$HAVE_ROOT" = 1 ] && command -v apt-get >/dev/null 2>&1 || return 1
  if [ "$APT_UPDATED" = 0 ]; then
    $SUDO apt-get update -qq || return 1
    APT_UPDATED=1
  fi
  DEBIAN_FRONTEND=noninteractive $SUDO apt-get install -y -qq "$@"
}

# --- 1. Rust: the toolchain pinned in rust-toolchain.toml, plus rustfmt and clippy ----------
say "Rust toolchain"
RUST_CHANNEL="$(sed -n 's/^channel *= *"\(.*\)"/\1/p' rust-toolchain.toml)"
CARGO_CMD=(cargo)
if command -v mise >/dev/null 2>&1; then
  CARGO_CMD=(mise exec -- cargo)
  if version=$(mise exec -- cargo --version); then ok "$version via mise"
  else fail "mise Cargo unavailable"; fi
else
  export PATH="$HOME/.cargo/bin:$PATH"
  if ! command -v rustup >/dev/null 2>&1; then
    curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain none || true
  fi
  if rustup toolchain install "$RUST_CHANNEL" --profile minimal -c rustfmt -c clippy; then
    ok "rust $RUST_CHANNEL (rustfmt, clippy)"
  else fail "rustup could not install $RUST_CHANNEL"; fi
fi

# --- 2. uv + harness dependencies ------------------------------------------------------------
say "uv and harness dependencies"
if ! command -v uv >/dev/null 2>&1; then
  python3 -m pip install --user -q --break-system-packages uv >/dev/null 2>&1 || true
fi
if command -v uv >/dev/null 2>&1; then
  if (cd harness && uv sync -q); then ok "uv $(uv --version | awk '{print $2}'), harness venv synced"
  else fail "uv sync failed in harness/"; fi
else
  fail "uv not available"
fi

# --- 3. Node LTS (20/21/22 are pre-installed; 22 is first on PATH) ---------------------------
say "Node"
if ! command -v node >/dev/null 2>&1; then apt_install nodejs npm || warn "node missing and apt install failed"; fi
if command -v node >/dev/null 2>&1; then
  NODE_MAJOR="$(node -p 'process.versions.node.split(".")[0]')"
  ok "node $(node -v)"
  [ "$NODE_MAJOR" -ge 20 ] || warn "node $NODE_MAJOR is older than LTS 20"
fi
if ! command -v pnpm >/dev/null 2>&1 && command -v npm >/dev/null 2>&1; then
  npm install -g -s pnpm >/dev/null 2>&1 || warn "could not install pnpm (needed by tests/apps)"
fi

# --- 4. PG18.7 oracle ------------------------------------------------------------------------
# Plain Ubuntu 24.04 apt only ships PG16. Preferred: container (docker is pre-installed, and
# Docker Hub is on the Trusted allowlist). Fallback: PGDG apt, which is NOT on the default
# allowlist, so it works only under a Custom allowlist that includes apt.postgresql.org.
say "PG18 oracle (ports: $ORACLE_PORTS)"
if ! RT="$(python3 scripts/container-runtime.py)"; then
  [ -z "${PGARBOR_CONTAINER_RUNTIME+x}" ] || exit 1
  RT=""
fi
if [ -z "$RT" ] && command -v dockerd >/dev/null 2>&1 && [ "$HAVE_ROOT" = 1 ]; then
  $SUDO sh -c "nohup dockerd >'$STATE_DIR/dockerd.log' 2>&1 &"
  for _ in $(seq 1 20); do docker info >/dev/null 2>&1 && break; sleep 1; done
  docker info >/dev/null 2>&1 && RT="docker"
fi

ORACLE_STATUS=""
oracle_container() {  # oracle_container <port>  (sets ORACLE_STATUS)
  local port="$1" name="pgarbor-oracle-$1"
  [ "$port" = 54319 ] && name="pgarbor-harness-pg18"
  ORACLE_STATUS=""; ORACLE_FAIL_REASON=""
  # Fixture identity = image digest + everything fixed at create time (see the oracle-fixture
  # block near the top). Stored as a label; a running container must carry the same id.
  local sum_cmd="sha256sum"
  command -v sha256sum >/dev/null 2>&1 || sum_cmd="shasum -a 256"
  local want_id have flag_args=() f
  want_id="$(printf '%s|%s|%s|TZ=%s|%s|%s' "$PG_IMAGE" "${PG_SERVER_FLAGS[*]}" "$PG_INITDB_ARGS" \
    "$PG_TZ" "$PG_AUTH_METHOD" "$PG_SHM_SIZE" | $sum_cmd | cut -c1-16)"
  for f in "${PG_SERVER_FLAGS[@]}"; do flag_args+=(-c "$f"); done
  if "$RT" inspect -f '{{.State.Running}}' "$name" 2>/dev/null | grep -q true; then
    have="$("$RT" inspect -f '{{.Config.Image}}|{{index .Config.Labels "pgarbor.oracle.fixture"}}' "$name" 2>/dev/null || true)"
    if [ "$have" != "$PG_IMAGE|$want_id" ]; then
      ORACLE_FAIL_REASON="running $name does not match the requested fixture (want '$PG_IMAGE|$want_id', have '$have'); not reused, remove it with: $RT rm -f $name"
      printf '   %s\n' "$ORACLE_FAIL_REASON" >&2
      return 1
    fi
  else
    "$RT" rm -f "$name" >/dev/null 2>&1 || true
    "$RT" run -d --name "$name" -p "127.0.0.1:$port:5432" --shm-size="$PG_SHM_SIZE" \
      --label "pgarbor.oracle.fixture=$want_id" \
      -e POSTGRES_PASSWORD="$PG_PASS" -e POSTGRES_HOST_AUTH_METHOD="$PG_AUTH_METHOD" \
      -e "POSTGRES_INITDB_ARGS=$PG_INITDB_ARGS" \
      -e "TZ=$PG_TZ" "$PG_IMAGE" "${flag_args[@]}" >/dev/null || return 1
  fi
  for _ in $(seq 1 60); do
    "$RT" exec "$name" pg_isready -h 127.0.0.1 -U postgres >/dev/null 2>&1 && break; sleep 1
  done
  "$RT" exec "$name" pg_isready -h 127.0.0.1 -U postgres >/dev/null 2>&1 || return 1
  ORACLE_STATUS="$("$RT" exec "$name" psql -h 127.0.0.1 -U postgres -tAc 'show server_version' 2>/dev/null || echo '?')"
}

PGBIN=/usr/lib/postgresql/18/bin
oracle_native() {  # oracle_native <port>  (PGDG apt + initdb; needs root)
  local port="$1" d="$HOME/.local/share/pgarbor-oracle/pg18-$1"
  if [ ! -x "$PGBIN/pg_ctl" ]; then
    apt_install postgresql-common >/dev/null 2>&1 || return 1
    $SUDO /usr/share/postgresql-common/pgdg/apt.postgresql.org.sh -y >/dev/null 2>&1 || return 1
    APT_UPDATED=0
    apt_install postgresql-18 postgresql-client-18 >/dev/null 2>&1 || return 1
  fi
  if [ ! -f "$d/PG_VERSION" ]; then
    printf '%s' "$PG_PASS" > "$STATE_DIR/pwfile"; chmod 600 "$STATE_DIR/pwfile"
    "$PGBIN/initdb" -D "$d" -U postgres --pwfile="$STATE_DIR/pwfile" --auth=scram-sha-256 \
      --encoding=UTF8 --locale-provider=builtin --locale=C.UTF-8 \
      >"$STATE_DIR/initdb-$port.log" 2>&1 || return 1
    rm -f "$STATE_DIR/pwfile"
  fi
  if ! "$PGBIN/pg_isready" -q -h 127.0.0.1 -p "$port"; then
    local opts="-p $port -c listen_addresses=127.0.0.1 -c unix_socket_directories=$STATE_DIR" f
    for f in "${PG_SERVER_FLAGS[@]}"; do opts+=" -c $f"; done
    "$PGBIN/pg_ctl" -D "$d" -l "$STATE_DIR/pg-$port.log" -w -t 60 start -o "$opts" \
      >/dev/null || return 1
  fi
  ORACLE_STATUS="$(PGPASSWORD="$PG_PASS" "$PGBIN/psql" -h 127.0.0.1 -p "$port" -U postgres -tAc 'show server_version' 2>/dev/null || echo '?')"
}

check_oracle_version() {
  case "$ORACLE_STATUS" in
    "$PG_WANT"|"$PG_WANT "*) ;;
    *) warn "oracle on $1 reports '$ORACLE_STATUS', corpus was recorded on PG $PG_WANT: results are not oracle-grade" ;;
  esac
}

if [ -n "$RT" ]; then
  if "$RT" pull -q "$PG_IMAGE" >/dev/null 2>&1; then
    for p in $ORACLE_PORTS; do
      if oracle_container "$p"; then
        ok "PG via $RT on 127.0.0.1:$p, server_version $ORACLE_STATUS"
        check_oracle_version "$p"
      else
        fail "container oracle on $p: ${ORACLE_FAIL_REASON:-not healthy (see: $RT logs)}"
      fi
    done
  else
    fail "could not pull $PG_IMAGE with $RT"
  fi
else
  for p in $ORACLE_PORTS; do
    if oracle_native "$p"; then
      ok "PG via PGDG apt on 127.0.0.1:$p, server_version $ORACLE_STATUS"
      check_oracle_version "$p"
    else
      fail "no container runtime and PGDG apt PG18 failed on $p (apt.postgresql.org not allowlisted?)"
    fi
  done
fi

# --- 5. PostgreSQL source reference (REL_18_7) ----------------------------------------------
# The version is read from configure.ac (AC_INIT([PostgreSQL], [x.y])). An existing checkout of
# another version (for example 18.6 from before the move) is moved aside once the new one is cloned.
pg_src_version() {
  sed -n 's/^AC_INIT(\[PostgreSQL\], \[\([^]]*\)\].*/\1/p' "$1/configure.ac" 2>/dev/null | head -1
}
say "PG source reference"
if [ -d "$PG_SRC_DIR/src" ] && [ "$(pg_src_version "$PG_SRC_DIR")" = "$PG_WANT" ]; then
  ok "PG source $PG_WANT present at $PG_SRC_DIR"
elif [ "${SKIP_PG_SOURCE:-0}" = 1 ]; then
  warn "PG source skipped (SKIP_PG_SOURCE=1)"
else
  # Clone first: an existing checkout moves only once its replacement is here. Nothing that was there
  # before this run is deleted.
  mkdir -p "$(dirname "$PG_SRC_DIR")"
  if tmp="$(mktemp -d "$PG_SRC_DIR.partial.XXXXXX")" \
     && timeout 240 git clone -q --depth 1 --branch "REL_${PG_WANT//./_}" https://github.com/postgres/postgres.git "$tmp"; then
    backup=""
    if [ -e "$PG_SRC_DIR" ] || [ -L "$PG_SRC_DIR" ]; then
      old="$(pg_src_version "$PG_SRC_DIR")"; old="${old:-unknown}"
      backup="$PG_SRC_DIR.$old"; n=1
      while [ -e "$backup" ] || [ -L "$backup" ]; do n=$((n + 1)); backup="$PG_SRC_DIR.$old.$n"; done
      warn "PG source at $PG_SRC_DIR is $old, want $PG_WANT; moving it aside to $backup"
    fi
    if { [ -z "$backup" ] || mv "$PG_SRC_DIR" "$backup"; } && mv "$tmp" "$PG_SRC_DIR"; then
      ok "PG source REL_${PG_WANT//./_} cloned to $PG_SRC_DIR"
    else
      warn "PG source cloned to $tmp but could not be moved to $PG_SRC_DIR"
    fi
  else
    [ -z "${tmp:-}" ] || rm -rf "$tmp"
    warn "PG source clone failed (optional for most work); $PG_SRC_DIR is unchanged"
  fi
fi

# --- 6. Taskwarrior (optional; apt gives 2.6, the local setup is v3) ------------------------
say "Taskwarrior (optional)"
if command -v task >/dev/null 2>&1; then ok "task $(task --version 2>/dev/null)"
elif apt_install taskwarrior >/dev/null 2>&1; then ok "task $(task --version 2>/dev/null) (apt; not v3)"
else warn "taskwarrior not installed (optional)"; fi

# --- 7. Cargo warm-up ------------------------------------------------------------------------
say "Cargo"
if "${CARGO_CMD[@]}" fetch --locked >"$STATE_DIR/fetch.log" 2>&1; then ok "cargo fetch --locked"
else fail "cargo fetch failed (see $STATE_DIR/fetch.log)"; fi
if [ "${BUILD:-0}" = 1 ]; then
  if "${CARGO_CMD[@]}" build --workspace --locked >"$STATE_DIR/build.log" 2>&1; then ok "cargo build --workspace"
  else warn "cargo build --workspace failed (see $STATE_DIR/build.log)"; fi
else
  warn "workspace build skipped (set BUILD=1 to warm target/)"
fi

# --- summary ---------------------------------------------------------------------------------
say "Summary"
printf '   %s\n' "${SUMMARY[@]}"
# Optional env vars: report NAMES that are unset, never values. Set them in the cloud environment settings.
say "Optional environment variables (unset ones)"
UNSET=()
for v in DATABASE_URL PGARBOR_ORACLE PGARBOR_ORACLE_HOST PGARBOR_ORACLE_PORT PGARBOR_ORACLE_USER \
         PGARBOR_ORACLE_PASSWORD PGARBOR_ORACLE_DB PGARBOR_ORACLE_REVIEW PGARBOR_REAL_BINARY \
         PGARBOR_PG_SOURCE GH_TOKEN GITHUB_TOKEN; do
  [ -n "${!v:-}" ] || UNSET+=("$v")
done
printf '   unset: %s\n' "${UNSET[*]:-(none)}"
printf '   (see docs/CLOUD.md, "Environment variables and secrets")\n'
if [ "$REQUIRED_FAILED" = 1 ] && [ "${STRICT:-0}" = 1 ]; then exit 1; fi
exit 0
