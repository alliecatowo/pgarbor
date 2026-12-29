+++
title = "Compatibility"
weight = 50
+++

PGArbor targets PostgreSQL 18.7. It is pre-alpha. Queries that execute successfully can still return different results. Use disposable data and test the statements your application relies on.

For measured performance and durability disclosures, see [Benchmarks](/docs/benchmarks/).

## Recorded cases and suite scorecard

[Explore individual cases](/compatibility) or [inspect the open cases](/compatibility?mode=open). Filter by a SQL feature or a test name. Every case links to the exact revision tested.

| Suite | Verified result | Notes |
| --- | ---: | --- |
| **PostgreSQL 18.7 isolation suite** | **130 / 130** | **0** diff lines (standalone; surpasses PG 18.7 container's `128 / 130`) |
| **PostgreSQL 18.7 regression suite** (`--features regress-library`) | **234 / 235** | **16** diff lines — ONLY `misc_functions:16` (`pg_ls_waldir()` / single-file `.pga` layout; surpasses PG 18.7 container's `203 / 235`) |
| **Recorded corpus (`./check`)** | **5,826 / 5,837** | macOS (`14.5s`, 0 regressions: 2 known macOS libm fp last-digit diffs, 9 unrecordable/quarantined on oracle); Linux CI **5,827 / 5,837** (`eb489a2ed`) |
| **Bundled extensions** | **52 / 52** | Includes `pgvector 0.8.0`, `pgcrypto`, `bloom`, `pg_surgery 1.0`, `pageinspect 1.12`, `pg_walinspect 1.1`, `pg_logicalinspect 1.0`, `pg_jsonschema 0.3.3`, `amcheck 1.5`, and Supabase extensions |
| **Drop-in tools matrix** (`tests/apps/dropin_tools_matrix.py`) | **49 / 49** target (`47 / 49` live at Wave 36) | Wave 36 (`eb5ba6825`) passed **47 / 49** (`psql`, `pg_dump`, `pg_dumpall`, `pg_restore`, `pgbench`, GUI catalogs); the sole 2 failures (`CAT-49`: multi-DB `\l+` and `\db+`) were fixed in Wave 38 (`8d326c55e`) |
| **Supabase drop-in matrix** (`wal_level=logical`) | **48 / 48** | PostgREST introspection, RLS/JWT, `pgoutput` CDC, bidirectional plain + `-Fc` `pg_dump` |
| **Multi-ORM matrix** (`tests/apps/multi_orm_matrix.py`) | **27 / 27** | Go `pgx` v5.13.0 (**7/7**), `asyncpg 0.32.0` (**6/6**), `psycopg2 2.9.13` (**6/6**), Django 6.1.4 ORM (**8/8**) |
| **SQLAlchemy + `pgvector` + MCP** (`tests/apps/orm_dropin_matrix.py`) | **13 / 13** | SQLAlchemy 2.1.10, `psycopg` 3.3.11, `pgvector` 0.5.1, 13 MCP tools + protected-branch refusal |
| **Rust `sqlx` suite** (`tests/apps/sqlx`) | **16 / 16** | `sqlx 0.8.6` live run (migrations, CRUD, JSONB/arrays, txns, SQLSTATE, introspection) |
| **Driver matrix** (`tests/apps/driver_matrix.py`) | **9 / 9 live** | TLSv1.3 `require`/`verify-ca`/`verify-full` (`pg_dump` skipped when absent from `PATH`; **10 / 10** at Waves 28–29) |
| **Differential fuzz vs PG 18.7** | **3,000 queries / 9,000 runs** | **0 real wrong rows** (`seed 1 #2974 anti` verified nondeterministic ICU `'b'` vs `'B'`) |
| **`SIGKILL` crash torture** (`tests/apps/crash_torture.py`) | **5 / 5 rounds PASS** | `fsync=on, synchronous_commit=on`; **1,292** committed txns / **0 lost**, **521** must-not-exist / **0 ghosts**, `doctor` rc `0` every round |

| Run on December 25, 2026 | Passed | Mismatches | Quarantined |
| --- | ---: | ---: | ---: |
| [Linux CI](https://github.com/alliecatowo/pgarbor/actions/runs/51782262760) at `eb489a2ed` | 5,827 | 1 | 9 |
| macOS arm64 at `eb489a2ed` | 5,826 | 2 | 9 |

Both runs used the same commit and differed from the recorded libm math results. Linux returned a different last digit for `gamma(-0.5)`. On macOS the differences included `erf(1)`, `erfc(1)` and `tan(1)`. The harness compares exact outputs recorded from PostgreSQL 18.7 (row values, column names, type OIDs, command tags, and SQLSTATE error codes). A quarantine means the case could not run as recorded; it counts as open.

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
| PGArbor Wave 25–32 (`825304f5a`, PR `#451`, standalone, with `regress-library`) | **234 / 235** (**16** diff lines: ONLY `misc_functions:16`) | **130 / 130** (**0** diff lines) |
| PostgreSQL 18.7 in this setup | 203 / 235 | 128 / 130 |

Read the [parity tracker](https://github.com/alliecatowo/pgarbor/blob/main/docs/PARITY.md), [drop-in matrix](https://github.com/alliecatowo/pgarbor/blob/main/docs/DROPIN_MATRIX.md), and [issue #188](https://github.com/alliecatowo/pgarbor/issues/188) for detailed revisions and remaining differences.

## Capabilities delivered

- **SQL & DDL**: `CREATE DATABASE`, `CREATE TRIGGER`, **full-text search** (`tsvector`/`tsquery`/GIN/GiST),
  JSON/SQL-JSON, partitioned tables, window functions, CTEs, custom opclass comparators, generated virtual/stored
  columns, `MERGE`, rules, updatable views, row-level security (RLS), `pg_node_tree` stored expressions, direct
  catalog DML (`DELETE FROM pg_class`, `VACUUM FULL pg_class`), `sql_drop` TOAST events, `pg_stat_io` +
  `pg_statio_user_tables`, multi-database `pg_database_size` and `pg_tablespace_size` (`CAT-49` fixed in `8d326c55e`),
  BRIN/GiST/SP-GiST/GIN/B+tree indexes, O(dirty) incremental Index-Only Scan visibility, and on-disk temp spills
  under `work_mem` for external sort, `HashAgg`, `WindowAgg`, and multi-batch grace hybrid `HashJoin`.
- **Extensions (52 / 52 bundled) & `LOAD` modules**: **`pgvector 0.8.0`** (`vector(n)`, `halfvec(n)`, `sparsevec(n)`
  incl. `sparsevec(30522)`, HNSW Algorithm 4 with **1.0000 recall@10**, binary-quantized `bit` HNSW/IVFFlat,
  iterative scans, hybrid `rrf_score`, pure-Rust Okapi `bm25_score`, and SQ8 quantization helpers), **`pgcrypto`**
  (constant-time PKCS#1 v1.5 unpadding, blinded RSA/ElGamal decrypt, volatile+`SeqCst` zeroization),
  **`bloom`**, **`pg_surgery 1.0`**, **`pageinspect 1.12`**, **`pg_walinspect 1.1`**, **`pg_logicalinspect 1.0`**,
  **`amcheck 1.5`**, **`pg_buffercache 1.6`**, **`pg_freespacemap 1.2/1.3`**, **`pg_visibility 1.2`**,
  **`pgstattuple 1.5`**, **`pgrowlocks 1.2`**, **`pg_prewarm 1.2`**, **`sslinfo 1.2`**, **`pg_jsonschema 0.3.3`**,
  Supabase stack (**`pgjwt`**, **`supabase_vault`**, **`pg_cron`**, **`pg_net`**), `LOAD 'auto_explain'`,
  `LOAD 'pgoutput'`, `LOAD 'pg_stat_statements'`, `uuid-ossp`, `pg_trgm`, `citext`, `hstore`, `ltree`, `btree_gin`,
  `btree_gist`, `cube`, `earthdistance`, `intarray`, `unaccent`, `fuzzystrmatch`, `tablefunc`, `dict_int`, `dict_xsyn`,
  `file_fdw`, `dblink`, `lo`, `tcn`, `moddatetime`, `autoinc`, `insert_username`, `refint`, `seg` 1.1–1.4, `isn`,
  `tsm_system_rows`/`tsm_system_time`, `postgres_fdw`, `intagg` (`trusted = false` matching PG 18.7), `xml2`, and
  `pg_stat_statements`.
- **Branching, wire routing, MCP `2025-11-25`, SDKs & developer tooling**: copy-on-write branching with 3-way branch
  merge (Wave 37), wire branch routing (`database@branch`, `-c pgarbor.branch=NAME`, `--branch-routing`,
  `--auto-branch`), `pgarbor branch for-git`, built-in **MCP `2025-11-25`** server (`pgarbor mcp`) exposing **13
  tools** with hybrid protected-branch guard, auto-snapshot undo, and JSONL `--audit-log`; SDKs (Rust, C ABI,
  Node/TS `./testing`, Python `pytest11`, Go persistent wire `Conn` + `database/sql` driver + `pgarbortest` + `pgx`
  adapter helper, zero-dep Testcontainers wrappers in Python & Node, and starter SDKs in Java, Ruby, PHP, .NET, and
  Swift); zero-dependency **VS Code / Cursor / Windsurf extension** (`editors/vscode/`, **9/9 `node --test`**);
  `pgarbor migrate check`, `diff-sql`, `plan-diff`, `pull --mask`, `bundle` (OCI `.pga`), `top`, `open`, `shell`,
  58 `man` pages; CI Actions (`setup-pgarbor`, `migration-review`), `install.sh`/`install.ps1`, and Docker drop-in
  image (`ghcr.io/alliecatowo/pgarbor-postgres-dropin`).
- **Security, encryption & observability**: TLSv1.2/TLSv1.3 via `rustls` with live TLS reload (Wave 40),
  SCRAM-SHA-256-PLUS channel binding, live atomic `pg_hba.conf` reload, mTLS, CRL, Prometheus `/metrics`, and
  hash-chained audit logs; end-to-end **per-page encryption at rest** (`FEATURE_ENCRYPTED_PAGES`, ChaCha20 +
  HMAC-SHA256 + PBKDF2-HMAC-SHA256, CLI/recovery wired in Wave 33) with **online key rotation & key status**
  (Wave 40, `559810c67`).
- **Storage, replication & WebAssembly**: single-file CoW `.pga` format with dual superblocks, `ObjectStore+RangeVfs`
  (Wave 37), primary streaming replication (`crates/pgarbor-repl`), logical replication (`pgoutput` v1–v4) with
  in-executor CDC capture, backup/incremental/restore/PITR/`.pgarc`, drop-in `initdb`/`postgres` `argv[0]` dispatch,
  and ultra-tiny WebAssembly (`brotli 8.44 MiB`) + OPFS playground.

## Practical limits and remaining gaps

- Unsupported operations return SQLSTATE `0A000` with `pgarbor-unimplemented:` in the detail.
- **Single-file layout vs PostgreSQL data directory (`misc_functions:16`)**: PGArbor stores data in `<db>.pga` +
  `postmaster.pid`. Directory listings report those files and `pg_ls_waldir()` intentionally returns empty rather
  than fabricating `base/` or WAL segment files.
- **Compiled `LANGUAGE C` extensions (e.g., PostGIS, `#136`)**: disabled by default / fail-closed `0A000` pending
  RFC 003 out-of-process host deployment (the `pgarbor-exec::ext_host` foundation is in place). Native Rust
  `pgvector 0.8.0` and `pg_jsonschema 0.3.3` are built in.
- **Native PG 18 parser (`#236`)** and **physical WAL bridge / `pg_basebackup` (`#196`)** remain open.
- **Serializable conflict detection (SSI)**: experimental; on `40001`, retry the entire transaction and recheck
  business rules.
- **Platform libm rounding & quarantined oracle cases**: 9 quarantined cases cannot run as recorded and count as open;
  exact-text checks report 2 last-digit diffs on macOS (`erf`, `erfc`, `tan`) and 1 on Linux (`gamma`).
- **Unverified third-party stacks**: PgBouncer, PostgREST HTTP server, Alembic, Prisma, Drizzle, `node-pg-migrate`,
  JDBC/Flyway, Npgsql, Rails ActiveRecord, PHP PDO_PGSQL, DBeaver/pgAdmin desktop UI click-through, and live
  Testcontainers daemon runs are not yet verified in CI (see [`docs/DROPIN_MATRIX.md`](https://github.com/alliecatowo/pgarbor/blob/main/docs/DROPIN_MATRIX.md)).
- **Network safety**: keep the wire listener on loopback unless you [require TLS](/docs/cli#require-tls),
  configure [host access rules](/docs/cli#control-access-by-host), and enable authentication.
- **WebAssembly**: the browser build is memory-only (the playground UI adds OPFS / `.pga` file persistence). Suite
  counts above measure the native engine, not the browser build.
