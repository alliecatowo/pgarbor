# pgarbor-cli: branch list works while the database is served

Status: accepted with the feat-cli lane.

## Problem

`pgarbor branch list` opened the file exclusively, so it failed with exit 4 whenever
`pgarbor serve` held the database. The human table also had no age and no served state.

## Change

* While a live `pgarbor serve` owns the file and `--space` is not given, `branch list` asks the
  serve control socket for the branch rows (`{"op":"branches","all":bool}`). The serving process
  answers from its own open handle. `--space` still needs the opened file and still fails with exit 4.
* `BranchRow` gains `served: Option<bool>` (JSON key `served`, omitted when unset). `branch list`
  sets it from the serve listeners: true when a listener is on that branch. Other branch commands
  leave it unset.
* The human table of `branch list` becomes `NAME | PARENT | DEFAULT | STATE | SERVED | HEAD |
  SNAPSHOTS | AGE | UPDATED`. `AGE` is the time since creation in one unit (`45s`, `12m`, `3h`, `5d`,
  `-` when unknown).
* The control socket protocol gains the `branches` op (documented in `control.rs`).

## Unchanged

Without a serve process, `branch list` opens the file as before. Exit codes and error messages of
the other branch commands do not change.
