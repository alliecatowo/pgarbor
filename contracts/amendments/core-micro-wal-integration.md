# Amendment: core-micro-wal-integration

Date: 2026-12-29
Status: Proposed (Wave 46, Lane A)
Scope: `pgarbor-storage` (`wal.rs`, `container/{options,handle,write,recovery}.rs`), `pgarbor-core` (`options.rs`, `engine.rs`, `commit.rs`), `pgarbor` (`types.rs`, `reclaim_worker.rs`)
Feature flag: None (opt-in sidecar; `.pga` format v1 unchanged)

## 1. Summary

Integrates the standalone `PGAWAL01` micro-WAL (`storage-micro-wal`) into `ContainerInner` and
`Engine` behind an opt-in `micro_wal: bool` flag (default `false`), reducing single-client
`SyncMode::Full` durable commits from **2 durability flushes** (page writes + barrier + superblock
write + sync) to **1 durability flush** (one contiguous framed write + `sync_data()`), while
keeping crash safety across reopen, torn tails, read-only opens, compaction, reclaim, and
`reidentify`.

## 2. Options

- `pub micro_wal: bool` (default `false`) is added to:
  - `pgarbor_storage::CreateOptions` and `pgarbor_storage::OpenOptions` (propagated by `from_create`)
  - `pgarbor_core::EngineOptions`
  - `pgarbor::OpenOptions` (resolved in `to_engine_options()` as `self.micro_wal || env_truthy("PGARBOR_MICRO_WAL")`)
- Enabling `micro_wal` on an encrypted container or `EncryptedVfs` fails closed with `0A000`
  (`STORAGE-WAL-ENC`, reusing `pgarbor_storage::wal::wal_enc_error()`).

## 3. Lock Ordering

`writer -> slot_sync -> wal -> write_mu -> {in_flight, deferred} -> {meta, state}`

`unlogged_deferred` is updated inside the leaf `meta` lock alongside `pending_durable` so
`commit_deferred()`, `WriteTxn::commit()`, and `flush_durable_seq()` cannot race on the flag.

## 4. Commit Protocol

A `WriteTxn::commit()` takes the 1-flush WAL fast path iff all of:
1. An unpoisoned `MicroWal` is attached.
2. `spilled.is_empty()`.
3. `!unlogged_deferred`.
4. Unencrypted container/VFS and no `FEATURE_ENCRYPTED_PAGES`.
5. Encoded frame size `<= MAX_WAL_FRAME_BYTES` (64 MiB).
6. `pager.deferred_bytes() + dirty_bytes <= DEFERRED_FLUSH_BYTES` (64 MiB).
7. `wal.write_offset() < WAL_MAX_BYTES` (64 MiB).

Fast path: `append_dirty_pages` (single reusable contiguous buffer) -> warm cache ->
`stage_deferred` -> record `pending_durable` in `meta` -> publish `ContainerState` -> wake
background checkpointer when `wal.write_offset() >= WAL_CHECKPOINT_BYTES` (16 MiB).

Ineligible commits take the existing 2-flush CoW path and atomically reset the attached WAL to the
new `(commit_seq, page_generation)` while holding `writer` and `slot_sync`.

`WriteTxn::commit_deferred()` sets `unlogged_deferred = true` inside `meta`.
`flush_durable_seq()` clears `unlogged_deferred` when `pending_durable` becomes `None` and resets
the WAL when `wal.frames_written() > 0 && wal.last_commit_seq() <= durable_sb.commit_seq`.

## 5. Lifecycle & Safety Hooks

- `Engine::create`: passes `micro_wal` to `Container::create_with` (rejecting encrypted + `micro_wal`
  with `0A000` before creating files; creates `<path>.wal`).
- `Engine::open`: ALWAYS inspects `<path>.wal` before `BranchManager::open`, even when
  `options.micro_wal == false`:
  - Read-only with valid un-checkpointed frames fails closed with `55000`.
  - Writable runs `MicroWal::open` + `checkpoint_into`, re-reads `page_generation`, then attaches
    (resetting if generation changed) when `options.micro_wal == true`, or unlinks `<path>.wal`
    (+ `sync_dir` if `SyncMode::Full`) when `options.micro_wal == false`.
- `Container::compact()` flushes durable and unlinks `<path>.wal` before swapping files;
  `Engine::compact()` recreates and attaches `<path>.wal` with the bumped `page_generation`.
- `reclaim_worker`: calls `container.flush_durable()?` before `reclaim_mark_at` when
  `has_pending_durable()`.
- `recovery::reidentify()`: rejects with `55000` if `<path>.wal` exists.
- `Engine::close()`: stops the checkpointer, flushes sequences and `flush_durable()`, and unlinks
  `<path>.wal` (+ `sync_dir` if `SyncMode::Full`) only when both flushes succeed.
- Stale `.wal.tmp` and `.reidentify-tmp` files are cleaned up on writable open.
