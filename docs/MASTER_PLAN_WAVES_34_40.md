# PGArbor Master Plan (Waves 34–40)

**Baseline:** `origin/main` @ `4e8c1225f` (Wave 33, PR `#454`, 2026-12-28)
**Goal:** Ship every drop-in compliance check, unfair-speed frontier, PGArbor-native "Git for Databases" feature, AI/multi-agent superpower, enterprise ops capability, deep engine refactor, SDK/IDE/LSP deliverable, public release, and close **all 31 open GitHub issues** by actually finishing them.

> **Benchmark durability disclosure:** Unless explicitly noted otherwise, head-to-head numbers vs PostgreSQL 18.7 use: PGArbor default (`fsync=off, synchronous_commit=off, full_page_writes=on`), PGArbor durable (`fsync=on, synchronous_commit=on, full_page_writes=on`), and PG 18.7 container (`fsync=off, synchronous_commit=off, full_page_writes=off`). Durable TPS comparisons against non-fsync PG 18.7 are NOT apples-to-apples.

---

## 1. Verified Baseline (`4e8c1225f` / `pgarbor-wave33`, Apple M5 Pro arm64)

| Area | Verified Result |
| --- | --- |
| PG 18.7 `isolation` | **130 / 130 PASS** (`0` diff lines) |
| PG 18.7 `regress` | **234 / 235 PASS** (`misc_functions` only: single-file `pg_ls_waldir`/`pg_ls_dir` boundary) |
| `./check` recorded cases | **5,826 / 5,837 PASS** (`12.51 s`, 9 oracle-unrecordable `INVALID_CASE`, 2 macOS float last-digit diffs, 0 regressions) |
| 3,000-query differential fuzz | **0 real wrong rows** |
| Bundled extensions | **52** PG 18.7 extensions (incl. `pgvector 0.8.0` w/ `halfvec`/`sparsevec` + `ivfflat.iterative_scan`, `pgcrypto` w/ CR-1..CR-4 constant-time hardening & **0 `unimplemented` sites**) |
| App & driver matrices | Supabase **48/48**, ORM (SQLAlchemy 2 + `pgvector` + 13 MCP tools) **13/13**, Multi-ORM **27/27** (`pgx v5.13.0` 7/7, `asyncpg 0.32.0` 6/6, `psycopg2 2.9.13` 6/6, `Django 6.1.4` 8/8), `sqlx 0.8.6` **16/16** |
| Crash recovery (`kill -9`) | **5 / 5** rounds PASS (`1,292` committed / `0` lost, `521` rolled-back / `0` ghosts, `doctor` rc=0) |
| Live `Dockerfile.postgres-dropin` E2E | **PASS** (`51.7 ms` cold start, `45.2 ms` restart, `7.117 MiB` container mem, `44.48 MiB` RSS, `uid=999`) |
| Head-to-head benchmarks (Wave 32) | **11 / 11 wins** vs PG 18.7 (`delete_200k` 21.34×, `agg_100k` 2.22×, `add_pk_100k` 2.00×, `point_lookup` 1.51×, `serial_insert_5k` 1.50×, `max_id` 1.28×, `order_desc_limit1` 1.18×, `bulk_insert_50k` 1.17×, `point_lookup_simple` 1.08×, `hash_join_agg` 1.05×; durable group commit `244.5 → 1,766.9 tps` / `7.23×`) |
| Footprint | **68 MB** stripped native binary, **`8.44 MiB`** brotli WASM (`11.18 MiB` gzip) |
| Security & extensibility | End-to-end per-page encryption at rest (`--key-env`/`--key-file`/`init --encrypt`, fail-closed recovery, encrypted `compact`), live `pg_reload_conf()` HBA reload, RFC 003 M2 pure-C11 `tools/pgarbor-pg-host` (**16/16** `ext_host` tests) |
| Workspace & publishing | `nextest --locked --workspace` PASS, `pgarbor-types --no-default-features` PASS, `pgarbor-wasm` PASS, `clippy` PASS, `check_publish_readiness.py` 0 errors |

---

## 2. Complete 31-Issue Disposition Table

### A. 12 Already-Implemented Issues (Verify & Close With Evidence in Wave 34)

| Issue | Title | Target Wave | Basis for Verification |
| --- | --- | --- | --- |
| `#42` | Match PG18 row estimates in extended statistics dependency case | Wave 34 (verify & close) | Re-verify `cmd-create-statistics.planner-row-estimate-dependencies` in `./check` |
| `#78` | Profile 20,000-row B-tree delete, VACUUM and reinsert replay | Wave 34 (verify & close) | Re-verify `btree-index.delete-vacuum-reinsert` timing under `./check` |
| `#134` | Make `PgError` small and turn clippy's `result_large_err` back on | Wave 34 (verify & close) | `PgError(Box<PgErrorInner>)` is 8 bytes (`size_of::<usize>()`); `result_large_err` no longer suppressed in `Cargo.toml` |
| `#151` | Event triggers: `sql_drop` does not fire for every kind of drop | Wave 34 (verify & close) | Live probe on `pgarbor-wave33` confirmed `DROP POLICY`, `DROP RULE`, `DROP TRIGGER`, `ALTER TABLE ... DROP DEFAULT` all fire `sql_drop` |
| `#188` | Run PostgreSQL's own regression and isolation suites, and pass them | Wave 34 (verify & close) | `isolation` **130/130**, `regress` **234/235** (`misc_functions` single-file boundary only) |
| `#210` | Row addresses (`ctid`) should follow PostgreSQL's page fill | Wave 34 (verify & close) | Live probe on `pgarbor-wave33` returned `131` (exact PG 18.7 match) |
| `#218` | Follow PostgreSQL 18.7 instead of 18.6 | Wave 34 (verify & close) | Engine, oracle, and suites all target PG 18.7 |
| `#232` | Support every extension that ships with PostgreSQL (`pgcrypto`, `uuid-ossp`, ...) | Wave 34 (verify & close) | 52 bundled PG 18.7 extensions live-verified; `pgcrypto` now has **0 `unimplemented`** sites |
| `#234` | VACUUM frees no space while any snapshot is open | Wave 34 (verify & close) | Row-horizon vacuum shipped & verified (`isolation` 130/130 + stress tests) |
| `#235` | Support encrypted connections (TLS) | Wave 34 (verify & close) | `rustls 0.23.49` TLSv1.2/1.3, mTLS, CRL, `SCRAM-SHA-256-PLUS`, `hostssl`/`hostnossl`/`cert`, live `pg_reload_conf()` HBA reload |
| `#237` | Choose the same plans as PostgreSQL (parallel, partitionwise, join paths) | Wave 34 (verify & close) | Verify remaining plan diffs; close once `regress` 234/235 & `optimizer/` status documented (or track residual cosmetic diffs separately) |
| `#238` | Keep memory within `work_mem`: sorts, aggregates, windows spill to disk | Wave 34 (verify & close) | Verify `HashJoin`, external sort, `HashAgg`, and `WindowAgg` temp spill implementations + unit tests |

### B. 19 Remaining Open Issues Mapped Across Waves 34–40

| Issue | Title | Wave | Deliverable |
| --- | --- | --- | --- |
| `#160` | Smaller PG differences from parity merge review | **Wave 34** | Fix all 10 remaining reported items (13 confirmed already pass on `pgarbor-wave33`) and close |
| `#186` | `CREATE INDEX CONCURRENTLY` blocks writers | **Wave 34** | True 2-phase non-blocking `ShareUpdateExclusive` CIC + `REINDEX CONCURRENTLY` and close |
| `#146` | Polish CLI and shell | **Wave 34** | `crates.io` `dashboard/` fix, `git-hook`, `guard`, `advisor`, `doctor --fix` (close after Wave 34/35 shell polish check) |
| `#191` | Branch from any point in time | **Wave 35** | Always-on 24h/1 GB history index, `rewind --to`, `branch create --at`, online hole-punch GC |
| `#137` | Build the features only PGArbor can have | **Wave 35** | 3-way `branch merge`, `bisect`, `record`/`replay`, `schema apply`, `shadow`, AI agent-trace & branchable memory |
| `#140` | Plugins for frameworks, test runners & dev tools | **Wave 35** | Python `pgarbor://` DB-API/SQLAlchemy dialect, Prisma/Drizzle embedded adapters, official Testcontainers module |
| `#189` | Drop-in checks: container, drivers, frameworks, tools | **Wave 36** | Live E2E: PgBouncer, Prisma/Drizzle/Alembic migrations, JDBC/Flyway, Rails, Npgsql, PostgREST, DBeaver, `pg_dumpall`, Testcontainers |
| `#187` | Drop-in replacement umbrella | **Wave 36** | Close once `#189` + `#190` key items pass live |
| `#190` | Replication, standby, PITR & 2PC | **Wave 36** | External TCP `CREATE SUBSCRIPTION` mirror of live PG 18.7, continuous S3/R2/GCS page streaming (`pgarbor replicate`), HTTP `Range` reader |
| `#138` | Make PGArbor fast + public benchmarks | **Wave 34 + 37** | SIMD `pgvector` (W34); durable micro-WAL, vectorized batch executor, binary Space-1 catalog + compiled `StoredExpr`, PQ/disk HNSW, CI perf gate (W37) |
| `#142` | Web dashboard (`pgarbor studio`) | **Wave 38** | Visual branch/time-travel DAG, table data editor, `EXPLAIN ANALYZE` flamegraph, `pgvector` explorer, slow-query profiler |
| `#236` | Replace SQL parser with PG 18 grammar parser | **Wave 39** | True PG 18 `scan.l`/`gram.y` parser replacing `sqlparser 0.63` + 11.5k LOC shims |
| `#136` | Full binary compatibility with PG extensions | **Wave 39** | RFC 003 M3: opt-in SQL `CREATE FUNCTION ... LANGUAGE c` / `LOAD` via `pgarbor-pg-host` + expanded PG 18 ABI shim |
| `#196` | Bridge to PG file format (`pg_basebackup`, WAL tools) | **Wave 39** | `pg_basebackup`-compatible tar/logical export & bridge CLI |
| `#139` | Publish SDKs for every major language | **Wave 34 + 40** | Persistent wire Go SDK + `database/sql` driver (W34); Java/Kotlin, C#/.NET, Ruby, PHP, Swift, Deno/Bun, Browser WASM npm (W40) |
| `#141` | IDE extensions: VS Code, JetBrains, others | **Wave 40** | `pgarbor lsp` SQL Language Server (real parser + live catalog) + VS Code Marketplace/Open VSX + JetBrains + Neovim/Zed |
| `#143` | Rebuild website & documentation | **Wave 40** | Home page w/ live numbers, interactive WASM playground, full docs, auto-generated compatibility & benchmark pages |
| `#240` | ChatGPT app & extension for workspaces | **Wave 40** | Authenticated hosted MCP service + org/project/branch workspace UI + confirmation dialogs |
| `#144` | Roadmap after PostgreSQL parity (umbrella) | **Wave 40** | Close after Waves 34–40 + public release cut |

---

## 3. Wave-by-Wave Execution Plan

### Wave 34 — Issue Closure Sprint, Non-Blocking `CONCURRENTLY`, SIMD `pgvector`, Persistent Go SDK & CLI DX
- **Lane 1 (`wave-34-issue160`)**: Inspect & fix remaining 9 `#160` items (`history.rs`, `parser_sqljson.rs`, `range/io.rs`, `tslex/thesaurus.rs`, `tuple.rs`, `scripts/app-fixtures.sh`, `.github/workflows/gate.yml`) with targeted tests.
- **Lane 2 (`wave-34-cic-nonblocking`)**: Fix `#160` deferred unique recheck (`index_maint.rs`) + implement `#186` true non-blocking 2-phase `CREATE INDEX CONCURRENTLY` & `REINDEX CONCURRENTLY` (`ShareUpdateExclusive`, `indisvalid=false`/`indisready=true` -> concurrent build -> validation pass).
- **Lane 3 (`wave-34-simd-vector`)**: Zero-dep `aarch64` NEON & `x86_64` AVX2+FMA SIMD kernels in `vector.rs` (`dense_l2_squared`, `dense_dot`, `dense_cosine_distance`, `dense_l1`, `bit_hamming`/`bit_jaccard`, preserving exact `f64` precision), HNSW hot-loop cleanup, and `scripts/bench_vector_scale.py` (10k/100k scale + recall@10).
- **Lane 4 (`wave-34-go-sdk`)**: Zero-dep stdlib PostgreSQL v3 wire client (`wire_conn.go`), persistent `Conn`/`Tx` session API on `DB` (eliminating subprocess-per-query!), and standard `database/sql` driver `"pgarbor"` (`driver.go`).
- **Lane 5 (`wave-34-cli-dx-cratesio`)**: Move `dashboard/` assets into `crates/pgarbor-cli/assets/dashboard/` (unblocking `crates.io` `cargo package`!), add `pgarbor git-hook`, `pgarbor guard` (AI SQL firewall), `pgarbor advisor`, and `pgarbor doctor --fix`.
- **Lane 6 (`wave-34-plan-and-issues`)**: Commit this Master Plan to `docs/MASTER_PLAN_WAVES_34_40.md` and compile verification evidence for all 12 already-implemented GitHub issues.
- **Post-merge**: Close all 14 verified issues (`#42`, `#78`, `#134`, `#151`, `#160`, `#186`, `#188`, `#210`, `#218`, `#232`, `#234`, `#235`, `#237`, `#238`) with commit & live test evidence.

### Wave 35 — Zero-Prep Time-Travel, Git-for-DB, AI Agent Superpowers & Framework Plugins (`#191`, `#137`, `#140`)
- Always-on 24h / 1 GB rolling commit-history index (`contracts/amendments/`), `pgarbor rewind --to <time|lsn>`, `pgarbor branch create --at <time>`, SQL `pgarbor_table_at(...)` time-travel queries, and online background hole-punching GC (`F_PUNCHHOLE` / `fallocate`).
- 3-way `pgarbor branch merge <src> --into <dst>` with dry-run & conflict reporting + cherry-pick.
- `pgarbor bisect` (automated invariant/plan regression search across commit history).
- `pgarbor record` / `pgarbor replay` (1-file redacted time-capsule bug repro).
- `pgarbor schema apply schema.sql` (declarative desired-state DDL on CoW fork with safety gate).
- `pgarbor shadow` (traffic replay onto disposable CoW branch with plan/row diff report).
- AI & multi-agent superpowers: speculative tool-call branch overlay + `pgarbor diff --format agent-trace`, branchable agent memory/context schema primitives, enhanced hybrid BM25 + RRF + Matryoshka/quantized vector search SQL helpers.
- Ecosystem plugins (`#140`): Python `pgarbor://` DB-API 2.0 + SQLAlchemy dialect, Prisma/Drizzle embedded driver adapters, official Testcontainers module wrapper (~50 ms startup).

### Wave 36 — Bulletproof Drop-In Ecosystem Proof & External Live Mirroring (`#189`, `#187`, `#190`)
- Live E2E drop-in suites against real upstream servers/tools: **PgBouncer** (transaction pooling), **Prisma** (`migrate deploy`/`db pull`), **Drizzle** (`kit push`), **Alembic**, **JDBC/Flyway**, **Rails ActiveRecord**, **Npgsql**, **PostgREST**, **DBeaver/pgAdmin** catalog introspection queries, **`pg_dumpall`**, and **Testcontainers**.
- External TCP **`CREATE SUBSCRIPTION`** (`SQL-SUBSCRIPTION-CONNECT`): live-mirror an existing PG 18.7 publisher (RDS/Aurora/Neon/Supabase/Cloud SQL compatible) via `pgoutput` into an encrypted `.pga` file for instant local branching.
- Litestream-style **continuous S3 / R2 / GCS / object-store page streaming** (`pgarbor replicate s3://...`) + delta OCI seed registry `pgarbor push`/`pull`.
- Serverless zero-compute **HTTP `Range` VFS reader** querying immutable CoW B+tree pages directly from static object storage/CDN.

### Wave 37 — Unfair Speed Frontiers (`#138`)
- Optional **durable micro-WAL / adaptive commit-log**: sequential 1-`fdatasync` durable OLTP commit log checkpointing into CoW trees (targeting 5–10× lower write amp and 3–5× higher durable single-client TPS, `kill -9` verified!).
- **Vectorized batch executor**: 64–256 tuple columnar/batched pull path for `SeqScan` -> `Filter` -> `HashAgg` / `HashJoin`.
- **Compact binary Space-1 catalog (`FORMAT_V3`)** + lazy relation loading (<10 ms cold open on 5,000-table schemas) and cached compiled `StoredExpr` IR (eliminating runtime re-parsing of CHECKs/defaults/views/RLS).
- Disk/PQ-quantized `pgvector` HNSW benchmarked at 100k–1M vectors.
- Automated CI benchmark regression gate + published benchmark report with full durability disclosures.

### Wave 38 — Enterprise Production Ops, Lakehouse, Local-First Sync & Rich `pgarbor studio` (`#142`)
- Zero-ETL **Parquet / Arrow / CSV / JSONL** direct SQL scans & `COPY ... TO/FROM 'file.parquet'`.
- Built-in **transaction connection pooler** (`pgarbor serve --pool-mode transaction`) + per-branch disk-delta quotas & idle auto-sleep/TTL.
- **Online key rotation (`pgarbor key rotate`)** + KMS/Keychain envelope encryption interface.
- **Live TLS cert/CRL hot-reload on `SIGHUP`**, `pg_ident.conf` role maps, HBA quoted/role-group/regex/`include` (`WIRE-18`), **OIDC/JWT wire authentication**, hash-chained tamper-evident audit log (`pgAudit`-style), dynamic per-role/per-branch PII masking, and built-in **Prometheus `/metrics` + OpenTelemetry traces**.
- **Multi-tab SharedWorker / WebLocks WASM** + `<pgarbor-sql>` web component + offline-first bidirectional delta sync (browser/desktop/mobile <-> cloud).
- Upgraded **`pgarbor studio`** (`#142`): visual branch/time-travel DAG, table data editor, `EXPLAIN ANALYZE` flamegraph, `pgvector` neighbor explorer, and live `pg_stat_statements` slow-query inspector.

### Wave 39 — Deep Engine Architecture & Stretch Goals (`#236`, `#136`, `#196`)
- Real **PostgreSQL 18 grammar parser (`#236`)** replacing `sqlparser 0.63` + 11.5k LOC token shims & NUL sentinels.
- Retire legacy `pgarbor-plan` fallbacks (~8–11k LOC deleted) and remove `PlanNode.props` smuggling.
- Split `pgarbor-sql` into `pgarbor-parse` + `pgarbor-bind` for faster incremental builds; consolidate `frostem`/`rust-stemmers` + optional Cargo feature profiles for slim native/WASM builds.
- Roll up **532** `contracts/amendments/*.md` files into consolidated `contracts/v2/crates/*.md` + archive.
- **RFC 003 Milestone 3 (`#136`)**: wire `pgarbor-pg-host` behind explicit server opt-in flag into SQL `CREATE FUNCTION ... LANGUAGE c` & `LOAD`, plus expanded PG 18 ABI shim (`varlena`, `palloc`, `elog`/`PG_TRY`, `SPI`, `IndexAmRoutine`).
- **PG file-format bridge (`#196`)**: `pg_basebackup`-compatible tar/logical export & bridge CLI.

### Wave 40 — Multi-Language SDKs, LSP/IDE Plugins, Site/Docs, ChatGPT Workspace & Public Release (`#139`, `#141`, `#143`, `#144`, `#240`)
- Finish remaining language SDKs (`#139`): Java/Kotlin, C#/.NET, Ruby, PHP, Swift, Deno/Bun, and Browser WASM npm package.
- Build **`pgarbor lsp`** SQL Language Server (real parser + live catalog completions/diagnostics) powering VS Code/Cursor/Windsurf (Marketplace/Open VSX), JetBrains, Neovim, and Zed (`#141`).
- Rebuild website & docs (`#143`): home page w/ real numbers, interactive WASM playground, tutorials, auto-generated compatibility & benchmark pages.
- Hosted authenticated MCP / **ChatGPT workspace (`#240`)**.
- Cut & verify signed public release (`v0.1.0-pre-alpha.6` / `v0.1.0`) to GitHub Releases + GHCR + GitHub Packages + Homebrew tap + OIDC-enabled PyPI/npm/crates.io.
- Close `#144` umbrella with full evidence checklist.

---

## 4. Non-Negotiable Rules Across Every Wave

1. **PostgreSQL 18.7 is the truth** — never edit `tests/expected/**`, `tests/cases/**`, or `harness/**` to force a pass.
2. **No silent deviations** — unsupported features return `PgError::unimplemented("FEATURE-ID", ...)` (`0A000`); no `todo!`, `panic!`, or `unwrap()` on user/wire/file data.
3. **Sync engine crates** — no async runtime; respect `ARCHITECTURE §1` dependency direction; `pgarbor-wasm` compiles cleanly every wave.
4. **Contract amendments** — record format/API changes in `contracts/amendments/*.md` (until rolled up in Wave 39).
5. **Clean git & builds** — signed commits (`git commit -S`) ending with `Co-Authored-By: PGArbor Agent <agent@pgarbor.local>`, zero whitespace errors (`git diff --check origin/main`), never run `cargo fmt`, preserve `parity-int/target`.
6. **Honest verification** — every benchmark states exact durability flags; every closed issue cites a merged commit/PR and live test output.
