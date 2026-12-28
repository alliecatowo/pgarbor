# wire-logical-repl-01: PG v3 Wire Logical Replication (`replication=database` + `pgoutput`)

Amends `contracts/ARCHITECTURE.md` §12 and `contracts/crates/pgarbor-wire.md`.

## Change
1. **Startup negotiation (`startup_flow.rs`)**:
   - Accepts `replication=database` (case-insensitive) for logical replication walsender sessions.
   - Keeps `false`, `off`, `no`, `0` as normal SQL sessions (`replication_false_spellings` preserved).
   - Continues failing closed with FATAL `0A000` for physical replication (`replication=true`,
     `on`, `yes`, `1`) and `22023` for unknown values.
2. **Protocol codec (`pgoutput.rs`, `repl_proto.rs`)**:
   - Implements PostgreSQL 18.7 `pgoutput` v1–v4 binary codec (`Begin`, `Commit`, `Origin`,
     `Relation`, `Type`, `Insert`, `Update`, `Delete`, `Truncate`, `Message`, `StreamStart`,
     `StreamStop`, `StreamCommit`, `StreamAbort`, `TupleData`) with strict bounds validation
     (`08P01` on malformed frames).
   - Parses walsender commands (`IDENTIFY_SYSTEM`, `SHOW`, `CREATE_REPLICATION_SLOT ... LOGICAL`,
     `DROP_REPLICATION_SLOT`, `START_REPLICATION SLOT ... LOGICAL`) and rejects physical
     replication commands (`BASE_BACKUP`, `TIMELINE_HISTORY`, `PHYSICAL` slots, physical
     `START_REPLICATION`) with `0A000`.
   - Frames `CopyBothResponse` (`W`), `XLogData` (`w`), `PrimaryKeepalive` (`k`),
     `StandbyStatusUpdate` (`r`), and `HotStandbyFeedback` (`h`).
3. **Walsender command loop (`logical_repl.rs`)**:
   - Owns a per-`Shared` `LogicalReplHub` backed by `pgarbor_core::logical_changes::LogicalChangeLog`
     and `pgarbor_core::logical_slots::LogicalSlotManager`.
   - Serves `IDENTIFY_SYSTEM` (`systemid`, `timeline`, `xlogpos`, `dbname`), `SHOW`,
     `CREATE_REPLICATION_SLOT <name> [TEMPORARY] LOGICAL <plugin> [...]`,
     `DROP_REPLICATION_SLOT <name> [WAIT]`, and
     `START_REPLICATION SLOT <name> LOGICAL <start_lsn> [(proto_version '1'|'2', publication_names '...')]`.
   - Streams `CopyBothResponse`, `XLogData` (`w`) carrying encoded `pgoutput` binary messages
     (`Begin`, `Relation`, `Insert`, `Update`, `Delete`, `Truncate`, `Commit`) filtered by
     publication membership and DML flags, handles `StandbyStatusUpdate` (`r`) advancing
     `confirmed_flush_lsn` / `restart_lsn`, emits `PrimaryKeepalive` (`k`), and terminates cleanly
     on `CopyDone` or disconnect (releasing active slots and dropping temporary slots).
   - **Scope note on change capture**: because `pgarbor-core`, `pgarbor-exec`, and `pgarbor` do
     not yet expose an in-executor `LogicalChangeRecorder` attached to `Database`, `pgarbor-wire`
     currently feeds `LogicalChangeLog` when a SQL wire session advances `commit_seq` while a
     logical slot exists on that `(branch, database)`, comparing committed `before`/`after`
     `BranchHead` snapshots and recording events through `LogicalChangeRecorder`. Replacing this
     wire-level capture with direct in-executor recording across `pgarbor-core`/`pgarbor-exec`/
     `pgarbor` is a follow-up outside this amendment's crate ownership.
4. **Dependencies**:
   - `pgarbor-wire` adds direct dependencies on `pgarbor-core` and `pgarbor-catalog` (both
     strictly lower in the DAG and wasm32-compatible; already transitive dependencies of `pgarbor`).
