# Roadmap

The issues hold the details and the progress. This page holds the order.

## 1. Match PostgreSQL 18.7

Every recorded PostgreSQL case passes, and real applications run without changes.
Progress: [PARITY.md](PARITY.md). This comes first.

Verified at Wave 27 (`d68868ece`, PR `#423`):
- PG 18.7 regression suite (`--features regress-library`): **234 / 235** (**16** diff lines — ONLY `misc_functions:16`, the intentional single-file copy-on-write architecture boundary)
- PG 18.7 isolation suite: **130 / 130** (**0** diff lines)
- Recorded corpus (`./check`): **5,826 / 5,837** on macOS (0 regressions; 2 macOS fp last-digit diffs, 9 unrecordable on oracle)
- Rust tests (`nextest`): **7,481 / 7,481** (`49.1s`)
- Random differential fuzz vs PG 18.7: **3,000 queries / 0 wrong rows** (`7.7s`)
- Bundled extensions: **48**; drop-in matrices: `supabase` **48/48**, `orm` **13/13** (incl. 9-tool `pgarbor mcp`), `driver_matrix.py` **PASS**
- Hygiene: **0** non-test `#[allow(dead_code)]` across `crates/*/src/`

## 2. Stretch goal: run existing PostgreSQL extensions

Load extensions that were compiled for PostgreSQL 18, such as pgvector and PostGIS, without rebuilding
them: [#136](https://github.com/alliecatowo/pgarbor/issues/136). It starts as soon as parity is reached.

## 3. Beyond PostgreSQL

- Features only a branching, single-file database can have:
  [#137](https://github.com/alliecatowo/pgarbor/issues/137)
- Speed, proven with public benchmarks: [#138](https://github.com/alliecatowo/pgarbor/issues/138)
  - Wave 27 (`d68868ece`, PR `#423`) `scripts/bench_vs_pg.py` (3-run median, `--pgarbor-fsync auto --workers-mode processes`; PGArbor `fsync=off, synchronous_commit=off, full_page_writes=on` vs PG 18.7 `fsync=off, synchronous_commit=off, full_page_writes=off`): **10 / 11 wins** (sole remaining gap: `bulk_insert_50k_multi_val` **38.676** vs 27.813 ms, **1.39× slower**). PGArbor-only: `branch_create` **0.1703 ms**, `init_and_ready` **38.771 ms**, `pgvector_hnsw_build_and_search` **251.62 ms**.
  - Durable group commit (`fsync=on, synchronous_commit=on`, reproducible with `scripts/bench_vs_pg.py --durable`): **246.7 tps (1c) -> 1,776.7 tps (8c)** (**7.2× scaling**).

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
