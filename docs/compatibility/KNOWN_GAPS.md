# Known compatibility gaps

Current numbers are in [`docs/PARITY.md`](../PARITY.md). To measure a checkout, run `./check` from the
repository root. A list of rejected features with examples is in
[`site/content/docs/compatibility.md`](../../site/content/docs/compatibility.md). This page keeps only the
gaps that need an explanation.

Unsupported operations fail with SQLSTATE `0A000` and a `pgarbor-unimplemented:` detail. Some statements
that do run still give a different result from PostgreSQL.

## Serializable isolation (CORE-16)

SERIALIZABLE tracks reads and writes and rejects dangerous histories with `40001`, but the tracking is
experimental. The tests cover a few schedules, not PostgreSQL's full isolation suite. Retry the whole
transaction on `40001` and do not rely on it alone for correctness.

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
