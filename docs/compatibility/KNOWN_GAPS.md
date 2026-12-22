# Known compatibility gaps

Reviewed 2026-10-15. This is a list of known limitations, not a complete SQL
compatibility claim. Oracle corpus size and component unit-test counts do not
establish end-to-end PostgreSQL compatibility.

## Serializable isolation (CORE-16)

SERIALIZABLE runs serializable snapshot isolation, and READ ONLY DEFERRABLE
waits for a safe snapshot. Where it differs from PostgreSQL, it mostly differs
in which transactions receive 40001:

- Predicate locks are key ranges, not tuples and pages. A scan locks its whole
  requested range, and past 1024 ranges a transaction's reads collapse into one,
  so some transactions fail here that PostgreSQL would commit.
- A READ ONLY transaction that is not DEFERRABLE stays tracked until it ends;
  PostgreSQL stops tracking it once its snapshot becomes safe.
- `max_pred_locks_per_*` settings have no effect, predicate locks do not appear
  in `pg_locks`, and two-phase commit is not covered.

## Resource limits and unsupported type families

JSON input accepts at most 128 nested containers and raises 54001 beyond that
limit. Catalog snapshot construction rejects cyclic/missing domain base metadata
and paths above 64 user metadata nodes with XX001. These conservative safety
limits can reject values PostgreSQL accepts under a larger stack configuration.
Manually constructed internal Rust trees are not made arbitrarily deep-safe by
the JSON parser limit.

IANA timezone conversions remain TYP-25 0A000; UTC, implemented fixed offsets,
POSIX forms and supported abbreviations remain available. Additional Datum
families (network/geometric/range/text-search/XML and others listed in types
amendment 03) remain unsupported where no faithful representation exists.
CONTEXT error storage and wire field W propagation are deferred; strict message
comparison may expose this structural difference.

## Catalog and diagnostics

CAT-39 statistics scans return 0A000 until real counters are collected. They do
not synthesize zero counters. Other known incomplete builtin metadata fields
(pg_proc/pg_type/pg_operator/pg_aggregate defaults), absent system-index rows,
static relation metadata and deparsed pg_node_tree payloads remain catalog
fidelity gaps, detailed in `contracts/crates/pgarbor-catalog.md`. These defaults
must not be treated as exact metadata or measured statistics.

Stored-expression rename plumbing exists through ExprRewriter, but arbitrary
ruleutils-equivalent deparsing still requires differential validation. CREATE
DATABASE and cross-database shared-catalog overlays remain deferred. Forced
branch administration requests termination and wakes waiters; it does not wait
five seconds for connection threads to exit. Generation checks protect stale
transaction writes after reset/delete.

## Measured SQL compatibility and verification limits

The 2026-10-15 embedded corpus campaign accounts for 5,837 selected cases: 1,992
PASS (34.13%), 2,320 MISMATCH, 1,163 UNSUPPORTED, 102 internal-error CRASH
classifications, 58 UNEXPECTED_ACCEPTANCE, 10 bridge HARNESS_ERROR, 152 BLOCKED
and 40 quarantined INVALID_CASE. Two initial 10-second timeouts completed within
60 seconds (one PASS, one MISMATCH); no process abort or confirmed hang was
observed. Raw outcomes, rechecks and per-family denominators are retained in
runs/review/embedded-final-01 and codex-differential-by-family.csv.

Deferred constraints and row-security activation/access fail closed with 0A000.
CLI COPY FROM complete script blocks work via a memory channel. Conservative
ordinary-table dump/import works; unsupported object inventory is refused. Full
wire COPY and pg_dump compatibility are not implemented.

Live listeners, independent psql/ORM clients and native upstream suites cannot
be validated inside the current socket-restricted sandbox. Three scripted raw-byte
connection tests cover the real wire/session path without a socket. See
runs/review/codex-final-01.md for exact test counts, environment failures and the
remaining verifier-normalization limitations.
