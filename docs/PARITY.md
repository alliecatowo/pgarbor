# PostgreSQL 18.6 parity tracker

The goal is complete behavioral parity with PostgreSQL 18.6, plus live branching from one `.pga` file.
Every number here comes from a real run of the recorded PostgreSQL corpus (`./check`).

## Score

| When (UTC) | Revision | Corpus passing | Open | Rust tests |
|---|---|---|---|---|
| 2026-12-19 | main | 3,463 / 5,837 | 2,182 | not recorded |
| 2026-12-21 | `1aa3576c` | 3,715 / 5,837 | 1,930 | 2,863 pass, 226 skipped |
| 2026-12-21 | `fee5c649` | 4,136 / 5,837 | 1,509 | all pass (landing gate) |
| 2026-12-22 | `8537b514` | 4,393 / 5,837 | 1,252 | all pass (landing gate) |

Complete parity (100%) is not reached yet.

Another 192 cases do not run in the embedded corpus: 152 need async, protocol or restart steps or a
fresh reference recording, and 40 are quarantined as invalid. They count as not done.

## How work lands

1. Each lane works in its own worktree on `lane/<name>`.
2. A landing merges integration in, builds, then runs the whole corpus and all Rust tests.
3. It is refused if any case that passed before stops passing, if a case newly crashes or hangs, or if
   recorded cases, expected output or the harness were edited.
4. `parity/integration` goes to `main` in large pull requests.

## Corpus lanes

| Lane | Open at start | Open now | State |
|---|---|---|---|
| fts-core | 98 | 98 | building |
| fts-config | 84 | 84 | building |
| geometry | 85 | 27 | building |
| net-money-time | 130 | 19 | building |
| ranges-types | 118 | 117 | building |
| json | 88 | 7 | building |
| xml-lob-text | 112 | 70 | building |
| triggers | 130 | 130 | building |
| dml-constraints | 95 | 93 | building |
| rules-views | 88 | 41 | building |
| indexes | 133 | 87 | building |
| extensibility | 175 | 152 | building |
| stats-admin | 157 | 153 | building |
| tables | 164 | 163 | building |
| functions | 85 | 84 | building |
| security-queries | 188 | 184 | building |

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
