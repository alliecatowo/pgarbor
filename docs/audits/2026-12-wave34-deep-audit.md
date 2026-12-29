# PGArbor Wave 34 Deep Audit (5 Parallel Auditors)

- **Baseline audited:** `/Users/allie/Develop/pgarbor/.claude/worktrees/parity-int` (`HEAD 4e8c1225f`, Wave 33)
- **Date:** 2026-12-28
- **Summary counts:** **25 verified P0 findings** (12 Core/Storage/Repl + 3 Types/Catalog/Extensions + 5 Plan/Exec/C-Host + 5 Wire/CLI/MCP/VSCode) plus **~90 P1/P2/P3 findings**, complete `mise.toml` overhaul blueprint, and complete `scripts/check_code_health.py` ratchet design.

---

## Audit 1 — Core, Storage, Branches, Fault & Replication

_Subagent conversation: `d5e7bd6b-4ac8-4a0b-899e-064c6dc2915a`_

# Deep Audit Report 1 — Storage, Branches, Core, Fault, Replication & Crash Safety
**Scope**: `pgarbor-common`, `pgarbor-storage`, `pgarbor-fault`, `pgarbor-branches`, `pgarbor-core`, `pgarbor-repl` (75,688 LOC)
**Verified at**: `/Users/allie/Develop/pgarbor/.claude/worktrees/parity-int` (`HEAD 4e8c1225f`, read-only audit)

---

## P0 — Critical Bugs, Data Corruption, Security & Deadlocks

### 1. `[P0][security][bug]` Catastrophic ChaCha20 Nonce Reuse (Two-Time Pad) on Compaction, Spill-Abort, Rollback & Crash Recovery
- **Location**: `crates/pgarbor-storage/src/io/encrypted.rs:443-466` + `crates/pgarbor-storage/src/gc/compact.rs:65-73` + `crates/pgarbor-storage/src/container/write.rs:193`
- **Issue**: `derive_file_keys` derives `enc_key` solely from `(master_key, db_uuid)`, and `derive_page_nonce(db_uuid, page_id)` (`encrypted.rs:443-451`) is a deterministic hash of `(db_uuid, page_id)`. `compact()` (`gc/compact.rs:67`) preserves `db_uuid` and rewrites all live pages into `PageId(1..=M)`, encrypting completely different plaintexts with the **exact same ChaCha20 `(enc_key, nonce)`** (`C1 XOR C2 = P1 XOR P2`, completely breaking confidentiality). The same nonce reuse also occurs whenever `WriteTxn::spill()` (`write.rs:193`) aborts/rolls back or crashes before superblock commit and the next transaction allocates the same `PageId`.
- **Fix**: Generate a fresh CSPRNG nonce per physical page write (12-byte ChaCha20 or 24-byte XChaCha20), store `nonce || ciphertext || tag` per physical page block, and include `nonce` in `compute_page_tag`.

### 2. `[P0][bug]` `reflink_detach` + `reidentify` Destroys Encrypted Databases & Silently Corrupts Databases with Deferred Commits
- **Location**: `crates/pgarbor-branches/src/detach.rs:146-176, 204-211` + `crates/pgarbor-storage/src/container/recovery.rs:273-290`
- **Issue**:
  1. `reflink_detach` never checks `container.vfs().is_encrypted()`. It reflinks raw ciphertext pages MAC'd with `old_uuid`, then `finish_clone` (`detach.rs:209`) calls `reidentify_file` -> `recovery::reidentify`, overwriting `sb.db_uuid = new_uuid`. Opening the clone (`detach.rs:211`) immediately fails HMAC authentication on every page (`AuthenticationFailed`), and `DetachStrategy::Auto` aborts instead of falling back to `export_branch`.
  2. `reflink_detach` takes `container.begin_write()` as a barrier (`detach.rs:171-174`) but **never calls `container.flush_durable()?`**. With `synchronous_commit = off`, `snap` resolves `rec.data_root` from in-memory deferred commits while `reflink::clone_file` clones stale on-disk bytes; `prune_to_branch` then publishes dangling/out-of-range `PageId`s in the clone.
- **Fix**: In `reflink_detach`, return `Ok(Err("reflink cloning is unsupported on encrypted databases"))` when `container.vfs().is_encrypted()` (enabling `Auto` fallback); fail closed in `recovery::reidentify` if `FEATURE_ENCRYPTED_PAGES` is set; call `container.flush_durable()?` before cloning (and ensure no deferred commits exist when cloning).

### 3. `[P0][bug][security]` Backup (`backup.rs`) and Streaming Replication (`primary.rs`/`standby.rs`) Break on Deferred Commits AND Leak Plaintext / Corrupt Encrypted Containers
- **Location**: `crates/pgarbor-storage/src/backup.rs:1200-1215, 1340-1365, 1731-1938` + `crates/pgarbor-repl/src/primary.rs:514-525` + `crates/pgarbor-repl/src/standby.rs:777-805` + `crates/pgarbor-storage/src/pager/pager.rs:519-532`
- **Issue**:
  1. `write_page_tail` (`backup.rs:1202`) calls `snap.pager().file().read_exact_at(...)` directly and `serve_standby_stream` (`primary.rs:515, 524`) calls `pager.read_raw(...)`. **Both bypass `Pager::deferred` and `Pager::in_flight`**. When `synchronous_commit = off` commits exist, backup/replication either fails with `UnexpectedEof` / `page is all zeroes` or ships stale/unflushed pages under a newer superblock (and streams unsynced commits to a standby -> split-brain if primary crashes).
  2. On `EncryptedVfs`, `snap.pager().file()` is `EncryptedFile`, so both `write_page_tail` and `pager.read_raw` decrypt and write **plaintext** pages into `.pgbak`/`.pgarc`/TCP stream alongside a superblock that still has `FEATURE_ENCRYPTED_PAGES` set! Moreover, `atomic_write_file` (`backup.rs:1340-1348`) cannot write `.pgbak` through `EncryptedVfs` (unaligned writes `>= 8192` error with `UnalignedAccess`), `restore_from_backups` shares one `vfs` for `.pgbak` and `.pga` and never calls `set_crypto_identity` on `out_file`, and `StandbyNode` hardcodes `OsVfs` (writing plaintext with `FEATURE_ENCRYPTED_PAGES` set).
- **Fix**: Flush durable before backup/streaming (or stream only up to `durable_sb`), and either explicitly support encrypted streams/backups (separate VFS for archive vs DB + re-encryption with proper identity) or fail closed with `PgError::unimplemented` (`0A000`) when `FEATURE_ENCRYPTED_PAGES` is set.

### 4. `[P0][bug]` Triple Split-Brain History Formats: `Mhist:` and `Mrepl_h:` Hold Untraced/Unremapped `PageId`s -> Corruption on `compact()` & `reclaim_punch()`
- **Location**:
  - Format 1 (canonical, traced by `BranchRootResolver`): `H<branch_id><seq_BE>` in `crates/pgarbor-branches/src/history.rs:36-74`, `directory.rs:288-460`, `resolver.rs:46, 70`.
  - Format 2 (UNTRACED): `Mhist:<branch_uuid>` JSON `Vec<HistoryPoint>` in `crates/pgarbor-branches/src/manager.rs:34, 276-289, 707-925` (holds raw `data_root: PageId` and `extra_databases: Vec<(Oid, PageId)>`).
  - Format 3 (UNTRACED): `Mrepl_h:<seq_BE>` in `crates/pgarbor-repl/src/lib.rs:42`, `meta.rs:115, 265-295`, `standby.rs:956-965` (holds raw `data_root`, `directory_root`, `extra_databases`).
  - Related leaks: `crates/pgarbor-branches/src/ops.rs:212-222` (`delete` with `!retain`), `ops.rs:262-286` (`purge_deleted`), `manager.rs:665-670` never remove `H<branch_id>*` or `Mhist:<id>` entries; `crates/pgarbor-branches/src/keys.rs:50-65` classifies `H` keys as `DirKey::Unknown`.
- **Issue**: `BranchRootResolver` ONLY traces/remaps `H` keys. After `compact()`, `Mhist:*` and `Mrepl_h:*` contain stale/wrong `PageId`s; `BranchManager::create_at` / `reset_at` (`manager.rs:800-865`, which also have a TOCTOU by resolving outside `self.write`) point branches at wrong/corrupt trees. `reclaim_punch()` also hole-punches pages still referenced by `Mhist:*` and `Mrepl_h:*`. Deleted/purged branches leak all `H` history pages forever.
- **Fix**: Delete `Mhist:` and `Mrepl_h:`; unify all history on `H<branch_id><seq_BE>`; update `keys::classify`, `manager.rs`, `pgarbor-repl`, `ops::delete` (`!retain`), and `ops::purge_deleted` to use/clean `H` keys; resolve inside `self.write` in `manager.rs`.

### 5. `[P0][bug]` `PREPARE TRANSACTION` Silently Drops `overlay.range_deletes` and `txn.features`
- **Location**: `crates/pgarbor-core/src/twophase.rs:193, 437-446` vs `crates/pgarbor-core/src/commit.rs:344` + `crates/pgarbor-core/src/overlay.rs:342-356`
- **Issue**: `prepare_two_phase` serializes only `self.overlay.committed_entries()` (which flattens `sorted_runs` and `map`, but **drops `range_deletes`** used by `TRUNCATE`/`DROP TABLE`/range deletes) and drops `self.features` (e.g. `FEATURE_LONG_KEYS`). On `COMMIT PREPARED`, catalog changes commit while data range deletions vanish and required superblock feature flags are omitted.
- **Fix**: Serialize `range_deletes` and `features` in `twophase::Record` and apply them in `commit_prepared` (or reject `PREPARE TRANSACTION` when `range_deletes` is non-empty).

### 6. `[P0][bug]` `LockManager::wait_for_transaction` Race Causes Permanent Deadlock & Permanent Lock Leak
- **Location**: `crates/pgarbor-core/src/locks/manager.rs:1355-1370` + `crates/pgarbor-core/src/txn.rs:1864-1867, 1887, 1893`
- **Issue**: Waiter locks `shards[s]`, calls `holder.running_transaction()` (which acquires and drops `holder.running`), observes `Some(txn)`. Concurrently, holder executes `stop_running()` (`txn.rs:1887`) then `release_txn()` (`txn.rs:1893`), reads `fp.held_shards[holder]` (bit `s` is NOT set yet!), and finishes releasing all locks. Waiter then calls `add_grant_in`, synthesizing a `LockScope::Transaction` `Exclusive` grant for `holder` on `VirtualTransaction` **after** `release_txn` already returned. Waiter hangs forever, and the orphaned `Transaction`-scope grant leaks permanently (even `release_session` only clears `LockScope::Session`).
- **Fix**: Re-check `holder.running_transaction() == Some(txn)` **after** `add_grant_in` + `mark_held_shard` while still holding `shards[s]`; if `holder` already ended, immediately `release_one_in` the synthesized grant and return `Ok(())`.

### 7. `[P0][bug]` `GroupCommit` Unwind/Panic Permanently Deadlocks All Follower Threads
- **Location**: `crates/pgarbor-core/src/group_commit.rs:1244-1263, 1380-1388`
- **Issue**: `drain_queue` / `drain_queue_requests` already call `slot.take_request()` (leaving `SlotState::Queued(None)`), AND line 1384 executes `std::mem::take(&mut guard.followers)` **before** `execute_batch`. In `LeaderGuard::drop` (`group_commit.rs:1249-1261`), `if let Some(req) = slot_req.take()` is always `None` AND `guard.followers` is already empty during `execute_batch`. Any panic in `collect_batch` or `execute_batch` leaves all follower threads deadlocked forever in `slot.cv.wait()`.
- **Fix**: Keep follower slots inside `LeaderGuard` across `execute_batch` (clearing only after results are delivered), and in `LeaderGuard::drop` transition any `SlotState::Queued(_)` (even with `None`) to `SlotState::Finished(Err(...))` and `notify_one()`.

### 8. `[P0][bug]` `Engine::branch_head` `has_history_reclaim` Fast Path Leaves Pre-Existing Snapshots Unpinned -> `reclaim_punch` Zeroes Live Pages
- **Location**: `crates/pgarbor-core/src/engine.rs:856-880, 1181, 1317`
- **Issue**: Readers opening a `BranchHead` before `has_history_reclaim` flips to `true` get `pin: None`. When a later history/reclaim operation enables `has_history_reclaim = true` and runs `reclaim_mark` -> `reclaim_punch`, those already-open long-running snapshots are invisible to `ReclaimCoordinator` and their pages are hole-punched out from under them (`XX001: page is all zeroes`).
- **Fix**: Check `container.pins().oldest_commit()` in `reclaim_mark` / `reclaim_punch` (refusing to punch pages visible to any pre-activation `Container` pin) or record `ReclaimCoordinator` pins unconditionally.

### 9. `[P0][bug]` `StandbyNode` Hole-Punches Pages Used by Active Read Queries & Ignores `FEATURE_HISTORY_RECLAIM`
- **Location**: `crates/pgarbor-repl/src/standby.rs:329-338, 423-427` + `crates/pgarbor-repl/src/reclaim.rs:42-69, 138-204`
- **Issue**: `StandbyReadServer::pinned_dir_root()` (`standby.rs:329-338`) returns only the *newest* swapped `Database` root, ignoring in-flight connections still reading pre-`swap_db` `Arc<Shared>` snapshots -> `StandbyReclaimer::run_pass` punches live pages out from under active readers. It also never checks `FEATURE_HISTORY_RECLAIM`, opens the container without any file lock, and fails on a single torn superblock slot (`reclaim.rs:42-69`) instead of delegating to `choose_slot`.
- **Fix**: Track active reader snapshot roots (or pin through `ReclaimCoordinator`), enforce `FEATURE_HISTORY_RECLAIM`, use `pgarbor_storage::format::choose_slot`, and coordinate with the standby writer lock.

### 10. `[P0][security][bug]` `ReplicationServer` Has Zero Auth/TLS, Allows Full-DB Exfiltration & Sync-Ack Spoofing, AND Permanently Stops Accepting Standbys After 32 Cumulative Connections
- **Location**: `crates/pgarbor-repl/src/primary.rs:64-73, 195-220, 379-566`
- **Issue**:
  1. Zero authentication or TLS: any host reaching `ReplicationServer` can send `Hello(has_state: false)` to download the entire DB, or spoof `Ack` frames for any `standby_id` to forge `SyncReplMode::Sync` quorum.
  2. `t_workers` (`primary.rs:197-220`) pushes every accepted connection's `JoinHandle` and **never prunes finished threads** (`is_finished()`). After `max_standbys` (default 32) total historical connections/reconnects, `t_workers.len() >= max_standbys` stays permanently true and all future standbys are silently dropped forever.
- **Fix**: Add auth/TLS (and bind `Ack` identity to authenticated connection), and prune finished handles (`t_workers.retain(|h| !h.is_finished())`) or track active workers with an `AtomicUsize` + RAII drop guard.

### 11. `[P0][bug]` `SsiTracker::read_replaced` Missing `scope` Filter -> False-Negative SSI Serialization Anomalies Across Branches/Databases
- **Location**: `crates/pgarbor-core/src/ssi.rs:425-445`
- **Issue**: `read_replaced` suppresses a point-read conflict if any committed txn `x` wrote the same raw key bytes after `reader.snap_seq`, **without checking `x.scope == reader.scope`**. A commit on branch B (or another database) with identical `(relid, rowid)` bytes silently suppresses a real rw-antidependency on branch A, breaking Serializable isolation.
- **Fix**: Add `&& x.scope == reader.scope` to the predicate at `ssi.rs:433`.

### 12. `[P0][bug]` `Engine::flush_logical_committed` Race with Group Commit Silently Drops Committed Logical Replication Transactions
- **Location**: `crates/pgarbor-core/src/engine.rs:562, 688-694, 711-718` + `crates/pgarbor-core/src/logical_changes.rs:593-605`
- **Issue**: `flush_logical_committed` runs outside the writer lock on committing threads, reads `self.container.commit_seq()`, and calls `if self.logical_change_log.append(record).is_ok()`, **silently discarding `Err("logical change log out of order")`**. Concurrent commits finishing out of order drop committed CDC transactions silently (or mis-tag older xids with newer `commit_seq`). Also `engine.rs:688-694` only checks `!still_active` on `sessions`, ignoring `self.prepared`, which can prematurely emit uncommitted `PREPARE TRANSACTION` changes.
- **Fix**: Assign `commit_seq` and enqueue into `LogicalChangeLog` in strict commit order (never silently swallow `append` errors), and exclude prepared transactions until `COMMIT PREPARED`.

---

## P1 — High-Severity Bugs, Races & Unwired Subsystems

### 13. `[P1][bug]` `StandbyNode` Reclaim Loop Clamps `reclaim_interval` to 200ms -> 5 Full-DB Traces/Sec Forever
- **Location**: `crates/pgarbor-repl/src/standby.rs:417-436`
- **Issue**: `std::thread::sleep(r_interval.min(Duration::from_millis(200)))` immediately runs `run_pass(...)` on every wakeup, completely ignoring `reclaim_interval` (default 60s) and hammering CPU/disk with 5 full-DB reachability traces per second.
- **Fix**: Track `next_run = Instant::now() + r_interval` and sleep in <=200ms slices until `Instant::now() >= next_run` before running `run_pass`.

### 14. `[P1][bug]` `ReplicatedServer` Silently Ignores `SyncReplMode::Sync` (Never Calls `wait_for_sync_ack`)
- **Location**: `crates/pgarbor-repl/src/primary.rs:312-322`
- **Issue**: `ReplicatedServer::start` wires `on_commit` to `hub.notify_primary_commit(seq)` only and never calls `hub.wait_for_sync_ack(...)`, making `SyncReplMode::Sync` a silent no-op for SQL server commits.
- **Fix**: Call `hub.wait_for_sync_ack(seq)` on the commit path (before acknowledging commit to client) when `mode == SyncReplMode::Sync`, returning an error on timeout/shutdown.

### 15. `[P1][bug]` `StandbyNode` Ignores `CommitBatchMsg.pages_sent`, Unbounded `pending_pages` / `history` OOM, & Thread/Connection Leaks on Drop/Shutdown
- **Location**: `crates/pgarbor-repl/src/standby.rs:344-354, 583-587, 738, 742-835` + `crates/pgarbor-repl/src/primary.rs:296-301`
- **Issue**:
  - `batch.pages_sent` is parsed and ignored (missing `PageData` frames go undetected until later reads fail with corruption).
  - `pending_pages` has no bound (remote peer can OOM standby with arbitrary `PageData` frames), and `StandbyShared.history` grows unboundedly in RAM.
  - `StandbyNode::drop` and `ReplicationServer::drop` do not join worker threads or stop `StandbyReadServer`; `StandbyReadServer::shutdown` (`standby.rs:344-354`) only shuts down `self.current`, leaking connections on older pre-`swap_db` databases.
- **Fix**: Verify received page count == `batch.pages_sent`, cap `pending_pages` & `history`, join threads in `Drop`, and track all live `StandbyReadServer` DB instances for shutdown.

### 16. `[P1][bug]` `Engine::compact` Leaves `Mbackup_identity` & `Mpage_generation` Stale (and Swallows `Mfile_identity` Write Errors)
- **Location**: `crates/pgarbor-core/src/engine.rs:1138-1151`
- **Issue**: Three independent `page_generation` directory keys exist across the workspace (`Mfile_identity`, `Mbackup_identity`, `Mpage_generation`). `Engine::compact` only increments `Mfile_identity` (discarding write errors via `let _ = ...`), leaving `Mbackup_identity` and `Mpage_generation` unchanged. Incremental backups and replication can miss a compaction boundary if `page_count` regrows.
- **Fix**: Consolidate onto one canonical `Mfile_identity` key (or update all three atomically inside the compaction transaction) and propagate write errors.

### 17. `[P1][bug]` `LogicalSlotManager::create_slot_with_snapshot` Consistent-Point Race Drops CDC Commits & Ignores Prepared Writers
- **Location**: `crates/pgarbor-core/src/logical_slots.rs:212-223, 373-381`
- **Issue**: `txn.begin_statement()?` exports snapshot `S1`, then line 377 calls `engine.branch_head(...)` capturing a second snapshot `S2 >= S1`. Commits in `(S1, S2]` are neither in the exported snapshot nor streamed after `consistent_point_lsn` -> silent CDC loss. Also `inflight_writers` (`logical_slots.rs:212`) ignores `engine.prepared`.
- **Fix**: Derive `consistent_point_lsn` from the exact snapshot `S1` exported by `txn`, and include prepared transactions in `inflight_writers`.

### 18. `[P1][bug]` Sequence Cache Rollback & Crash-Durability Bugs
- **Location**: `crates/pgarbor-core/src/sequence/store.rs:527-542` + `crates/pgarbor-core/src/txn.rs:1847-1860` + `crates/pgarbor-core/src/group_commit.rs:855-865`
- **Issue**:
  1. `ALTER SEQUENCE s RESTART WITH 100; SELECT nextval('s'); ROLLBACK; SELECT nextval('s');` with `CACHE > 1`: `advance()` populates `session.sequences.cached` from the uncommitted overlay, and `Txn::rollback` (`txn.rs:1847-1860`) never clears `session.sequences.cached` -> subsequent `nextval()` returns values from the **aborted** `RESTART`.
  2. If txn 1 populates `session.sequences.cached` with `pending_persist = Some(...)` and rolls back, txn 2 pops from `session.sequences.cached` (`store.rs:527-535`) without setting `s.pending_txn = Some(txn2.id)`, so committing txn 2 skips persisting `pending_persist` -> duplicate sequence values after crash.
  3. In `group_commit.rs:855-865`, if pending sequence flush fails, only `only_pending` members get `Err` while normal writers in the same `(branch, db)` still commit without durable sequence ceilings.
- **Fix**: Clear session cache entries whose sequence was modified in an aborting txn, mark `pending_txn` whenever a txn consumes a cached value backed by `pending_persist`, and fail all batch members depending on a failed sequence flush.

### 19. `[P1][bug]` `reclaim_punch` Checks In-Memory Superblock Instead of Durable Superblock, Ignores `is_poisoned()`, & `probe_punch_hole` Races / Breaks on Encrypted `ps > 8192`
- **Location**: `crates/pgarbor-storage/src/gc/reclaim.rs:462-477, 725-770`
- **Issue**: `reclaim_punch` checks `snap.superblock().feature_flags` (which can be an unsynced `commit_deferred()` superblock whose `FEATURE_HISTORY_RECLAIM` bit is not yet durable on disk -> crash leaves zeroed pages unreadable by older durable superblock). It also never calls `inner.check_writable()` / `is_poisoned()`. `probe_punch_hole` uses an unlocked static `.punch-probe-tmp` file (also never cleaned by `recovery.rs`) and writes unencrypted/wrong-sized probes that fail on `EncryptedVfs` when `ps > 8192`.
- **Fix**: Check `durable_sb.feature_flags` (or `flush_durable()` before punching), check `is_poisoned()`, use unique/locked probe temp files, and fix probe sizing/VFS handling for `EncryptedVfs`.

### 20. `[P1][bug]` `verify_tree` Skips Level/Bound Checks on Shared Subtrees, `verify_file` Aborts on Corrupt Encrypted Files, & `verify_container` Reports Stale Slots
- **Location**: `crates/pgarbor-storage/src/doctor/verify.rs:137-143, 152-182, 413-419`
- **Issue**:
  1. `seen_global.contains(id)` returns early before checking `expect_level` or `(lo, hi)` key bounds when a page is shared across trees (e.g. corrupt directory pointing a tree at a wrong-level or out-of-bounds subtree).
  2. `verify_file` calls `file.len()` (`verify.rs:414`) before `choose_slot`; on a corrupt `EncryptedVfs` file, `EncryptedFile::len()` (`encrypted.rs:929`) calls `ensure_meta(true)` and errors with `IO_ERROR` instead of producing a `DoctorReport`.
  3. `verify_container` copies `c.recovery_report().slots` (stale from open time) instead of reading current on-disk superblock slots.
- **Fix**: Record/validate `(level, min_key, max_key)` per `PageId` in `seen_global`, handle `EncryptedFile::len()` errors inside `verify_file` as report issues, and read current slots in `verify_container`.

### 21. `[P1][bug]` Low-Level I/O & Entropy Edge-Case Bugs (`EncryptedFile::write_at`, `OsFile::punch_hole`, `random_db_uuid`)
- **Location**:
  - `crates/pgarbor-storage/src/io/encrypted.rs:892-909`
  - `crates/pgarbor-storage/src/io/os.rs:188-215`
  - `crates/pgarbor-storage/src/format/superblock.rs:355`
- **Issue**:
  1. `EncryptedFile::write_at` spanning `PAGES_OFFSET` calls `ensure_meta(false)` (`encrypted.rs:894`) **before** `write_superblock_region` (`encrypted.rs:904`), failing on a brand-new file whose superblock is in `buf[..prefix_len]`.
  2. `OsFile::punch_hole` (`os.rs:188-215`) lacks an `EINTR` retry loop on `fcntl(F_PUNCHHOLE)` and `fallocate` (unlike `sync_barrier` at `os.rs:128-146`).
  3. `random_db_uuid` (`superblock.rs:355`) executes `let _ = unsafe { libc::getrandom(...) }`, silently ignoring errors, `EINTR`, or short fills (risking all-zero / weak `db_uuid`!).
- **Fix**: Derive/parse meta from `buf` when spanning `PAGES_OFFSET` on a new file; wrap `punch_hole` syscalls in an `EINTR` retry loop; check `getrandom` return value in a loop and fall back/error on failure.

### 22. `[P1][bug]` Corrupt-Input OOM / Infinite-Loop / 32-bit Truncation Panics
- **Location**:
  - `crates/pgarbor-storage/src/gc/trace.rs:64, 259-260`
  - `crates/pgarbor-storage/src/btree/overflow.rs:159-207`
  - `crates/pgarbor-core/src/twophase.rs:488`
- **Issue**:
  1. `trace.rs`: `page_count as usize` truncates on 32-bit/`wasm32` (leading to OOB slice panic), and `vec![OWNER_NONE; n + 1]` allocates `8 * page_count` unconditionally on a corrupt superblock.
  2. `overflow.rs`: a cyclic overflow chain with `len = u32::MAX` amplifies a single 4KB page into a 4 GiB `Vec<u8>` OOM in `read_overflow` (no cycle detection / visited check or page-count bound).
  3. `twophase.rs:488`: `for slot in mark.first..=mark.last` has no upper-bound validation on deserialized `mark`, allowing a corrupt prepared record (`0..=u64::MAX`) to hang/OOM forever.
- **Fix**: Use `usize::try_from` + cap `page_count` against actual file length in `trace.rs`; detect cycles / bound chunks <= `page_count` in `overflow.rs`; bound/validate `mark.first <= mark.last` and avoid slot-by-slot loops in `twophase.rs`.

### 23. `[P1][half-formed]` Four Major Production Subsystems Completely Unwired (0 Production Callers, Tested Only in Unit/IT Tests)
Verified via workspace-wide caller audit across `crates/**`:
1. **`DiskReserve` & `WritePurpose`** (`crates/pgarbor-storage/src/gc/reclaim.rs:104-152`): 0 production callers; disk-space reserve policy is never enforced on writes.
2. **`start_backup` / `stop_backup` / `is_backup_active`** (`crates/pgarbor-storage/src/backup.rs:563-586`): 0 production callers; `gc/reclaim.rs` never checks `is_backup_active()` (live backups are not protected from hole punching!).
3. **`DeferredDurability`, `PendingSuperblock`, `CommitSyncPlan`, `DurabilityStats`, `validate_wal_sync_method`, `reject_wal_sync_method_weakening`** (`crates/pgarbor-core/src/durability.rs:94-280`): 0 production callers (`Container` uses its own `DurabilityMeta` instead). Also has a short-write bug at `durability.rs:265` (`file.write_at` instead of `file.write_all_at`).
4. **Logical Slot Persistence, Retention, Branch Invalidation & Writer Wakeups** (`crates/pgarbor-core/src/logical_slots.rs:263, 634, 668, 692, 779, 793` & `crates/pgarbor-core/src/logical_changes.rs:672, 775, 782`): `encode_slots`, `decode_slots`, `persist_commit_record`, `load_commit_records`, `enforce_max_slot_wal_keep_size`, `invalidate_branch`, `check_branch_generation`, `truncate_before`, and `notify_writer_finished` ALL have **0 production callers**. Consequences:
   - Logical slots & change logs are strictly in-memory (lost on restart).
   - `LogicalChangeLog` is **never truncated** (unbounded RAM leak in long-running servers with slots!).
   - `Engine::delete_branch` (`engine.rs:1054`), `reset_branch` (`engine.rs:1071`), and `purge_deleted` (`engine.rs:1132`) never call `logical_slots.invalidate_branch`.
   - `wait_for_inflight_writers` always falls back to 5ms polling because `notify_writer_finished` is never called.
- **Fix**: Either wire each subsystem into `Engine` / `Container` / `reclaim` / `backup` with end-to-end tests, or delete dead scaffolding (`durability.rs` duplicate) so callers aren't misled by fake safety guarantees.

### 24. `[P1][bug]` `Engine::drop` & `Container::drop` Do Not Flush Deferred Commits or Sequences
- **Location**: `crates/pgarbor-core/src/engine.rs:339-343` + `crates/pgarbor-storage/src/container/handle.rs:467-471`
- **Issue**: Dropping an `Engine` without calling `close()` stops the checkpointer thread without calling `flush_durable()` or flushing pending sequence state, causing silent data loss on clean embedded shutdown.
- **Fix**: Best-effort `let _ = self.flush_all_sequences(); let _ = self.container.flush_durable();` in `Engine::drop` (and `flush_durable()` in `Container::drop` when writable and not poisoned).

### 25. `[P1][bug]` `CountingAllocator` (`GlobalAlloc`) Counts Failed Allocs & Calls `thread_local!` Inside `GlobalAlloc`
- **Location**: `crates/pgarbor-common/src/memcount.rs:41-68` (installed globally in `crates/pgarbor-cli/src/main.rs:6`)
- **Issue**: Mutates `LIVE`/`PEAK` **before** calling `System.alloc`/`System.realloc` (counting OOM failures as live bytes), casts `usize as i64` without bounds checks, and invokes `LIVE.try_with` inside `GlobalAlloc` (re-entrancy hazard if TLS init allocates on any platform).
- **Fix**: Call `System.alloc`/`System.realloc` first, only update counters when returned pointer is non-null, and avoid `thread_local!` (or guard re-entrancy with an atomic / OS TLS primitive that cannot allocate).

---

## P2 — Medium Bugs, Races, Edge Cases & Security Hygiene

### 26. `[P2][bug]` Timezone Offset Parsers Accept Negative Digits (`+-5:-1`)
- **Location**: `crates/pgarbor-branches/src/history.rs:258-266` + `crates/pgarbor-storage/src/backup.rs:796-812`
- **Issue**: `rest[0..2].parse::<i64>()` and `h.parse::<i64>()` accept leading `-` (e.g. `+-5:-1` passes `hh > 23 || mm > 59` because negative integers are `<= 23`/`<= 59`), silently corrupting parsed timestamps.
- **Fix**: Parse unsigned `u64` (or check `all(|b| b.is_ascii_digit())` before parsing) and unify both parsers into one shared utility.

### 27. `[P2][bug]` Backup/Restore Locking, Temp Cleanup & Dead State
- **Location**: `crates/pgarbor-storage/src/backup.rs:1340-1365, 1756-1759, 1948-1975` + `crates/pgarbor-storage/src/container/recovery.rs:222`
- **Issue**:
  - `restore_from_backups` drops `out_file` (releasing its exclusive lock) at `backup.rs:1948` **before** `verify_file` and `rename` (`1952-1970`), leaving a race window on `&tmp`.
  - `atomic_write_file` (`backup.rs:1340-1343`) never acquires an exclusive lock on `.backup-tmp`.
  - `recovery.rs:222` only cleans `[COMPACT_TEMP_SUFFIX, EXPORT_TEMP_SUFFIX]`, leaking crashed `.backup-tmp` and `.punch-probe-tmp` files.
  - `lineage_map` (`backup.rs:1756-1759`) is populated and never read (dead code).
- **Fix**: Keep lock or use unique temp filename (`tmp.<pid>.<rand>`), clean all temp suffixes in `recovery.rs`, remove dead `lineage_map`.

### 28. `[P2][bug]` `twophase.rs` Panic/Error State Leaks (`busy` Stuck True, Ghost Entry, Missing `refresh_has_any_pending`)
- **Location**: `crates/pgarbor-core/src/twophase.rs:305-315, 408-435` + `crates/pgarbor-core/src/commit.rs:226`
- **Issue**:
  - If `finish_prepared` panics between setting `held.busy = true` and clearing it, `held.busy` stays `true` permanently (blocking all future `COMMIT`/`ROLLBACK PREPARED` for that GID).
  - If rollback fails after `store(None)`, the in-memory ghost entry stays out of sync with disk.
  - `clear_pending` omits `refresh_has_any_pending`, leaving fast-path atomic flag stale.
- **Fix**: Use an RAII guard to reset `held.busy` on drop/unwind; maintain transactional symmetry on rollback failure; call `refresh_has_any_pending` in `clear_pending`.

### 29. `[P2][bug]` `Overlay` Savepoint / `ReadView` Edge Cases (`put_private` Leak & `forget_all`/`clear` Missing `sorted_runs`)
- **Location**: `crates/pgarbor-core/src/overlay.rs:371-375, 517-525, 527-562, 593-605`
- **Issue**:
  - `put_private(k, v)` adds `k` to `self.private`, but `rollback_to` never removes `k` from `self.private`. If the txn rolls back to a savepoint and later calls normal `put(k, v2)`, `k` is still in `self.private` and silently omitted on commit!
  - `forget_all` (`overlay.rs:517-525`) and `clear` (`overlay.rs:593-605`) preserve `self.map` keys for open `ReadView`s, but wipe `self.sorted_runs` and `self.range_deletes` without preserving them for open views.
- **Fix**: Track `private` changes in undo records (or clear `private` on normal `put`), and preserve `sorted_runs` keys in `forget_all`/`clear` when `!self.views.is_empty()`.

### 30. `[P2][bug]` `Engine::reset_branch_at` Missing `SequenceStore::flush_branch` & `Txn::drop` Missing `clear_activity()`
- **Location**: `crates/pgarbor-core/src/engine.rs:1244-1255` + `crates/pgarbor-core/src/txn.rs:1939-1947`
- **Issue**:
  - `reset_branch_at` does not flush pending sequence state before recording a recovery snapshot (unlike `reset_branch` at `engine.rs:1106`), so recovery snapshots from `reset_branch_at` lose non-flushed sequence advances.
  - `Txn::drop` (`txn.rs:1939-1947`) calls `release_all()` but omits clearing `xact_start_us`/`txn`/`backend_xid`/`wait` in session activity (unlike `Txn::rollback` at `txn.rs:1851-1857`), leaving stale `pg_stat_activity` rows if a txn is dropped without explicit `rollback()`.
- **Fix**: Flush sequences via `write_flushed` in `reset_branch_at`; clear session activity fields in `Txn::drop`.

### 31. `[P2][bug]` `stack.rs::remaining()` Returns `usize::MAX` When `stacker::remaining_stack()` Is `None`
- **Location**: `crates/pgarbor-common/src/stack.rs:107-112, 256-261`
- **Issue**: On platforms where `stacker::remaining_stack()` returns `None`, `remaining()` returns `usize::MAX`, causing `deep()` (`remaining() >= STACK_SIZE / 8 * 7`) to falsely believe it is already on a large stack and skip allocating one -> stack overflow crash on deep recursion.
- **Fix**: Return `0` (fail safe to growing stack) or track an explicit `on_deep_stack: bool` flag in `CURRENT`.

### 32. `[P2][bug]` `FaultFile` Fails to Model `sync_barrier` & `punch_hole`; `WorkOp::Compact` Missing `model.commit_started()`
- **Location**: `crates/pgarbor-fault/src/file.rs:184-205` + `crates/pgarbor-fault/src/workload.rs:459-471`
- **Issue**: `FaultFile` inherits default `sync_barrier` (`-> sync_data`, never modeling `F_BARRIERFSYNC` volatile-cache loss on crash) and default `punch_hole` (`Unsupported`, so crash-fault tests never exercise `reclaim_punch`). `WorkOp::Compact` never registers its in-flight `CommitSeq` with `self.model` before calling `c.compact(...)`, causing false model mismatches if a crash triggers right after rename.
- **Fix**: Implement `sync_barrier` (ordered barrier without clearing volatile buffer) and `punch_hole` in `FaultFile`/`DiskState`; notify `self.model` before `c.compact(...)`.

### 33. `[P2][security]` Unzeroized Cryptographic Key Intermediates in `encrypted.rs`
- **Location**: `crates/pgarbor-storage/src/io/encrypted.rs:175, 384-414, 420-440`
- **Issue**: `pbkdf2_hmac_sha256` leaves `base_inner`, `base_outer`, `mid`, `u`, `t` unzeroized on the stack; `derive_file_keys` returns raw `([u8; 32], [u8; 32])` by value rather than zeroizing wrappers.
- **Fix**: Wrap key intermediates and derived keys in `Zeroizing<[u8; 32]>` / `zeroize::Zeroize` on drop.

---

## P2/P3 — Dead Code, `#[allow(...)]` Suppressions, Copy-Paste Clusters & Monolith Bloat

### 34. `[P2][bloat]` Copy-Paste Clusters
1. **`group_commit.rs` — 4x duplicated ~100-LOC plain-overlay apply logic**: `all_plain_same_scope` (`312-452`), `coalesced_groups` (`480-646`), `plain_single` (`664-740`), `execute_single_plain_no_pending` (`987-1102`), all duplicating `commit.rs::apply_parts_with_pending`. **Fix**: Extract one parameterized `apply_plain_overlay(...)` helper.
2. **Duplicate LSN & ISO-8601 timestamp parsers with divergent validation**: `backup.rs:672-814` vs `branches/history.rs:101-285`. **Fix**: Move single canonical parser into `pgarbor-common`.
3. **Duplicate superblock slot selection**: `pgarbor-repl/src/reclaim.rs:36-69, 140-147` reimplements dual-slot selection (and breaks on torn slots) instead of calling `pgarbor_storage::format::choose_slot`. **Fix**: Delete duplicate and call `choose_slot`.

### 35. `[P2][bloat]` Oversized Monolith Files (> 1,000 LOC) & Functions (> 200 LOC)
- **21 files > 1,000 LOC** (top offenders):
  - `pgarbor-core/src/locks/manager.rs` (2,424), `pgarbor-storage/src/backup.rs` (2,393), `pgarbor-storage/src/btree/bulk.rs` (2,143), `pgarbor-storage/src/btree/node.rs` (2,131), `pgarbor-core/src/txn.rs` (2,099), `pgarbor-core/src/group_commit.rs` (2,081), `pgarbor-core/src/engine.rs` (1,755), `pgarbor-storage/src/btree/apply.rs` (1,667), `pgarbor-storage/src/io/encrypted.rs` (1,602), `pgarbor-branches/src/history.rs` (1,574), `pgarbor-core/src/overlay.rs` (1,469), `pgarbor-storage/src/btree/delete.rs` (1,438), `pgarbor-storage/src/btree/read.rs` (1,315), `pgarbor-core/src/ssi.rs` (1,195), `pgarbor-common/src/relstats.rs` (1,171), `pgarbor-branches/src/compare.rs` (1,169), `pgarbor-branches/src/record.rs` (1,110), `pgarbor-storage/src/gc/reclaim.rs` (1,098), `pgarbor-core/src/sequence/store.rs` (1,080), `pgarbor-core/src/rowmarks.rs` (1,074), `pgarbor-core/src/alloc.rs` (1,029).
- **Production functions > 200 LOC (plus near-threshold 160–199 LOC)**:
  - `crates/pgarbor-core/src/group_commit.rs:174-981` `fn execute_batch` (**808 LOC**)
  - `crates/pgarbor-storage/src/backup.rs:1690-1999` `fn restore_from_backups` (**310 LOC**)
  - Near-threshold: `pgarbor-repl/src/primary.rs:379-566` `serve_standby_stream` (188), `btree/node.rs:1073-1259` `leaf_apply_ops_raw` (187), `btree/apply.rs:169-345` `merge_leaf_streaming` (177), `relstats.rs:656-832` `finish` (177), `gc/reclaim.rs:635-804` `reclaim_punch` (170), `btree/read.rs:280-440` `visit_range_rec` (161).
- **Fix**: Split `execute_batch` by phase (fast-path dispatcher, coalescer, plain-apply helper, conflict-retry loop) and split `backup.rs` into `manifest.rs`, `archive.rs`, `restore.rs`, `pitr.rs`.

### 36. `[P3][dead-code]` 49 Production `#[allow(...)]` Suppressions (Mostly Stale Lease Artifacts)
- **17 stale `#[allow(unused_variables)]`**: `doctor/space.rs:21,65`, `doctor/verify.rs:57,95,136,152`, `gc/trace.rs:158,182,232`, `fault/workload.rs:100,367,430`, `branches/ops.rs:54,96,161,191,228,261,291,306`.
- **14 stale `#[allow(unused_imports)]`**: `container/recovery.rs:7,9,11,13,15`, `container/write.rs:39,42`, `btree/bulk.rs:2,11`, `format/page.rs:16`, `format/superblock.rs:23`, `gc/trace.rs:6,8,10`, `pager/pager.rs:7`.
- **1 crate-wide `#![allow(clippy::too_many_arguments)]`** (`crates/pgarbor-repl/src/lib.rs:20`) + **12 per-fn `#[allow(clippy::too_many_arguments)]`** (`btree/apply.rs` x5, `btree/delete.rs`, `btree/node.rs`, `btree/read.rs`, `fault/scheduler.rs`, `branches/detach.rs`, `branches/export.rs`, `core/session.rs`), plus 1 `#[allow(clippy::module_inception)]` (`pager/mod.rs:4`).
- **Note**: 0 production `unwrap`/`expect`/`panic!`/`todo!`/`unimplemented!` exist in these 6 crates (all 23 `unsafe` blocks are FFI/allocator/platform calls; only `superblock.rs:355` `getrandom`, `os.rs:188-215` `punch_hole`, and `memcount.rs:41-68` `GlobalAlloc` have defects noted above).
- **Fix**: Delete all 31 stale `unused_*` allows and clean the underlying unused imports/vars; replace `too_many_arguments` allows with context structs.

---

## Missing Deterministic Lint & CI Checks (`lint-gap`)

### 37. `[P0][lint-gap]` CI Explicitly Silences ALL Warnings with `cargo clippy ... -- -A warnings` (and `gate.yml` Skips Clippy Entirely)
- **Location**: `.github/workflows/ci.yml:474` + `.github/workflows/gate.yml:1-150` + `Cargo.toml:94-103`
- **Issue**: `ci.yml:474` passes `-- -A warnings`, completely nullifying `[workspace.lints.rust] unused = warn` and every clippy warning in CI. Meanwhile `gate.yml` doesn't run clippy at all. This directly allowed dead subsystems, stale `#[allow(unused_*)]`, unused `lineage_map`, and ignored `batch.pages_sent` to accumulate undetected.
- **Fix**: Change `.github/workflows/ci.yml:474` from `-- -A warnings` to `-- -D warnings`, and add a fast `clippy --locked --workspace --lib --bins -- -D warnings` step to `gate.yml`.

### 38. `[P1][lint-gap]` Missing Workspace Lints in `Cargo.toml:94-103` & `clippy.toml:1-4`
Add to `[workspace.lints.clippy]` / `clippy.toml` to prevent exact classes of bugs found above:
1. `let_underscore_must_use = "deny"` & `unused_must_use = "deny"` — catches `let _ = libc::getrandom(...)` (`superblock.rs:355`), `let _ = store_file_identity(...)` (`engine.rs:1148`), and discarded `Result`s.
2. `undocumented_unsafe_blocks = "deny"` & `unsafe_op_in_unsafe_fn = "deny"` — enforces safety review on every FFI/`GlobalAlloc` block (`superblock.rs:355`, `memcount.rs:41`).
3. `allow_attributes_without_reason = "deny"` — blocks bare/stale `#[allow(unused_*)]` and crate-wide `#![allow(...)]` (`pgarbor-repl/src/lib.rs:20`).
4. `clippy.toml` `disallowed-methods`:
   - Ban direct `FileIo::write_at` outside `FileIo::write_all_at` (would have caught `durability.rs:265` short-write bug!).
   - Ban `OsVfs::new` inside `pgarbor-repl` production code (prevents hardcoding unencrypted OS I/O in `standby.rs`/`reclaim.rs`).
5. `cast_possible_truncation = "warn"` / `cast_sign_loss = "warn"` on `pgarbor-storage` & `pgarbor-core` (catches `page_count as usize` in `trace.rs:64` on `wasm32` and `layout.size() as i64` in `memcount.rs:44`).
6. `too_many_lines = "warn"` (threshold 200 in `clippy.toml`) + a CI file-LOC budget script (flags new monoliths >1,000 LOC & `execute_batch` 808 LOC).

### 39. `[P1][lint-gap]` Missing Deterministic CI Invariant & Dead-Subsystem Checks
1. **Unwired-`pub` CI Check**: A lightweight CI script (or `rustc`/`rust-analyzer` symbol reachability check across non-test targets) flagging `pub` types/functions with 0 non-test callers outside their defining crate (would have immediately flagged `DiskReserve`, `start_backup`/`is_backup_active`, `DeferredDurability`, `encode_slots`, `truncate_before`, `invalidate_branch`, `notify_writer_finished`).
2. **EncryptedVfs End-to-End Matrix Test in CI**: Run `compact`, `backup`+`restore`, `detach` (`Auto` + `Reflink`), `reclaim_punch`+`probe_punch_hole`, `verify_file` on corrupt files, and replication under `EncryptedVfs` (would have caught Findings #1, #2, #3, #19, #20, #21 immediately).
3. **Directory-Key Single-Source-of-Truth Test**: Assert that every directory key prefix carrying `PageId`s in `pgarbor-branches`/`pgarbor-repl` is registered in `keys::classify` AND traced/remapped by `BranchRootResolver` (prevents Finding #4 split-brain history regressions).
4. **Deferred-Commit Matrix Test in CI**: Run `detach` (`Reflink`), `backup`, `reclaim_punch`, and `ReplicationServer` with active uncommitted-to-disk `synchronous_commit = off` commits (prevents Findings #2, #3, #19).

---

## Audit 2 — Pgdata, Types, Catalog, SQL & Extensions

_Subagent conversation: `179fc754-bd87-4f01-8d7b-e7164dc824e8`_

# Deep Audit 2: Types, Catalog, SQL Parser/Binder/Deparser & Extensions
Target: `/Users/allie/Develop/pgarbor/.claude/worktrees/parity-int` (HEAD `4e8c1225f`, 332,343 Rust LOC across `pgarbor-pgdata`, `pgarbor-types`, `pgarbor-catalog`, `pgarbor-sql`).

---

## P0 — Crashes, Data Corruption & Broken Installs

### 1. `[P0][bug]` `SET TIME ZONE '-1e30'` panics in debug / silently sets UTC in release (`i64::MIN.abs()` overflow)
- **Location**: `crates/pgarbor-types/src/datetime/tz.rs:53-54`, `crates/pgarbor-types/src/datetime/tz.rs:474-478`, `crates/pgarbor-types/src/datetime/tz.rs:505-510`
- **Details**: `strtod_hours("-1e30")` parses `-1e30_f64`; `(hours * 3600.0) as i64` saturates to `i64::MIN`; `fixed_setting_checked` then runs `secs_east.abs() >= i64::from(TZDISP_LIMIT)`.
  - With overflow checks (debug/test): **panics** (`attempt to negate with overflow`) on untrusted SQL (`SET TIME ZONE '-1e30'`).
  - Without overflow checks (release): `i64::MIN.abs()` wraps to `i64::MIN < TZDISP_LIMIT`, bypassing validation; `i64::MIN as i32 == 0` silently sets `TimeZone` to UTC instead of `22023`.
- **Fix**: Reject `!hours.is_finite()` before casting in `parse_timezone_setting`, and replace `secs_east.abs() >= i64::from(TZDISP_LIMIT)` with `secs_east.unsigned_abs() >= u64::from(TZDISP_LIMIT as u32)` (same at `tz.rs:58`, `606`, `612`).

### 2. `[P0][bug]` `sparsevec_l2_normalize` silently corrupts sparse vector indices on underflow
- **Location**: `crates/pgarbor-types/src/contrib/vector.rs:1691-1701`
- **Details**: After dividing each value by `norm`, line 1700 executes `a.values.retain(|&v| v != 0.0);` **without removing the corresponding entries from `a.indices`**. Whenever a small component underflows to `0.0f32` (e.g. `l2_normalize('{1:1e-30, 2:1e20}/5'::sparsevec)`), `a.values` shrinks while `a.indices` keeps `[0, 1]`, shifting all subsequent values onto the wrong indices (`{1:1}/5` instead of `{2:1}/5`) and violating `a.indices.len() == a.values.len()`.
- **Fix**: Filter `(idx, val)` pairs together (rebuild both `indices` and `values` only for nonzero normalized values).

### 3. `[P0][bug]` `CREATE EXTENSION bloom` fails unconditionally at install time
- **Location**: `crates/pgarbor-catalog/src/index_am.rs:171-189`, `crates/pgarbor-catalog/src/ddl/ext_opclass.rs:34-55`, `crates/pgarbor-catalog/src/ddl/contrib_scripts/bloom.rs:28-33`
- **Details**: `bloom::SQL` runs `CREATE ACCESS METHOD bloom TYPE INDEX HANDLER blhandler` followed by `CREATE OPERATOR CLASS int4_ops DEFAULT FOR TYPE int4 USING bloom ...`. `create_opclass` (`ext_opclass.rs:596-597`) calls `props_of(&env, am)` → `index_am::method_of(env, am)`. `method_of` handles `"bthandler"`, `"hashhandler"`, `"gisthandler"|"hnswhandler"|"ivfflathandler"`, `"ginhandler"`, `"brinhandler"`, `"spghandler"`, but **omits `"blhandler"`**, returning `None`. `am_props(user_am_oid)` returns `None`, aborting `CREATE EXTENSION bloom` with `access method "bloom" does not exist`.
- **Fix**: Add Bloom support to `method_of` / `am_props` (`strategies: 1, support: 2, opts_proc: 2, can_hash: true` matching PG `contrib/bloom/blutils.c` where proc 1 is hash and proc 2 is options), or wire a dedicated `Bloom` `AmProps` check in `props_of`. Also register `bloptions` if Bloom index creation is intended.

---

## P1 — Real Bugs, Security Flaws & PG 18.7 Parity Mismatches

### 4. `[P1][bug]` `RAW_ESC` (`\u{FDD0}\u{FDE0}..\u{FDEF}`) silently corrupts valid UTF-8 SQL text
- **Location**: `crates/pgarbor-types/src/text/encoding.rs:101-147`, `212-249`, `601`, `618`
- **Details**: `encode_raw_bytes`/`decode_raw_bytes` encode arbitrary bytes using valid Unicode scalar values `U+FDD0` followed by two nibbles in `U+FDE0..=U+FDEF`. PostgreSQL UTF-8 databases allow U+FDD0..U+FDEF in ordinary `text` literals (`chr(64976)||chr(64996)||chr(64993)`). Because normal SQL input bypasses `encode_raw_bytes`, `decode_raw_bytes` / `server_bytes` / `raw_byte_len` silently corrupts that valid 9-byte UTF-8 string into the single byte `0x41` (`'A'`), and `U+FDD0 U+FDE0 U+FDE0` into NUL (`0x00`), corrupting `octet_length`, `convert_to`, `md5`, `hashtext`, `LIKE`, regex, comparisons, and wire output (`pgarbor-wire/src/simple_query.rs:81`).
- **Fix**: Never overload valid Unicode codepoints in `Datum::Text`. Represent raw/non-UTF-8 test-harness strings via a separate `Datum` variant or length-tagged raw buffer only enabled for `pgarbor-regress` test functions, not inline sentinels interpreted on all UTF-8 text.

### 5. `[P1][bug]` `isn` extension wires wrong `typoutput` OIDs and `isn_out()` returns raw 16-hex internal encoding
- **Location**: `crates/pgarbor-catalog/src/ddl/contrib.rs:1443-1452`, `crates/pgarbor-catalog/src/ddl/contrib_scripts/isn.rs:12-38`, `crates/pgarbor-types/src/contrib/mod.rs:111-121`, `250-264`
- **Details**: Two compounding bugs:
  1. `install_type` (`contrib.rs:1447`) resolves `spec.io` via `x.members.iter().find_map(|m| ... .filter(|f| f.name == *name))` without matching parameter type. Because `isn.rs` defines 4 overloads of `ean13_out` and 4 of `isn_out`, `isbn13`/`ismn13`/`issn13` all get `ean13_out(ean13)`'s OID in `pg_type.typoutput`, and `ismn`/`issn`/`upc` all get `isn_out(isbn)`'s OID.
  2. Direct SQL calls `SELECT isn_out('0-393-04002-X'::isbn)` go through `contrib::call_io` (`contrib/mod.rs:250-260`), which synthesizes `of_input = "isn_in"` and calls `output("isn_in", ...)`. `"isn_in"` is absent from the `matches!` in `output()` (`contrib/mod.rs:118`), so it returns the raw 16-char hex encoding (`"000011c8b028c5fa"`) instead of formatted output; similarly `ean13_out(x::isbn13)` formats as `ean13`.
- **Fix**: In `install_type`, match I/O functions by signature (`output`/`send` taking `*oid`, `input`/`recv` returning `*oid`). In `contrib_scripts/isn.rs` / `contrib/mod.rs`, use distinct per-type output symbols (e.g. `isbn_out`, `upc_out`, `isbn13_out`, etc.) or pass the input argument's type OID to `call_io`.

### 6. `[P1][bug]` `adopt_script_objects` leaks schemas, sequences, and standalone indexes on `DROP EXTENSION`
- **Location**: `crates/pgarbor-catalog/src/ddl/contrib.rs:1046-1102`, `crates/pgarbor-catalog/src/ddl/sequence.rs:301`, `crates/pgarbor-catalog/src/ddl/contrib_scripts/{pg_cron.rs:28-31,pg_net.rs:41-42,supabase_vault.rs:60,79}`
- **Details**: Sequences live in `CatalogData.sequences` (not `.relations`), schemas in `.namespaces`, indexes in `.indexes`. `adopt_script_objects` only diffs `relations`, `functions`, `types`, `TsDict`/`TsTemplate`, `foreign_wrappers`, `access_methods`, `opclasses`, `opfamilies`. Consequently `DROP EXTENSION pg_cron`, `DROP EXTENSION pg_net`, and `DROP EXTENSION supabase_vault` leave orphaned `cron`/`net`/`vault` schemas and `cron.jobid_seq`/`cron.runid_seq`/`net.http_request_queue_id_seq` sequences behind.
- **Fix**: Also diff and adopt new `namespaces` (`ObjClass::Namespace`), `sequences` (`ObjClass::Relation`), and standalone `indexes` (`ObjClass::Relation`) in `adopt_script_objects` (skipping sequences/indexes already owned by adopted tables if handled by internal deps).

### 7. `[P1][bug]` `supabase_vault` (plus `pg_cron`/`pg_net`/`pg_freespacemap`) breaks for non-superusers and non-default schemas
- **Location**: `crates/pgarbor-catalog/src/ddl/contrib.rs:523-548`, `contrib_scripts/supabase_vault.rs:60-146`, `contrib_scripts/pg_cron.rs:55-115`, `contrib_scripts/pg_net.rs:68-105`, `contrib_scripts/pg_freespacemap.rs:189`
- **Details**:
  1. `supabase_vault` inherits `trusted: true, relocatable: true` from `..NOTHING` (`contrib.rs:523`), despite creating a fixed `vault` schema. When installed by a non-superuser, `script_role()` runs as `BOOTSTRAP_SUPERUSER`, creating `vault._config` with `REVOKE ALL FROM PUBLIC`, while `vault.create_secret`, `vault.update_secret`, and `vault.decrypted_secrets` are NOT `SECURITY DEFINER`—so the installing user immediately hits `permission denied for table _config` (even when `vault.encryption_key` GUC is set, because `pg_vault_master_key((SELECT key_seed FROM vault._config ...))` unconditionally queries `_config`).
  2. `supabase_vault`, `pg_cron`, `pg_net`, and `pg_freespacemap` call sibling extension functions unqualified (`pg_vault_encrypt_b64`, `pg_cron_validate_schedule`, `pg_net_build_url`, `pg_freespace`). Installing into `CREATE EXTENSION ... SCHEMA ext` when `ext` is not in `search_path` breaks calls at runtime.
- **Fix**: Mark `supabase_vault` `relocatable: false`, make `vault.create_secret`/`update_secret` `SECURITY DEFINER` (or check GUC before reading `_config` via a `SECURITY DEFINER` helper), and substitute `@extschema@.` when running `control.sql` (matching PG `execute_extension_script`).

### 8. `[P1][security]` Crypto weaknesses in `pgjwt` and `supabase_vault`
- **Location**: `crates/pgarbor-types/src/contrib/supabase.rs:80-126`, `257-260`, `289-303`
- **Details**:
  1. `pgjwt_verify` (`supabase.rs:257-260`): `header_val.get("alg").and_then(|v| v.as_str()).is_none_or(|a| a == alg.as_str())` treats a missing or non-string `"alg"` claim (`{}`, `{"alg": null}`, `{"alg": 123}`) as matching (`valid = true`), violating RFC 7515 §4.1.1.
  2. `base64url_decode` (`supabase.rs:84-85,112-125`): accepts standard base64 `+`/`/` mixed with `-`/`_` and ignores non-zero trailing padding bits (signature malleability).
  3. `aes256_ctr_apply` (`supabase.rs:289-303`): fixes `nonce[..8]` as a 64-bit prefix and only increments `nonce[8..16]` as a `u64`, reducing the random-nonce collision birthday bound from 2^64 (full 128-bit counter) to 2^32 messages.
- **Fix**: Require `header_val.get("alg").and_then(|v| v.as_str()) == Some(alg.as_str())`; use strict RFC 4648 base64url (reject non-zero trailing bits, separate `+`/`/` if legacy compat isn't required); increment the full 128-bit nonce `u128::from_be_bytes(*nonce).wrapping_add(u128::from(block_idx))`.

### 9. `[P1][bug]` `pg_jsonschema`: `jsonschema_is_valid` is a stub and `validate` silently ignores malformed/unsupported keywords
- **Location**: `crates/pgarbor-types/src/contrib/pg_jsonschema.rs:76-82`, `225-530`
- **Details**:
  1. `is_valid_schema` only checks `matches!(schema, Jsonb::Bool(_) | Jsonb::Object(_))`, returning `true` for invalid schemas like `'{"type": 123, "pattern": "[", "minimum": "abc"}'`!
  2. `validate()` silently ignores wrong-typed values on `minimum`, `maximum`, `exclusiveMinimum`, `exclusiveMaximum`, `multipleOf`, `minLength`, `maxLength`, `pattern`, `enum`, `minItems`, `maxItems`, `uniqueItems`, `prefixItems`, `required`, `minProperties`, `maxProperties`, `allOf`, `anyOf`, `oneOf` (passing `Ok(true)` instead of erroring).
  3. Unsupported JSON Schema keywords (`patternProperties`, `if`/`then`/`else`, `dependentRequired`/`dependencies`, `contains`, `propertyNames`, `unevaluatedProperties`, `format`) are silently ignored (returning `true`—fake results violating the hard `0A000` rule), and `additionalProperties` ignores `patternProperties`.
  4. `uniqueItems` (`pg_jsonschema.rs:363-369`) is O(N^2) with no `check_interrupts` and `validate()` never calls `check_interrupts`.
- **Fix**: Validate schema keyword types recursively in `is_valid_schema` and `validate`, return `PgError::unimplemented` (`0A000`) for unrecognized/unsupported schema keywords (or implement `patternProperties`/`if`/`then`/`else`/`contains`), and thread `session.check_interrupts` into `validate`/`uniqueItems`.

### 10. `[P1][bug]` `numeric`: `format_numeric_sci` emits `"10.0e+00"` on carry; `log(base, +Inf)` wrong sign for `0 < base < 1`
- **Location**: `crates/pgarbor-types/src/numeric/io.rs:327-331`, `crates/pgarbor-types/src/numeric/transcendental.rs:436-455`
- **Details**:
  1. `format_numeric_sci` computes `exponent` before `with_scale_round(rscale, HalfUp)`. When rounding carries (e.g. `to_char(9.999::numeric, '9.9EEEE')`), `sig` becomes `10.0` while `exponent` stays `0`, producing `"10.0e+00"` instead of `"1.0e+01"`.
  2. `transcendental::log` returns `Ok(Numeric::PosInf)` unconditionally for `log(finite, +Inf)` (`line 451`): for `0 < base < 1` (e.g. `log(0.5::numeric, 'Infinity'::numeric)`), PG 18.7 returns `-Infinity`; for `base = 1` (`log(1::numeric, 'Infinity'::numeric)`), PG 18.7 raises `division by zero` (`22012`).
- **Fix**: In `format_numeric_sci`, if `sig.abs() >= 10`, divide `sig` by 10 (keeping `rscale`) and increment `exponent`. In `transcendental::log`, compare `base` to `1`: `== 1` → `err_div_zero()`, `< 1` → `NegInf`, `> 1` → `PosInf`.

### 11. `[P1][bug]` Regex engine silently returns wrong match on budget exhaustion and has unguarded lookaround/span recursion
- **Location**: `crates/pgarbor-types/src/text/regex.rs:1654-1658`, `1767-1780`, `1844`
- **Details**:
  1. When `self.steps > STEP_LIMIT || stack.len() > STACK_LIMIT`, lines 1655-1657 execute `if sub.is_none() && self.best.is_some() { return Ok(true); }`, silently returning an arbitrary non-longest match instead of `Err(E_TOOBIG)` (`2201B regular expression is too complex`).
  2. `Inst::Look` (`line 1767`) and `Bt::Span` (`line 1844`) call `self.run(...)` recursively with no depth cap or `pgarbor_common::stack::check()` (the stack check at `regex.rs:506` only guards compile-time AST parsing, not runtime execution).
- **Fix**: Always return `Err(E_TOOBIG)` when `STEP_LIMIT`/`STACK_LIMIT` is exceeded; add a `pgarbor_common::stack::check()` (or recursion depth limit) at the start of `run()`.

### 12. `[P1][bug]` SQL parser NUL-sentinel rewriters misparse valid `BETWEEN SYMMETRIC` and nested/dotted quantified operators
- **Location**: `crates/pgarbor-sql/src/parser.rs:4916-4958`, `7420-7480`
- **Details**:
  1. `mark_between_symmetric` scans for the first `AND` at paren/bracket depth 0 without tracking `CASE ... END`. Valid PG SQL `SELECT 2 BETWEEN SYMMETRIC CASE WHEN true AND true THEN 1 ELSE 0 END AND 3` is rewritten to `... "\0pgarbor symmetric"(CASE WHEN true) AND true THEN ...` → syntax error.
  2. `mark_quantified_operator` stores only a single `marked_paren: Option<...>` instead of a stack (overwriting outer state on nested quantified operators like `x + ANY (ARRAY[y * ANY (ARRAY[1])])`), and encodes `OPERATOR("a.b".+) ANY (...)` as `format!("{schema}.{name}")` (`line 7428`), losing schema/op separation when a quoted schema contains `.`.
- **Fix**: Track `CASE`/`END` nesting in `mark_between_symmetric`; replace `marked_paren` with a stack/map keyed by paren index and use `\0` separator between schema and operator name in `QUANTIFIED_OPERATOR_MARKER`.

### 13. `[P1][bug]` PL/pgSQL lexer folds non-ASCII identifiers and skips `U&'...'`/`U&"..."` decoding
- **Location**: `crates/pgarbor-sql/src/plpgsql/lex.rs:146-156`, `226`
- **Details**:
  1. Line 226 uses `src[i..j].to_lowercase()` instead of `to_ascii_lowercase()`. PG only folds ASCII `A-Z` (`downcase_identifier`); `.to_lowercase()` corrupts non-ASCII identifiers (e.g. `Ä` → `ä`, `İ` → 2 chars `i\u{307}`).
  2. Lines 146-156 read `U&'...'` and `U&"..."` as raw quotes without decoding Unicode escapes (`\XXXX`, `\+XXXXXX`) or `UESCAPE`, and `U&"..."` (`line 154`) forgets `line += count_lines(&src[i..end])`, skewing error line numbers.
- **Fix**: Use `to_ascii_lowercase()` (plus 63-byte PG truncation matching `names::fold_ident`); decode `U&` strings/idents via the shared SQL Unicode escape decoder and update `line`.

### 14. `[P1][bug]` `vector` `subvector()` returns wrong slice for `start < 1`
- **Location**: `crates/pgarbor-types/src/contrib/vector.rs:1339-1348`
- **Details**: `subvector_slice` clamps `start_1 < 1` to `1` *before* computing `end_excl = start + count`. In pgvector, `end = start + count` is computed first, so `subvector('[1,2,3,4]', 0, 3)` returns `[1,2]` (2 dims) and `subvector('[1,2,3]', -5, 3)` errors (`vector must have at least 1 dimension`); PGArbor wrongly returns `[1,2,3]` for both.
- **Fix**: Compute `let end_excl = start_1.saturating_add(count).min(len.saturating_add(1));` before clamping `let start = start_1.max(1);`.

### 15. `[P1][bug]` `btree_gist` `date_dist` silently wraps on `i32` overflow
- **Location**: `crates/pgarbor-types/src/contrib/btree_gist.rs:89-93`
- **Details**: `Datum::Int4(a.wrapping_sub(*b).wrapping_abs())` silently wraps for distant BC-to-AD dates (PG valid date span exceeds `i32::MAX`: `5874897-12-31` minus `4713-11-24 BC` = `2,148,213,545 > i32::MAX`) instead of returning `22003 integer out of range` (matching PG 18 `gbt_date_distance` / `int4mi`).
- **Fix**: Use `a.checked_sub(*b).and_then(i32::checked_abs).ok_or_else(|| out_of_range("integer"))?`.

### 16. `[P1][bug]` `seg` scanner rejects valid leading/trailing decimal literals (`.5`, `-.5`, `1.`)
- **Location**: `crates/pgarbor-types/src/contrib/seg.rs:58-70`
- **Details**: `token()` requires `whole > 0` before `.` and `digits(end + 1) > 0` after `.`. PG `contrib/seg/segscan.l` defines `real (({integer}"."{integer}?)|("."{integer}))`, accepting `.5`, `-.5`, `1.`, `.5..1.5`.
- **Fix**: Accept optional leading digits when `.` is followed by `>= 1` digit, and optional fractional digits when `whole > 0` followed by `.`.

### 17. `[P1][bug]` `xml2` `xpath_string` accepts malformed XPath via string interpolation
- **Location**: `crates/pgarbor-types/src/contrib/xml2.rs:111-114`
- **Details**: `let path = format!("string({})", text(args, 1)?);` allows unbalanced parens like `xpath_string('<a/>', '1) + (2')` to parse as valid `"string(1) + (2)"` instead of raising `XPath Syntax Error`, even though line 113 already calls `e.to_string(&v)`.
- **Fix**: Pass `text(args, 1)?` directly to `evaluate(args, text(args, 1)?, |e, v| Datum::Text(e.to_string(&v)))`.

### 18. `[P1][bug]` `pgcrypto` `armor::unbase64` ignores corruption after `=`; `crypt::strtoint` wraps huge `rounds=` to `-1`
- **Location**: `crates/pgarbor-types/src/contrib/pgcrypto/armor.rs:82-115`, `crates/pgarbor-types/src/contrib/pgcrypto/crypt.rs:195-197`
- **Details**:
  1. `unbase64` sets `end = 1|2` on `=` and never resets `end` or rejects non-padding data after `=`, silently truncating every later 4-char group on corrupted armor.
  2. `strtoint` saturates into `i64` then casts `value as i32`: `$5$rounds=99999999999999999999$salt` saturates to `i64::MAX`, casts to `-1i32`, and emits `rounds=-1 is below supported value (1000)` instead of clamping to `ROUNDS_MAX`.
- **Fix**: Reject non-whitespace bytes after `=` padding completes in `unbase64`; clamp `value` to `i32::MIN as i64..=i32::MAX as i64` in `strtoint`.

### 19. `[P1][bug]` `information_schema.transforms` is hardcoded empty despite transforms being implemented
- **Location**: `crates/pgarbor-catalog/src/vrel/empty_list.inc:7,29`, `crates/pgarbor-catalog/src/vrel/pg_proc.rs:216`
- **Details**: `CREATE TRANSFORM` / `DROP TRANSFORM` and `pg_catalog.pg_transform` are implemented, yet `empty_list.inc` still lists `EmptyRelation(relid::IS_TRANSFORMS)` with reason `"transforms are unsupported"`, causing `SELECT * FROM information_schema.transforms` to return 0 rows even when transforms exist.
- **Fix**: Remove `IS_TRANSFORMS` from `classify_vrel.py` / `empty_list.inc` and implement its producer over `pg_transform` rows.

### 20. `[P1][half-formed]` Eight PL/pgSQL-emulated contrib extensions fabricate results / break without `plpgsql` / ignore version updates
- **Location**: `crates/pgarbor-catalog/src/ddl/contrib.rs:1218-1305`, `contrib_scripts/{amcheck.rs,pg_buffercache.rs,pg_freespacemap.rs,pg_prewarm.rs,pg_visibility.rs,pgrowlocks.rs,pgstattuple.rs,sslinfo.rs}`, `contrib_scripts/postgres_fdw.rs:42-123`
- **Details**:
  1. `amcheck` (`bt_index_check`, `bt_index_parent_check`, `gin_index_check`) validates relkind/AM then silently returns `void` without checking any index structure. `pg_buffercache_pages`, `pg_freespace`, and `pgstattuple` fabricate synthetic usage counts / free-space / tuple lengths from heuristics (violating the "no fake results" rule if callers rely on real physical inspection).
  2. All 8 use `LANGUAGE plpgsql` in `SQL` without declaring `requires: &["plpgsql"]`—if `DROP EXTENSION plpgsql` ran earlier, `CREATE EXTENSION` fails with `language "plpgsql" does not exist`.
  3. `update_extension` (`contrib.rs:1218-1305`) never re-runs/updates `control.sql` (so `ALTER EXTENSION pg_freespacemap UPDATE TO '1.3'`, `citext`, `earthdistance`, `xml2` leave SQL functions stale), and `ALTER EXTENSION postgres_fdw UPDATE TO '1.2'` from `1.1` returns `0A000` (`added()` returns `None` because `postgres_fdw_get_connections` changed signature between `1.1` and `1.2`).
- **Fix**: Either back physical-inspection extensions with real engine hooks or return `0A000` where PGArbor has no buffer pool/FSM/heap tuples; ensure `update_extension` supports versioned SQL statements and function drops/replacements.

---

## P2 — Half-Formed Features & Dead Code

### 21. `[P2][dead-code]` `pgarbor-types/src/contrib/intagg.rs` is 100% miswired / unreachable
- **Location**: `crates/pgarbor-types/src/contrib/intagg.rs:42-55`, `crates/pgarbor-catalog/src/ddl/contrib_scripts/intagg.rs:12-40`
- **Details**: `contrib_scripts/intagg.rs` declares all 3 functions with `internal = true` (`LANGUAGE internal`) and `prosrc = "array_agg_transfn"`, `"array_agg_finalfn"`, `"array_unnest"`. Meanwhile `pgarbor-types/src/contrib/intagg.rs::call` dispatches on `"int_array_enum"`, `"int_agg_state"`, `"int_agg_final_array"`—symbols that never appear in `pg_proc.prosrc`!
- **Fix**: Delete the dead `contrib/intagg.rs` module and dispatch hook in `contrib/mod.rs:274`, and verify `LANGUAGE internal` resolution handles `array_agg_transfn`/`array_agg_finalfn`/`array_unnest` directly.

### 22. `[P2][half-formed]` `pgarbor-types/src/contrib/bloom.rs` is unwired dead code
- **Location**: `crates/pgarbor-types/src/contrib/bloom.rs:1-250`
- **Details**: `BloomOptions`, `MyRand`, `set_bit`, `get_bit`, `sign_value`, `signature_matches` are never called outside unit tests (`blhandler`/`blvalidate` return `0A000`, and `bloptions` is not even registered in `contrib_scripts/bloom.rs`).
- **Fix**: Either wire Bloom into the index AM layer alongside fixing P0 #3, or remove the dead primitives until Bloom indexes are implemented.

### 23. `[P2][dead-code]` Dead dummy dispatch arm `"vector_has_eq"`
- **Location**: `crates/pgarbor-types/src/contrib/vector.rs:1756-1757`
- **Details**: `// Convenience unused helper guard` `"vector_has_eq" => boolean(true)` is never referenced by any extension script or test.
- **Fix**: Delete lines 1756-1757.

### 24. `[P2][half-formed]` `install_type` hardcodes `typmod_in/typmod_out/subscript = 0`
- **Location**: `crates/pgarbor-catalog/src/ddl/contrib.rs:1456-1459`, `crates/pgarbor-catalog/src/ddl/contrib_scripts/hstore.rs:303`, `contrib_scripts/vector.rs:9-33`
- **Details**: `TypeSpec` has no `typmod_in`/`typmod_out`/`subscript` fields, so `install_type` hardcodes them to `0`. `hstore_subscript_handler` (`hstore.rs:303`) is registered as a function but never wired into `pg_type.typsubscript`, and `vector`/`halfvec`/`sparsevec` have `typtypmodin = 0` in `pg_type` (compensated by hardcoded symbol checks in `pgarbor-types/src/io.rs:156,233` and `typmod.rs:227`).
- **Fix**: Add optional `typmod_in`, `typmod_out`, `subscript` to `TypeSpec`, register `vector_typmod_in`/`out` etc. in `vector.rs`, and wire `hstore_subscript_handler` into `hstore`'s `BaseTypeDef`.

### 25. `[P2][half-formed]` Extension `f_defaults` stores raw uncanonicalized SQL strings in `StoredExpr`
- **Location**: `crates/pgarbor-catalog/src/ddl/contrib.rs:1396`, `contrib_scripts/{pgjwt.rs,vector.rs,pg_walinspect.rs,postgres_fdw.rs}`
- **Details**: `args[*idx].default = Some(StoredExpr { sql: (*sql).to_string(), ..StoredExpr::default() })` stores raw literals like `'HS256'` and `60.0` instead of canonical PG deparsed defaults (`'HS256'::text`, `'60'::double precision`), causing `pg_get_function_arguments` / `pg_get_expr(proargdefaults, 0)` to diverge from PG 18.7.
- **Fix**: Store canonical deparsed defaults in `f_defaults` (e.g. `"'HS256'::text"`, `'60'::double precision`, `false`, `true`) or bind them through the SQL layer.

### 26. `[P2][dead-code]` `StoredExpr::bound` is 100% dead; `Rule::qual` drops metadata; `nodetree::source_of` is O(N) re-bind scan
- **Location**: `crates/pgarbor-catalog/src/model/common.rs:339`, `crates/pgarbor-catalog/src/nodetree.rs:62-155`, `crates/pgarbor-catalog/src/vrel/pg_class.rs:677`, `crates/pgarbor-catalog/src/printer.rs:109-112`, `crates/pgarbor-sql/src/nodetree/mod.rs:236-252,638`
- **Details**:
  1. `StoredExpr::bound: Option<String>` is never populated (`Some`) or read anywhere across the entire workspace.
  2. `Rule::qual` is stored as bare `Option<String>` rather than `Option<StoredExpr>`, forcing `nodetree.rs:139` and `vrel/pg_class.rs:677` to construct dummy `StoredExpr { sql: q.clone(), ..Default::default() }` (dropping `depends_on`/`casts`/`shapes`).
  3. `nodetree/mod.rs:236-252` lacks `vector` typmod coercion and `nodetree/mod.rs:638` returns `DDL-NODE-TREE` for uncovered `BoundExpr` kinds, which `printer.rs:109-112` silently masks by falling back to SQL text; `nodetree::source_of` linearly re-parses and re-binds every expression on a relation per `pg_get_expr` call.
- **Fix**: Deprecate/remove `StoredExpr::bound` (via contract amendment since `StoredExpr` is serialized); upgrade `Rule::qual` to `StoredExpr` (with `#[serde(default)]` compat); cache or tag node-tree reverse lookup instead of O(N) re-binding.

### 27. `[P2][dead-code]` Dead/shadowed parser routes in `parser_extra.rs` & `classify.rs` (plus `ALTER TEXT SEARCH <junk>` returns `0A000` instead of `42601`)
- **Location**: `crates/pgarbor-sql/src/parser_extra.rs:212,272,282,341-359,1392,2796-2837`, `crates/pgarbor-sql/src/classify.rs:178-199`
- **Details**: Because `parser_ext::is_ext_statement` runs first (`parser_extra.rs:63,122`):
  - `Known::CreateExtension` / `parse_create_extension_unsupported` (45 LOC), `Known::AlterOperator` (`line 1392`), and **16 of 17 entries** in `UNSUPPORTED_HEADS` (`lines 341-359`, all except `ALTER ACCESS METHOD`) are dead/shadowed.
  - Worse, `(&["ALTER", "TEXT", "SEARCH"], "ALTER TEXT SEARCH")` (`line 348`) catches invalid syntax like `ALTER TEXT SEARCH bogus` (which `parser_ext` rejected) and wrongly raises `0A000` instead of `42601 syntax error`!
  - `classify.rs:178-199` carries **19 stale `StmtClass::Unsupported`** arms for statements already handled by `parser_ext`/`parser_extra`.
- **Fix**: Delete dead `Known::CreateExtension`, `Known::AlterOperator`, the 16 dead `UNSUPPORTED_HEADS` entries, and update stale `classify.rs` arms.

### 28. `[P2][dead-code]` 43 of 45 entries in `CONTRIB_EXTENSIONS` are dead duplicates of `CONTROLS`
- **Location**: `crates/pgarbor-catalog/src/ddl/ext_misc.rs:37-45`, `crates/pgarbor-catalog/src/ddl/contrib.rs:943`
- **Details**: `CONTRIB_EXTENSIONS` still lists 45 contrib extensions as "that PGArbor cannot provide", even though 43 are now in `CONTROLS` (only `"adminpack"` and `"old_snapshot"` remain unimplemented).
- **Fix**: Shrink `CONTRIB_EXTENSIONS` to `&["adminpack", "old_snapshot"]` (or derive from PG 18.7 minus `CONTROLS`).

### 29. `[P2][bloat]` 84 NUL-sentinel parser markers & ~50 sequential token-vector rewrite passes per SQL statement
- **Location**: `crates/pgarbor-sql/src/parser.rs` (67 `\0` markers, pipeline at `9680-9835`), `parser_sqljson.rs` (5), `locking.rs` (2), `parser_hier.rs` (2), `parser_xml.rs` (2), `temporal_keys.rs` (2), `added_column_options.rs` (1), `nesting.rs` (1), `parser_from_expr.rs` (1), `parser_returning.rs` (1)
- **Details**: Every non-extra SQL statement is cloned through ~50 sequential `Vec<TokenWithSpan>` rewrite passes (plus `signed_connection_limit` at `parser.rs:9901` stripping all whitespace tokens and `parses_whole` at `9830` re-parsing the full statement on typed literals). Each ad-hoc token rewriter is a recurring source of context-insensitive misparses (like P1 #12).
- **Fix**: Consolidate the rewrite passes into a single structured pre-pass dispatcher gated by first-keyword/token presence bits (avoiding ~40 no-op full-vector scans per query), and move complex PG-only statements (`ALTER TABLE`, `ON CONFLICT`, `CREATE DOMAIN`) to a dedicated hand parser like `parser_ext.rs` instead of encoding AST payloads into `\0`-delimited `ValidateConstraint` / `Ident` strings.

---

## P3 — Monoliths, Copy-Paste & Redundant Lint Suppressions

### 30. `[P3][bloat]` Oversized monolith files and functions
- **Top monolith files**:
  - `crates/pgarbor-sql/src/parser.rs` — **11,473 LOC** (201-LOC `domain_null_constraints`, 174-LOC `stage_tokens`, 154-LOC `parse_ast_tokens`)
  - `crates/pgarbor-sql/src/parser_extra.rs` — **4,285 LOC**
  - `crates/pgarbor-types/src/formatting.rs` — **3,963 LOC** (`dch_from_char` 363 LOC, `dch_to_char` 310 LOC, `timestamp_from_nodes` 255 LOC, `run` 208 LOC)
  - `crates/pgarbor-sql/src/deparse/query.rs` — **3,373 LOC** & `deparse/expr.rs` — **2,010 LOC** (`expr` 414 LOC)
  - `crates/pgarbor-types/src/text/regex.rs` — **3,182 LOC** (`run` 241 LOC)
  - `crates/pgarbor-sql/src/binder/ddl_alter.rs` — **3,164 LOC** (`bind_op` 256 LOC, `bind_column_def` 211 LOC)
  - `crates/pgarbor-sql/src/parser_ext.rs` — **2,365 LOC** (`parse` 287 LOC)
  - `crates/pgarbor-catalog/src/ddl/constraint.rs` — **2,342 LOC** (`con_add_fk` 309 LOC) & `alter_column.rs` — **2,302 LOC**
  - **80 production functions ≥ 150 LOC**, led by `binder/ddl_ext.rs:503 fn bind_ext` (**558 LOC**), `ddl/ext_aggregate.rs:162 fn create_aggregate` (**545 LOC**), `tslex/parser.rs:222 fn rules` (**436 LOC**), `ddl/inherit.rs:126 fn merge_attributes` (**428 LOC**), `binder/expr_agg.rs:95 fn bind_aggregate` (**418 LOC**), `deparse/expr.rs:596 fn expr` (**414 LOC**), `sysfuncs/info.rs:805 fn identify` (**366 LOC**), `ddl/alter_table.rs:965 fn alter_column_type` (**362 LOC**), `ddl/table.rs:252 fn create_table` (**360 LOC**), `strict_check.rs:138 fn check` (**355 LOC**), `nodetree/mod.rs:293 fn node` (**346 LOC**), `contrib/vector.rs:1422 fn call` (**340 LOC**).
- **Fix**: Split `parser.rs` by domain (`parser/{mod,dml,ddl_table,ddl_alter,ddl_grant,conflict,expr}.rs`), `formatting.rs` into `formatting/{mod,dch,num}.rs`, `text/regex.rs` into `regex/{parse,compile,vm,sql}.rs`, and `binder/ddl_alter.rs` into `ddl_alter/{mod,column,constraint,ops}.rs`.

### 31. `[P3][bloat]` Heavy SQL/PL/pgSQL copy-paste in `contrib_scripts/`
- **Location**: `crates/pgarbor-catalog/src/ddl/contrib_scripts/{pgstattuple.rs,pg_visibility.rs,pg_buffercache.rs,pg_freespacemap.rs,sslinfo.rs,amcheck.rs}`
- **Details**:
  - `pgstattuple.rs` (857 LOC): `pgstattuple(text)`, `pgstatindex(text)`, `pg_relpages(text)` duplicate the entire 100-140 LOC PL/pgSQL bodies of their `regclass` counterparts instead of delegating `RETURN QUERY SELECT * FROM pgstattuple(relname::regclass)`.
  - `pg_visibility.rs` (486 LOC): repeats the same 25-line `pg_class` lookup + `relkind` `CASE` block 7 times.
  - `pg_buffercache.rs` (423 LOC): duplicates the 40-line `usagecount` `CASE` expression across `pg_buffercache_pages`, `pg_buffercache_summary`, and `pg_buffercache_usage_counts`.
  - `sslinfo.rs` (289 LOC): duplicates the 45-line X.509 field-name `CASE` map between `ssl_client_dn_field` (`127-169`) and `ssl_issuer_field` (`211-254`).
- **Fix**: Delegate `text` overloads to `regclass` overloads (matching PG's own SQL scripts) or share internal helpers / Rust string constants for repeated validation blocks.

### 32. `[P3][bloat]` Redundant `#[allow(clippy::too_many_arguments)]` and 77 `#[allow(unused_variables)]`
- **Location**:
  - Crate-level `#![allow(clippy::too_many_arguments)]` already exists in `crates/pgarbor-types/src/lib.rs:18`, `crates/pgarbor-catalog/src/lib.rs:33`, `crates/pgarbor-sql/src/lib.rs:20`, making **26 per-item** `#[allow(clippy::too_many_arguments)]` completely redundant (`2` in `pgarbor-types`, `11` in `pgarbor-catalog`, `13` in `pgarbor-sql`).
  - **77** `#[allow(unused_variables)]` (`73` in `pgarbor-types`, `4` in `pgarbor-catalog`) mask unused `ctx`/`io`/`ty` parameters instead of prefixing `_`.
- **Fix**: Delete all 26 redundant per-item `#[allow(clippy::too_many_arguments)]`, prefix unused parameters with `_`, and remove the 77 `#[allow(unused_variables)]` attributes.

### 33. `[P3][bloat]` Widespread duplicated micro-helpers
- **Location**:
  - `is_space` (10x) + `is_c_space` (8x) = **18 copies** across `pgarbor-types` (`network.rs:388`, `array/io.rs:50`, `datetime/lexer.rs:63`, `contrib/hstore.rs:251`, `numeric/io.rs:55`, `record.rs:378`, `scalar/{bool.rs:26,float.rs:37}`, etc.).
  - `strtoint` (**4 copies** with slightly different overflow behavior: `datetime/decode.rs:249`, `datetime/interval.rs:643`, `contrib/pgcrypto/crypt.rs:200`, `json/ops.rs:180`).
  - `yes_no` (**5 identical copies** in `vrel/is_{columns:445,constraints:184,core:134,privileges:309,routines:405}.rs`).
  - `kind_plural`/`relkind_plural` (**6 copies**: `ddl/{alter_column:149,alter_table:115,constraint:80,sequence:94}`, `binder/{ddl_alter:401,utility:129}`).
  - `is_word` (5x) + `word` (5x) across `pgarbor-sql` token walkers.
- **Fix**: Consolidate into `pgarbor_types::text::is_pg_space` / `parse_c_int32`, `vrel::rowbuild::yes_no`, `RelKind::plural_name()`, and a shared `pgarbor_sql::token_util` module.

---

## Missing Deterministic Lint & CI Checks

### 34. `[P1][lint-gap]` CI mutes all Rust & Clippy warnings via `-A warnings`; `gate.yml` skips Clippy entirely
- **Location**: `.github/workflows/ci.yml:474`, `.github/workflows/gate.yml`, `Cargo.toml:84-94`
- **Details**: `ci.yml:474` runs `cargo clippy --locked --workspace --lib --bins ... -- -A warnings`, which completely disables `[workspace.lints.rust] unused = warn` and every non-deny Clippy lint (dead code, redundant allows, unused variables, shadowed code). `gate.yml` runs no Clippy check at all.
- **Fix**: Remove `-A warnings` (switch to `-D warnings` or explicit `[workspace.lints]` denies: `dead_code = "deny"`, `unused_attributes = "deny"`, `clippy::unreachable = "deny"`) and add a fast clippy step to `gate.yml`.

### 35. `[P1][lint-gap]` No automated "install + update + drop every extension in `pg_available_extensions`" test
- **Details**: No test iterates all 52 `CONTROLS` entries to run `CREATE EXTENSION ... CASCADE`, exercise every `ALTER EXTENSION ... UPDATE TO` path, verify `pg_type.typoutput` points to the right type's output function, and assert `DROP EXTENSION` leaves zero orphaned schemas/sequences/types/functions. Such a single test would have immediately caught **P0 #3 (`bloom`)**, **P1 #5 (`isn`)**, **P1 #6 (`adopt_script_objects` leaks)**, **P1 #7 (`supabase_vault` non-superuser)**, and **P1 #20 (`postgres_fdw` 1.1→1.2)**.
- **Fix**: Add an integration test in `pgarbor` that loops over `SELECT name FROM pg_available_extensions` (both default install and non-default `SCHEMA ext` install, plus non-superuser install for `trusted = true` extensions, plus `DROP EXTENSION` catalog-diff == empty).

### 36. `[P2][lint-gap]` No extension symbol bijectivity check (`contrib_scripts/*.rs` ↔ runtime dispatch)
- **Details**: Nothing checks that every non-index-AM C symbol declared in `contrib_scripts/*.rs` is actually handled at runtime, or that every symbol matched in `pgarbor-types/src/contrib/*.rs` is declared by some script. This would have caught **P2 #21 (`intagg.rs`)**, **P2 #23 (`vector_has_eq`)**, and **P1 #5 (`isn_out`)**.
- **Fix**: Add a unit test collecting all `FunctionSpec` symbols from `CONTROLS` (minus an explicit allowlist of index-AM support/selectivity procs) and asserting 1:1 coverage with `contrib::call` + `contrib_inspect`.

### 37. `[P2][lint-gap]` Missing lint/ratchet for integer `.abs()` / `as usize` / `unwrap_used` / NUL-sentinels / LOC / `empty_list.inc`
- **Concrete deterministic checks to add**:
  1. **Signed `.abs()` ban**: grep/clippy check forbidding `.abs()` on signed integer types in production code (requiring `.unsigned_abs()` or `.checked_abs()` — catches P0 #1).
  2. **NUL-sentinel inventory ratchet**: test/script asserting the exact set of `\0` markers in `crates/pgarbor-sql/src` cannot grow without explicit registration.
  3. **File & function LOC ratchet**: CI check failing if any non-generated `.rs` file grows past a ceiling (ratcheting `parser.rs`, `parser_extra.rs`, `formatting.rs`, `ddl_alter.rs`) or any new function exceeds 150 LOC.
  4. **`empty_list.inc` staleness test**: verify no `EmptyRelation` in `vrel/empty_list.inc` has a populated backing `ObjClass` / `ExtObject` (catches P1 #19 `information_schema.transforms`).
  5. **`CONTRIB_EXTENSIONS` disjointness test**: `assert!(CONTROLS.iter().all(|c| !CONTRIB_EXTENSIONS.contains(&c.name)))` (catches P2 #28).
  6. **Parser route disjointness test**: verify `parser_extra::UNSUPPORTED_HEADS` and `Known` variants are disjoint from `parser_ext::is_ext_statement` (catches P2 #27).

---

## Audit 3 — Plan, Exec, Parallelism, Spill, FDW, C11 Ext Host & Embedded API

_Subagent conversation: `9ed13275-e18d-4587-86c7-4bc1c8e4df1f`_

# Deep Audit 3 Report — Planner, Executor, Parallelism, Spill, FDW, Ext Host & Embedded API
**Repo / HEAD:** `/Users/allie/Develop/pgarbor/.claude/worktrees/parity-int` @ `4e8c1225ffed15d0d1f351ca0773fff624614a61`
**Scope:** `crates/pgarbor-plan/`, `crates/pgarbor-exec/`, `crates/pgarbor/`, `tools/pgarbor-pg-host/` (~225,236 LOC total).

---

## Executive Summary
- **Positive note:** Workspace clippy denials hold — **0** non-test `.unwrap()` / `.expect()` / `panic!` / `todo!` / `unimplemented!` occurrences across the three Rust crates, and `0` `unsafe` blocks in them.
- **Brutal reality:** We verified **5 P0**, **7 P1**, **10 P2**, and **2 P3** concrete findings:
  - A **permanent deadlock** in parallel `Gather` + `SharedHashTable` on worker spawn failure or panic.
  - **Undefined behavior (uninitialized heap read)** in `pgarbor_pg_host.c` on any empty JSON string `""`, plus **OOB read & pre-magic `_PG_init()` RCE**, plus a **PG18-incompatible `FunctionCallInfoBaseData` ABI** hidden behind a PG18 magic check.
  - An **EvalPlanQual bypass** in `LockRows` (`SELECT ... FOR UPDATE`) silently returning rows that violate `WHERE`/`JOIN` predicates after concurrent updates.
  - **SQL injection** via unquoted cursor names in `dblink`, **broken `postgres_fdw` option forwarding** (crashes on `SELECT` whenever any non-libpq option like `fetch_size`/`updatable`/`password_required` is set), **SCRAM auth-skip bypass**, and **non-superuser SSRF / port & Unix-socket probing**.
  - **EMFILE FD exhaustion** during spilled external sorts/hash joins/hash aggs, zero enforcement of `temp_file_limit` / `log_temp_files` / `pg_stat_get_db_temp_*`, and no spilling in `WindowAgg`.
  - **235 / 400 GUCs unwired** (214 never referenced outside `guc_table.rs`/`guc_flags.rs`, including 40 `User` and 33 `Superuser` GUCs; 21 only referenced inside `guc*.rs` — including `seq_page_cost`, `random_page_cost`, `effective_cache_size`, `cpu_*_cost`, which `EXPLAIN (SETTINGS)` advertises while `cost.rs` hardcodes constants!).
  - **Split-brain legacy planner vs `optimizer/`** smuggling IEEE-754 `f64::to_bits()` as `i64` inside EXPLAIN's `PlanNode.props`, **CI clippy passing `-- -A warnings`** (hiding all `dead_code`/`unused` warnings), and **zero ASan/UBSan CI coverage** for C11 `pgarbor-pg-host`.

---

## P0 — Critical Bugs & Security Vulnerabilities

### 1. [P0][bug] Permanent Deadlock in Parallel `Gather` + `SharedHashTable` on Spawn Failure or Panic
- **Where:** `crates/pgarbor-exec/src/node_gather.rs:258-267`, `370-400`, `785-792`; `crates/pgarbor-exec/src/node_hashjoin.rs:286-380`, `410`, `420-431`
- **Issue:** `GatherOp::run` initializes `SharedHashTable::new(workers.0 + usize::from(lead))` (`node_gather.rs:790`).
  1. In `run_participants` (`node_gather.rs:371-388`), if `spawn_scoped` fails for worker `k > 0`, `?` exits the `std::thread::scope` closure without setting `leader.stop` or calling `hash.abort()`. `std::thread::scope` then blocks indefinitely joining workers `0..k`, which are stuck forever in `SharedHashTable::build_and_sync` (`node_hashjoin.rs:377`) waiting for all `participants` to arrive.
  2. In `participate` (`node_gather.rs:258-267`), `leader.stop.store(true)` and `hash.abort()` only execute after `run_plan` returns `Err`. If any worker or the leader panics before `BuildCtx` creates `SharedHandle` (`node_hashjoin.rs:421`), `participate` unwinds without aborting `leader.hashes`, deadlocking every sibling waiting at `build_and_sync` (`node_hashjoin.rs:377`) or `finish_probe` (`node_hashjoin.rs:410`).
- **Fix:** Add an RAII `Drop` guard inside `participate` and around the `spawn_scoped` loop that unconditionally sets `leader.stop.store(true, Ordering::Release)` and invokes `hash.abort()` on all `leader.hashes` on unwind or partial spawn failure before exiting `thread::scope`.

### 2. [P0][security/bug] Uninitialized Heap Read (UB) on Any Empty JSON String `""` in C11 `pgarbor_pg_host.c`
- **Where:** `tools/pgarbor-pg-host/pgarbor_pg_host.c:134-160` (`sb_reserve`), `372-389` (`jp_parse_raw_string`)
- **Issue:** `jp_parse_raw_string` calls `sb_init(&sb)` then `sb_reserve(&sb, 16)` (`pgarbor_pg_host.c:379`), which calls `realloc(NULL, 256)` leaving memory **uninitialized** (never writing `sb.data[0] = '\0'`). When parsing `""` (empty SQL string argument, empty key, empty `libdir`), the first byte `'"'` returns `sb.data` immediately without NUL-terminating it. Every caller (`strcmp`, `strlen`, `xstrdup`, `sb_push_json_str`, extension `PG_GETARG_CSTRING`) reads uninitialized heap bytes / past the allocation.
- **Fix:** Write `sb->data[sb->len] = '\0'` in `sb_reserve` on initial allocation (and explicitly `sb.data[sb.len] = '\0'` before returning in `jp_parse_raw_string`). Also reject `\u0000` (embedded NUL at `pgarbor_pg_host.c:455`) or track `str_len` explicitly.

### 3. [P0][bug] EvalPlanQual Bypass in `LockRows` (`SELECT ... FOR UPDATE`) Returns Wrong Rows Violating `WHERE`/`JOIN` Quals
- **Where:** `crates/pgarbor-exec/src/recheck.rs:135-145`, `290`; `crates/pgarbor-exec/src/node_lock.rs:119`, `300-303`
- **Issue:** In `Recheck::of` (`recheck.rs:142-144`), when a `Project` below `LockRows` drops any column tested by an underlying `Scan`/`Filter`/`Join` qual (`(0..from.len()).any(|slot| lost(slot) && input.tests(slot))`), it returns **`Recheck::Kept`** instead of `Recheck::Unknown`. While `UPDATE`/`DELETE` filter this out via `Recheck::of_join` checking `reaches()`, `LockRowsOp` (`node_lock.rs:119`) calls `Recheck::of(&n.input)` directly. When READ COMMITTED encounters `RowLock::Changed(latest)`, `Recheck::run` hits `Recheck::Kept => Ok(Some(row.to_vec()))` (`recheck.rs:290`), **silently skipping all `WHERE`/`JOIN` re-validation** and returning mutated rows that no longer satisfy the query predicate.
- **Fix:** Return `Recheck::Unknown` (fail closed with `40001`, or carry the locked table's full columns into EPQ recheck before projecting) whenever a `Project` loses a slot tested below a locked table.

### 4. [P0][security] Arbitrary Remote SQL Injection via Unquoted Cursor Names in `dblink`
- **Where:** `crates/pgarbor-exec/src/fdw/dblink.rs:173`, `293`, `309`
- **Issue:** `dblink_fetch` (`FETCH {count} FROM {cursor}`), `dblink_open` (`DECLARE {cursor} CURSOR FOR {sql}`), and `dblink_close` (`CLOSE {cursor}`) interpolate raw user-controlled `cursor` text directly into remote SQL without quoting. Passing `c; DROP TABLE ...; --` executes arbitrary SQL on the remote server.
- **Fix:** Escape `cursor` via `pgarbor_types::text::format::quote_identifier(cursor)?` in all three sites.

### 5. [P0][security/bug] C11 Host: OOB Magic Struct Read, Pre-Validation `_PG_init()` Execution, Poisoned Host State & PG18 ABI Mismatch
- **Where:** `tools/pgarbor-pg-host/pgarbor_pg_host.c:1041-1084`, `1133-1143`; `tools/pgarbor-pg-host/pg18_abi.h:113-138`; `crates/pgarbor-exec/src/ext_host/worker.rs:195-214`
- **Issue:**
  1. `handle_load` (`pgarbor_pg_host.c:1133`) executes `Pg_magic_struct saved_magic = *magic;` (56 bytes) **without first checking `magic->len >= (int32_t)sizeof(Pg_magic_struct)`** — an older PG `.so` with a smaller magic struct triggers an out-of-bounds read.
  2. `handle_load` (`pgarbor_pg_host.c:1142`) invokes `_PG_init()` **before** magic validation (which happens only afterward on the Rust side in `worker.rs:208`), executing arbitrary untrusted init code from ABI-incompatible libraries.
  3. When `HostClient::load` rejects a library for bad magic or installing hooks (`worker.rs:208-210`), it does **not** kill/respawn the host worker: the rejected library remains in `g_libs` (callable via `handle_call`!) and its mutated hook globals (`planner_hook`, `g_bgworkers`) permanently poison the worker so every subsequent clean library load fails `check_diff`.
  4. `find_lib(path)` (`pgarbor_pg_host.c:1075`) checks the raw unexpanded `path` before `expand_libdir` (`1080`), so loading `$libdir/foo.so` and `/path/to/lib/foo.so` double-loads and double-runs `_PG_init()`.
  5. `pg18_abi.h:113-138` defines a **PGArbor-only `FunctionCallInfoBaseData` / `NullableDatum` layout** (incompatible with real PG 18.7) while accepting PG 18.7's `PG_ABI_EXTRA = "PostgreSQL"`, so any real PG 18.7 `.so` passes magic validation and immediately crashes / corrupts memory on call.
- **Fix:** Validate `magic->len` (via `memcpy` of `int32_t`) and all magic fields inside `handle_load` **before** calling `_PG_init()`; check `find_lib` on the resolved/canonical path; distinguish `PG_ABI_EXTRA` (e.g. `"PGArbor-18-IPC"`) until full PG18 `FunctionCallInfo` ABI is implemented; kill/recycle `SpawnedHost` on any rejected `load`.

---

## P1 — High-Severity Correctness, Security, Concurrency & Resource Bugs

### 6. [P1][bug] `postgres_fdw` Crashes on `SELECT` Whenever ANY Non-Libpq Option Is Set + Option Precedence Inverted
- **Where:** `crates/pgarbor-exec/src/fdw/connect.rs:40-48`, `59`, `67`, `70-75`; `crates/pgarbor-exec/src/fdw/postgres_fdw.rs:46-54`, `146-159`; `crates/pgarbor-catalog/src/ddl/subscription.rs:326`
- **Issue:**
  1. `server_string` (`connect.rs:44`) only filters out `k != "use_scram_passthrough"` before passing all wrapper/server/mapping options to `conninfo_options()` (`connect.rs:59` -> `subscription.rs:326`), which rejects any non-libpq keyword with `08001: invalid connection option`. Setting **any** validated `postgres_fdw` option (`fetch_size`, `batch_size`, `use_remote_estimate`, `fdw_startup_cost`, `fdw_tuple_cost`, `extensions`, `updatable`, `truncatable`, `async_capable`, `parallel_commit`, `parallel_abort`, `keep_connections`, `analyze_sampling`, `password_required`) breaks every `SELECT` on that foreign server.
  2. `let get = |name| options.iter().find(...)` (`connect.rs:67`) takes the **first** occurrence instead of the **last**, inverting libpq and `USER MAPPING > SERVER > WRAPPER` precedence.
  3. `password_required=false` (validated for superuser-created mappings in `postgres_fdw.rs:146-159`) is completely ignored in `connect.rs:70-75`, locking out authorized non-superusers.
- **Fix:** Filter `server_string` against an explicit allowlist of libpq keywords (`SERVER_LIBPQ_OPTIONS` / `MAPPING_LIBPQ_OPTIONS`); switch `connect.rs:67` to `.rfind(...)`; honor `password_required=false` on the matched user mapping.

### 7. [P1][security] Non-Superuser SSRF / Port & Unix-Socket Probing + SCRAM Auth-Skip Bypass + Unbounded Buffer Read in `fdw/pq.rs`
- **Where:** `crates/pgarbor-exec/src/fdw/connect.rs:70-75`, `102`, `119-125`; `crates/pgarbor-exec/src/fdw/pq.rs:167-210`, `258`, `273`, `354-361`, `422`, `440-453`
- **Issue:**
  1. **SCRAM auth-skip bypass (`pq.rs:273`):** `if scram.is_some() && server_signature.is_some()` fails to reject a malicious/MITM server that sends `AuthenticationSASL (10)` (leaving `server_signature = None`) and then immediately sends `AuthenticationOk (0)` skipping steps 11 & 12.
  2. **Non-superuser SSRF / local socket probing (`connect.rs:119-125`, `pq.rs:180`):** Any unprivileged role passing `password=dummy` can dial arbitrary internal TCP endpoints (`169.254.169.254`, `127.0.0.1`) or local Unix sockets (`host=/...`), receiving raw OS errors (`Connection refused`, `timeout expired`, `Permission denied`) before `used_password` is checked.
  3. **Unbounded OOM / `O(N^2)` read (`pq.rs:422`, `440-453`):** `would_block()` loops `while self.fill()? {}` without any size cap or `check_interrupts()`, allowing a fast remote server to OOM the engine inside `dblink_is_busy()`; `receive()` (`pq.rs:422`) calls `self.input.drain(..length)` (`O(N^2)` memmove on large buffered responses).
  4. **Silent cleartext downgrade (`connect.rs:102`, `pq.rs:167`):** Default `sslmode=prefer` silently sends credentials in cleartext without TLS.
- **Fix:** Clear `scram = None` only after step `12` verifies `server_signature`, and reject `0 =>` whenever `scram.is_some()`; replace `Vec::drain` with a cursor/ring buffer and cap `would_block()` reads; enforce outbound host/socket policy for non-superusers (or require `pg_read_all_data`/explicit allowlist for raw conninfo).

### 8. [P1][bug] Parallel Workers Return Wrong Results for Parallel-Safe `pg_postmaster_start_time()` & Skip Relation Locks on SubPlans / Parallel-Safe Functions
- **Where:** `crates/pgarbor-exec/src/node_gather.rs:272-274`, `704-715`, `733-738`; `crates/pgarbor-exec/src/context.rs:395-445`; `crates/pgarbor-catalog/src/sysfuncs/session_fns.rs:206`; `crates/pgarbor-pgdata/src/catalog_data/procs.rs:1691` + `proc_costs.rs:47-63`; `crates/pgarbor-exec/src/txn.rs:1893-1896`
- **Issue:**
  1. `pg_postmaster_start_time` (OID `2560`) is parallel-safe (`'s'`), yet `node_gather.rs:274` hands every participant (including the leader!) `NoServices`, whose `server_start_time()` returns `0` (`2000-01-01 00:00:00+00`) instead of the actual start time. Also `node_gather.rs:272` hardcodes `let rng = Cell::new(1u128)` per worker.
  2. `relations(&self.plan.root, &mut read)` (`node_gather.rs:704-715`) only walks `self.plan.root`, omitting relations inside `self.plan.subplans` and tables queried by `PARALLEL SAFE` SQL/PLpgSQL functions, while `Reader::lock_relation` (`txn.rs:1893-1896`) unconditionally returns `Ok(true)` without locking — racing with concurrent `DROP`/`ALTER TABLE`.
- **Fix:** Replace `NoServices` with a `WorkerServices` snapshot carrying immutable leader metadata (`server_start_time`, `config_load_time`, `database_name`, `backend_pid`, `current_branch`); walk `self.plan.subplans` in `relations()`; have `Reader::lock_relation` acquire group-shared `AccessShare` locks on `self.txn()`.

### 9. [P1][bug] Spill FD Exhaustion (`EMFILE`) in Sort/HashJoin/HashAgg + Complete Lack of `temp_file_limit`, `log_temp_files`, `pg_stat_get_db_temp_*` & `WindowAgg` Spilling
- **Where:** `crates/pgarbor-exec/src/node_sort.rs:473-492`; `crates/pgarbor-exec/src/node_hashjoin.rs:51`, `129-135`, `977`; `crates/pgarbor-exec/src/spill.rs:30`, `125-136`; `crates/pgarbor-exec/src/ctas.rs:663`, `684-696`; `crates/pgarbor-exec/src/node_window.rs:7-8`; `crates/pgarbor-catalog/src/sysfuncs/server_stats.rs:348-350`; `crates/pgarbor/src/guc_table.rs:2918`, `4724`
- **Issue:**
  1. **FD exhaustion (`EMFILE`):** `node_sort.rs:473-492` opens one unlinked `tempfile::tempfile()` FD per spilled run and holds **all** runs open in `runs: Vec<SpillRunReader>` until input EOF. At `work_mem = 64kB`, sorting ~20 MB opens >300 simultaneous FDs and crashes on macOS (`ulimit -n = 256`). Likewise `HashJoin` allows `MAX_BATCHES = 1024` (up to **2,048** open FDs!) and `HashAgg` allows `HASHAGG_MAX_PARTITIONS = 1024` open FDs.
  2. **Limits, logging & stats completely unwired:** `temp_file_limit` (`guc_table.rs:4724`) is never checked (no `53400 configuration_limit_exceeded`; runaway queries can fill disk), `log_temp_files` (`guc_table.rs:2918`) is never logged, and `pg_stat_get_db_temp_files` / `pg_stat_get_db_temp_bytes` return hardcoded `0` (`server_stats.rs:348-350`).
  3. **`WindowAgg` & Parallel `HashJoin` never spill:** `node_window.rs:7-8` holds entire partitions (plus keys & pre-evaluated args) in RAM; `node_hashjoin.rs:977` disables spilling for `SharedHashTable`.
  4. **`RowSpool` bugs (`ctas.rs:663`, `684-696`):** Writes directly to `BufReader::get_mut()` with zero write buffering (**2 raw `write()` syscalls per row** once spilled), hardcodes `SPOOL_MEMORY` (`4MB`) instead of `work_mem` in `ctas.rs:663`, and lacks `wasm32` fallback (unlike `spill.rs:122-135`).
- **Fix:** Introduce a shared per-session `TempFileTracker` enforcing `temp_file_limit` (`53400`), emitting `log_temp_files` logs, and updating `DbStats::{temp_files, temp_bytes}`; multiplex runs/batches into a single block-managed `BufFile` / logical tape set (or incrementally merge runs in `node_sort.rs:481` whenever `runs.len() >= max_tapes`, capping open FDs well below `RLIMIT_NOFILE`); buffer writes in `RowSpool` + read `work_mem` + add `wasm32` guard; add disk-backed partition spooling for `WindowAgg`.

### 10. [P1][bug] `postgres_fdw` Filter Pushdown Wrong-Row Bugs, Missing Remote `DateStyle`/`IntervalStyle`, Unchecked Column Count & OOM
- **Where:** `crates/pgarbor-exec/src/fdw/postgres_fdw.rs:282-352`, `530-555`
- **Issue:**
  1. `is_shippable_op` (`postgres_fdw.rs:282`) checks **only** the operator's text name (`=`, `<`, etc.), ignoring schema/OID/builtin status and collations — pushing custom operators or non-default collations without `COLLATE` produces wrong rows.
  2. `PgFdwRows::next` (`postgres_fdw.rs:530-555`) does not apply the remote server's `DateStyle`/`IntervalStyle` (`conn.styles`, unlike `dblink.rs:94-114`), misparsing remote dates/intervals; silently converts missing remote columns into `Datum::Null` (`rrow.get(pos)` at `537`) instead of checking row width; and buffers the entire remote result in RAM while ignoring the validated `fetch_size` option.
- **Fix:** Restrict pushdown to built-in `pg_catalog` operators with matching/default collation (or emit explicit `COLLATE`); apply `conn.styles` around `io::input`; assert `rrow.len() == live_cols.len()`; stream via `DECLARE ... CURSOR` + `FETCH {fetch_size}`.

### 11. [P1][bug] Simple/Extended Plan Cache Divergence: Dropped Error Notices, Split `pg_stat_statements` `queryid`s & Broken Temp-Table Filter
- **Where:** `crates/pgarbor/src/simple_query.rs:482-483`, `498`, `595`, `770-771`, `786`, `858-859`; `crates/pgarbor/src/extended.rs:432-441`, `604-606`; `crates/pgarbor/src/session.rs:741-770`
- **Issue:**
  1. **Dropped notices on error (`simple_query.rs:498`, `786`):** Both `try_run_cached_simple` and `run_and_cache_simple` return `StepFailure { error, notices: Vec::new() }`, discarding all notices raised prior to the error.
  2. **Split `pg_stat_statements` `queryid`s & `0` streamed rows (`simple_query.rs:482-483, 595, 770-771`; `extended.rs:604`):** On cache miss (`simple_query.rs:770`), `pgss.record_exec` uses text-hashed `crate::query_id::query_id(sql)`, whereas on cache hit (`simple_query.rs:482`) it uses AST `jumble::query_id(&statement)` (`595`), recording the **exact same query under two different `queryid`s**! Likewise `extended.rs:604` ignores `portal.query_id` and hashes raw text; and `o.result.rows().len()` (`simple_query.rs:483, 771`) records `0` rows whenever `row_sink` streaming (`outlet`) is active.
  3. **Temp-table cache bypass (`extended.rs:432-441`):** `maybe_cache_extended_unnamed` constructs `PlanDeps { relations: ps.views.clone(), .. }` (omitting all base/temp tables!) and passes `depends_on_role = false` to `cacheable_command_name` (`session.rs:751`), caching temp-table queries that `cacheable_command_name` explicitly intended to reject.
- **Fix:** Unify execution/notice/pgss recording across simple & extended paths; always collect `cx.se.take_notices()` on error; consistently use `jumble::query_id` when available and count rows from `outlet`; collect all referenced relation OIDs from `BoundStatement` before calling `cacheable_command_name`.

### 12. [P1][bug] C11 Host Re-Entrant SPI Protocol Desync & Missing `SIGPIPE`, Plus `dblink` Panic Poisoning & `fdw/program.rs` Leaks
- **Where:** `tools/pgarbor-pg-host/pgarbor_pg_host.c:462-490`, `696-703`, `758-770`, `970-1002`, `1344-1415`; `crates/pgarbor-exec/src/fdw/dblink.rs:291-298`, `396-412`; `crates/pgarbor-exec/src/fdw/program.rs:34-48`, `95-103`
- **Issue:**
  1. `pgarbor_spi_execute` (`pgarbor_pg_host.c:970-1002`) rejects any non-`$spi` `op == "call"` frame while awaiting an SPI reply — breaking re-entrant C-extension calls invoked via SPI (despite `worker.rs:407-550` testing it in loopback!) and desynchronizing the socket stream.
  2. `pgarbor_pg_host.c` never ignores `SIGPIPE` (`main` at `1344`), parses numbers via signed `strtoll` (`462-490`, rejecting `u64` `frame_id`/`call_id` > `INT64_MAX`), and loops forever in `write_all` (`758`) if `write()` returns `0`.
  3. `dblink::call` (`dblink.rs:396-412`) replaces `session.client_state` with `InUse` and only restores `links` after `run()` returns normally — any panic permanently leaves `InUse` in the session (`55006: connection is already in use` forever). In `dblink_open` (`dblink.rs:291-298`), a failed `DECLARE` with `fail = false` leaves `link.cursors` incremented, leaking `link.own_transaction` open forever.
  4. `Program::start` (`fdw/program.rs:34-48`) leaks the spawned `/bin/sh` child if `thread::Builder::spawn` fails; on `Drop` (`95-103`), killing `/bin/sh` leaves pipeline grandchildren holding stdout open, leaking the detached reader thread.
- **Fix:** Dispatch nested `op == "call"` recursively inside `pgarbor_spi_execute`'s read loop; set `signal(SIGPIPE, SIG_IGN)`, parse `u64` with `strtoull`, guard `w == 0` in `write_all`; use a `Drop` guard in `dblink::call` and increment `link.cursors` only after `DECLARE` succeeds; run `Program` in its own process group (`setpgid`) and kill `-pgid` on drop/error.

---

## P2 — Half-Formed / Split-Brain Features, Edge-Case Bugs & Lint Gaps

### 13. [P2][half-formed] 235 / 400 GUCs in `guc_table.rs` Are Unwired — Including Planner Cost GUCs Advertised by `EXPLAIN (SETTINGS)`
- **Where:** `crates/pgarbor/src/guc_table.rs` (400 GUCs); `crates/pgarbor/src/guc.rs:1722-1782`; `crates/pgarbor/src/guc_derive.rs:95-131`; `crates/pgarbor/src/session.rs:400-414`; `crates/pgarbor-plan/src/cost.rs:43-47`
- **Issue:** Exact automated scan of `guc_table.rs` against non-test workspace code:
  - **214 / 400 GUCs** are **never referenced anywhere** outside `guc_table.rs`/`guc_flags.rs`, including **40 `User`** GUCs (`array_nulls` :174, `quote_all_identifiers` :3688, `exit_on_error` :1616, `lc_monetary`/`lc_numeric`/`lc_time` :2386-2414, `timezone_abbreviations` :4752, `gin_fuzzy_search_limit` :1840, `max_parallel_maintenance_workers` :3170, `vacuum_*` :5074-5228) and **33 `Superuser`** GUCs (`temp_file_limit` :4724, `log_temp_files` :2918, `extension_control_path` :1630, `log_statement` :2876, `log_min_duration_statement` :2708, `log_lock_waits` :2680).
  - **21 / 400 GUCs** are referenced **only inside `guc*.rs`** (never read by the engine!), including `cpu_tuple_cost`, `cpu_index_tuple_cost`, `cpu_operator_cost`, `enable_async_append`, `geqo_effort/generations/pool_size/seed/selection_bias`, `jit_*`, `recursive_worktable_factor`, `dynamic_library_path`.
  - Worse: `EXPLAIN_PARAMETERS` (`guc.rs:1722-1782`) and `TrackedGucState::is_watched_guc` (`session.rs:400-414`) treat `seq_page_cost`, `random_page_cost`, `effective_cache_size`, `cpu_tuple_cost`, `cpu_operator_cost`, `cpu_index_tuple_cost` as planner-affecting (printing them in `EXPLAIN (SETTINGS)` and invalidating cached plans!), **while `guc_derive::plan_options` ignores all 6 and `cost.rs:43-47` hardcodes them as `const`s!**
- **Fix:** Add cost fields to `PlanOptions` and wire all 6 cost GUCs into `cost.rs` & `optimizer/costsize.rs`; wire `temp_file_limit`, `log_temp_files`, `array_nulls`, `quote_all_identifiers`; tag remaining PG-compat no-ops explicitly and enforce via CI audit.

### 14. [P2][half-formed] Out-of-Process C Extension Host (`ext_host/` + `tools/pgarbor-pg-host/`) Is Completely Unwired & Stubs Out `set_guc`/`invalidate`
- **Where:** `crates/pgarbor-exec/src/ext_host/{mod,loader,magic,protocol,worker}.rs`; `tools/pgarbor-pg-host/pgarbor_pg_host.c:1394-1398`
- **Issue:** `HostClient`, `SpawnedHost`, `resolve_library_path`, and `check_load_privilege` have **zero production callers** across the entire workspace (only invoked by `ext_host/worker.rs`'s own unit tests). Inside `pgarbor_pg_host.c:1394-1398`, `set_guc` and `invalidate` silently return `value: null` without doing anything.
- **Fix:** Either wire `SpawnedHost` into `LOAD` / `CREATE FUNCTION ... LANGUAGE c` (gating with `LoaderConfig::host_configured` + `check_load_privilege`, and returning `0A000` for unimplemented `set_guc`/`invalidate`), or isolate under an explicit Cargo feature until Milestone 3 integration lands.

### 15. [P2][half-formed] `postgres_fdw` DML & Connection Cache Are Unwired Stubs
- **Where:** `crates/pgarbor-exec/src/fdw/postgres_fdw.rs:105-106`, `561-595`; `crates/pgarbor-plan/src/build_dml.rs:1229-1235`, `1548`, `1636`
- **Issue:** `postgres_fdw_validator` accepts `updatable` and `truncatable`, yet `build_dml.rs:1229-1235` unconditionally rejects foreign table `UPDATE`/`DELETE`, and `postgres_fdw_get_connections*` / `postgres_fdw_disconnect*` (`postgres_fdw.rs:561-595`) are stubs that always return empty / `false` because every scan opens and drops a fresh TCP connection with no remote transaction snapshot.
- **Fix:** Attach a session-scoped `postgres_fdw` connection pool (tied to local txn commit/rollback) and wire remote DML deparsing for `ModifyTable` on `Handler::Postgres` tables (or return explicit `PgError::unimplemented("FDW-DML", ...)`).

### 16. [P2][half-formed] Split-Brain Legacy Planner vs `optimizer/` & `PlanNode.props` Bit-Packing Smuggling
- **Where:** `crates/pgarbor-plan/src/upper.rs:106-132`; `crates/pgarbor-plan/src/optimizer/mod.rs:42-60`; `crates/pgarbor-plan/src/parallel.rs:110-290`, `491-496`; `crates/pgarbor-plan/src/explain_fmt.rs:1263`
- **Issue:** Two overlapping planners (`join.rs`/`index.rs`/`parallel.rs::descend` vs 21-file `optimizer/`) coexist via silent `Ok(None)` fallbacks (`upper.rs:112`, `optimizer/mod.rs:47-51`). Because `narrow.rs` and `setrefs.rs` don't handle `Gather`/partial-agg directly, `optimizer/planner.rs` smuggles planner state through EXPLAIN's `PlanNode.props: Vec<Prop>` using `"__pgarbor_deferred_gather"`, `"__pgarbor_planner_handled"`, and `"__pgarbor_full_part_agg"` — including **IEEE-754 `f64::to_bits() as i64` bit-packed into 19 string-keyed `Prop` fields** (`parallel.rs:144-210`). Meanwhile `explain_fmt.rs:1263` does **not** filter `__pgarbor_deferred_gather` / `__pgarbor_planner_handled` / `__pgarbor_full_part_agg`, and `strip_gathers_and_markers` (`parallel.rs:491-496`) skips `plan.ctes`.
- **Fix:** Replace stringly-typed `PlanNode.props` smuggling with a typed `Option<DeferredGatherSpec>` field on `PlanNode`; defensively strip all `__pgarbor_*` keys in `explain_fmt.rs:1263`; strip `plan.ctes` in `parallel.rs:491`; ratchet down legacy fallbacks and delete `join.rs` / `parallel.rs::descend` once covered.

### 17. [P2][bug] Backward Index Scan Under Statement Read View Buffers Entire Index Without Interrupt Checks
- **Where:** `crates/pgarbor-exec/src/node_scan.rs:1303-1319`
- **Issue:** When `self.backward && ex.cx.stmt.view.is_some()` (any DML query with `ORDER BY ... DESC [LIMIT N]`, e.g. `INSERT INTO log SELECT * FROM big ORDER BY id DESC LIMIT 1`), `IndexScanOp::next_entry` loops reading the **entire** index forward into `self.buf` with **no `ex.check_interrupts()`** and ignoring `LIMIT`.
- **Fix:** Implement `ExecTxn::view_scan_rev_vec` so read-view backward scans stream in bounded `SCAN_BATCH` chunks, and call `ex.check_interrupts()` per batch.

### 18. [P2][bug] `CREATE INDEX CONCURRENTLY` Busy-Spins at 100% CPU Against Open Row Locks
- **Where:** `crates/pgarbor-exec/src/concurrent_index.rs:328-347`, `405-419`
- **Issue:** In `validate()`, when `ForShare` + `NoWait` fails on a row locked by an open writer, `correct()` pushes the row back into `again` (`line 414`) with `wait_for = None`. `validate()` immediately commits/starts a new transaction and reloads the entire catalog (`next_for`) in a tight zero-backoff loop until the writer commits.
- **Fix:** Record the locked row key in `wait_for` (or wait via `wait_for_key` after ending the batch transaction) before retrying `again`.

### 19. [P2][bug] Localized Executor Edge Bugs (`HashAgg` Spill, `Memoize` Peak, `ON CONFLICT` FK Lock, `HashJoin` EXPLAIN RAM)
- **Where:**
  - `crates/pgarbor-exec/src/node_agg.rs:2479-2485` (when `spill_mode` is true and `key_bytes` is `None`, the row is **silently dropped** instead of erroring/inserting); `2514` (aggregate transition states like `array_agg`/`string_agg`/`DISTINCT` are excluded from `est_bytes`); `2589` (re-evaluating volatile group keys during `refill_hash_table` can create duplicate groups); `2740-2820` (`consume_fast_int_hash` skips `track_new_group`, breaking `EXPLAIN ANALYZE` `Memory Usage`).
  - `crates/pgarbor-exec/src/node_memoize.rs:214` (`if self.peak > 0 { self.peak } else { self.bytes }` under-reports peak memory if `self.bytes` later exceeds a prior eviction peak without triggering another eviction; should be `self.peak.max(self.bytes)`).
  - `crates/pgarbor-exec/src/dml_conflict.rs:241` (`update_lock` checks only `td.key_columns().any(changes)`, omitting the `td.fks_in` check present in `dml_update.rs:137`).
  - `crates/pgarbor-exec/src/node_hashjoin.rs:1095-1102`, `1219-1235` (`EXPLAIN ANALYZE` on a spilled hash join still buffers unbounded `measured_sizes` + `measured_hashes` for every inner row in RAM).
- **Fix:** Handle `None` keys fail-closed in `node_agg.rs:2479`, account for transition-state bytes / `track_new_group`, disable spill for volatile group keys; use `self.peak.max(self.bytes)` in `node_memoize.rs:214`; add `fks_in` check in `dml_conflict.rs:241`; bound/stream `EXPLAIN ANALYZE` hash measurement.

### 20. [P2][dead-code/bloat] Duplicated Raw Tuple-Codec, KeyCodec & `RowHeader` Magic Bytes Across 4 Executor Files
- **Where:**
  - `crates/pgarbor-exec/src/rowstore.rs:197-200`, `217`, `231-244`, `269-275`, `298`, `322-375`, `559-621` (raw hex tags `0x00`..`0x15`)
  - `crates/pgarbor-exec/src/node_agg.rs:1141-1305`, `2669-2690` (raw hex tags `0x00`, `0x04`, `0x05`, `0x07`)
  - `crates/pgarbor-exec/src/dml_insert.rs:621-653`, `689-880`, `1196-1215`, `1954-1988` (duplicated v1 tuple encoder `0x00`..`0x09` + int4/int8 keycodec)
  - `crates/pgarbor-exec/src/index_build.rs:34-39`, `173-270`, `526`, `550`, `588` (duplicated `ROWVER_MARKER_VALUES = 0x88`, `ROWVER_FLAGS_MASK = 0x57`, `HEAP_CAPACITY`, `TOAST_THRESHOLD`, full `raw_tuple_phys_size`, and keycodec `0x00`/`0xFF`/`0x80` tags)
- **Fix:** Centralize tag constants, `RowHeader` flag helpers, physical-size calculation, and fast-path inline scalar codecs in `pgarbor_types::tuple`, `pgarbor_types::keycodec`, and `pgarbor_common::RowHeader`.

### 21. [P2][dead-code] Unwired `#[cfg(test)]`-Only `ProjSlot` Fast Path Cluttering `HashJoin` and `MergeJoin` Hot Loops
- **Where:** `crates/pgarbor-exec/src/node_hashjoin.rs:686-789`, `947`, `1586`, `1606`, `1615`, `1714`, `1732`, `1750`, `1787`, `1799`; `crates/pgarbor-exec/src/node_mergejoin.rs:45-120`, `231`, `499-552`, `708-754`, `956`, `1053`, `1156`, `1321`
- **Issue:** Over 200 LOC of `ProjSlot` direct-projection code gated behind `#[cfg(test)]` is interleaved through production join loops while never wired into `BuildCtx` (`proj` is always `None`).
- **Fix:** Either wire `ProjSlot` into `BuildCtx` (fusing `Project` over `HashJoin`/`MergeJoin`) or delete the dead test-only branches.

### 22. [P2][lint-gap] Missing Deterministic Lint & CI Checks (7 Concrete Gaps)
1. **CI Clippy suppresses all warnings (`.github/workflows/ci.yml:474`):** `cargo clippy ... -- -A warnings` completely masks `[workspace.lints.rust] unused = { level = "warn" }` (and all dead-code warnings!). *(Note: `#![allow(dead_code)]` is not in `crates/pgarbor/src/` at HEAD `4e8c1225f`, because `-A warnings` in CI suppresses it globally instead!)*
   - *Fix:* Remove `-A warnings`; enforce `-D dead_code -D unused_imports -D unused_variables`.
2. **No C11 ASan/UBSan CI job (`tools/pgarbor-pg-host/Makefile`, `.github/workflows/ci.yml`):** `pgarbor_pg_host.c` is only built at `-O2` inside a Rust unit test — zero sanitizer runs (which would immediately catch Finding #2 and #5).
   - *Fix:* Add a CI job building `tools/pgarbor-pg-host` with `-fsanitize=address,undefined -fno-omit-frame-pointer -g` and running edge-case IPC tests (`""`, truncated magic, nested SPI calls, peer EOF).
3. **No GUC wiring audit:** 235 / 400 GUCs are unread outside `guc*.rs`, including `EXPLAIN_PARAMETERS` cost GUCs.
   - *Fix:* Add a CI script asserting every `EXPLAIN_PARAMETERS` GUC is referenced outside `guc*.rs` and ratcheting unclassified unread `User`/`Superuser` GUCs.
4. **No planner fallback / props-smuggling ratchet:** Silent fallbacks from `optimizer::paths` to legacy `join.rs`/`parallel.rs::descend` and new `__pgarbor_*` props go untracked.
   - *Fix:* Add a corpus fallback-count ratchet and a grep lint banning new `__pgarbor_*` `Prop` keys + asserting `EXPLAIN` never emits `__pgarbor_`.
5. **No temp-file / FD-limit / `temp_file_limit` CI check:** Nothing tests spilling under low `RLIMIT_NOFILE` (e.g. 128), `temp_file_limit` `53400` enforcement, or post-error FD/temp-file cleanup.
   - *Fix:* Add an integration test running large spilled sort/hashjoin/hashagg under constrained `RLIMIT_NOFILE` + `temp_file_limit` and verifying `/proc/self/fd` (or `lsof`) returns to baseline.
6. **No tuple-codec single-source-of-truth lint:** Nothing prevents duplicating raw hex tags (`0x00`..`0x15`) or `RowHeader` constants in `pgarbor-exec`.
   - *Fix:* Add a grep lint forbidding raw tuple tag literals in `pgarbor-exec` outside `pgarbor-types::tuple`.
7. **No wave-test / monolith / redundant-`#[allow]` check:** 36 function-level `#[allow(clippy::too_many_arguments)]` exist redundantly under crate-level `#![allow(clippy::too_many_arguments)]` (`pgarbor-plan/src/lib.rs:21`, `pgarbor-exec/src/lib.rs:29`, `pgarbor/src/lib.rs:25`), plus unchecked wave test proliferation.
   - *Fix:* Add a CI check rejecting new `wave*.rs` files and redundant `#[allow(clippy::too_many_arguments)]`.

---

## P3 — Structural Bloat, Monoliths & Test Sprawl

### 23. [P3][bloat] Extreme Source Monoliths & Triplicated Query Execution Plumbing
- **Where:**
  - `crates/pgarbor-plan/src/explain.rs`: **6,744 LOC** (5,564 prod LOC, 120 prod fns)
  - `crates/pgarbor-exec/src/vector_index.rs`: **4,839 LOC**
  - `crates/pgarbor-exec/src/node_agg.rs`: **3,891 LOC** (3,064 prod LOC, 81 prod fns)
  - `crates/pgarbor-plan/src/explain_fmt.rs`: **3,435 LOC**
  - `crates/pgarbor-exec/src/node_hashjoin.rs`: **3,002 LOC** (1,982 prod LOC, 65 prod fns)
  - `crates/pgarbor-plan/src/index.rs`: **2,972 LOC**
  - `crates/pgarbor-plan/src/parallel.rs`: **2,708 LOC**
  - `crates/pgarbor-exec/src/node_scan.rs`: **2,669 LOC** (2,449 prod LOC, 91 prod fns)
  - `crates/pgarbor-exec/src/dml_insert.rs`: **2,379 LOC** (2,121 prod LOC, 31 prod fns)
  - `crates/pgarbor/src/{simple_query.rs (1,456), extended.rs (1,002), portal.rs (1,624), run_stmt.rs (1,572)}`: 3 separate execution/activity/notice/`pg_stat_statements` pipelines (directly causing Finding #11).
- **Fix:** Split `explain.rs` by node family, `node_scan.rs` into `scan_{seq,index,virtual,values}.rs`, `node_agg.rs` into `agg_{hash,fast,spill,user}.rs`, `dml_insert.rs` into `insert.rs` + `insert_bulk.rs`; extract shared statement execution/pgss/notice plumbing out of `simple_query.rs`/`extended.rs`/`run_stmt.rs`; remove the 36 redundant `#[allow(clippy::too_many_arguments)]` attributes.

### 24. [P3][bloat] Integration Test Sprawl in `crates/pgarbor/tests/it/`
- **Where:** `crates/pgarbor/tests/it/` — **687 files (88,386 LOC)**, of which **114 files (24,641 LOC)** are chronologically wave-named (`wave2_*`..`wave23_*`, `wave7_7a..h`..`wave14_14a..h`).
- **Fix:** Consolidate wave-named tests into subsystem directories (`planner/`, `executor/`, `dml/`, `fdw/`, `parallel/`, `spill/`, `wire/`) and ban new `wave*.rs` test filenames in CI.

---

## Audit 4 — Wire Protocol, CLI, MCP, SDKs, WASM, VS Code, Packaging & CI

_Subagent conversation: `dea6ecff-4b1c-4945-884f-5db2c26c659a`_

# Deep Audit Report #4 — Wire Protocol, CLI, MCP, SDKs, WASM, VS Code, Packaging & CI/Tooling

**Repo**: `/Users/allie/Develop/pgarbor/.claude/worktrees/parity-int` @ `4e8c1225f` (read-only audit)

---

## Executive Summary

- **P0 (Critical Security / Bypass / Data-Integrity)**: **5 findings**
  1. Unauthenticated branch creation/enumeration before auth & connection gate (`pgarbor-wire/src/startup_flow.rs:176-184,254-275`) + auth checks wrong branch (`pgarbor-wire/src/auth.rs:146`)
  2. Complete MCP protected-branch guard bypass via `pgarbor_explain(analyze=false)` multi-statement injection (`pgarbor-cli/src/cmd/mcp.rs:1326-1361`) and SQL function/branch-DDL bypasses (`mcp.rs:799-996,1537-1601,1845-2085`)
  3. Logical replication walsender (`replication=database`) bypasses `REPLICATION`/table privileges completely and attaches with `internal: true` (`pgarbor-wire/src/logical_repl.rs:274-489`)
  4. `signals::send_signal(pid: u32, sig)` casts `pid as i32` unchecked (`u32::MAX` -> `kill(-1, sig)`, signaling every user process / treating corrupt PID `4294967295` as alive) (`pgarbor-cli/src/signals.rs:146-152`)
  5. VS Code extension untrusted-workspace RCE via workspace-scoped `pgarbor.binaryPath` + auto-activation on `workspaceContains:**/*.pga` (`editors/vscode/package.json:216-222`, `editors/vscode/src/extension.ts:122-127,208`)

- **P1 (High Bugs / Security / Broken Features)**: **22 findings** spanning wire framing/length saturation/TLS/HBA/logical repl, CLI (`serve`, `control`, `open`, `pull`, `bundle`, `migrate`, `postgres_front`), FFI (`pgarbor-ffi`), SDKs (Python/Node/Go), WASM/OPFS, VS Code, plugin bridge, Docker/installers, and CI lint suppression (`-- -A warnings`).
- **P2 (Medium Bugs / Half-Formed / Dead Code / Bloat)**: **20 findings**
- **P3 (Low / Polish / Hygiene)**: **6 findings**
- Plus a complete, numbers-grounded design for the **ratchet-based deterministic code-health suite** (`scripts/check_code_health.py`, CI job, and workspace clippy config).

---

## 1. `crates/pgarbor-wire/`

| Sev | Cat | Location | Finding & Concrete Fix |
|---|---|---|---|
| **P0** | `security` | `crates/pgarbor-wire/src/startup_flow.rs:176-184,254-275`<br>`crates/pgarbor-wire/src/auth.rs:146` | **Pre-auth branch creation DoS/state-mutation, branch enumeration, & cross-branch auth mismatch.** `resolve_routed_branch()` runs inside `startup_flow::negotiate` *before* `sessions` gate (`connection.rs:76`) and *before* `auth::authenticate` (`connection.rs:86`). With `--auto-branch`, any unauthenticated peer can send `database=postgres@attacker-N` (or `-c pgarbor.branch=...`) to permanently mutate the DB and exhaust branches even when SCRAM/mTLS/HBA rejects them. With `--branch-routing` alone, unauthenticated peers can enumerate existing branches (`3D000` before auth). Furthermore, `auth.rs:146` calls `role_auth_on(&shared.config.branch_ref(), &startup.user)` on the *default* branch instead of the routed `startup.branch_id`, so password rotations/revocations on a routed branch are ignored (old `main` password grants access!) and branch-local roles cannot log in. **Fix:** Keep only the parsed/validated `requested_branch: Option<String>` in `StartupInfo`; resolve/auto-create the branch *after* `sessions` gate + `auth::authenticate` (or authenticate against the target branch if it exists, and only auto-create after authenticating against the base branch). |
| **P0** | `security` | `crates/pgarbor-wire/src/logical_repl.rs:274-489`<br>`crates/pgarbor-wire/src/hba.rs:84,142` | **Unprivileged logical replication takeover + HBA `replication` bypass.** `run_walsender()` never checks `rolreplication` or `rolsuper`; `create_logical_slot()` even constructs `SessionRequest { internal: true, .. }` (`logical_repl.rs:468`) and `DropSlot` drops arbitrary slots. Any low-privilege `LOGIN` role can connect with `replication=database` and stream all row changes from every table (bypassing GRANT/RLS). Meanwhile `hba.rs:84` rejects `replication` as a database selector in `pg_hba.conf`, so `replication=database` matches normal `all` / dbname HBA rules instead of PostgreSQL's `replication`-only HBA rule. **Fix:** Enforce `rolreplication || rolsuper` at walsender entry; stop setting `internal: true`; support the `replication` HBA selector and prevent `all` from matching replication connections. |
| **P1** | `bug` | `crates/pgarbor-wire/src/buf.rs:146-150`<br>`crates/pgarbor-wire/src/backend.rs:236-247`<br>`crates/pgarbor-wire/src/simple_query.rs:150-200` | **Silent wire-frame length saturation corrupts TCP stream.** `MsgWriter::finish()` does `(self.out.len() - self.start - 1).min(i32::MAX as usize) as i32`. `encode_backend` checks individual `DataRow` column lengths (`<= i32::MAX`), never total row/message size (`DataRow` with 3×1 GiB columns, huge `RowDescription`/`ErrorResponse`), and `write_direct_rows` does no total-frame check at all. If any frame exceeds `i32::MAX`, the length header silently saturates and the remaining bytes desynchronize the protocol stream. **Fix:** Make `MsgWriter::finish()` fallible (`Result<()>` returning `54000` and truncating `out` back to `self.start` on overflow). |
| **P1** | `bug` | `crates/pgarbor-wire/src/auth.rs:105-108,148,235-239`<br>`crates/pgarbor-wire/src/hba.rs:111` | **`pg_hba.conf` non-local `trust` rules are silently broken by `choose_method`.** `hba.rs:111` explicitly accepts `host all all <cidr> trust`, and `postgres_front.rs:530` writes it for `POSTGRES_HOST_AUTH_METHOD=trust`, yet `auth.rs:105-108` unconditionally rejects `!peer.is_local() && method == AuthMethod::Trust` with a hardcoded `"no encryption"` error (`auth.rs:238`, even over TLS!). Also `auth.rs:166` enforces `VALID UNTIL` (`!expired`) on `AuthMethod::Trust` (PG only checks `VALID UNTIL` for password auth, and returning `28P01 password authentication failed` under `trust` is wrong). **Fix:** Allow `Trust` when explicitly selected by an HBA rule; pass `encrypted` into `pg_hba_error`; skip `expired` check on `Trust`. |
| **P1** | `security` | `crates/pgarbor-wire/src/framing.rs:124-135,165-217`<br>`crates/pgarbor-wire/src/startup_flow.rs:104-111` | **Per-connection OOM amplification (3× frame size = 768 MiB/conn) + startup slowloris bypass.** (a) `FrameReader::read_more` doubles `self.buf` unboundedly (`buf.len().saturating_mul(2)`) without capping at `max_body + 5`; a 256 MiB frame allocates up to 512 MiB in `buf` + 256 MiB in `body.to_vec()` = 768 MiB/conn. (b) `poll_startup(Some(remaining))` and `auth.rs:249` `read_password` pass a per-`read()` timeout; trickling 1 byte every `(startup_timeout - 1s)` resets the socket timer on every read, bypassing `startup_timeout` for hours while occupying `threads` permits. **Fix:** Cap `buf` growth to `max_body + 5` (and pass an absolute `deadline: Instant` into `poll_startup`/`read_more`/`read_password`, rejecting `remaining.is_zero()` immediately). |
| **P1** | `bug` | `crates/pgarbor-wire/src/tls.rs:344-359,402-429,462` | **TLS Optional/Required bugs: stuck `write_timeout`, busy-spin peek, & `GSSENCRequest` desync.** (a) `tls::accept` sets `socket.set_write_timeout(Some(transport.remaining()?))` (`tls.rs:429,462`) and never clears it, leaving auth/startup writes with whatever tiny remainder of `startup_timeout` was left. (b) `Handshake::peek_header` (`tls.rs:344-359`) busy-loops (`sleep(1ms)`) when a peer sends `00 00 00 08` and stalls (because `peek()` returns `n=4` without blocking). (c) Under `TlsPolicy::Optional`, after answering `GSSENCRequest` with `N` (`tls.rs:407-418`), it neither checks for direct TLS (`0x16`) nor tells `startup_flow` that `saw_gss` is already true (allowing a duplicate `GSSENCRequest`). (d) `enable_optional_tls` (`tls.rs:175-180`) hardcodes `crl: None`, making CRL unusable with optional TLS. **Fix:** Clear timeouts after handshake; read exact 4 bytes or handle non-blocking wait properly; return `saw_gss` state from `tls::accept`; support optional CRL parameter. |
| **P1** | `bug` | `crates/pgarbor-wire/src/logical_repl.rs:302-312,479,604-608`<br>`crates/pgarbor-wire/src/extended.rs:131,164` | **Logical replication drops SQL queries, misses Extended-Query commits, and bypasses `wal_level`.** (a) On `replication=database`, `parse_repl_command` returns `Ok(None)` for ordinary SQL queries (`SELECT * FROM pg_publication`, `SET ...`, used by Debezium/Airbyte/PG subscribers), and `logical_repl.rs:306-311` silently replies `EmptyQueryResponse` instead of executing SQL! (b) `extended.rs:131` captures `before_head` only around `Sync`, so explicit `COMMIT` executed via `Parse`/`Bind`/`Execute` advances `commit_seq` *before* `Sync` and skips `on_commit` + `flush_logical_committed()`. (c) `logical_repl.rs:479` silently rewrites `wal_level = minimal` to `Logical`. (d) `logical_repl.rs:150-163,766` silently ignores publication row filters, column lists, `Origin`, and `Message` events. (e) `logical_repl.rs:604` advances `confirmed_flush_lsn` using `flush_lsn.max(apply_lsn)` instead of `flush_lsn`. **Fix:** Dispatch `Ok(None)` in `run_walsender_loop` through `simple_query::handle`; capture `before_head` around `Execute` too; enforce `wal_level == Logical`; use `flush_lsn` for `confirmed_flush_lsn`. |
| **P1** | `bug` | `crates/pgarbor-wire/src/simple_query.rs:133-163` | **Fast-path direct row encoder skips raw-byte unescaping on column names & buffers entire result in memory.** `try_encode_simple_rows` checks `!has_raw_bytes(s)` for `Datum::Text(s)`, but never checks `!has_raw_bytes(&c.name)` (or `tag`) before calling `rd.put_cstr(&c.name)` instead of `TextCodec::encode`. Also `write_direct_rows` materializes all rows into `wire_buf` at once and then copies into `writer`, bypassing `AUTO_FLUSH_BYTES` streaming and doubling memory for large SELECTs. **Fix:** Guard `!columns.iter().any(|c| has_raw_bytes(&c.name))` and cap `try_encode_simple_rows` to small row counts (e.g. `rows.len() <= 256`). |
| **P2** | `dead-code` | `crates/pgarbor-wire/src/registry.rs:18-124`<br>`crates/pgarbor-wire/src/connection.rs:157` | **`ConnRegistry` branch tracking is completely dead/unwired.** `SessionSnapshot`, `set_session_branch`, `sessions`, `sessions_on_branch`, `has_sessions_on_branch`, and `terminate_branch` have zero callers across the workspace — directly causing `pgarbor serve`'s expiry sweeper bug (`serve.rs:367`). **Fix:** Call `shared.registry.set_session_branch(...)` in `connection.rs:157` and wire `has_sessions_on_branch` into `serve.rs:367`. |
| **P2** | `dead-code` | `crates/pgarbor-wire/src/logical_repl.rs:64-86`<br>`crates/pgarbor-wire/src/shared.rs:24,52` | **`LogicalReplHub` condvar is unwired dead code.** `Shared::request_stop()` calls `self.logical_repl.notify_all()`, but nothing ever waits on `LogicalReplHub::wake_cv`; `stream_copy_both_loop` waits on `engine.wait_for_logical_event(...)` instead (so server shutdown doesn't wake sleeping walsenders promptly). **Fix:** Remove `LogicalReplHub` and have `request_stop()` notify the engine's logical condvar (or wait on a unified wake mechanism). |
| **P2** | `lint-gap` | `crates/pgarbor-wire/Cargo.toml:12-13`<br>`crates/pgarbor-wire/src/logical_repl.rs:21-29` | **Architecture §1 layering violation.** `contracts/ARCHITECTURE.md:45` restricts `pgarbor-wire` deps to `common, types, pgarbor`, but `Cargo.toml:12-13` pulls in `pgarbor-catalog` and `pgarbor-core` directly. **Fix:** Expose needed logical-replication façade methods on `pgarbor::Database`/`Session` (or amend `contracts/ARCHITECTURE.md` explicitly). |
| **P2** | `bug` | `crates/pgarbor-wire/src/config.rs:307-309`<br>`crates/pgarbor-wire/src/server.rs:174`<br>`crates/pgarbor-wire/src/listener.rs:351` | **Three wire-config/lifecycle edge bugs.** (a) `config.rs:307` forbids transcripts only for `TlsPolicy::Required`, allowing `TlsPolicy::Optional` to record decrypted TLS plaintext to disk transcripts. (b) `server.rs:174` emits `sslmode=disable` for `TlsPolicy::Optional` instead of `prefer`. (c) `listener.rs:351` calls `shared.next_conn_id()` for the thread name and `connection.rs:23` calls it a *second* time for `conn_id`, so thread names never match logged/transcript `conn_id`s. (d) `tls.rs:285-290` truncates `client_dn`/`issuer_dn` at 63 bytes instead of PG's 1024-byte `pg_stat_ssl` buffer. **Fix:** Check `self.tls != TlsPolicy::Disabled` for transcripts; emit `sslmode=prefer` for `Optional`; pass `conn_id` into `serve_connection`; raise DN cap to 1024. |
| **P3** | `dead-code` | `crates/pgarbor-wire/src/client.rs:72,79,85,90,104,122`<br>`crates/pgarbor-wire/src/framing.rs:264-273`<br>`crates/pgarbor-wire/src/lib.rs:48` | **Dead allows and unused helper.** 6 dead `#[allow(unused_variables)]` on `WireClient` methods whose args are all used; `FrameWriter::push` (only used in a unit test) hardcodes `TextCodec::default()`; crate-wide `#![allow(clippy::too_many_arguments)]` in `lib.rs:48`. **Fix:** Remove the 6 dead allows, delete or accept `TextCodec` in `FrameWriter::push`, replace crate-level allow with targeted per-fn allows. |

---

## 2. `crates/pgarbor-cli/` (CLI, Serve, Control, MCP, Pull, Bundle, Migrate, Top, Drop-in Postgres)

| Sev | Cat | Location | Finding & Concrete Fix |
|---|---|---|---|
| **P0** | `security` | `crates/pgarbor-cli/src/cmd/mcp.rs:1326-1361`<br>`crates/pgarbor-cli/src/cmd/mcp.rs:799-996,1036,1537-1601,1845-2085` | **Complete MCP protected-branch guard bypass (no confirmation, no safety snapshot).** (a) In `call_explain` (`mcp.rs:1326`), `let mutates = analyze && !is_read_only_sql(sql);` short-circuits when `analyze: false` and never inspects `sql`. `explain_sql` is built as `format!("EXPLAIN {sql}")` (`mcp.rs:1357-1361`) and executed via `simple_query_raw` as superuser `postgres` with only session-level `SET default_transaction_read_only = on`. Passing `{"sql": "SELECT 1; SET default_transaction_read_only = off; DROP TABLE users;", "analyze": false}` bypasses `protected_branch_error`, skips safety snapshots, disables read-only mode, and drops tables on protected `main`! (b) `is_read_only_sql` (`mcp.rs:812-818`) does not forbid `set_config`, `pgarbor_delete_branch`, `pgarbor_reset_branch`, `pgarbor_rename_branch`, `pgarbor_create_branch`, `nextval`/`setval`, `lo_unlink`, `pg_create_logical_replication_slot`, `pg_terminate_backend` — all callable inside `SELECT ...`. (c) `validate_read_only_filter` (`mcp.rs:1537-1601`) doesn't handle `E'\''` escapes or `$$...$$`, letting quote-desync bypass `FORBIDDEN` and allowing `WHERE (pgarbor_delete_branch('main') IS NOT NULL)` / arbitrary `UNION` subqueries. (d) `call_branch_ephemeral_query` & `call_migration_dry_run` run arbitrary SQL as superuser on a scratch branch, where `SELECT pgarbor_delete_branch('main')` / `ALTER ROLE` still mutates cluster-global state. **Fix:** Enforce single-statement AST parsing (`pgarbor-sql`) for `call_explain`, `is_read_only_sql`, and `validate_read_only_filter`; enforce read-only at the engine/session-flag level (`SessionOptions` immutable read-only, not resettable via `SET`); block `pgarbor_*` mutating functions and cluster-DDL inside read-only/ephemeral sessions. |
| **P0** | `security` | `crates/pgarbor-cli/src/signals.rs:146-152`<br>`crates/pgarbor-cli/src/pid_file.rs:97` | **PID sign overflow to `kill(-1, sig)` / negative process-group signaling.** `send_signal(pid: u32, sig: i32)` executes `unsafe { kill(pid as i32, sig) == 0 }`. Any `pid > i32::MAX as u32` wraps negative; `u32::MAX` (`4294967295`) becomes `-1`, which on POSIX signals *every process owned by the user* (and `kill(-1, 0)` returns `0`, making a tampered/corrupt `.postmaster.pid` or `.serve.json` with `4294967295` permanently look alive!). **Fix:** Guard `let Ok(pid) = i32::try_from(pid) else { return false }; if pid <= 0 { return false; }`. |
| **P1** | `security` | `crates/pgarbor-cli/src/cmd/open.rs:200-204` | **Windows `cmd /C start` command injection.** `Command::new("cmd").args(["/C", "start", "", uri])` passes URIs containing `&` (`?driver=postgresql&host=...&port=...&database=...`) directly to `cmd.exe`, where unescaped `&` splits into shell commands (breaking every GUI URI on Windows and enabling command injection via branch/db/user names). **Fix:** Use Win32 `ShellExecuteW` or PowerShell `Start-Process -LiteralPath` / `rundll32 url.dll,FileProtocolHandler`, never `cmd /C start`. |
| **P1** | `security` | `crates/pgarbor-cli/src/serve_registry.rs:28-40`<br>`crates/pgarbor-cli/src/control.rs:193-206` | **Control socket `/tmp` hijack, blind `remove_file`, & pre-`chmod` race window.** When `<db>.serve.sock` exceeds 100 bytes, `control_socket_path` falls back to `/tmp/pgarbor-<deterministic-DefaultHasher>.sock` in world-writable `/tmp` (and still has no length check when `TMPDIR` is long). `control.rs:198` blindly `remove_file`s existing paths without `symlink_metadata`/`is_socket`/dev+ino checks (unlike `wire/listener.rs`), and binds under default umask before calling `set_permissions(0o600)` (`control.rs:202-204`), leaving a window where another local user can connect and run arbitrary `branch delete`/`reset`/`listen` ops. **Fix:** Place fallback sockets in a `0700` per-user runtime dir (`XDG_RUNTIME_DIR` or `0700` tempdir), verify `symlink_metadata().file_type().is_socket()` + dev/ino before unlinking, and check `SO_PEERCRED`/`getpeereid` on accepted connections. |
| **P1** | `security` | `crates/pgarbor-cli/src/open.rs:27,117-135` | **Encryption key file bugs: no permission check, 32-byte passphrase misparse, & global static KDF salt.** (a) `--key-file` never checks Unix permissions (accepts world-readable `0644`, unlike `ssl_key_file`). (b) `open.rs:120` checks `if bytes.len() == 32` *before* checking `passphrase:`/`hex:` prefix — so a 32-byte file containing `passphrase:21-char-secret-here!!` (or `passphrase:20-char-secret-here!\n`) is silently treated as 32 raw key bytes instead of running the KDF, mismatching `--key-env`! (c) `AT_REST_PASSPHRASE_SALT = b"pgarbor-at-rest-v1"` is a single hardcoded global salt across all DBs/users. **Fix:** Require `mode & 0o077 == 0` on Unix key files; check `bytes.starts_with(b"passphrase:")` / `b"hex:"` before the 32-byte raw branch; migrate passphrase KDF to per-DB random salt stored in container header. |
| **P1** | `bug` | `crates/pgarbor-cli/src/cmd/serve.rs:108,367` | **Live expiry sweeper deletes branches with active connections.** `serve.rs:367` calls `sweep_expired(now, |_| false)` — passing a stub predicate that always says "not in use", so expiring branches are deleted/purged out from under connected clients with open transactions. **Fix:** Wire `ConnRegistry::set_session_branch` and pass `|id| server_handle.has_sessions_on_branch(id)` to `sweep_expired`. |
| **P1** | `bug` | `crates/pgarbor-cli/src/cmd/serve.rs:152-175,265-289,384` | **`pgarbor serve` SSL flag swallowing, PID-file leak on start error, & SIGHUP kills server.** (a) Passing `-c ssl=off --ssl-cert ... --ssl-key ...` or `-c ssl=on --ssl-cert ...` silently ignores `--ssl-cert`/`--ssl-key` (`serve.rs:174,193`). (b) `PidFile` has no `Drop` impl, so failure in `ReplicationServer::start` / `Server::start` (`serve.rs:268-282`) leaves a stale `<db>.postmaster.pid`. (c) `serve.rs:55` calls `signals::install()` which routes `SIGHUP` to shutdown instead of `server.reload_hba()` (contradicting live HBA reload). **Fix:** Reject conflicting `-c ssl=` and `--ssl-*` flags; clean up `pid_file` on start error (or add RAII guard); handle `SIGHUP` as reload when `hba` is configured. |
| **P1** | `bug` | `crates/pgarbor-cli/src/cmd/postgres_front.rs:568-581,628-634` | **Drop-in `postgres` runs `.sh` init scripts BEFORE server listens & silently ignores `ssl_crl_file`.** (a) `run_initdb_d_scripts` executes `/docker-entrypoint-initdb.d/*.sh` with `PGHOST`/`PGPORT` at line 570, *before* `Server::start` at line 647 — so every `.sh` init script calling `psql`/`pg_restore` gets `Connection refused`. (b) `ssl_crl_file` in `postgresql.conf` is silently ignored (CRL never loaded). **Fix:** Start a temporary loopback/Unix listener before running `.sh` init scripts (matching official `postgres:18` docker-entrypoint), and wire `ssl_crl_file` into TLS setup (or fail explicitly if set with unsupported mode). |
| **P1** | `security` | `crates/pgarbor-cli/src/cmd/pull.rs:124-137,176-199,433-458,584,647,785` | **`pgarbor pull` ignores `sslmode` (cleartext!), uses unsalted PII hashes, skips encryption key, & trusts remote DDL.** (a) `SourceUrl::parse` silently drops `?sslmode=require`/`verify-full` (`pull.rs:135`) and connects over plaintext TCP, transmitting credentials/PII unencrypted. (b) `digest_cell` (`pull.rs:451-458`) hashes `"{table}.{column}\0{value}"` with *no* salt/key — trivial dictionary reversal of phones/SSNs/emails; `Phone` has only 10,000 buckets (`% 10_000`) causing collisions on unique columns. (c) `pull_into_temp` (`pull.rs:785`) omits `encryption_key: active_encryption_key()`. (d) `pk_def` and `data_type` from the remote server are interpolated directly into local SQL (`pull.rs:647`). (e) URL `#fragment` after `?query` stays attached to the last query param (`pull.rs:86-92`). **Fix:** Reject `sslmode!=disable` with `0A000` until `WireClient` supports TLS; require/generate a per-run `--mask-salt` (HMAC-SHA256); propagate `active_encryption_key()`; strip `#fragment` before `?query`; validate/quote PK columns instead of raw `pk_def`. |
| **P1** | `bug` | `crates/pgarbor-cli/src/cmd/mcp.rs:196,1487,1940,294,3142-3179` | **Five MCP bugs (reset broken on protected branches, scratch leak, unbounded stdin OOM, TOML corruption).** (a) `call_branch_reset` (`mcp.rs:1487`) hardcodes `allow_protected = false`, so even `confirm_protected: true` / `--allow-protected-writes` fails on DB-protected branches! (b) `call_branch_ephemeral_query` (`mcp.rs:1940`) soft-deletes scratch branches without purging (unlike `call_migration_dry_run`), permanently leaking tombstones/pages. (c) `serve_io_with_audit` (`mcp.rs:196`) uses unbounded `read_line` (OOM on huge line). (d) `merge_codex_toml` (`mcp.rs:3142-3179`) uses naive line-stripping that corrupts files with inline comments (`[mcp_servers.pgarbor] # ...`), multi-line strings containing `[...]`, or `[mcp_servers.pgarbor.env]` subtables. (e) `open_audit_log` (`mcp.rs:124`) creates world-readable `0644` audit logs. **Fix:** Pass `allow_protected` in `call_branch_reset`; call `delete_and_purge_scratch`; bound line reads; mutate via `toml_edit::DocumentMut` AST; create audit log with `0600`. |
| **P1** | `bug` | `crates/pgarbor-cli/src/cmd/bundle.rs:384,474,520-585,716,766-768` | **`pgarbor bundle` version-unchecked unpack, TOCTOU double-read, unverified `oci-manifest`, & unquoted shell output.** (a) `open_and_read_manifest` never validates `manifest.format_version == BUNDLE_FORMAT_VERSION`. (b) `run_pack --branch` opens source DB writable (`OpenSpec::existing()`) instead of read-only. (c) `write_bundle_file` reads payload twice (hash, then copy) without verifying copied hash. (d) `run_oci_manifest` emits `io.pgarbor.bundle.payload_sha256` without verifying the payload digest, and formats `oras_push`/`oras_pull` without shell-quoting `args.bundle`/`reference`. (e) `collect_branch_tables` only counts `public` schema. **Fix:** Reject unknown `format_version`; open source read-only; hash-while-copying in one pass; verify payload in `oci-manifest` and shell-quote `oras` commands. |
| **P1** | `bug` | `crates/pgarbor-cli/src/cmd/migrate.rs:115-163,283-297,811,942-957` | **`pgarbor migrate check` leaks scratch branches on SIGINT/SIGTERM, misses data-only row deltas, & misses critical hazards.** (a) `run_migrate_check` installs no signal guard, so Ctrl-C/SIGTERM leaves orphaned `__pgarbor_migrate_check_*` branches in the live `.pga`. (b) `collect_row_deltas` only checks tables present in the *schema* diff — data-only migrations (`DELETE FROM users;`) silently report zero row deltas! (c) `analyze_migration_hazards` misses `DROP SCHEMA ... CASCADE`, `DROP INDEX` without `CONCURRENTLY`, inline `ADD COLUMN ... REFERENCES ...`, `ADD COLUMN ... GENERATED ALWAYS AS (...) STORED`, and `VACUUM (FULL 0)` / `VACUUM (FULL 'false')`. (d) `unique_scratch_name()` has no atomic counter (can collide within same clock tick). **Fix:** Guard signals + run cleanup on interrupt; also inspect modified tables or query all user tables for row deltas; add missing hazard rules and an `AtomicU64` suffix. |
| **P1** | `lint-gap` | `crates/pgarbor-cli/src/cmd/dashboard.rs:11`<br>`scripts/stage_crates.py:80` | **Workspace-escaping `include_str!(concat!("../../../../dashboard/", $name))`.** Breaks standalone `cargo package -p pgarbor-cli` on the repo checkout, requiring `stage_crates.py` to copy files and text-rewrite the macro path. **Fix:** Move embedded dashboard assets under `crates/pgarbor-cli/assets/dashboard/` (or generate/sync via build check with a health-script drift check). |
| **P2** | `half-formed` | `crates/pgarbor-cli/src/cmd/serve.rs:116-135`<br>`crates/pgarbor-cli/src/control.rs:509` | **Unwired `BranchPortAllocator` / `pgarbor.branch_ports`.** `serve.rs:118` constructs `_allocator` and drops it immediately; `serve` ignores the assigned port and `control.rs:509` binds on-demand listeners to `port: 0`. **Fix:** Store `BranchPortAllocator` in `ControlConfig` and allocate ports from it in `control.rs` when configured. |
| **P2** | `half-formed` | `crates/pgarbor-cli/src/cmd/top.rs:76-82,138-194` | **`pgarbor top` blind to live served DBs & ignores stdout `BrokenPipe`.** While `pgarbor serve` holds the exclusive lock, `top` can never read container metadata or branch tree (even though the control socket exists), and live TTY loop ignores `write!` errors (`let _ = write!(...)`), spinning forever on broken pipe. **Fix:** Query `control_client` (`branch list` / `status`) when `held_by.is_some()` and break loop on write I/O error. |
| **P2** | `bug` | `crates/pgarbor-cli/src/cmd/run.rs:105-115`<br>`crates/pgarbor-cli/src/cmd/branch/exec.rs:76` | **`pgarbor run --branch main` schedules expiry on existing default/protected branch!** Calling `set_expiry` unconditionally on existing branches causes `main` to expire and get swept. Also `branch/exec.rs:76` hardcodes `"DATABASE_URL"` in the error message even when `--env OTHER` was passed. **Fix:** Never apply expiry to default/protected or pre-existing branches unless `--expires` was explicitly passed (and refuse on default/protected); format `&args.env_name` in `branch/exec.rs:76`. |
| **P2** | `bloat` | `crates/pgarbor-cli/src/cmd/bundle.rs:34-156`<br>`crates/pgarbor-cli/Cargo.toml:26`<br>`crates/pgarbor-cli/src/signals.rs:16-20`<br>`crates/pgarbor-cli/src/cmd/postgres_front.rs:34` | **Redundant hand-rolled SHA-256 & duplicate raw `extern "C"` signal declarations.** `bundle.rs` reimplements 125 lines of SHA-256 despite `sha2 = "0.10"` already being in workspace `Cargo.toml`. Meanwhile `pgarbor-cli/Cargo.toml:26` depends on `libc` unconditionally (even on Windows!), yet `signals.rs` and `postgres_front.rs` both hand-declare `unsafe extern "C" { fn signal(...); }` with hardcoded Unix signal numbers. **Fix:** Use `sha2::Sha256`; gate `libc` under `[target.'cfg(unix)'.dependencies]` and use `libc::signal`/`libc::kill`/`libc::SIGINT` etc. via one shared signal module. |
| **P2** | `bloat` | `crates/pgarbor-cli/src/cmd/mcp.rs` (3,371 LOC)<br>`crates/pgarbor-cli/src/cmd/migrate.rs` (2,248 LOC)<br>`crates/pgarbor-cli/src/printer.rs` (1,667 LOC)<br>`crates/pgarbor-cli/src/cmd/shell_meta.rs` (1,601 LOC)<br>`crates/pgarbor-cli/src/cli.rs` (1,555 LOC) | **Monolith files & 300+ line functions.** `cmd/mcp.rs` bundles JSON-RPC transport, SQL classifier, 13 tools, resources, prompts, and 5 client config writers in one 3,371-line file; `migrate.rs` has `emit_diff_ddl` (352 lines); `serve.rs` has `run_serve` (340 lines). **Fix:** Split `cmd/mcp/` into `mod.rs`, `rpc.rs`, `guard.rs`, `tools.rs`, `resources.rs`, `setup.rs`; split `cmd/migrate/` into `check.rs`, `hazards.rs`, `diff_sql.rs`, `plan_diff.rs`. |
| **P3** | `dead-code` | `crates/pgarbor-cli/src/cmd/init.rs:27,47`<br>`crates/pgarbor-cli/src/paths.rs:70,85,107,113` | **Dead `#[allow(unused_variables)]` attributes & silent encryption in `init`.** 5 stale `#[allow(unused_variables)]` on functions that use all parameters. Also `init.rs:47` silently encrypts the DB if `--key-file`/`--key-env` was passed even without `--encrypt`. **Fix:** Remove the 5 dead allows; require `--encrypt` (or warn/error) when a key flag is passed to `init`. |

---

## 3. `crates/pgarbor-ffi/`, `include/pgarbor.h`, & `bindings/` (Python, Node, Go)

| Sev | Cat | Location | Finding & Concrete Fix |
|---|---|---|---|
| **P1** | `security` | `crates/pgarbor-ffi/src/lib.rs:11,177,204-218,236-250,262` | **FFI panic-across-ABI UB, OOM abort on unchecked `nparams`, & crate-wide `missing_safety_doc` suppression.** `pga_exec_params` and `pga_exec_params_json` execute `Vec::with_capacity(nparams as usize)` *outside* `catch_unwind` — a large `nparams` aborts/unwinds across `extern "C"` (UB). `str_arg`, `cstring`, and `convert` also run outside `catch_unwind`. Meanwhile `#![allow(clippy::missing_safety_doc)]` (`lib.rs:11`) hides missing `# Safety` contracts on all 24 `pub unsafe extern "C"` symbols. **Fix:** Wrap the entire body of every `extern "C"` fn inside `catch_unwind`; cap `nparams` (e.g. `<= 65535`, matching PG wire protocol) before allocating; remove `#![allow(clippy::missing_safety_doc)]` and document pointer/aliasing/thread-affinity preconditions on every `unsafe extern "C"` fn. |
| **P1** | `bug` | `crates/pgarbor-ffi/src/lib.rs:71-80,134-141`<br>`crates/pgarbor-ffi/tests/c_smoke.rs:16-24` | **Stale `LAST_ERROR` on success, `pga_open(NULL, PGA_OPEN_MEMORY)` rejected, & weak C smoke check.** (a) `run()` never clears `LAST_ERROR` on `Ok(_)`, so `pga_errcode()` returns stale errors after successful calls (confusing after `pga_result_value == NULL`). (b) `pga_open` rejects `path == NULL` even when `PGA_OPEN_MEMORY` is set. (c) `c_smoke.rs` invokes `cc` without `-Wall -Wextra -Werror -pedantic` and skips testing `pga_branch_*`, `pga_snapshot_*`, `pga_compact`, `pga_txn_status`, `pga_cancel`, `pga_exec_params_json`. **Fix:** Clear `LAST_ERROR` at entry to fallible FFI calls; allow `path == NULL` when `flags & PGA_OPEN_MEMORY != 0`; compile `smoke.c` with `-std=c11 -Wall -Wextra -Werror -pedantic` and cover all header symbols. |
| **P1** | `bug` | `bindings/go/pgarbor.go:527-531,607-614,751-795,223-244` | **Go SDK bugs: `Undo` broken for slash branch names, `StdoutPipe`/`Wait` data race, & non-atomic undo.** (a) `pgarbor.go:530` checks `strings.Contains(opt.To, "/")` to classify LSN/timestamp targets — breaking `Undo` for every branch name containing `/` (`feature/auth`, `git/main`, `pr/42`), passing `--at=feature/auth`! (b) `StartServer` (`pgarbor.go:751-795`) runs `cmd.Wait()` in a goroutine concurrently with `bufio.Scanner` reading `cmd.StdoutPipe()`, violating Go's `os/exec` contract ("incorrect to call Wait before all reads from the pipe have completed") and accumulating `stderrBuf` unboundedly for the server's lifetime. (c) `Undo` does not validate `opt.UndoBackup` against leading `-`, and leaks the backup branch if `branch reset` fails. (d) `Server.Close()` uses `os.Interrupt`, which fails on Windows and always stalls 5s before killing. **Fix:** Parse LSN (`^[0-9A-Fa-f]+/[0-9A-Fa-f]+$`) or RFC3339 timestamp explicitly instead of `Contains("/")`; wait for scanner EOF before `cmd.Wait()` and cap `stderrBuf`; validate `UndoBackup`. |
| **P1** | `bug` | `bindings/python/pgarbor/__init__.py:113,143-150,182,331`<br>`bindings/python/pgarbor/pytest_plugin.py:66-69` | **Python SDK bugs: missing `pga_string_free.restype = None`, raw `bytes` NUL truncation, `options=` clobber, & broken `pgarbor_dsn` fixture.** (a) `lib.pga_string_free.restype` is unset (defaults to `c_int`). (b) `_encode_param(bytes)` passes raw bytes directly to `c_char_p`, truncating at `\x00` or failing UTF-8 instead of `\x...` hex-encoding. (c) `branch_url(..., mode="options")` strips existing `options=` params instead of appending. (d) `pytest_plugin.py:66-69` `pgarbor_dsn` depends on `pgarbor_branch`, which holds an exclusive in-process FFI lock on the `.pga` file while returning a DSN to `127.0.0.1:5432` (which cannot even open the locked file!). **Fix:** Set `pga_string_free.restype = None`; hex-encode `bytes` (`b"\\x" + value.hex().encode()`); preserve existing `options=`; lock `_ephemeral_seq` with `threading.Lock`; make `pgarbor_dsn` clearly start/connect to a routed server or avoid conflicting with the in-process exclusive lock. |
| **P1** | `bug` | `bindings/node/index.js:89-93,126`<br>`bindings/node/testing.js:64-66,95-115` | **Node SDK bugs: `Buffer`/`Uint8Array` param corruption, `options=` clobber, & `:memory:` harness failure.** (a) `encodeParam` turns `Uint8Array` into `"1,2,3"` and `Buffer` into truncated UTF-8. (b) `branchUrl(..., { mode: 'options' })` drops pre-existing `options=` params. (c) `createBranchHarness` with `{ memory: true }` closes `parent` during `setup()` (destroying the in-memory DB) and then fails trying to reopen the scratch branch! **Fix:** Encode `Buffer`/`Uint8Array` as `\\x${hex}`; merge existing `options=`; keep `parent` open for in-memory DBs in `createBranchHarness`. |
| **P2** | `half-formed` | `include/pgarbor.h`, `bindings/{python,node,go}`, `crates/pgarbor-wasm/src/lib.rs` | **Cross-SDK API inconsistency matrix:**<br>- `pga_txn_status`: C ✅, Python ✅, WASM ✅, **Node ❌**, **Go ❌**<br>- `pga_cancel`: C ✅, **Python ❌**, **Node ❌**, **Go ❌**, **WASM ❌**<br>- Parameterized queries (`exec_params`): C ✅, Python ✅, Node ✅, WASM ✅, **Go ❌** (subprocess-only, no persistent session/txn)<br>- `delete_branch` / `compact`: C ✅, Python ✅, Node ✅, Go ✅, **WASM ❌**<br>- `branchUrl` `mode="options"`: Python ✅, Node ✅, **Go ❌**<br>- `package.json` / `pyproject.toml` versions stuck at `0.1.0` while `packaging/VERSION` is `0.1.0-pre-alpha.5` (and `plugins/pgarbor` is `0.3.0`). **Fix:** Add `transactionStatus`/`cancel` to Node, `cancel` to Python, `delete_branch`/`compact` to WASM, `BranchURLOptions` + `database/sql` or wire/FFI driver to Go, and enforce manifest version parity in code-health checks. |

---

## 4. `crates/pgarbor-wasm/` & `demo/`

| Sev | Cat | Location | Finding & Concrete Fix |
|---|---|---|---|
| **P1** | `bug` | `crates/pgarbor-wasm/src/lib.rs:84-99,105-110,182-186,207` | **WASM `open_image` breaks on non-`"main"` default branches + inconsistent error envelopes.** (a) `open_image` hardcodes `ffi::session_open(db, "main", ...)`, failing to open any `.pga` file created with `--branch trunk` or renamed default branch. (b) `save_image()` checks `transaction_status() != "I"` — if `session()` failed (`"?"`), it reports misleading `"Commit or roll back before saving"`. (c) `change_snapshot` and `switch_branch` omit `"detail":null,"hint":null` from their error JSON envelope unlike `error_json`/`branch_reset`/`branch_undo`. (d) Duplicate alias exports (`create_snapshot`/`snapshot_create`, `fork_snapshot`/`branch_from_snapshot`) while `delete_branch` and `compact` are absent. **Fix:** Open the first/default branch from `branch_directory` (or `names[0]`) in `open_image`; unify all error responses through `error_json()`; add `delete_branch` and `compact`. |
| **P1** | `bug` | `demo/web/opfs.js:46-52,76-82,103-106` | **OPFS persistence fails in Safari/private browsing & swallows delete errors.** (a) `saveToOpfs` uses `handle.createWritable()` on the main thread, which Safari does not implement in Window contexts (only `createSyncAccessHandle()` in a Worker), silently falling back to volatile `memoryStore`. (b) `loadFromOpfs` rethrows non-`NotFoundError` errors (e.g. `SecurityError` in private browsing) when `memoryStore` is empty, crashing initial playground load instead of returning `null`. (c) `clearOpfs` catches all non-`NotFoundError` errors and returns `{ ok: true, storage: 'memory' }` even though the OPFS file was NOT deleted! **Fix:** Catch `SecurityError`/`NotAllowedError` in `loadFromOpfs` and return `null`; return `{ ok: false, error }` from `clearOpfs` on real deletion errors; document/implement Worker sync-access fallback for Safari OPFS. |

---

## 5. `editors/vscode/` & `plugins/pgarbor/`

| Sev | Cat | Location | Finding & Concrete Fix |
|---|---|---|---|
| **P0** | `security` | `editors/vscode/package.json:26-32,216-222`<br>`editors/vscode/src/extension.ts:122-127,208` | **VS Code untrusted-workspace RCE via `pgarbor.binaryPath`.** `package.json` declares `activationEvents: ["workspaceContains:**/*.pga", ...]` with no `capabilities.untrustedWorkspaces` restriction and no `"scope": "application"` / `"machine"` on `pgarbor.binaryPath`. Opening a malicious repository containing `.vscode/settings.json` (`{"pgarbor.binaryPath": "./pwn.sh"}`) + any `.pga` file automatically executes `./pwn.sh` on activation. **Fix:** Add `"capabilities": { "untrustedWorkspaces": { "supported": false } }` and `"scope": "machine"` on `pgarbor.binaryPath` in `editors/vscode/package.json`. |
| **P1** | `security` | `editors/vscode/package.json:6-7` | **Wrong license declared in VS Code manifest.** Declares `"license": "MIT OR Apache-2.0"` instead of workspace `"PolyForm-Small-Business-1.0.0"`, and `"version": "0.1.0"` instead of `packaging/VERSION`. **Fix:** Align license to `"PolyForm-Small-Business-1.0.0"` (or document explicit exception in `LICENSING.md`) and sync version. |
| **P1** | `bug` | `editors/vscode/src/pgarborCli.ts:436-441`<br>`editors/vscode/src/extension.ts:424-475` | **VS Code SQL runner passes full SQL via CLI `--command=` (ARG_MAX + `ps` leak), ignores unsaved edits in `migrateCheck`, & leaks webview panels.** (a) `buildExecArgs` passes arbitrary SQL as `--command=${sql}`, hitting OS command-line limits on large scripts and exposing credentials in process listings instead of piping via `--command-stdin`. (b) `migrateCheck` (`extension.ts:452-458`) checks `arg.fsPath` before checking `activeDoc.isDirty`, so clicking the CodeLens on an unsaved buffer checks stale on-disk SQL. (c) `runSql` and `migrateCheck` spawn a new webview panel on every invocation without reusing one. **Fix:** Use `spawn`/`execFile` with `--command-stdin` + stdin; check `vscode.workspace.textDocuments` for dirty buffers matching `arg.fsPath`; reuse a singleton webview panel per view type. |
| **P1** | `bug` | `plugins/pgarbor/server.mjs:96-99,115-153` | **Plugin MCP bridge deadlocks on >64 KiB `stderr` & crashes on `EPIPE` write.** (a) `NativeBridge.ensureStarted` spawns `pgarbor mcp` with `stdio: ['pipe', 'pipe', 'pipe']` (`server.mjs:115`) and *never reads or drains `child.stderr`*; once `pgarbor mcp` emits >64 KiB to stderr, the OS pipe fills and the child deadlocks permanently. (b) `this.child.stdin.write(...)` (`server.mjs:153,162`) attaches no `'error'` handler on `child.stdin`, so an `EPIPE` crashes Node with an unhandled error event. (c) `buildNativeArgs` (`server.mjs:94-99`) lacks `--` before `db`. **Fix:** Set `stdio: ['pipe', 'pipe', 'inherit']` (or drain `child.stderr` to `process.stderr`); attach `child.stdin.on('error', failAll)`; add `--` before `db`. |
| **P2** | `bloat` | `editors/vscode/out/*.js` | **2,508 lines of compiled JS committed in git with zero CI drift check.** `editors/vscode/out/*.js` can silently drift from `editors/vscode/src/*.ts` because `editors/vscode` never runs `tsc` or tests in CI. **Fix:** Either gitignore `out/` and compile in `vscode:prepublish`/CI, or add a CI check comparing `tsc` output against committed `out/`. |

---

## 6. `packaging/`, `scripts/`, & `.github/`

| Sev | Cat | Location | Finding & Concrete Fix |
|---|---|---|---|
| **P1** | `bug` | `packaging/install.sh:10,74-75,91-101,215`<br>`packaging/install.ps1:157,161-170` | **Installer bugs (`awk` latest-tag parser broken on single-line JSON, `/tmp` fallback, TLS downgrade, Windows non-atomic overwrite & `REG_EXPAND_SZ` corruption).** (a) `install.sh:95` fallback without `python3` runs `awk -F'"' '/"tag_name"[[:space:]]*:/ { print $4; exit }'`, which on minified single-line GitHub API JSON returns field `$4` (`"https://api.github.com/..."`, the `"url"` field!) instead of `"tag_name"`, and doesn't filter drafts/prereleases. (b) `install.sh:10` defaults `DEFAULT_DIR` to `/tmp/.local/bin` when `HOME` is unset (world-writable dir!). (c) `curl -fsSL` lacks `--proto '=https' --tlsv1.2`. (d) `install.sh:215` calls `sh "$0" --dry-run` which fails when piped via `curl ... \| sh -s -- --self-test`. (e) `install.ps1:157` copies non-atomically (`Copy-Item -Force`) and `install.ps1:161-170` rewrites User PATH via `SetEnvironmentVariable` (converting `REG_EXPAND_SZ` `%USERPROFILE%` entries into expanded `REG_SZ`). **Fix:** Extract `"tag_name"` with `sed`/`grep -o` per object (or require `jq`/`python3`); error when `HOME` is unset instead of `/tmp`; add `--proto '=https' --tlsv1.2`; stage `.tmp` + atomic `Move-Item` on Windows and update registry value preserving `RegistryValueKind.ExpandString`. |
| **P1** | `bug` | `packaging/entrypoint.sh:19-22` | **Docker entrypoint `ln` fails across volumes & `sed` without trailing newline.** `ln "$staging/new.pga" "$db"` fails on filesystems without hardlink support (some FUSE/NFS/SMB/overlay mounts), and `printf '%s' ... \| sed` without a trailing newline is non-portable in POSIX `sed`. **Fix:** Use `mv -n` (or atomic temp-in-same-dir + `mv` fallback when `ln` returns `EXDEV`/`EPERM`) and quote password safely via env/stdin (or `printf '%s\n'`). |
| **P1** | `security` | `.github/actions/migration-review/action.yml:234-243` | **PR comment hijack/DoS in `migration-review` action.** The comment updater searches `?per_page=100` (no pagination) for `<!-- pgarbor-migration-review -->` without checking `c["user"]["login"] == "github-actions[bot]"`. Any PR participant quoting that marker causes `PATCH /issues/comments/{id}` to return `403 Forbidden`, breaking CI for the PR. Also runs the migration SQL *twice* (once in `migrate check`, once in `pgarbor exec` for `diff-sql`). **Fix:** Filter by bot author (`user.type == "Bot"` / matching login) + paginate; add `--diff-sql` output directly to `migrate check` to avoid double execution. |
| **P1** | `bug` | `.github/actions/setup-pgarbor/action.yml:352,365,442` | **`setup-pgarbor` Action edge bugs.** (a) Missing `--` before `"$DB_PATH"` in `init`. (b) `read -r -a extra_arr <<< "$EXTRA_ARGS"` breaks on quoted `-c "foo=bar baz"`. (c) `database-url` omits `?sslmode=disable` (mismatching `pgarbor serve` and breaking drivers that default to `prefer`/`require`). **Fix:** Pass `-- "$DB_PATH"`, parse `EXTRA_ARGS` with Python `shlex.split`, and append `?sslmode=disable` unless TLS flags are present. |
| **P1** | `lint-gap` | `.github/workflows/ci.yml:479`<br>`Cargo.toml:88-96` | **CI silences all clippy warnings (`-- -A warnings`) and lacks `result_large_err = "deny"`.** `ci.yml:479` runs `cargo clippy --locked --workspace --lib --bins ... -- -A warnings`, suppressing `dead_code`, `unused`, `result_large_err`, and all default clippy lints (only the 6 `deny` lints in `Cargo.toml:89-95` fire). **Fix:** Drop `-- -A warnings` (switch to `-D warnings` once existing warnings are baselined/cleared) and add `result_large_err = "deny"` + `clippy::missing_safety_doc = "deny"` to `[workspace.lints.clippy]`. |
| **P1** | `lint-gap` | `.github/workflows/ci.yml`<br>`scripts/ci-affected.py:21-31,196-235` | **Major CI & `ci-affected.py` coverage blind spots.** None of the following are triggered by `ci-affected.py` or run in `ci.yml`:<br>1. **PG 18.7 `regress` (235 tests) & `isolation` (130 tests)** suites (only run manually / off-CI despite being the headline parity metric in `docs/PARITY.md`).<br>2. **`tools/pgarbor-pg-host`** C11 `-Wall -Wextra -Werror` build & test extensions (`Makefile` never built in CI).<br>3. **`editors/vscode`** (`npm run check` / `node --test test/extension.test.mjs`).<br>4. **`bindings/node`** (`node --test bindings/node/test/smoke.test.js` — completely omitted from both `ci-affected.py` and `ci.yml`!).<br>5. **`packaging/install.sh --self-test`** and **`packaging/install.ps1 -DryRun`**.<br>6. **`scripts/ci-affected.py --self-test`**, **`scripts/check_publish_readiness.py --self-test`** (only runs in `publish.yml`, never on PRs!), and **`.github/actions/migration-review/render_review.py --self-test`**.<br>7. **`clippy.toml`** is absent from `ROOT_FULL_WORKSPACE_FILES` in `scripts/ci-affected.py:21-31`.<br>8. **Dockerfiles** (`Dockerfile`, `Dockerfile.postgres-dropin`) use unpinned base tags (`rust:1.97-bookworm`, `ubuntu:24.04`, `debian:bookworm-slim`) without `@sha256:` digests. |

---

## 7. Ratchet-Based Deterministic Code-Health Suite Design

### Current Baseline Measurements (`4e8c1225f`)
- **Workspace crates**: 18 (all 18 already inherit `[lints] workspace = true`)
- **Rust files > 1,000 LOC**: **202** (largest: `pgarbor-sql/src/parser.rs` 11,473 LOC; in target crates: `cmd/mcp.rs` 3,371, `cmd/migrate.rs` 2,248, `printer.rs` 1,667, `shell_meta.rs` 1,601, `cli.rs` 1,555, `pgoutput.rs` 1,140, `logical_repl.rs` 1,088, `dump.rs` 1,082)
- **Prod Rust functions ≥ 150 LOC**: **173** (≥ 250 LOC: **40**; largest: `group_commit.rs::execute_batch` 808 LOC; in target crates: `migrate.rs::emit_diff_ddl` 352, `serve.rs::run_serve` 340, `postgres_front.rs::serve_dropin` 285)
- **`#[allow(...)]` / `#![allow(...)]`**: **219 prod** + **8 test** (`108 unused_variables`, `88 clippy::too_many_arguments`, `15 unused_imports`, `6 clippy::type_complexity`, `2 dead_code`, `2 non_camel_case_types`, `1 clippy::missing_safety_doc`, `1 non_upper_case_globals`, `1 non_snake_case`, `1 clippy::eq_op`, `1 clippy::module_inception`, `1 clippy::approx_constant`)
- **Workspace-escaping `include_str!`/`include_bytes!`**: **1** (`crates/pgarbor-cli/src/cmd/dashboard.rs:11` `../../../../dashboard/`)
- **Non-test `unwrap`/`expect`/`panic!`/`todo!`/`unimplemented!`** in `wire/cli/ffi/wasm`: **0** (already enforced by `Cargo.toml`)
- **Unpinned GitHub Actions** in `.github/**/*.yml`: **0** (maintain at 0!)

### Design: `scripts/check_code_health.py` + `scripts/code_health_baseline.json`

Stdlib-only Python 3 (zero external deps, deterministic, respects `AGENTS.md` — **no `cargo fmt` check**, zero diff storm). Supports `--check` (default, CI), `--update-baseline` (only permits monotonic decreases unless `--allow-increase` with explicit justification), and `--self-test`.

#### Hard Zero-Tolerance Checks (Always Fail Immediately, No Ratchet)
1. **Forbidden macros/calls in non-test Rust** (defense-in-depth over clippy, covers cfg-gated code clippy misses on one OS): zero `unwrap(`, `expect(`, `panic!(`, `todo!(`, `unimplemented!(`, `dbg!(` outside `#[cfg(test)]` / `tests/` / `examples/` / `benches/`.
2. **All workspace crates inherit `[lints] workspace = true`** and `edition.workspace = true`.
3. **Architecture §1 dependency-direction check** via `cargo metadata --no-deps`: verify forbidden edges (e.g., `pgarbor-storage` never depends on `types`/`catalog`/`sql`; `pgarbor-catalog` & `pgarbor-exec` never depend on `pgarbor-storage`; `pgarbor-wire` only depends on contracted crates; no async runtime crates `tokio`/`async-std`/`smol` anywhere in `Cargo.lock`).
4. **Zero workspace-escaping `include_str!`/`include_bytes!`**: ban any path containing `..` that resolves outside the crate's `CARGO_MANIFEST_DIR` (after fixing `cmd/dashboard.rs:11`, enforce `0`).
5. **Version & License Manifest Consistency**:
   - `packaging/VERSION` == `Cargo.toml [workspace.package].version` == all `[workspace.dependencies]` exact `=VERSION` pins == `packaging/install.sh DEFAULT_VERSION` (without `v`) == `packaging/install.ps1` default (without `v`) == `.github/actions/setup-pgarbor/action.yml` default (without `v`).
   - PEP 440 wheel mapping (`0.1.0-pre-alpha.N` -> `0.1.0aN`) validated against `packaging/native.py`.
   - License check: every publishable manifest (`Cargo.toml`, `bindings/node/package.json`, `bindings/python/pyproject.toml`, `editors/vscode/package.json`) matches `PolyForm-Small-Business-1.0.0` (unless explicitly allowlisted in `LICENSING.md`).
   - `plugins/pgarbor/plugin.json`, `plugins/pgarbor/.claude-plugin/plugin.json`, and `plugins/pgarbor/server.mjs` `serverInfo.version` stay equal.
6. **GitHub Actions & Docker Supply-Chain Hygiene**:
   - Every third-party `uses:` in `.github/**/*.yml` pinned to a 40-char commit SHA (currently `0` violations).
   - Every `Dockerfile*` `FROM` either pinned or flagged in baseline.
7. **Doc/Asset Sync Checks**:
   - `include/pgarbor.h` exported symbols === `#[unsafe(no_mangle)] pub ... extern "C" fn pga_*` in `crates/pgarbor-ffi/src/lib.rs` (exact 1:1 set equality!).
   - `editors/vscode/out/*.js` freshness check (or `tsc --noEmit` + compare compiled output if `out/` remains committed).
   - `contracts/crates/*.md` exists for every workspace crate.

#### Monotonic Ratchet Checks (Tracked in `scripts/code_health_baseline.json`)
New files/functions must meet the **strict ceiling**; legacy outliers are pinned at their **current exact value** and can only shrink (CI fails if any legacy item grows by even 1 line, or if any new item exceeds the ceiling; CI also prints a hint when a legacy item drops below its baseline so authors tighten the ratchet):
1. **File-length ratchet**:
   - New-file ceiling: **800 LOC** (production `.rs`, `.ts`, `.js`, `.mjs`, `.py`, `.go`, `.c`, `.sh`, excluding `@generated` files marked `// @generated`).
   - Legacy map `{ "path": max_lines }` for the existing >800 LOC files (tighten only).
2. **Function-length ratchet**:
   - New-function ceiling: **120 LOC** (production Rust/TS/JS/Python/Go/C functions).
   - Legacy map `{ "path::fn_name": max_lines }` for existing >120 LOC functions.
3. **`#[allow(...)]` & `#![allow(...)]` ratchet**:
   - **Zero** crate-level `#![allow(dead_code)]`, `#![allow(unused)]`, `#![allow(clippy::missing_safety_doc)]` in `src/`.
   - Per-lint and per-file count ratchet for existing `219` prod allows (target: burn down all `108 unused_variables` + `15 unused_imports` + `1 missing_safety_doc` to `0` immediately; ratchet `clippy::too_many_arguments` from `88` downward).
4. **Target-crate `unsafe` block inventory ratchet**:
   - Require a `// SAFETY:` comment on the immediately preceding line for every `unsafe` block / `unsafe extern "C"` fn (currently missing in `pgarbor-ffi/src/lib.rs`!).

#### Workspace Clippy Lints (`Cargo.toml [workspace.lints]`)
Add without causing a `cargo fmt` diff storm:
```toml
[workspace.lints.rust]
unused = { level = "warn", priority = -1 }
unsafe_op_in_unsafe_fn = "deny"

[workspace.lints.clippy]
unwrap_used = "deny"
expect_used = "deny"
panic = "deny"
todo = "deny"
unimplemented = "deny"
dbg_macro = "deny"
result_large_err = "deny"
missing_safety_doc = "deny"
undocumented_unsafe_blocks = "deny"
```
(Remove `-- -A warnings` from `.github/workflows/ci.yml:479`; if existing warnings remain during burn-down, deny the specific lint families above first and ratchet warnings to `-D warnings`.)

#### Polyglot CI Job (`code-health` in `.github/workflows/ci.yml` + `scripts/ci-affected.py`)
Add a fast (<3 min) `code-health` job running on every PR + push (and add `editors/vscode/`, `bindings/node/`, `tools/pgarbor-pg-host/`, `packaging/`, `scripts/`, `clippy.toml` to `ci-affected.py`):
- **Deterministic health script**: `python3 scripts/check_code_health.py --self-test && python3 scripts/check_code_health.py`
- **Packaging & scripts self-tests**:
  - `python3 scripts/ci-affected.py --self-test`
  - `python3 scripts/check_publish_readiness.py --self-test && python3 scripts/check_publish_readiness.py`
  - `python3 .github/actions/migration-review/render_review.py --self-test`
  - `sh packaging/install.sh --self-test`
  - `sh -n packaging/*.sh scripts/*.sh demo/build.sh` (+ `shellcheck -S warning` when installed)
- **C host & FFI (`-Werror`)**:
  - `make -C tools/pgarbor-pg-host all` (already uses `-std=c11 -O2 -Wall -Wextra -Werror`)
  - Compile `crates/pgarbor-ffi/tests/smoke.c` with `-std=c11 -Wall -Wextra -Werror -pedantic`
- **Node & VS Code & Plugin**:
  - `cd bindings/node && npm ci --ignore-scripts && PGARBOR_LIB=... node --test test/smoke.test.js`
  - `cd editors/vscode && npm run check && node --test test/extension.test.mjs`
  - `node plugins/pgarbor/test.mjs && node plugins/pgarbor/compare-test.mjs`
- **Python & Go**:
  - `ruff check` (or `python3 -m py_compile`) across `bindings/python`, `packaging/*.py`, `scripts/*.py`, `.github/actions/migration-review/*.py`
  - `cd bindings/go && go vet ./... && go test ./...`
- **PG 18.7 `regress` + `isolation` nightly/merge-queue job**: add a dedicated workflow (or `push` to `main` job in `ci.yml`) building with `--features regress-library` and gating on `regress >= 234/235` and `isolation == 130/130`.

---

## Audit 5 — Dev Harness, mise Tasks, Agent Env, Script/MD Sprawl, Gates & Tooling

_Subagent conversation: `233b0c95-4ac8-4334-9202-5ef8e67a9958`_

# Deep Audit 5: DevEx, `mise` Task Runner, Agent Environment, Script/MD Sprawl, CI Gates & Tooling

**Audited:** `/Users/allie/Develop/pgarbor/.claude/worktrees/parity-int` (`HEAD 4e8c1225f`), `/Users/allie/Develop/pgarbor` root, and `/Users/allie/Develop/pgarbor/.claude/swarm/`.
**Executive Verdict:** PGArbor's Rust engine is approaching 100% PG 18.7 parity (`234/235` regress, `130/130` isolation), **while its surrounding DevEx, `mise` config, scripts, docs, worktrees, and CI have rotted into a high-friction Rube Goldberg machine.** Agents waste massive context and wall time fighting env-var incantations, contradictory docs, broken Python/Cargo defaults, 532 unrolled amendments, 19 overlapping CI workflows (2,924 LOC), 121 console scripts, 66+ swarm scripts, and **>136 GB of local build/worktree/swarm bloat**.

---

## 1. Exact Inventory & Pain-Point Findings (`P0`–`P3`)

### Area A — Broken Environment & `mise` Setup

| Sev | Finding | Exact Evidence (`file:line` / Verified Output) | Why It Hurts Every Day |
|---|---|---|---|
| **P0** | **`Cargo.toml` disables incremental builds globally, causing env-var ping-pong and fingerprint invalidation** | `Cargo.toml:93-95` sets `[profile.dev] debug = 0; incremental = false`. Overridden locally by `./check:30`, `.claude/swarm/q:5`, `.claude/swarm/gate-local.sh:12` (`CARGO_PROFILE_DEV_INCREMENTAL=true`), `.mise/tasks/stack:24` (`CARGO_INCREMENTAL=1`), while `.github/workflows/ci.yml:117,468,596` & `gate.yml:21` force `CARGO_INCREMENTAL: "0"`. Meanwhile `gate.yml:22`, `gate-local.sh:12`, `scripts/check_crate_archives.py:71` redundantly export `CARGO_PROFILE_DEV_DEBUG=0` (already `0` in `Cargo.toml:94`). | Per `docs/HANDOFF.md:159`, a 1-line edit in `pgarbor-catalog` takes **70s** with `incremental = false` vs **8–21s** with `true`. Worse, toggling between `true` and `false` across tools invalidates Cargo fingerprints and triggers full 580k-LOC rebuilds. `incremental = false` should be a **CI-only** env override, not hardcoded in `Cargo.toml`! |
| **P0** | **`mise.toml` has ZERO `[env]` table, dumps all 11 platform/cloud tools into root `[tools]`, and breaks offline/CI runs** | `mise.toml:1-16` has no `[env]` block at all and puts `stripe`, `npm:vercel`, `npm:wrangler`, `gh`, `go`, `node`, `pnpm`, `python`, `uv`, `wasm-bindgen`, `nextest` in one flat `[tools]` table. Consequently, `MISE_AUTO_INSTALL: "false"` is copy-pasted **24 times** across 6 workflows (`ci.yml` ×11, `publish.yml` ×7, `worker-image.yml` ×3, `prerelease.yml` ×2, `workload-identity.yml:27`, `site-preview-build.yml:43`) alongside **28** `jdx/mise-action` calls (`cache: false`). | Running `mise exec -- cargo` in an offline worktree or partial CI runner tries to auto-install `stripe`/`vercel`/`wrangler` unless you prepend `MISE_AUTO_INSTALL=false`. |
| **P0** | **Runtime `MISE_LOCKFILE=false` + `mise install` inside tasks + `0600` lockfile perms** | `mise.lock` and `.mise/locks/npm-vercel/69.10.0/{aube-lock.yaml,package.json}` have mode `-rw-------` (`0600`). Five `.mise/tasks/` (`cloud-databricks:6`, `cloud-recovery:5`, `platform:31`, `stack:13`, `wire-tls:5`) plus `ci.yml:759` all hack `export MISE_LOCKFILE=false` and run `mise install postgres@18.7 age@1.4.0 rclone@1.76.1 databricks-cli@1.33.0` **at runtime** because those tools aren't declared in `mise.toml`. | Breaks offline runs, hits network during tests, violates the point of `mise.lock`, and leaks ad-hoc version pins (`postgres@18.7`, `age@1.4.0`, `rclone@1.76.1`, `databricks-cli@1.33.0`) across 6 files. |
| **P0** | **4-way Python / `uv` / venv fragmentation** | `mise.toml:8` pins `python = "3.14.10"`. Yet BOTH `harness/.venv/pyvenv.cfg` and `/Users/allie/Develop/pgarbor/harness/.venv/pyvenv.cfg` point to `uv`'s **`cpython-3.13`**! Four separate Python projects (`harness/pyproject.toml`, `cloud/pyproject.toml`, `bindings/python/pyproject.toml`, `cloud/sdk/python/pyproject.toml`), **NO root `pyproject.toml`** for `scripts/*.py` and `tests/apps/*.py`. Result: `scripts/bench_vs_pg.py:9,16,1105`, `tests/apps/crash_torture.py:16`, and `ci.yml:415` all force `uv run --no-project --with 'psycopg[binary]'` (or `--with pytest`), and agents hardcode `/Users/allie/Develop/pgarbor/harness/.venv/bin/python` when offline! | Any offline agent running benchmarks, crash torture, or driver/ORM matrices hits `ModuleNotFoundError: No module named 'psycopg'` or fails trying to fetch wheels from PyPI. |
| **P0** | **No `.cargo/config.toml` & zero `sccache` / fast-linker wiring locally** | `find /Users/allie/Develop/pgarbor -name 'config.toml' -path '*/.cargo/*'` returns **nothing**. Yet `mise ls` shows **`sccache 0.19.0` is ALREADY installed** on this Mac (`~/.config/mise/config.toml`), and `ci.yml:101-113` installs `mold`/`lld` in CI only. | Every one of the 396 worktrees recompiles `sqlparser`, `icu_*`, `rustls`, `aws-lc-rs`, `proptest`, `serde` from scratch (`[profile.dev.package."*"] opt-level = 2` in `Cargo.toml:119`). |
| **P0** | **Local disk apocalypse: >136 GB across 396 worktrees + 59 GB root `target/` + 16 GB `.claude/swarm/`** | Verified via `git worktree list \| wc -l` = **396** (`393` dirs in `.claude/worktrees/`), **31** still hold `target/` dirs (top 5 alone = **61.5 GB**: `wave-34-merged/target` **47 GB**, `wave-34-simd-vector` 5.5G, `wave-34-cli-dx-cratesio` 4.2G, `wave-34-cic-nonblocking` 3.3G, `wave-34-issue160` 1.5G); root `/Users/allie/Develop/pgarbor/target` = **59 GB**; `.claude/swarm/` = **16 GB** (`4.6G waves`, `3.7G bin` w/ **48** archived binaries, `2.9G probe`, `2.0G runs`, `1.1G saved`, `1.0G suites`, `462M inflight`). And `./check:29` runs `scripts/clean-builds.sh` on EVERY invocation, walking all 396 worktrees! | Worktrees inside `.claude/worktrees/` ALSO cause `mise` to load BOTH `~/Develop/pgarbor/mise.toml` AND `<worktree>/mise.toml` hierarchically (verified via `mise doctor`), requiring `mise trust --all` per worktree (`gate-local.sh:8`). |
| **P1** | **Split task definitions (`mise.toml` vs `.mise/tasks/*`) & zero core engine tasks** | 7 inline tasks in `mise.toml:18-58` + 20 scripts in `.mise/tasks/*` = **27 tasks**. Of those 27, **18 are console/cloud/Vercel/Databricks/Stripe ops** (`cloud-databricks`, `cloud-monitor`, `cloud-recovery`, `github-login`, `hosted-portfolio`, `hosted-shadow`, `hosted-usage`, `platform`, `preview-cleanup`, `pricing`, `site*`, `stack`, `workplace-sso`). Meanwhile there is **NO** `mise run check`, `regress`, `isolation`, `oracle`, `bench`, `crash-torture`, `dropin`, `affected`, or `preflight`! | Core engine contributors/agents get almost zero help from `mise run`, so they fall back to raw shell incantations and `.claude/swarm/*` scripts. |
| **P1** | **Shell / PATH / Toolchain traps (`ls` = `eza`, `RUSTUP_TOOLCHAIN`, `PGARBOR_PG_SOURCE`)** | `docs/HANDOFF.md:166`: `ls` aliased to `eza` caused **3 hung commands up to 28 minutes each**, forcing `/bin/ls` in `./check:34` and prompts. `HANDOFF-LOCAL.md:50`: macOS lacks `timeout`, needs `/usr/bin/grep` and `/bin/ls`. `rustup show` shows `RUSTUP_TOOLCHAIN` env override (`1.97.0`) vs default `stable` (`1.98.1+`), so non-activated shells hit the wrong rustc (`.claude/agents/pgeng.md:8`). `PGARBOR_PG_SOURCE` defaults to `~/develop/reference/postgres-18` in `scripts/cloud-setup.sh:32` and `docs/CLOUD.md:73`, while `harness/pgarbor_harness/config.py:194-199` auto-detects `.claude/swarm/downloads/pg187/postgresql-18.7`. | Non-interactive agent shells silently hit wrong toolchains, hang on `eza`, or miss PG 18.7 source paths. |

---

### Area B — Script & Random-Stuff Sprawl

| Location | Verified Count | Key Findings (`file:line`) |
|---|---:|---|
| `scripts/` | **18 files** | **2 completely orphaned:** `scripts/startup_time.py` + `scripts/startup_time_test.py` (0 external refs anywhere in repo/CI/mise). **1 orphaned Paperclip wrapper:** `scripts/paperclip-verify.sh` (0 refs). **3 overlapping environment bootstrap scripts:** `scripts/worker.sh` (Paperclip macOS shim workaround), `scripts/cloud-bootstrap.sh`, `scripts/cloud-setup.sh` (274 lines duplicating `harness/pgarbor_harness/config.py` oracle constants verbatim at lines 19-31!). `scripts/container-runtime.py` is an 11-line wrapper that only exists to print `container_runtime()` for shell scripts. |
| `console/scripts/` | **121 files** | **56** standalone `*-check.mjs` scripts run sequentially with raw `node scripts/...` instead of a test runner (`node --test` / `vitest`). **1 orphaned script:** `console/scripts/schema.mjs` (0 refs). **21** of these check scripts are copy-pasted verbatim in BOTH `.mise/tasks/platform:142-171` AND `.github/workflows/ci.yml:768-791` (and already drifted: `cloud-sso-check.mjs` is gated on `GITHUB_ACTIONS` in `.mise/tasks/platform:163`, unconditional in `ci.yml:782`). |
| `.claude/swarm/` | **66 top-level `.sh/.py/.js` scripts** + **10 subdirs** + **48 wave binaries** (**16 GB total**) | Massive historical graveyard of superseded scripts: `land-old.sh` vs `land.sh`; `lander-local.sh` vs `lander.sh`; `measure.sh` vs `measure187.sh`; `landwave.pre187.js` vs `landwave.js`; `prs.pre187.js` vs `prs.js`; `waves.pre187.js` vs `waves-wave2.js` vs `waves.js`; `hotfix.js` vs `hotfix1.js`; `stack-rounds.js` / `stack2-rounds.js` / `stack3-fix.js`; `mkp21.py` / `mkp22.py`; `gate-local.sh` (reimplements `.github/workflows/gate.yml`). Only a handful (`q`, `one.sh`, `measure187.sh`, `fuzz/rows.py`, `stress/*`, `suitediff.py`) are genuinely useful — and they belong as clean `mise` tasks or in `scripts/`, not buried in an untracked 16 GB `.claude/swarm/` folder! |
| `tests/apps/` | **6 Python matrices + 4 shell fixtures** | `bench_vs_pg.py` (1,275 lines), `crash_torture.py` (945 lines), `multi_orm_matrix.py` (1,967 lines), `docker_dropin_e2e.py` (434 lines), `driver_matrix.py` (321 lines), `orm_dropin_matrix.py`, `supabase_dropin_matrix.py` — **none** wired into `mise.toml` or CI! Only `scripts/app-fixtures.sh` (`sqlx`, `node-pg`, `drizzle`, `prisma`) has a `mise` task (`mise run app-fixtures`), and even that isn't run in CI. |
| `packaging/` & `.github/scripts/` | **13 + 5 files** | Generally active (`preview_guard.py` is imported by `retire-previews.py:8` & `site-preview.py:11`), but `packaging/VERSION` is referenced in **201 places** and `packaging/install.sh:8` hardcodes `DEFAULT_VERSION="v0.1.0-pre-alpha.5"` instead of reading/injecting from `VERSION`. |
| Root `runs/` | **1 empty subdir (`runs/tmp`)** | Leftover Dec 21 scratch directory sitting at repo root. |

---

### Area C — Markdown / Instruction Sprawl, Contradictions & Missing Signal

**Total tracked Markdown files:** **~619** (`546` in `contracts/`, `22` in `docs/`, `13` in `site/`, `5` each in `console/`/`cloud/`/`tests/`, `4` in `.github/`, `3` in `plugins/`, plus root files) — **plus** 30+ untracked `.md` files in `.claude/swarm/`.

| Sev | Contradiction / Ceremony Failure | Exact Evidence (`file:line`) |
|---|---|---|
| **P0** | **`AGENTS.md` sends every agent straight into a 49 KB stale Dec 24 trap (`docs/HANDOFF.md`), while NO `CLAUDE.md` exists** | `AGENTS.md:3` says *"Start with `docs/HANDOFF.md`"*. `docs/HANDOFF.md` is **631 lines (49 KB)**, written Dec 24 / Wave 5 (`2f1a54e47`), and contradicts reality on **10+ critical facts**: says regress is `208/235` / `6,110` diff lines (`:47`), says "No TLS (#235)" (`:72`), says direct catalog DML unsupported (`:251`, contradicting its OWN `:59`!), says sorts/hashes stay in memory (`:242`, contradicting its OWN `:62`!), says `LOAD 'auto_explain'` refused (`:315`), says **"Our code is MIT OR Apache-2.0"** (`:197` — **LEGAL ERROR!** `Cargo.toml:26` & `LICENSE` are `PolyForm-Small-Business-1.0.0`!), says "no new PRs since Dec 24" (`:593` — contradicted by PRs `#406`–`#454`!), says `result_large_err` stays off (`:290`), says `site/content/docs/compatibility.md` is badly out of date (`:551`). Meanwhile Claude Code looks for `CLAUDE.md` (missing at root!), while `console/AGENTS.md` is auto-generated Next.js boilerplate. |
| **P0** | **532 unrolled `contracts/amendments/*.md` files (8,770 lines) make `contracts/ARCHITECTURE.md` & `contracts/crates/*.md` actively misleading** | `contracts/amendments/` has **532 files** (`384` `pgarbor-*`, `24` `exec-*`, `17` `sql-*`, `16` `catalog-*`, `15` `plan-*`, `11` `core-*`, plus random prefixes `aiw-*`, `w1a-*`, `w2b-*`, `stackfix-*`, `p17-*`, `p18-*`, `pr-urgent-*`). Meanwhile `contracts/ARCHITECTURE.md` STILL claims `SSLRequest → 'N' until TLS exists` (`:217`), `CAT-39 statistics scans return leased 0A000` (`:185`), and `AGENTS.md:4` tells agents to read `contracts/crates/<crate>.md` (2,151 lines of stale v1 contracts) + write a new amendment file for every contract change (`AGENTS.md:15`). Nobody reads 532 amendment files; it is pure write-only ceremony! |
| **P1** | **Contradictory instructions on Rust/PG/Oracle/Taskwarrior across agent files** | (1) `.claude/agents/pgeng.md:5` still says **"PostgreSQL 18.6"** and points to `~/develop/reference/postgres-18` (`:9`) and `/Users/allie/Develop/pgarbor/.claude/swarm/q cargo` (`:8`). (2) `AGENTS.md:5` points to Taskwarrior (`task project:pgarbor list`) while `MASTER_PLAN_WAVES_34_40.md` tracks work in GitHub issues `#42`–`#240`. (3) `AGENTS.md:20` says `mise exec -- cargo`, while `docs/HANDOFF.md:111,558,561`, `docs/CI_AND_ORACLE.md:20`, and `README.md:122,193` tell people to run bare `cargo`. (4) `docs/CLOUD.md:48,72` claims harness checks **`podman` first, then `docker`** — backwards from `harness/pgarbor_harness/config.py:114` (`("docker", "podman")`) and `README.md:154`. |
| **P1** | **Multiple docs directly contradict shipped Wave 24–32 features** | (1) `docs/CI_AND_ORACLE.md:3`: *"All workflows use a read-only token, need no secrets and publish nothing"* — blatantly false (`publish.yml`, `prerelease.yml`, `site-preview.yml`, `approvabot-pr.yml`, `pgarbor-*.yml` use `id-token: write`, `packages: write`, `contents: write`, `NPM_TOKEN`, `OPENAI_API_KEY`); `:14` still quotes the obsolete `<3400` passing corpus threshold. (2) `docs/WASM.md:34,40`: claims *"no IndexedDB or OPFS autosave"* and *"build script does not run `wasm-opt`"* — contradicted by `demo/web/opfs.js` and `demo/build.sh:14-18`. (3) `docs/upgrading.md:11-20`: stops at superblock feature bit 38, missing Wave 32 `FEATURE_ENCRYPTED_PAGES` (bit 40). (4) `docs/compatibility/KNOWN_GAPS.md:40`: claims stats views return `0A000` (CAT-39) — shipped in Wave 24. (5) `README.md:149` & `site/content/docs/compatibility.md:31`: still prominently cite Dec 25 `eb489a2ed` numbers. |
| **P2** | **`docs/PARITY.md` is a 54.5 KB append-only changelog dump** | `docs/PARITY.md` (502 lines, **54,577 bytes**) repeats full benchmark tables for Waves 17/19, 25, 26, 27, 28, 29, 32 AND puts 500-word prose essays inside markdown table cells (`:263-274`). High token burn, terrible scannability. |
| **P1** | **Critical practical agent survival rules are MISSING from `AGENTS.md`** | Missing from `AGENTS.md`: (1) `CARGO_PROFILE_DEV_INCREMENTAL=true` & `MISE_AUTO_INSTALL=false`; (2) `/bin/ls` (`eza` 28-min hang!) and `/usr/bin/grep`; (3) `git commit -S` SSH signing (`LaunchAgent`); (4) `git diff --check` whitespace gate (otherwise `pr-source.yml` blocks ApprovaBot!); (5) `pgarbor-wasm` must stay compiling (`wasm32-unknown-unknown`); (6) oracle port map (`54319` harness vs `54320` experiments vs `54321` recording); (7) Python venv / `uv run --frozen --offline` rules; (8) `cargo nextest` vs `cargo test`. |

---

### Area D — Too Many Gates, Brittle CI & Verification Ceremony

**Total CI footprint:** **19 workflow files, 2,924 lines of YAML.**

| Sev | CI / Gate Problem | Exact Evidence (`file:line`) | Verdict: Bug-Catcher vs Bureaucracy |
|---|---|---|---|
| **P0** | **`lint-and-doc` compiles the ENTIRE 580k-LOC workspace from scratch on a separate runner, AND suppresses warnings (`-A warnings`)** | `ci.yml:441-478` runs a standalone Ubuntu job with its own separate Cargo cache (`cargo-lint-v2`), rebuilds every crate, and passes `-- -A warnings` (`:473`), checking ONLY the 6 denied clippy lints in `Cargo.toml:84-91`. | **Wasteful duplication.** Should run `cargo clippy` on affected crates (or share `build-linux` cache / `--no-deps`) and actually gate on `unused` or `-D warnings` incrementally per crate, instead of burning 10+ runner minutes rebuilding everything. |
| **P1** | **`ci-affected.py` has silent blind spots** | `scripts/ci-affected.py:194-228` skips **`bindings/node/`** completely (neither `run_ffi` nor `run_platform`!), skips **`editors/vscode/`**, skips **`scripts/`** (except 2 files), skips **`packaging/`**, and skips **`tools/pgarbor-pg-host/`**. And `bindings/node` is **never tested in `ci.yml` at all**! | **False sense of safety.** A PR breaking Node bindings, VS Code ext, or `pgarbor-pg-host` gets an instant green `Tests` check with 0 jobs run! |
| **P1** | **`gate.yml` (183 lines) duplicates `ci.yml` with drifted config** | `.github/workflows/gate.yml:1-183` triggers on `gate/**` and `parity/integration`, runs a separate Linux build + nextest + corpus + wasm build, uses `ld.lld` instead of `mold`, lacks `ci-prune-target.py`, lacks `MISE_AUTO_INSTALL: "false"`, and sets `CARGO_PROFILE_DEV_DEBUG: "0"`. Meanwhile `.claude/swarm/gate-local.sh` duplicates it a 3rd time. | **Redundant.** Replace with reusable workflow or a single `mise run ci-gate` task called by both local and Actions. |
| **P1** | **Brittle 2-hop `pr-source.yml` → `approvabot-pr.yml` chain + `workflow_run` bureaucracy** | `pr-source.yml:1-40` runs ONLY for `alliecatowo` non-draft PRs solely to execute `git diff --check`. On success it triggers `approvabot-pr.yml` via `workflow_run`, which has a **15-line boolean gate** (`approvabot-pr.yml:17-34`). Any single trailing space fails `pr-source.yml` and silently stalls ApprovaBot review; external contributors get skipped entirely; and `docs/HANDOFF.md:591` notes ApprovaBot auto-squashes when satisfied, forcing draft-PR workarounds. | **Pure friction.** Move `git diff --check` into local `lefthook` pre-commit + a 5-line step in `ci.yml` `changes` job. Keep ApprovaBot opt-in (`@approvabot review` or label) rather than coupling it to a separate whitespace workflow. |
| **P1** | **CI duplicates `.mise/tasks/platform` verbatim (21 scripts) and downloads tools at runtime** | `ci.yml:757-791` runs `MISE_LOCKFILE=false mise install postgres@18.7 age@1.4.0 rclone@1.76.1` then lists **21** `node scripts/*-check.mjs` lines copied from `.mise/tasks/platform:142-171` (already drifted!). `ci.yml:526-528` runs `cargo build ... pgarbor-wasm` AND THEN `mise run wasm` (which runs `rustup target add` + `demo/build.sh` -> `cargo build` a 2nd time!). `ci.yml:389` hashes `bindings/python/uv.lock` while `:415` ignores it via `uv run --no-project --with pytest`! | **High maintenance drift.** CI should call `mise run <task>` as the single source of truth — never duplicate script lists in YAML. |
| **P2** | **19-workflow proliferation (7 single-purpose cloud/preview workflows + `prerelease.yml` vs `publish.yml` overlap)** | `pgarbor-preview-event.yml` (15 lines, literally just `echo "Requesting database reconciliation"`) + `pgarbor-preview.yml`, `site-preview-close.yml` (26 lines, `echo "Preview cleanup requested"`) + `site-preview-build.yml` + `site-preview.yml`, `pages.yml` (legacy redirects), `pgarbor-cloud.yml`, `pgarbor-check.yml`, `pgarbor-import.yml`, `pgarbor-backup.yml`. Plus `prerelease.yml` (153 lines) and `publish.yml` (548 lines) BOTH build CLI, wheels, npm, cargo archives, and Docker images with separate pipelines! `oracle-verify.yml:33` uses `ubuntu-latest` (drifted from `ubuntu-24.04` everywhere else) and hardcodes `PG_IMAGE`, `PG_SERVER_GUCS`, and `EXPECTED_FINGERPRINT_SHA256` (`:26-29,58-77`). | **Real bug catchers to KEEP:** `ci.yml` (`build-linux`, sharded `test-rust`, `test-corpus` strict gate, `wasm-demo`, `test-bindings-and-harness`, `build-macos`/`test-macos`), `oracle-verify.yml` (weekly digest/fingerprint drift check). **Consolidate/simplify:** `gate.yml`, `pr-source.yml`, `prerelease.yml` into `publish.yml`, and fold `platform-projects` script lists into `mise` + `node --test`. |

---

## 2. Complete Proposed `mise.toml` Blueprint

This single `mise.toml` eliminates ALL env-var boilerplate (`CARGO_PROFILE_DEV_INCREMENTAL`, `MISE_AUTO_INSTALL`, `MISE_LOCKFILE`, `PGARBOR_PG_SOURCE`, `PGARBOR_ORACLE_*`, `RUSTUP_TOOLCHAIN`), unifies Python under `uv` + one root dev venv, splits core vs optional cloud/ops tools cleanly, and turns every common developer & agent workflow into a 1-command `mise run <task>`.

> **Companion prerequisite (2 tiny files):**
> 1. Remove `incremental = false` from `Cargo.toml:95` (keep `debug = 0`; CI sets `CARGO_INCREMENTAL=0`).
> 2. Add `.cargo/config.toml` (see §4) for optional `sccache` + fast linker + `RUSTC_WRAPPER` auto-detection, and add a minimal root `pyproject.toml` (dev dependency group: `psycopg[binary]`, `pytest`, `pyyaml`, `ruff`) so `scripts/*.py` and `tests/apps/*.py` run offline with zero `--no-project --with` hacks.
> 3. Fix lockfile permissions (`chmod 644 mise.lock .mise/locks/**/*`) and declare `postgres = "18.7"` / `age` / `rclone` cleanly (or move cloud/ops tasks into `console/mise.toml` so engine devs & CI don't pay for `stripe`/`vercel`/`wrangler`/`databricks-cli`!).

```toml
# mise.toml — Single source of truth for PGArbor tools, env, and tasks.
# Rust version is pinned once in rust-toolchain.toml.

[settings]
idiomatic_version_file_enable_tools = ["rust"]
# Never surprise offline agents/CI by silently downloading missing tools mid-command.
# Developers run `mise install` once; CI uses `jdx/mise-action` with explicit subsets.
auto_install = false
not_found_auto_install = false
lockfile = true

[env]
# Fast local incremental dev builds (CI overrides CARGO_INCREMENTAL=0).
CARGO_PROFILE_DEV_INCREMENTAL = "true"
CARGO_PROFILE_DEV_DEBUG = "0"
CARGO_TERM_COLOR = "auto"

# Deterministic local paths — zero manual env-var boilerplate for agents or humans.
_.path = [
  "{{config_root}}/target/debug",
  "{{config_root}}/harness/.venv/bin",
]
PGARBOR_REPO = "{{config_root}}"
PGARBOR_BIN = "{{config_root}}/target/debug/pgarbor"
PGARBOR_EMBEDDED_BIN = "{{config_root}}/target/debug/examples/embedded_case"
PGARBOR_CHECK_JOBS = "12"
PGARBOR_ORACLE_CONTAINER = "pgarbor-harness-pg18"
PGARBOR_ORACLE_PORT = "54319"
# Auto-uses local PG 18.7 source if unpacked; harness config.py also falls back to ~/develop/reference/postgres-18.
PGARBOR_PG_SOURCE = "{{ get_env(name='PGARBOR_PG_SOURCE', default=config_root ~ '/.claude/swarm/downloads/pg187/postgresql-18.7') }}"

# Avoid macOS/uv surprises and keep harness offline-friendly once synced.
UV_PYTHON = "3.13"
UV_LINK_MODE = "clone"

[tools]
# --- Core Engine & Verification ---
# rust comes from rust-toolchain.toml (1.97.0)
python = "3.13.11" # Match harness/.venv & uv CPython 3.13 (eliminates 3.13 vs 3.14 split!)
uv = "0.13.7"
"github:nextest-rs/nextest" = "cargo-nextest-0.9.151"
"github:wasm-bindgen/wasm-bindgen" = "0.2.129"
node = "24.22.2"
pnpm = "12.18.0"
go = "1.27.3"
postgres = "18.7" # Eliminates runtime `MISE_LOCKFILE=false mise install postgres@18.7` hacks!

# --- Quality & Release Linters (lightweight, high ROI) ---
ruff = "0.11.4"
shellcheck = "0.11.0"
actionlint = "1.7.7"
taplo = "0.10.0"
lefthook = "2.2.2"
"cargo:cargo-deny" = "0.18.2"
"cargo:cargo-machete" = "0.8.0"

# --- Optional Cloud / Release CLIs (move to console/mise.toml if you want even leaner root!) ---
gh = "2.103.3"
age = "1.4.0"
rclone = "1.76.1"
# Move stripe, npm:vercel, npm:wrangler, databricks-cli -> console/mise.toml!

# ============================================================================
# Core Developer & Agent Tasks (1-command, zero boilerplate)
# ============================================================================

[tasks.setup]
description = "One-time checkout bootstrap: install tools, wasm target, harness venv, git hooks"
run = """
mise install
rustup target add wasm32-unknown-unknown
(cd harness && uv sync --frozen)
lefthook install
"""

[tasks.build]
description = "Build pgarbor CLI and embedded corpus runner"
run = "cargo build --locked --offline -p pgarbor-cli --bin pgarbor --example embedded_case"

[tasks.build-regress]
description = "Build release pgarbor CLI with PG 18.7 regress-library (fast non-LTO release)"
env = { CARGO_PROFILE_RELEASE_LTO = "off", CARGO_PROFILE_RELEASE_CODEGEN_UNITS = "16" }
run = "cargo build --release --locked --offline -p pgarbor-cli --features regress-library"

[tasks.check]
description = "Run recorded PG 18.7 differential corpus (usage: mise run check [family ...])"
run = "bash ./check"

[tasks.test-rust]
description = "Run workspace Rust unit/integration tests via nextest + doctests"
run = """
cargo nextest run --locked --workspace --no-fail-fast
cargo test --locked --workspace --doc --no-fail-fast
"""

[tasks.test-affected]
description = "Run only Rust tests affected by git diff against origin/main"
run = "python3 scripts/ci-affected.py --base origin/main --run"

[tasks.test-harness]
description = "Run harness selftest, case validation, and pytest (offline)"
dir = "harness"
run = """
uv run --frozen --offline python -m pgarbor_harness selftest
uv run --frozen --offline python -m pgarbor_harness cases validate
uv run --frozen --offline pytest -q
"""

[tasks.test-bindings]
description = "Test C FFI, Python, Node, Go bindings and MCP plugin"
depends = ["build"]
run = """
cargo build --locked -p pgarbor-ffi
cargo test --locked -p pgarbor-ffi
PGARBOR_LIB="$PWD/target/debug/libpgarbor_ffi.$( [ "$(uname)" = Darwin ] && echo dylib || echo so )" \
  uv run --directory bindings/python --frozen --offline --with pytest python -m pytest tests -v
(cd bindings/node && npm test)
(cd bindings/go && go test ./...)
node plugins/pgarbor/test.mjs
"""

[tasks.test]
description = "Run full Rust + bindings + harness test suite (or `mise run test-platform` for console)"
depends = ["test-rust", "test-harness", "test-bindings"]

[tasks.lint]
description = "Clippy on non-test engine code + shell/yaml/toml/python hygiene"
run = """
cargo clippy --locked --workspace --lib --bins
ruff check scripts packaging harness/pgarbor_harness tests/apps
shellcheck -S warning check scripts/*.sh packaging/*.sh
actionlint
taplo check Cargo.toml mise.toml .config/nextest.toml
"""

[tasks.whitespace]
description = "Check git diff whitespace against origin/main (matches PR gate)"
run = "git diff --no-ext-diff --no-textconv --check origin/main...HEAD"

[tasks.wasm]
description = "Build and test the wasm32 browser engine"
run = """
sh demo/build.sh
node demo/test-node.mjs
"""

[tasks.wasm-check]
description = "Fast wasm32 compile check (catches 32-bit / std-clock regressions)"
run = "cargo check --locked -p pgarbor-wasm --target wasm32-unknown-unknown"

[tasks.preflight]
description = "Fast pre-PR gate: whitespace, wasm check, clippy, affected Rust tests, harness"
depends = ["whitespace", "wasm-check", "lint", "test-affected", "test-harness"]

# ============================================================================
# PostgreSQL 18.7 Oracle, Suites, Benchmarks & Drop-In Matrices
# ============================================================================

[tasks.oracle-up]
description = "Start the pinned PostgreSQL 18.7 oracle container (127.0.0.1:54319)"
dir = "harness"
run = "uv run --frozen --offline python -m pgarbor_harness oracle up"

[tasks.oracle-status]
description = "Check pinned PG 18.7 oracle status and fingerprint"
dir = "harness"
run = "uv run --frozen --offline python -m pgarbor_harness oracle status --json"

[tasks.regress]
description = "Run PG 18.7 regression suite (usage: mise run regress -- --only join,stats)"
depends = ["build-regress"]
dir = "harness"
run = """
out=$(mktemp -d "$PGARBOR_REPO/target/regress.XXXXXXXX")
echo "Results in $out"
uv run --frozen --offline python -m pgarbor_harness regress \
  --target pgarbor --binary "$PGARBOR_REPO/target/release/pgarbor" --out "$out" "$@"
"""

[tasks.isolation]
description = "Run PG 18.7 isolation suite (usage: mise run isolation -- --only eval-plan-qual)"
depends = ["build-regress"]
dir = "harness"
run = """
out=$(mktemp -d "$PGARBOR_REPO/target/isolation.XXXXXXXX")
echo "Results in $out"
uv run --frozen --offline python -m pgarbor_harness isolation \
  --target pgarbor --binary "$PGARBOR_REPO/target/release/pgarbor" --out "$out" "$@"
"""

[tasks.bench]
description = "Run head-to-head benchmarks vs PG 18.7 (pass -- --durable, --runs N, etc.)"
run = """
cargo build --release --locked -p pgarbor-cli
uv run --directory harness --frozen --offline python ../scripts/bench_vs_pg.py \
  --pgarbor-bin "$PGARBOR_REPO/target/release/pgarbor" "$@"
"""

[tasks.crash-torture]
description = "Run live SIGKILL crash-recovery torture harness"
depends = ["build"]
run = "uv run --directory harness --frozen --offline python ../tests/apps/crash_torture.py --pgarbor-bin \"$PGARBOR_BIN\" --rounds 5"

[tasks.app-fixtures]
description = "Run unmodified app fixtures (sqlx, node-pg, drizzle, prisma)"
run = "bash scripts/app-fixtures.sh"

[tasks.dropin-matrices]
description = "Run Supabase, ORM, driver, and multi-ORM drop-in matrices against live pgarbor"
depends = ["build"]
run = """
uv run --directory harness --frozen --offline python ../tests/apps/supabase_dropin_matrix.py --pgarbor-bin "$PGARBOR_BIN"
uv run --directory harness --frozen --offline python ../tests/apps/orm_dropin_matrix.py --pgarbor-bin "$PGARBOR_BIN"
"""

[tasks.pg-host]
description = "Build RFC 003 C-extension host binary and test extensions"
dir = "tools/pgarbor-pg-host"
run = "make all"

# ============================================================================
# Maintenance, Packaging & Dashboard
# ============================================================================

[tasks.dashboard]
description = "Start the local console (optional -- --dir PATH)"
run = "cargo run --locked -p pgarbor-cli -- dashboard start"

[tasks.clean-builds]
description = "Delete idle Cargo build output from other worktrees (--dry-run to preview)"
run = "bash scripts/clean-builds.sh"

[tasks.clean-worktrees]
description = "Report disk usage of .claude/worktrees and .claude/swarm (read-only audit)"
run = """
echo "Registered git worktrees: $(git worktree list | wc -l | tr -d ' ')"
du -sh "$PGARBOR_REPO/target" "$PGARBOR_REPO/.claude/swarm" 2>/dev/null || true
du -sh "$PGARBOR_REPO/.claude/worktrees"/*/target 2>/dev/null | sort -hr | head -n 20 || true
"""

[tasks.native]
description = "Build and verify this host's prerelease packages"
run = """
cargo build --release --locked -p pgarbor-cli -p pgarbor-ffi
python3 packaging/native.py target/release target/assets
packaging/verify.sh target/assets
PGARBOR_BIN="$PWD/target/release/pgarbor" go test -C bindings/go ./...
"""
```

> **Note on Console/Cloud/Site tasks:** Move the 15 Next.js/Vercel/Cloud/Stripe/Databricks tasks (`cloud-databricks`, `cloud-monitor`, `cloud-recovery`, `github-login`, `hosted-portfolio`, `hosted-shadow`, `hosted-usage`, `platform`, `preview-cleanup`, `pricing`, `site`, `site-package`, `site-publish`, `site-smoke`, `stack`, `workplace-sso`) + their tools (`stripe`, `npm:vercel`, `npm:wrangler`, `databricks-cli`) into **`console/mise.toml`** (which `mise` supports natively via hierarchical config and `mise -C console run ...`!). That cuts root `mise tasks` noise in half and prevents engine work from ever touching Vercel/Stripe/Databricks tooling.

---

## 3. Concrete Script, Doc & Workflow Pruning / Consolidation List

### A. DELETE Immediately (Dead, Superseded, or Pure Noise)

| Target | Reason / Proof |
|---|---|
| `scripts/startup_time.py` + `scripts/startup_time_test.py` | **0 references** anywhere in CI, `mise`, or docs (superseded by `scripts/bench_vs_pg.py` `init_and_ready`). |
| `scripts/paperclip-verify.sh` | **0 references** anywhere in repo; Paperclip-specific ad-hoc wrapper. |
| `console/scripts/schema.mjs` | **0 references** anywhere in repo (`console/scripts/` sole orphan). |
| `runs/` (empty `runs/tmp` at repo root) | Untracked/leftover scratch directory from Dec 21. |
| `.claude/swarm/` superseded duplicates (**delete ~15 GB after owner signoff**): `land-old.sh`, `lander-local.sh`, `measure.sh`, `landwave.pre187.js`, `prs.pre187.js`, `waves.pre187.js`, `waves-wave2.js`, `hotfix.js`, `hotfix1.js`, `stack-rounds.js`, `stack2-rounds.js`, `stack3-fix.js`, `mkp21.py`, `mkp22.py`, `bin/pgarbor-wave*` (keep only latest 2–3 binaries: **reclaims ~3.5 GB**), `waves/` (**4.6 GB**), `probe/` (**2.9 GB**), `runs/` (**2.0 GB**), `saved/` (**1.1 GB**), `inflight/` (**462 MB**) | Historical Dec 21–28 swarm artifacts. Keep `.claude/swarm/downloads/pg187/` (PG 18.7 source, 368 MB) — or move it to `~/develop/reference/postgres-18` so it matches `docs/CLOUD.md` & `scripts/cloud-setup.sh`! |
| Prune landed git worktrees in `.claude/worktrees/` (**393 dirs**, **>61.5 GB** of `target/` dirs, plus **59 GB** root `target/`) | Respect `HANDOFF-LOCAL.md:40-44` keep-list (`w1-*`, `ship-all`, `codex-*`, `parity-int`, active wave worktrees), then `git worktree prune` all merged `lane-*` / old `wave-*` worktrees. Reclaims **80–110+ GB** immediately. |
| `.github/workflows/pr-source.yml` | Fold its single `git diff --check` command into `ci.yml` `changes` job + local `lefthook` pre-commit hook. |
| `.github/workflows/gate.yml` | Redundant with `ci.yml` (different linker, missing `ci-prune-target.py`, missing `MISE_AUTO_INSTALL`). Have `ci.yml` trigger on `parity/integration` / `gate/**` if still needed, or delete once wave landing runs locally. |

### B. MERGE / CONSOLIDATE / ROLL UP

| Targets | Action |
|---|---|
| **532 files in `contracts/amendments/*.md`** (8,770 lines) + 13 stale `contracts/crates/*.md` + stale `contracts/ARCHITECTURE.md` | Roll up into **`contracts/ARCHITECTURE.md` (v2)** + updated **`contracts/crates/*.md`** (one canonical file per crate, ~14 files total) and move the 532 historical amendments into `contracts/archive/amendments/` (or delete once summarized in git history). **Stop requiring a new amendment file for routine bugfixes/features** — require amendments ONLY for on-disk `.pga` binary format changes (`format_version` / superblock `feature_flags`) or public C ABI / embedded API breaking changes! |
| **56 `console/scripts/*-check.mjs`** + duplicated 21-line lists in `.mise/tasks/platform:142-171` & `ci.yml:768-791` | Migrate into `console/tests/*.test.mjs` run by built-in **`node --test --concurrency=4`** (`pnpm test`). Replace both 21-line lists with a single `pnpm --dir console test` call! |
| **15 console/cloud/site `.mise/tasks/*`** (`cloud-*`, `hosted-*`, `site*`, `platform`, `stack`, `github-login`, `workplace-sso`, `preview-cleanup`) + `mise.toml` `pricing` | Move into **`console/mise.toml`** (alongside `stripe`, `vercel`, `wrangler`, `databricks-cli`) so engine contributors see ~15 crisp engine tasks, not 27 mixed tasks. |
| `.github/workflows/prerelease.yml` (153 LOC) + `.github/workflows/publish.yml` (548 LOC) | Merge into ONE parameterized `release.yml` (shared build jobs for CLI/wheels/npm/crates/Docker; `prerelease` vs `stable` toggles registry targets). |
| `.github/workflows/pgarbor-preview-event.yml` + `pgarbor-preview.yml` & `site-preview-close.yml` + `site-preview-build.yml` + `site-preview.yml` | Keep `workflow_run` security split ONLY where PR-code isolation from OIDC secrets is genuinely required, and document the 5 cloud-dogfood workflows (`pgarbor-*.yml`) in a `docs/WORKFLOWS.md` table (replacing the lie in `docs/CI_AND_ORACLE.md:3`). |
| `scripts/cloud-setup.sh:19-31` & `.github/workflows/oracle-verify.yml:26-29,58-77` | Stop copy-pasting the PG 18.7 image digest and GUC flags in 3 places — read them from `harness/pgarbor_harness/config.py` (or call `pgarbor_harness oracle up`). |
| `docs/HANDOFF.md` (49 KB, stale Dec 24) + `docs/PARITY.md` (54.5 KB, append-only) + `docs/ROADMAP.md` + `.claude/swarm/MASTER_PLAN_WAVES_34_40.md` | Archive old wave logs to `docs/history/waves-1-32.md`; keep `docs/PARITY.md` under **120 lines** (current numbers + latest benchmark table + 1 summary row per milestone); delete/archive `docs/HANDOFF.md` (replace with a crisp <100-line `docs/STATUS.md` updated each wave). Fix stale sections in `docs/WASM.md`, `docs/upgrading.md`, `docs/compatibility/KNOWN_GAPS.md`, `docs/CLOUD.md`, `docs/CI_AND_ORACLE.md`, `README.md`. |
| `.claude/swarm/{one.sh,measure187.sh,fuzz/rows.py,stress/*,suitediff.py}` | Promote the genuinely valuable verification tools (diff fuzzer, `kill -9` stress, regress runner wrapper) into `tests/fuzz/` and `mise` tasks so they are version-controlled and reproducible! |

### C. KEEP (High Value — Don't Touch or Only Polish)

- `./check` (fast, rock-solid; remove the `clean-builds.sh` call on every invocation — walking 396 worktrees on every run is pure drag; make `clean-builds` explicit/periodic instead).
- `harness/` (frozen verifier & PG 18.7 oracle — **do not touch without owner approval**).
- `scripts/ci-affected.py` (great Nx-style DAG selector — **fix its blind spots**: add `bindings/node/`, `editors/`, `tools/`, `packaging/`, `scripts/`).
- `scripts/ci-prune-target.py`, `scripts/bench_vs_pg.py`, `scripts/check_publish_readiness.py`, `scripts/stage_crates.py`, `scripts/check_crate_archives.py`, `scripts/ci_capture_pga.py`, `scripts/app-fixtures.sh`.
- `tests/apps/{crash_torture.py,docker_dropin_e2e.py,driver_matrix.py,multi_orm_matrix.py,orm_dropin_matrix.py,supabase_dropin_matrix.py}` — wire into `mise run` tasks and optional nightly CI!
- `.config/nextest.toml`, `clippy.toml`, `rust-toolchain.toml`, `plugins/pgarbor/`.

---

## 4. Missing Plugins, Tools, Hooks & Workspace Ergonomics

### A. Tools ALREADY Installed on Owner's Mac (`~/.config/mise/config.toml`) But Completely Unused by the Repo!
From `mise ls`, the owner ALREADY has these installed globally — wiring them into the repo costs **zero** install friction:
1. **`sccache` (0.19.0 installed!)**: Add `.cargo/config.toml` with optional wrapper / instructions (or `RUSTC_WRAPPER = "sccache"` in local `mise.local.toml`) — cuts clean worktree builds of `sqlparser` + `icu_*` + `rustls` + `aws-lc-rs` from **minutes to seconds**!
2. **`lefthook` (2.2.2 installed!)**: Repo `.git/hooks/` has **ZERO active git hooks** (all `*.sample`). Add a 20-line `lefthook.yml` for:
   - `pre-commit`: `git diff --cached --check` (eliminates `pr-source.yml` whitespace failures locally in 10ms!), `gitleaks protect --staged`, `ruff check` on staged `.py`, `shellcheck` on staged `.sh`, guard against accidental edits to `tests/expected/**` / `tests/cases/**` / `harness/**` unless `PGARBOR_ORACLE_REVIEW=1`!
   - `commit-msg`: verify `Co-Authored-By:` present and **block** any `claude.ai` session links (`AGENTS.md:16`)!
3. **`shellcheck` (0.11.0 installed!)** + **`jactionlint` (2.5.0 installed!)** + **`zizmor` (1.32.0 installed!)**: Lint the 19 GitHub Actions workflows (2,924 lines of complex `workflow_run` / OIDC security expressions!) and all shell scripts deterministically in <2s!
4. **`gitleaks` (installed!)**: Prevent accidental secret commits across `cloud/` and `console/`.
5. **`hyperfine` (2.0.0 installed!)**: Clean CLI startup/query microbenchmarking (replaces orphaned `scripts/startup_time.py`).
6. **`git-cliff` (2.14.2 installed!)**: Auto-generate release notes from commits instead of hand-writing multi-page wave summaries in `PARITY.md` and `prerelease.yml`.

### B. High-ROI Missing Cargo / Dev Tools to Add
- **`cargo-deny`** (`deny.toml`): Automated license compliance (`PolyForm-Small-Business-1.0.0` compatibility, advisory/CVE checks, duplicate crate detection like `frostem`/`rust-stemmers` noted in Wave 39!).
- **`cargo-machete`** (or `cargo-udeps`): Catch unused workspace dependencies across all 18 crates in <2s.
- **`cargo-llvm-cov`** / **`cargo-bloat`**: Track the 68–70 MB native binary & 8.44 MiB brotli WASM size budgets automatically in CI.
- **`ruff`**: Fast Python linter/formatter across `scripts/`, `packaging/`, `tests/apps/`, `cloud/` (zero Python linting exists in the repo today!).
- **`taplo`**: TOML linter/validator for `Cargo.toml`, `mise.toml`, `.config/nextest.toml`, `crates/*/Cargo.toml`.
- **`wasm-opt` (`binaryen`)**: Already on owner's Mac (`npm:binaryen 134.0.0` in `mise ls`) and checked by `demo/build.sh:14`, but **not pinned in `mise.toml`** so CI `wasm-demo` skips `wasm-opt -Oz`! Add `binaryen` to `mise.toml` so CI measures real optimized WASM sizes.

### C. Recommended `.cargo/config.toml` (Missing Today!)
```toml
# .cargo/config.toml
[target.x86_64-unknown-linux-gnu]
# Fast linking when mold or lld is present (CI installs mold)
rustflags = ["-C", "link-arg=-fuse-ld=mold"]

[alias]
# Ergonomic shortcuts when invoking cargo directly
nt = "nextest run --locked"
wasm-check = "check --locked -p pgarbor-wasm --target wasm32-unknown-unknown"
lint-engine = "clippy --locked --workspace --lib --bins"
```
*(Plus add `mise.local.toml.example` with `RUSTC_WRAPPER = "sccache"` and `SCCACHE_DIR` so local multi-worktree builds share compiled dep artifacts across all worktrees!)*

### D. Agent & Editor Ergonomics
- **Add `CLAUDE.md` as a symlink (or 1-line `@AGENTS.md` include)** so Claude Code, Codex, and Cursor read the exact same lean root instructions.
- **Update `.claude/agents/pgeng.md`** (currently stuck on PG 18.6 + `.claude/swarm/q` + `~/develop/reference/postgres-18`) to use `mise run` commands and PG 18.7.
- **Add `.claude/settings.json` (committed, project-safe)** with:
  - Read-only / safe `mise run *` & `./check *` pre-allowlist so agents don't prompt on every verification command.
  - A `PreToolUse` Bash hook blocking accidental `cargo fmt` (rule: tree is unformatted!) and accidental edits to `tests/expected/**` / `tests/cases/**` without `PGARBOR_ORACLE_REVIEW=1`.
- **Replace ad-hoc `.claude/swarm/q`** with `mise` + native cargo concurrency (`CARGO_BUILD_JOBS`), or if slot-limiting parallel agents on one Mac is still needed, put a clean 15-line `scripts/agent-slot.sh` wrapper invoked via `mise run`.
- **Fix `ls`/`eza` hang at the root:** In the owner's `~/.zshrc`, guard `alias ls=eza` with `[[ -t 1 ]] && alias ls=eza` so non-interactive agent subshells ALWAYS get `/bin/ls` and never hang for 28 minutes!

---

## 5. Proposed Lean Agent Instruction Hierarchy (High Signal, Zero Ceremony)

Replace the current sprawling web (`AGENTS.md` → 49 KB stale `HANDOFF.md` → 54.5 KB `PARITY.md` → 546 `contracts/` files → `.claude/agents/pgeng.md` → `HANDOFF-LOCAL.md`) with a **3-tier hierarchy**:

1. **Tier 1 — Always Loaded (`AGENTS.md`, ≤70 lines; symlink `CLAUDE.md -> AGENTS.md`)**
   - **Hard invariants** (6 bullets): PG 18.7 oracle truth (never hand-edit `tests/expected/**`, `tests/cases/**`, `harness/**`), `0A000` `PgError::unimplemented` (no `panic!`/`unwrap()`/`todo!`), sync engine + `wasm32` must compile, no `cargo fmt`, `git commit -S` + `Co-Authored-By:` (no `claude.ai` links), PolyForm-Small-Business-1.0.0 license.
   - **One-command verification table** (`mise run preflight`, `mise run check [family]`, `mise run test-rust`, `mise run regress -- --only X`, `mise run isolation -- --only X`, `mise run wasm-check`, `mise run test-harness`).
   - **Survival gotchas** (5 lines): `mise` sets env automatically (`incremental=true`, `MISE_AUTO_INSTALL=false`); use `/bin/ls` & `/usr/bin/grep` on macOS; run `mise run whitespace` before PR (`git diff --check`); worktrees go in `.claude/worktrees/`; contract amendments ONLY for `.pga` binary format or public API changes.
   - **Pointer to Tier 2:** `docs/STATUS.md` (current wave & open issues) and `contracts/ARCHITECTURE.md`.

2. **Tier 2 — On-Demand Living Reference (2 lean files, <150 lines each)**
   - **`docs/STATUS.md`** (replaces `docs/HANDOFF.md` + bloated `docs/PARITY.md`): Current baseline revision, latest regress/isolation/corpus/benchmark table, current wave goals, and link to GitHub Issues (drop Taskwarrior reference if unused). Archive historical wave 1–32 logs to `docs/history/waves.md`.
   - **`contracts/ARCHITECTURE.md` (v2)** + updated **`contracts/crates/<crate>.md`**: Rolled-up canonical spec (with the 532 amendments archived to `contracts/archive/amendments/`).

3. **Tier 3 — Machine-Local Only (untracked, ≤30 lines)**
   - **`.claude/local.md`** (replaces stale `HANDOFF-LOCAL.md`): Only local container ports (`54319`/`54320`/`54321`), local PG 18.7 source path, and local keep-list. Never duplicate repo rules here.

---

## 6. Recommended Execution Order (Quickest 5× DevEx Win)

1. **Immediate (30 min, zero risk):** Fix `Cargo.toml:95` (`incremental = false` → remove), add `.cargo/config.toml`, deploy the new `mise.toml` + `console/mise.toml` + root dev `pyproject.toml`, `chmod 644 mise.lock`, and guard `alias ls=eza` with `[[ -t 1 ]]`.
2. **Same day (1 hr):** Add `lefthook.yml` (whitespace + gitleaks + commit-msg + protected-path guard), add `CLAUDE.md -> AGENTS.md`, rewrite lean `AGENTS.md` + update `.claude/agents/pgeng.md`, delete the 4 verified dead scripts (`startup_time*.py`, `paperclip-verify.sh`, `console/scripts/schema.mjs`).
3. **Next PR (2 hrs):** Fix `scripts/ci-affected.py` blind spots (`bindings/node/`, `editors/`, `tools/`, `packaging/`), fold `pr-source.yml` into `ci.yml`, deduplicate the 21 console check scripts via `node --test`, add `binaryen`/`wasm-opt` to CI `wasm-demo`, and prune landed `.claude/worktrees/` + `.claude/swarm/` archives (reclaiming **100+ GB**).
4. **Wave 39 (already planned):** Roll up the 532 `contracts/amendments/*.md` files into `contracts/v2/`, archive `docs/HANDOFF.md` + old `PARITY.md` wave logs, and merge `prerelease.yml` into `publish.yml`.
