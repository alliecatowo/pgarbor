+++
title = "Compatibility"
weight = 50
+++

PGArbor targets PostgreSQL 18.7. It is pre-alpha. Queries that execute successfully can still return different results. Use disposable data and test the statements your application relies on.

## Recorded cases

[Explore individual cases](/compatibility) or [inspect the open cases](/compatibility?mode=open). Filter by a SQL feature or a test name. Every case links to the exact revision tested.

On December 27, 2026, Wave 14 (`c12fa5be0`) passed **5,826 of 5,837** recorded cases on macOS (0 lost), **7,345 / 7,345** workspace Rust tests, **229 / 235** PostgreSQL 18.7 regression files (822 diff lines), and **130 / 130** isolation files.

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
| PostgreSQL 18.7 in this setup | 203 / 235 | 128 / 130 |

Read the [parity tracker](https://github.com/alliecatowo/pgarbor/blob/main/docs/PARITY.md) for revisions and [issue #188](https://github.com/alliecatowo/pgarbor/issues/188) for remaining differences.

## Capabilities delivered

- **SQL & DDL**: `CREATE DATABASE`, `CREATE TRIGGER`, full-text search, partitioned tables, custom opclass comparators,
  generated virtual/stored columns, `MERGE`, rules, updatable views, row-level security, `pg_node_tree` stored expressions,
  direct catalog DML (`DELETE FROM pg_class`, `VACUUM FULL pg_class`), `#151` `sql_drop` TOAST events.
- **Extensions**: `unaccent`, `fuzzystrmatch`, `tablefunc`, `dict_int`, `dict_xsyn`, `uuid-ossp`, `file_fdw`, `dblink`,
  `pgcrypto` (including extra digests & constant-time modexp), `lo`, `tcn`, `moddatetime`, `autoinc`, `insert_username`,
  `refint`, `seg` 1.1–1.4, `isn`, `tsm_system_rows`/`tsm_system_time`, `postgres_fdw`, `bloom`, `intagg`,
  `pg_stat_statements`.
- **Speed & durability**: group commit, crash-safe deferred `synchronous_commit = off` (14,589 TPS across 8 clients),
  deferred sequence ceiling persistence (78× faster serial inserts), `O(log N)` backward B+tree scan (`max(id)` in 0.098 ms),
  `work_mem` disk spill, lazy streaming catalog scans (`pg_proc LIMIT 1` in 0.155 ms), GiST/SP-GiST trees, sorted bulk
  B-tree index builds.
- **Next-generation & drop-in**: history retention & hole-punch reclamation, persistent branch ports, `--at` branch
  create/reset, `pgarbor history`/`run`/`branch protect|unprotect|sweep|url`, backup/incremental/restore/PITR/`.pgarc`
  archive, primary/standby streaming & promotion, `pgoutput` logical replication slots/subscriptions, drop-in
  `initdb`/`postgres` `argv[0]` dispatch, `postgresql.conf`/`postgresql.auto.conf`/`pg_hba.conf`/`ALTER SYSTEM` sync.

## Practical limits

- Unsupported operations typically return SQLSTATE `0A000`. Look for `pgarbor-unimplemented:` in the detail.
- Serializable conflict detection is experimental. On `40001`, retry the entire transaction and recheck business rules.
- Keep the wire listener on loopback. [Require TLS](/docs/cli#require-tls) to test encrypted clients and [inspect active sessions](/docs/cli#inspect-live-tls-sessions) in `pg_stat_ssl`. You can [control access by host](/docs/cli#control-access-by-host), [require client certificates](/docs/cli#require-client-certificates) and [check revocation lists](/docs/cli#revoke-a-client-certificate). Clients can [require SCRAM channel binding](/docs/cli#bind-scram-to-the-server-certificate) on supported TLS connections.
- The WebAssembly database is memory-only. These suite counts do not measure the browser build.
- Unchanged compiled C extensions (e.g., `pgvector`, PostGIS) are designed in RFC 003 (`#136`) and await post-parity decisions.
