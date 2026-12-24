# PGArbor next generation: the design

2026-12-23. Merged from the history-first (H), smallest-step (S) and user-first (U) proposals and two attacks.
Design only: nothing was built, run or measured for this document.

## 1. Decisions

| Area | Base | Grafted | Dropped |
|---|---|---|---|
| History, freeing space | S: an index of past roots; never reuse page ids; punch holes | H: size cap, keep the old state on reset; U: errors, purge | birth-commit freeing (H, U), thinning (S), in-place page reuse (H, U), history in superblock padding (U) |
| Replication, recovery | S: page-tail backup and standby | H: the redo log, later, with fixes; real byte LSNs with it | physical PostgreSQL replication and tools |
| Developer experience | U: run, review, export | H: reset keeps undo; S: template databases first | `pgarbor.branch` and `pgarbor.as_of` connect options, `--follow-git`, `--confine` |
| Drop-in | U | S, H: listed tool limits | own shell for init scripts |
| Speed | U: measure, then gate | S: durability settings, group commit; H: log design | weakening flush through `wal_sync_method` |

Three rules drive the merge.
1. **Fail closed.** Anything that picks a branch or a past state must fail on a server that does not understand it.
2. **A page, once unreachable, stays unreachable, and its id is never used again.** No rule about who shares a page.
3. **No new way to lose data before the way to back it up exists.**

Parity with PostgreSQL 18.6 keeps priority over all of this (PLAN.md).

## 2. History and time

### What the user does
```
pgarbor history main                                     # time (with zone), LSN
pgarbor branch create look --at '2026-12-23 10:14:05+00'  # prints a URL
pgarbor branch reset main --at 0/1A2B3C --confirm         # old state kept, name printed
```
- A time means the last commit at or before it. Input is an LSN or a timestamp with an offset.
- Every commit in the window is kept. Outside the window is an error naming the oldest time. No nearest match.
- There is no past-time session option. To read the past, branch from it and connect. No SQL grammar is added.
- The documented first way to recover a dropped table: branch at T, `pg_dump -t` it, load it into the live branch.
- Reset rewinds every database, role and sequence of that branch. It lists the commits and databases discarded,
  asks for confirmation, ends sessions, keeps the old head as a named branch and invalidates logical slots.
- The default branch refuses reset and delete until unprotected.

### Mechanism
- A history entry per commit: `(branch, commit_seq) -> time, data_root, extra_databases`, as directory keys under
  page checksums, written in the same directory update that moves the head. Also written by sequence
  mini-commits, reset and apply. Time is `max(clock, previous + 1us)`.
- A new **required** feature bit. The superblock layout and its crc rule (bytes 0..88) do not change, so an old
  binary reads the slot and refuses the whole file (`format/superblock.rs`, `choose_slot` rule 1, checked).
- `RootResolver` (`roots.rs`) learns the entries, so compact, export, doctor and space reports keep them.
- LSN stays `commit_seq x 4096` until the redo log.

### Freeing space
`reclaim`, beside writers and readers:
1. Take a snapshot S. Mark everything reachable from both superblock slots, S's roots (heads, history, fork
   points, named snapshots, retained deleted branches) and every pinned snapshot.
2. The unmarked ids below S's `page_count` are candidates. **Wait the grace time (10 minutes).**
3. Punch them.

Why it is safe: ids are never reused (today `freelist_root` is always 0), so an unmarked page can come back only if
some operation revives an old root. All of these are roots in step 1 or must be made one step under the writer
lock:
- reading a state and pinning it (today two steps, `handle.rs:268-272`, checked);
- reading a history entry and branching or resetting from it.

Pins must carry roots (today only a commit number, `pins.rs`, checked). Compact and reclaim exclude each other.
Candidates live in memory; after a restart they are found again and wait again. Order is always: commit the
history trim, mark, wait, punch. A page punched by mistake is zeros and fails its checksum: it errors, it never
returns other data. It is still data loss, so reclaim first runs in report-only mode and is compared with `doctor`.

**Cost.** A pass reads all distinct reachable pages. Run it after `G = max(256 MiB, reachable / 2)` bytes of
garbage (estimated from released-page counts): at most about 2 bytes read per byte freed once reachable > 512 MiB.

**Growth of apparent size.** Disk use is bounded, the file's length is not. At the measured 48,251 bytes per
small commit and 10 commits/s: 41.7 GB of new ids a day; 16 TiB (assumed ext4 limit) after about 422 days.
`status` shows both sizes, warns at a quarter of the limit, and `compact` resets it. The redo log slows it.
Where a filesystem cannot punch (tested at open), history stays off and `compact` remains.

### Limits and retention
- `pgarbor.history_window` 24h, `pgarbor.history_size` 1 GiB (its own setting, not `max_wal_size`). Whichever is
  hit first trims the oldest.
- Floor: the last 10 minutes are never trimmed by size or disk pressure. So a bulk rewrite cannot erase the state
  just before it, and disk use can exceed the cap by what 10 minutes write.
- Calculated: 1 GiB / 48,251 = 22,253 commits = 37 minutes at 10 commits/s, 6.2 hours at 1/s. At 100/s the
  floor wins: 2.9 GB. `history` and `status` show the real oldest time and whether size or time trimmed it.
  The bytes per commit will be larger with history entries (assumed 1 to 2 more pages; measure).
- Warnings at 80% and 90% of disk or cap. A reserve of pages lets the trim commit, DROP and TRUNCATE run on a
  full disk.
- History never counts in `pg_database_size` or relation sizes.
- `history purge --before T` skips the grace time, after a warning, for secrets and emergencies.
- Temp tables move out of the file before history is on (today they are in it: 434,176 bytes for 10,000 ints).

### Copies of the file
- A plain `cp` of a live file that **finishes within the grace time** is consistent: every page of the state named
  by the copied superblock stays at least that long. A slower copy can have holes; reads of them error.
- A writable open of a file whose file identity differs from the recorded one runs a full verify first.
- `pgarbor backup` ships before punching. Release notes say live `cp` is not a supported backup.
- `detach` and `export` copy only reachable current pages. The reflink path clones the past
  (`pgarbor-branches/src/options.rs:161-187`), so it is not the default once history or holes exist. A test puts
  a marker in old and masked data and searches the output bytes. `export --no-statistics` drops samples.

## 3. Branches and developer experience

### A port per branch
`pgarbor serve` gives each branch its own port from a range (`--branch-ports 5433-5532`), opened on demand and
recorded so it stays stable. `pgarbor branch url NAME` prints it. The main port is the default branch.
- On real PostgreSQL or through a pooler nothing is silently dropped: a branch URL connects there or fails.
- Today one listener serves one branch (`cli/src/cmd/serve.rs`, checked) and `branch exec` already borrows one.
- Containers must publish the port range.

### Who may connect
- A role that the branch inherited from its fork (same OID in the fork point) authenticates against the default
  branch's current record: password, LOGIN, existence. So rotation and DROP ROLE on main reach old branches.
  A role created on the branch authenticates on the branch. Privileges inside the branch are the branch's.
- A branch made from a past time admits only superusers of the default branch unless `--open-to-roles`.
- Creating branches needs superuser (SQL) or access to the file (CLI).
This is a deliberate difference from "a separate cluster", only on branch ports. Document it.

### Commands
- Tests: `CREATE DATABASE t TEMPLATE app` first (copies a root, `commit.rs:246-248`). Verify PostgreSQL's 55006
  when the template is in use (U found no check).
- `pgarbor run [--branch N | --ephemeral] [--from B] [--expires D] -- cmd` sets `DATABASE_URL`.
- Expiry: ephemeral 24h, other `run` branches 7d, hand-made ones none. Expired: deleted, then **purged** after the
  history window, which frees their pages. Sweep every minute in the server and on each writable open. Never the
  default, a protected branch, one with sessions or children.
- `branch list` shows age, last connection and pinned bytes. Warnings in the log and on `branch create` when a
  branch pins much or disk is low.
- Review: diff, compare, export, apply over **all** databases (today refused, `compare.rs:137`), row counts,
  markdown/JSON output. Schema changes reach main through migration files, as in PostgreSQL.
- `status` shows sessions of all branches, so an administrator can find the one pinning disk.

## 4. Drop-in shape

- Image in place of `postgres:18`: the `POSTGRES_*` variables and `_FILE` forms, `PGDATA`, init scripts, port and
  socket, a `postgres -c` front, signals, exit codes, startup log lines.
- The real 18.6 client programs, not rewrites. Adding them is a download: ask with name, source and size.
- TLS (none today, `wire/src/config.rs`), `postgresql.conf`, `ALTER SYSTEM`, `pg_hba.conf`, reload.
- A data directory holding a PostgreSQL cluster is refused and never touched. First start builds into
  `pgarbor.pga.init` and renames on success. Network filesystems are refused or warned.
- Large sorts, hashes and transactions spill to disk.
- Extensions written in C (#136) have their own design unit (p17-ext-design). Until then `CREATE EXTENSION`
  answers as PostgreSQL does for a missing one. pgvector and PostGIS head the compatibility page.
- The page also lists: physical tools, per-branch scope of `pg_dumpall` (use `pgarbor backup` for all branches),
  monitoring extensions (what `pg_stat_statements` returns is unchecked), LSN differences counting commits.
- App matrix (#189): drivers, PgBouncer, pg_dump/restore both ways, ORMs, Testcontainers; run on `postgres:18`
  and PGArbor, outputs compared.

## 5. Speed

Measure first (#138): bytes and pages per commit (also large values), flush share of commit time, group sizes,
spill need, against the pinned PostgreSQL **with equal flush strength**. PGArbor uses a full disk flush on macOS
(amendment storage-04).
- Only an explicit `pgarbor.` setting may weaken the flush. `wal_sync_method` values are accepted and never do.
- `synchronous_commit=off` as PostgreSQL: may lose recent commits, never corrupts.
- Group commit: after each member, **freeze its pages** (move the private boundary) so a later member cannot
  overwrite them in place (`pager/source.rs:53-66`, checked). A failed member then rolls back by root, and each
  member keeps its own history entry. The extra copies may remove much of the gain: measure.

### The redo log (gated)
Build it if measurement shows group commit is not enough, or history at 48 KB per commit is too costly.
H's design: log segments inside the file, logical records, one flush per commit, trees written at checkpoints,
past state = kept checkpoint plus replay; in-memory trees stay the multi-version structure. Changes required:
- Superblock: keep magic, version, crc offset and the 0..88 rule; new fields live in checksummed pages found
  through the tree; make the feature bit durable before the first record. Test today's binary on new files.
- Recovery walks and reserves the whole log chain before truncating or allocating anything.
- Each record has a version and a writer incarnation. After recovery, writing starts a new segment. A valid crc
  with an unknown kind is a hard error.
- Segments are never reused (rule 2); old ones are punched after history, archive and slots release them.
- Superseded unwritten pages are freed by reference count; the dirty set is bounded and triggers a checkpoint;
  the full-disk reserve is sized from that bound.
- No in-place page reuse and no deadlists.
- Unit M0 also measures replay speed; checkpoint spacing is set so a past branch opens in bounded time.
The record size (H assumes about 512 bytes) is unmeasured; no speed or space figure is promised.

## 6. Replication and recovery

| Combination | Answer |
|---|---|
| PGArbor to PGArbor standby, backup, point in time | yes, our format |
| PostgreSQL and PGArbor logical publish/subscribe, both directions | yes, `pgoutput` |
| `pg_dump`/`pg_restore` both ways | yes |
| Physical replication with PostgreSQL, pg_basebackup, pg_receivewal, pg_rewind, pgBackRest, WAL-G | never; 0A000 |

- **Backup**: a stream of every non-free page plus the superblock. **Incremental**: non-free pages with ids above
  the last `page_count`. Nothing is missed after a reset: a page that can be revived was reachable, so it was in the
  earlier backup, and freed pages never return.
- Each writable open records a random writer id in the directory, and compact bumps a page generation. A backup,
  archive or follower is extended only if the source lists its writer id and commit, and the generation matches.
  Otherwise full copy. This catches restored copies and divergence.
- `pg_backup_start` pauses reclaim; released by stop or end of session.
- Archive: page-tail segments with a distinct suffix (`.pgarc`); refuse known PostgreSQL archive tools in
  `archive_command`. History is not trimmed or punched before it is archived; a failing destination shows in
  `pg_stat_archiver` and ends in 53100, never silent loss. `restore` builds a file from a backup;
  `branch reset --at` rewinds a branch.
- Standby: receives reachable new pages and history, verifies identity, runs its own reclaim. Decide the redo log
  before building it, to build the stream once. Synchronous commit must delay visibility without holding the
  writer: its own design note.
- Logical: at `wal_level=logical`, record ordered row changes per commit (not tree differences). Slot creation
  waits for running write transactions and exports the start snapshot. `max_slot_wal_keep_size` invalidates a
  slot. Reset invalidates slots. Apply workers never run on a copied branch.
- Two-phase commit stays at `max_prepared_transactions = 0` (PostgreSQL's default) until asked for.

## 7. Order of work

One engineer per unit; each lands alone, with `./check`, the workspace tests and both PostgreSQL suites no worse.

| # | Unit | Needs | Accepted when |
|---|---|---|---|
| M0 | Benchmark and measurement | - | numbers for section 5 recorded, with method |
| A1 | TLS | - | libpq `sslmode=require` and `verify-full` match PostgreSQL |
| A2 | Image, entrypoint, `postgres` front | - | one compose file passes on both images; refuses a real cluster; killed first start recovers |
| A3 | Config files, ALTER SYSTEM, hba | - | recorded oracle cases |
| A4 | Full-disk behavior and reserve | - | on a full test volume: 53100, DROP works, reopen clean |
| A5 | Spill for large transactions and sorts | M0 | load larger than RAM completes within the memory limit |
| A6 | Temp tables outside the file | - | file does not grow from temp data; parity unchanged |
| A7 | App and driver matrix, compatibility page | A1, A2 | #189 table with real results |
| B1 | Port per branch, `branch url` | - | two drivers and PgBouncer reach the right branch; wrong port fails |
| B2 | Branch authentication rule | B1 | rotate, drop, create-on-branch cases |
| B3 | Protect default; reset keeps old head and confirms | - | CLI end to end |
| B4 | Multi-database diff, export, apply | - | two-database round trip |
| B5 | Expiry, purge, warnings, `run` | B1, B3 | injected clock; space returns after C6; kill at each step |
| C1 | Atomic read-and-pin; pins carry roots | - | forced interleaving test |
| C2 | Feature bit and history entries (off) | C1 | today's binary refuses the file; crash at every write; cost measured |
| C3 | `history`, `--at` for create and reset, past-branch access | C2, B2, B3 | random workload: every recorded moment reads back |
| C4 | `backup`, incremental, restore, verify; marker test for export | C2 | backup under writes restores equal; marker absent |
| C5 | Reclaim, report-only | C1 | agrees with a full trace under concurrent load; no false candidate |
| C6 | Punching with grace; identity check at open | C4, C5 | fault injection; `cp` during writes opens clean; APFS, ext4, XFS free blocks |
| C7 | Retention, cap, floor, purge; turn history on | C6, A4, A6, B5 | day-long run stays in the calculated bound |
| S1 | `synchronous_commit=off`, flush setting | M0 | power-cut tests: only recent commits lost |
| S2 | Group commit with frozen pages | M0, C2 | failed member leaves others intact; isolation suite; gain measured |
| L0 | Redo log gate: prototype and decision | M0, S2 | record size, replay speed, gain measured |
| L1-L4 | Codec and segments; commit path; checkpoint and recovery; history on log | L0 yes | power cut at every point; old binary refuses; upgrade fixtures |
| R1 | Archive, `pg_backup_start/stop`, point-in-time restore | C4, C7 | restore to N random points equals record |
| R2 | Standby, promote, rejoin | R1, L0 | kill tests; diverged source refused |
| R3 | Publisher and slots | L0 | real PostgreSQL subscriber matches, including in-flight transactions at slot creation |
| R4 | Subscriber | - | real PostgreSQL publisher matches |
| R5 | Synchronous standby | R2 | acknowledged commits survive failover |

Order: M0 and A first, then B and C; S beside them after M0; then L and R. `parallel query` waits for profiles.
Real PostgreSQL tests use an own container, never the shared oracle.

## 8. Contract amendments needed

1. Storage: history feature bit; "page ids are never reused" made a contract; reclaim, grace and punching (changes
   the STORE-13 pin contract and STORE-15's planned reuse); a VFS punch call.
2. Branches: history keys, writer ids, page generation, file identity; expiry, protection and port metadata;
   roots from history in the resolver; detach default.
3. CLI and wire: many listeners per server, `branch url`, `run`, reset confirmation; branch authentication.
4. Wire and server: TLS, configuration files.
5. Backup stream and archive segment formats.
6. Later: group commit (ARCHITECTURE section 5), redo log format and recovery, byte LSNs
   (`storage-wal-positions`), change records and replication protocol.

## 9. How each fatal and serious flaw is answered

| Flaw | Answer |
|---|---|
| Old binary erases upgraded file | crc rule unchanged; required feature bit (2) |
| Sweep frees reused pages; compaction loses births; reset revives listed pages | no reuse, no birth rule, mark from roots |
| Incremental backup misses revived pages | non-free page stream plus tail; generation (6) |
| Group commit corrupts members | freeze between members (5) |
| Option silently ignored; anyone reads the past | options dropped; ports; branch auth; superuser for past (2, 3) |
| Live `cp` corrupt | grace time, identity check, `backup` first, documented (2) |
| Thinning moves the restore point | no thinning |
| `--follow-git` writes to main | dropped |
| Cache key cannot be looked up | ids never reused |
| Log tail, stale and unknown records; checkpoint on full disk; dirty memory | redo log list (5) |
| Unbounded file, punch order | cap, floor, apparent-size warning, trim then punch (2) |
| Followers grow or diverge; slots lose changes | follower reclaim, writer ids, slot waits (6) |
| Unchecksummed history; history before freeing | directory keys; C6 before C7 |
| Redo log was a sketch | H's design with fixes, gated (5) |
| Read-and-pin race | one locked step (C1) |
| Detach copies the past | copy export, marker test (2) |
| Expiry frees nothing; forgotten branch | purge after window, default expiry, warnings (3) |
| Reset loses other data, breaks subscribers | branch-and-copy first; confirm, keep head, invalidate slots (2) |
| `pg_dumpall` one branch; copied subscriptions | documented; no apply workers on copies |
| `restore` overloaded; history tied to `max_wal_size`; archive names | separate words, setting and suffix |
| No TLS, clients or volume handling | section 4 |
| Flush weakened by copied settings | explicit setting only |
| Diff refuses multiple databases; home-made shell | B4; real clients |
| Reset loses the old head; unprotected main; bare times; disk-full drops history | always kept; protected; offset required; floor |

## 10. Checked and assumed

**Checked here** (lane-p19-join, 940d0f3d): superblock layout, crc range and fail-closed rule; `cow_write` in-place
overwrite; pin contract; snapshot's two steps; `RootResolver`; recovery locking and truncation; reflink detach
options; one branch per `serve`. Other code lines and the measured sizes are taken from the facts and attack
documents, which name them.

**Assumed, to prove before relying on it:** hole punching on APFS, ext4, XFS; the ext4 size limit; history entry
cost; record size and replay speed; group commit gain; PostgreSQL, driver and PgBouncer behavior named here (from
memory); that no other cache or path revives a root (C1 and C5 audit it). Not read: the output of p17-ext-design.

**Known weak points:** reclaim reads the whole reachable database each pass; until the redo log the default history
is short on busy databases; one writer remains, so write-heavy many-core loads will trail PostgreSQL.

## Decisions by the owner (2026-12-23)
- History is on by default: 24 hours, at most 1 GiB.
- File-level tools and physical replication with PostgreSQL: not supported now, stated openly, on the roadmap as a bridge (https://github.com/alliecatowo/pgarbor/issues/196). Where this document says "never", read "not now"; do nothing that makes the bridge impossible.
