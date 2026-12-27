# Amendment: storage backup, `.pgarc` archive segments, and PITR

Date: 2026-12-24
Units: C4, R1 (`docs/design/next-generation.md` §6)
Module: `pgarbor_storage::backup`

## Summary

Adds checksummed, page-tail backup streams (`.pgbak`), archive segments (`.pgarc`),
source writer identity and page-generation lineage tracking, point-in-time restore,
and explicit `0A000` refusal of PostgreSQL physical archive tools in `archive_command`.

## Source identity (`Mbackup_identity`)

Stored as JSON in the directory tree under `Mbackup_identity` (ignored by
`BranchRootResolver`, preserved verbatim across `compact` and `export`):

- `db_uuid`: owning container UUID (mismatch with superblock is `XX001`).
- `page_generation`: incremented by `bump_page_generation` after compaction.
- `writer_id`: random 128-bit ID recorded on writable open via `record_writable_open`.
- `commit_seq`: latest commit sequence covered by this identity record.
- `lineage`: bounded history (up to 1024 entries) of `(writer_id, start_commit_seq, end_commit_seq)`.

An incremental backup or archive segment extension is permitted only when `db_uuid`
matches, `page_generation` matches, `source.commit_seq >= base.commit_seq`, and
`source.lineage` contains a `WriterEntry` covering `(base.writer_id, base.commit_seq)`.
Otherwise the operation fails with SQLSTATE `55000` (`OBJECT_NOT_IN_PREREQUISITE_STATE`),
or falls back to a full backup when `BackupOptions::fallback_full` is set.

## Stream framing (all integers little-endian)

### Backup header (`.pgbak`, 64 bytes)
| off | len | field |
|---|---|---|
| 0 | 8 | magic `PGABAK\0\0` |
| 8 | 4 | format_version = 1 |
| 12 | 4 | kind (1 full, 2 incremental) |
| 16 | 8 | base_page_count (0 for full) |
| 24 | 8 | target_page_count |
| 32 | 8 | base_commit_seq (0 for full) |
| 40 | 8 | page_generation |
| 48 | 4 | page_size |
| 52 | 4 | flags = 0 |
| 56 | 4 | reserved = 0 |
| 60 | 4 | crc32c(bytes[0..60]) |

### Archive header (`.pgarc`, 64 bytes)
| off | len | field |
|---|---|---|
| 0 | 8 | magic `PGARC\0\0\0` |
| 8 | 4 | format_version = 1 |
| 12 | 4 | flags = 0 |
| 16 | 8 | from_commit_seq |
| 24 | 8 | to_commit_seq |
| 32 | 8 | from_page_count |
| 40 | 8 | to_page_count |
| 48 | 8 | page_generation |
| 56 | 4 | page_size |
| 60 | 4 | crc32c(bytes[0..60]) |

### Payload sections (shared)
1. Metadata block: `meta_len u32 | meta_json[meta_len] | crc32c(meta_json) u32`.
2. Superblock slot: `slot[4096] | crc32c(slot) u32`.
3. Page stream: repeated `tag u8`:
   - `1`: `page_id u64 | raw_page[page_size] | crc32c(page_id_le || raw_page) u32`
   - `0`: `record_count u64 | crc32c(running_crc || record_count_le) u32`, followed immediately by EOF.

Full backups emit every non-free page in `1..=page_count` (all-zero holes and
`PageKind::FreeList` are skipped). Incrementals emit `(base_page_count + 1)..=page_count`.
Because page IDs are never reused, pages revived by `branch reset` remain present in
the earlier backup and are not missed.

## Restore & PITR

`restore_from_backups` validates the full backup, optional incremental chain, and
optional `.pgarc` segments sorted by `(from_commit_seq, to_commit_seq)` up to an
optional `RecoveryTarget` (`Lsn`, `TimestampUnixMs`, or `CommitSeq`). All pages and
headers are checksum- and lineage-verified into a temporary file, verified via
`doctor::verify::verify_file`, and atomically renamed into place.

## Archive tool refusal

`check_archive_command` refuses known PostgreSQL physical backup/archive tools
(`pgbackrest`, `wal-g`, `wal-e`, `barman`, `barman-wal-archive`, `pg_basebackup`,
`pg_receivewal`, `pg_receivexlog`, `pg_archivecleanup`, `pg_rewind`, `pg_probackup`,
`pghoard`, `repmgr`, `patroni`) with `PgError::unimplemented("ARC-01", ...)`
(SQLSTATE `0A000`).

## Reclaim coordination hook

`start_backup`, `stop_backup`, and `is_backup_active` provide the in-process active
backup registry used to pause space reclamation during live backups (`pg_backup_start` /
`pg_backup_stop`).
