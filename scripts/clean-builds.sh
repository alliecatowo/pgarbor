#!/usr/bin/env bash
# Delete idle target/ folders in other worktrees, and old ./check results here.
set -u
dry=0
case ${1:-} in --dry-run) dry=1 ;; '') ;; *) echo "Usage: clean-builds.sh [--dry-run]" >&2; exit 2 ;; esac
unset GIT_DIR GIT_WORK_TREE
cd "$(dirname "$0")/.." && here=$(git rev-parse --show-toplevel) || exit 0
drop() {
  if ((dry)); then echo "would remove $1"; else rm -rf -- "$1" && echo "removed $1"; fi
}
idle() { # no recent writes and no cargo lock held
  local d dirs=("$1") recent lock
  for d in debug debug/deps debug/.fingerprint checks; do [[ -d $1/$d ]] && dirs+=("$1/$d"); done
  recent=$(find "${dirs[@]}" -maxdepth 1 -mmin -360) && [[ -z $recent ]] || return 1
  for lock in "$1"/*/.cargo-lock "$1"/*/*/.cargo-lock; do
    [[ -f $lock ]] || continue
    if [[ $(uname) == Darwin ]]; then lockf -s -k -t 0 "$lock" true || return 1
    elif command -v flock >/dev/null; then flock -n "$lock" true || return 1
    fi
  done
}
git worktree list --porcelain | while IFS= read -r line; do
  [[ $line == "worktree "* ]] || continue
  wt=${line#worktree }
  case $wt in "$here" | "$HOME"/.codex/* | "$HOME"/.paperclip/*) continue ;; esac
  t=$wt/target
  [[ ! -L $t && -f $t/CACHEDIR.TAG ]] && git -C "$wt" check-ignore -q target && idle "$t" && drop "$t"
done
if [[ ! -L target && ! -L target/checks && -d target/checks ]]; then
  find "$here/target/checks" -mindepth 1 -maxdepth 1 -mmin +1440 | while IFS= read -r old; do drop "$old"; done
fi
exit 0
