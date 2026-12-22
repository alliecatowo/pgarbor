# pgarbor-branches amendment 04: retained fork points

## Behavior
- A branch created from a branch or snapshot keeps the state it started from (its fork point), even
  after it or its source changes and the file is compacted.
- `reset` to a parent or another branch moves the fork point to the state taken over. `reset` to a
  snapshot brings back the fork point the snapshot was taken under.
- `release_fork` gives up the retained fork points of a branch and its snapshots, so that the next
  compaction reclaims the pages only they hold. Data and open sessions are unaffected.
- Cost: a branch pins its fork-time pages until the fork point is released or moves, or the branch is
  deleted without retention. `BranchSpace.fork_pages` / `fork_bytes` report what only fork points hold.

## Record format
Version 2 appends the fork point of the record and of each snapshot, in that order, after the
database list. A record with no fork point is still written byte-identically as version 1. Older
builds refuse version 2 records (`unsupported_record_format`) instead of dropping the roots.

## Older files
A version 1 branch that was never written to (`head_seq == created_at_seq`) still is its fork point,
which is stored before its roots are first replaced. Otherwise the fork point is `NotRecorded` and is
never guessed.

## Not covered
Named snapshots still hold only the `postgres` database root. Nothing creates further databases yet;
`CREATE DATABASE` must add their roots to snapshots.
