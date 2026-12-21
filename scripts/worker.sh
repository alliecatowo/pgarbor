#!/usr/bin/env bash
# bash scripts/worker.sh [command ...] from any working directory
set -euo pipefail
cd "$(dirname "$0")/.."
root=$PWD
# Prefer actual executables over macOS xcrun dispatch shims.
export PATH="$HOME/.local/bin:/opt/homebrew/bin:/Library/Developer/CommandLineTools/usr/bin:$PATH:/usr/local/bin"
if [ -x "$HOME/.local/share/mise/installs/python/3.14/bin/python3" ]; then
  export PATH="$HOME/.local/share/mise/installs/python/3.14/bin:$PATH"
fi
scratch="$root/target/paperclip"
mkdir -p "$scratch"/{tmp,cache,modules,uv}
# macOS Unix socket paths must fit in sockaddr_un even for long task names.
TMPDIR=$(mktemp -d /tmp/pga.XXXXXXXX) || TMPDIR="$scratch/tmp"
export TMPDIR
trap 'rmdir "$TMPDIR" 2>/dev/null || true' EXIT
export XDG_CACHE_HOME="$scratch/cache" UV_CACHE_DIR="$scratch/uv"
export CLANG_MODULE_CACHE_PATH="$scratch/modules" CARGO_TARGET_DIR="$root/target"
export GIT_TERMINAL_PROMPT=0
# Preserve XDG_CONFIG_HOME and user exclusions. Use the factory's host snapshot
# only when the original is inaccessible inside a restricted worker.
ignore=$(git config --path --get core.excludesfile || true)
ignore=${ignore:-${XDG_CONFIG_HOME:-$HOME/.config}/git/ignore}
snapshot="$(git rev-parse --path-format=absolute --git-common-dir)/paperclip-ignore"
if [ ! -r "$ignore" ] && [ -r "$snapshot" ]; then
  n=${GIT_CONFIG_COUNT:-0}
  export "GIT_CONFIG_KEY_$n=core.excludesFile" "GIT_CONFIG_VALUE_$n=$snapshot" GIT_CONFIG_COUNT=$((n+1))
fi
rev=$(git rev-parse --verify 'HEAD^{commit}')
[ "$(git show -s --format=%H HEAD)" = "$rev" ] || exit 1
echo "workspace=$root revision=$rev" >&2
if [ "$#" -gt 0 ]; then "$@"; exit $?; fi
if command -v mise >/dev/null 2>&1; then
  mise exec -- cargo --version || echo 'Cargo unavailable locally, pending host checks' >&2
else
  echo 'mise unavailable in this session, pending host checks' >&2
fi
python3 scripts/container-runtime.py || echo 'Container unavailable; offline checks remain usable' >&2
