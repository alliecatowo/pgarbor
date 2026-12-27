# PostgreSQL 18.7 parity tracker

The goal is complete behavioral parity with PostgreSQL 18.7, plus live branching from one `.pga` file.
It is measured in two ways: with PostgreSQL's own test suites, and with a corpus of recorded PostgreSQL cases (`./check`).
Every number here comes from a real run.

## PostgreSQL's own tests

The regression and isolation suites from the 18.7 source, run against `pgarbor serve`. PostgreSQL 18.7 itself does not
pass every file in the same setup, because some need its C test library or another platform.

| When (UTC) | Revision | Regression files passing | Isolation files passing | Diff lines (reg / iso) |
|---|---|---|---|---|
| | PostgreSQL 18.7 itself | 203 / 235 | 128 / 130 | — |
| 2026-12-24 | `45f85f6c3` (`main`) | 163 / 235 | 120 / 130 | — |
| 2026-12-24 | `90511f270` | 176 / 235 | 123 / 130 | — |
| 2026-12-24 | `c802e68a9`, with the test library | 189 / 235 | 124 / 130 | — |
| 2026-12-24 | `ecd4b23df`, with the test library | 196 / 235 | 125 / 130 | — |
| 2026-12-24 | `2d17f9a0b`, with the test library | 199 / 235 | 125 / 130 | 8,923 / — |
| 2026-12-25 | `e54c867a6` (Wave 3), with the test library | 202 / 235 | 126 / 130 | 6,243 / 166 |
| 2026-12-25 | `029548278` (Wave 4), with the test library | 202 / 235 | 126 / 130 | 6,240 / 166 |
| 2026-12-25 | `2f1a54e47` (Wave 5), with the test library | **208 / 235** | **130 / 130** | **6,110 / 0** |

The rows marked "with the test library" were built with the cargo feature `regress-library`: PostgreSQL's C test
functions, written in Rust. Normal builds don't have them.

At Wave 5 (`2f1a54e47`):
- **Isolation suite: 130 / 130 (100%, 0 diff lines)** — closing `eval-plan-qual`, `eval-plan-qual-dropped-column`,
  `merge-join`, and `rowtypes-alter` (surpassing PostgreSQL 18.7's 128/130 in the same container setup).
- **Regression suite: 208 / 235 (6,110 diff lines, 0 lost)** — newly passing in Wave 5: `alter_table`, `create_view`,
  `opr_sanity`, `rowsecurity`, `sqljson`, `sysviews` (surpassing PostgreSQL 18.7's 203/235 in the same container setup).
- **3,000-query differential fuzz (`fuzz/rows.py`, 9,000 runs)**: 0 new wrong rows, 0 crashes (1 pre-existing
  nondeterministic collation ordering case: `seed 99007 #35`).
- **180s `kill -9` crash-recovery stress test**: 24,549 txns, 2,464 checks, 2,038 vacuums, 720 snapshots, `errors {}`,
  `BAD 0 []`, **0 differing tables after `kill -9` and reopen**.

## Head-to-head release benchmarks (Wave 5 vs PG 18.7)

Measured on macOS arm64 against the pinned `pgarbor-oracle-187` container (`fsync=off`, `synchronous_commit=off`,
`shared_buffers=128MB`).

| Workload | PGArbor baseline | Wave 4 | **Wave 5** | PG 18.7 oracle (`fsync=off`) |
|---|---:|---:|---:|---:|
| 50,000 serial inserts (1 txn) | 17.7 s | 0.226 s | **0.2275 s** | 0.0317 s |
| 200k `ORDER BY id DESC LIMIT 1` | 21–24 ms | 0.252 ms | **0.140 ms** | 0.118 ms |
| 200k `max(id)` | 21–24 ms | 0.216 ms | **0.098 ms** | 0.084 ms |
| `SELECT * FROM pg_proc LIMIT 1` | — | — | **0.155 ms** | 0.117 ms |
| 100k `ADD PRIMARY KEY` | — | 0.114 s | **0.1105 s** | 0.008 s |
| 200k bulk `DELETE` | 3.0 s | 1.497 s | **1.7078 s** | 0.0266 s |
| 8-client TPS (`synchronous_commit = on`) | 62–70 TPS | 555.3 TPS | **562.4 TPS** (real fsync, 0 err) | 19,964.4 TPS (`fsync=off`) |
| 8-client TPS (`synchronous_commit = off`) | — | 525.1 TPS | **14,589.3 TPS** (deferred, 0 err) | 20,461.1 TPS (`fsync=off`) |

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
| 2026-12-25 | `e54c867a6` (Wave 3) | 5,826 / 5,837 (macOS) | 9 | 6,614 / 6,614 pass |
| 2026-12-25 | `029548278` (Wave 4) | 5,826 / 5,837 (macOS) | 9 | 6,720 / 6,720 pass |
| 2026-12-25 | `2f1a54e47` (Wave 5) | 5,826 / 5,837 (macOS) | 9 | **6,754 / 6,754 pass** (6 skipped) |
| 2026-12-25 | [`eb489a2ed` Linux CI](https://github.com/alliecatowo/pgarbor/actions/runs/51782262760) | 5,827 / 5,837 | 10 | see linked run |
| 2026-12-25 | `eb489a2ed` macOS arm64 | 5,826 / 5,837 | 11 | corpus only |
| 2026-12-27 | `c12fa5be0` (Wave 14) | 5,826 / 5,837 (macOS) | 9 | **7,345 / 7,345 pass** (7 skipped); PG 18.7 regress **229 / 235** (822 lines), isolation **130 / 130** |

Complete parity (100%) is not reached yet.

Nine quarantined cases do not run. They count as open. The Linux run also reports a last-digit difference for gamma in `doc-functions-math.special-functions-erf-gamma`. The macOS run differs on erf and erfc in that case and on tan in `doc-functions-math.trig-radian-and-hyperbolic`. Both runs used the same revision. [Explore the report](https://pgarbor.vercel.app/compatibility) or regenerate from a clean checkout with `mise run compatibility`. No expected output is rewritten.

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
