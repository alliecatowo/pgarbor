+++
title = "Compatibility and known gaps"
weight = 50
+++

PGArbor is **not** PostgreSQL-compatible yet. It is aiming at PostgreSQL 18 and measuring the distance.

## Measured status

The embedded differential corpus at commit
[`e2677ee8`](https://github.com/alliecatowo/pgarbor/commit/e2677ee8), from this
[CI run](https://github.com/alliecatowo/pgarbor/actions/runs/50522188394) on 2026-12-19:

| Outcome | Cases |
|---|---:|
| Pass | 3,465 (59.36%) |
| Mismatch | 1,077 |
| Unsupported | 1,103 |
| Blocked | 152 |
| Quarantined (invalid case) | 40 |
| Total | 5,837 |

Read this carefully:

- It compares with outputs previously recorded from a pinned PostgreSQL 18.6, not with a live server.
- It exercises the embedded SQL API, **not** the wire protocol, client libraries or ORMs.
- A case passes only as a whole. The percentage is not a share of PostgreSQL features.

## Some things that do not work

Unsupported operations usually fail with SQLSTATE `0A000` and a `pgarbor-unimplemented:` detail.
Tried on the same commit, these are rejected:

- `CREATE DATABASE`
- `CREATE TRIGGER`
- `CREATE EXTENSION pgcrypto`
- Range types via `CREATE TYPE ... AS RANGE`
- `inet`, `point` and full-text functions such as `to_tsvector`
- Named time zones such as `America/New_York`
- Deferred constraints (`DEFERRABLE INITIALLY DEFERRED`)
- Statistics views such as `pg_stat_user_tables`

This list is a sample, not an inventory. Also:

- **Wrong results are possible.** Some statements that run still differ from PostgreSQL.
- **`SERIALIZABLE`** conflict detection is experimental. Retry the whole transaction on `40001`.
- **No TLS** on the wire server.
- **WebAssembly** is in-memory only, and the corpus has not been run against it.

Test the statements your application uses before relying on them.
[`docs/compatibility/KNOWN_GAPS.md`](https://github.com/alliecatowo/pgarbor/blob/main/docs/compatibility/KNOWN_GAPS.md)
has deeper notes, but it was last reviewed on 2026-10-15 and parts of it are out of date.
