# pgarbor-cli: branch list shows AGE and SERVED

Status: accepted with the feat-cli lane.

## Problem

The human table of `branch list` showed no age and no served state. Users could not see which
branches a running `pgarbor serve` was answering for, or how old a branch was.

## Change

* The table of `branch list` becomes `NAME | PARENT | DEFAULT | STATE | SERVED | HEAD | SNAPSHOTS |
  AGE | UPDATED`, with `SIZE | EXCLUSIVE` after them under `--space`.
* `SERVED` is `yes` when a live `pgarbor serve` has a listener on that branch, `no` otherwise. The
  list is read from the serve registry of the file (`serve_registry::read_info`), so it is correct
  both when the listing runs in the serving process (forwarded through `branch_ops`) and when the
  file is opened directly (no live serve, so `no`).
* `AGE` is the time since the branch was created, in one compact unit: `45s`, `12m`, `3h`, `5d`
  (`-` when the creation time is unknown). It is computed by `humanize::age`.
* `BranchRow` gains `served: Option<bool>` (JSON key `served`). `branch list` sets it; other branch
  commands leave it unset and the key is omitted from their JSON.

## Unchanged

JSON of `branch list` keeps every existing key. Exit codes and messages of the other branch
commands do not change.
