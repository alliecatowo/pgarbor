# Amendment: `storage-micro-wal-v2-ring`

Amends:
- `contracts/amendments/storage-micro-wal.md`
- `contracts/amendments/core-micro-wal-integration.md`
- `contracts/crates/pgarbor-storage.md`

Status: Active (Wave 49 seam prep).

## 1. Motivation
Under `fsync=on, synchronous_commit=on` on Apple APFS, `PGAWAL01` removes the pre-superblock `F_BARRIERFSYNC` (`+6.8%`: `261.4` vs `244.8 TPS`), yet still pays unaligned file-extend metadata updates and `open(.tmp) -> write -> sync_data -> rename -> reopen -> sync_dir` on every 16 MiB checkpoint reset. `PGAWAL02` replaces that with a pre-allocated, 4 KiB-aligned ring buffer with zero-rename checkpoint header advancement, leader/follower WAL group commit, and explicit `wal_sync_method` control.

## 2. `PGAWAL02` File Layout (Little-Endian, `WAL_ALIGN = 4096`)
- Offset `0x0000..0x0FFF`: Header Slot A (zero-padded after byte 96).
- Offset `0x1000..0x1FFF`: Header Slot B (zero-padded after byte 96).
- Offset `0x2000..8192 + ring_capacity`: Ring Region (`ring_capacity % 4096 == 0`, min `16 MiB`, default `64 MiB`).

### Header Slot (`WAL_V2_HEADER_LEN = 96`)
| Offset | Len | Field |
|---|---|---|
| 0 | 8 | `magic = b"PGAWAL02"` |
| 8 | 4 | `version = 2` (`u32`) |
| 12 | 4 | `flags = 0` (unknown bits rejected) |
| 16 | 16 | `db_uuid` |
| 32 | 4 | `page_size` (power of two, `4096..=65536`) |
| 36 | 4 | `reserved = 0` |
| 40 | 8 | `ring_capacity` |
| 48 | 8 | `wal_epoch` (strictly monotonic across header updates and wraps) |
| 56 | 8 | `base_commit_seq` |
| 64 | 8 | `base_page_generation` |
| 72 | 8 | `head_offset` (4 KiB-aligned in `0..ring_capacity`) |
| 80 | 8 | `tail_offset` (4 KiB-aligned in `0..ring_capacity`) |
| 88 | 4 | `header_crc32c = crc32c(bytes[0..88])` |
| 92 | 4 | `reserved2 = 0` |

Slot election picks the CRC-valid slot with the highest `wal_epoch`; both invalid, or equal `wal_epoch` with differing bytes, fails corrupt (`XX001`).

### Frame Layout (`PGW2`, 4 KiB-aligned start and `padded_len`)
| Offset | Len | Field |
|---|---|---|
| 0 | 4 | `frame_magic = b"PGW2"` |
| 4 | 4 | `frame_kind`: `1` (`Commit`) or `2` (`WrapPad`) |
| 8 | 8 | `wal_epoch` (must match active epoch) |
| 16 | 8 | `commit_seq` (strictly monotonic) |
| 24 | 8 | `directory_root` (`PageId`) |
| 32 | 8 | `page_count` |
| 40 | 8 | `feature_flags` |
| 48 | 4 | `entry_count` |
| 52 | 4 | `reserved = 0` |
| 56 | 8 | `payload_len = entry_count * (8 + page_size)` |
| 64 | 8 | `padded_len = align_up_4k(72 + payload_len + 4)` |
| 72 | N | `entry_count * [page_id: u64 LE, page_image: page_size]` |
| 72+N | 4 | `frame_crc32c = crc32c(bytes[0..72+N])` |
| ... | pad | zero-fill to `padded_len` |

## 3. Wrap-Epoch Invariants & Zero-Rename Checkpoint
- No frame wraps mid-frame. When `padded_len > ring_capacity - write_cursor`, append a 4 KiB `WrapPad` frame at `write_cursor` stamped with current `wal_epoch`, reset cursor to `0`, and increment `wal_epoch += 1`. Wrapping never overwrites `head_offset` (triggers synchronous checkpoint first).
- Recovery stops immediately (`truncated_tail = true`) on bad magic, CRC mismatch, `frame.wal_epoch != expected_epoch`, or non-monotonic `commit_seq`. Stale frames from prior epochs cannot replay.
- Checkpoint completion writes the inactive 4 KiB header slot with `new_epoch = wal_epoch + 1`, `base_commit_seq = sb.commit_seq`, and `head_offset = new_head`, then executes one `sync_with(method)`. No `create(.tmp)`, `rename`, `reopen`, or `sync_dir` occurs.

## 4. `PGAWAL01` → `PGAWAL02` Upgrade
- `wal::read_valid_frames` dispatches on magic (`b"PGAWAL01"` vs `b"PGAWAL02"`).
- Writable open encountering `PGAWAL01` checkpoints all valid v1 frames into the container, unlinks the v1 sidecar, and (when `micro_wal = true`) creates a pre-allocated `PGAWAL02` ring once.

## 5. Lock Order & Leader/Follower `WalGroupCommit`
Extended lock order:
`SequenceStore.entries -> writer -> slot_sync -> wal_group_mu -> wal -> write_mu -> {in_flight, deferred} -> {meta, state}`.

`WalGroupCommit` drains up to 64 frames / 16 MiB into one contiguous buffer, issues 1 `write_all_at` (2 if wrapping) + 1 `sync_with(method)`, publishes `wal_durable_seq: AtomicU64`, and poisons both `wal` and container (`58030`) on any write or sync failure.

## 6. `wal_sync_method` & Encryption
- Valid enum values: `fsync`, `fdatasync`, `open_sync`, `open_datasync`, `fsync_writethrough`.
- Default `boot_val` remains `"fdatasync"` (matching Linux PG 18.7 oracle `pg_settings`). On Apple targets, Rust `sync_data`/`F_FULLFSYNC` keeps full power-loss durability by default and `fsync_writethrough` explicitly requests `fcntl(F_FULLFSYNC)`.
- `STORAGE-WAL-ENC` remains `0A000` for `PGAWAL02` on `EncryptedVfs`.
