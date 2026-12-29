# PGArbor Complete Roadmap

**Baseline:** `origin/main` @ `4e8c1225f` (Wave 33, PR `#454`, 2026-12-28)
**Execution companion:** [`MASTER_PLAN_WAVES_34_40.md`](MASTER_PLAN_WAVES_34_40.md)
**Purpose:** Exhaustive single source of truth for **every** item from the deep audit, the unconstrained feature brainstorm, and **all 31 open GitHub issues** — tracked with individual checkboxes, concrete acceptance criteria, current status, and wave tags.

> **Benchmark durability disclosure:** All head-to-head benchmarks against PostgreSQL 18.7 use: PGArbor default (`fsync=off, synchronous_commit=off, full_page_writes=on`), PGArbor durable (`fsync=on, synchronous_commit=on, full_page_writes=on`), and PG 18.7 container (`fsync=off, synchronous_commit=off, full_page_writes=off`). Durable TPS vs non-fsync PG 18.7 is NOT apples-to-apples.

---

## Pillar 1 — Bulletproof Drop-In PostgreSQL 18.7 Compliance (`#187`, `#188`, `#189`, `#160`, `#186`, `#151`, `#210`, `#218`, `#232`, `#234`, `#235`, `#237`, `#238`, `#42`, `#78`)

### Verified Baseline (Already Complete)
- [x] PG 18.7 target alignment (`#218`) — oracle, suites, and engine target PostgreSQL 18.7.
- [x] PG 18.7 `isolation` suite: **130 / 130 PASS** (`0` diff lines) (`#188`).
- [x] PG 18.7 `regress` suite: **234 / 235 PASS** (`misc_functions` only: single-file `pg_ls_waldir`/`pg_ls_dir` boundary) (`#188`).
- [x] `./check` recorded corpus: **5,826 / 5,837 PASS** (`12.51 s`, 9 oracle-unrecordable `INVALID_CASE`, 2 macOS last-digit `doc-functions-math` diffs, 0 regressions).
- [x] 3,000-query differential fuzzing vs PG 18.7: **0 real wrong rows**.
- [x] 52 bundled PG 18.7 extensions live-verified (`#232`), including `pgvector 0.8.0` (`halfvec`/`sparsevec` HNSW/IVFFlat, `ivfflat.iterative_scan`) and `pgcrypto` (CR-1..CR-4 constant-time hardening, **0 `unimplemented` sites**).
- [x] Wire TLS (`#235`): `rustls 0.23.49` TLSv1.2/TLSv1.3, mTLS (`verify-ca`/`verify-full`), CRL chain checks, `SCRAM-SHA-256-PLUS`, `hostssl`/`hostnossl`/`cert`, and live `SELECT pg_reload_conf()` → HBA reload.
- [x] Row-level vacuum horizon (`#234`): frees dead rows older than oldest active snapshot without unbounded growth.
- [x] Event trigger `sql_drop` firing (`#151`): verified on `pgarbor-wave33` for `DROP POLICY`, `DROP RULE`, `DROP TRIGGER`, and `ALTER TABLE ... DROP DEFAULT`.
- [x] Page-fill-aware `ctid` numbering (`#210`): verified `count(*) = 131` on `pgarbor-wave33` matching PG 18.7.
- [x] Small boxed `PgError` (`#134`): `PgError(Box<PgErrorInner>)` is 8 bytes (`size_of::<usize>()`); `result_large_err` no longer suppressed in `Cargo.toml`.
- [x] Real multi-threaded `Gather` (`std::thread::scope`) & on-disk `work_mem` temp spills (`#238`: `HashJoin`, external sort, `HashAgg`, `WindowAgg`).
- [x] Verified app/driver matrices: Supabase **48/48** (incl. live wire `pgoutput` & bidirectional `pg_dump -Fc`), SQLAlchemy 2 + `pgvector` + 13 MCP tools **13/13**, multi-ORM **27/27** (`pgx v5.13.0` 7/7, `asyncpg 0.32.0` 6/6, `psycopg2 2.9.13` 6/6, `Django 6.1.4` 8/8), `sqlx 0.8.6` **16/16**.
- [x] Live `SIGKILL` (`kill -9`) crash-recovery torture: **5 / 5 rounds PASS** (`1,292` committed / `0` lost, `521` rolled-back / `0` ghosts, `doctor` rc=0).
- [x] Live `Dockerfile.postgres-dropin` E2E (`docker_dropin_e2e.py --live`): **PASS** (`51.7 ms` cold start, `45.2 ms` restart, `7.117 MiB` container mem, `44.48 MiB` RSS, `initdb_d`/`persistence`/`pg_isready`/`uid=999`).
- [x] `#160` confirmed subset (13/13 verified passing on `pgarbor-wave33`: `pg_get_ruledef`, `RETURNING WITH (NEW AS ...)`, `JSON_TABLE` view, `JSON_ARRAY(... RETURNING bytea)`, SQL/JSON domains, `FORMAT JSON` compound expr, `JSON_TABLE` trailing comma rejection, `TABLE name` rule action, `jsonb_path_exists`, malformed `SET TIME ZONE` interval, far-future DST, `casefold COLLATE "C"`, `TABLESAMPLE` `InitPlan`).

### Unverified Real-World Stacks (Live E2E Required — Wave 36, `#189`)
- [ ] Java / JVM: `pgjdbc` (JDBC) live test suite against `pgarbor serve`.
- [ ] Java / JVM: Hibernate ORM CRUD, DDL auto-update, transactions, and queries.
- [ ] Java / JVM: Flyway migration runner (`migrate`, `info`, `validate`, repair).
- [ ] Java / JVM: Liquibase changelog migration runner.
- [ ] .NET: Npgsql driver test checks (binary types, pooling, pipelining, COPY, transactions).
- [ ] .NET: Entity Framework Core migrations + LINQ queries.
- [ ] Ruby: `pg` gem + Ruby on Rails ActiveRecord migrations & full query suite.
- [ ] PHP: `PDO_PGSQL` + Laravel migrations & Eloquent CRUD.
- [ ] Rust: Diesel & SeaORM migrations + queries.
- [ ] JS/TS: Full Prisma project (`prisma migrate deploy`, `prisma db pull`, `prisma db push`, client CRUD).
- [ ] JS/TS: Full Drizzle project (`drizzle-kit push`, `drizzle-kit generate`, relational queries).
- [ ] Python: Alembic migrations (`upgrade head`, `downgrade`, `autogenerate`).
- [ ] Proxy: Real **PgBouncer** in `pool_mode = transaction` (prepared statement reuse, `DISCARD ALL`, SCRAM auth).
- [ ] Supabase stack: Real **PostgREST** against `pgarbor serve` (`schema cache`, RPC, filters, RLS, JWT role switching).
- [ ] Supabase stack: **Supabase Auth (GoTrue)** and **Storage** schema migrations + core flows.
- [ ] GUI tools: **DBeaver**, **DataGrip**, and **pgAdmin** catalog introspection query suites.
- [ ] Containers: **Testcontainers** drop-in (`PostgresContainer` swapping image to `pgarbor-postgres-dropin`).
- [ ] Tools: **`pg_dumpall`** round-trip (roles, grants, multiple databases, globals).

### Behavioral & Parity Gaps Remaining
- [ ] `#134`: Add `result_large_err = "deny"` in `[workspace.lints.clippy]` in `Cargo.toml` (already boxed 8-byte `PgError`, 0 `allow(result_large_err)` hits) — **Wave 35**.
- [ ] `#188`: Add PG 18.7 `regress` / `isolation` CI gate in `.github/workflows/` (already **130/130** `isolation` & **234/235** `regress`) — **Wave 36**.
- [ ] `#232`: Fix `CREATE EXTENSION bloom` failing live (`ERROR: access method "bloom" does not exist`) — **Wave 35**.
- [ ] `#234`: Clean up index entries of older row versions while a row's latest update is recent (per `core-vacuum-horizon.md`) — **Wave 35**.
- [ ] `#237`: Eliminate `build_dml.rs` `PlaceHolderVar` limitation (UPDATE/DELETE subqueries needing a computed value below an outer join) & legacy `parallel.rs` post-planning fallback — **Wave 39**.
- [ ] `#238`: Implement `WindowAgg` disk spill (`node_window.rs`), enforce `temp_file_limit` & `log_temp_files` in `spill.rs`, and wire `pg_stat_get_db_temp_files`/`temp_bytes` — **Wave 35**.
- [ ] `#42`: Verify `cmd-create-statistics.planner-row-estimate-dependencies` passes under default deadline (live replay passed in `0.231 s` on `pgarbor-wave33`; ready to close in Wave 34).
- [ ] `#78`: Verify `btree-index.delete-vacuum-reinsert` timing (live replay passed in `0.803 s` on `pgarbor-wave33`; ready to close in Wave 34).
- [ ] `#160` item 1: Moving a branch's fork point must not strand a snapshot made by an older version (`crates/pgarbor-branches/src/history.rs`) — **Wave 34**.
- [ ] `#160` item 2: Gate failure summary stays empty when test runner exits before first test (`.github/workflows/gate.yml`) — **Wave 34**.
- [ ] `#160` item 3: Deferred unique recheck can reject a key whose previous owner was just deleted (`crates/pgarbor-exec/src/index_maint.rs`) — **Wave 34**.
- [ ] `#160` item 4: SQL/JSON pre-pass quadratic time on wide statements (`crates/pgarbor-sql/src/parser_sqljson.rs`) — **Wave 34**.
- [ ] `#160` item 5: Negative count in binary multirange accepted (`crates/pgarbor-types/src/range/io.rs`) — **Wave 34**.
- [ ] `#160` item 6: `scripts/app-fixtures.sh` wrong binary with relative target folder (`scripts/app-fixtures.sh:20`) — **Wave 34**.
- [ ] `#160` item 7: `scripts/app-fixtures.sh` continues when `mktemp -d` fails (`scripts/app-fixtures.sh:23`) — **Wave 34**.
- [ ] `#160` item 8: Tied thesaurus rules return every replacement instead of the last one (`crates/pgarbor-types/src/tslex/thesaurus.rs`) — **Wave 34**.
- [ ] `#160` item 9: Partial reads accept stored network address with impossible prefix (`crates/pgarbor-types/src/tuple.rs:934`) — **Wave 34**.
- [ ] `#160` item 10: Partial reads accept stored range with missing bound (`crates/pgarbor-types/src/tuple.rs:978`) — **Wave 34**.
- [ ] `#186`: True non-blocking 2-phase `CREATE INDEX CONCURRENTLY` (`ShareUpdateExclusive`, `indisvalid=false`/`indisready=true` → build without blocking writers → validate) — **Wave 34**.
- [ ] `#186`: True non-blocking `REINDEX CONCURRENTLY` — **Wave 34**.
- [ ] External TCP `CREATE SUBSCRIPTION` publisher connect (`SQL-SUBSCRIPTION-CONNECT`, `crates/pgarbor-catalog/src/ddl/subscription.rs:509`) — **Wave 36**.
- [ ] `pg_ident.conf` role maps for mTLS/peer auth — **Wave 38**.
- [ ] Full `pg_hba.conf` syntax: quoted names, role groups, hostnames, regexes, `include` directives, line continuations (`WIRE-18`) — **Wave 38**.
- [ ] Live TLS certificate & CRL hot-reload on `SIGHUP` without listener restart — **Wave 38**.
- [ ] Non-UTF8 database encoding stress suite (`LATIN1`, `EUC_JP`, `SQL_ASCII`) including invalid-byte edge cases — **Wave 36**.
- [ ] Audit & triage remaining **369 `PgError::unimplemented(...)` (`0A000`)** sites across all 18 crates (categorize as intentionally unsupported single-file boundary vs real gap to close) — **Wave 36–39**.
- [ ] `#237`: Remaining `build_dml.rs` `PlaceHolderVar` + `parallel.rs` fallback items — see bullets above (**Wave 39**).

---

## Pillar 2 — Category-Defining AI & Multi-Agent Superpowers

- [ ] **Speculative Execution / Branch-Per-Agent-Turn**: Invisible CoW overlay per agent tool-call that merges back *only* if evals/tests pass, returning structured row+schema diff (`pgarbor diff --format agent-trace`) — **Wave 35**.
- [ ] **Built-In Hybrid Search Engine (Beyond Raw `pgvector`)**: Native BM25 (`pg_search`-compatible) index/scoring + Reciprocal Rank Fusion (RRF) + Matryoshka / binary & scalar quantized HNSW + pluggable embedding hooks — **Wave 35 & 37**.
- [ ] **Branchable Agent Memory**: First-class versioned SQL + vector memory/context tables where forking a conversation or spawning a subagent forks its memory in `~0.2 ms` — **Wave 35**.
- [ ] **AI SQL Firewall (`pgarbor guard`)**: AST/lexer-aware guardrails blocking unbounded `DELETE`/`UPDATE` (missing `WHERE`), DDL/`DROP`/`TRUNCATE`, denied tables, pre-execution `EXPLAIN` estimated-row/cost ceilings, and policy TOML — **Wave 34**.
- [ ] **Auto PII Column Redaction for Agent Roles**: Dynamic per-role/per-branch column masking (`email`, `ssn`, secrets) enforced inside query execution — **Wave 38**.
- [ ] **Hosted Authenticated MCP / ChatGPT Workspace (`#240`)**: Org/project/branch scoped remote MCP service, explicit mutation scopes, confirmation dialogs, branch lineage & inline result UI (never exposing local dashboard listener) — **Wave 40**.

---

## Pillar 3 — "Git for Databases" Developer Workflows (`#191`, `#137`)

- [ ] **Zero-Prep Rolling Time-Travel (`#191`)**: Always-on 24h / 1 GB commit-history index (`contracts/amendments/`) so recovery never requires pre-created snapshots — **Wave 35**.
- [ ] **`pgarbor rewind --to <time|lsn>` & `branch create --at <time|lsn>` (`#191`)**: CLI + SQL (`pgarbor_create_branch_at`, `pgarbor_rewind_branch`) preserving previous state for 1-call undo — **Wave 35**.
- [ ] **SQL Time-Travel Queries (`#137`, `#191`)**: Query another branch or past timestamp/snapshot directly from the current session (`pgarbor_table_at(...)` / `AS OF`) — **Wave 35**.
- [ ] **Online Background Hole-Punching GC (`#191`)**: Reclaim expired history pages automatically via `F_PUNCHHOLE` / `fallocate` without blocking or running offline `pgarbor compact` — **Wave 35**.
- [ ] **3-Way Branch Merge & Cherry-Pick (`#137`)**: `pgarbor branch merge <src> --into <dst>` with `--dry-run`, schema + row-level conflict detection, and structured conflict reports — **Wave 35**.
- [ ] **Git-Hook & Worktree Auto-Sync (`pgarbor git-hook`)**: Idempotent `.git/hooks/post-checkout` installer (worktree-aware via `git rev-parse --git-path`) calling `pgarbor branch for-git --create` on branch switches — **Wave 34**.
- [ ] **Database Bisect (`pgarbor bisect`)**: `git bisect` over a `.pga` file's commit history to pinpoint the exact commit/statement that broke an invariant or regressed a query plan — **Wave 35**.
- [ ] **1-File Time-Capsule Bug Repro (`pgarbor record` / `pgarbor replay`)**: Bundle a failing prod/CI incident into a single redacted `.pga` + wire trace; step backward/forward through exact MVCC/lock state — **Wave 35**.
- [ ] **Declarative Schema Apply (`pgarbor schema apply schema.sql`)**: Compute safe DDL migration from desired-state SQL file on a CoW fork, run hazard/data checks, and apply (Atlas/Skeema built in) — **Wave 35**.
- [ ] **Shadow Traffic Replay (`pgarbor shadow`)**: Tee real Postgres queries onto a disposable CoW branch to validate migrations, indexes, and plan regressions against real traffic — **Wave 35**.
- [ ] **Delta OCI Seed Registry (`pgarbor push` / `pgarbor pull`)**: Content-addressed `.pga` seed bundles on GHCR/S3 with page-level delta downloads + automatic PII masking (`--mask`) — **Wave 36**.

---

## Pillar 4 — Live Mirroring, Object-Storage Streaming & Serverless Reads (`#190`, `#196`)

- [ ] **External Logical Replication Subscriber (`#190`)**: `CREATE SUBSCRIPTION ... CONNECTION 'postgres://...'` over TCP live-mirroring RDS / Aurora / Neon / Supabase / Cloud SQL into an encrypted local/staging `.pga` file for instant CoW branching — **Wave 36**.
- [ ] **Litestream-Style Continuous Object-Storage Streaming (`pgarbor replicate s3://...`)**: Stream newly written immutable CoW pages continuously to S3 / R2 / GCS / local object store for serverless DR, PITR restore, and pull-based read replicas — **Wave 36**.
- [ ] **Serverless Zero-Compute HTTP `Range` Reads**: Read-only `HttpRangeVfs` querying immutable CoW B+tree pages directly from static S3 / R2 / CDN URLs with zero database compute server running — **Wave 36**.
- [ ] **PostgreSQL File-Format Bridge (`#196`)**: `pg_basebackup`-compatible tar/logical export and bridge CLI (clear docs on physical standby/WAL-G/pgBackRest boundary) — **Wave 39**.
- [ ] **Synchronous Replication & Standby Hardening (`#190`)**: Verified streaming standby, recovery conflicts, promotion, and monitoring views (`pg_stat_replication`, `pg_replication_slots`) — **Wave 36**.

---

## Pillar 5 — Local-First, Browser WASM & Zero-ETL Lakehouse

- [ ] **Offline-First Bidirectional Sync**: Local `.pga` on desktop/mobile (`libpgarbor_ffi`) or browser WASM+OPFS syncing CoW/logical deltas with a remote PGArbor/PG server on reconnect — **Wave 38**.
- [ ] **Multi-Tab SharedWorker / WebLocks WASM**: Safe concurrent multi-tab browser access to a single OPFS `.pga` file — **Wave 38**.
- [ ] **Embeddable `<pgarbor-sql>` Web Component**: Drop-in interactive SQL playground component for docs/blogs powered by the `8.44 MiB` brotli WASM engine — **Wave 38**.
- [ ] **Zero-ETL Parquet / Arrow / CSV / JSONL / Iceberg Queries**: `SELECT * FROM 'events.parquet'` and `COPY ... TO/FROM 'out.parquet'` directly in SQL — **Wave 38**.
- [ ] **Built-In Transaction Connection Pooler (`pgarbor serve --pool-mode transaction`)**: Replace Postgres + PgBouncer + Neon branching in one binary — **Wave 38**.
- [ ] **Per-Branch Disk-Delta Quotas & Idle Auto-Sleep/TTL**: Hard caps so 50+ parallel AI agents or preview branches cannot exhaust disk or RAM — **Wave 38**.

---

## Pillar 6 — Unfair Speed & Scalability Frontiers (`#138`)

- [ ] **Optional Durable Micro-WAL / Adaptive Commit-Log**: Sequential 1-`fdatasync` durable OLTP commit log checkpointing into CoW trees — target **5–10× lower write amp** and **3–5× higher durable single-client TPS** while preserving instant CoW branching and passing `kill -9` crash torture — **Wave 37**.
- [ ] **NEON / AVX2+FMA SIMD `pgvector` Distance Kernels**: Zero-dep `std::arch` kernels for `dense_l2_squared`, `dense_dot`, `dense_cosine_distance`, `dense_l1`, `bit_hamming`/`bit_jaccard` with exact `f64` precision & WASM scalar fallback — **Wave 34**.
- [ ] **10k–1M Vector HNSW Scale Benchmark (`scripts/bench_vector_scale.py`)**: Build time, P50/P95/P99 KNN latency, and `recall@10` tracking — **Wave 34 (10k/100k) & Wave 37 (1M)**.
- [ ] **Disk-Resident & PQ/Scalar-Quantized HNSW**: Sub-10 ms P99 search over 1M+ vectors with ~8× lower RAM (replacing eager full-graph RAM load) — **Wave 37**.
- [ ] **Vectorized Batch Executor**: 64–256 tuple batched pull path on `SeqScan` → `Filter` → `HashAgg` / `HashJoin` targeting 3–10× faster analytics than PG 18.7 — **Wave 37**.
- [ ] **Expression Bytecode / Fast-Path Evaluator**: Reduce per-tuple `Box<dyn RowSource>` / AST dispatch overhead on hot scans and filters — **Wave 37**.
- [ ] **Compact Binary Space-1 Catalog (`FORMAT_V3`) + Lazy Relation Loading**: Replace full-scan `serde_json` catalog loading for `< 10 ms` cold open on 500–5,000-table schemas — **Wave 37**.
- [ ] **Compiled / Cached `StoredExpr` IR**: Eliminate runtime 60-pass re-parsing/re-binding of CHECKs, defaults, generated columns, views, and RLS policies — **Wave 37**.
- [ ] **Built-In Query Advisor (`pgarbor advisor`)**: Missing PKs, high seq-scan tables, unused/duplicate indexes, slow queries (`pg_stat_statements`), file bloat, and runnable SQL recommendations — **Wave 34**.
- [ ] **Persistent Wire Go SDK & `database/sql` Driver**: Kill subprocess-per-query (~100× latency win + real multi-statement transactions) — **Wave 34**.
- [ ] **Automated CI Benchmark Regression Gate & Public Benchmarks Page**: Track regressions per PR and publish hardware/settings/method with strict durability disclosures — **Wave 37**.

---

## Pillar 7 — Enterprise Security, Governance & Production Observability

- [ ] **Online Encryption Key Rotation (`pgarbor key rotate`)**: Re-key encrypted `.pga` containers cleanly without losing snapshots or plaintext leakage — **Wave 38**.
- [ ] **KMS / Vault / OS Keychain Envelope Encryption Hooks**: Pluggable DEK/KEK wrapping interface for production & laptop secrets — **Wave 38**.
- [ ] **Live TLS Certificate & CRL Hot-Reload on `SIGHUP`**: Zero-downtime rotation of server certs and CRLs — **Wave 38**.
- [ ] **OIDC / JWT Wire Authentication**: Direct SSO/JWT token validation at Postgres wire startup — **Wave 38**.
- [ ] **Tamper-Evident Hash-Chained Audit Log (`pgAudit`-compatible)**: Append-only SHA-256 hash-chained DDL/DML/auth audit trail with verifier command — **Wave 38**.
- [ ] **Fine-Grained Branch RBAC & Dynamic Per-Role/Per-Branch PII Masking**: Enforce branch-scoped read/write/admin grants and masked views — **Wave 38**.
- [ ] **Built-In Prometheus `/metrics` Endpoint (`--metrics-port`)**: Export QPS, latency histograms, active connections, cache hit ratio, CoW bytes/commit, branch count, replication lag, and bloat — **Wave 38**.
- [ ] **OpenTelemetry Distributed Query Tracing**: Trace context propagation and spans for parse/bind/plan/exec/commit — **Wave 38**.
- [ ] **`pgarbor doctor --fix`**: Safe cleanup of unlocked orphaned `.compact-tmp`/`.export-tmp` files, dead-PID `postmaster.pid`/registry entries, and optional `--compact` — **Wave 34**.
- [ ] **`pgarbor bench --vs-postgres`**: One-command user-facing local benchmark comparing PGArbor vs a target Postgres instance with durability disclosures — **Wave 37**.

---

## Pillar 8 — Deep Engine Architecture, Parser, Extensions & Codebase Hygiene (`#236`, `#136`, `#134`, `#146`)

- [ ] **True PostgreSQL 18 Grammar Parser (`#236`)**: Replace `sqlparser 0.63` + 11,473-LOC `parser.rs` token-rewrite shims & 125 NUL-sentinel hacks with a real PG 18 `scan.l`/`gram.y` parser — **Wave 39**.
- [ ] **Retire Legacy `pgarbor-plan` Fallbacks**: Absorb remaining single-table/upper-plan bail-outs into `optimizer/`, delete ~8–11k LOC of legacy `join`/`index`/`parallel`/`cost`/`paths`, and remove magic `PlanNode.props` smuggling (`__pgarbor_deferred_gather`) — **Wave 39**.
- [ ] **Split Monolithic Crates**: Split `pgarbor-sql` (108k LOC) into `pgarbor-parse` + `pgarbor-bind`, and split `pgarbor-fdw` out of `pgarbor-exec` — **Wave 39**.
- [ ] **Unblock `crates.io` `cargo package`**: Move `dashboard/` assets into `crates/pgarbor-cli/assets/dashboard/` and remove out-of-crate `include_str!("../../../../dashboard/...")` — **Wave 34**.
- [ ] **Consolidate Dual Stemmers & Slim Binary Profiles**: Deduplicate `frostem` + `rust-stemmers` and add optional feature profiles targeting ~35–45 MB slim native binary and sub-8 MiB brotli WASM — **Wave 39**.
- [ ] **Roll Up 532 Amendments into `contracts/v2/crates/*.md`**: Consolidate and archive historical `contracts/amendments/*.md` files — **Wave 39**.
- [ ] **Consolidate Integration Tests & Repo Web Stacks**: Deduplicate repeated local helpers across ~680 wave-named files in `crates/pgarbor/tests/it/` and rationalize `cloud/` vs `console/` — **Wave 39**.
- [ ] **Full RFC 003 Milestone 3 (`#136`)**: Wire `tools/pgarbor-pg-host` behind an explicit server opt-in flag into SQL `CREATE FUNCTION ... LANGUAGE c` & `LOAD`, and expand the PG 18 ABI shim (`varlena`, `palloc`/`MemoryContext`, `elog`/`PG_TRY`, `SPI`, `GUC`, `IndexAmRoutine`) to run real unchanged Linux `.so` extensions (e.g., PostGIS, `pg_partman`, `age`) crash-isolated — **Wave 39**.
- [ ] **CLI & Shell Final Polish Audit (`#146`)**: Confirm syntax highlighting, tab completion, prompt, pager, colors, man pages, `git-hook`, `guard`, `advisor`, and `doctor --fix` all pass end-to-end — **Wave 34–35**.

---

## Pillar 9 — Ecosystem: SDKs, Framework Plugins, Studio, LSP/IDEs, Site & Public Releases (`#139`, `#140`, `#141`, `#142`, `#143`, `#144`, `#240`)

### SDKs & Embedded Adapters (`#139`, `#140`)
- [ ] Go SDK: Persistent wire `Conn`/`Tx`, zero-dep SCRAM-SHA-256, and standard `database/sql` driver `"pgarbor"` — **Wave 34**.
- [ ] Go SDK: `pgx` adapter helper — **Wave 40**.
- [ ] Python SDK: Async support, full type hints, DB-API 2.0, and `pgarbor://` SQLAlchemy dialect — **Wave 35**.
- [ ] Node/TS SDK: Bun & Deno verification + Prisma/Drizzle embedded driver adapters — **Wave 35**.
- [ ] Java & Kotlin SDK (embedded/wire + JUnit extension) — **Wave 40**.
- [ ] C# & .NET SDK — **Wave 40**.
- [ ] Ruby SDK (+ RSpec helper) — **Wave 40**.
- [ ] PHP SDK — **Wave 40**.
- [ ] Swift SDK — **Wave 40**.
- [ ] Browser WASM npm package (`@pgarbor/wasm`) with OPFS persistence — **Wave 40**.
- [ ] Official **Testcontainers** module (~50 ms startup vs 2–5 s for `postgres:18`) — **Wave 35**.

### Studio, LSP & IDE Extensions (`#141`, `#142`)
- [ ] Upgraded local **`pgarbor studio` (`#142`)**: Visual branch/time-travel DAG, table data browser & editor, `EXPLAIN ANALYZE` flamegraph, `pgvector` neighbor explorer, live `pg_stat_statements` slow-query inspector, roles/extensions/settings, storage-sharing & compaction panel — **Wave 38**.
- [ ] **`pgarbor lsp`** SQL Language Server: Real parser + live catalog completions, hover types, diagnostics, and branch awareness — **Wave 40**.
- [ ] VS Code / Cursor / Windsurf extension: Publish to **VS Code Marketplace** & **Open VSX**, wire `pgarbor lsp` — **Wave 40**.
- [ ] JetBrains (DataGrip / IntelliJ / PyCharm) plugin — **Wave 40**.
- [ ] Neovim & Zed integration configs via `pgarbor lsp` — **Wave 40**.

### Website, Docs & Public Releases (`#143`, `#144`)
- [ ] Rebuilt website & documentation (`#143`): Home page showing branching in seconds with real numbers, interactive browser WASM playground w/ shareable links, full SQL/CLI/SDK/plugin/setting docs w/ search, migration tutorials, auto-generated compatibility & benchmark pages, and honest comparisons vs PG in Docker, SQLite, PGlite, and Neon — **Wave 40**.
- [ ] Multi-arch container image release (`ghcr.io/alliecatowo/pgarbor` & `ghcr.io/alliecatowo/pgarbor-postgres-dropin`, `linux/amd64` + `linux/arm64`, SBOM/provenance) — **Wave 40**.
- [ ] Multi-OS/arch GitHub Releases (`darwin-arm64`, `darwin-x64`, `linux-x64`, `linux-arm64`, `win-x64`, `SHA256SUMS`) + Homebrew tap (`alliecatowo/homebrew-tap`) — **Wave 40**.
- [ ] Live registry publishes via OIDC Trusted Publishers: **crates.io** (15 publishable crates), **npm** (`@alliecatowo/pgarbor`, `@alliecatowo/pgarbor-wasm`), **PyPI** (`pgarbor`), and Go module tags — **Wave 40**.

---

## Pillar 10 — All 31 Open GitHub Issues Tracker

- [ ] `#42` — Extended statistics dependency row estimates (Wave 34 verify/close)
- [ ] `#78` — 20k B-tree delete/VACUUM/reinsert replay profile (Wave 34 verify/close)
- [ ] `#134` — Small boxed `PgError` + `result_large_err` (Wave 34 verify/close)
- [ ] `#136` — Binary compatibility with PG 18 C extensions / RFC 003 M3 (Wave 39)
- [ ] `#137` — PGArbor-native features: merge, review, cross-branch query, bisect, time-travel (Wave 35)
- [ ] `#138` — Speed + public benchmarks (Wave 34 SIMD + Wave 37 micro-WAL/vectorized/catalog)
- [ ] `#139` — SDKs for every major language (Wave 34 Go + Wave 40 remaining)
- [ ] `#140` — Framework/test-runner/dev-tool plugins (Wave 35)
- [ ] `#141` — IDE extensions + LSP (Wave 40)
- [ ] `#142` — Web dashboard / `pgarbor studio` (Wave 38)
- [ ] `#143` — Rebuilt website & docs (Wave 40)
- [ ] `#144` — Roadmap after PG parity umbrella (Wave 40)
- [ ] `#146` — CLI & shell polish (Wave 34–35)
- [ ] `#151` — `sql_drop` event triggers (Wave 34 verify/close)
- [ ] `#160` — Smaller PG differences from parity merge (Wave 34 fix 10 remaining & close)
- [ ] `#186` — Non-blocking `CREATE INDEX CONCURRENTLY` / `REINDEX CONCURRENTLY` (Wave 34)
- [ ] `#187` — Drop-in replacement umbrella (Wave 36)
- [ ] `#188` — PG regression & isolation suites (Wave 34 verify/close)
- [ ] `#189` — Drop-in checks: container, drivers, frameworks, tools (Wave 36)
- [ ] `#190` — Replication, standby, PITR & 2PC (Wave 36)
- [ ] `#191` — Branch from any point in time (Wave 35)
- [ ] `#196` — Bridge to PG file format (`pg_basebackup`, WAL tools) (Wave 39)
- [ ] `#210` — Page-fill `ctid` numbering (Wave 34 verify/close)
- [ ] `#218` — Follow PG 18.7 (Wave 34 verify/close)
- [ ] `#232` — All PG contrib extensions (Wave 34 verify/close)
- [ ] `#234` — Row-horizon VACUUM (Wave 34 verify/close)
- [ ] `#235` — TLS encrypted connections (Wave 34 verify/close)
- [ ] `#236` — PG 18 grammar parser (Wave 39)
- [ ] `#237` — Match PG plans (Wave 34 verify/close or residual tracking)
- [ ] `#238` — `work_mem` disk spills (Wave 34 verify/close)
- [ ] `#240` — ChatGPT app & hosted MCP workspace (Wave 40)

---

## Pillar 11 — Deterministic Code Health, Lint Ratchets & Strict Conventions

> Respects `AGENTS.md`: do NOT run `cargo fmt` across untouched legacy files — enforce strict ratchet rules on new/changed code and codebase-wide invariants automatically in CI.

- [ ] Build `scripts/check_code_health.py` + `scripts/code_health_baseline.json` + CI gate job — **Wave 35**.
- [ ] **File-length ratchet**: `<= 800 LOC` for new files; existing monoliths capped at shrinking baseline (auto-ratchet down) — **Wave 35**.
- [ ] **Function-length ratchet**: `<= 120 LOC` for new functions; existing monolith functions capped at baseline — **Wave 35**.
- [ ] **`#[allow(...)]` suppression ratchet**: strictly non-increasing count; eliminate crate-wide `#![allow(dead_code)]` and `#![allow(clippy::too_many_arguments)]` blankets — **Wave 35**.
- [ ] **Workspace Clippy denies** in `[workspace.lints.clippy]`: `result_large_err = "deny"`, `unwrap_used = "deny"`, `expect_used = "deny"`, `panic = "deny"`, `todo = "deny"`, `unimplemented = "deny"`, `dbg_macro = "deny"` on non-test code — **Wave 35**.
- [ ] **Zero workspace-escaping `include_str!("../../../...")`** check (unblocks `cargo package` / `crates.io`) — **Wave 34 (fix) + Wave 35 (CI gate)**.
- [ ] **Automated all-52-extension install test**: every row in `pg_available_extensions` must install cleanly via `CREATE EXTENSION` (catches bugs like `bloom` immediately!) — **Wave 35**.
- [ ] **GUC wiring audit**: every GUC declared in `guc_table.rs` must either be read/enforced by the engine or explicitly tagged as metadata/compatibility-only — **Wave 35**.
- [ ] **Whitespace, commit trailer & secret-leak guard**: enforce `git diff --check`, signed commits / `Co-Authored-By`, and no secrets/session links in CI — **Wave 35**.
- [ ] **Multi-language deterministic CI checks**: C `-std=c11 -Wall -Wextra -Werror` (+ ASAN/UBSAN run on `tools/pgarbor-pg-host/`), Python `py_compile` + AST checks, Go `go vet` + `go test -race`, JS/TS `node --check` + tests (`editors/vscode/`, `plugins/pgarbor/`, `bindings/node/`), Shell `bash -n` — **Wave 35**.
- [ ] **Asset & version sync checks**: `crates/pgarbor-cli/assets/dashboard/` == `dashboard/`, `packaging/VERSION` synced across Cargo/npm/PyPI/VS Code/Homebrew, `Cargo.lock` untouched unless approved — **Wave 35**.
- [ ] **Continuous post-roadmap audit loop**: after Pillars 1–11 complete, re-run multi-auditor passes, file issues, write a new roadmap if anything remains, and iterate until audits produce zero actionable findings — **Wave 40+**.
