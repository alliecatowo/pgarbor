# PostgreSQL 18.7 parity tracker

The goal is complete behavioral parity with PostgreSQL 18.7, plus live branching from one `.pga` file.
It is measured in two ways: with PostgreSQL's own test suites, and with a corpus of recorded PostgreSQL cases (`./check`).
Every number here comes from a real run.

## PostgreSQL's own tests

The regression and isolation suites from the 18.7 source, run against `pgarbor serve`. PostgreSQL 18.7 itself does not
pass every file in the same setup, because some need its C test library or another platform.

| When (UTC) | Revision | Regression files passing | Isolation files passing | Diff lines (reg / iso) |
|---|---|---|---|---|
| | PostgreSQL 18.7 itself | 203 / 235 | 128 / 130 | — |
| 2026-12-24 | `45f85f6c3` (`main`) | 163 / 235 | 120 / 130 | — |
| 2026-12-24 | `90511f270` | 176 / 235 | 123 / 130 | — |
| 2026-12-24 | `c802e68a9`, with the test library | 189 / 235 | 124 / 130 | — |
| 2026-12-24 | `ecd4b23df`, with the test library | 196 / 235 | 125 / 130 | — |
| 2026-12-24 | `2d17f9a0b`, with the test library | 199 / 235 | 125 / 130 | 8,923 / — |
| 2026-12-25 | `e54c867a6` (Wave 3), with the test library | 202 / 235 | 126 / 130 | 6,243 / 166 |
| 2026-12-25 | `029548278` (Wave 4), with the test library | 202 / 235 | 126 / 130 | 6,240 / 166 |
| 2026-12-25 | `2f1a54e47` (Wave 5), with the test library | **208 / 235** | **130 / 130** | **6,110 / 0** |
| 2026-12-27 | `c12fa5be0` (Wave 14), with the test library | **229 / 235** | **130 / 130** | **822 / 0** |
| 2026-12-27 | `71401f3e0` (Wave 17), with the test library | **229 / 235** | **130 / 130** | **510 / 0** |
| 2026-12-28 | `2a5450244` (Wave 19), with the test library | **231 / 235** | **130 / 130** | **275 / 0** |
| 2026-12-28 | Wave 20+21, with the test library | **232 / 235** | **130 / 130** | **150 / 0** |
| 2026-12-28 | `9d23e3ae9` (Wave 22), with the test library | **232 / 235** | **130 / 130** | **68 / 0** |
| 2026-12-28 | `ed2befe55` (Wave 23, PR `#406`), with the test library | **233 / 235** | **130 / 130** | **30 / 0** |
| 2026-12-28 | `cde6c260b` (Wave 24, PR `#411`), with the test library | **234 / 235** | **130 / 130** | **16 / 0** |
| 2026-12-28 | `4d03cae96` (Wave 25, PR `#416`), with the test library | **234 / 235** | **130 / 130** | **16 / 0** |
| 2026-12-28 | `4fe63b46d` (Wave 26, PR `#420`), with the test library | **234 / 235** | **130 / 130** | **16 / 0** |
| 2026-12-28 | `d68868ece` (Wave 27, PR `#423`), with the test library | **234 / 235** | **130 / 130** | **16 / 0** |
| 2026-12-28 | `5c05530ec` (Wave 28, PR `#427`), with the test library | **234 / 235** | **130 / 130** | **16 / 0** |
| 2026-12-28 | `dd27bf71c` (Wave 29, PR `#434`), with the test library | **234 / 235** | **130 / 130** | **16 / 0** |
| 2026-12-28 | `62bebe185` (Wave 30, PR `#443`), with the test library | **234 / 235** | **130 / 130** | **16 / 0** |
| 2026-12-29 | Wave 31 (`5ed759cc2`, PR `#446`), with the test library | **234 / 235** | **130 / 130** | **16 / 0** |
| 2026-12-29 | Wave 32 (`825304f5a`, PR `#451`), with the test library | **234 / 235** | **130 / 130** | **16 / 0** |

The rows marked "with the test library" were built with the cargo feature `regress-library`: PostgreSQL's C test
functions, written in Rust. Normal builds don't have them.

At Wave 32 (`825304f5a`, PR `#451`, atop Wave 31 `5ed759cc2`, PR `#446`):
- **Isolation suite: 130 / 130 (100%, 0 diff lines)** — standalone run, surpassing PostgreSQL 18.7's 128/130 in the
  same container setup.
- **Regression suite: 234 / 235 (16 total diff lines — ONLY `misc_functions:16`, the intentional single-file
  copy-on-write architecture boundary: lists `<db>.pga` + `postmaster.pid` and empty `pg_ls_waldir()` instead of fake
  `base/` or WAL files)** — standalone run with `--features regress-library` (surpassing PostgreSQL 18.7's 203/235).
- **Recorded corpus (`./check`): 5,826 / 5,837 (macOS, `14.5s`)** — 0 regressions (2 known macOS fp last-digit diffs,
  9 unrecordable on oracle).
- **Rust tests (`nextest --locked --workspace --no-fail-fast`): PASS** (plus `pgarbor-wire` **98/98** after adding the
  `has_raw_bytes()` guard in `simple_query.rs` fixing `encoding.sql`).
- **Random differential fuzz vs PG 18.7 (`seed 1`, 3,000 queries / 9,000 runs)**: **0 real wrong rows**
  (`seed 1 #2974 anti` verified as nondeterministic ICU `'b'` vs `'B'` spelling with identical counts).
- **Wave 32 live head-to-head benchmarks (`825304f5a`, PR `#451`, Apple M5 Pro, 3-run median)**: `scripts/bench_vs_pg.py`
  (PGArbor `fsync=off, synchronous_commit=off, full_page_writes=on` vs PG 18.7 `fsync=off, synchronous_commit=off,
  full_page_writes=off`): **11 / 11 head-to-head wins** (including `bulk_insert_50k_multi_val` **22.110 vs 25.966 ms /
  1.17× faster**, `point_lookup_1c_simple` **9,887.8 vs 9,189.8 qps / 1.08× faster**, `delete_200k` **1.246 vs
  26.600 ms / 21.34× faster**). PGArbor-only: `init_and_ready` **39.432 ms**, `branch_create` **0.3600 ms** (first
  Wave 32 run: **0.1850 ms**), `pgvector_hnsw_build_and_search` **138.44 ms** (first Wave 32 run: **88.848 ms**);
  stripped release binary **`70.64 MB`**.
- **Wave 32 durable group commit (`fsync=on, synchronous_commit=on, full_page_writes=on`)**: **244.5 -> 1,766.9 tps
  (7.23× scaling)** (note: PG 18.7 container ran `fsync=off, synchronous_commit=off, full_page_writes=off` — NOT
  apples-to-apples for durable TPS).
- **Wave 32 Ecosystem, Security, WASM & RFC 003**:
  - **VS Code / Cursor / Windsurf extension (`editors/vscode/`)**: zero npm deps, Branch Tree, `.pgabranch` status bar,
    inline SQL + `migrate check` CodeLens, `pgarbor-diff:` viewer, 10 commands (**9/9 live `node --test` PASS**).
  - **CI Actions, installers & Docker E2E**: `setup-pgarbor`, `migration-review`, `ci_capture_pga.py`,
    `docker_dropin_e2e.py` (Dockerfile check PASS), `docker-compose.dropin.yml`, `install.sh` / `install.ps1`.
  - **Data engineering & live TUI**: `pgarbor pull --mask` (deterministic PII scrubbing), `pgarbor bundle` (OCI `.pga`
    archives), `pgarbor top` (live ANSI monitor).
  - **Ultra-tiny WASM & OPFS playground**: `full-stemmers` feature gate (`--no-default-features` clean), `wasm-opt -Oz`
    pipeline, **`brotli` `8.44 MiB`** (raw `33.05 MiB`, `gzip -9` `11.18 MiB`), `demo/test-node.mjs` PASS (incl. branch
    `diff`/`reset`/`undo`/`snapshot`/`pgvector`/image roundtrip).
  - **Per-page encryption at rest (`FEATURE_ENCRYPTED_PAGES = 1 << 40`)**: constant-time RFC 8439 ChaCha20 + HMAC-SHA256
    + PBKDF2-HMAC-SHA256 `EncryptedVfs` (zero new crates, zero `Cargo.lock` changes), **236/236** `pgarbor-storage` tests.
  - **RFC 003 C-extension host foundation**: `pgarbor-exec::ext_host` (`magic`, `loader`, `protocol`, `worker`,
    fail-closed `0A000` when no host binary is configured).
- **Wave 33 (in progress — not yet merged or verified)**: CLI/recovery wiring for `FEATURE_ENCRYPTED_PAGES`, RFC 003
  out-of-process C-extension host follow-up, `pgcrypto`/debloat cleanup, reload/Docker E2E follow-up, and
  compatibility/publishing docs audit.
- **Drop-in & driver matrices (`pgarbor-wave32`)**:
  - `tests/apps/supabase_dropin_matrix.py` (`wal_level=logical`): **48 / 48 PASS** (incl. bidirectional plain + `-Fc` `pg_dump`).
  - `tests/apps/orm_dropin_matrix.py` (`sqlalchemy` + `pgvector` + 13 MCP tools + protected-branch refusal): **13 / 13 PASS**.
  - `tests/apps/driver_matrix.py`: **9 / 9 live PASS** (TLSv1.3 `require`/`verify-ca`/`verify-full`, `pg_dump` skipped: not in PATH).
  - `tests/apps/multi_orm_matrix.py`: **27 / 27 PASS** (Go `pgx` v5.13.0 **7/7**, `asyncpg 0.32.0` **6/6**, `psycopg2 2.9.13` **6/6**, Django 6.1.4 ORM **8/8**).
  - `tests/apps/sqlx` (`sqlx 0.8.6`, live run): **16 / 16 PASS**.
  - `tests/apps/crash_torture.py` (`--rounds 5`, `fsync=on, synchronous_commit=on`): **5 / 5 PASS** (**1,292** committed txns / **0 lost**, **521** must-not-exist / **0 ghosts**, `doctor` rc **`0`** every round, cold startup **`40.65 ms`**, idle RSS **`11,952 KB`**).
- **Live `SIGKILL` (`kill -9`) crash-recovery torture (`tests/apps/crash_torture.py`, against `pgarbor-wave29`,
  `fsync=on, synchronous_commit=on, max_prepared_transactions=16`)**: **5 / 5 rounds PASS**, **1,136 committed txns
  verified** (`regular=831`, `savepoint_outer=202`, `2pc=103`, **0 lost**), **512 must-not-exist rows absent**
  (`rollback=202`, `savepoint=207`, `2pc_rollback=103`, **0 ghosts**), **2 mid-flight in-doubt 2PC txns** recovered in
  `pg_prepared_xacts` and rolled back cleanly, **49 `VACUUM`** runs, **156 `pgvector` HNSW updates**, `pgarbor doctor`
  exit code **`0`** every round, secondary branch (`ct_secondary`) isolation **`0` leaked rows** every round, and
  `pgvector` HNSW **`recall@5 = 1.0000` (distance-exact)** after every crash (`45.36 ms` cold startup, `11,952 KB` idle
  RSS; `--self-test` **7 / 7 PASS**).
- **Bundled extensions: 52** — Wave 29 adds **`pg_surgery 1.0`**, **`pageinspect 1.12`**, **`pg_walinspect 1.1`**, and
  **`pg_logicalinspect 1.0`** alongside `pgvector 0.8.0` (HNSW/IVFFlat & binary quantization), `pgjwt`,
  `supabase_vault`, `pg_cron`, `pg_net`, `pg_jsonschema 0.3.3`, `amcheck 1.5`, `isn`, `pgstattuple 1.5`,
  `pgrowlocks 1.2`, `pg_prewarm 1.2`, `sslinfo 1.2`, `pg_buffercache 1.6`, `pg_freespacemap 1.2/1.3`, and
  `pg_visibility 1.2`.
- **Wave 29 live head-to-head benchmarks (`dd27bf71c`, PR `#434`)**: `scripts/bench_vs_pg.py` (PGArbor `fsync=off,
  synchronous_commit=off` vs PG 18.7 `fsync=off, synchronous_commit=off`): **9 / 11 head-to-head wins** (including
  `hash_join_agg_20kx40k` **9.680 vs 10.186 ms / 1.05× faster!** and `serial_insert_5k_multi_val` **1.741 vs 2.440 ms
  / 1.40× faster!**; 2 close gaps at 1.16× slower: `point_lookup_1c_simple` and `bulk_insert_50k_multi_val`).
  PGArbor-only: `branch_create` **0.1699 ms**, `init_and_ready` **40.966 ms**.
- **Durable group commit (`fsync=on, synchronous_commit=on`)**: **245.7 -> 1,950.4 tps (7.94× scaling)**.
- **Wave 29 `#215` fixes & execution speedups**: hash partition modulus limit (`XX000`), constant `ROW(...)` partition
  bound folding, BRIN `EXPLAIN ANALYZE` `found_rows` accuracy, ASCII `SourceMap` fast path, plain `VALUES` collation
  skip, and zero-alloc `next_into` for `Filter`/`Project`/`HashJoin`.
- **Engineering audits (Wave 29 baseline)**: [Security & crash audit](audits/2026-12-security-crash-audit.md) ·
  [Distribution & lightweight audit](audits/2026-12-distribution-lightweight-audit.md) ·
  [Multi-agent DX roadmap](audits/2026-12-multi-agent-dx-roadmap.md).

At Wave 28 (`5c05530ec`, PR `#427`):
- **Isolation suite: 130 / 130 (100%, 0 diff lines)** — standalone run, surpassing PostgreSQL 18.7's 128/130 in the
  same container setup.
- **Regression suite: 234 / 235 (16 total diff lines — ONLY `misc_functions:16`, the intentional single-file
  copy-on-write architecture boundary: lists `<db>.pga` + `postmaster.pid` and empty `pg_ls_waldir()` instead of fake
  `base/` or WAL files; `LOST: none`)** — standalone run with `--features regress-library`, down from 30 diff lines in
  Wave 23, 68 in Wave 22, 150 in Wave 20+21, 275 in Wave 19, 510 in Wave 17, 822 in Wave 14, 6,110 in Wave 5, and
  8,049 baseline (surpassing PostgreSQL 18.7's 203/235 in the same container setup).
- **Recorded corpus (`./check`): 5,826 / 5,837 (macOS)** — 0 regressions (2 known macOS fp last-digit diffs, 9
  unrecordable on oracle).
- **Rust tests (`nextest --profile ci`): 7,494 / 7,494 passed** (11 skipped, `49.4s`).
- **Random differential fuzz vs PG 18.7**: **3,000 queries / 9,000 runs, 0 wrong rows** (`7.5s`; `seed 99007 #35`
  verified as nondeterministic ICU `'B'` vs `'b'` spelling with identical counts).
- **Code hygiene**: **0** non-test `#[allow(dead_code)]` across `crates/*/src/`.
- **Drop-in & driver matrices**:
  - `tests/apps/supabase_dropin_matrix.py` (`wal_level=logical`): **48 / 48 PASS** (incl. `pgjwt`, `supabase_vault`,
    `pg_cron`, `pg_net`, `pg_jsonschema 0.3.3`, `pgvector 0.8.0` with HNSW/IVFFlat & binary quantization).
  - `tests/apps/orm_dropin_matrix.py` (`sqlalchemy` + `pgvector`): **13 / 13 PASS** (incl. 9/9 MCP tools).
  - `tests/apps/driver_matrix.py`: **10 / 10 ALL PASS** (TLSv1.3 `require`/`verify-ca`/`verify-full`, bidirectional
    `pg_dump`, server-side cursors, COPY, extended protocol, savepoints, `LISTEN`/`NOTIFY`, advisory locks).
  - `tests/apps/sqlx` (`sqlx 0.8.6`, live run against `pgarbor-wave28`): **16 / 16 PASS**
    (`FIXTURE_RESULT {"failed":0,"name":"sqlx","passed":16,"steps":16}` — migrations + idempotency, CRUD, JSONB/arrays,
    aggregates, transactions, SQLSTATE/constraint errors, schema introspection + DDL roundtrip).
- **Bundled extensions: 48** (including `pgvector 0.8.0` with HNSW/IVFFlat & binary quantization, `pgjwt`,
  `supabase_vault`, `pg_cron`, `pg_net`, `pg_jsonschema 0.3.3`, `amcheck 1.5`, `isn`, `pgstattuple 1.5`,
  `pgrowlocks 1.2`, `pg_prewarm 1.2`, `sslinfo 1.2`, `pg_buffercache 1.6`, `pg_freespacemap 1.2/1.3`,
  `pg_visibility 1.2`).
- **Wave 28 live head-to-head benchmarks (`5c05530ec`, PR `#427`)**: `scripts/bench_vs_pg.py` (3-run median,
  `--workers-mode processes`; PGArbor `fsync=off, synchronous_commit=off, full_page_writes=on` vs PG 18.7 `fsync=off,
  synchronous_commit=off, full_page_writes=off`): **9 / 11 wins, 1 noise tie (`hash_join_agg_20kx40k`: 11.216 vs
  11.004 ms, 1.02×), 1 close gap (`bulk_insert_50k_multi_val`: 27.853 vs 26.355 ms, 1.06×, `-10.82 ms` / `-28.0%`
  from Wave 27's 38.676 ms!)**. PGArbor-only: `branch_create` **0.1656 ms**, `init_and_ready` **42.264 ms**,
  `pgvector_hnsw_build_and_search` **269.52 ms**.
- **Durable group commit (`scripts/bench_vs_pg.py --durable`, 2-run median, `fsync=on, synchronous_commit=on,
  full_page_writes=on`)**: **246.9 tps (1c) -> 1,968.8 tps (8c)** (**7.97× scaling**).
- **Wave 28 `#215` fixes (6 items) & tooling**:
  1. O(dirty) incremental Index-Only Scan visibility (`107 -> 10` buffers / `1.720 -> 0.097 ms`,
     `crates/pgarbor-exec/src/heap_space.rs`, `node_scan.rs`);
  2. `HashMemory::new` bucket cap using `hash_mem` limit and entry size (`crates/pgarbor-exec/src/hash_memory.rs`);
  3. Selective method IOS narrowing via `key0_presence` + `HeldRows::for_presence`
     (`crates/pgarbor-exec/src/node_method_scan.rs`, `index_method/entries.rs`);
  4. `dump.rs` ACL ordering emitting schema/table/sequence/column privileges before expression & matview index builds
     (`crates/pgarbor-cli/src/cmd/dump.rs`);
  5. `shell`/`sql_script` `standard_conforming_strings=off` tracking via `ScriptSplitter::set_standard_conforming_strings`
     (`crates/pgarbor-cli/src/cmd/shell.rs`, `sql_script.rs`);
  6. `Session::shutdown_deep` releasing advisory locks before temp-table drop (`crates/pgarbor/src/session.rs`).
  Plus the opt-in `--durable` flag on `scripts/bench_vs_pg.py` (`commit_1c_durable`, `commit_8c_durable`).
- **Wave 27 baseline (`d68868ece`, PR `#423`)**: **10 / 11 wins** (only `bulk_insert_50k_multi_val` at 38.676 vs
  27.813 ms / 1.39× slower), durable group commit 246.7 tps (1c) -> 1,776.7 tps (8c) (7.2× scaling).
- **`pgvector 0.8.0` HNSW Algorithm 4 + binary quantization**: `select_neighbors_heuristic` achieves **1.0000 recall@10**
  on 1,000 vectors, **40 / 40 exact recall** on the near-parallel cosine reproducer, and **1.0000 recall@8** on
  binary-quantized `bit` HNSW/IVFFlat (`bit_hamming_ops` `<~>` / `bit_jaccard_ops` `<%>`) including expression HNSW
  indexes on `binary_quantize(embedding)::bit(n)`. Wave 23 in-memory Algorithm 4 bulk build is **7.03× faster**
  (`1,752.07 → 249.27 ms` on 2,000×64-d cosine); Wave 24 adds a snapshot-keyed HNSW CSR cache + fast `f32` beam
  search (**`search_avg` `1.498 → 0.233 ms/q` [`6.43×`]**, `warm_ef100` **`0.079 ms/q` [`18.96×`]**, `warm_ef40`
  **`0.059 ms/q`**, kernel **`37.6 µs/q`**, **`recall@10 = 1.0000`** across all 5 metrics).
- **Wave 26 extensions & live head-to-head benchmarks (`4fe63b46d`, PR `#420`)**: **48 bundled extensions** (+`pg_buffercache 1.6`,
  `pg_freespacemap 1.2/1.3`, `pg_visibility 1.2`), zero-alloc `visit_range`, and live `scripts/bench_vs_pg.py` (3-run median,
  `--pgarbor-fsync auto --workers-mode processes`, disclosing PGArbor `fsync=off, synchronous_commit=off, full_page_writes=on` vs
  PG 18.7 container `fsync=off, synchronous_commit=off, full_page_writes=off`): **7 / 11 head-to-head wins vs PG 18.7**
  (`delete_200k` **21.05×**, `point_lookup_8c_prepared` **69,175.7 vs 31,481.0 qps / 2.20×**, `add_pk_100k` **2.16×**,
  `max_id` **1.89×**, `point_lookup_1c_prepared` **1.79×**, `point_lookup_1c_simple` **1.35×**, `order_desc_limit1` **1.22×**;
  `agg_100k` **4.38 ms**, `branch_create` **0.20 ms**, `init_and_ready` **37.3 ms**, `pgvector_hnsw_build_and_search` **254.7 ms**).
- **Wave 25 extensions, `#215` fixes & benchmarks**: **45 bundled extensions** (adding native zero-dep
  **`pgstattuple 1.5`**, **`pgrowlocks 1.2`**, **`pg_prewarm 1.2`**, and **`sslinfo 1.2`**), `#215` fixes
  (`ON CONFLICT` inference `WHERE` + stored predicate settling, `dump` `routine_privileges` order + collation
  comments, disconnected `\i` stop, parent `NOT NULL` with child `NOT VALID`), `0` remaining `#[allow(dead_code)]`
  sites in non-test `crates/*/src/`, and `scripts/bench_vs_pg.py` (PGArbor `fsync=on, synchronous_commit=off,
  full_page_writes=on` vs PG 18.7 container `fsync=off, synchronous_commit=off, full_page_writes=off`): **6/11
  head-to-head wins** (`delete_200k` **23.24×**, `add_pk_100k` **2.09×**, `point_lookup_1c_prepared` **1.71×**,
  `max_id` **1.57×**, `order_desc_limit1` **1.48×**, `point_lookup_1c_simple` **1.30×**) plus `init_and_ready`
  **42.2 ms**, `branch_create` **4.0 ms**, and `pgvector_hnsw_build_and_search` **237.8 ms**.
- **Wave 24 parity, performance & debloat**: real `pg_stat_io` + `pg_statio_user_tables` (`stats.sql` PASS),
  `FastCursor` multi-row ASCII `INSERT ... VALUES` (`parse_bulk_50k` `621.93 → 7.85 ms` [`79.2×`], `exec_bulk_50k`
  `576.70 → 62.33 ms` [`9.25×`], `parse_nl_50k` `554.54 → 7.59 ms` [`73.1×`], `exec_nl_50k` `714.08 → 198.40 ms`
  [`3.60×`], `parse_ser_5k` `33.85 → 0.49 ms` [`69.1×`], `exec_ser_5k` `31.57 → 4.43 ms` [`7.13×`], embedded
  `Database::in_memory()`), `pgarbor-plan` debloat (`-432` net LOC, `0` `#[allow(dead_code)]` / `#[allow(unused)]`),
  and BRIN concurrent-DDL `VACUUM` retry fix (`brin.sql` PASS).
- **Wave 23 parity & extensions**: `join.sql` PASS (`information_schema.column_udt_usage` builtin view expansion,
  PHV preprocessing & output ordering), native zero-dep **`amcheck 1.5`** (`bt_index_check`, `bt_index_parent_check`,
  `gin_index_check`, `verify_heapam`), **`isn`** 13-digit types (`isbn13_in`, `ismn13_in`, `issn13_in`) + `isn.weak`,
  `BEGIN; SELECT now() = statement_timestamp();` parity, `shell_pty` `ctrl_r` flake fix, and zero-alloc plain row
  encode (`eval_cast` `2.70% → 0.00%` on serial inserts).
- **`pg_jsonschema 0.3.3`**: native zero-dep extension (`json_matches_schema`, `jsonb_matches_schema`,
  `jsonschema_is_valid`) supporting Draft 4/7/2020-12 keywords, local JSON-pointer `$ref` with recursion guard,
  exact `Numeric` arithmetic, ARE regex patterns, and `CHECK` constraints.
- **Built-in `LOAD` modules & `auto_explain`**: `LOAD 'auto_explain'` registers PostgreSQL 18.7's `auto_explain.*`
  custom GUCs (`log_min_duration`, `log_analyze`, `log_verbose`, `log_buffers`, `log_format`
  `text`/`xml`/`json`/`yaml`, `log_nested_statements`, `sample_rate`, `log_level`) and emits real `EXPLAIN` plans
  (zero overhead when unloaded or `log_min_duration = -1`, `wasm32`-clean). `LOAD 'pgoutput'` and
  `LOAD 'pg_stat_statements'` are also accepted as built-ins.
- **Built-in MCP server**: `pgarbor mcp <DB_PATH> [--branch <NAME>] [--read-only] [--create]` exposes **9 tools**
  over synchronous stdio JSON-RPC 2.0 (`pgarbor_query`, `pgarbor_schema`, `pgarbor_explain`, `pgarbor_branch_list`,
  `pgarbor_branch_create`, `pgarbor_branch_diff`, `pgarbor_branch_reset`, `pgarbor_vector_search`,
  `pgarbor_branch_ephemeral_query`).
- **Security & wire TLS**: TLSv1.2/TLSv1.3 via `rustls` (ALPN direct, SCRAM-SHA-256-PLUS channel binding, HBA reload,
  mTLS, CRL), covered by native Rust `crates/pgarbor-wire/tests/it/tls_enterprise.rs`.
- **180s `kill -9` crash-recovery stress test (Wave 5)**: 24,549 txns, 2,464 checks, 2,038 vacuums, 720 snapshots,
  `errors {}`, `BAD 0 []`, **0 differing tables after `kill -9` and reopen**.

## Head-to-head release benchmarks (Wave 32 `scripts/bench_vs_pg.py` vs PG 18.7)

Wave 32 (`825304f5a`, PR `#451`, Apple M5 Pro, 3-run median) `scripts/bench_vs_pg.py` run (PGArbor `fsync=off,
synchronous_commit=off, full_page_writes=on` vs PG 18.7 `fsync=off, synchronous_commit=off, full_page_writes=off`):
**11 / 11 head-to-head wins**.

| Benchmark | Unit | PGArbor | PG 18.7 | Result |
|---|---|---:|---:|---|
| `delete_200k` | ms | **1.246** | 26.600 | **21.34× faster** |
| `agg_100k` | ms | **1.380** | 3.058 | **2.22× faster** |
| `add_pk_100k` | ms | **5.094** | 10.194 | **2.00× faster** |
| `point_lookup_1c_prepared` | qps | **16,205.7** | 10,743.2 | **1.51× faster** |
| `point_lookup_8c_prepared` | qps | **43,220.9** | 28,657.7 | **1.51× faster** |
| `serial_insert_5k_multi_val` | ms | **1.595** | 2.398 | **1.50× faster** |
| `max_id` | ms | **0.0565** | 0.0724 | **1.28× faster** |
| `order_desc_limit1` | ms | **0.0832** | 0.0979 | **1.18× faster** |
| `bulk_insert_50k_multi_val` | ms | **22.110** | 25.966 | **1.17× faster** |
| `point_lookup_1c_simple` | qps | **9,887.8** | 9,189.8 | **1.08× faster** |
| `hash_join_agg_20kx40k` | ms | **10.003** | 10.511 | **1.05× faster** |
| `init_and_ready` | ms | **39.432** | — | PGArbor-only |
| `branch_create` | ms | **0.3600** | — | PGArbor-only (first run: `0.1850 ms`) |
| `pgvector_hnsw_build_and_search` | ms | **138.44** | — | PGArbor-only (first run: `88.848 ms`) |

Durable group commit (`fsync=on, synchronous_commit=on, full_page_writes=on`): **244.5 -> 1,766.9 tps (7.23× scaling)**
(note: PG 18.7 container ran `fsync=off, synchronous_commit=off, full_page_writes=off` — NOT apples-to-apples for
durable TPS).

### Wave 29 baseline (`dd27bf71c`, PR `#434`)

Wave 29 (`dd27bf71c`, PR `#434`) `scripts/bench_vs_pg.py` run (PGArbor `fsync=off, synchronous_commit=off` vs PG 18.7
`fsync=off, synchronous_commit=off`): **9 / 11 head-to-head wins**, **2 close gaps (1.16× slower)**.

| Benchmark | Unit | PGArbor | PG 18.7 | Result |
|---|---|---:|---:|---|
| `delete_200k` | ms | **1.297** | 27.309 | **21.05× faster** |
| `agg_100k` | ms | **1.307** | 3.064 | **2.34× faster** |
| `add_pk_100k` | ms | **5.271** | 10.207 | **1.94× faster** |
| `point_lookup_8c_prepared` | qps | **47,996.5** | 32,783.2 | **1.46× faster** |
| `serial_insert_5k_multi_val` | ms | **1.741** | 2.440 | **1.40× faster** |
| `max_id` | ms | **0.0498** | 0.0693 | **1.39× faster** |
| `order_desc_limit1` | ms | **0.0838** | 0.1028 | **1.23× faster** |
| `point_lookup_1c_prepared` | qps | **16,807.8** | 13,731.1 | **1.22× faster** |
| `hash_join_agg_20kx40k` | ms | **9.680** | 10.186 | **1.05× faster** |
| `point_lookup_1c_simple` | qps | 11,064.6 | **12,822.9** | 1.16× slower |
| `bulk_insert_50k_multi_val` | ms | 29.016 | **24.941** | 1.16× slower |
| `branch_create` | ms | **0.1699** | — | PGArbor-only |
| `init_and_ready` | ms | **40.966** | — | PGArbor-only |

Durable group commit (`fsync=on, synchronous_commit=on`): **245.7 -> 1,950.4 tps (7.94× scaling)**.

### Wave 28 baseline (`5c05530ec`, PR `#427`)

Wave 28 (`5c05530ec`, PR `#427`) `scripts/bench_vs_pg.py` run (3-run median, `--workers-mode processes`;
PGArbor `fsync=off, synchronous_commit=off, full_page_writes=on` vs PG 18.7 `fsync=off, synchronous_commit=off,
full_page_writes=off`): **9 / 11 clear wins, 1 noise tie (`hash_join_agg_20kx40k`: 1.02×), 1 close gap
(`bulk_insert_50k_multi_val`: 1.06×, `-10.82 ms` / `-28.0%` from Wave 27's 38.676 ms)**.

| Benchmark | Unit | PGArbor (med) | PG 18.7 (med) | Result |
|---|---|---:|---:|---|
| `delete_200k` | ms | **1.184** | 28.288 | **23.90× faster** |
| `agg_100k` | ms | **1.295** | 3.200 | **2.47× faster** |
| `point_lookup_8c_prepared` | qps | **69,094.7** | 30,383.9 | **2.27× faster** |
| `add_pk_100k` | ms | **4.881** | 10.840 | **2.22× faster** |
| `max_id` | ms | **0.0508** | 0.0970 | **1.91× faster** |
| `point_lookup_1c_prepared` | qps | **21,125.6** | 11,832.2 | **1.79× faster** |
| `order_desc_limit1` | ms | **0.0808** | 0.1209 | **1.50× faster** |
| `serial_insert_5k_multi_val` | ms | **1.833** | 2.540 | **1.39× faster** |
| `point_lookup_1c_simple` | qps | **12,887.8** | 12,119.6 | **1.06× faster** |
| `hash_join_agg_20kx40k` | ms | 11.216 | **11.004** | 1.02× (noise tie) |
| `bulk_insert_50k_multi_val` | ms | 27.853 | **26.355** | 1.06× (**-10.82 ms / -28.0%** vs Wave 27's 38.676 ms) |
| `branch_create` | ms | **0.1656** | — | PGArbor-only |
| `init_and_ready` | ms | **42.264** | — | PGArbor-only |
| `pgvector_hnsw_build_and_search` | ms | **269.52** | — | PGArbor-only |

Durable group commit (`scripts/bench_vs_pg.py --durable`, 2-run median, `fsync=on, synchronous_commit=on,
full_page_writes=on`): **246.9 tps (1c) -> 1,968.8 tps (8c)** (**7.97× scaling**).
`--durable` adds `commit_1c_durable` and `commit_8c_durable` alongside full live `SHOW fsync`,
`SHOW synchronous_commit`, and `SHOW full_page_writes` disclosure without changing the default 14-benchmark suite.

Wave 27 (`d68868ece`, PR `#423`) `scripts/bench_vs_pg.py` run (3-run median, `--pgarbor-fsync auto --workers-mode processes`;
PGArbor `fsync=off, synchronous_commit=off, full_page_writes=on` vs PG 18.7 `fsync=off, synchronous_commit=off,
full_page_writes=off`): **10 / 11 head-to-head wins vs PG 18.7** (`delete_200k` **25.18×**, `point_lookup_1c_prepared`
**3.24×**, `agg_100k` **2.67×**, `max_id` **2.20×**, `point_lookup_8c_prepared` **2.14×**, `add_pk_100k` **2.10×**,
`order_desc_limit1` **1.73×**, `point_lookup_1c_simple` **1.46×**, `serial_insert_5k_multi_val` **1.14×**,
`hash_join_agg_20kx40k` **1.03×**; `bulk_insert_50k_multi_val` **38.676** vs 27.813 ms / 1.39× slower; `branch_create`
**0.1703 ms**, `init_and_ready` **38.771 ms**, `pgvector_hnsw_build_and_search` **251.62 ms**), durable group commit
**246.7 tps (1c) -> 1,776.7 tps (8c)** (**7.2× scaling**).

Wave 26 (`4fe63b46d`, PR `#420`) `scripts/bench_vs_pg.py` run (3-run median, `--pgarbor-fsync auto --workers-mode processes`,
disclosing live durability settings: PGArbor `fsync=off, synchronous_commit=off, full_page_writes=on` vs PG 18.7 container
`fsync=off, synchronous_commit=off, full_page_writes=off`): **7 / 11 head-to-head wins vs PG 18.7** —
`delete_200k` (**21.05×**), `point_lookup_8c_prepared` (**69,175.7 vs 31,481.0 qps / 2.20×**), `add_pk_100k` (**2.16×**),
`max_id` (**1.89×**), `point_lookup_1c_prepared` (**1.79×**), `point_lookup_1c_simple` (**1.35×**), and
`order_desc_limit1` (**1.22×**); plus `agg_100k` **4.38 ms**, `branch_create` **0.20 ms**, `init_and_ready` **37.3 ms**,
and `pgvector_hnsw_build_and_search` **254.7 ms**.

Wave 25 (`4d03cae96`, PR `#416`) `scripts/bench_vs_pg.py` run (disclosing live durability settings: PGArbor
`fsync=on, synchronous_commit=off, full_page_writes=on` vs PG 18.7 container `fsync=off, synchronous_commit=off,
full_page_writes=off`): **6/11 head-to-head wins** — `delete_200k` (**23.24×**), `add_pk_100k` (**2.09×**),
`point_lookup_1c_prepared` (**1.71×**), `max_id` (**1.57×**), `order_desc_limit1` (**1.48×**), and
`point_lookup_1c_simple` (**1.30×**) — plus PGArbor-only / extension metrics `init_and_ready` **42.2 ms**,
`branch_create` **4.0 ms**, and `pgvector_hnsw_build_and_search` **237.8 ms**.

Measured on macOS arm64 (3-run median, real disk, `TCP_NODELAY`) against the live PG 18.7 container on
`127.0.0.1:54321` (`fsync=off`, `full_page_writes=off`, `synchronous_commit=off`). PGArbor `sync=on` performs two real
macOS `sync_data` barriers per batch.

Wave 19 added multi-leaf zero-decode B+tree fast apply, cacheline-aligned `PageCache` shards, shard-grouped deferred
staging, and a wait-free single-plain group-commit fast path, **beating live PG 18.7 on extended/prepared TCP 8c
`sync=off` (`31,001.7 tps` median / `35,730.8 tps` peak vs PG 18.7 `30,885.9 tps`)** as well as simple-query 1c/8c
reads and writes. Wave 21–22 added further insert-path speedups (guarding `ALTER FOREIGN TABLE` text scans, lock-free
diag mirrors, and in-place plain `INSERT ... VALUES` bind/modify fast paths):
- **`bulk_insert_50k` (live TCP)**: **21.1× faster** in Wave 21 (`21,495 → 1,018 ms`), **`889 ms`** low-contention in Wave 22
- **`serial_insert_5k` (live TCP)**: **2.20× faster** in Wave 21 (`400 → 182 ms`), **`168 ms`** low-contention in Wave 22

| Workload | **Wave 17 / 19** | PG 18.7 oracle (`fsync=off`) | Notes |
|---|---:|---:|---|
| `oltp_write_8c_sync_off` (extended/prepared TCP, **Wave 19**) | **31,001.7 tps** | 30,885.9 tps | **beats PG 18.7** (**35,730.8 tps** peak) |
| `point_read_1c` | **19,704.5 qps** | 10,362.2 qps | **1.90× PG** (up from 6,214.1 qps) |
| `point_read_8c` | **36,347.4 qps** | 29,361.6 qps | **1.24× PG** (up from 27,234.0 qps) |
| `oltp_write_1c_sync_off` | **10,512.2 tps** | 8,265.4 tps | **1.27× PG** (up from 6,611.2 tps) |
| `oltp_write_8c_sync_off` (simple TCP, Wave 17) | **26,152.3 tps** | 27,972.9 tps | 0.93× PG (up from 19,063.8 tps) |
| `oltp_write_1c_sync_on` | **244.9 tps** | 7,756.4 tps* | real fsync |
| `oltp_write_8c_sync_on` | **1,507.1 tps** | 25,992.5 tps* | real fsync, avg batch 7.84/8 |
| `bulk_insert_50k` | **178.96 ms** | 36.42 ms | down from 260.20 ms |
| `serial_insert_5k` | **15.84 ms** | 4.17 ms | down from 24.67 ms |
| `delete_200k` | **2.61 ms** | 35.06 ms | **13.4× PG** (down from 3.97 ms) |
| `order_by_desc_limit_1` | **0.094 ms** | 0.177 ms | **1.88× PG** |
| `add_primary_key_20k` | **1.97 ms** | 3.52 ms | **1.79× PG** (down from 2.73 ms) |
| `join_agg_20k_x_1k` | **13.20 ms** | 2.31 ms | down from 15.44 ms |

\*PG 18.7 container has `fsync=off`, `full_page_writes=off`.

The files that still differ are listed in issue #188 and in [HANDOFF.md](HANDOFF.md#9-postgresqls-test-files-that-still-differ).

## Recorded cases

| When (UTC) | Revision | Corpus passing | Open | Rust tests |
|---|---|---|---|---|
| 2026-12-19 | main | 3,463 / 5,837 | 2,182 | not recorded |
| 2026-12-21 | `1aa3576c` | 3,715 / 5,837 | 1,930 | 2,863 pass, 226 skipped |
| 2026-12-21 | `fee5c649` | 4,136 / 5,837 | 1,509 | all pass (landing gate) |
| 2026-12-22 | `8537b514` | 4,393 / 5,837 | 1,252 | all pass (landing gate) |
| 2026-12-22 | `1a5bcab2` | 5,743 / 5,837 | 94 | all pass (landing gate) |
| 2026-12-22 | `e057c9f2` | 5,802 / 5,837 | 35 | all pass (landing gate) |
| 2026-12-22 | `86772500` | 5,807 / 5,837 | 30 | all pass (landing gate) |
| 2026-12-22 | `3b4ce549` | 5,810 / 5,837 | 27 | all pass (landing gate) |
| 2026-12-24 | `1ab57f7d6` | 5,828 / 5,837 | 9 | all pass (landing gate) |
| 2026-12-25 | `e54c867a6` (Wave 3) | 5,826 / 5,837 (macOS) | 9 | 6,614 / 6,614 pass |
| 2026-12-25 | `029548278` (Wave 4) | 5,826 / 5,837 (macOS) | 9 | 6,720 / 6,720 pass |
| 2026-12-25 | `2f1a54e47` (Wave 5) | 5,826 / 5,837 (macOS) | 9 | **6,754 / 6,754 pass** (6 skipped) |
| 2026-12-25 | [`eb489a2ed` Linux CI](https://github.com/alliecatowo/pgarbor/actions/runs/51782262760) | 5,827 / 5,837 | 10 | see linked run |
| 2026-12-25 | `eb489a2ed` macOS arm64 | 5,826 / 5,837 | 11 | corpus only |
| 2026-12-27 | `c12fa5be0` (Wave 14) | 5,826 / 5,837 (macOS) | 9 | **7,345 / 7,345 pass** (7 skipped); PG 18.7 regress **229 / 235** (822 lines), isolation **130 / 130** |
| 2026-12-27 | `71401f3e0` (Wave 17) | 5,826 / 5,837 (macOS) | 9 | PG 18.7 regress **229 / 235** (510 lines), isolation **130 / 130**, `supabase_dropin_matrix.py` **37 / 37**, `0` new fuzz wrong rows |
| 2026-12-28 | `2a5450244` (Wave 19) | 5,826 / 5,837 (macOS) | 9 | **7,420 / 7,420 pass**; PG 18.7 regress **231 / 235** (275 lines), isolation **130 / 130**, `supabase_dropin_matrix.py` **46 / 46**, extended/prepared 8c `sync=off` **31,001.7 tps** median (**35,730.8** peak) vs PG 18.7 **30,885.9 tps** |
| 2026-12-28 | Wave 20+21 | 5,826 / 5,837 (macOS) | 9 | **7,431 / 7,431 pass**; PG 18.7 regress **232 / 235** (150 lines: `stats:14`, `misc_functions:16`, `join:120`), isolation **130 / 130**, `orm_dropin_matrix.py` **13 / 13**, `supabase_dropin_matrix.py` **46 / 46**, `bulk_insert_50k` **21.1×** faster (`21,495 → 1,018 ms`), `serial_insert_5k` **2.20×** faster (`400 → 182 ms`) |
| 2026-12-28 | `9d23e3ae9` (Wave 22) | 5,826 / 5,837 (macOS) | 9 | **7,439 / 7,439 pass**; PG 18.7 regress **232 / 235** (**68** lines: `stats:14`, `misc_functions:16`, `join:38`, down from 8,049), isolation **130 / 130**, `orm_dropin_matrix.py` **13 / 13**, `supabase_dropin_matrix.py` **48 / 48**, binary-quantized `pgvector 0.8` HNSW/IVFFlat (**1.0000 recall@8**), `pg_jsonschema 0.3.3`, `LOAD 'auto_explain'`, **9** MCP tools, Wave 22 low-contention `bulk_insert_50k` **889 ms** / `serial_insert_5k` **168 ms** |
| 2026-12-28 | `ed2befe55` (Wave 23, PR `#406`) | 5,826 / 5,837 (macOS) | 9 | **7,445 / 7,445 pass** (`48.3s`); PG 18.7 regress **233 / 235** (`join.sql` PASS, **30** lines: `stats:14`, `misc_functions:16`), isolation **130 / 130** (**0** lines), `fuzz` 3,000 queries (**0** new wrong rows), `supabase_dropin_matrix.py` **48 / 48**, `orm_dropin_matrix.py` **13 / 13** (9/9 MCP tools), **7.03×** faster HNSW bulk build (`1,752.07 → 249.27 ms` on 2,000×64-d cosine, `search_avg` `0.996 → 0.805 ms/q`), `amcheck 1.5`, `isn` 13-digit + `isn.weak`, `BEGIN` timestamp parity, `shell_pty` flake fix, zero-alloc plain row encode (`eval_cast` `2.70% → 0.00%`) |
| 2026-12-28 | `cde6c260b` (Wave 24, PR `#411`) | 5,826 / 5,837 (macOS) | 9 | **7,446 / 7,446 pass** (`50.1s`, 9 skipped); PG 18.7 regress **234 / 235** (`stats.sql` PASS, `brin.sql` PASS, `LOST: none`, **16** lines — ONLY `misc_functions:16`), isolation **130 / 130** (**0** lines), `fuzz` 3,000 queries / 9,000 runs (**0** new wrong rows; only pre-existing ICU nondeterministic `seed 99007 #35`), `supabase_dropin_matrix.py` **48 / 48**, `orm_dropin_matrix.py` **13 / 13** (9/9 MCP tools), real `pg_stat_io` + `pg_statio_user_tables`, `FastCursor` multi-row ASCII `INSERT ... VALUES` (`parse_bulk_50k` **79.2×**, `exec_bulk_50k` **9.25×**, `Database::in_memory()`), HNSW CSR cache + fast `f32` beam search (`search_avg` **6.43×** `1.498 → 0.233 ms/q`, `warm_ef100` `0.079 ms/q`, `warm_ef40` `0.059 ms/q`, kernel `37.6 µs/q`, `recall@10 = 1.0000` across all 5 metrics), `pgarbor-plan` debloat (`-432` net LOC), BRIN concurrent-DDL `VACUUM` retry fix |
| 2026-12-28 | `4d03cae96` (Wave 25, PR `#416`) | 5,826 / 5,837 (macOS) | 9 | **7,458 / 7,458 pass** (`48.8s`, 10 skipped); PG 18.7 regress **234 / 235** (**16** lines — ONLY `misc_functions:16`; `insert_conflict`, `stats`, `brin`, `type_sanity`, `opr_sanity`, `misc_sanity`, `sysviews`, `aggregates`, `groupingsets`, `join_hash`, `join` ALL PASS), isolation **130 / 130** (**0** lines), `fuzz` 3,000 queries / 9,000 runs (**0** new wrong rows, `8.0s`), `supabase_dropin_matrix.py` **48 / 48**, `orm_dropin_matrix.py` **13 / 13** (9/9 MCP tools), **45 bundled extensions** (+`pgstattuple 1.5`, `pgrowlocks 1.2`, `pg_prewarm 1.2`, `sslinfo 1.2`), `0` `#[allow(dead_code)]` sites in non-test `crates/*/src/`, `#215` fixes (`ON CONFLICT` inference `WHERE` + stored predicate settling, `dump` `routine_privileges` order + collation comments, disconnected `\i` stop, parent `NOT NULL` with child `NOT VALID`), Wave 25 `scripts/bench_vs_pg.py` **6/11 head-to-head wins** (`delete_200k` 23.24×, `add_pk_100k` 2.09×, `point_lookup_1c_prepared` 1.71×, `max_id` 1.57×, `order_desc_limit1` 1.48×, `point_lookup_1c_simple` 1.30×; `init_and_ready` 42.2 ms, `branch_create` 4.0 ms, `pgvector_hnsw_build_and_search` 237.8 ms) |
| 2026-12-28 | `4fe63b46d` (Wave 26, PR `#420`) | 5,826 / 5,837 (macOS) | 9 | **7,470 / 7,470 pass** (`50.2s`, 10 skipped); PG 18.7 regress **234 / 235** (**16** lines — ONLY `misc_functions:16`; `LOST: none`), isolation **130 / 130** (**0** lines), `fuzz` 3,000 queries / 9,000 runs (**0** new wrong rows, `7.6s`), `supabase_dropin_matrix.py` **48 / 48**, `orm_dropin_matrix.py` **13 / 13** (9/9 MCP tools), **48 bundled extensions** (+`pg_buffercache 1.6`, `pg_freespacemap 1.2/1.3`, `pg_visibility 1.2`), zero-alloc `visit_range`, live Wave 26 `scripts/bench_vs_pg.py` (3-run median, `--pgarbor-fsync auto --workers-mode processes`, PGArbor `fsync=off, synchronous_commit=off, full_page_writes=on` vs PG 18.7 `fsync=off, synchronous_commit=off, full_page_writes=off`) **7 / 11 head-to-head wins** (`delete_200k` **21.05×**, `point_lookup_8c_prepared` **69,175.7 vs 31,481.0 qps / 2.20×**, `add_pk_100k` **2.16×**, `max_id` **1.89×**, `point_lookup_1c_prepared` **1.79×**, `point_lookup_1c_simple` **1.35×**, `order_desc_limit1` **1.22×**; `agg_100k` **4.38 ms**, `branch_create` **0.20 ms**, `init_and_ready` **37.3 ms**, `pgvector_hnsw_build_and_search` **254.7 ms**) |
| 2026-12-28 | `d68868ece` (Wave 27, PR `#423`) | 5,826 / 5,837 (macOS) | 9 | **7,481 / 7,481 pass** (`49.1s`); PG 18.7 regress **234 / 235** (**16** lines — ONLY `misc_functions:16`; `LOST: none`), isolation **130 / 130** (**0** lines), `fuzz` 3,000 queries / **0 wrong rows** (`7.7s`), `supabase_dropin_matrix.py` **48 / 48**, `orm_dropin_matrix.py` **13 / 13** (incl. 9-tool `pgarbor mcp`), `driver_matrix.py` **PASS**, **48 bundled extensions**, **0** non-test `#[allow(dead_code)]`, live Wave 27 `scripts/bench_vs_pg.py` (3-run median, `--pgarbor-fsync auto --workers-mode processes`, PGArbor `fsync=off, synchronous_commit=off, full_page_writes=on` vs PG 18.7 `fsync=off, synchronous_commit=off, full_page_writes=off`) **10 / 11 wins** (`delete_200k` **25.18×**, `point_lookup_1c_prepared` **3.24×**, `agg_100k` **2.67×**, `max_id` **2.20×**, `point_lookup_8c_prepared` **2.14×**, `add_pk_100k` **2.10×**, `order_desc_limit1` **1.73×**, `point_lookup_1c_simple` **1.46×**, `serial_insert_5k_multi_val` **1.14×**, `hash_join_agg_20kx40k` **1.03×**; sole gap `bulk_insert_50k_multi_val` 38.676 vs 27.813 ms / **1.39× slower**; `branch_create` **0.1703 ms**, `init_and_ready` **38.771 ms**, `pgvector_hnsw_build_and_search` **251.62 ms**), durable group commit (`fsync=on, synchronous_commit=on`) **246.7 tps (1c) -> 1,776.7 tps (8c)** (**7.2× scaling**) |
| 2026-12-28 | `5c05530ec` (Wave 28, PR `#427`) | 5,826 / 5,837 (macOS) | 9 | **7,494 / 7,494 pass** (11 skipped, `49.4s`); PG 18.7 regress **234 / 235** standalone (**16** lines — ONLY `misc_functions:16`; `LOST: none`), isolation **130 / 130** standalone (**0** lines), `fuzz` 3,000 queries / 9,000 runs (**0 wrong rows**, `7.5s`; `seed 99007 #35` ICU `'B'` vs `'b'` nondeterminism with identical counts), `supabase_dropin_matrix.py` (`wal_level=logical`) **48 / 48**, `orm_dropin_matrix.py` (`sqlalchemy` + `pgvector`) **13 / 13** (incl. 9/9 MCP tools), `driver_matrix.py` (TLSv1.3 `require`/`verify-ca`/`verify-full` + bidirectional `pg_dump`) **10 / 10 ALL PASS**, live `tests/apps/sqlx` (`sqlx 0.8.6`) **16 / 16 PASS**, **48 bundled extensions**, **0** non-test `#[allow(dead_code)]`, 6 `#215` fixes (O(dirty) IOS visibility `107 -> 10` buffers / `1.720 -> 0.097 ms`, `HashMemory::new` bucket cap, selective method IOS narrowing, `dump.rs` ACL ordering before expression indexes, `shell`/`sql_script` `standard_conforming_strings=off`, `session.rs` advisory locks released before temp-table drop), `scripts/bench_vs_pg.py` (3-run median, `--workers-mode processes`, PGArbor `fsync=off, synchronous_commit=off, full_page_writes=on` vs PG 18.7 `fsync=off, synchronous_commit=off, full_page_writes=off`) **9 / 11 wins, 1 noise tie, 1 close gap** (`delete_200k` **23.90×**, `agg_100k` **2.47×**, `point_lookup_8c_prepared` **2.27×**, `add_pk_100k` **2.22×**, `max_id` **1.91×**, `point_lookup_1c_prepared` **1.79×**, `order_desc_limit1` **1.50×**, `serial_insert_5k_multi_val` **1.39×**, `point_lookup_1c_simple` **1.06×**; `hash_join_agg_20kx40k` 11.216 vs 11.004 ms / 1.02×; `bulk_insert_50k_multi_val` 27.853 vs 26.355 ms / 1.06×, **-10.82 ms / -28.0%** vs Wave 27; `branch_create` **0.1656 ms**, `init_and_ready` **42.264 ms**, `pgvector_hnsw_build_and_search` **269.52 ms**), `--durable` group commit (2-run median, `fsync=on, synchronous_commit=on, full_page_writes=on`) **246.9 tps (1c) -> 1,968.8 tps (8c)** (**7.97× scaling**) |
| 2026-12-28 | `dd27bf71c` (Wave 29, PR `#434`) | **5,826 / 5,837** (macOS, `11.9s`) | 9 | **7,506 / 7,506 pass** (`56.8s`); PG 18.7 regress **234 / 235** (`misc_functions:16` only), isolation **130 / 130**, `fuzz` 3,000 queries / **0 new wrong rows**, `supabase` **48 / 48**, `orm` **13 / 13**, `driver_matrix` **10 / 10** (TLSv1.3 + `pg_dump`), live `sqlx 0.8.6` **16 / 16 PASS**, **52 bundled extensions** (+`pg_surgery`, `pageinspect`, `pg_walinspect`, `pg_logicalinspect`), live `tests/apps/crash_torture.py` (`SIGKILL` 5/5 rounds PASS, 1,136 committed txns / 0 lost, 512 must-not-exist / 0 ghosts, 2 in-doubt 2PC recovered & rolled back, `doctor` rc=0 all rounds, `ct_secondary` 0 leaked rows, HNSW `recall@5=1.0000` distance-exact, `45.36 ms` startup, `11,952 KB` idle RSS), `scripts/bench_vs_pg.py` (`fsync=off, synchronous_commit=off` parity) **9 / 11 wins** (`hash_join_agg_20kx40k` **9.680 vs 10.186 ms / 1.05×**, `serial_insert_5k_multi_val` **1.741 vs 2.440 ms / 1.40×**, `delete_200k` **1.297 vs 27.309 ms / 21.05×**, `agg_100k` **1.307 vs 3.064 ms / 2.34×**, `add_pk_100k` **5.271 vs 10.207 ms / 1.94×**, `point_lookup_8c_prepared` **47,996.5 vs 32,783.2 qps / 1.46×**, `max_id` **0.0498 vs 0.0693 ms / 1.39×**, `order_desc_limit1` **0.0838 vs 0.1028 ms / 1.23×**, `point_lookup_1c_prepared` **16,807.8 vs 13,731.1 qps / 1.22×**; `point_lookup_1c_simple` 11,064.6 vs 12,822.9 qps / 1.16× slower, `bulk_insert_50k_multi_val` 29.016 vs 24.941 ms / 1.16× slower; `branch_create` **0.1699 ms**, `init_and_ready` **40.966 ms**), durable group commit (`fsync=on, synchronous_commit=on`) **245.7 -> 1,950.4 tps (7.94× scaling)** |
| 2026-12-28 | `62bebe185` (Wave 30, PR `#443`) | — | — | PG 18.7 regress **234 / 235** (`misc_functions:16` only), isolation **130 / 130** (`0` lines); **3.93× faster** `pgvector` HNSW pure build (`66.06 ms` vs Wave 28 `259.62 ms`) + `sparsevec(30522)` + `ivfflat.iterative_scan`; wire branch routing (`database@branch`, `-c pgarbor.branch=NAME`); `branch for-git`; **13** MCP tools; `multi_orm_matrix.py`; turnkey `publish.yml` + `check_publish_readiness.py`; stripped release binary **`69.60 MB`** (**-21.4%** vs `88.49 MB`) + `release-small` profile |
| 2026-12-29 | `5ed759cc2` (Wave 31, PR `#446`) | **5,826 / 5,837** (macOS, `16.57s`) | 9 | **7,555 / 7,555 pass** (11 skipped); PG 18.7 regress **234 / 235** (`misc_functions:16` only), isolation **130 / 130** (`0` lines), `fuzz` 3,000 queries / **0 real wrong rows**, `supabase` **48 / 48**, `orm` **13 / 13** (13 MCP tools + protected-branch refusal), `driver_matrix` **9 / 9 live** (`pg_dump` skipped: not in PATH), `multi_orm_matrix` **27 / 27**, live `sqlx 0.8.6` **16 / 16**, `crash_torture` **5 / 5** (1,395 committed / 0 lost, 555 must-not-exist / 0 ghosts, `40.94 ms` startup), SDKs (Node `./testing` 5/5, Python `pytest11` 11/11, Go `pgarbortest` 6/6) + `plugins/pgarbor/`, MCP **`2025-11-25`** + hybrid guard, `migrate check`/`diff-sql`/`plan-diff`/colorized CLI/58 `man` pages, `pgcrypto` CR-1..CR-4 hardening, live atomic `pg_hba.conf` reload, `intagg` `trusted` parity fix (`true -> false`), `scripts/bench_vs_pg.py` (PGArbor `fsync=off, synchronous_commit=off, full_page_writes=on` vs PG 18.7 `fsync=off, synchronous_commit=off, full_page_writes=off`) **9 / 11 wins**, durable (`fsync=on, synchronous_commit=on, full_page_writes=on`) **247.7 -> 1,965.2 tps (7.93×)** (NOT apples-to-apples vs PG 18.7 `fsync=off`) |
| 2026-12-29 | `825304f5a` (Wave 32, PR `#451`) | **5,826 / 5,837** (macOS, `14.5s`) | 9 | `nextest --locked --workspace` PASS (`pgarbor-wire` **98/98**); PG 18.7 regress **234 / 235** (`misc_functions:16` only), isolation **130 / 130** (`0` lines), `fuzz` 3,000 queries / **0 real wrong rows**, `supabase` **48 / 48**, `orm` **13 / 13**, `driver_matrix` **9 / 9 live** (`pg_dump` skipped: not in PATH), `multi_orm_matrix` **27 / 27**, live `sqlx 0.8.6` **16 / 16**, `crash_torture` **5 / 5** (1,292 committed / 0 lost, 521 must-not-exist / 0 ghosts, `40.65 ms` startup), VS Code ext (`9/9` live `node --test`), `setup-pgarbor` & `migration-review` Actions, `install.sh`/`install.ps1`, `pull --mask`/`bundle`/`top`, WASM **`8.44 MiB` brotli** + OPFS, `EncryptedVfs` (`FEATURE_ENCRYPTED_PAGES`, `236/236` `pgarbor-storage` tests), RFC 003 `ext_host` foundation, `scripts/bench_vs_pg.py` (PGArbor `fsync=off, synchronous_commit=off, full_page_writes=on` vs PG 18.7 `fsync=off, synchronous_commit=off, full_page_writes=off`) **11 / 11 wins**, durable (`fsync=on, synchronous_commit=on, full_page_writes=on`) **244.5 -> 1,766.9 tps (7.23×)** (NOT apples-to-apples vs PG 18.7 `fsync=off`), stripped binary **`70.64 MB`** |

Complete parity (100%) is not reached yet.

Nine quarantined cases do not run. They count as open. The Linux run also reports a last-digit difference for gamma in `doc-functions-math.special-functions-erf-gamma`. The macOS run differs on erf and erfc in that case and on tan in `doc-functions-math.trig-radian-and-hyperbolic`. Both runs used the same revision. [Explore the report](https://pgarbor.vercel.app/compatibility) or regenerate from a clean checkout with `mise run compatibility`. No expected output is rewritten.

## How work lands

1. Each lane works in its own worktree on `lane/<name>`.
2. `land.sh` queues the lane. It is merged with `parity/integration` and tested with all recorded cases and all Rust
   tests, on the developer's machine since 2026-12-24. GitHub Actions checks the combined branch afterwards.
3. It is refused if any case that passed before stops passing, if a case newly crashes or hangs, if a Rust test
   fails, or if recorded cases, expected output or the harness were edited.
4. `parity/integration` goes to `main` in pull requests, after a run of PostgreSQL's own suites in which no file that
   passed before is lost.

## Corpus lanes

The first round of lanes started from these open cases. 30 cases were open in all at `86772500`.

| Lane | Open at start |
|---|---|
| fts-core | 98 |
| fts-config | 84 |
| geometry | 85 |
| net-money-time | 130 |
| ranges-types | 118 |
| json | 88 |
| xml-lob-text | 112 |
| triggers | 130 |
| dml-constraints | 95 |
| rules-views | 88 |
| indexes | 133 |
| extensibility | 175 |
| stats-admin | 157 |
| tables | 164 |
| functions | 85 |
| security-queries | 188 |

## Wave 20–29 highlights & remaining gaps

- **52 bundled extensions** (52 in `crates/pgarbor-catalog/src/ddl/contrib.rs`, live-verified via
  `pg_available_extensions`), including Wave 29's **`pg_surgery 1.0`**, **`pageinspect 1.12`**,
  **`pg_walinspect 1.1`**, and **`pg_logicalinspect 1.0`** alongside:
  - Native Rust **`pgvector 0.8`** (`vector(n)`, `halfvec(n)`, `sparsevec(n)` with exact typmod validation and
    `format_type`, distance operators `<->`/`<=>`/`<#>`/`<+>`/`<~>`/`<%>`, HNSW Algorithm 4 `select_neighbors_heuristic`
    (**1.0000 recall@10** on 1,000 vectors; **40 / 40 exact recall** on near-parallel cosine reproducer; Wave 23
    in-memory bulk build **7.03× faster**, `1,752.07 → 249.27 ms` on 2,000×64-d cosine; Wave 24 snapshot-keyed HNSW
    CSR cache + fast `f32` beam search: `search_avg` `1.498 → 0.233 ms/q` [**6.43×**], `warm_ef100` `0.079 ms/q`
    [**18.96×**], `warm_ef40` `0.059 ms/q`, kernel `37.6 µs/q`, `recall@10 = 1.0000` across all 5 metrics),
    binary-quantized `bit` HNSW/IVFFlat (`bit_hamming_ops` `<~>` / `bit_jaccard_ops` `<%>`, **1.0000 recall@8**,
    expression HNSW index on `binary_quantize(embedding)::bit(n)`), IVFFlat indexes with option validation,
    `hnsw.iterative_scan` modes `off`/`relaxed_order`/`strict_order`, hybrid **`rrf_score`**, and pure-Rust Okapi
    **`bm25_score`**).
  - Native zero-dep **`amcheck 1.5`** (`bt_index_check`, `bt_index_parent_check`, `gin_index_check`, `verify_heapam`),
    **`pg_buffercache 1.6`**, **`pg_freespacemap 1.2/1.3`**, **`pg_visibility 1.2`**, **`pgstattuple 1.5`**,
    **`pgrowlocks 1.2`**, **`pg_prewarm 1.2`**, **`sslinfo 1.2`**, and **`isn`** 13-digit types
    (`isbn13_in`, `ismn13_in`, `issn13_in`) + `isn.weak`.
  - Native zero-dep **`pg_jsonschema 0.3.3`** (`json_matches_schema`, `jsonb_matches_schema`, `jsonschema_is_valid`,
    Draft 4/7/2020-12 keywords, local JSON-pointer `$ref` with recursion guard, `CHECK` constraints).
  - Supabase stack: **`pgjwt`** (0.2.0, HS256/HS384/HS512 sign & constant-time verify), **`supabase_vault`** (0.3.1,
    AES-256-CTR + HMAC-SHA256 authenticated secrets), **`pg_cron`** (1.6, 5-field cron schedules & job API), and
    **`pg_net`** (0.14.0, safe queue-backed HTTP API with zero in-transaction network calls).
- **Wave 24 stats, fast-path insert, HNSW CSR & debloat**: real `pg_stat_io` + `pg_statio_user_tables` (`stats.sql`
  PASS), `FastCursor` multi-row ASCII `INSERT ... VALUES` (`parse_bulk_50k` `621.93 → 7.85 ms` [`79.2×`],
  `exec_bulk_50k` `576.70 → 62.33 ms` [`9.25×`], `parse_nl_50k` `554.54 → 7.59 ms` [`73.1×`], `exec_nl_50k`
  `714.08 → 198.40 ms` [`3.60×`], `parse_ser_5k` `33.85 → 0.49 ms` [`69.1×`], `exec_ser_5k` `31.57 → 4.43 ms`
  [`7.13×`], embedded `Database::in_memory()`), snapshot-keyed HNSW CSR cache + fast `f32` beam search,
  `pgarbor-plan` debloat (`-432` net LOC, `0` `#[allow(dead_code)]` / `#[allow(unused)]`), and BRIN concurrent-DDL
  `VACUUM` retry fix (`brin.sql` PASS).
- **Wave 23 planner, transaction, and CLI parity**: `join.sql` PASS (`information_schema.column_udt_usage` builtin
  view expansion, PHV preprocessing & output ordering), `BEGIN; SELECT now() = statement_timestamp();` parity,
  `shell_pty` `ctrl_r` flake fix, and zero-alloc plain row encode (`eval_cast` `2.70% → 0.00%` on serial inserts).
- **Built-in `LOAD` modules**: `LOAD 'auto_explain'` registers PG 18.7's `auto_explain.*` custom GUCs and emits real
  `EXPLAIN` plans (with zero overhead when unloaded or `log_min_duration = -1`, `wasm32`-clean). `LOAD 'pgoutput'`
  and `LOAD 'pg_stat_statements'` are also accepted as built-ins.
- **Built-in MCP server**: `pgarbor mcp <DB_PATH> [--branch <NAME>] [--read-only] [--create]` runs a synchronous stdio
  JSON-RPC 2.0 server with **9 tools** (`pgarbor_query`, `pgarbor_schema`, `pgarbor_explain`, `pgarbor_branch_list`,
  `pgarbor_branch_create`, `pgarbor_branch_diff`, `pgarbor_branch_reset`, `pgarbor_vector_search`,
  `pgarbor_branch_ephemeral_query`). See `site/content/docs/cli.md` for Claude Code and Cursor configuration snippets.
- **Replication & CDC**: `crates/pgarbor-repl` extracted cleanly from `pgarbor-wire`; `pgarbor serve --replication-listen`
  primary streaming replication (`#190`) and live wire `replication=database` + PG v3 `pgoutput` logical replication
  (`v1–v4`) wired directly to in-executor change capture.
- **Performance & disk spill**: extended/prepared TCP 8c `sync=off` **31,001.7 tps** median / **35,730.8 tps** peak
  (beating PG 18.7's **30,885.9 tps** with container `fsync=off, synchronous_commit=off`), simple-query 1c/8c reads &
  writes beating PG 18.7, Wave 21 `bulk_insert_50k` **21.1× faster** (`21,495 → 1,018 ms`) / Wave 22 low-contention
  **`889 ms`**, `serial_insert_5k` **2.20× faster** (`400 → 182 ms`) / Wave 22 low-contention **`168 ms`**,
  `delete_200k` **13.4×** PG; `HashJoin` multi-batch grace hybrid disk spill (`#238`) alongside external sort, `HashAgg`,
  and `WindowAgg` disk spill under `work_mem`; `CREATE INDEX CONCURRENTLY` stress-tested under concurrent writes.
- **Clients & security**: `tests/apps/orm_dropin_matrix.py` (**13 / 13 PASS**: SQLAlchemy 2.1.10, `psycopg` 3.3.11,
  official `pgvector` 0.5.1 binary wire, 9/9 MCP tools), `tests/apps/supabase_dropin_matrix.py` (`wal_level=logical`,
  **48 / 48 PASS**), `tests/apps/driver_matrix.py` (**10 / 10 ALL PASS**: TLSv1.3 `require`/`verify-ca`/`verify-full`,
  bidirectional `pg_dump`, `node-pg`, `drizzle`, `prisma`, `sqlx`), live `tests/apps/sqlx` (`sqlx 0.8.6` against
  `pgarbor-wave28`, **16 / 16 PASS**: migrations + idempotency, CRUD, JSONB/arrays, aggregates, transactions, SQLSTATE
  errors, introspection + DDL roundtrip), and TLSv1.2/TLSv1.3 via `rustls` (ALPN direct, SCRAM-SHA-256-PLUS, mTLS,
  CRL, HBA reload).
- **Remaining gaps**: compiled C extensions (`LANGUAGE C`, e.g. PostGIS, `#136` — Wave 32 landed the
  `pgarbor-exec::ext_host` RFC 003 foundation, failing closed with `0A000` pending out-of-process host deployment),
  native PG 18 parser (`#236`), PG physical WAL bridge / `pg_basebackup` (`#196`), single-file layout vs PG data
  directory (`misc_functions:16`), and CLI/recovery wiring for `FEATURE_ENCRYPTED_PAGES` (storage-layer `EncryptedVfs`
  landed in Wave 32; wiring is in progress in Wave 33).

## Numbers that are modelled

`HashJoin` multi-batch grace hybrid disk spill (`#238`), external sort, `HashAgg`, and `WindowAgg` now perform real
disk spill under `work_mem` (with a truthful `HashTableReport` for spilled `HashJoin` batches/buckets/builds). For
unspilled operations and `EXPLAIN ANALYZE` memory estimates, PGArbor continues to report PostgreSQL's modelled
`Memory Usage` / row-width figures so plans and `EXPLAIN` output remain comparable to PostgreSQL 18.7.

## Beyond the corpus

These come from the architecture review and are tracked separately because corpus cases do not cover them.

| Area | Outcome wanted | State |
|---|---|---|
| Live branch operations | Create, rename, compare, reset, export while the server runs | auditing |
| Branch isolation | Notifications, limits and sequences stay inside a branch | auditing |
| Fork-point review | Schema and row changes since the fork, kept if the parent moves on | auditing |
| Wire COPY and streaming | Import and export through ordinary clients without buffering a batch | auditing |
| Index methods and statistics | GIN, GiST, hash, BRIN, SP-GiST and a real ANALYZE | auditing |
| Client applications | sqlx, node-postgres, Drizzle and Prisma fixtures pass unmodified | auditing |
| Isolation and regression suites | PostgreSQL's own schedules run against PGArbor | auditing |
