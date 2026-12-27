# Amendment: storage-history-reclaim

Date: 2026-12-24
Status: Accepted (Wave 4, Unit 4A)
Scope: `pgarbor-storage`, `pgarbor-branches`, `pgarbor-core`
Design: `docs/design/next-generation.md` §2 (C1–C7, A4, A6)

## 1. Superblock feature bit (fail closed)

- `FEATURE_HISTORY_RECLAIM = 1 << 39` is added to `KNOWN_FEATURES` (required bit range `32..63`).
- The superblock layout and CRC rule (`bytes[0..88]`, CRC32C at `88..92`, padding `92..4096`) are unchanged.
- `Superblock::new_empty` and default `Database::create`/`open` do **not** set bit 39, keeping existing files format-compatible.
- The bit is set durably by the first commit that writes history directory entries (and must already be set before any hole punch runs); it is never cleared. Older binaries fail closed in `choose_slot` rule 1 even if the other slot is valid.

## 2. Commit history directory format

Stored inside the checksummed directory tree under reserved prefix `b'H'`:

- Key (25 bytes): `b'H' | branch_id (16 raw bytes) | commit_seq (u64 BE)` so prefix scans iterate ascending by `commit_seq`.
- Value (little-endian, no trailing bytes): `version (u8 = 1) | time_us (u64) | data_root (u64) | extra_db_count (u32) | { db_oid (u32), root (u64) }*`.
- Monotonic timestamp per branch: `time_us = max(clock_us, prev_time_us + 1)`.
- Metadata keys under `b'M'`: `Mhistory_trimmed` (JSON `HistoryTrimInfo`) and `Mfile_identity` (24-byte LE `(dev, ino, page_generation)`).
- Time lookups require an explicit timezone offset (`Z` or `±HH[:MM]`; bare timestamps fail with `22007`) and return the last commit at or before `T` (or error naming the oldest retained entry, never nearest match). LSN remains `commit_seq * 4096`.

## 3. RootResolver and pin contracts (amends STORE-13)

- `RootResolver` adds default method `is_history_key(&self, key: &[u8]) -> bool` (default `false`).
- `BranchRootResolver` resolves and remaps `b'H'` history entries alongside branch heads, extra databases, named snapshots, retained fork points, and retained deleted branches, so `compact`, `export`, `doctor`, and `space_report` keep them.
- Page ids remain strictly non-reused (`freelist_root` is always `0`).
- `RootPinTable` / `RootPinGuard` carry `PageId` roots (`directory_root` plus explicit database/history roots) and `file_identity`, not just `CommitSeq`.
- `ReclaimCoordinator::read_and_pin` reads the storage snapshot, extracts roots, and inserts the pin under the same `gate` lock that `reclaim_mark` holds when capturing snapshot `S`, both superblock slots, and active pins. `Engine::branch_head` and `TxnSnapshot` retain that `Arc<RootPinGuard>`.
- Historical `create_branch_at` and `reset_branch_at` look up and apply history entries inside a single `WriteTxn` under the writer lock.

## 4. VFS hole punching (`FileIo::punch_hole`)

- `FileIo` adds `fn punch_hole(&self, offset: u64, len: u64) -> io::Result<()>` with default `ErrorKind::Unsupported`.
- `OsFile` uses `fcntl(F_PUNCHHOLE)` on macOS/APFS and `fallocate(FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE)` on Linux/Android; unsupported platforms and `wasm32` return `ErrorKind::Unsupported`.
- `MemFile` zeroes `[offset, min(offset + len, len))` without changing logical file size and records punched ranges for tests.
- `probe_punch_hole` tests support on a temporary sibling file and never touches the live `.pga`.

## 5. Mark-and-sweep reclaim, grace period, and identity check

- `reclaim_mark` traces both valid superblock slots, `S`'s directory tree through `RootResolver`, and every active `RootPinGuard` matching the current file identity. Unmarked ids in `1..=S.page_count` become in-memory candidates (rediscovered after restart).
- Default mode is `ReclaimMode::ReportOnly`, comparing candidates against `doctor` (`false_candidates` must be empty).
- `ReclaimMode::Punch` enforces: mutual exclusion with `compact`, strict 10-minute grace floor (`RECLAIM_GRACE_US`), unchanged file identity and `page_generation`, and `FEATURE_HISTORY_RECLAIM` set in the superblock. Contiguous page ids are coalesced into maximal `(offset, len)` ranges; page 0 and superblock slots `[0, 8192)` are never touched.
- Garbage threshold heuristic: `max(256 MiB, reachable_bytes / 2)`.
- Apparent-size warning triggers at 25% of the assumed max file size (default 16 TiB; reset by `compact`).
- Writable `Engine::open` runs a full `doctor` verification when the file's `(dev, ino)` differs from `Mfile_identity`.

## 6. Retention policy and full-disk reserve

- Defaults: `pgarbor.history_window = 24h`, `pgarbor.history_size = 1 GiB`, strict 10-minute floor (`HISTORY_FLOOR_US`). Time, size, and disk pressure never trim entries younger than 10 minutes or a branch's newest entry.
- Warnings emit at 80% and 90% of cap or disk usage.
- `purge_history_before` explicitly bypasses the 10-minute floor for secrets/emergencies and returns a warning.
- `DiskReserve` (default 256 pages) rejects `WritePurpose::Normal` writes with `53100` once free space falls at or below the reserve while permitting `WritePurpose::HistoryTrim` and `WritePurpose::DropOrTruncate`.
