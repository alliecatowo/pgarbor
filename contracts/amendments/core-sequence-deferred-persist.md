# core: deferred sequence ceiling persistence

Amends `contracts/crates/pgarbor-core.md` (TXN-13 / invariant 9 / commit cost).

## Problem

Previously, `sequence::store::advance` executed its own durable `mini_commit()` (two fsyncs) every
time `state::advance` returned `persist = Some(p)` (every `SEQ_LOG_VALS = 32` fetches). Bulk
inserts into tables with `SERIAL` or `IDENTITY` columns therefore executed ~1,562 extra commits
per 50,000 rows.

## Change

- Keep `SEQ_LOG_VALS = 32` and all visible `last_value`, `log_cnt`, and `is_called` arithmetic
  unchanged (matching PostgreSQL 18.7 `src/backend/commands/sequence.c`).
- Add `pending_persist: Option<SequenceState>` to `SeqEntry`, guarded by the existing
  `SequenceStore.entries` mutex (so lock order stays `SequenceStore.entries` before
  `container.begin_write()`, and `SeqEntries` stays unchanged).
- On `nextval` (`advance()`), when `adv.persist` is `Some(p)`:
  - Verify the branch is still active, matches `txn.generation`, and contains `txn.database` via a
    read snapshot (55000 if reset/deleted) while holding `entries`.
  - Store `Some(p)` in `entry.pending_persist` (replacing any earlier pending ceiling under the
    `entries` mutex, which handles ascending, descending, and cycling sequences identically).
  - Do not call `mini_commit()`.
- Track `pending_txn: Option<TxnId>` in `SessionSequences` whenever `nextval` advances a
  persistent sequence that has `pending_persist.is_some()` (including when a concurrent transaction
  created the pending ceiling).
- Flush pending ceilings for `(branch, database)` in:
  - `Txn::commit_with_sequence_merges`: bundled into the same `WriteBatch` as row writes (skipping
    keys already present in the transaction overlay, such as `CREATE`/`ALTER ... RESTART`/`DROP` or
    sequence merges, and skipping keys missing from disk so dropped sequences are never
    resurrected). On a read-only/empty-overlay commit, flush only if `SessionSequences.pending_txn`
    matches `self.id` and pending ceilings remain for `(branch, database)`. When `pending` is
    non-empty, hold `entries` across `w.commit()` and clear `pending_persist` only after durability,
    so a failed commit leaves pending ceilings intact.
  - Database-copy commits (`CREATE DATABASE ... TEMPLATE`) keep calling `flush_branch` to persist
    visible states before copying and skip overwriting them with `pending_persist`.
  - `twophase.rs` (`PREPARE TRANSACTION`): flush pending ceilings for `(branch, database)` in the
    same storage write as the prepared record, clearing them only after `w.commit()` succeeds.
  - `setval`: piggyback pending ceilings for other sequences on `(branch, database)` into `setval`'s
    `mini_commit`, clearing them only after durability.
  - `flush_branch` and `flush_all` continue writing visible states (superseding any pending
    ceiling) and callers clear cached entries via `forget_entries` / `entries.clear()`.
