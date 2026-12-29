# Amendment: storage-micro-wal

Date: 2026-12-29
Status: Proposed (Wave 43, Lane D)
Scope: `pgarbor-storage` (`wal.rs`, `pub mod wal;`)
Feature flag: None (sidecar file; existing `.pga` format v1 unchanged)

## 1. Motivation

PGArbor's copy-on-write container commit protocol achieves durability with **two** ordered flushes
per durable commit (`pwrite` data pages -> `sync_barrier`/`sync_data` -> `pwrite` inactive
superblock slot -> `sync_data`). When writing small single-client transactions with `SyncMode::Full`,
a second durability barrier doubles per-commit fsync latency.

This amendment adds an optional, self-contained **micro-WAL** sidecar (`crates/pgarbor-storage/src/wal.rs`)
that appends each committed page delta as a single CRC32C-framed record requiring **1 sequential
write + 1 `sync_data()`** per durable commit, while preserving full crash safety and folding
committed frames cleanly back into a CoW `Container` at checkpoint time.

## 2. File format (little-endian, CRC32C)

Zero new crate dependencies; reuses `crc32c` and existing `pgarbor-storage` format constants.
Zero `unsafe` code; fully `wasm32-unknown-unknown` compatible.

### 2.1 Header (`WAL_HEADER_LEN = 52` bytes)

```text
off  len  field
  0    8  magic                = b"PGAWAL01"
  8   16  db_uuid              (raw 16 bytes, RFC 4122 byte order)
 24    4  page_size            (power of two, 4096..=65536)
 28    4  reserved             = 0
 32    8  base_commit_seq      (superblock commit_seq at WAL creation / last checkpoint)
 40    8  base_page_generation (container page_generation at WAL creation / last checkpoint)
 48    4  crc32c               = crc32c(bytes[0..48])
```

### 2.2 Commit frame (sequential, starting at offset 52)

```text
off   len  field
  0     4  frame_magic          = b"PGWF"
  4     4  entry_count          (u32 number of (PageId, page_image) entries)
  8     8  commit_seq           (u64, strictly monotonic > prev_seq; 1..=u64::MAX-1)
 16     8  directory_root       (u64 PageId, <= page_count)
 24     8  page_count           (u64 highest allocated PageId)
 32     8  feature_flags        (u64; unknown required bits rejected)
 40     8  payload_len          (u64 == entry_count * (8 + page_size))
 48     N  entries              entry_count * [page_id: u64 LE, page_image: page_size bytes]
48+N    4  crc32c               = crc32c(bytes[0..48+N])
```

## 3. Durability and write protocol

- `MicroWal::append_commit(&mut self, frame)`:
  1. Validates `commit_seq` strict monotonicity, `directory_root <= page_count`, known required
     feature bits, and every entry's `1 <= page_id <= page_count` and `page_image.len() == page_size`.
  2. Encodes header + all page entries + trailing CRC32C into one contiguous buffer.
  3. Issues **1 `write_all_at(write_offset, &buf)`** followed by **1 `sync_data()`** when
     `sync == SyncMode::Full` (updating `iocounts::wal_syncs`).
  4. Advances `write_offset` and `last_commit_seq`.

## 4. Crash recovery (`read_valid_frames`)

1. Validates header length, magic, CRC32C, `page_size`, `reserved == 0`, exact match against
   `expected_sb.db_uuid`, `expected_sb.page_size`, and `expected_page_generation`, and requires
   `header.base_commit_seq <= expected_sb.commit_seq` (rejecting mismatched/stale/gapped WALs).
2. Sequentially reads frames checking bounds against `file_bytes` **before** allocating any frame
   buffer (OOM-proof against corrupt tail lengths).
3. Verifies frame magic, `entry_count * (8 + page_size) == payload_len`, CRC32C, strictly monotonic
   `commit_seq`, known required features, `directory_root <= page_count`, and per-entry page bounds.
4. Stops cleanly at any torn or corrupt tail frame, recording `truncated_tail = true` and
   `stop_reason`.
5. Frames with `commit_seq <= expected_sb.commit_seq` are skipped during replay (safe after a
   crash between superblock update and WAL truncate).
6. `MicroWal::open` truncates any torn/corrupt tail to `valid_bytes` (and syncs when
   `sync == SyncMode::Full`).

## 5. Checkpoint (`MicroWal::checkpoint_into`)

Under the container's `writer` and `slot_sync` locks:
1. Reads valid un-checkpointed frames from the WAL against the container's current superblock and
   `page_generation`.
2. Deduplicates pages into a `BTreeMap<PageId, Vec<u8>>` (latest image wins per `PageId`) and
   validates every page image with `decode_page` before modifying the container.
3. Validates the target `Superblock` encoding before writing any page.
4. Flushes any deferred pages, writes deduplicated pages with `Pager::write_pages`, clears the
   page cache, runs `sync_barrier` (when `SyncMode::Full`), writes the inactive superblock slot,
   runs `sync_data` (when `SyncMode::Full`), and publishes the updated `ContainerState` and
   `DurabilityMeta`.
5. Calls `MicroWal::reset(new_commit_seq, page_generation)` to rewrite the header and truncate the
   WAL back to `WAL_HEADER_LEN` bytes.

## 6. Performance note

On single-client durable commits (`SyncMode::Full`), `MicroWal::append_commit` issues 1 sequential
write + 1 `sync_data()` per commit, versus CoW `WriteTxn::commit` which issues page write(s) +
`sync_barrier()`/`sync_data()` + superblock slot write + `sync_data()` (2 durability flushes).
The unit test suite verifies these exact sync counts deterministically via a counting `Vfs` wrapper
and logs single-client OS timing under `SyncMode::Full` (platform `fdatasync`/`F_FULLFSYNC` behavior
applies).

## 7. Non-goals

- Automatic integration into `pgarbor-core::Engine` commit/recovery paths is deferred to a follow-up
  amendment once this standalone format and recovery layer is reviewed.
- Group commit across concurrent writers already amortizes CoW's 2-flush barrier in
  `pgarbor-core::group_commit`.
