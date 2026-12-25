# PGArbor master handoff

Written 2026-12-24 for the next engineer or agent (Codex), last updated that day at 17:50, with the weekly usage at 99%. It says what PGArbor is meant to become, how it is built and
why, where it stands, what was being worked on, what is open and how to work faster than we did.
Numbers come from real runs and name their revision. Where something was not checked, it says so.

**Contents**
1. [The goal](#1-the-goal)
2. [Where it stands](#2-where-it-stands)
3. [Your first hour](#3-your-first-hour)
4. [Work faster: read and port PostgreSQL's source](#4-work-faster-read-and-port-postgresqls-source)
5. [Where PostgreSQL's code is, and which part of ours answers to it](#5-where-postgresqls-code-is-and-which-part-of-ours-answers-to-it)
6. [Architecture today](#6-architecture-today)
7. [Decisions and their reasons](#7-decisions-and-their-reasons)
8. [Open work, in order](#8-open-work-in-order)
9. [PostgreSQL's test files that still differ](#9-postgresqls-test-files-that-still-differ)
10. [Work that was cut off](#10-work-that-was-cut-off)
11. [Speed](#11-speed)
12. [The next generation: history, branches, replication](#12-the-next-generation-history-branches-replication)
13. [After parity](#13-after-parity)
14. [How to check work](#14-how-to-check-work)
15. [Rules](#15-rules)
16. [Traps we fell into](#16-traps-we-fell-into)
17. [Decisions only the owner can make](#17-decisions-only-the-owner-can-make)
18. [Map of the documents](#18-map-of-the-documents)

---

## 1. The goal

**PGArbor is PostgreSQL, in one file, with branches.** Someone swaps their PostgreSQL server for PGArbor, for tests,
local development or production, changes only the provider, and everything works.

1. **Parity first.** Everything that can be done in PostgreSQL 18.7 can be done here, with the same result, error, lock
   and plan. There is no deviation from PostgreSQL's behavior. When a question comes up, do what PostgreSQL does.
2. **Features are extras on top.** Branches, undo, a nicer shell: without them it is still just PostgreSQL.
3. **Then speed.** As fast as PostgreSQL, also in edge cases; after that faster, lighter and with less memory.
4. **Then the product around it.** SDKs, IDE and framework plugins, a web dashboard, a better site.

The inspiration is **Neon's developer experience with SQLite's shape**: branch from any moment, a database per pull
request or agent, all in one local file and without a cloud.

"100% complete" means: PostgreSQL's own regression and isolation suites pass, applications, drivers and tools work
unchanged, and there is no known difference left. The numbers below are a measure of that, not the goal itself. Several
of the worst gaps (missing `pgcrypto`, very slow serial columns) are visible in no regression file.

## 2. Where it stands

### Numbers (updated 2026-12-25, Wave 5 `2f1a54e47`)

| Measure | Result | Revision |
|---|---|---|
| PostgreSQL's regression files | **208 of 235** (PostgreSQL itself: 203 in the same setup) | `2f1a54e47` (Wave 5), with `regress-library` |
| PostgreSQL's isolation files | **130 of 130** (`0` diff lines; PostgreSQL itself: 128) | `2f1a54e47` (Wave 5) |
| The same for `main` | 176 of 235, 123 of 130 | `90511f270`, without the test library |
| Differing lines in the regression files | **6,110** (down from 11,206 -> 8,923 -> 6,243 -> 6,240 -> 6,110) | `2f1a54e47` |
| Workspace Rust tests (`nextest`) | **6,754 / 6,754 passed** (0 failed, 6 skipped) | `2f1a54e47` |
| Our recorded cases | 5,828 of 5,837 on Linux, 5,826 on a Mac (0 lost) | `2f1a54e47` |
| Random queries compared with 18.7 | 3,000 queries (9,000 runs), 0 new wrong rows, 0 crashes | `2f1a54e47` |
| 180s `kill -9` stress test | 24,549 txns, `errors {}`, `BAD 0 []`, 0 differing tables | `2f1a54e47` |
| 8-client TPS (`synchronous_commit = on` / `off`) | **562.4 TPS** (real fsync) / **14,589.3 TPS** (deferred; PG `fsync=off`: 20,461.1) | `2f1a54e47` |

- **Waves 0.5–5 delivered on `parity/integration` / PR `#233` (`release/2026-12-24-d`)**:
  - **Harness & CI**: default-on `PsqlContainerPool`, batched NDJSON corpus (~25s), warm `shared_server` isolation, `ci-affected.py`, build-once 4-shard SHA-pinned CI.
  - **Parity**: `pg_node_tree`, stored-expression token rewriter, custom partition opclass comparators, `plancache.rs`, `pg_stat_statements`, `DELETE FROM pg_class`, `VACUUM FULL pg_class`, `#151` `sql_drop`, PG 18.7 planner port core + `RightSemi`/`RightAnti` + `SharedHashTable` parallel hash join, `pull_up_merge`, `prepunion`, `alter_table`, `create_view`, `opr_sanity`, `rowsecurity`, `sqljson`, `sysviews`, and **130/130 isolation**.
  - **Extensions**: `seg` 1.1–1.4, pure-Rust `pgcrypto` extra digests + constant-time modexp, `isn`, `tsm_system_*`, `postgres_fdw`, `bloom`, `intagg`, `pg_stat_statements`.
  - **Speed**: group commit, crash-safe deferred `synchronous_commit = off`, deferred sequence ceilings, `O(log N)` `scan_rev`, `work_mem` disk spill, GiST/SP-GiST trees, sorted bulk B-tree index builds, lazy streaming `VirtualScanSource`.
  - **Next-gen & drop-in**: history retention & hole-punch reclaim, persistent branch ports, `--at` branch create/reset, `history`/`run`/`branch protect|unprotect|sweep|url`, backup/restore/PITR/`.pgarc` archive, primary/standby/promote, `pgoutput` logical replication, `argv[0]` `initdb`/`postgres`/`postmaster` dispatch, `postgresql.conf`/`auto.conf`/`pg_hba.conf`/`ALTER SYSTEM` sync.
  - **Synced `origin/main` Codex PRs**: through `#276` (`3177f643c`).
  - **Owner-approval-gated items**: external TLS crate (`#235`), external Docker images / ORM matrix (`#189`), compiled C extensions (`#136` RFC 003), human approval to merge PR `#233` into protected `main`.

- **Newer than the full run.** Since then `conversion`, `create_type`, `foreign_key`, `copy2`, `alter_generic`, `select_views`,
  `vacuum_parallel` and `regex` match in single runs on the merged code (`8f2f42d4f`). The full run of `ecd4b23df` gave 196. The one of `2d17f9a0b`
  gave 199: `attribute_version`, `generated_virtual` and `temp` are new, and `tsrf` is the only file that passed before and fails (repair in the landing queue).
- **The test library.** Many regression files need functions from PostgreSQL's `regress.c`. We have them in Rust in
  `crates/pgarbor-regress`, behind the cargo feature `regress-library`, off by default. All numbers since `c802e68a9` were measured with it.
  Always say so next to the number.
- **`multiple-row-versions` can run into a time limit** on an overloaded machine. It passed in the full run of `ecd4b23df`.
- PostgreSQL itself fails 32 regression files in our setup (platform, collation, libraries). So 29 regression files and
  5 isolation files are really ours.
- 2 recorded cases differ on a Mac only, in the last digit of a floating point function. 9 cases can't be recorded by
  our reference server. They count as open.

### Branches and pull requests

| Where | What |
|---|---|
| `main` | everything up to #231 |
| `parity/integration` | the working branch: every tested piece lands here first |
| #233, draft, `release/2026-12-24-d` | everything on `parity/integration` that `main` lacks. Stays a draft until the owner says otherwise |
| `lane/<name>` | one piece of work, in its own worktree, on the owner's Mac only |
| `wip/<name>` | the same work on GitHub while it has not landed (section 10) |

### What landed last (in #233)

Extensions `unaccent`, `fuzzystrmatch`, `tablefunc`, `dict_int`, `dict_xsyn`, `uuid-ossp`, `file_fdw`, `dblink`, `pgcrypto`, `lo`, `tcn`,
`moddatetime`, `autoinc`, `insert_username`, `refint`; all character set conversions; `CREATE TYPE` with `ELEMENT`, `ANALYZE` and `SUBSCRIPT`;
same-named tables of two schemas in one query; views that read the wrong table; drivers (server-side cursors, JDBC key lookup, 65,535
parameters); `VACUUM` that gives room back while others work; query identifiers; `DROP DATABASE` that waits for sessions to leave; indexes for
`LIKE` in the default collation; simple sub-queries of `UPDATE ... FROM` and `DELETE ... USING` are merged like in `SELECT`; JSON aggregates as
PostgreSQL builds them; B-tree sizes with deduplication; PostgreSQL's C test library; `VACUUM` that frees every row no open snapshot can see (#234);
direct changes to some system catalogs; a table's own row type in its defaults and partition key; `postmaster.pid` and control data.

## 3. Your first hour

```bash
mise install                       # tools; prefix cargo with `mise exec --`
```
```bash
cargo build -p pgarbor-cli         # then: ./target/debug/pgarbor --help
```
```bash
./check --help                     # recorded cases through the embedded API; no arguments runs all
```

1. Read section 1, 4, 6 and 8 here, then `AGENTS.md` and `contracts/ARCHITECTURE.md`.
2. Start the reference server: `cd harness && uv run python -m pgarbor_harness oracle up`.
3. Take the first item of section 8 that is not in work, and read PostgreSQL's code for it first (section 5).
4. Look at the `wip/*` branches on GitHub for unfinished work (section 10).

## 4. Work faster: read and port PostgreSQL's source

### What cost the time

Measured over ten engineers on December 24, 13.3 hours of their time together:

| Share | Spent on |
|---|---|
| 27% | trying statements on PostgreSQL and on PGArbor and comparing |
| 32% | Rust builds, and builds with tests |
| 13% | PostgreSQL's test files and random queries |
| 11% | waiting for a landing slot |
| 15% | thinking and writing code |
| 2% | reading and searching |

**About 85% was process, and almost nothing was reading PostgreSQL's code.** The reasons:

- **We worked backwards from differences.** An engineer saw a differing line, guessed a cause, repaired it, built, and
  compared again. Each repair fixed a few lines and the next difference was one line below. PostgreSQL's behavior is
  the sum of its code, so guessing it from the outside takes many rounds.
- **Every engineer compiled the whole engine.** It is about 580,000 lines of Rust in 15 crates, several engineers built
  at once in separate worktrees, and the load was 30 to 40 all day.
- **Every small piece paid the full price of landing:** 280 seconds on average on this machine, 12 to 15 minutes on
  GitHub before that. In the whole landing log 229 tries
  landed and about 200 were refused: 85 for merge conflicts, 58 for failing Rust tests, the rest mostly for recorded cases
  that no longer passed.

Very large combined batches were no cure. They took a day, collided with each other, and reviews still found
wrong rows in them. What was missing is not more or fewer checks but **the right source to write from**.

### Builds: what makes them slow and big

Found on December 24. Items 1 and 4 are done. Item 2 is done in the swarm scripts only.

1. **`crates/pgarbor/tests` built 105 separate test programs.** Each links a whole copy of the engine, about 160 MB. That is nearly all of the 16 to
   19 GB in each work folder, and of the 52 GB in the folder the landing tests use. `wip/fast-1` moves 104 of them into the one program `it`;
   `replace_memory.rs` stays alone, because it replaces the memory allocator. Landed: all 2,767 tests still run, and the test build of this crate takes 1.1 GB. New tests always go into `it`.
2. **Incremental builds are off** (`incremental = false` under `[profile.dev]` in `Cargo.toml`). Measured with a one-line change in
   `pgarbor-catalog`: about 70 s without, 8 to 21 s with it, for 4.4 GB instead of 1.1 GB. Set `CARGO_PROFILE_DEV_INCREMENTAL=true` (the swarm scripts do).
3. **Every new work folder builds everything from zero.** Idea, not tried: copy a finished `target` folder with `cp -cR` (takes no space on APFS) and give
   the unchanged source files an older time than the build. Check that tests using `CARGO_MANIFEST_DIR` then read the right folder.
4. **The full suites use the release profile** with `lto = "thin"` and `codegen-units = 1`: 4 min 43 s for one build. The suite script now
   turns both off through environment variables.
5. **Five crates are very large:** types, sql and catalog with about 104,000 lines each, exec 71,000, plan 48,000. Any change compiles the whole crate again.
   Moving generated tables into crates of their own would help.
6. Three hung commands cost up to 28 minutes each: `ls` is an alias for `eza` on the owner's Mac and can hang without a terminal. Use `/bin/ls`.

### Do this instead

**Port whole PostgreSQL files, function by function, and check once at the end.**

1. Take one unit of PostgreSQL's code with a clear edge, such as `allpaths.c` with `joinpath.c`, or `ruleutils.c`.
2. Translate it function by function: same function names in snake case, same order, same conditions, same comments
   where they explain a rule. Name the C function in a comment above each one.
3. Replace our approximation completely. Do not patch it in parallel.
4. Build with `cargo check` while writing. Run nothing else until the unit is whole.
5. Then one full check: Rust tests, recorded cases, both PostgreSQL suites, random queries. Repair what it shows.
6. Land it as one piece.

This will not make everything right the first time. It moves the work from many rounds of guessing to a few rounds of
repairing, because a faithful translation is wrong only where the translation is wrong.

**Where it fits and where it does not**

| Port closely | Do not port |
|---|---|
| Planner: paths, costs, plan creation, `setrefs` | Storage: heap pages, buffers, WAL, checkpoints |
| `ruleutils.c`: how views and expressions are printed | Processes, shared memory, latches |
| `EXPLAIN` output | Heap visibility: ours is copy-on-write, see section 6 |
| Type functions, `numeric`, date and time, `jsonb`, text search, regular expressions | Physical replication |
| `parse_*.c`: name and type resolution and their errors | Memory contexts, `elog` and other C plumbing |
| Commands: checks, their order and their messages | |
| PL/pgSQL, contrib modules | |

For the right column take PostgreSQL's *rules* (what a snapshot sees, which lock conflicts, what `VACUUM` may remove)
and build them on our storage.

**The parser** is `sqlparser` 0.63 with about 23,000 lines of rewrites and checks around it, and a steady source of small bugs
(a comma in an array literal, `NOT VALID` in a `USING` expression). A parser generated from PostgreSQL's `gram.y` and
`scan.l` would remove that whole class. Worth doing early, as one unit.

### License

PostgreSQL's license allows copying and changing its code if its copyright notice stays with it. Our code is
MIT OR Apache-2.0, which fits. Before the first ported file lands: add PostgreSQL's `COPYRIGHT` text to the repository
as a third-party notice and mark ported files at the top. Some code already follows PostgreSQL's data files (character
set maps, `unaccent.rules`), so the notice is due in any case. RFC 001 asks for "an original storage engine and planner
rather than copying incompatible code into the source tree without licenses and provenance". Storage stays original. A
planner ported with license and provenance goes against the first half of that sentence. The owner has left the choice to the engineer
(section 17), so write the amendment when the first whole file is ported. PostgreSQL's notice is in `THIRD_PARTY_NOTICES.md`.

## 5. Where PostgreSQL's code is, and which part of ours answers to it

- On the web: <https://github.com/postgres/postgres/tree/REL_18_7>
- As a release: <https://www.postgresql.org/ftp/source/v18.7/>
- On the owner's Mac it is unpacked already; the path is in the local notes (section 18).
- Good starting points inside it: the `README` files in `src/backend/optimizer`, `src/backend/access/nbtree`,
  `src/backend/storage/lmgr`, `src/backend/executor` and `src/backend/utils/adt`. `src/backend/optimizer/README` explains the
  whole path search.

| Subject | PostgreSQL (`src/backend/` unless said) | Lines | PGArbor |
|---|---|---|---|
| Grammar, lexer | `parser/gram.y`, `scan.l`, `parse_*.c` | 59,900 | `pgarbor-sql/src/parser*.rs`, `lex.rs`, `strict_check.rs`, `binder/` |
| Rules and views | `rewrite/rewriteHandler.c`, `rowsecurity.c` | 9,500 | `pgarbor-sql/src/rewrite.rs`, `binder/view_dml.rs`, `binder/rls.rs` |
| Printing SQL | `utils/adt/ruleutils.c` | 13,800 | `pgarbor-sql/src/deparse/` |
| Path search | `optimizer/path/allpaths.c`, `joinpath.c`, `joinrels.c`, `indxpath.c`, `equivclass.c`, `pathkeys.c` | 95,200 for all of `optimizer/` | `pgarbor-plan/src/paths.rs`, `joins/`, `join.rs`, `index.rs`, `bitmap_paths.rs` |
| Costs and row estimates | `optimizer/path/costsize.c`, `utils/adt/selfuncs.c`, `optimizer/util/plancat.c` | | `pgarbor-plan/src/cost.rs`, `join_cost.rs`, `join_size.rs`, `relstats/` |
| Preparing the query | `optimizer/prep/prepjointree.c`, `optimizer/plan/subselect.c`, `initsplan.c`, `optimizer/util/clauses.c` | | `pgarbor-plan/src/pull_up.rs`, `semijoin.rs`, `subplan.rs`, `simplify.rs`, `inline.rs` |
| Upper plan | `optimizer/plan/planner.c`, `createplan.c`, `setrefs.c` | | `pgarbor-plan/src/planner.rs`, `upper.rs`, `build.rs`, `setrefs.rs`, `agg/` |
| Parallel plans | `add_partial_path`, `generate_gather_paths` in `optimizer/` | | `pgarbor-plan/src/parallel.rs`, `parallel/` |
| Partitions | `partitioning/partprune.c`, `partbounds.c` | 9,400 | `pgarbor-plan/src/partprune/`, `prune.rs`, `pgarbor-exec/src/partition.rs` |
| `EXPLAIN` | `commands/explain.c` | | `pgarbor-plan/src/explain*.rs`, `pgarbor-exec/src/explain_exec.rs` |
| Executor | `executor/node*.c`, `execExprInterp.c`, `execMain.c` | 77,400 | `pgarbor-exec/src/node_*.rs`, `eval*.rs`, `execute.rs` |
| Re-reading a changed row | `EvalPlanQual` in `execMain.c` | | `pgarbor-exec/src/recheck.rs`, `restart.rs`, `node_lock.rs` |
| Schema changes | `commands/*.c`, most of all `tablecmds.c` | 106,000 | `pgarbor-catalog/src/ddl/`, `pgarbor-exec/src/ddl_*.rs` |
| Catalogs | `catalog/`, `include/catalog/*.dat` | 46,000 | `pgarbor-catalog/`, `pgarbor-types/src/catalog_data/` |
| Types and functions | `utils/adt/` | 196,000 | `pgarbor-types/` |
| Regular expressions, text search | `regex/`, `tsearch/` | 24,400 | `pgarbor-types/` |
| `VACUUM`, `ANALYZE` | `commands/vacuum.c`, `analyze.c`, `access/heap/vacuumlazy.c`, `heapam_visibility.c`, `postmaster/autovacuum.c` | | `pgarbor-exec/src/analyze/`, `row_order.rs`, `heap_space.rs`, `pgarbor/src/autovacuum/` |
| Locks, snapshots, serializable | `storage/lmgr/lock.c`, `deadlock.c`, `predicate.c`, `storage/ipc/procarray.c` | 64,100 for `storage/` | `pgarbor-core/src/locks/`, `ssi.rs`, `txn.rs` |
| Prepared transactions | `access/transam/twophase.c` | | `pgarbor-core/src/twophase.rs` |
| Sequences | `commands/sequence.c` | | `pgarbor-core/src/sequence/` |
| Replication | `replication/`, `replication/pgoutput/` | 44,900 | catalog objects only, see section 12 |
| Protocol | `tcop/postgres.c`, `libpq/` | | `pgarbor-wire/`, `pgarbor/src/extended.rs` |
| Settings | `utils/misc/guc_tables.c` | | `pgarbor/src/guc*.rs` |
| PL/pgSQL | `src/pl/plpgsql/src/` | 20,200 | `pgarbor-sql/src/plpgsql/`, `pgarbor-exec/src/plpgsql/` |
| Extensions | `contrib/` | 106,400 | `pgarbor-catalog/src/ddl/contrib_scripts/`, `pgarbor-types/src/contrib/` |
| Tests | `src/test/regress`, `src/test/isolation`, `contrib/*/sql` | | run by the harness, section 14 |

## 6. Architecture today

The contract is `contracts/ARCHITECTURE.md`; changes to it are files in `contracts/amendments/` (about 490). This section
is the short version with what the contract does not say. More detail on storage with measured costs:
[`docs/design/engine-facts.md`](design/engine-facts.md).

### Crates, from the bottom up

| Crate | Lines | What it does |
|---|---|---|
| `pgarbor-common` | 3,000 | ids, `PgError`, SQLSTATEs, the `KvRead`/`KvWrite` traits, key encoding |
| `pgarbor-storage` | 14,700 | the file: pages, copy-on-write B+trees, commit, recovery, `compact`, `doctor` |
| `pgarbor-fault` | 4,100 | torn writes, lost flushes, full disk, for tests |
| `pgarbor-branches` | 7,200 | branch records, reset, compare, apply, detach, export |
| `pgarbor-types` | 97,900 | values, input and output, operators, functions, built-in catalog data, contrib functions |
| `pgarbor-catalog` | 103,200 | catalog model, all schema changes, `pg_catalog` and `information_schema` views |
| `pgarbor-core` | 16,500 | transactions, snapshots, locks, deadlocks, serializable, sequences, prepared transactions |
| `pgarbor-sql` | 104,400 | parser around `sqlparser`, binder, rewrite rules, deparse |
| `pgarbor-plan` | 47,500 | path search, costs, plans, `EXPLAIN` text |
| `pgarbor-exec` | 71,500 | executor nodes, DML, constraints, triggers, PL/pgSQL, index methods, `VACUUM`, `ANALYZE` |
| `pgarbor` | 83,200 (mostly tests) | embedded API, sessions, settings, portals, autovacuum |
| `pgarbor-wire` | 7,300 | PostgreSQL's protocol, SCRAM, `COPY`, cancel; also a client since `dblink` |
| `pgarbor-cli` | 25,000 | `pgarbor`: init, serve, shell, exec, dump, import, branch, compact, doctor, man |
| `pgarbor-regress` | | PostgreSQL's C test functions in Rust, test builds only |
| `pgarbor-wasm`, `pgarbor-ffi`, `bindings/` | 500 | browser (in memory), C, Python, Node |

Storage knows nothing about SQL. Catalog and executor see data only through the `Kv` traits. The engine is synchronous,
one thread per connection, no async runtime. The browser build must always compile.

### The file

- One `.pga` file: two superblock slots, then pages of 8 KiB. A page has a checksum and the number of the commit that wrote it.
- Everything is in copy-on-write B+trees. A commit appends new pages, flushes, writes the *older* superblock slot, and flushes again.
  There is **no write-ahead log and no replay**: opening takes the newest valid slot and cuts the file there.
- A directory tree names the branches; a branch record points to one data tree per database.
- A key begins with a 4-byte space: 1 catalog, 2 sequences, 3 branch-local records (dead rows, free slots, row positions),
  from 16384 on the tables and indexes by OID.
- Pages are never reused in place. Only `compact` makes the file smaller, by writing a new one.

### Transactions

- A snapshot is a tree root, so taking one costs nothing. `READ COMMITTED` takes one per statement, `REPEATABLE READ` keeps the first.
- A transaction's writes stay in memory (the overlay) until commit, which applies them to the branch's newest root. Commits
  queue: one writer per file.
- **A table row has one version in a tree.** Older versions exist only in older trees. That is the largest difference
  from PostgreSQL's heap: there is no chain of versions to follow, so everything in PostgreSQL that walks such a chain
  (`EvalPlanQual`, `ctid`, `xmin`, dead rows) is modelled on purpose with extra records.
- Row and key locks, table locks, the wait graph and serializable tracking are in memory in one process.
- A statement that waited for a lock may be **started again** on a new snapshot (`restart.rs`), where PostgreSQL re-checks single rows.
  Whatever a statement did before must then be taken back exactly once. Several wrong-row bugs came from here.
- `ctid`, dead rows and freed slots are recorded so that they look as in PostgreSQL (`row_order.rs`, `heap_space.rs`,
  `page_space.rs`, amendments `exec-row-order`, `core-page-space`, `core-vacuum-room`).

### From text to rows

1. **Parse** (`pgarbor-sql`): `sqlparser` plus our rewrites for what it cannot read, plus checks for what it wrongly accepts.
2. **Bind**: names, types, coercions, views, rules, row security. Errors carry PostgreSQL's text and position.
3. **Plan** (`pgarbor-plan`): simplify, pull up, paths with costs, plan. Joins are searched by cost as in PostgreSQL. **Parallel plans are not:** `parallel.rs`
   changes a finished plan into a parallel one. That is why many parallel plans differ.
4. **Execute** (`pgarbor-exec`): one node type per PostgreSQL node. Sorts and hash tables stay in memory; the disk figures in
   `EXPLAIN ANALYZE` are calculated (see `docs/PARITY.md`).

### Catalog

Built-in objects come from PostgreSQL's own `.dat` files with their OIDs. User objects are stored as JSON rows in
space 1 and loaded into an immutable snapshot. `pg_catalog` tables are views over that. Direct `DELETE` or `UPDATE` on system
catalogs is not supported yet; about 25 statements in PostgreSQL's tests need it.

### Extensions

- **Bundled modules** are Rust: the objects of the install script in `contrib_scripts/`, functions in `types/src/contrib/`.
- **`LANGUAGE C`** looks up functions in a registry of native libraries (amendment `clib-native-libraries`). In normal builds
  it is empty and `LANGUAGE C` is refused.
- **Foreign tables** go through a scan interface in the executor; `file_fdw` is the first user.
- **Real compiled extensions** (pgvector, PostGIS) are designed, not built: RFC 003, section 13.

## 7. Decisions and their reasons

| Decision | Why | State |
|---|---|---|
| PostgreSQL 18.7 is the truth; expected output is only recorded, never written | otherwise tests prove what we believe | fixed rule |
| What we can't do is refused with `0A000` and an id, never ignored | a silent difference is worse than an error | fixed rule |
| Copy-on-write trees, no WAL | branches in constant time, instant recovery, one file | the price: about 48 KB per small commit, two flushes, no group commit |
| One process per file, sessions are threads | simple, runs in the browser | compiled extensions need their own process, RFC 003 |
| One row version per tree | snapshots are free | PostgreSQL's row chains have to be modelled |
| Own planner in Rust, costs after PostgreSQL's | plans are visible behavior: drivers, tests and speed depend on them | port it file by file from now on, section 4 |
| Contrib modules rewritten in Rust | they work in every build, also in the browser | goes on, #232 |
| C test library in Rust, behind a feature | 20 regression files need it | numbers must say so |
| Autovacuum runs and follows its settings; recorded cases run without it | same defaults as PostgreSQL, stable tests | done |
| `pgarbor shell` prints exactly what `psql -X` prints when used in a pipe | scripts | done |
| Undo is on by default, 24 hours, at most 1 GB | a dropped table can be recovered without planning | design only |
| Tools that read PostgreSQL's files (pg_basebackup, pgBackRest, WAL-G, real standby) are not supported **for now** | our file has another format | open gap, a bridge is planned in #196. Build nothing that blocks it |
| `result_large_err` stays off in clippy | the repair touches everything | #134 |
| The 9 cases our server can't record stay in the 100% | the features are real | open |

## 8. Open work, in order

The order is by how many applications it hits, then by effort. Each entry says what is wrong, why, and when it is done.

### 8.1 Do these first

**1. Tables grow without end while any snapshot is open.** (#234, in work on `wip/horizon-1`)
- *Seen:* two sessions with overlapping one-second `REPEATABLE READ` snapshots, 80 rounds of "delete a fifth, insert as
  many, `VACUUM`". The table grows from 1.4 MB to 20 MB. PostgreSQL stays at 2.4 MB.
- *Cause:* `VACUUM` frees no newly deleted row of a table if some snapshot may still see *any* of its dead rows.
- *PostgreSQL's rule:* row by row. A row whose deleting transaction is older than the oldest snapshot can go
  (`HeapTupleSatisfiesVacuumHorizon`, `GetOldestNonRemovableTransactionId`).
- *Where:* `pgarbor-exec/src/row_order.rs`, `pgarbor-core/src/page_space.rs`, amendment `core-vacuum-room`.
- *Done when:* the size levels off, and the stress test of section 14 finds no lost or doubled row.

**2. Serial and identity columns are about 150 times slower to insert into.** (#138)
- *Seen:* 50,000 rows take 17.7 s, against 0.11 s without the column.
- *Cause:* every 33rd `nextval` makes a durable commit of its own, with two flushes (`pgarbor-core/src/sequence/store.rs`,
  `advance`).
- *PostgreSQL's rule:* `nextval` writes a log record every 32 values and does **not** flush it. The commit of the
  transaction that used the value does (`nextval_internal`).
- *Idea:* keep the new ceiling in memory and write it with the next commit that is flushed anyway. A value must never
  be given out twice after a crash if a committed transaction used it.
- *Done when:* the insert is about as fast as without the column, and a kill at any moment gives no duplicate.

**3. The gaps left in the new extensions.** (#232) `pgcrypto` refuses the digests `sha3-*`, `blake2*`, `ripemd160` and `sm3`, and its RSA and ElGamal
arithmetic is not constant-time. The comment of December 24 on #232 lists the rest.

**4. No TLS.** (#235) `sslmode=require` can't connect (`pgarbor-wire/src/tls.rs`). Hosted applications often insist on it. A TLS
crate is a new dependency: ask first.

**5. `ORDER BY id DESC LIMIT 1` and `max(id)` read the whole index.** 21 to 24 ms on 200,000 rows, ascending under 2 ms. The storage
layer can only scan forward (`KvRead::scan`). Add a backward scan to the trait, the overlay and the B+tree, then use it in `node_scan.rs`.

**6. No group commit.** pgbench reaches 62 to 70 transactions a second with 8 clients on a loaded machine. The design is in section 12: freeze each member's pages, then flush once.

**7. The other extensions.** (#232) `pg_stat_statements` (query identifiers exist now), `postgres_fdw` (can use the protocol client written for `dblink`), then the rest.

**8. Direct changes to system catalogs** (`CAT-35`), such as `DELETE FROM pg_depend`. In work on `wip/catdml-1`. Holds back `create_view`, `merge` and `intra-grant-inplace`.

### 8.2 Large units, best done as ports

| Unit | PostgreSQL files | What it brings |
|---|---|---|
| Path search with partial paths (#237), about half written on `wip/planner-port`, see section 10 | `allpaths.c`, `joinpath.c`, `pathnode.c`, `costsize.c` | parallel plans by cost: `select_parallel`, `join_hash`, `incremental_sort`, `select_distinct`, parts of `partition_aggregate`, `aggregates`, `memoize` |
| Join order, partitionwise joins | `joinrels.c`, `relnode.c`, `equivclass.c` | `join` and `partition_join`, together the largest part of all differing lines |
| The rest of sub-query pull-up: `MERGE` sources, and sub-queries that need a computed value below an outer join | `prepjointree.c` | better plans for `MERGE` and `UPDATE ... FROM` |
| Printing of SQL | `ruleutils.c` | the rest of `create_view`, `rules`, dumps |
| Parser (#236) | `gram.y`, `scan.l`, `parse_*.c` | syntax errors, and the parser items in #215 |
| Partition keys with user comparison functions | `partbounds.c`, `partprune.c` | `update`, `SQL-30` |
| Large sorts and hashes on disk (#238) | `tuplesort.c`, `nodeHash.c`, `logtape.c` | data larger than memory |

### 8.3 Smaller findings with a known cause

- `LOAD 'auto_explain'` is refused. `EXPLAIN (FORMAT YAML)` lists two fields in another order.
- `explain (analyze)` of an index-only scan reads the whole table to count heap fetches.
- `DISTINCT` or `GROUP BY` over rows of different shape returns rows where 18.7 gives an error.
- A `CHECK` with a whole-row constant after `ADD COLUMN`: the stored constant has no row type version.
- `ADD COLUMN` of an existing name on a table in use gives 42701, PostgreSQL 55006.
- `REFRESH MATERIALIZED VIEW CONCURRENTLY` with an index condition that folds to true is judged before folding.
- Semi-join plan: `where id in (select uid from o where total = 7) limit 50` takes 290 ms instead of 7 (merge join instead of a hashed right semi join).
- `pg_column_size(row(1,'a'))` gives 10, PostgreSQL 30.
- The limit behind "regular expression is too complex" is an approximation, so the exact boundary can differ.
- `pg_stat_io`, `pg_aios` and the background process statistics are thin.

About 100 more are in **#215**, which was brought up to date on December 24. #160 has older small ones, #186 is about
`CREATE INDEX CONCURRENTLY` blocking writers, #151 about `sql_drop`, #210 about row addresses.

### 8.4 Drop-in checks nobody has run yet (#189)

A container image that replaces `postgres:18`; Docker Compose and Testcontainers; the test suites of libpq, psycopg, asyncpg, pgx, JDBC,
Npgsql; Django, Rails, SQLAlchemy, Hibernate, Prisma, Drizzle, TypeORM, Flyway; PgBouncer, pgAdmin, DBeaver. Only four small sample apps exist (`tests/apps`). Today's engineer replayed
the statements those tools send, about 15 batches, which mostly matched; the tools themselves were not run.

## 9. PostgreSQL's test files that still differ

Differing lines at `2d17f9a0b`, with engineers' later measurements in brackets.

| Lines | Regression files | Mostly |
|---|---|---|
| 6 to 43 | tsrf 6, sqljson 10, opr_sanity 20, sysviews 23 (18), privileges 27 (5), create_table 29 (27), update 30, stats 30, rowsecurity 32, misc_functions 33, select_distinct 43 | single causes |
| 50 to 120 | create_view 55 (29), rowtypes 57, memoize 77, union 95, alter_table 98 (89), rangefuncs 99 (92), merge 102, returning 104, rowtypes_alter 116 | row types, catalogs, plans |
| 150 to 270 | equivclass 154, with 155, groupingsets 161, aggregates 164, incremental_sort 170, updatable_views 172, collate.icu.utf8 199, encoding 202, inherit 231, subselect 261 | plans, except `encoding` |
| over 370 | join_hash 376, select_parallel 381, partition_prune 517, partition_aggregate 596 (was 547), **join 1,594, partition_join 1,630** | plans |

**The cause for each file is in the newest comment on #188.** 382 of the 2,171 plans in these files differed at `c802e68a9`: 134 are the same plan
with other text, 91 join method or order, 64 parallel plans, 32 sub-plans (#237).

- `encoding` needs text values with bytes that are invalid in the character set. Our text is a Rust `String`, which can't hold them.
- `rowsecurity` needs stored expressions as trees (`pg_node_tree`), next to self-join removal under policies.
- `sqljson` needs `make_sort_input_target` of `planner.c` for its last 10 lines.

| Lines | Isolation files | Cause |
|---|---|---|
| 1 | intra-grant-inplace | says `relation ... does not exist` instead of `cache lookup failed` |
| 16 | rowtypes-alter | |
| 19 | eval-plan-qual-dropped-column | set-returning function is inlined with a coercion layer |
| 41 | eval-plan-qual | |
| 78 | merge-join | plans |

## 10. Work that was cut off

Weekly usage was at 99% when this was written, and it resets on December 29. A script on the owner's Mac pushes the work of every
engineer to `wip/<name>` every 5 minutes, committed or not. A commit called `wip: snapshot of unfinished work, not built or tested` is exactly that:
it may not compile. A `wip` branch is removed when its work has landed on `parity/integration`. So **a `wip` branch that still exists is
unfinished work**: merge `parity/integration` into it, read its last commits, finish it, check it and land it.

**State on December 24 at 17:50, when the engineers were told to save and stop**

| Branch | What | State | Next step |
|---|---|---|---|
| `wip/planner-port` | **PostgreSQL's planner, ported file by file** (#237). Clears more test files than anything else | about 7,000 lines. **Does not compile, nothing tested** | see below |
| `wip/nodetree-1` | stored expressions in PostgreSQL's own format, `pg_node_tree` (`rowsecurity`) | about 1,900 lines with a test that compares trees. **Its landing at 17:48 failed: the merged code doesn't build** | fix the build after the merge, land |
| `wip/server-1` | second part: replication origins, memory contexts, support functions, `temp_buffers` (`misc_functions`, `temp`) | finished part is in the landing queue | then what is left of `misc_functions` and `temp` |
| `wip/text-7` | names in the plan of an empty result (`tsrf`, a file that passed before `ecd4b23df`) | finished, in the landing queue | then `rowtypes`, `with`, `returning`, `rangefuncs` |
| `wip/views-3` | `updatable_views` (172 lines), `rowsecurity` (32) | not landed; its Rust tests pass. Its change of `_1` alias names measured 187 lines against 172 | merge integration, measure again, drop that change if it is still worse. Then keep duplicate conditions where view and policy conditions are first combined, and merge a single-row `VALUES` into `MERGE`. Most of the 172 lines are plan shapes. Run `barrier.sql` before landing |
| `wip/ext-5` | extension `seg`: its own test passes | version 1.2 is missing | nobody works on it |

Landed this afternoon: `horizon-1`, `prep-3`, `catdml-1`, `fast-1`, `rowtype-2`, `rowtype-3`, `text-6`, `cat-1`, `coll-1`, `catdml-2`
and the first part of `server-1`.

**What the finished engineers found, and nobody has begun:**

- **`DELETE FROM pg_class`, changes of owner columns and `COPY` into catalogs are refused with 0A000.** PostgreSQL allows them; a delete must hide only the row
  (`intra-grant-inplace`). Also open: views over a column whose type was changed by force, the rest of `merge` and `create_view`.
- **`collate.icu.utf8` (199) is planner work, not collations:** partitionwise aggregation is not chosen (`pagg_tab3`: PostgreSQL splits it at cost 2.38 against 2.40),
  semi-joins are not made unique first, and conditions show an extra `::text`.
- **The catalog can't call a user's comparison function.** Partition keys with user operator classes need that for bound checks, routing and sorting (`create_table` 27 lines,
  `update` 30, part of `alter_table` 89). Don't prune partitions where it can't be called.
- **Plans don't follow PostgreSQL's cache rules** (`plancache.c`): PL/pgSQL, SQL functions, `PREPARE` and cursors keep plans and old constants across `ALTER TYPE`, we
  plan again (`rowtypes_alter` 116).
- `eval-plan-qual` (41) and `eval-plan-qual-dropped-column` (19) differ in plan shapes only, as far as sampled: they belong to the planner port.
- `pg_locks` has no rows for indexes and TOAST tables (`privileges` 5, `alter_table`), and `sysviews` (18) lists memory contexts we don't have.
- Smaller: a table's own row type in its partition key, the order of permission checks in a natural join, `USAGE` on a type in an index expression, and
  `REFRESH MATERIALIZED VIEW CONCURRENTLY` with an index predicate.

**The planner port.** It lives in `crates/pgarbor-plan/src/optimizer/` and has PostgreSQL's file and function names.
[`STATUS.md`](https://github.com/alliecatowo/pgarbor/blob/wip/planner-port/crates/pgarbor-plan/src/optimizer/STATUS.md) next to the code lists every open point.

- **Written:** everything a `FROM` clause needs, from `pathnode.c`, `allpaths.c`, `joinpath.c`, `joinrels.c`, `relnode.c`, `pathkeys.c`, the join, sort, append and gather
  costs of `costsize.c`, and the matching parts of `createplan.c`.
- **Not started:** the upper half, `planner.c` and `prepunion.c` (grouping, `DISTINCT`, `UNION`, windows, `LIMIT`).
- **Old code moved as it is:** equivalence classes, clause sizes, placeholders, the join tree.

1. Fix the compile errors (30 known, the borrow checker has not run yet): `cargo check -p pgarbor-plan`, then `cargo check -p pgarbor-exec`.
2. Write the missing joins in the executor: right semi and right anti joins, and a hash table that parallel workers fill together. **Until that exists, leave
   `parallel_mode_ok` off: each worker would build a table of its own from part of the rows, and the result would be wrong.**
3. Shapes for which `optimizer::paths` returns `None` go to the older code. The old join search is gone from this branch; it is `crates/pgarbor-plan/src/joins/` in
   commit `858ae42f6`.
4. Then `planner.c`, beginning with `apply_scanjoin_target_to_paths`.
5. Check once: `cargo test -p pgarbor --test it`, the regression files `join`, `partition_join`, `select_parallel`, `join_hash`, `subselect`, `aggregates`,
   `partition_aggregate`, `memoize` and `incremental_sort`, and the random queries. **No wrong rows**, whatever the plans look like. Then remove what it replaces and land it.

Until it lands, leave join methods, costs, `Append`, `UNION`, `DISTINCT` and grouping methods in the old planner alone.

Not started: `postgres_fdw`, `pg_stat_statements`, `bloom`, `isn`, `tsm_*`, `intagg`, and the modules that look at pages. The list with check
boxes is #232.

Two older branches change protected harness files and were never landed: `wip/p18-suites` (settings of PostgreSQL's test
runner; the suites are run from there) and `wip/p17-ispell`. They need a person to look at them.

## 11. Speed

Measure before changing anything (#138). Known, on a loaded machine:

| What | PGArbor | PostgreSQL 18.7 |
|---|---|---|
| 50,000 inserts with a serial column | 17.7 s | under 1 s |
| Delete 200,000 rows | 3 s | 18 ms |
| Plain inserts | about 5 times slower | |
| `ADD PRIMARY KEY` | about 24 times slower | |
| pgbench, 8 clients | 62 to 70 tps | not comparable, it ran without flushes |
| One small commit | 48 to 57 KB of file, two flushes | |

Causes that are known: two flushes per commit with no grouping; page copies for each commit; catalog views build every
row before they return the first; GiST and SP-GiST scans read every entry; sorts and hashes never go to disk; a
transaction's writes are held in memory; index scans only go forward.

## 12. The next generation: history, branches, replication

The full design is in [`docs/design/next-generation.md`](design/next-generation.md): three proposals and two attacks merged into
one, with an ordered list of units and an acceptance test for each. Nothing of it is built. The core:

- **History.** Old trees are in the file anyway. An index of past roots makes them reachable: branch from any moment, rewind,
  recover a dropped table. A page id is never used again, freed pages are punched out after ten minutes.
- **On by default,** 24 hours and at most 1 GB, the last ten minutes always kept.
- **A port per branch,** so an ordinary connection string reaches a branch and fails loudly on a server that doesn't know it.
  `pgarbor run --ephemeral -- npm test` gives a fresh copy to a test run.
- **Backup** before anything starts freeing old data. Then archive, point-in-time restore, standby.
- **A write log** only if measurements ask for it.

Where replication stands: publications and subscriptions exist as catalog objects. Creating a replication slot is
refused, and there is no change stream, so nothing is replicated yet. `wal_level` says `replica`. Prepared
transactions work when `max_prepared_transactions` is above 0. Issues: #190, #191, #196.

## 13. After parity

| Issue | What |
|---|---|
| #136 | Unchanged compiled extensions such as pgvector and PostGIS. Design: `docs/rfcs/PGARBOR_RFC_003_EXTENSIONS.md`, one host process per session. It lists its own open decisions |
| #137 | features only PGArbor can have |
| #138 | speed, with public benchmarks |
| #139, #140, #141 | SDKs, framework plugins, IDE extensions |
| #142, #143 | web dashboard like Neon's, new site and documentation |
| #144 | the overview |
| #146 | shell and command line: completion, colors, man pages, the small things |

`site/content/docs/compatibility.md` is badly out of date: it says `CREATE DATABASE`, `CREATE TRIGGER` and full text search don't work. They do.

## 14. How to check work

| Command | What it proves | Time here |
|---|---|---|
| `cargo check --workspace --tests` | it compiles | seconds to minutes |
| `cargo test -p pgarbor --test it` | about 1,960 tests against the embedded API | minutes |
| `./check [family ...]` | recorded cases | 1 to 2 minutes |
| `cargo test --locked --workspace` | all Rust tests | about 5 minutes |
| `cargo check -p pgarbor-wasm --target wasm32-unknown-unknown` | the browser build | |
| `python -m pgarbor_harness regress --target pgarbor --binary <pgarbor> --out <dir>` (in `harness/`) | PostgreSQL's regression suite; `--only a,b` for single files; `PGARBOR_PG_SOURCE` names the unpacked source | 15 minutes |
| the same with `isolation` | its isolation suite | 1 to 2 minutes |

**What found real bugs that these did not:**
- **Random queries on both servers.** About 3,000 per run, comparing rows, not plans.
- **What applications send:** ORM introspection, migrations, driver protocols, `pg_dump` both ways. Found missing extensions, slow serial
  columns and same-named tables in one afternoon.
- **A model beside the database:** several writers that remember what they committed, with savepoints, prepared transactions, open snapshots and constant `VACUUM`, compared
  at the end, then again after `kill -9`. Use it for anything that touches slots, locks or commit.
- **Reading the change with fresh eyes.** Nearly every review of a large change found something real.

**Measuring:** build with `--features regress-library`, run both suites, compare file by file with the run before. No file that passed may fail. A hang on
a loaded machine is checked again alone before it is believed.

**Expected output** is recorded only from the pinned server: `cd harness && PGARBOR_ORACLE_REVIEW=1 uv run python -m pgarbor_harness record`.

## 15. Rules

From `AGENTS.md`, plus what was agreed with the owner:

- Never edit `tests/expected`, `tests/cases` or the harness to make something pass. No test names or expected text in engine code.
- No `todo!`, `panic!` or `unwrap()` on data from users, the network or the file.
- Do not run `cargo fmt`. Contract changes are files in `contracts/amendments/`.
- Worktrees belong in `.claude/worktrees/`. Commits are signed by git itself and end with a `Co-Authored-By` line. No session links.
- Tests must be green before anything is merged. `parity/integration` goes to `main` as a **merge commit**, never squashed. ApprovaBot squashes when it is
  satisfied, so a release pull request stays a draft until it is really ready.
- Since December 24 the owner wants **no new pull requests** and work landed locally. #233 is the exception, made on request, and stays a draft.
- Permission to merge without ApprovaBot was given to Claude's main session. Ask for your own.
- Any download (image, package, crate, tool) needs a yes, with name, source and size.
- Findings that are not repaired at once go into an issue, so they are not lost.
- Security and data loss come before everything else in a review.

## 16. Traps we fell into

- **Two servers for comparison.** `CREATE INDEX` updates table statistics only when autovacuum is on. A reference server with autovacuum off gives other plans: `ANALYZE` first.
- **A green test after a retry hides a real bug.** The growth bug first showed as one flaky test on GitHub's Mac. It was a real one, 60% of runs under load.
- **Parallel engineers in the same files.** `tests/it/main.rs`, lists of contrib modules and `explain.rs` collided all day. Give each file one owner, or split such lists into one file per entry.
- **The number of passing files hides the size of what is left.** `join` and `partition_join` hold most of the lines but are two files.
- **Loaded machine.** Above a load of about 20, time limits in tests start to lie.
- **Disk.** Every worktree builds its own copy of the engine, several GB each. Remove the `target` folder when a lane has landed.
- **`pg_dump` of a database is only proven by restoring it,** in both directions.
- **An older build can't open a file with versioned row values.** Change the file format only with a feature bit.
- **A vacuum in PostgreSQL itself can hang** in our stress tests (waiting for a buffer pin with `FREEZE`). Give comparison runs a time limit.

## 17. Decisions only the owner can make

1. A TLS library as a new dependency.
2. Container image and app matrix: which downloads are fine (#189).
3. The open decisions about compiled extensions, listed at the end of RFC 003. Asked only after parity.
4. When #233 goes to `main`.

Already decided and not to be asked again: PostgreSQL's source is the reference for every repair, and how closely to port it is the engineer's call ("this Postgres, but better, but also drop-in"); undo is on by default; file-level PostgreSQL tools come later but are not given up; compliance questions are answered by what PostgreSQL does.

## 18. Map of the documents

| File | What |
|---|---|
| `AGENTS.md` | rules for agents |
| `README.md` | what PGArbor is, for users |
| `contracts/ARCHITECTURE.md`, `contracts/crates/*.md` | the contracts |
| `contracts/amendments/` | every change to them, one file each, named after the crate |
| `docs/PARITY.md` | numbers over time |
| `docs/design/next-generation.md` | history, branches, replication, speed |
| `docs/design/engine-facts.md` | how storage works and what it costs, with code references |
| `docs/rfcs/` | the founding document (001), verification (002), compiled extensions (003) |
| `docs/ROADMAP.md`, #144 | after parity |
| `docs/compatibility/KNOWN_GAPS.md` | old, partly wrong |
| #187 | umbrella for the drop-in goal; #188 the suites, #189 apps, #190 replication, #191 history, #215 open findings, #232 extensions |
| `.claude/swarm/HANDOFF-LOCAL.md` | not in git, only on the owner's Mac: paths, servers, ports, scripts, what must not be deleted |
