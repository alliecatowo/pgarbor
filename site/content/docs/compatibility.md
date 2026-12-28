+++
title = "Compatibility"
weight = 50
+++

PGArbor targets PostgreSQL 18.7. It is pre-alpha. Queries that execute successfully can still return different results. Use disposable data and test the statements your application relies on.

## Recorded cases

[Explore individual cases](/compatibility) or [inspect the open cases](/compatibility?mode=open). Filter by a SQL feature or a test name. Every case links to the exact revision tested.

On December 28, 2026, Wave 27 (`d68868ece`, PR `#423`) — measured directly against PostgreSQL 18.7 — passed
**5,826 of 5,837** recorded cases on macOS (0 regressions; 2 macOS fp last-digit diffs, 9 unrecordable on oracle),
**7,481 / 7,481** Rust nextest tests (`49.1s`), **234 / 235** PostgreSQL 18.7 regression files with
`--features regress-library` (**16** total diff lines — ONLY `misc_functions:16`, the intentional single-file
copy-on-write architecture boundary: lists `<db>.pga` + `postmaster.pid` and empty `pg_ls_waldir()` instead of fake
`base/` or WAL files), **130 / 130** isolation files (**0** diff lines), **3,000** random differential fuzz queries vs
PG 18.7 (**0 wrong rows**, `7.7s`), **13 / 13** checks in `tests/apps/orm_dropin_matrix.py` (incl. 9-tool
`pgarbor mcp`), **48 / 48** checks in `tests/apps/supabase_dropin_matrix.py` (including **48 bundled extensions**),
and `tests/apps/driver_matrix.py` **PASS** (TLSv1.3 `require`/`verify-ca`/`verify-full`, server-side cursors, COPY,
extended protocol, savepoints, `LISTEN`/`NOTIFY`, advisory locks). Non-test `crates/*/src/` contains **0**
`#[allow(dead_code)]` sites.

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
| PostgreSQL 18.7 in this setup | 203 / 235 | 128 / 130 |

Read the [parity tracker](https://github.com/alliecatowo/pgarbor/blob/main/docs/PARITY.md) for revisions and [issue #188](https://github.com/alliecatowo/pgarbor/issues/188) for remaining differences.
These figures replace earlier stale counts and reflect measured PostgreSQL 18.7 results at `d68868ece` (PR `#423`).

## Capabilities delivered

- **SQL & DDL**: `CREATE DATABASE`, `CREATE TRIGGER`, full-text search, partitioned tables, custom opclass comparators,
  generated virtual/stored columns, `MERGE`, rules, updatable views, row-level security, `pg_node_tree` stored expressions,
  direct catalog DML (`DELETE FROM pg_class`, `VACUUM FULL pg_class`), `#151` `sql_drop` TOAST events,
  `information_schema.column_udt_usage` builtin view expansion (`join.sql` PASS), real `pg_stat_io` +
  `pg_statio_user_tables` (`stats.sql` PASS), BRIN concurrent-DDL `VACUUM` retry fix (`brin.sql` PASS),
  `BEGIN; SELECT now() = statement_timestamp();` parity, `shell_pty` `ctrl_r` flake fix, `#215` fixes (`ON CONFLICT`
  inference `WHERE` + stored predicate settling, `dump` `routine_privileges` order + collation comments, disconnected
  `\i` stop, parent `NOT NULL` with child `NOT VALID`), and `pgarbor-plan` debloat (`-432` net LOC, `0` remaining
  `#[allow(dead_code)]` sites in non-test `crates/*/src/`).
- **Extensions (48 bundled) & `LOAD` modules**: native Rust **`pgvector 0.8`** (`vector(n)`, `halfvec(n)`,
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
- **Speed & durability**: Wave 27 (`d68868ece`, PR `#423`) `scripts/bench_vs_pg.py` (3-run median,
  `--pgarbor-fsync auto --workers-mode processes`; PGArbor `fsync=off, synchronous_commit=off, full_page_writes=on` vs
  PG 18.7 `fsync=off, synchronous_commit=off, full_page_writes=off`) wins **10 / 11 head-to-head benchmarks vs PG 18.7**:
  `delete_200k` **1.189** vs 29.947 ms (**25.18× faster**), `point_lookup_1c_prepared` **20,048.3** vs 6,178.6 qps
  (**3.24× faster**), `agg_100k` **1.303** vs 3.485 ms (**2.67× faster**), `max_id` **0.0499** vs 0.1097 ms
  (**2.20× faster**), `point_lookup_8c_prepared` **61,268.2** vs 28,687.1 qps (**2.14× faster**), `add_pk_100k` **5.038**
  vs 10.556 ms (**2.10× faster**), `order_desc_limit1` **0.0780** vs 0.1347 ms (**1.73× faster**),
  `point_lookup_1c_simple` **11,406.7** vs 7,817.4 qps (**1.46× faster**), `serial_insert_5k_multi_val` **2.489** vs
  2.827 ms (**1.14× faster**), `hash_join_agg_20kx40k` **10.969** vs 11.251 ms (**1.03× faster**); sole remaining gap
  `bulk_insert_50k_multi_val` **38.676** vs 27.813 ms (**1.39× slower**). PGArbor-only: `branch_create` **0.1703 ms**,
  `init_and_ready` **38.771 ms**, and `pgvector_hnsw_build_and_search` **251.62 ms**. Durable group commit
  (`fsync=on, synchronous_commit=on`): **246.7 tps (1c) -> 1,776.7 tps (8c)** (**7.2× scaling**). Wave 26 (`4fe63b46d`,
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
  (**13 / 13 PASS**: SQLAlchemy 2.1.10, `psycopg` 3.3.11, official `pgvector` 0.5.1, 9-tool MCP),
  `tests/apps/supabase_dropin_matrix.py` (**48 / 48 PASS**), and `tests/apps/driver_matrix.py` (`node-pg`, `drizzle`,
  `prisma`, `sqlx`).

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
