+++
title = "Compatibility"
weight = 50
+++

PGArbor targets PostgreSQL 18.7. It is pre-alpha. Queries that execute successfully can still return different results. Use disposable data and test the statements your application relies on.

## Recorded cases

On December 25, 2026, Wave 5 (`2f1a54e47`) passed **5,826 of 5,837** cases on macOS (5,828 on Linux; 0 lost) through
the embedded API or the wire server, plus **6,754 / 6,754** workspace Rust tests. Nine cases remain quarantined because
the reference setup could not run them as recorded. They remain open.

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
- Keep the wire listener on loopback. It has no TLS (pending owner approval for an external TLS crate, `#235`).
- The WebAssembly database is memory-only. These suite counts do not measure the browser build.
- Unchanged compiled C extensions (e.g., `pgvector`, PostGIS) are designed in RFC 003 (`#136`) and await post-parity decisions.
