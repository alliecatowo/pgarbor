+++
title = "Compatibility"
weight = 50
+++

PGArbor targets PostgreSQL 18.7. It is pre-alpha. Queries that execute successfully can still return different results. Use disposable data and test the statements your application relies on.

## Recorded cases

[Explore individual cases](/compatibility) or [inspect the open cases](/compatibility?mode=open). Filter by a SQL feature or a test name. Every case links to the exact revision tested.

On December 29, 2026, Wave 31 (`pgarbor-wave31`, atop Wave 30 `62bebe185`, PR `#443`) — measured directly against PostgreSQL 18.7 — passed
**5,826 of 5,837** recorded cases on macOS (`16.57s`; 0 regressions; 2 known macOS fp last-digit diffs, 9 unrecordable on oracle),
**7,555 / 7,555** Rust `nextest` tests (11 skipped), **234 / 235** PostgreSQL 18.7 regression
files standalone with `--features regress-library` (**16** total diff lines — ONLY `misc_functions:16`, the intentional
single-file copy-on-write architecture boundary), **130 / 130** isolation files standalone (**0** diff lines), **3,000** random
differential fuzz queries vs PG 18.7 (`seed 1`, 9,000 runs, **0 real wrong rows**; `seed 1 #2974 anti` verified nondeterministic ICU `'b'` vs `'B'`),
**13 / 13** checks in `tests/apps/orm_dropin_matrix.py` (`sqlalchemy` + `pgvector` + 13 MCP tools w/ protected-branch refusal),
**48 / 48** checks in `tests/apps/supabase_dropin_matrix.py` (`wal_level=logical`),
**9 / 9 live** checks in `tests/apps/driver_matrix.py` (TLSv1.3 `require`/`verify-ca`/`verify-full`; `pg_dump` skipped: not in PATH),
**27 / 27** checks in `tests/apps/multi_orm_matrix.py` (Go `pgx` v5.13.0 **7/7**, `asyncpg 0.32.0` **6/6**, `psycopg2 2.9.13` **6/6**, Django 6.1.4 ORM **8/8**),
**16 / 16 PASS** on the unmodified live `tests/apps/sqlx` (`sqlx 0.8.6`) fixture, and **5 / 5 rounds PASS**
in the live `SIGKILL` (`kill -9`) crash-recovery torture harness (`tests/apps/crash_torture.py`: **1,395** committed
txns verified / **0 lost**, **555** must-not-exist rows absent / **0 ghosts**, `doctor` rc **`0`** every round, cold startup **`40.94 ms`**, idle RSS **`11,952 KB`**).
Wave 31 also ships Rust `EphemeralBranch`, expanded C ABI, Node/TS (`./testing`, **5/5**), Python (`pytest11` plugin, **11/11**),
Go (`pgarbortest` + `StartServer`, **6/6**), MCP **`2025-11-25`** (resources, templates, prompts, tool annotations, hybrid
protected-branch guard + auto-snapshot undo + `--audit-log`, `--setup`), unified `plugins/pgarbor/`, `migrate check`, `diff-sql`,
`plan-diff`, colorized CLI/`shell \branch`/`open`/58 `man` pages, `pgcrypto` CR-1..CR-4 hardening, live atomic `pg_hba.conf` reload,
and the `intagg` `trusted` flag parity fix across **52 bundled extensions**.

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
| PGArbor Wave 31 (`wave-31-merged`, standalone, with `regress-library`) | **234 / 235** (**16** diff lines: ONLY `misc_functions:16`) | **130 / 130** (**0** diff lines) |
| PostgreSQL 18.7 in this setup | 203 / 235 | 128 / 130 |

Read the [parity tracker](https://github.com/alliecatowo/pgarbor/blob/main/docs/PARITY.md) for revisions and [issue #188](https://github.com/alliecatowo/pgarbor/issues/188) for remaining differences.
These figures replace earlier stale counts and reflect measured PostgreSQL 18.7 results at `dd27bf71c` (PR `#434`).

## Capabilities delivered

- **SQL & DDL**: `CREATE DATABASE`, `CREATE TRIGGER`, full-text search, partitioned tables, custom opclass comparators,
  generated virtual/stored columns, `MERGE`, rules, updatable views, row-level security, `pg_node_tree` stored expressions,
  direct catalog DML (`DELETE FROM pg_class`, `VACUUM FULL pg_class`), `#151` `sql_drop` TOAST events,
  `information_schema.column_udt_usage` builtin view expansion (`join.sql` PASS), real `pg_stat_io` +
  `pg_statio_user_tables` (`stats.sql` PASS), BRIN concurrent-DDL `VACUUM` retry fix (`brin.sql` PASS),
  `BEGIN; SELECT now() = statement_timestamp();` parity, `shell_pty` `ctrl_r` flake fix, Wave 25 `#215` fixes (`ON CONFLICT`
  inference `WHERE` + stored predicate settling, `dump` `routine_privileges` order + collation comments, disconnected
  `\i` stop, parent `NOT NULL` with child `NOT VALID`), Wave 28 `#215` fixes (O(dirty) incremental IOS visibility
  `107 -> 10` buffers / `1.720 -> 0.097 ms`, `HashMemory::new` bucket cap, selective method IOS narrowing, `dump.rs`
  ACL ordering before expression indexes, `shell`/`sql_script` `standard_conforming_strings=off` tracking, `session.rs`
  advisory locks released before temp-table drop), and `pgarbor-plan` debloat (`-432` net LOC, `0` remaining
  `#[allow(dead_code)]` sites in non-test `crates/*/src/`).
- **Extensions (52 bundled) & `LOAD` modules**: Wave 29 adds **`pg_surgery 1.0`**, **`pageinspect 1.12`**,
  **`pg_walinspect 1.1`**, and **`pg_logicalinspect 1.0`** alongside native Rust **`pgvector 0.8`** (`vector(n)`, `halfvec(n)`,
  `sparsevec(n)` typmods, `<->`/`<=>`/`<#>`/`<+>`/`<~>`/`<%>`, HNSW Algorithm 4 `select_neighbors_heuristic` with
  **1.0000 recall@10** on 1,000 vectors, **40 / 40 exact recall** on the near-parallel cosine reproducer, Wave 23
  **7.03× faster** in-memory bulk build — `1,752.07 → 249.27 ms` on 2,000×64-d cosine — and Wave 24 snapshot-keyed
  HNSW CSR cache + fast `f32` beam search — `search_avg` `1.498 → 0.233 ms/q` [**6.43×**], `warm_ef100` `0.079 ms/q`
  [**18.96×**], `warm_ef40` `0.059 ms/q`, kernel `37.6 µs/q`, `recall@10 = 1.0000` across all 5 metrics,
  binary-quantized `bit` HNSW/IVFFlat (`bit_hamming_ops` `<~>` / `bit_jaccard_ops` `<%>`,
  **1.0000 recall@8**, expression HNSW index on `binary_quantize(embedding)::bit(n)`), IVFFlat indexes,
  `hnsw.iterative_scan`, hybrid **`rrf_score`**, and pure-Rust Okapi **`bm25_score`**), native zero-dep **`amcheck 1.5`**
  (`bt_index_check`, `bt_index_parent_check`, `gin_index_check`, `verify_heapam`), **`pg_buffercache 1.6`**,
  **`pg_freespacemap 1.2/1.3`**, **`pg_visibility 1.2`**, **`pgstattuple 1.5`**,
  **`pgrowlocks 1.2`**, **`pg_prewarm 1.2`**, **`sslinfo 1.2`**, native zero-dep
  **`pg_jsonschema 0.3.3`** (Draft 4/7/2020-12 keywords, local JSON-pointer `$ref`, `CHECK` constraints), Supabase stack
  (**`pgjwt`**, **`supabase_vault`**, **`pg_cron`**, **`pg_net`**), `LOAD 'auto_explain'` with PG 18.7 `auto_explain.*`
  GUCs, `LOAD 'pgoutput'`, `LOAD 'pg_stat_statements'`, `pgcrypto` (including extra digests & constant-time modexp),
  `uuid-ossp`, `pg_trgm`, `citext`, `hstore`, `ltree`, `btree_gin`, `btree_gist`, `cube`, `earthdistance`, `intarray`,
  `unaccent`, `fuzzystrmatch`, `tablefunc`, `dict_int`, `dict_xsyn`, `file_fdw`, `dblink`, `lo`, `tcn`, `moddatetime`,
  `autoinc`, `insert_username`, `refint`, `seg` 1.1–1.4, `isn` (including 13-digit types `isbn13_in`, `ismn13_in`,
  `issn13_in` + `isn.weak`), `tsm_system_rows`/`tsm_system_time`, `postgres_fdw`, `bloom`, `intagg`, `xml2`, and
  `pg_stat_statements`.
- **Built-in MCP server**: `pgarbor mcp <DB_PATH> [--branch <NAME>] [--read-only] [--create]` exposes **9 database,
  vector-search, and branching tools** over synchronous stdio JSON-RPC 2.0 (`pgarbor_query`, `pgarbor_schema`,
  `pgarbor_explain`, `pgarbor_branch_list`, `pgarbor_branch_create`, `pgarbor_branch_diff`, `pgarbor_branch_reset`,
  `pgarbor_vector_search`, `pgarbor_branch_ephemeral_query`). See [MCP server](/docs/cli#mcp-server) for Claude Code
  and Cursor configuration.
- **Speed & durability**: Wave 29 (`dd27bf71c`, PR `#434`) `scripts/bench_vs_pg.py` (disclosing `fsync=off,
  synchronous_commit=off` parity vs PG 18.7) delivers **9 / 11 head-to-head wins**: `delete_200k` **1.297** vs 27.309 ms
  (**21.05× faster**), `agg_100k` **1.307** vs 3.064 ms (**2.34× faster**), `add_pk_100k` **5.271** vs 10.207 ms
  (**1.94× faster**), `point_lookup_8c_prepared` **47,996.5** vs 32,783.2 qps (**1.46× faster**),
  `serial_insert_5k_multi_val` **1.741** vs 2.440 ms (**1.40× faster**), `max_id` **0.0498** vs 0.0693 ms
  (**1.39× faster**), `order_desc_limit1` **0.0838** vs 0.1028 ms (**1.23× faster**), `point_lookup_1c_prepared`
  **16,807.8** vs 13,731.1 qps (**1.22× faster**), `hash_join_agg_20kx40k` **9.680** vs 10.186 ms (**1.05× faster!**);
  close gaps: `point_lookup_1c_simple` **11,064.6** vs 12,822.9 qps (1.16× slower), `bulk_insert_50k_multi_val`
  **29.016** vs 24.941 ms (1.16× slower). PGArbor-only: `branch_create` **0.1699 ms**, `init_and_ready` **40.966 ms**.
  Durable group commit (`fsync=on, synchronous_commit=on`): **245.7 -> 1,950.4 tps (7.94× scaling)**. Live `SIGKILL`
  (`kill -9`) crash-recovery torture (`tests/apps/crash_torture.py`): **5 / 5 rounds PASS** (**1,136** committed txns
  verified / **0 lost**, **512** must-not-exist rows absent / **0 ghosts**, **2** in-doubt 2PC txns recovered & rolled
  back, `doctor` rc `0` every round, `ct_secondary` isolation `0` leaked rows, HNSW `recall@5 = 1.0000` distance-exact).
  Wave 28 (`5c05530ec`, PR `#427`) `scripts/bench_vs_pg.py` (3-run median,
  `--workers-mode processes`; PGArbor `fsync=off, synchronous_commit=off, full_page_writes=on` vs PG 18.7 `fsync=off,
  synchronous_commit=off, full_page_writes=off`) delivers **9 / 11 clear wins, 1 noise tie, 1 close gap**:
  `delete_200k` **1.184** vs 28.288 ms (**23.90× faster**), `agg_100k` **1.295** vs 3.200 ms (**2.47× faster**),
  `point_lookup_8c_prepared` **69,094.7** vs 30,383.9 qps (**2.27× faster**), `add_pk_100k` **4.881** vs 10.840 ms
  (**2.22× faster**), `max_id` **0.0508** vs 0.0970 ms (**1.91× faster**), `point_lookup_1c_prepared` **21,125.6** vs
  11,832.2 qps (**1.79× faster**), `order_desc_limit1` **0.0808** vs 0.1209 ms (**1.50× faster**),
  `serial_insert_5k_multi_val` **1.833** vs 2.540 ms (**1.39× faster**), `point_lookup_1c_simple` **12,887.8** vs
  12,119.6 qps (**1.06× faster**); `hash_join_agg_20kx40k` **11.216** vs 11.004 ms (1.02×, noise tie); and
  `bulk_insert_50k_multi_val` **27.853** vs 26.355 ms (1.06×, **-10.82 ms / -28.0%** from Wave 27's 38.676 ms!).
  PGArbor-only: `branch_create` **0.1656 ms**, `init_and_ready` **42.264 ms**, and `pgvector_hnsw_build_and_search`
  **269.52 ms**. Durable group commit (`scripts/bench_vs_pg.py --durable`, 2-run median, `fsync=on,
  synchronous_commit=on, full_page_writes=on`): **246.9 tps (1c) -> 1,968.8 tps (8c)** (**7.97× scaling**). Wave 27
  (`d68868ece`, PR `#423`) `scripts/bench_vs_pg.py` (3-run median, `--pgarbor-fsync auto --workers-mode processes`) won
  **10 / 11 head-to-head benchmarks vs PG 18.7** (sole gap `bulk_insert_50k_multi_val` 38.676 vs 27.813 ms / 1.39×
  slower; `branch_create` **0.1703 ms**, `init_and_ready` **38.771 ms**, `pgvector_hnsw_build_and_search` **251.62 ms**;
  durable group commit **246.7 tps (1c) -> 1,776.7 tps (8c)** / 7.2× scaling). Wave 26 (`4fe63b46d`,
  PR `#420`) `scripts/bench_vs_pg.py` (3-run median,
  `--pgarbor-fsync auto --workers-mode processes`, disclosing PGArbor `fsync=off, synchronous_commit=off,
  full_page_writes=on` vs PG 18.7 container `fsync=off, synchronous_commit=off, full_page_writes=off`) wins
  **7 / 11 head-to-head benchmarks vs PG 18.7** (`delete_200k` **21.05×**, `point_lookup_8c_prepared` **69,175.7 vs
  31,481.0 qps / 2.20×**, `add_pk_100k` **2.16×**, `max_id` **1.89×**, `point_lookup_1c_prepared` **1.79×**,
  `point_lookup_1c_simple` **1.35×**, `order_desc_limit1` **1.22×**; plus `agg_100k` **4.38 ms**, `branch_create`
  **0.20 ms**, `init_and_ready` **37.3 ms**, and `pgvector_hnsw_build_and_search` **254.7 ms**). Wave 25 (`4d03cae96`,
  PR `#416`) `scripts/bench_vs_pg.py` (disclosing PGArbor
  `fsync=on, synchronous_commit=off, full_page_writes=on` vs PG 18.7 container `fsync=off, synchronous_commit=off,
  full_page_writes=off`) wins **6/11 head-to-head benchmarks** (`delete_200k` **23.24×**, `add_pk_100k` **2.09×**,
  `point_lookup_1c_prepared` **1.71×**, `max_id` **1.57×**, `order_desc_limit1` **1.48×**, `point_lookup_1c_simple`
  **1.30×**) plus `init_and_ready` **42.2 ms**, `branch_create` **4.0 ms**, and `pgvector_hnsw_build_and_search`
  **237.8 ms**. Earlier Wave 19–24 runs **beat live PG 18.7** (container configured with `fsync=off`,
  `synchronous_commit=off`) on extended/prepared TCP 8c `sync=off` (**31,001.7 tps** median / **35,730.8 tps** peak vs
  PG 18.7 **30,885.9 tps**) and simple-query 1c/8c reads & writes, plus Wave 21 **`bulk_insert_50k` 21.1× faster**
  (`21,495 → 1,018 ms`; Wave 22 low-contention **`889 ms`**), **`serial_insert_5k` 2.20× faster** (`400 → 182 ms`;
  Wave 22 low-contention **`168 ms`**), Wave 23 zero-alloc plain row encode (`eval_cast` `2.70% → 0.00%` on serial
  inserts), Wave 24 **`FastCursor` multi-row ASCII `INSERT ... VALUES`** (`parse_bulk_50k` `621.93 → 7.85 ms`
  [`79.2×`], `exec_bulk_50k` `576.70 → 62.33 ms` [`9.25×`], `parse_nl_50k` `554.54 → 7.59 ms` [`73.1×`],
  `exec_nl_50k` `714.08 → 198.40 ms` [`3.60×`], `parse_ser_5k` `33.85 → 0.49 ms` [`69.1×`], `exec_ser_5k`
  `31.57 → 4.43 ms` [`7.13×`], embedded `Database::in_memory()`), and `delete_200k` **13.4×** PG 18.7 (2.61 ms). Multi-leaf zero-decode B+tree fast
  apply, cacheline-aligned `PageCache` shards, group commit, crash-safe deferred `synchronous_commit = off`, `HashJoin`
  multi-batch grace hybrid disk spill (`#238`) alongside external sort, `HashAgg`, and `WindowAgg` disk spill under
  `work_mem`, `O(log N)` backward B+tree scan (`order_by_desc_limit_1` 0.094 ms), lazy streaming catalog scans,
  GiST/SP-GiST trees, and sorted bulk B-tree index builds.
- **Replication & drop-in**: `crates/pgarbor-repl` + `pgarbor serve --replication-listen` primary streaming replication
  (`#190`), live wire `replication=database` + PG v3 `pgoutput` logical replication slots/subscriptions (`v1–v4`) with
  in-executor CDC capture, history retention & hole-punch reclamation, persistent branch ports, `--at` branch
  create/reset, backup/incremental/restore/PITR/`.pgarc` archive, drop-in `initdb`/`postgres` `argv[0]` dispatch,
  `postgresql.conf`/`postgresql.auto.conf`/`pg_hba.conf`/`ALTER SYSTEM` sync, `tests/apps/orm_dropin_matrix.py`
  (**13 / 13 PASS**: SQLAlchemy 2.1.10, `psycopg` 3.3.11, official `pgvector` 0.5.1, 9/9 MCP tools),
  `tests/apps/supabase_dropin_matrix.py` (`wal_level=logical`, **48 / 48 PASS**), `tests/apps/driver_matrix.py`
  (**10 / 10 ALL PASS**: TLSv1.3 `require`/`verify-ca`/`verify-full`, bidirectional `pg_dump`, `node-pg`, `drizzle`,
  `prisma`, `sqlx`), and live `tests/apps/sqlx` (`sqlx 0.8.6` against `pgarbor-wave28`, **16 / 16 PASS**: `migrate`,
  CRUD, JSONB/arrays, aggregates, transactions, SQLSTATE errors, introspection + DDL roundtrip).

## Practical limits

- Unsupported operations typically return SQLSTATE `0A000`. Look for `pgarbor-unimplemented:` in the detail.
- Serializable conflict detection is experimental. On `40001`, retry the entire transaction and recheck business rules.
- Keep the wire listener on loopback. [Require TLS](/docs/cli#require-tls) (TLSv1.2/TLSv1.3 via `rustls`) to test
  encrypted clients and [inspect active sessions](/docs/cli#inspect-live-tls-sessions) in `pg_stat_ssl`. You can
  [control access by host](/docs/cli#control-access-by-host), [require client certificates](/docs/cli#require-client-certificates)
  and [check revocation lists](/docs/cli#revoke-a-client-certificate). Clients can [require SCRAM channel binding](/docs/cli#bind-scram-to-the-server-certificate)
  on supported TLS connections.
- The WebAssembly database is memory-only. These suite counts do not measure the browser build.
- Remaining gaps: unchanged compiled C extensions (e.g., PostGIS) designed in RFC 003 (`#136`), the native PG 18 parser
  (`#236`), and the PG physical WAL bridge (`#196`). Native Rust `pgvector 0.8` (`vector(n)`, `halfvec(n)`,
  `sparsevec(n)`, binary-quantized `bit_hamming_ops`/`bit_jaccard_ops`, HNSW/IVFFlat, `hnsw.iterative_scan`,
  `rrf_score`, `bm25_score`) and `pg_jsonschema 0.3.3` are built in.
