# Amendment: wire-standby-replication

Status: Proposed (Unit 4D-distributed-standby, `docs/design/next-generation.md` section 6, R2/R5).

## Scope
PGArbor-to-PGArbor streaming replication between a primary server and standby followers over a
dedicated TCP endpoint (`pgarbor-repl://host:port`). Physical PostgreSQL replication on the SQL
listener (`replication=true` in startup packet) remains refused with FATAL `0A000`.

## Directory metadata (`M*` namespace)
Forward-compatible keys stored inside the existing directory B+tree (no superblock layout change
and no `DIRECTORY_FORMAT_VERSION` bump):

| Key | Value | Purpose |
|---|---|---|
| `Mwriter_id` | 16 raw bytes | Random non-zero writer ID assigned on primary start and bumped on promote |
| `Mwriter_epoch` | `u64` LE | Monotonically incremented on `promote` to fence stale primaries |
| `Mpage_generation` | `u64` LE | Incremented when `compact()` renumbers page IDs |
| `Mwriter_history` | `u32` count + `(writer_id[16], max_commit_seq u64 LE)*` | Lineage records (bounded at 256) |
| `Mstandby_mode` | 1 byte | `1` while standby, `0`/absent on writable primary |
| `Mpromoted_from` | 40 bytes | Audit tuple `(old_writer_id, old_epoch, commit_seq, page_generation)` |
| `Mrepl_h:<commit_seq u64 BE>` | version `1` + `(branch_id, commit_seq, unix_us, data_root, directory_root, extra_databases)` | Commit-level history entry under page checksums |

## Wire framing
1. Both peers exchange the 8-byte greeting `PGAREP\x01\0`.
2. Every frame is `tag(u8) | len(u32 BE) | checksum([u8; 8]) | payload`, where `checksum` is the
   first 8 bytes of `SHA-256(tag || len_be || payload)`. `len` is validated against
   `MAX_REPL_FRAME_LEN` (64 MiB) before allocation.
3. Client messages: `Hello (0x01)`, `Ack (0x02)`, `Ping (0x03)`, `Bye (0x04)`.
4. Server messages: `Welcome (0x10)`, `PageData (0x11)`, `CommitBatch (0x12)`, `Error (0x1F)`.

## Lineage validation (fail closed)
On `Hello { has_state: true }`, the primary refuses with `Error (55000)` unless all hold:
- `db_uuid` matches;
- `page_generation` matches;
- `writer_epoch` matches;
- `commit_seq <= primary.commit_seq` and `page_count <= primary.page_count`;
- `writer_id` equals the primary's current `writer_id`, or appears in `Mwriter_history` with
  `max_commit_seq >= follower.commit_seq`.

Mid-stream changes to `writer_epoch`, `page_generation`, or shrinking `page_count` also fail
loudly with `55000`. Incremental updates never overwrite `page_id <= applied_page_count`.

## Atomic standby apply and independent reclaim
- Initial full copy streams reachable pages (`1..=page_count`) into `<data>.repl-tmp`, sets
  length to `committed_len`, calls `sync_data`, writes superblock slot 0 (slot 1 zeroed), calls
  `sync_all`, atomically renames over `<data>`, and syncs the parent directory.
- Incremental batches verify each page's magic, `page_id`, payload length, and CRC32C, write only
  pages with `id > applied_page_count`, extend to `committed_len`, call `sync_data`, verify the
  superblock image, write the inactive slot `1 - current_slot`, and call `sync_data`.
- History entries are appended with CRC32C checksums to `<data>.standby-history` and imported into
  `Mrepl_h:` on `promote`.
- Standby identity and sidecar lock live in `<data>.standby-state` and `<data>.standby.lock`
  (allowing `Database::open(read_only: true)` to hold `LockMode::Shared` for read-only queries
  without conflicting with the single standby applier).
- `StandbyReadServer` binds one TCP port and swaps an `Arc<RwLock<Arc<Shared>>>` read-only
  `Database` handle per applied batch; writes fail with SQLSTATE `25006`.
- Independent reclaim traces reachable pages from both superblock slots and the active reader's
  pinned `directory_root`, waits the configured grace period (default 600s), and punches
  contiguous unmarked page runs via `F_PUNCHHOLE` (macOS) or
  `fallocate(FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE)` (Linux). Filesystems without punch
  support return `punch_supported: false` cleanly without modifying data.

## Promotion (`pgarbor promote`)
Requires acquiring `<data>.standby.lock`, opens `<data>` writable, generates a fresh random
`writer_id`, increments `writer_epoch`, resets `Mwriter_history` to `[(new_writer_id, commit_seq)]`
so the stale old primary cannot silently rejoin, stores `Mpromoted_from`, clears `Mstandby_mode`,
imports pending history entries from `<data>.standby-history`, commits durably, and removes
`<data>.standby-state`.

## Synchronous standby acknowledgment design note
`SyncAckHub` uses its own `Mutex` + `Condvar`, never the primary container's writer mutex:
1. Writer commits locally and releases the container writer mutex.
2. Writer calls `notify_commit(commit_seq)` to wake sender threads immediately.
3. Writer calls `wait_for_sync_ack(commit_seq)`, blocking only on `SyncAckHub` until
   `min_standbys` standbys confirm durable flush of `commit_seq` (or timeout `57014`).
4. Concurrent writers continue acquiring the writer mutex and committing while earlier callers
   wait for standby flush acknowledgment.

Note on read visibility: with `Container::commit()` publishing state inside the writer lock,
synchronous mode currently delays caller commit acknowledgment without holding the writer mutex;
delaying concurrent primary read visibility until sync ack requires a future storage-layer
pending-publish gate amendment.
