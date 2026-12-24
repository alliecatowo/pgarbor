> Read on 2026-12-23 at an older commit. Since then: prepared transactions work when `max_prepared_transactions` is above 0, publications and subscriptions exist as catalog objects, autovacuum runs, and `VACUUM` gives freed slots back to new rows. The storage part still holds.

# How PGArbor stores data today (base for the design)

Read at `lane-p19-join` commit 940d0f3d (2026-12-23). Paths are under that worktree's `crates/`.
"Measured" numbers come from an older release binary (`suites` worktree, af927abe, 2026-12-22), on a loaded
machine (load about 20), one run each. Sizes should hold; times are rough. "Assumed" marks what I did not check.

## Short answers
- One file, copy-on-write B+trees, no write-ahead log. A commit appends new pages and flips a superblock.
- A branch is one record pointing at a tree root. Making one costs one directory update.
- Old versions stay in the file until `compact`, but **nothing lists past commits or their times**.
- Nothing frees space in place. VACUUM never shrinks the file.
- One process writes a file. Sessions share it inside that process.
- No replication slots, no streaming, no real WAL, no two-phase commit.

## File format
- Two superblock slots (4096 bytes each) at offsets 0 and 4096, then pages from offset 8192
  (`pgarbor-storage/src/format/consts.rs:1-35`). Default page 8 KiB, 4 to 64 KiB.
- Superblock: format version 1, feature bits, page size, db_uuid, commit_seq, directory_root, page_count,
  freelist_root (**always 0**), created_unix_ms, crc (`format/superblock.rs:1-22`).
- Page: 32-byte header with magic, kind (leaf, internal, overflow, freelist), page_id, commit_seq and crc32c
  (`format/page.rs:1-15`). A page records which commit wrote it, not when.
- Feature bits 32-34: row placement, long values, long keys (`consts.rs:48-59`).

## Trees and keys
- The superblock points at one **directory tree**: branch records, names, container metadata (ARCHITECTURE §6).
- Each branch record points at one **data tree per database** (`data_root` = `postgres`, plus `extra_databases`;
  `pgarbor-branches/src/record.rs`). Roles and databases live only in database OID 5's tree
  (`pgarbor-core/src/shared_keys.rs:1-5`).
- Key prefixes: space 1 catalog, 2 sequences, 3 branch-local metadata (dead rows, free slots, row positions),
  OID >= 16384 relation data (ARCHITECTURE §4). Table rows are `[relid][rowid]`, index entries `[indexrelid][key]..`.

## Commit and crash recovery
- Order: write new pages past page_count, fsync, write the *other* superblock slot with commit_seq+1, fsync
  (`container/write.rs:12-31`). A failed fsync poisons the handle.
- Recovery: take the newest valid slot, cut the file at its page_count, remove temp files. No replay
  (`container/recovery.rs:4-6, 138-154`).
- Two fsyncs per writing commit, **no group commit** (`pgarbor-core/src/commit.rs:28`). One writer mutex per file
  covers apply and both fsyncs (`container/handle.rs:8-12`), so commits on all branches and databases queue.
- A read-only transaction writes nothing (`commit.rs:7`; measured: SELECT adds 0 bytes).

## Transactions, snapshots, visibility
- A snapshot is one committed superblock plus that branch's root (`container/snapshot.rs:3-10`,
  `pgarbor-core/src/txn.rs:11-18`). Taking it is O(1). READ COMMITTED takes one per statement;
  REPEATABLE READ keeps the first.
- Uncommitted writes live in a per-transaction in-memory map, applied to the branch head at commit
  (`overlay.rs`, `commit.rs:207-270`). I saw no spill to disk, so a large transaction is bounded by RAM.
  (Storage spills *pages* above 64 MiB during commit, `container/options.rs:60`.)
- Conflicts: in-memory row/key locks, wait-for graph, SSI tracker (`locks/`, `ssi.rs`).
- A table row holds **one version**. UPDATE replaces it, DELETE removes the key; older versions exist only in
  older trees. The row header has xmin, cid, xmax, slot (`ctid`), root (`pgarbor-common/src/rowver.rs`). These
  serve PostgreSQL-visible columns and behaviour, not an MVCC visibility check over many versions.
- Transaction ids persist only as a `next_xid` counter written with each commit (`commit.rs:268`,
  `engine.rs:204`). Rolled-back ids are kept in memory only (`aborted.rs`). There is no commit log
  (xid -> outcome, position or time).
- Row ids and OIDs are in-memory counters seeded from committed data (`alloc.rs:1-22`).
- Sequences commit on their own, one mini-commit per 32 values (`sequence/store.rs:20-38`).

## Branches: how made, what is shared
- Create = load source record, insert a new record with the same roots, one commit
  (`pgarbor-branches/src/ops.rs:108-135`; engine first flushes sequence state). All pages are shared until
  written (copy on write). Measured: **+8,192 bytes** to create a branch; first one-row update on it +32,768.
- Sources: a branch head, a source's fork point, or a named snapshot. **No "at time T" or "at commit N".**
- The record holds: parent, created_at_seq, head_seq, created/updated/deleted unix ms, generation, named
  snapshots (max 1024, `record.rs:69`), extra databases, and a retained **fork point** (source id, seq, ms, roots).
- Reset moves the head roots and bumps generation, so open transactions cannot commit onto it
  (`record.rs`, `commit.rs:221`). Delete keeps roots by default (restorable) until purge (`ops.rs:184-260`).
- `compare` skips shared subtrees, so cost follows the divergence (`compare.rs:9-24`). Also: `diff` (schema),
  `apply` (row and sequence changes to the parent, refuses on conflict), `detach`/`export` to a new file
  (reflink or copy).
- `.pgabranch` handle: small JSON naming file and branch (ARCHITECTURE §6).

## What is kept of the past, and when space is freed
- Every commit leaves the previous pages in place (append only). **All old trees are physically there**, but only
  the current directory root (and, for recovery, the previous superblock slot) leads to any.
- Kept on purpose: branch heads, fork points, named snapshots, retained deleted branches, reset recovery snapshots.
- Time is recorded only in the superblock (creation) and branch records (created, updated, deleted, fork,
  snapshot). **No map from commit_seq or time to a root.** `commit_seq` is the only commit order.
- Space is reclaimed only by `compact`: copy every reachable page to a new file, fsync, rename
  (`gc/compact.rs:1-28`). It holds the writer lock throughout (readers continue), needs free disk for the live
  data, and is run by hand (CLI `compact`, `Database::compact`); I found no automatic caller. The CLI form needs
  the file not open elsewhere.
- VACUUM works on row bookkeeping (dead-row records, free `ctid` slots; `pgarbor-exec/src/heap_space.rs:1-35`,
  amendment `exec-row-order`). It frees no file pages. VACUUM FULL rewrites a table inside the file and, being
  append only, grows it until `compact` (inferred from the design; not measured).
- Snapshot pins exist but are not needed for safety today; they are the hook for in-place reuse
  (`container/pins.rs:3-8`).

## Sessions and processes on one file
- Writable open takes an exclusive OS lock, read-only takes a shared one (`recovery.rs:140`). So: one writing
  process, or several read-only ones. Measured: a second `exec` gets `database file "a.pga" is in use by another
  process`.
- All sessions are threads in one process sharing one `Engine` (`engine.rs:1-7`). Locks, SSI, sequence cache,
  exported snapshots, announcements, aborted ids are process memory.
- `pgarbor serve` serves one branch per listener (`cli/src/cmd/serve.rs:1`); a control socket lets
  `branch exec` get a listener for another branch (`cli` control module header, Unix only).

## Costs that grow
Measured, one table `t(id int primary key, v text)` with 100,000 rows of 80 characters:

| Step | File growth (bytes) |
|---|---|
| empty file | 32,768 total |
| 100,000 rows inserted in one statement | 14.09 MB (about 141 bytes per row with index) |
| one autocommit insert / update | 40,960 / 57,344 (5 / 7 pages) |
| 100 autocommit single-row updates, two runs | 4,825,088 / 5,668,864 (48 to 57 KB each) |
| the same 100 updates in one transaction | 925,696 |
| delete 50,000 rows | 4,128,768 (growth) |
| VACUUM after it | 40,960 (no shrink) |
| temp table with 10,000 ints | 434,176 (temp data goes into the file) |
| 1,000 nextval | 1,048,576 |
| compact at the end | 26,476,544 -> 14,671,872 (one extra branch still pinning its fork) |

100 autocommit updates took 0.92 s including process start (about 9 ms or less per commit here).

Calculation, not measured: at 10 small commits per second and 48,251 bytes each, the file grows
48,251 x 10 x 86,400 = about **42 GB a day** without compaction. Bigger trees and more indexes cost more per commit.

| Grows with | What |
|---|---|
| age / write count | file size (until compact) |
| database size | compact time and temporary disk, `doctor`/verify, space report, export/detach copy, VACUUM and the page replay behind size figures (O(table), `heap_space.rs`) |
| tree depth (log) | reads, commit write amplification |
| number of branches | directory size (log per commit); space each branch pins as parents move on; compact and space tracing visit all roots (shared pages once); listing O(branches) |
| transaction size | memory |
| nothing (flat) | open and recovery (no replay, `recovery.rs:4`), branch create, taking a snapshot |

Catalog snapshots are cached and checked with one point read (`pgarbor/src/ctx_build.rs:8`).

## Already there for replication, WAL, LSN, two-phase commit
- **LSN:** `commit_position()` = commit_seq x 4096 (`handle.rs:240-245`, amendment `storage-wal-positions`).
  `pg_current_wal_lsn`/`insert`/`flush` return it (measured `0/D8000`). `pg_lsn` type and arithmetic exist;
  `pg_walfile_name` family is arithmetic only. The difference of two positions counts commits, not bytes, and it
  does not move inside a transaction. A copied file starts from the original's position.
- **Still 0A000:** `pg_switch_wal`, `pg_create_restore_point`, `pg_backup_start/stop`, WAL summaries (same amendment).
- **Slots:** `pg_replication_slots` view exists and is empty; `pg_create_physical_replication_slot` and
  `..._logical_...` answer 0A000 (measured). `show wal_level` says `replica`.
- **Protocol:** a replication connection is refused with FATAL 0A000 (`pgarbor-wire/src/startup_flow.rs:153`).
  No walsender, logical decoding or change stream. Assumed: no publication/subscription data flow (not checked).
- **Commit timestamps:** `track_commit_timestamp` is off; `pg_last_committed_xact` is 0A000
  (`pgarbor-exec/src/session_fns.rs:19`).
- **Two-phase commit:** grammar is parsed; `max_prepared_transactions` is fixed at 0. PREPARE TRANSACTION
  fails as on a default PostgreSQL ("prepared transactions are disabled"), COMMIT/ROLLBACK PREPARED say the id
  does not exist (`pgarbor/src/txn_block.rs:501-563`). `pg_prepared_xacts` view exists. Nothing is persisted.

## What this means for the design (my reading)
1. History is nearly free to *keep* (pages are already there) but must be *indexed*: a record per commit, or per
   interval, of (commit_seq, time, directory_root), treated as a root by compact. One directory root covers
   every branch at once.
2. Retention then needs a way to free pages without rewriting the whole file (freelist is reserved, unused;
   pins and page commit_seq are possible inputs). Write amplification sets the price of history.
3. Replication has no log to ship. A change stream would have to come from tree differences between commit roots
   (the `compare` walk) or be newly recorded at commit; PostgreSQL's physical WAL format cannot come from either.
4. Commit throughput is limited by one writer and two fsyncs per commit.
5. Two-phase commit and persistent slots need durable state that does not exist yet (the write set and locks
   live only in memory).
