+++
title = "Compatibility"
weight = 50
+++

PGArbor targets PostgreSQL 18.7. It is pre-alpha. Queries that execute successfully can still return different results. Use disposable data and test the statements your application relies on.

## Check a migration locally

Open the [migration checker](/migration-check/). Enter trusted SQL with disposable rows in **Baseline** or leave it empty for a new schema. Paste the full change in **Migration**. Both editors accept plain UTF-8 SQL up to 256 KiB each. Choose **Check migration** to build a fresh database and fork a separate branch. Editing either script cancels the run and clears the report.

Inspect public columns, constraints, indexes and row impact. **Save report** downloads the changes and checksums. Definitions can include literal values. **Save database** downloads both branches with history. Keep both files private. Verify application behavior on PostgreSQL separately.

## Recorded cases

[Explore individual cases](/compatibility) or [inspect the open cases](/compatibility?mode=open). Filter by a SQL feature or a test name. Every case links to the exact revision tested.

On December 29, 2026, Wave 32 (`825304f5a`, PR `#451`, atop Wave 31 `5ed759cc2`, PR `#446`) — measured directly against PostgreSQL 18.7 — passed
**5,826 of 5,837** recorded cases on macOS (`14.5s`; 0 regressions; 2 known macOS fp last-digit diffs, 9 unrecordable on oracle),
**234 / 235** PostgreSQL 18.7 regression files standalone with `--features regress-library` (**16** total diff lines — ONLY
`misc_functions:16`, the intentional single-file copy-on-write architecture boundary), **130 / 130** isolation files
standalone (**0** diff lines), **3,000** random differential fuzz queries vs PG 18.7 (`seed 1`, 9,000 runs, **0 real wrong rows**;
`seed 1 #2974 anti` verified nondeterministic ICU `'b'` vs `'B'`), **11 / 11 head-to-head benchmark wins vs PG 18.7**
(`bulk_insert_50k_multi_val` **22.110 vs 25.966 ms / 1.17× faster**, `point_lookup_1c_simple` **9,887.8 vs 9,189.8 qps / 1.08× faster**,
`delete_200k` **1.246 vs 26.600 ms / 21.34× faster**; PGArbor `fsync=off, synchronous_commit=off, full_page_writes=on` vs PG 18.7 container `fsync=off, synchronous_commit=off, full_page_writes=off`; durable group commit **`244.5 → 1,766.9 tps` / `7.23×`** at `fsync=on, synchronous_commit=on, full_page_writes=on` — NOT apples-to-apples for durable TPS),
**13 / 13** `orm_dropin_matrix.py` (incl. 13 MCP tools + protected-branch refusal), **48 / 48** `supabase_dropin_matrix.py` (`wal_level=logical`),
**9 / 9 live** `driver_matrix.py` (`pg_dump` skipped: not in PATH), **27 / 27** `multi_orm_matrix.py` (Go `pgx` v5.13.0 **7/7**, `asyncpg 0.32.0` **6/6**, `psycopg2 2.9.13` **6/6**, Django 6.1.4 ORM **8/8**),
**16 / 16** `tests/apps/sqlx` (`sqlx 0.8.6`), and **5 / 5 rounds PASS** `tests/apps/crash_torture.py` (`fsync=on, synchronous_commit=on`; **1,292** committed txns / **0 lost**,
**521** must-not-exist / **0 ghosts**, `doctor` rc **`0`** every round, cold startup **`40.65 ms`**, idle RSS **`11,952 KB`**).
Wave 32 also ships the zero-dependency **VS Code / Cursor / Windsurf extension** (`editors/vscode/`, **9/9 live `node --test`**),
**`setup-pgarbor` & `migration-review` GitHub Actions**, **`ci_capture_pga.py`**, **`docker_dropin_e2e.py`**, **`install.sh`/`install.ps1`**,
**`pgarbor pull --mask`**, **`pgarbor bundle`** (OCI `.pga` archives), **`pgarbor top`**, **ultra-tiny WASM (`brotli 8.44 MiB`) + OPFS playground**,
**per-page encryption at rest (`FEATURE_ENCRYPTED_PAGES`, storage layer; CLI/recovery wiring in progress in Wave 33)**, and the **RFC 003 C-extension host foundation**.

| Run on December 25, 2026 | Passed | Mismatches | Quarantined |
| --- | ---: | ---: | ---: |
| [Linux CI](https://github.com/alliecatowo/pgarbor/actions/runs/51782262760) at `eb489a2ed` | 5,827 | 1 | 9 |
| macOS arm64 at `eb489a2ed` | 5,826 | 2 | 9 |

Both runs used the same commit and differed from the recorded math results. Linux returned a different last digit for `gamma(-0.5)`. On macOS the differences included `erf(1)`, `erfc(1)` and `tan(1)`. The harness compares exact values. A quarantine means the case could not run as recorded. It counts as open.

The harness compares results with outputs recorded from PostgreSQL 18.7, including row values, column names, type identifiers, command tags and error codes. Each case must pass as a whole. The ratio measures this corpus alone.

## PostgreSQL's own suites

The upstream suites exercise a different surface. Some tests require platform features or PostgreSQL's own C test library (`--features regress-library`).

| Server | Regression files | Isolation files |
|---|---:|---:|
| PGArbor main at `45f85f6c3` | 163 / 235 | 120 / 130 |
| PGArbor at `90511f270` | 176 / 235 | 123 / 130 |
| PGArbor Wave 3 (`e54c867a6`, with `regress-library`) | 202 / 235 | 126 / 130 |
| PGArbor Wave 5 (`2f1a54e47`, with `regress-library`) | **208 / 235** | **130 / 130** |
| PGArbor Wave 14 (`c12fa5be0`, with `regress-library`) | **229 / 235** (822 diff lines) | **130 / 130** |
| PGArbor Wave 17 (`71401f3e0`, with `regress-library`) | **229 / 235** (510 diff lines) | **130 / 130** |
| PGArbor Wave 19 (`2a5450244`, with `regress-library`) | **231 / 235** (275 diff lines) | **130 / 130** |
| PGArbor Wave 20+21 (with `regress-library`) | **232 / 235** (150 diff lines) | **130 / 130** |
| PGArbor Wave 22 (`9d23e3ae9`, with `regress-library`) | **232 / 235** (**68** diff lines) | **130 / 130** |
| PGArbor Wave 23 (`ed2befe55`, PR `#406`, with `regress-library`) | **233 / 235** (`join.sql` PASS, **30** diff lines) | **130 / 130** |
| PGArbor Wave 24 (`cde6c260b`, PR `#411`, with `regress-library`) | **234 / 235** (`stats.sql` PASS, `brin.sql` PASS, **16** diff lines) | **130 / 130** |
| PGArbor Wave 25 (`4d03cae96`, PR `#416`, with `regress-library`) | **234 / 235** (**16** diff lines: ONLY `misc_functions:16`) | **130 / 130** |
| PGArbor Wave 26 (`4fe63b46d`, PR `#420`, with `regress-library`) | **234 / 235** (**16** diff lines: ONLY `misc_functions:16`; `LOST: none`) | **130 / 130** |
| PGArbor Wave 27 (`d68868ece`, PR `#423`, with `regress-library`) | **234 / 235** (**16** diff lines: ONLY `misc_functions:16`) | **130 / 130** (**0** diff lines) |
| PGArbor Wave 28 (`5c05530ec`, PR `#427`, standalone, with `regress-library`) | **234 / 235** (**16** diff lines: ONLY `misc_functions:16`) | **130 / 130** (**0** diff lines) |
| PGArbor Wave 29 (`dd27bf71c`, PR `#434`, standalone, with `regress-library`) | **234 / 235** (**16** diff lines: ONLY `misc_functions:16`) | **130 / 130** (**0** diff lines) |
| PGArbor Wave 30 (`62bebe185`, PR `#443`, standalone, with `regress-library`) | **234 / 235** (**16** diff lines: ONLY `misc_functions:16`) | **130 / 130** (**0** diff lines) |
| PGArbor Wave 31 (`5ed759cc2`, PR `#446`, standalone, with `regress-library`) | **234 / 235** (**16** diff lines: ONLY `misc_functions:16`) | **130 / 130** (**0** diff lines) |
| PGArbor Wave 32 (`825304f5a`, PR `#451`, standalone, with `regress-library`) | **234 / 235** (**16** diff lines: ONLY `misc_functions:16`) | **130 / 130** (**0** diff lines) |
| PostgreSQL 18.7 in this setup | 203 / 235 | 128 / 130 |

Read the [parity tracker](https://github.com/alliecatowo/pgarbor/blob/main/docs/PARITY.md) for revisions and [issue #188](https://github.com/alliecatowo/pgarbor/issues/188) for remaining differences.
These figures reflect measured PostgreSQL 18.7 results through Wave 32 (`825304f5a`, PR `#451`).

## Capabilities delivered

- **SQL & DDL**: `CREATE DATABASE`, `CREATE TRIGGER`, full-text search, JSON/SQL-JSON, partitioned tables, window
  functions, CTEs, custom opclass comparators, generated virtual/stored columns, `MERGE`, rules, updatable views,
  row-level security (RLS), `pg_node_tree` stored expressions, direct catalog DML (`DELETE FROM pg_class`, `VACUUM FULL pg_class`),
  `#151` `sql_drop` TOAST events, `information_schema.column_udt_usage` builtin view expansion (`join.sql` PASS), real
  `pg_stat_io` + `pg_statio_user_tables` (`stats.sql` PASS), BRIN concurrent-DDL `VACUUM` retry fix (`brin.sql` PASS),
  `BEGIN; SELECT now() = statement_timestamp();` parity, `shell_pty` `ctrl_r` flake fix, Wave 25/28/29 `#215` fixes
  (`ON CONFLICT` inference `WHERE`, `dump.rs` ACL ordering before expression indexes, O(dirty) incremental IOS visibility
  `107 -> 10` buffers / `1.720 -> 0.097 ms`, `HashMemory::new` bucket cap, selective method IOS narrowing,
  `standard_conforming_strings=off` tracking, hash partition modulus limit, constant `ROW(...)` partition bound folding,
  BRIN `EXPLAIN ANALYZE` `found_rows`), and `pgarbor-plan` debloat (`0` non-test `#[allow(dead_code)]` sites in
  `crates/*/src/`).
- **Extensions (52 bundled) & `LOAD` modules**: includes **`pgvector 0.8.0`** (`vector(n)`, `halfvec(n)`,
  `sparsevec(n)` incl. `sparsevec(30522)`, `<->`/`<=>`/`<#>`/`<+>`/`<~>`/`<%>`, HNSW Algorithm 4
  `select_neighbors_heuristic` with **1.0000 recall@10** on 1,000 vectors, Wave 30 **3.93× faster** pure HNSW build
  `66.06 ms`, Wave 24 CSR cache + fast `f32` beam search `search_avg` `1.498 → 0.233 ms/q`, binary-quantized `bit`
  HNSW/IVFFlat with **1.0000 recall@8**, IVFFlat + `ivfflat.iterative_scan`, `hnsw.iterative_scan`, hybrid `rrf_score`,
  and pure-Rust Okapi `bm25_score`), **`pgcrypto`** (incl. extra digests, constant-time modexp, and Wave 31 CR-1..CR-4
  hardening: constant-time PKCS#1 v1.5 unpadding + unified error, constant-width Montgomery exponents, blinded RSA/ElGamal
  decrypt, volatile+`SeqCst` zeroization), **`pg_surgery 1.0`**, **`pageinspect 1.12`**, **`pg_walinspect 1.1`**,
  **`pg_logicalinspect 1.0`**, **`amcheck 1.5`**, **`pg_buffercache 1.6`**, **`pg_freespacemap 1.2/1.3`**,
  **`pg_visibility 1.2`**, **`pgstattuple 1.5`**, **`pgrowlocks 1.2`**, **`pg_prewarm 1.2`**, **`sslinfo 1.2`**,
  **`pg_jsonschema 0.3.3`**, Supabase stack (**`pgjwt`**, **`supabase_vault`**, **`pg_cron`**, **`pg_net`**),
  `LOAD 'auto_explain'` with PG 18.7 `auto_explain.*` GUCs, `LOAD 'pgoutput'`, `LOAD 'pg_stat_statements'`,
  `uuid-ossp`, `pg_trgm`, `citext`, `hstore`, `ltree`, `btree_gin`, `btree_gist`, `cube`, `earthdistance`, `intarray`,
  `unaccent`, `fuzzystrmatch`, `tablefunc`, `dict_int`, `dict_xsyn`, `file_fdw`, `dblink`, `lo`, `tcn`, `moddatetime`,
  `autoinc`, `insert_username`, `refint`, `seg` 1.1–1.4, `isn` (incl. 13-digit types + `isn.weak`),
  `tsm_system_rows`/`tsm_system_time`, `postgres_fdw`, `bloom`, `intagg` (`trusted` fixed to `false` in Wave 31 to
  match PG 18.7), `xml2`, and `pg_stat_statements`.
- **Branching, wire routing, MCP `2025-11-25`, SDKs & developer tooling**: wire branch routing (`database@branch`,
  `-c pgarbor.branch=NAME`, `--branch-routing`, `--auto-branch`), `pgarbor branch for-git`, built-in **MCP `2025-11-25`**
  server (`pgarbor mcp`) exposing **13 tools** with annotations, 3 resources, 3 templates, 4 prompts, hybrid
  protected-branch guard + auto-snapshot undo + JSONL `--audit-log`, and `--setup` client config generation; SDKs
  (Rust `EphemeralBranch`, expanded C ABI, Node/TS `./testing` **5/5**, Python `pytest11` plugin **11/11**, Go
  `pgarbortest` + `StartServer` **6/6**) + unified `plugins/pgarbor/`; zero-dependency **VS Code / Cursor / Windsurf
  extension** (`editors/vscode/`, **9/9 live `node --test`**); `pgarbor migrate check`, `diff-sql`, `plan-diff`,
  `pull --mask` (deterministic PII scrubbing), `bundle` (OCI `.pga` archives), `top` (live ANSI monitor), `open`,
  `shell \branch`, colorized `status`/`branch`/`doctor`, 58 `man` pages w/ `.SH EXAMPLES`; and CI/installers
  (`.github/actions/setup-pgarbor`, `.github/actions/migration-review`, `scripts/ci_capture_pga.py`,
  `tests/apps/docker_dropin_e2e.py`, `packaging/install.sh`, `packaging/install.ps1`).
- **WebAssembly & storage security**: `full-stemmers` feature gate (`--no-default-features` clean), `wasm-opt -Oz`
  pipeline (**`brotli 8.44 MiB`**, raw `33.05 MiB`, `gzip -9` `11.18 MiB`), OPFS playground + WASM branch
  `diff`/`reset`/`undo`/`snapshot` API; **per-page encryption at rest** (`FEATURE_ENCRYPTED_PAGES = 1 << 40`,
  constant-time RFC 8439 ChaCha20 + HMAC-SHA256 + PBKDF2-HMAC-SHA256 `EncryptedVfs` in `pgarbor-storage`, zero new
  crates — **236/236** `pgarbor-storage` tests; CLI and recovery wiring are in progress in Wave 33); live atomic
  `pg_hba.conf` reload APIs; and deterministic `MemVfs` torn-superblock recovery tests.
- **Speed & durability**: Wave 32 (`825304f5a`, PR `#451`, Apple M5 Pro, 3-run median) `scripts/bench_vs_pg.py`
  (PGArbor `fsync=off, synchronous_commit=off, full_page_writes=on` vs PG 18.7 container `fsync=off,
  synchronous_commit=off, full_page_writes=off`) delivers **11 / 11 head-to-head wins**: `delete_200k` **1.246** vs
  26.600 ms (**21.34× faster**), `agg_100k` **1.380** vs 3.058 ms (**2.22× faster**), `add_pk_100k` **5.094** vs
  10.194 ms (**2.00× faster**), `point_lookup_1c_prepared` **16,205.7** vs 10,743.2 qps (**1.51× faster**),
  `point_lookup_8c_prepared` **43,220.9** vs 28,657.7 qps (**1.51× faster**), `serial_insert_5k_multi_val` **1.595**
  vs 2.398 ms (**1.50× faster**), `max_id` **0.0565** vs 0.0724 ms (**1.28× faster**), `order_desc_limit1` **0.0832**
  vs 0.0979 ms (**1.18× faster**), `bulk_insert_50k_multi_val` **22.110** vs 25.966 ms (**1.17× faster**),
  `point_lookup_1c_simple` **9,887.8** vs 9,189.8 qps (**1.08× faster**), `hash_join_agg_20kx40k` **10.003** vs
  10.511 ms (**1.05× faster**). PGArbor-only: `init_and_ready` **39.432 ms**, `branch_create` **0.3600 ms** (first
  run: `0.1850 ms`), `pgvector_hnsw_build_and_search` **138.44 ms** (first run: `88.848 ms`); stripped release binary
  **`70.64 MB`** (`release-small` profile added in Wave 30). Durable group commit (`fsync=on, synchronous_commit=on,
  full_page_writes=on`): **244.5 → 1,766.9 tps (7.23× scaling)** (note: PG 18.7 container ran `fsync=off,
  synchronous_commit=off, full_page_writes=off` — NOT apples-to-apples for durable TPS). Live `SIGKILL` (`kill -9`)
  crash-recovery torture (`tests/apps/crash_torture.py`, `fsync=on, synchronous_commit=on`): **5 / 5 rounds PASS** at
  Wave 32 (**1,292** committed txns / **0 lost**, **521** must-not-exist / **0 ghosts**, `doctor` rc `0` every round,
  cold startup **`40.65 ms`**, idle RSS **`11,952 KB`**). External sort, `HashAgg`, `WindowAgg`, and `HashJoin`
  multi-batch grace hybrid disk spill (`#238`) under `work_mem` are implemented, alongside `O(log N)` backward B+tree
  scans, lazy streaming catalog scans, GiST/SP-GiST trees, and sorted bulk B-tree index builds. Earlier Wave 25–31
  benchmark baselines (each with full durability disclosure) are preserved in
  [`docs/PARITY.md`](https://github.com/alliecatowo/pgarbor/blob/main/docs/PARITY.md).
- **Replication & drop-in**: `crates/pgarbor-repl` + `pgarbor serve --replication-listen` primary streaming replication
  (`#190`), logical replication catalog + live wire `replication=database` + PG v3 `pgoutput` (`v1–v4`) with
  in-executor CDC capture, history retention & hole-punch reclamation, persistent branch ports, `--at` branch
  create/reset, backup/incremental/restore/PITR/`.pgarc` archive, drop-in `initdb`/`postgres` `argv[0]` dispatch,
  `postgresql.conf`/`postgresql.auto.conf`/`pg_hba.conf`/`ALTER SYSTEM` sync, `tests/apps/supabase_dropin_matrix.py`
  (`wal_level=logical`, **48 / 48 PASS**, incl. bidirectional plain + `-Fc` `pg_dump`),
  `tests/apps/orm_dropin_matrix.py` (**13 / 13 PASS**: SQLAlchemy 2.1.10, `psycopg` 3.3.11, official `pgvector` 0.5.1,
  13 MCP tools + protected-branch refusal), `tests/apps/multi_orm_matrix.py` (**27 / 27 PASS**: Go `pgx` v5.13.0 **7/7**,
  `asyncpg 0.32.0` **6/6**, `psycopg2 2.9.13` **6/6**, Django 6.1.4 ORM **8/8**), `tests/apps/driver_matrix.py`
  (**9 / 9 live PASS** at Wave 32 with TLSv1.3 `require`/`verify-ca`/`verify-full`; `pg_dump` skipped: not in PATH;
  **10 / 10** at Wave 28/29), and live `tests/apps/sqlx` (`sqlx 0.8.6`, **16 / 16 PASS**).

## Practical limits

- Unsupported operations typically return SQLSTATE `0A000`. Look for `pgarbor-unimplemented:` in the detail.
- Serializable conflict detection is experimental. On `40001`, retry the entire transaction and recheck business rules.
- Keep the wire listener on loopback. [Require TLS](/docs/cli#require-tls) (TLSv1.2/TLSv1.3 via `rustls`) to test
  encrypted clients and [inspect active sessions](/docs/cli#inspect-live-tls-sessions) in `pg_stat_ssl`. You can
  [control access by host](/docs/cli#control-access-by-host), [require client certificates](/docs/cli#require-client-certificates)
  and [check revocation lists](/docs/cli#revoke-a-client-certificate). Clients can [require SCRAM channel binding](/docs/cli#bind-scram-to-the-server-certificate)
  on supported TLS connections.
- The WebAssembly database is memory-only (the playground UI adds browser OPFS / `.pga` file persistence). These suite
  counts do not measure the browser build.
- Remaining architectural gaps:
  - Single-file copy-on-write layout vs PG data directory (`misc_functions:16`): directory listings report `<db>.pga` +
    `postmaster.pid` and `pg_ls_waldir()` returns empty instead of fake `base/` or WAL segment files.
  - `LANGUAGE C` / unchanged compiled C extensions (e.g., PostGIS, `#136`): disabled by default / fail-closed `0A000`
    pending RFC 003 out-of-process host deployment (Wave 32 landed the `pgarbor-exec::ext_host` foundation: `magic`,
    `loader`, `protocol`, `worker`). Native Rust `pgvector 0.8.0` and `pg_jsonschema 0.3.3` are built in.
  - Native PG 18 parser (`#236`) and PostgreSQL physical WAL bridge / `pg_basebackup` (`#196`).
  - Per-page encryption at rest (`FEATURE_ENCRYPTED_PAGES`): storage-layer `EncryptedVfs` landed in Wave 32; CLI and
    recovery wiring are in progress in Wave 33.
  - On-disk temp spills under `work_mem` **are** implemented for external sort, `HashAgg`, `WindowAgg`, and `HashJoin`
    multi-batch grace hybrid spill (`#238`); unspilled plans still emit PostgreSQL-comparable modelled memory figures.
