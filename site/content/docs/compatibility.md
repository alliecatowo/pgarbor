+++
title = "Compatibility"
weight = 50
+++

PGArbor targets PostgreSQL 18.7. It is pre-alpha. Queries that execute successfully can still return different results. Use disposable data and test the statements your application relies on.

## Recorded cases

[Explore individual cases](/compatibility) or [inspect the open cases](/compatibility?mode=open). Filter by a SQL feature or a test name. Every case links to the exact revision tested.

| Run on December 25, 2026 | Passed | Mismatches | Quarantined |
| --- | ---: | ---: | ---: |
| [Linux CI](https://github.com/alliecatowo/pgarbor/actions/runs/51782262760) at `eb489a2ed` | 5,827 | 1 | 9 |
| macOS arm64 at `eb489a2ed` | 5,826 | 2 | 9 |

Both runs used the same commit and differed from the recorded math results. Linux returned a different last digit for `gamma(-0.5)`. On macOS the differences included `erf(1)`, `erfc(1)` and `tan(1)`. The harness compares exact values. A quarantine means the case could not run as recorded. It counts as open.

The harness compares results with outputs recorded from PostgreSQL 18.7, including row values, column names, type identifiers, command tags and error codes. Each case must pass as a whole. The ratio measures this corpus alone.

## PostgreSQL's own suites

The upstream suites exercise a different surface. Some tests require platform features or PostgreSQL's own C test library.

| Server | Regression files | Isolation files |
|---|---:|---:|
| PGArbor main at `45f85f6c3` | 163 / 235 | 120 / 130 |
| PGArbor at `90511f270` | 176 / 235 | 123 / 130 |
| PostgreSQL 18.7 in this setup | 203 / 235 | 128 / 130 |

Read the [parity tracker](https://github.com/alliecatowo/pgarbor/blob/main/docs/PARITY.md) for revisions and [issue #188](https://github.com/alliecatowo/pgarbor/issues/188) for remaining differences.

## Practical limits

- Unsupported operations typically return SQLSTATE `0A000`. Look for `pgarbor-unimplemented:` in the detail.
- Serializable conflict detection is experimental. On `40001`, retry the entire transaction and recheck business rules.
- Keep the wire listener on loopback. [Require TLS](/docs/cli#require-tls) to test encrypted clients and [inspect active sessions](/docs/cli#inspect-live-tls-sessions) in `pg_stat_ssl`. You can [control access by host](/docs/cli#control-access-by-host), [require client certificates](/docs/cli#require-client-certificates) and [check revocation lists](/docs/cli#revoke-a-client-certificate). Clients can [require SCRAM channel binding](/docs/cli#bind-scram-to-the-server-certificate) on supported TLS connections.
- The WebAssembly database is memory-only. These suite counts do not measure the browser build.
