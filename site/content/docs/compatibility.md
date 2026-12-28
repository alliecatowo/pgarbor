+++
title = "Compatibility"
weight = 50
+++

PGArbor targets PostgreSQL 18.7. It is pre-alpha. Queries that execute successfully can still return different results. Use disposable data and test the statements your application relies on.

## Recorded cases

[Explore individual cases](/compatibility) or [inspect the open cases](/compatibility?mode=open). Filter by a SQL feature or a test name. Every case links to the exact revision tested.

On December 27, 2026, Wave 17 (`71401f3e0`) passed **5,826 of 5,837** recorded cases on macOS (0 lost),
**229 / 235** PostgreSQL 18.7 regression files (**510** diff lines, down from 822 in Wave 14), **130 / 130** isolation
files, **0** new fuzz wrong rows, and **37 / 37** checks in `tests/apps/supabase_dropin_matrix.py`.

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
| PostgreSQL 18.7 in this setup | 203 / 235 | 128 / 130 |

Read the [parity tracker](https://github.com/alliecatowo/pgarbor/blob/main/docs/PARITY.md) for revisions and [issue #188](https://github.com/alliecatowo/pgarbor/issues/188) for remaining differences.

## Capabilities delivered

- **SQL & DDL**: `CREATE DATABASE`, `CREATE TRIGGER`, full-text search, partitioned tables, custom opclass comparators,
  generated virtual/stored columns, `MERGE`, rules, updatable views, row-level security, `pg_node_tree` stored expressions,
  direct catalog DML (`DELETE FROM pg_class`, `VACUUM FULL pg_class`), `#151` `sql_drop` TOAST events.
- **Extensions (33+ bundled)**: native Rust **`pgvector 0.8`** (`vector`, `halfvec`, `sparsevec`, `<->`/`<=>`/`<#>`/`<+>`,
  HNSW/IVFFlat indexes, and `hnsw.iterative_scan`), `pgcrypto` (including extra digests & constant-time modexp),
  `uuid-ossp`, `pg_trgm`, `citext`, `hstore`, `ltree`, `btree_gin`, `btree_gist`, `cube`, `earthdistance`, `intarray`,
  `unaccent`, `fuzzystrmatch`, `tablefunc`, `dict_int`, `dict_xsyn`, `file_fdw`, `dblink`, `lo`, `tcn`, `moddatetime`,
  `autoinc`, `insert_username`, `refint`, `seg` 1.1–1.4, `isn`, `tsm_system_rows`/`tsm_system_time`, `postgres_fdw`,
  `bloom`, `intagg`, `xml2`, and `pg_stat_statements`.
- **Speed & durability**: group commit (Wave 17 TCP median: `point_read_1c` 19,705 qps / 1.90× PG 18.7, `point_read_8c`
  36,347 qps / 1.24× PG 18.7, `oltp_write_1c_sync_off` 10,512 tps / 1.27× PG 18.7, `oltp_write_8c_sync_off` 26,152 tps,
  `delete_200k` 2.61 ms / 13.4× PG 18.7), crash-safe deferred `synchronous_commit = off`, `HashJoin` multi-batch grace
  hybrid disk spill (`#238`) alongside external sort, `HashAgg`, and `WindowAgg` disk spill under `work_mem`,
  `O(log N)` backward B+tree scan (`order_by_desc_limit_1` 0.094 ms), lazy streaming catalog scans, GiST/SP-GiST trees,
  and sorted bulk B-tree index builds.
- **Replication & drop-in**: `crates/pgarbor-repl` + `pgarbor serve --replication-listen` primary streaming replication
  (`#190`), PG v3 `pgoutput` logical replication slots/subscriptions (`v1–v4`), history retention & hole-punch
  reclamation, persistent branch ports, `--at` branch create/reset, backup/incremental/restore/PITR/`.pgarc` archive,
  drop-in `initdb`/`postgres` `argv[0]` dispatch, `postgresql.conf`/`postgresql.auto.conf`/`pg_hba.conf`/`ALTER SYSTEM`
  sync, `tests/apps/supabase_dropin_matrix.py` (**37 / 37**), and `tests/apps/driver_matrix.py` (`node-pg`, `drizzle`,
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
  (`#236`), and the PG physical WAL bridge (`#196`). Native Rust `pgvector 0.8` (`vector`, `halfvec`, `sparsevec`,
  HNSW/IVFFlat, `hnsw.iterative_scan`) is built in.
