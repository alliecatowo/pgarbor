# Roadmap

The issues hold the details and the progress. This page holds the order.

## 1. Match PostgreSQL 18.7

Every recorded PostgreSQL case passes, and real applications run without changes.
Progress: [PARITY.md](PARITY.md). This comes first.

Verified at Wave 28 (`5c05530ec`, PR `#427`):
- PG 18.7 regression suite (`--features regress-library`, standalone): **234 / 235** (**16** diff lines — ONLY `misc_functions:16`, the intentional single-file copy-on-write architecture boundary)
- PG 18.7 isolation suite (standalone): **130 / 130** (**0** diff lines)
- Recorded corpus (`./check`): **5,826 / 5,837** on macOS (0 regressions; 2 known macOS fp last-digit diffs, 9 unrecordable on oracle)
- Rust tests (`nextest --profile ci`): **7,494 / 7,494** (11 skipped, `49.4s`)
- Random differential fuzz vs PG 18.7: **3,000 queries / 9,000 runs, 0 wrong rows** (`7.5s`; `seed 99007 #35` verified as nondeterministic ICU `'B'` vs `'b'` spelling with identical counts)
- Bundled extensions: **48**; drop-in matrices: `supabase_dropin_matrix.py` (`wal_level=logical`) **48 / 48**, `orm_dropin_matrix.py` (`sqlalchemy` + `pgvector`) **13 / 13** (incl. 9/9 MCP tools), `driver_matrix.py` (TLSv1.3 `require`/`verify-ca`/`verify-full` + bidirectional `pg_dump`) **10 / 10 ALL PASS**, live `tests/apps/sqlx` (`sqlx 0.8.6`) **16 / 16 PASS**
- 6 `#215` fixes: O(dirty) IOS visibility (`107 -> 10` buffers / `1.720 -> 0.097 ms`), `HashMemory::new` bucket cap, selective method IOS narrowing, `dump.rs` ACL ordering before expression indexes, `shell`/`sql_script` `standard_conforming_strings=off`, `session.rs` advisory locks released before temp-table drop
- Hygiene: **0** non-test `#[allow(dead_code)]` across `crates/*/src/`

## 2. Stretch goal: run existing PostgreSQL extensions

Load extensions that were compiled for PostgreSQL 18, such as pgvector and PostGIS, without rebuilding
them: [#136](https://github.com/alliecatowo/pgarbor/issues/136). It starts as soon as parity is reached.

## 3. Beyond PostgreSQL

- Features only a branching, single-file database can have:
  [#137](https://github.com/alliecatowo/pgarbor/issues/137)
- Speed, proven with public benchmarks: [#138](https://github.com/alliecatowo/pgarbor/issues/138)
  - Wave 28 (`5c05530ec`, PR `#427`) `scripts/bench_vs_pg.py` (3-run median, `--workers-mode processes`; PGArbor `fsync=off, synchronous_commit=off, full_page_writes=on` vs PG 18.7 `fsync=off, synchronous_commit=off, full_page_writes=off`): **9 / 11 clear wins, 1 noise tie (`hash_join_agg_20kx40k`: 11.216 vs 11.004 ms, 1.02×), 1 close gap (`bulk_insert_50k_multi_val`: 27.853 vs 26.355 ms, 1.06×, `-10.82 ms` / `-28.0%` from Wave 27's 38.676 ms!)**. PGArbor-only: `branch_create` **0.1656 ms**, `init_and_ready` **42.264 ms**, `pgvector_hnsw_build_and_search` **269.52 ms**.
  - Durable group commit (`scripts/bench_vs_pg.py --durable`, 2-run median, `fsync=on, synchronous_commit=on, full_page_writes=on`): **246.9 tps (1c) -> 1,968.8 tps (8c)** (**7.97× scaling**).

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
