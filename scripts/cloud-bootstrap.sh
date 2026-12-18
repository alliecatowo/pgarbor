#!/usr/bin/env bash
# May be run from a checkout or downloaded and piped to bash.
set -euo pipefail

if [ -n "${PGARBOR_REPO:-}" ]; then
  repo="$PGARBOR_REPO"
elif [ -n "${CLAUDE_PROJECT_DIR:-}" ]; then
  repo="$CLAUDE_PROJECT_DIR"
elif repo="$(git rev-parse --show-toplevel 2>/dev/null)"; then
  :
else
  repo="$HOME/pgarbor"
fi

path_exists() { [ -e "$1" ] || [ -L "$1" ]; }
published_id=""

if path_exists "$repo"; then
  if [ ! -d "$repo" ]; then
    printf 'PGArbor target %s already exists and is not a directory; preserving it. Set PGARBOR_REPO to a new path or move the existing file yourself.\n' "$repo" >&2
    exit 1
  fi
  if [ ! -f "$repo/scripts/cloud-setup.sh" ] || [ ! -f "$repo/rust-toolchain.toml" ]; then
    printf 'PGArbor target %s exists but is incomplete; preserving all files. If this is a failed earlier clone, inspect it and move it aside yourself, or set PGARBOR_REPO to a new path, then retry.\n' "$repo" >&2
    exit 1
  fi
else
  parent=$(dirname -- "$repo")
  mkdir -p -- "$parent"
  stage=$(mktemp -d "$parent/.pgarbor-bootstrap.XXXXXXXX")
  cleanup() { rm -rf -- "$stage"; }
  trap cleanup EXIT
  if ! git clone --branch main --single-branch https://github.com/alliecatowo/pgarbor.git "$stage/checkout"; then
    printf 'PGArbor clone failed; its temporary files were removed. Retry, or set PGARBOR_REPO to another path.\n' >&2
    exit 1
  fi
  if [ ! -f "$stage/checkout/scripts/cloud-setup.sh" ] || [ ! -f "$stage/checkout/rust-toolchain.toml" ]; then
    printf 'PGArbor clone completed without the required setup files; its temporary files were removed. Retry or choose another PGARBOR_REPO path.\n' >&2
    exit 1
  fi
  if ! (cd "$stage/checkout" && git rev-parse --verify HEAD >/dev/null 2>&1 &&
        prefix=$(git rev-parse --show-prefix) && [ -z "$prefix" ]); then
    printf 'Clone has no valid Git root or commit. Retry with a complete checkout.\n' >&2
    exit 1
  fi
  if path_exists "$repo"; then
    printf 'PGArbor target %s appeared during clone; preserving it and discarding the temporary checkout. Set PGARBOR_REPO to another path and retry.\n' "$repo" >&2
    exit 1
  fi
  marker="$stage/checkout/.pgarbor-bootstrap-id"
  if path_exists "$marker"; then
    printf 'Unexpected bootstrap marker in checkout. Refusing to overwrite it.\n' >&2
    exit 1
  fi
  printf '%s' "$stage" > "$marker"
  mv_error=0
  mv -n -- "$stage/checkout" "$repo" || mv_error=$?
  if [ ! -f "$repo/.pgarbor-bootstrap-id" ] || [ "$(cat "$repo/.pgarbor-bootstrap-id")" != "$stage" ]; then
    nested="$repo/checkout"
    if [ -f "$nested/.pgarbor-bootstrap-id" ] && [ "$(cat "$nested/.pgarbor-bootstrap-id")" = "$stage" ]; then
      # Reclaim only our staged directory. Never recursively delete inside a target.
      mv -n -- "$nested" "$stage/reclaimed"
    fi
    if path_exists "$repo"; then
      printf 'PGArbor target %s appeared during clone; preserving it and discarding the temporary checkout. Set PGARBOR_REPO to another path and retry.\n' "$repo" >&2
    else
      printf 'Could not install the completed PGArbor checkout at %s (mv status %s); temporary files were removed. Check the parent directory and retry with another PGARBOR_REPO path if needed.\n' "$repo" "$mv_error" >&2
    fi
    exit 1
  fi
  published_id="$stage"
  cleanup
  trap - EXIT
fi
if [ ! -f "$repo/scripts/cloud-setup.sh" ] || [ ! -f "$repo/rust-toolchain.toml" ]; then
  printf 'PGArbor setup files missing in %s. Select an up-to-date main checkout or set PGARBOR_REPO to its absolute path.\n' "$repo" >&2
  exit 1
fi
cd "$repo"
if [ -n "$published_id" ]; then
  if [ ! -f .pgarbor-bootstrap-id ] || [ "$(cat .pgarbor-bootstrap-id)" != "$published_id" ]; then
    printf 'PGArbor checkout at %s changed before setup could start; refusing to run an unverified checkout. Set PGARBOR_REPO to another path and retry.\n' "$PWD" >&2
    exit 1
  fi
  rm -- .pgarbor-bootstrap-id
fi
if ! commit=$(git rev-parse --short HEAD 2>/dev/null) || ! prefix=$(git rev-parse --show-prefix) || [ -n "$prefix" ]; then
  printf 'PGArbor target %s is not the root of a Git checkout with a commit. Set PGARBOR_REPO to a complete checkout.\n' "$PWD" >&2
  exit 1
fi
printf 'Running PGArbor setup from %s (commit %s)\n' "$PWD" "$commit"
exec bash scripts/cloud-setup.sh
