# Roadmap

The issues hold the details and the progress. This page holds the order.

## 1. Match PostgreSQL 18.7

Every recorded PostgreSQL case passes, and real applications run without changes.
Progress: [PARITY.md](PARITY.md). This comes first.

Verified at Wave 29 (`dd27bf71c`, PR `#434`):
- PG 18.7 regression suite (`--features regress-library`, standalone): **234 / 235** (**16** diff lines — ONLY `misc_functions:16`, the intentional single-file copy-on-write architecture boundary)
- PG 18.7 isolation suite (standalone): **130 / 130** (**0** diff lines)
- Recorded corpus (`./check`): **5,826 / 5,837** on macOS (`11.9s`; 0 regressions; 2 known macOS fp last-digit diffs, 9 unrecordable on oracle)
- Rust tests (`nextest --profile ci`): **7,506 / 7,506** (`56.8s`)
- Random differential fuzz vs PG 18.7: **3,000 queries / 0 new wrong rows** (`seed 99007 #35` verified as nondeterministic ICU `'B'` vs `'b'` spelling with identical counts)
- Bundled extensions: **52** (+`pg_surgery 1.0`, `pageinspect 1.12`, `pg_walinspect 1.1`, `pg_logicalinspect 1.0`); drop-in matrices: `supabase_dropin_matrix.py` (`wal_level=logical`) **48 / 48**, `orm_dropin_matrix.py` (`sqlalchemy` + `pgvector`) **13 / 13** (incl. 9/9 MCP tools), `driver_matrix.py` (TLSv1.3 `require`/`verify-ca`/`verify-full` + bidirectional `pg_dump`) **10 / 10 ALL PASS**, live `tests/apps/sqlx` (`sqlx 0.8.6`) **16 / 16 PASS**
- Live `SIGKILL` (`kill -9`) crash-recovery torture (`tests/apps/crash_torture.py`, `fsync=on, synchronous_commit=on, max_prepared_transactions=16`): **5 / 5 rounds PASS**, **1,136** committed txns verified (**0 lost**), **512** must-not-exist rows absent (**0 ghosts**), **2** in-doubt 2PC txns recovered & rolled back cleanly, `doctor` exit code **`0`** every round, secondary branch isolation intact, HNSW **`recall@5 = 1.0000`** (distance-exact) after every crash
- Wave 29 `#215` fixes & speedups: hash partition modulus limit (`XX000`), constant `ROW(...)` partition bound folding, BRIN `EXPLAIN ANALYZE` `found_rows` accuracy, ASCII `SourceMap` fast path, plain `VALUES` collation skip, zero-alloc `next_into` for `Filter`/`Project`/`HashJoin`
- Hygiene: **0** non-test `#[allow(dead_code)]` across `crates/*/src/`
- Audits (Wave 29 baseline): [Security & crash audit](audits/2026-12-security-crash-audit.md) · [Distribution & lightweight audit](audits/2026-12-distribution-lightweight-audit.md) · [Multi-agent DX roadmap](audits/2026-12-multi-agent-dx-roadmap.md)

## 2. Stretch goal: run existing PostgreSQL extensions

Load extensions that were compiled for PostgreSQL 18, such as pgvector and PostGIS, without rebuilding
them: [#136](https://github.com/alliecatowo/pgarbor/issues/136). It starts as soon as parity is reached.

## 3. Beyond PostgreSQL

- Features only a branching, single-file database can have:
  [#137](https://github.com/alliecatowo/pgarbor/issues/137)
- Speed, proven with public benchmarks: [#138](https://github.com/alliecatowo/pgarbor/issues/138)
  - Wave 29 (`dd27bf71c`, PR `#434`) `scripts/bench_vs_pg.py` (`fsync=off, synchronous_commit=off` parity vs PG 18.7): **9 / 11 head-to-head wins** (`hash_join_agg_20kx40k` **9.680 vs 10.186 ms / 1.05× faster!**, `serial_insert_5k_multi_val` **1.741 vs 2.440 ms / 1.40× faster!**, `delete_200k` **1.297 vs 27.309 ms / 21.05× faster**, `agg_100k` **1.307 vs 3.064 ms / 2.34× faster**, `add_pk_100k` **5.271 vs 10.207 ms / 1.94× faster**, `point_lookup_8c_prepared` **47,996.5 vs 32,783.2 qps / 1.46× faster**, `max_id` **0.0498 vs 0.0693 ms / 1.39× faster**, `order_desc_limit1` **0.0838 vs 0.1028 ms / 1.23× faster**, `point_lookup_1c_prepared` **16,807.8 vs 13,731.1 qps / 1.22× faster**; `point_lookup_1c_simple` 11,064.6 vs 12,822.9 qps / 1.16× slower, `bulk_insert_50k_multi_val` 29.016 vs 24.941 ms / 1.16× slower). PGArbor-only: `branch_create` **0.1699 ms**, `init_and_ready` **40.966 ms**.
  - Durable group commit (`fsync=on, synchronous_commit=on`): **245.7 -> 1,950.4 tps (7.94× scaling)**.
  - Wave 28 (`5c05530ec`, PR `#427`) baseline: 9 / 11 clear wins, 1 noise tie, 1 close gap; durable group commit **246.9 -> 1,968.8 tps (7.97× scaling)**.

## 4. Tools around it

- SDKs for every major language: [#139](https://github.com/alliecatowo/pgarbor/issues/139)
- Plugins for frameworks, test runners and developer tools:
  [#140](https://github.com/alliecatowo/pgarbor/issues/140)
- IDE extensions: [#141](https://github.com/alliecatowo/pgarbor/issues/141)
- A web dashboard for databases and branches: [#142](https://github.com/alliecatowo/pgarbor/issues/142)
- A new website and documentation: [#143](https://github.com/alliecatowo/pgarbor/issues/143)

[#144](https://github.com/alliecatowo/pgarbor/issues/144) tracks everything after parity.

## Hosted development environments

[Hosted service proposal and commit plan](HOSTED.md) explores managed preview branches for teams. The [local prototype](../cloud/) rehearses quotas and export. The [commercial roadmap](COMMERCIAL.md) tracks costs, proposed subscriptions and launch blockers. See [licensing](../LICENSING.md) for source availability.

### Agent tools

[Local plugins](../plugins/pgarbor/) support Codex and Claude Code. [Issue #240](https://github.com/alliecatowo/pgarbor/issues/240) tracks an interactive ChatGPT app with scoped access, branch exploration, SQL results and review flows.

### Platform engineering

[Competitive inventory and trust gates](PLATFORM.md) · [Run the private app](../cloud/) · [Coordinate multiple GitHub PRs](../cloud/README.md#resolve-github-revisions)
