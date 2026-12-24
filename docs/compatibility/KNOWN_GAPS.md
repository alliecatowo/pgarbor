# Known compatibility gaps

Current numbers are in [`docs/PARITY.md`](../PARITY.md). To measure a checkout, run `./check` from the
repository root. A list of rejected features with examples is in
[`site/content/docs/compatibility.md`](../../site/content/docs/compatibility.md). This page keeps only the
gaps that need an explanation.

Unsupported operations fail with SQLSTATE `0A000` and a `pgarbor-unimplemented:` detail. Some statements
that do run still give a different result from PostgreSQL.

## Serializable isolation (CORE-16)

SERIALIZABLE runs serializable snapshot isolation, and READ ONLY DEFERRABLE
waits for a safe snapshot. Where it differs from PostgreSQL, it mostly differs
in which transactions receive 40001. Its tests cover a few schedules, not
PostgreSQL's full isolation suite, so retry the whole transaction on 40001.

Differences:

- Predicate locks are key ranges, not tuples and pages. A scan locks its whole
  requested range, and past 1024 ranges a transaction's reads collapse into one,
  so some transactions fail here that PostgreSQL would commit.
- A READ ONLY transaction that is not DEFERRABLE stays tracked until it ends;
  PostgreSQL stops tracking it once its snapshot becomes safe.
- `max_pred_locks_per_*` settings have no effect. `pg_locks` shows a SIReadLock
  `tuple` row for a row read by key and a `relation` row for any other read;
  PostgreSQL's `page` locks of index scans and its promotion of many locks are
  not reproduced. Two-phase commit is not covered.

## Concurrent DDL

Schema changes on one branch take a single catalog lock until the transaction ends, so a second
transaction's DDL waits even when it touches unrelated objects. PostgreSQL does not block it.

## Resource limits

JSON input accepts at most 128 nested containers and raises `54001` beyond that. Loading the catalog
rejects cyclic or missing domain metadata, and domain paths above 64 nodes, with `XX001`. PostgreSQL may
accept deeper values under a larger stack configuration.

## Catalog metadata

Statistics views return `0A000` (CAT-39) instead of zeros, because no counters are collected. Some builtin
metadata is incomplete: defaults in `pg_proc`, `pg_type`, `pg_operator` and `pg_aggregate`, rows for
system indexes, and stored expression trees. See
[`contracts/crates/pgarbor-catalog.md`](../../contracts/crates/pgarbor-catalog.md).

## Branch administration

Forced branch reset and delete ask connected sessions to stop and wake those that are waiting. They do not
wait for the connection threads to exit. Generation checks reject writes from a transaction that started
before the reset or delete.
