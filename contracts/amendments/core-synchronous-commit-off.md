# core: `synchronous_commit=off` deferred durability barrier (`S1`)

Amends `contracts/crates/pgarbor-core.md` (TXN-04 / durability) and references
`docs/design/next-generation.md` §5.

## Changes
- Add `pgarbor_core::durability` with:
  - `SynchronousCommit::{On, Off, Local, RemoteWrite, RemoteApply}` (PG-exact parsing, `22023` on
    invalid values).
  - `WalSyncMethod` validation accepting `fsync`, `fdatasync`, `open_sync`, `open_datasync` while
    always keeping `keeps_full_sync = true`, plus `reject_wal_sync_method_weakening` (`0A000`) to
    forbid weakening container flushes through `wal_sync_method`.
  - `CommitSyncPlan` and `DeferredDurability`: under `synchronous_commit = off`, commits write
    new pages past the durable `page_count` and advance `acked_seq` with zero per-commit fsyncs
    while leaving both superblock slots untouched. Only `flush_pending` executes the strict atomic
    barrier `sync_data(pages) -> write_at(inactive superblock slot) -> sync_data(superblock)`.
- Crash guarantee: any power cut (including arbitrary reordering or dropping of unsynced writes)
  leaves disk at a previously synced superblock whose pages are all durable. Only recent commits in
  `(durable_seq, acked_seq]` can be lost; corruption cannot occur.
- On-disk format is unchanged.
