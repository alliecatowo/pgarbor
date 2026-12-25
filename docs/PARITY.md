# PostgreSQL 18.7 parity tracker

The goal is complete behavioral parity with PostgreSQL 18.7, plus live branching from one `.pga` file.
It is measured in two ways: with PostgreSQL's own test suites, and with a corpus of recorded PostgreSQL cases (`./check`).
Every number here comes from a real run.

## PostgreSQL's own tests

The regression and isolation suites from the 18.7 source, run against `pgarbor serve`. PostgreSQL 18.7 itself does not
pass every file in the same setup, because some need its C test library or another platform.

| When (UTC) | Revision | Regression files passing | Isolation files passing |
|---|---|---|---|
| | PostgreSQL 18.7 itself | 203 / 235 | 128 / 130 |
| 2026-12-24 | `45f85f6c3` (`main`) | 163 / 235 | 120 / 130 |
| 2026-12-24 | `90511f270` | 176 / 235 | 123 / 130 |
| 2026-12-24 | `c802e68a9`, with the test library | 189 / 235 | 124 / 130 |
| 2026-12-24 | `ecd4b23df`, with the test library | 196 / 235 | 125 / 130 |
| 2026-12-24 | `2d17f9a0b`, with the test library | 199 / 235 | 125 / 130 |

The last row was built with the cargo feature `regress-library`: PostgreSQL's C test functions, written in Rust. Normal
builds don't have them. In that run the isolation file `multiple-row-versions` ran into a time limit on a loaded machine;
it passed three times out of three when run again alone, and is counted as passing.

The files that still differ are listed in issue #188 and in [HANDOFF.md](HANDOFF.md#9-postgresqls-test-files-that-still-differ).

## Recorded cases

| When (UTC) | Revision | Corpus passing | Open | Rust tests |
|---|---|---|---|---|
| 2026-12-19 | main | 3,463 / 5,837 | 2,182 | not recorded |
| 2026-12-21 | `1aa3576c` | 3,715 / 5,837 | 1,930 | 2,863 pass, 226 skipped |
| 2026-12-21 | `fee5c649` | 4,136 / 5,837 | 1,509 | all pass (landing gate) |
| 2026-12-22 | `8537b514` | 4,393 / 5,837 | 1,252 | all pass (landing gate) |
| 2026-12-22 | `1a5bcab2` | 5,743 / 5,837 | 94 | all pass (landing gate) |
| 2026-12-22 | `e057c9f2` | 5,802 / 5,837 | 35 | all pass (landing gate) |
| 2026-12-22 | `86772500` | 5,807 / 5,837 | 30 | all pass (landing gate) |
| 2026-12-22 | `3b4ce549` | 5,810 / 5,837 | 27 | all pass (landing gate) |
| 2026-12-24 | `1ab57f7d6` | 5,828 / 5,837 | 9 | all pass (landing gate) |

Complete parity (100%) is not reached yet.

Of the 5,837 cases, 5,828 pass, through the embedded API or over the wire against a server (those with several
sessions, protocol steps or a restart). The other 9 are quarantined as invalid as recorded and do not run: each needs
something that one scratch database on the reference server does not have, and the `quarantine` entry in its file says
what. They count as open.

## How work lands

1. Each lane works in its own worktree on `lane/<name>`.
2. `land.sh` queues the lane. It is merged with `parity/integration` and tested with all recorded cases and all Rust
   tests, on the developer's machine since 2026-12-24. GitHub Actions checks the combined branch afterwards.
3. It is refused if any case that passed before stops passing, if a case newly crashes or hangs, if a Rust test
   fails, or if recorded cases, expected output or the harness were edited.
4. `parity/integration` goes to `main` in pull requests, after a run of PostgreSQL's own suites in which no file that
   passed before is lost.

## Corpus lanes

The first round of lanes started from these open cases. 30 cases were open in all at `86772500`.

| Lane | Open at start |
|---|---|
| fts-core | 98 |
| fts-config | 84 |
| geometry | 85 |
| net-money-time | 130 |
| ranges-types | 118 |
| json | 88 |
| xml-lob-text | 112 |
| triggers | 130 |
| dml-constraints | 95 |
| rules-views | 88 |
| indexes | 133 |
| extensibility | 175 |
| stats-admin | 157 |
| tables | 164 |
| functions | 85 |
| security-queries | 188 |

## Numbers that are modelled

`Sort Method`, the `Hash` node's line, `Storage` and `HashAggregate` memory and disk figures in `EXPLAIN ANALYZE` are
computed from the rows, not measured. PGArbor writes nothing to disk for sorts, hash tables or tuple stores, so a `Disk`
figure or an external merge is what PostgreSQL would have written.
Rows are not yet cut down to the columns a query names before they are sorted, hashed or stored, so these figures are
higher than PostgreSQL's where a table has columns the query does not read.

`EXPLAIN ANALYZE` of hashed grouping shows `Memory Usage` as PostgreSQL's hash table would take it for the same
groups. It is computed from the real groups and is not memory PGArbor uses; the number of batches is always one.
The size of that table depends on the planner's estimate of the groups, which does not use column statistics yet, so
for an analyzed table it can differ from PostgreSQL.

## Beyond the corpus

These come from the architecture review and are tracked separately because corpus cases do not cover them.

| Area | Outcome wanted | State |
|---|---|---|
| Live branch operations | Create, rename, compare, reset, export while the server runs | auditing |
| Branch isolation | Notifications, limits and sequences stay inside a branch | auditing |
| Fork-point review | Schema and row changes since the fork, kept if the parent moves on | auditing |
| Wire COPY and streaming | Import and export through ordinary clients without buffering a batch | auditing |
| Index methods and statistics | GIN, GiST, hash, BRIN, SP-GiST and a real ANALYZE | auditing |
| Client applications | sqlx, node-postgres, Drizzle and Prisma fixtures pass unmodified | auditing |
| Isolation and regression suites | PostgreSQL's own schedules run against PGArbor | auditing |
