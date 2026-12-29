# Roadmap

The issues hold the details and the progress. This page holds the order.

## 1. Match PostgreSQL 18.7

Every recorded PostgreSQL case passes, and real applications run without changes.
Progress: [PARITY.md](PARITY.md). This comes first.

Verified at Wave 31 (`pgarbor-wave31`, atop Wave 30 `62bebe185`, PR `#443`):
- PG 18.7 regression suite (`--features regress-library`, standalone): **234 / 235** (**16** diff lines — ONLY `misc_functions:16`, the intentional single-file copy-on-write architecture boundary)
- PG 18.7 isolation suite (standalone): **130 / 130** (**0** diff lines)
- Recorded corpus (`./check`): **5,826 / 5,837** on macOS (`16.57s`; 0 regressions; 2 known macOS fp last-digit diffs, 9 unrecordable on oracle)
- Rust tests (`nextest`): **7,555 / 7,555** (11 skipped)
- Random differential fuzz vs PG 18.7 (`seed 1`, 3,000 queries / 9,000 runs): **0 real wrong rows** (`seed 1 #2974 anti` verified nondeterministic ICU `'b'` vs `'B'`)
- Bundled extensions: **52** (Wave 31 fixed `intagg` `trusted` flag parity `true -> false` + added 52-extension parity test); drop-in matrices: `supabase_dropin_matrix.py` (`wal_level=logical`) **48 / 48**, `orm_dropin_matrix.py` (`sqlalchemy` + `pgvector` + 13 MCP tools + protected-branch refusal) **13 / 13**, `driver_matrix.py` (TLSv1.3 `require`/`verify-ca`/`verify-full`) **9 / 9** (`pg_dump` skipped: not in PATH), `multi_orm_matrix.py` (Go `pgx` 7/7, `asyncpg` 6/6, `psycopg2` 6/6, Django 6.1.4 ORM 8/8) **27 / 27**, live `tests/apps/sqlx` (`sqlx 0.8.6`) **16 / 16 PASS**
- SDKs, MCP `2025-11-25`, CLI DX & migration safety: Rust `EphemeralBranch`, expanded C ABI, Node/TS (`./testing`, **5/5**), Python (`pytest11` plugin, **11/11**), Go (`pgarbortest` + `StartServer`, **6/6**), unified `plugins/pgarbor/`, MCP `2025-11-25` (13 tools w/ annotations, 3 resources, 3 templates, 4 prompts, hybrid protected-branch guard + auto-snapshot undo + `--audit-log`, `--setup`), wire-routed `database@branch` & `-c pgarbor.branch=NAME`, control-socket `branch for-git`, colorized `status`/`branch`/`doctor`, `shell \branch`, `open`, `migrate check`, `diff-sql`, `plan-diff`, 58 `man` pages w/ `.SH EXAMPLES`
- Live `SIGKILL` (`kill -9`) crash-recovery torture (`tests/apps/crash_torture.py`, `fsync=on, synchronous_commit=on, max_prepared_transactions=16`): **5 / 5 rounds PASS**, **1,395** committed txns verified (**0 lost**), **555** must-not-exist rows absent (**0 ghosts**), `doctor` exit code **`0`** every round, cold startup **`40.94 ms`**, idle RSS **`11,952 KB`**
- Security hardening (`pgcrypto` CR-1..CR-4 constant-time PKCS#1 v1.5 unpadding + unified error, constant-width Montgomery exponents, blinded RSA/ElGamal decrypt, volatile+`SeqCst` zeroization), live atomic `pg_hba.conf` reload APIs, deterministic `MemVfs` torn-superblock recovery tests
- Audits: [Security & crash audit](audits/2026-12-security-crash-audit.md) · [Distribution & lightweight audit](audits/2026-12-distribution-lightweight-audit.md) · [Multi-agent DX roadmap](audits/2026-12-multi-agent-dx-roadmap.md) · [Publishing guide](PUBLISHING.md)

## 2. Stretch goal: run existing PostgreSQL extensions

Load extensions that were compiled for PostgreSQL 18, such as pgvector and PostGIS, without rebuilding
them: [#136](https://github.com/alliecatowo/pgarbor/issues/136). It starts as soon as parity is reached.

## 3. Beyond PostgreSQL

- Features only a branching, single-file database can have:
  [#137](https://github.com/alliecatowo/pgarbor/issues/137)
- Speed, proven with public benchmarks: [#138](https://github.com/alliecatowo/pgarbor/issues/138)
  - Wave 31 (`pgarbor-wave31`, Apple M5 Pro, 3-run median) `scripts/bench_vs_pg.py` (PGArbor `fsync=off, synchronous_commit=off, full_page_writes=on` vs PG 18.7 `fsync=off, synchronous_commit=off, full_page_writes=off`): **9 / 11 head-to-head wins** (`delete_200k` **1.205 vs 25.782 ms / 21.39× faster**, `agg_100k` **1.248 vs 3.194 ms / 2.56× faster**, `add_pk_100k` **5.071 vs 9.844 ms / 1.94× faster**, `point_lookup_1c_prepared` **21,120.0 vs 12,158.7 qps / 1.74× faster**, `serial_insert_5k_multi_val` **1.608 vs 2.419 ms / 1.50× faster**, `point_lookup_8c_prepared` **54,071.7 vs 36,229.8 qps / 1.49× faster**, `max_id` **0.0466 vs 0.0656 ms / 1.41× faster**, `order_desc_limit1` **0.0777 vs 0.0934 ms / 1.20× faster**, `hash_join_agg_20kx40k` **9.893 vs 10.211 ms / 1.03× faster**; `bulk_insert_50k_multi_val` 26.414 vs 24.506 ms / 1.08× slower, `point_lookup_1c_simple` 13,098.0 vs 15,412.2 qps / 1.18× slower). PGArbor-only: `branch_create` **0.1764 ms**, `init_and_ready` **40.934 ms**, `pgvector_hnsw_build_and_search` **107.31 ms** (Wave 30: **91.088 ms**, down from 269.52 ms).
  - Durable group commit (`fsync=on, synchronous_commit=on, full_page_writes=on`): **247.7 -> 1,965.2 tps (7.93× scaling)** (note: PG 18.7 container ran `fsync=off, synchronous_commit=off, full_page_writes=off` — NOT apples-to-apples for durable TPS).
  - Wave 30 (`62bebe185`, PR `#443`): stripped release binary **69.60 MB** vs 88.49 MB (-21.4%; Wave 31: **70.32 MB**), `init_and_ready` **38.947 ms**, `pgvector` HNSW pure build **66.06 ms** (3.93× faster than Wave 28's 259.62 ms).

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
