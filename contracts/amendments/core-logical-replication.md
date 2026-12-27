# core: bidirectional logical replication (`pgoutput`)

Amends `contracts/crates/pgarbor-core.md`, `contracts/crates/pgarbor-wire.md`, and
`contracts/crates/pgarbor-exec.md` for `docs/design/next-generation.md` §6 (R3, R4).

## Change

### 1. Ordered per-commit change stream (`pgarbor-core::logical_changes`)
- `WalLevel` (`Minimal`, `Replica`, `Logical`): changes are recorded directly as statements execute
  only when `wal_level = logical` (never by post-hoc B+tree diffs).
- `LogicalChangeRecorder` accumulates ordered events (`Relation`, `Insert`, `Update`, `Delete`,
  `Truncate`, `Origin`, `Message`) with savepoint support (`savepoint()` / `rollback_to(mark)`).
  Rolling back to a savepoint discards subtransaction events and rebuilds the emitted relation
  schema hash map.
- `LogicalCommitRecord` seals a transaction at commit with `branch`, `database`, `commit_seq`,
  `lsn = commit_seq * 4096`, `end_lsn`, `xid`, PG-epoch `commit_time_us`, optional
  `LogicalOriginMeta`, ordered `changes`, and `encoded_bytes` footprint.
- `LogicalChangeLog` stores committed records strictly in order per `(BranchId, Oid)`, supports
  origin filtering (`OriginFilter::{Any, None, ExcludeOrigin}`), retention byte accounting,
  `truncate_before`, and `invalidate_branch`.
- Versioned binary persistence format: `[version: u8 = 1][len: u32 BE][fnv1a_32: u32 BE][json]`.
  Unknown versions, length mismatches, or bad checksums return `XX001` corruption errors.

### 2. Logical replication slots (`pgarbor-core::logical_slots`)
- `LogicalSlotManager` implements `CREATE_REPLICATION_SLOT ... LOGICAL`,
  `DROP_REPLICATION_SLOT`, and `START_REPLICATION SLOT ... LOGICAL`.
- Name validation follows PG 18.7 (`1..=63` bytes of `[a-z0-9_]`).
- Creation requires `wal_level = logical`, checks `output_plugin_libraries`, waits for all in-flight
  write transactions (`activity.backend_xid.is_some()`) on `(branch, database)` to finish
  (interrupt- and timeout-aware on native targets), captures the consistent point, and optionally
  exports a read-only REPEATABLE READ snapshot via `Txn::export_snapshot()`.
- `max_slot_wal_keep_size` invalidation transitions slots from `Reserved` / `Extended` to `Lost`
  with cause `WalRemoved`; `invalidate_branch` and `check_branch_generation` invalidate slots with
  `BranchReset` or `BranchDeleted` and clear the branch change log.
- Streaming from an invalidated slot fails with `55000`; dropping or starting an active slot held
  by another session fails with `55006`.
- `inspect_branch_origin` reports `has_parent`, `is_exported_copy` (`ExportOrigin`), and container
  `db_uuid`.
- Slot metadata uses the same versioned, checksummed encoding (`LOGICAL_SLOTS_VERSION = 1`).

### 3. `pgoutput` binary codec & replication wire framing (`pgarbor-wire`)
- `pgoutput.rs` encodes (publisher) and decodes (subscriber) PostgreSQL 18.7 `pgoutput` v1-v4
  messages (`Begin`, `Commit`, `Origin`, `Relation`, `Type`, `Insert`, `Update`, `Delete`,
  `Truncate`, `Message`, `StreamStart`, `StreamStop`, `StreamCommit`, `StreamAbort`) and
  `TupleData` (`n`, `u`, `t`, `b`) with strict bounds checks (`08P01` on malformed frames).
- `PgOutputOptions` parses `proto_version`, `publication_names`, `binary`, `streaming`, `messages`,
  `two_phase`, and `origin` (`any` / `none`). `PgOutputEncoder` caches sent relation schemas and
  applies `origin = 'none'` filtering.
- `repl_proto.rs` parses `IDENTIFY_SYSTEM`, `SHOW`, `CREATE_REPLICATION_SLOT ... LOGICAL`,
  `DROP_REPLICATION_SLOT`, and `START_REPLICATION SLOT ... LOGICAL`, and frames `CopyBothResponse`
  (`W`), `XLogData` (`w`), `PrimaryKeepalive` (`k`), `StandbyStatusUpdate` (`r`), and
  `HotStandbyFeedback` (`h`).
- Physical replication (`replication=true`, `PHYSICAL` slots, physical `START_REPLICATION`,
  `BASE_BACKUP`, `TIMELINE_HISTORY`) returns `0A000` per §6.

### 4. Subscriber apply worker & DDL bridge (`pgarbor-exec`)
- `sub_apply.rs` implements `SubscriptionApplyWorker`, applying `Insert`, `Update` (preserving
  `UnchangedToast` columns), `Delete`, and `Truncate` through `ExecContext` (`rowstore` and
  `index_maint`).
- Loop-free origin tracking skips self-originated and filtered commits (`SkippedOrigin`), skips
  already-applied/configured `skip_lsn` commits (`SkippedLsn`), and stamps `ReplicationOrigins`
  session/commit/progress metadata.
- Copied/forked branch safety: `BranchOriginInfo::should_disable_apply()` detects forked branches
  (`has_parent`), exported copies (`ExportOrigin`), and container `db_uuid` mismatches; the worker
  automatically disables itself and never applies on copied or forked branches.
- `ddl_repl.rs` exposes `pg_replication_slots` row projection, slot SQL helpers, `wal_level`
  publication warnings, publication DML matching, catalog-to-`LogicalRelation` conversion, and
  copy/fork disabling checks for subscription DDL.

### Integration wiring required
- `crates/pgarbor-core/src/lib.rs`: `pub mod logical_changes; pub mod logical_slots;` (applied).
- `crates/pgarbor-wire/src/lib.rs`: `pub mod pgoutput; pub mod repl_proto;`
- `crates/pgarbor-exec/src/lib.rs`: `pub mod ddl_repl; pub mod sub_apply;`
- `crates/pgarbor/tests/it/main.rs`: `mod wave4_logical_repl;`
