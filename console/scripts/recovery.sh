#!/usr/bin/env bash
# SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
set -euo pipefail
umask 077
: "${PGARBOR_ARCHIVE:?}"
hash() {
  node --input-type=commonjs -e 'process.stdin.pipe(require("node:crypto").createHash("sha256").setEncoding("hex")).pipe(process.stdout)'
}
if [[ "$1" == verify ]]; then
  [[ $# == 3 && "$2" =~ ^pgarbor-[0-9a-f-]{36}\.dump\.age$ && "$3" =~ ^[0-9a-f]{64}$ ]] || exit 2
  remote=$(rclone cat "$PGARBOR_ARCHIVE/$2" | hash)
  [[ "$3" == "$remote" ]] || exit 1
  exit 0
fi
: "${PGHOST:?}" "${PGUSER:?}" "${PGDATABASE:?}"
[[ "$PGDATABASE" =~ ^[a-zA-Z0-9_-]+$ ]] || exit 2
unset PGSERVICE PGHOSTADDR
case "$PGHOST" in
  127.0.0.1|::1|/*) ;;
  *) export PGSSLMODE=verify-full ;;
esac
export PGCONNECT_TIMEOUT=10
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
archive="$work/archive.age"
case "$1" in
  backup)
    [[ $# == 1 && "${PGARBOR_RECIPIENT:-}" =~ ^age1[a-z0-9]+$ ]] || exit 2
    object="pgarbor-$(node -p 'crypto.randomUUID()').dump.age"
    # Explicit allowlist. Never carry identity grants, OAuth rows or queued jobs.
    snapshot=()
    if [[ -n "${PGARBOR_DUMP_SNAPSHOT:-}" ]]; then
      snapshot+=("--snapshot=$PGARBOR_DUMP_SNAPSHOT")
    fi
    pg_dump ${snapshot[@]+"${snapshot[@]}"} -w -Fc --strict-names --no-owner --no-privileges --no-large-objects \
      -t public.organization -t public.team -t public.pga_projects -t public.pga_events |
      age -r "$PGARBOR_RECIPIENT" >"$archive"
    digest=$(hash <"$archive")
    [[ "$digest" =~ ^[0-9a-f]{64}$ ]] || exit 1
    rclone copyto --immutable "$archive" "$PGARBOR_ARCHIVE/$object"
    remote=$(rclone cat "$PGARBOR_ARCHIVE/$object" | hash)
    [[ "$digest" == "$remote" ]] || { echo "Archive verification failed" >&2; exit 1; }
    printf '%s %s\n' "$object" "$digest"
    ;;
  restore)
    : "${PGARBOR_IDENTITY:?}" "${PGARBOR_BIN:?}"
    [[ $# == 3 && "$2" =~ ^pgarbor-[0-9a-f-]{36}\.dump\.age$ && "$3" =~ ^[0-9a-f]{64}$ ]] || exit 2
    rclone copyto "$PGARBOR_ARCHIVE/$2" "$archive"
    [[ "$(hash <"$archive")" == "$3" ]] || { echo "Archive digest mismatch" >&2; exit 1; }
    # A table-only dump contains the trigger but omits its function. Quarantine
    # preserves the original measurements and never installs live event writers.
    # Drain the archive after reading the TOC so age authenticates every byte.
    age -d -i "$PGARBOR_IDENTITY" "$archive" |
      { pg_restore --list && cat >/dev/null; } |
      sed -e '/ TRIGGER public pga_events pga_attribute_event /d' -e '/ TRIGGER public pga_events pga_check_query /d' >"$work/restore.list"
    db="quarantine_$(node -p 'crypto.randomUUID().replaceAll("-", "")')"
    createdb -w -T template0 --maintenance-db="$PGDATABASE" "$db"
    echo "Inspect and retire isolated database $db even if validation fails" >&2
    export PGDATABASE="$db"
    sql() { psql -wXqAt -v ON_ERROR_STOP=1 -c "$1"; }
    sql "REVOKE CONNECT ON DATABASE $db FROM PUBLIC"
    age -d -i "$PGARBOR_IDENTITY" "$archive" |
      pg_restore -w --single-transaction --no-owner --no-privileges --no-tablespaces \
        --use-list="$work/restore.list" -d "$db"
    sql "SELECT id FROM public.pga_projects WHERE status='ready'" >"$work/ids"
    count=0
    while IFS= read -r id; do
      [[ "$id" =~ ^[0-9a-f-]{36}$ ]] || exit 1
      sql "SELECT encode(image,'hex') FROM public.pga_projects WHERE id='$id'" |
        node --input-type=commonjs -e 'process.stdout.write(Buffer.from(require("node:fs").readFileSync(0,"ascii").trim(),"hex"))' >"$work/project.pga"
      env -i PATH="$PATH" HOME="$work" "$PGARBOR_BIN" --json verify "$work/project.pga" >/dev/null || {
        echo "Recovered project failed verification" >&2
        exit 1
      }
      count=$((count+1))
    done <"$work/ids"
    printf '%s %s\n' "$db" "$count"
    ;;
  *) exit 2 ;;
esac
