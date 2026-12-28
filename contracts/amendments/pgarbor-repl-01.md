# pgarbor-repl-01: Extract `crates/pgarbor-repl`, deduplicate storage/CRC/reclaim, and wire `pgarbor serve` (#190)

Amends `contracts/ARCHITECTURE.md` §1 and `contracts/crates/pgarbor-wire.md`.

## Motivation
PGArbor's distributed streaming replication (`PGAREP\x01\0`) previously lived inside
`crates/pgarbor-wire/src/replication_stream.rs` (~3,800 LOC). Because `pgarbor-wire` only
depended on `pgarbor-common`, `pgarbor-types`, and `pgarbor`, that file re-implemented:
- A pure-Rust CRC32C lookup table instead of the workspace `crc32c` crate.
- Raw superblock, page, B+tree leaf/internal, and overflow-chain decoders instead of
  `pgarbor-storage` primitives.
- Raw `BranchRecord` byte parsing instead of `pgarbor-branches::BranchRecord::decode` and
  `BranchRootResolver`.
- Raw `unsafe extern "C"` `fcntl(F_PUNCHHOLE)` / `fallocate(FALLOC_FL_PUNCH_HOLE)` calls instead of
  `pgarbor-storage::io::FileIo::punch_hole`.

In addition, `pgarbor serve` did not expose flags to start a primary replication endpoint.

## Change
1. **New crate `crates/pgarbor-repl`** (acyclic dependency DAG):
   - Depends on `pgarbor-common`, `pgarbor-storage`, `pgarbor-branches`, `pgarbor-core`,
     `pgarbor`, `pgarbor-wire`, `crc32c`, `sha2`, `rand`.
   - `pgarbor-wire` does **not** depend on `pgarbor-repl`.
   - Modules:
     - `lib.rs`: protocol constants, config/report structs, `parse_primary_url`, `hex16`, wasm stubs.
     - `meta.rs`: `M*` replication identity/lineage/history metadata (reusing `BranchRecord::decode`).
     - `protocol.rs`: `PGAREP\x01\0` frame codec with SHA-256 checksums and strict length bounds.
     - `reclaim.rs`: `StandbyReclaimer`, superblock reader, reachability tracer built directly on
       `pgarbor_storage::format::{Superblock, decode_page}`, `pgarbor_storage::gc::trace`,
       `pgarbor_storage::gc::reclaim::coalesce_page_ranges`, `pgarbor_storage::io::OsVfs` /
       `FileIo::punch_hole`, and `pgarbor_branches::BranchRootResolver`.
     - `primary.rs`: `SyncAckHub`, `ReplicationServer`, and `ReplicatedServer`.
     - `standby.rs`: `StandbyNode`, `StandbyReadServer`, sidecar state/history (using `crc32c`),
       and `promote_file` / `promote_database`.
     - `tests.rs`: end-to-end streaming, reclaim, restart, promote/fencing, sync-ack, and
       page-generation mismatch tests.
2. **Cleanup in `pgarbor-wire`**:
   - Removes `replication_stream.rs`, `Server::start_with_replication`, `replication` field,
     `replication_*` accessors, `wait_for_sync_ack`, and `notify_commit`.
   - Adds `pub on_commit: Option<Arc<dyn Fn(u64) + Send + Sync>>` to `ServerConfig` so callers
     (e.g. `ReplicatedServer` and `pgarbor serve`) receive post-commit sequence notifications
     without creating a crate dependency cycle.
3. **Cleanup in `pgarbor-storage`**:
   - Removes unused private helpers `le_u16`, `le_u32`, `le_u64` from `btree/node.rs`.
4. **CLI primary replication wiring (`pgarbor serve`, #190)**:
   - Adds `--replication-listen <HOST:PORT>`, `--replication-sync <off|on|remote_write|remote_apply>`,
     and `--replication-sync-timeout-ms <N>` to `ServeOpts` (plus `-c pgarbor.replication_listen=...`).
   - Refuses replication listening cleanly on `--read-only`.
   - Starts `pgarbor_repl::ReplicationServer` alongside `pgarbor_wire::Server`, wires `on_commit`,
     announces `pgarbor: replication listening on <addr>` via informational output (preserving
     `--json` `ListeningEvent` compatibility), and shuts down cleanly.
   - Updates `pgarbor standby` and `pgarbor promote` to import from `pgarbor_repl`.
   - Preserves `PGAREP\x01\0` wire and on-disk compatibility.
