#!/usr/bin/env bash
# Delete cargo build output (target/{debug,release,wasm32-*}) in idle other worktrees.
# Everything else under target/ (worker tools, ./check results) is left alone.
set -u
dry=0
case ${1:-} in --dry-run) dry=1 ;; '') ;; *) echo "Usage: clean-builds.sh [--dry-run]" >&2; exit 2 ;; esac
unset GIT_DIR GIT_WORK_TREE
cd "$(dirname "$0")/.." && here=$(git rev-parse --show-toplevel) || exit 0
unlocked() { # true only if we can prove no cargo process holds this lock
  if [[ $(uname) == Darwin ]]; then lockf -s -k -t 0 "$1" true
  else command -v flock >/dev/null && flock -n "$1" true
  fi
}
idle() { # nothing written anywhere in target/ for 6 hours and no cargo lock held
  local recent lock
  recent=$(find "$1" -mmin -360 -print -quit) && [[ -z $recent ]] || return 1
  for lock in "$1"/*/.cargo-lock "$1"/*/*/.cargo-lock; do
    [[ ! -f $lock ]] || unlocked "$lock" || return 1
  done
}
git worktree list --porcelain | while IFS= read -r line; do
  [[ $line == "worktree "* ]] || continue
  wt=${line#worktree }
  case $wt in "$here" | "$HOME"/.codex/* | "$HOME"/.paperclip/*) continue ;; esac
  t=$wt/target
  [[ ! -L $t && -f $t/CACHEDIR.TAG ]] && git -C "$wt" check-ignore -q target || continue
  outputs=()
  for d in "$t"/debug "$t"/release "$t"/wasm32-*; do [[ -d $d && ! -L $d ]] && outputs+=("$d"); done
  ((${#outputs[@]})) && idle "$t" || continue
  for d in "${outputs[@]}"; do
    if ((dry)); then echo "would remove $d"; else rm -rf -- "$d" && echo "removed $d"; fi
  done
done
exit 0
