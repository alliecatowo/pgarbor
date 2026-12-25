# core: group commit with frozen private pages

Amends `contracts/crates/pgarbor-core.md` (TXN-04 / commit protocol) and
`contracts/crates/pgarbor-storage.md` (`WriteTxn` private-page boundary).

## Change

### Storage (`pgarbor-storage`)
- Add `frozen_page: u64` (initialized to `base.page_count`) to `WriteTxn`, with `WriteTxn::frozen_page()`,
  `WriteTxn::freeze_private()`, `WriteTxn::checkpoint() -> WriteCheckpoint`, and
  `WriteTxn::rollback_to(WriteCheckpoint)`.
- Narrow `WriteTxn`'s `PageSink::is_private(id)` to `id.0 > self.frozen_page && id.0 < self.next_page`,
  while `PageSource::read_page(id)` continues serving frozen pages in `base.page_count+1 ..= frozen_page`
  from `dirty`/`spilled` (with the same `commit_seq` check on spilled pages).
- Between members in a group-commit batch, `freeze_private()` advances `frozen_page` and clears
  `free_private`, so later members' CoW writes allocate new pages and can never overwrite or reuse an
  earlier member's pages in place.
- `rollback_to(cp)` discards only `dirty`/`spilled` entries at or above `cp.next_page`, clears
  `free_private`, and restores `directory_root`, `next_page`, `frozen_page`, `released_shared`, and
  `required_features`, leaving earlier frozen members untouched.
- Expose `Container::is_syncing(&self) -> bool` for `SyncMode::Full` coalesce gating.
- `PageSink` trait remains unchanged (no breaking change to contract traits).

### Core (`pgarbor-core`)
- Add `group_commit::GroupCommit` owned by `Engine` (modeled on PostgreSQL 18.7 `XLogFlush`,
  `MinimumActiveBackends`, and `ProcArrayGroupClearXid`).
- Leader election: committing callers enter without holding `SequenceStore.entries` or the container
  writer mutex. The first caller leads immediately; concurrent callers enqueue a `CommitSlot` and wait
  on a per-slot condvar (on `wasm32`, a single-threaded path executes directly with no condvar wait).
- Wait window: drain already-queued committers immediately up to `MAX_BATCH_SIZE = 64`. Wait up to
  `COMMIT_DELAY = 200µs` only when `SyncMode::Full` and either `minimum_active_backends` observes at
  least `COMMIT_SIBLINGS = 1` other active writing session (`backend_xid.is_some()` and
  `wait.is_none()`) outside the current batch, or the immediately preceding batch had
  `last_batch_size > 1` and fewer than `last_batch_size` members have joined so far (catching waking
  siblings between batches). Single-client workloads (and idle readers) reset `last_batch_size = 1`
  and pay zero coalesce delay.
- Inside one `WriteTxn`, apply each member sequentially with `checkpoint()` / `save_slot_counters()` /
  `apply_commit_with_pending(..., &[], &mut w)` / `freeze_private()`. If member `i` fails, restore its
  checkpoint via `rollback_to(cp)` and isolate the error to member `i` without affecting other members.
- Strict lock order preserved: `SequenceStore.entries` is locked before `container.begin_write()`,
  and dropped before `begin_write()` when no scope has pending sequence ceilings. Pending ceilings
  from Wave 1C are flushed once per touched/requested `(branch, database)` scope after member writes,
  excluding sequence keys written by succeeded members in the same batch (so `ALTER SEQUENCE RESTART`
  and `DROP SEQUENCE` are never overwritten by stale `pending_persist`).
- One `sync_data` + one superblock slot write + one `sync_data` makes the entire batch durable.
  On `Ok(seq)`, the leader clears flushed pending ceilings and invalidates written sequence keys
  while holding `entries` before releasing `entries`, handing off leadership to the next queued
  waiter, and waking followers. On `Err`, pending ceilings remain intact and every affected member
  receives the error.
- Each member thread completes its own post-durability hooks (`ssi::finish_txn`,
  `clear_session_pending`, `slot_counters_saved`, `finish_versions`, `storage_changes.publish`,
  `stop_needing_rows`, `stats.finish`, `release_all`, `clear_activity`).
- Rare/special commits (branch-apply sequence merges, `CREATE DATABASE ... TEMPLATE` copies,
  `COMMIT PREPARED`, and read-only write errors) continue to execute through `Txn::commit_direct`.
