#!/bin/sh
set -eu
if [ "${1:-}" != serve ]; then exec pgarbor "$@"; fi
shift
umask 077
db=/data/postgres.pga
if [ ! -e "$db" ]; then
  if [ -n "${POSTGRES_PASSWORD_FILE:-}" ]; then
    POSTGRES_PASSWORD=$(cat "$POSTGRES_PASSWORD_FILE")
  fi
  : "${POSTGRES_PASSWORD:?Set POSTGRES_PASSWORD_FILE or POSTGRES_PASSWORD on first launch}"
  case "$POSTGRES_PASSWORD" in
    *'
'*) echo 'Use a single-line password' >&2; exit 1 ;;
  esac
  staging=$(mktemp -d /data/.init-XXXXXXXX)
  trap 'rm -rf "$staging"' EXIT
  pgarbor init "$staging/new.pga"
  password=$(printf '%s' "$POSTGRES_PASSWORD" | sed "s/'/''/g")
  printf "ALTER ROLE postgres PASSWORD '%s';\n" "$password" | pgarbor exec "$staging/new.pga"
  # Publish only the fully initialized file and never overwrite a concurrent creator.
  ln "$staging/new.pga" "$db"
  rm -rf "$staging"
  trap - EXIT
fi
unset POSTGRES_PASSWORD POSTGRES_PASSWORD_FILE password
exec pgarbor serve "$db" --host 0.0.0.0 --allow-nonloopback --auth scram-sha-256 --port 5432 "$@"
