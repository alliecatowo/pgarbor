# PGArbor Complete Roadmap

**Baseline:** `origin/main` @ `b74e9cd63` (Wave 34, PR `#460`, 2026-12-28)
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
- [x] `#42`: Verify `cmd-create-statistics.planner-row-estimate-dependencies` passes under default deadline (live replay passed in `0.231 s` on `pgarbor-wave33`; **CLOSED** after PR `#460`).
- [x] `#78`: Verify `btree-index.delete-vacuum-reinsert` timing (live replay passed in `0.803 s` on `pgarbor-wave33`; **CLOSED** after PR `#460`).
- [x] `#160` item 1: Moving a branch's fork point must not strand a snapshot made by an older version (`crates/pgarbor-branches/src/history.rs`) — **Wave 34 (PR `#460`, `#160` CLOSED)**.
- [x] `#160` item 2: Gate failure summary stays empty when test runner exits before first test (`.github/workflows/gate.yml`) — **Wave 34 (PR `#460`)**.
- [x] `#160` item 3: Deferred unique recheck can reject a key whose previous owner was just deleted (`crates/pgarbor-exec/src/index_maint.rs`) — **Wave 34 (PR `#460`)**.
- [x] `#160` item 4: SQL/JSON pre-pass quadratic time on wide statements (`crates/pgarbor-sql/src/parser_sqljson.rs`) — **Wave 34 (PR `#460`)**.
- [x] `#160` item 5: Negative count in binary multirange accepted (`crates/pgarbor-types/src/range/io.rs`) — **Wave 34 (PR `#460`)**.
- [x] `#160` item 6: `scripts/app-fixtures.sh` wrong binary with relative target folder (`scripts/app-fixtures.sh:20`) — **Wave 34 (PR `#460`)**.
- [x] `#160` item 7: `scripts/app-fixtures.sh` continues when `mktemp -d` fails (`scripts/app-fixtures.sh:23`) — **Wave 34 (PR `#460`)**.
- [x] `#160` item 8: Tied thesaurus rules return every replacement instead of the last one (`crates/pgarbor-types/src/tslex/thesaurus.rs`) — **Wave 34 (PR `#460`)**.
- [x] `#160` item 9: Partial reads accept stored network address with impossible prefix (`crates/pgarbor-types/src/tuple.rs:934`) — **Wave 34 (PR `#460`)**.
- [x] `#160` item 10: Partial reads accept stored range with missing bound (`crates/pgarbor-types/src/tuple.rs:978`) — **Wave 34 (PR `#460`)**.
- [x] `#186`: True non-blocking 2-phase `CREATE INDEX CONCURRENTLY` (`ShareUpdateExclusive`, `indisvalid=false`/`indisready=true` → build without blocking writers → validate) — **Wave 34 (PR `#460`, `#186` CLOSED)**.
- [x] `#186`: True non-blocking `REINDEX CONCURRENTLY` — **Wave 34 (PR `#460`)**.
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
- [x] **AI SQL Firewall (`pgarbor guard`)**: AST/lexer-aware guardrails blocking unbounded `DELETE`/`UPDATE` (missing `WHERE`), DDL/`DROP`/`TRUNCATE`, denied tables, pre-execution `EXPLAIN` estimated-row/cost ceilings, and policy TOML — **Wave 34 (PR `#460`)**.
- [ ] **Auto PII Column Redaction for Agent Roles**: Dynamic per-role/per-branch column masking (`email`, `ssn`, secrets) enforced inside query execution — **Wave 38**.
- [ ] **Hosted Authenticated MCP / ChatGPT Workspace (`#240`)**: Org/project/branch scoped remote MCP service, explicit mutation scopes, confirmation dialogs, branch lineage & inline result UI (never exposing local dashboard listener) — **Wave 40**.

---

## Pillar 3 — "Git for Databases" Developer Workflows (`#191`, `#137`)

- [ ] **Zero-Prep Rolling Time-Travel (`#191`)**: Always-on 24h / 1 GB commit-history index (`contracts/amendments/`) so recovery never requires pre-created snapshots — **Wave 35**.
- [ ] **`pgarbor rewind --to <time|lsn>` & `branch create --at <time|lsn>` (`#191`)**: CLI + SQL (`pgarbor_create_branch_at`, `pgarbor_rewind_branch`) preserving previous state for 1-call undo — **Wave 35**.
- [ ] **SQL Time-Travel Queries (`#137`, `#191`)**: Query another branch or past timestamp/snapshot directly from the current session (`pgarbor_table_at(...)` / `AS OF`) — **Wave 35**.
- [ ] **Online Background Hole-Punching GC (`#191`)**: Reclaim expired history pages automatically via `F_PUNCHHOLE` / `fallocate` without blocking or running offline `pgarbor compact` — **Wave 35**.
- [ ] **3-Way Branch Merge & Cherry-Pick (`#137`)**: `pgarbor branch merge <src> --into <dst>` with `--dry-run`, schema + row-level conflict detection, and structured conflict reports — **Wave 35**.
- [x] **Git-Hook & Worktree Auto-Sync (`pgarbor git-hook`)**: Idempotent `.git/hooks/post-checkout` installer (worktree-aware via `git rev-parse --git-path`) calling `pgarbor branch for-git --create` on branch switches — **Wave 34 (PR `#460`)**.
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
- [x] **NEON / AVX2+FMA SIMD `pgvector` Distance Kernels**: Zero-dep `std::arch` kernels for `dense_l2_squared`, `dense_dot`, `dense_cosine_distance`, `dense_l1`, `bit_hamming`/`bit_jaccard` with exact `f64` precision & WASM scalar fallback — **Wave 34 (PR `#460`: 2.22× L2 / 2.03× dot arm64 NEON)**.
- [ ] **10k–1M Vector HNSW Scale Benchmark (`scripts/bench_vector_scale.py`)**: Build time, P50/P95/P99 KNN latency, and `recall@10` tracking — **Wave 34 (10k/100k) & Wave 37 (1M)**.
- [ ] **Disk-Resident & PQ/Scalar-Quantized HNSW**: Sub-10 ms P99 search over 1M+ vectors with ~8× lower RAM (replacing eager full-graph RAM load) — **Wave 37**.
- [ ] **Vectorized Batch Executor**: 64–256 tuple batched pull path on `SeqScan` → `Filter` → `HashAgg` / `HashJoin` targeting 3–10× faster analytics than PG 18.7 — **Wave 37**.
- [ ] **Expression Bytecode / Fast-Path Evaluator**: Reduce per-tuple `Box<dyn RowSource>` / AST dispatch overhead on hot scans and filters — **Wave 37**.
- [ ] **Compact Binary Space-1 Catalog (`FORMAT_V3`) + Lazy Relation Loading**: Replace full-scan `serde_json` catalog loading for `< 10 ms` cold open on 500–5,000-table schemas — **Wave 37**.
- [ ] **Compiled / Cached `StoredExpr` IR**: Eliminate runtime 60-pass re-parsing/re-binding of CHECKs, defaults, generated columns, views, and RLS policies — **Wave 37**.
- [x] **Built-In Query Advisor (`pgarbor advisor`)**: Missing PKs, high seq-scan tables, unused/duplicate indexes, slow queries (`pg_stat_statements`), file bloat, and runnable SQL recommendations — **Wave 34 (PR `#460`)**.
- [x] **Persistent Wire Go SDK & `database/sql` Driver**: Kill subprocess-per-query (**79.8×** speedup measured: `0.103 ms/q` vs `8.190 ms/q` + real multi-statement transactions) — **Wave 34 (PR `#460`)**.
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
- [x] **`pgarbor doctor --fix`**: Safe cleanup of unlocked orphaned `.compact-tmp`/`.export-tmp` files, dead-PID `postmaster.pid`/registry entries, and optional `--compact` — **Wave 34 (PR `#460`)**.
- [ ] **`pgarbor bench --vs-postgres`**: One-command user-facing local benchmark comparing PGArbor vs a target Postgres instance with durability disclosures — **Wave 37**.

---

## Pillar 8 — Deep Engine Architecture, Parser, Extensions & Codebase Hygiene (`#236`, `#136`, `#134`, `#146`)

- [ ] **True PostgreSQL 18 Grammar Parser (`#236`)**: Replace `sqlparser 0.63` + 11,473-LOC `parser.rs` token-rewrite shims & 125 NUL-sentinel hacks with a real PG 18 `scan.l`/`gram.y` parser — **Wave 39**.
- [ ] **Retire Legacy `pgarbor-plan` Fallbacks**: Absorb remaining single-table/upper-plan bail-outs into `optimizer/`, delete ~8–11k LOC of legacy `join`/`index`/`parallel`/`cost`/`paths`, and remove magic `PlanNode.props` smuggling (`__pgarbor_deferred_gather`) — **Wave 39**.
- [ ] **Split Monolithic Crates**: Split `pgarbor-sql` (108k LOC) into `pgarbor-parse` + `pgarbor-bind`, and split `pgarbor-fdw` out of `pgarbor-exec` — **Wave 39**.
- [x] **Unblock `crates.io` `cargo package`**: Move `dashboard/` assets into `crates/pgarbor-cli/assets/dashboard/` and remove out-of-crate `include_str!("../../../../dashboard/...")` — **Wave 34 (PR `#460`, 0 escaping `include_str!`)**.
- [ ] **Consolidate Dual Stemmers & Slim Binary Profiles**: Deduplicate `frostem` + `rust-stemmers` and add optional feature profiles targeting ~35–45 MB slim native binary and sub-8 MiB brotli WASM — **Wave 39**.
- [ ] **Roll Up 532 Amendments into `contracts/v2/crates/*.md`**: Consolidate and archive historical `contracts/amendments/*.md` files — **Wave 39**.
- [ ] **Consolidate Integration Tests & Repo Web Stacks**: Deduplicate repeated local helpers across ~680 wave-named files in `crates/pgarbor/tests/it/` and rationalize `cloud/` vs `console/` — **Wave 39**.
- [ ] **Full RFC 003 Milestone 3 (`#136`)**: Wire `tools/pgarbor-pg-host` behind an explicit server opt-in flag into SQL `CREATE FUNCTION ... LANGUAGE c` & `LOAD`, and expand the PG 18 ABI shim (`varlena`, `palloc`/`MemoryContext`, `elog`/`PG_TRY`, `SPI`, `GUC`, `IndexAmRoutine`) to run real unchanged Linux `.so` extensions (e.g., PostGIS, `pg_partman`, `age`) crash-isolated — **Wave 39**.
- [ ] **CLI & Shell Final Polish Audit (`#146`)**: Confirm syntax highlighting, tab completion, prompt, pager, colors, man pages, `git-hook`, `guard`, `advisor`, and `doctor --fix` all pass end-to-end — **Wave 34–35**.

---

## Pillar 9 — Ecosystem: SDKs, Framework Plugins, Studio, LSP/IDEs, Site & Public Releases (`#139`, `#140`, `#141`, `#142`, `#143`, `#144`, `#240`)

### SDKs & Embedded Adapters (`#139`, `#140`)
- [x] Go SDK: Persistent wire `Conn`/`Tx`, zero-dep SCRAM-SHA-256, and standard `database/sql` driver `"pgarbor"` — **Wave 34 (PR `#460`)**.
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

- [x] `#42` — Extended statistics dependency row estimates (**CLOSED** after PR `#460`)
- [x] `#78` — 20k B-tree delete/VACUUM/reinsert replay profile (**CLOSED** after PR `#460`)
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
- [x] `#151` — `sql_drop` event triggers (**CLOSED** after PR `#460`)
- [x] `#160` — Smaller PostgreSQL differences from parity merge (**CLOSED** after PR `#460`)
- [x] `#186` — Non-blocking `CREATE INDEX CONCURRENTLY` / `REINDEX CONCURRENTLY` (**CLOSED** after PR `#460`)
- [ ] `#187` — Drop-in replacement umbrella (Wave 36)
- [ ] `#188` — PG regression & isolation suites (Wave 34 verify/close)
- [ ] `#189` — Drop-in checks: container, drivers, frameworks, tools (Wave 36)
- [ ] `#190` — Replication, standby, PITR & 2PC (Wave 36)
- [ ] `#191` — Branch from any point in time (Wave 35)
- [ ] `#196` — Bridge to PG file format (`pg_basebackup`, WAL tools) (Wave 39)
- [x] `#210` — Page-fill `ctid` numbering (**CLOSED** after PR `#460`)
- [x] `#218` — Follow PG 18.7 (**CLOSED** after PR `#460`)
- [ ] `#232` — All PG contrib extensions (Wave 34 verify/close)
- [ ] `#234` — Row-horizon VACUUM (Wave 34 verify/close)
- [x] `#235` — TLS encrypted connections (**CLOSED** after PR `#460`; hardening tracked in `#464`)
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
- [ ] **Continuous post-roadmap audit loop**: after Pillars 1–12 complete, re-run multi-auditor passes, file issues, write a new roadmap if anything remains, and iterate until audits produce zero actionable findings — **Wave 40+**.

---

## Pillar 12 — Wave 34 Five-Auditor Deep Findings & Dev-Harness Overhaul (`#461`–`#466`)

> Full uncompressed 212 KB report saved at `.claude/swarm/DEEP_AUDIT_WAVE34.md` (artifact `deep-audit-wave34.md`). **25 verified P0 findings** must be burned down FIRST starting in **Wave 35**!

### A. `#461` — Storage, Core, Branches, Fault & Replication (12 P0 + 12 P1)
- [ ] **P0**: Fix ChaCha20 nonce reuse (two-time pad) on `compact()`, spill-abort, rollback & crash recovery — per-write CSPRNG nonce (`encrypted.rs:443-466`) — **Wave 35**.
- [ ] **P0**: Fix `reflink_detach` + `reidentify` destroying encrypted DBs & corrupting deferred commits (`detach.rs:146-211`) — **Wave 35**.
- [ ] **P0**: Fix `backup.rs` & streaming replication (`primary.rs`/`standby.rs`) bypassing `Pager::deferred`/`in_flight` and leaking plaintext with `FEATURE_ENCRYPTED_PAGES` set — **Wave 35**.
- [ ] **P0**: Eliminate triple split-brain history formats (`H` vs untraced `Mhist:` vs untraced `Mrepl_h:`) & clean `H` keys on branch delete/purge (`#191` prerequisite!) — **Wave 35**.
- [ ] **P0**: Serialize `overlay.range_deletes` & `txn.features` in `PREPARE TRANSACTION` (`twophase.rs:193,437-446`) — **Wave 35**.
- [ ] **P0**: Fix `LockManager::wait_for_transaction` permanent deadlock & lock leak (`locks/manager.rs:1355-1370`) — **Wave 35**.
- [ ] **P0**: Fix `GroupCommit` `LeaderGuard::drop` permanent follower deadlock on unwind/panic (`group_commit.rs:1244-1263,1380-1388`) — **Wave 35**.
- [ ] **P0**: Fix `Engine::branch_head` `has_history_reclaim` fast path leaving pre-existing snapshots unpinned (`engine.rs:856-880`) — **Wave 35**.
- [ ] **P0**: Fix `StandbyNode` hole-punching active reader pages & ignoring `FEATURE_HISTORY_RECLAIM` / torn slots (`standby.rs:329-338`, `reclaim.rs:42-69`) — **Wave 35**.
- [ ] **P0**: Add auth/TLS + ack-identity binding to `ReplicationServer` & fix permanent standby rejection after 32 cumulative connections (`primary.rs:64-73,195-220`) — **Wave 35**.
- [ ] **P0**: Add `x.scope == reader.scope` check to `SsiTracker::read_replaced` (`ssi.rs:425-445`) — **Wave 35**.
- [ ] **P0**: Fix `Engine::flush_logical_committed` race dropping committed CDC transactions & ignoring `prepared` (`engine.rs:562,688-718`) — **Wave 35**.
- [ ] **P1**: Fix `StandbyNode` 200ms reclaim clamp, `SyncReplMode::Sync` ignored, `pages_sent` unchecked, unbounded `pending_pages`/`history`, `Mbackup_identity`/`Mpage_generation` stale, `create_slot_with_snapshot` race, sequence cache rollback/crash bugs, `reclaim_punch` checking in-memory SB, `verify_tree`/`verify_file`, `EncryptedFile::write_at` spanning `PAGES_OFFSET`, `OsFile::punch_hole` `EINTR`, `random_db_uuid` checking `getrandom`, corrupt-input OOM/32-bit truncation, `Engine::drop` flush, `CountingAllocator` (`memcount.rs`), and wire/prune `DiskReserve`/`start_backup`/`durability.rs`/logical slot persistence — **Wave 35–36**.

### B. `#462` — Types, Catalog, SQL & Extensions (3 P0 + 17 P1)
- [ ] **P0**: Fix `SET TIME ZONE '-1e30'` `i64::MIN.abs()` panic/UTC bypass (`tz.rs:53-54,474-478,505-510`) — **Wave 35**.
- [ ] **P0**: Fix `sparsevec_l2_normalize` silently corrupting sparse vector indices on underflow (`vector.rs:1691-1701`) — **Wave 35**.
- [ ] **P0**: Fix `CREATE EXTENSION bloom` (`"blhandler"` missing from `index_am::method_of`, `index_am.rs:171-189`, linked `#232`) — **Wave 35**.
- [ ] **P1**: Fix `RAW_ESC` corrupting valid UTF-8, `isn` `typoutput` OIDs/`isn_out()`, `adopt_script_objects` leaks on `DROP EXTENSION`, `supabase_vault` non-superuser/non-default-schema, `pgjwt` missing `"alg"` + malleable base64url + `aes256_ctr` 64-bit nonce, `pg_jsonschema` stub & ignored keywords, `numeric` sci carry & `log(0.5, +Inf)`, regex budget/recursion, `BETWEEN SYMMETRIC CASE` & nested quantified operators, PL/pgSQL ASCII folding & `U&` escapes, `vector::subvector`, `btree_gist::date_dist` overflow, `seg` `.5`/`1.`, `xml2::xpath_string`, `pgcrypto` `unbase64`/`strtoint`, `information_schema.transforms`, and 8 PL/pgSQL contrib scripts `requires: &["plpgsql"]` / `postgres_fdw` 1.1→1.2 — **Wave 35–36**.
- [ ] **P2**: Delete dead `contrib/intagg.rs`, `vector_has_eq`, `StoredExpr::bound`, 16 dead `UNSUPPORTED_HEADS`, 43 stale `CONTRIB_EXTENSIONS`, 19 stale `classify.rs` arms — **Wave 36**.

### C. `#463` — Plan, Exec, Parallelism, Spill, FDW, C11 Host & Embedded API (5 P0 + 7 P1)
- [ ] **P0**: Fix permanent deadlock in parallel `Gather` + `SharedHashTable` on worker spawn failure or panic (`node_gather.rs:258-267,370-400`) — **Wave 35**.
- [ ] **P0**: Fix uninitialized heap read (UB) on `""` in C11 `pgarbor_pg_host.c:134-160,372-389` — **Wave 35**.
- [ ] **P0**: Fix `LockRows` EvalPlanQual bypass returning wrong rows violating `WHERE`/`JOIN` quals (`recheck.rs:135-145,290`, `node_lock.rs:119`) — **Wave 35**.
- [ ] **P0**: Fix remote SQL injection via unquoted cursor names in `dblink` (`fdw/dblink.rs:173,293,309`) — **Wave 35**.
- [ ] **P0**: Fix C11 host OOB magic read, pre-magic `_PG_init()`, poisoned worker on rejected `load`, unexpanded `find_lib` double-load, and PG18-incompatible ABI magic (`pgarbor_pg_host.c`, `pg18_abi.h`) — **Wave 35**.
- [ ] **P1**: Fix `postgres_fdw` non-libpq option crash/precedence/`password_required`, `fdw/pq.rs` SCRAM auth-skip bypass & SSRF & unbounded `would_block()`, parallel `pg_postmaster_start_time()`/`SubPlan` locks, spill `EMFILE` FD exhaustion + `temp_file_limit`/`log_temp_files`/`pg_stat_get_db_temp_*`/`WindowAgg` spill (linked `#238`), `postgres_fdw` pushdown/DateStyle/fetch_size, `simple_query`/`extended` dropped notices & split `queryid`s & temp-table cache bypass, C11 host re-entrant SPI/`SIGPIPE`/`strtoull`, `dblink` panic poison, `program.rs` child leak — **Wave 35–36**.
- [ ] **P2**: Wire 6 planner cost GUCs advertised by `EXPLAIN (SETTINGS)` (`seq_page_cost`, `random_page_cost`, `effective_cache_size`, `cpu_*_cost`), fix `concurrent_index.rs` busy-spin retry, `node_scan.rs` backward view scan interrupts, `HashAgg`/`Memoize`/`ON CONFLICT`/`HashJoin` EXPLAIN bugs, and `PlanNode.props` smuggling — **Wave 36–37**.

### D. `#464` — Wire Protocol, CLI, MCP, SDKs, WASM, VS Code & Packaging (5 P0 + 21 P1)
- [ ] **P0**: Defer branch resolution/auto-creation in `pgarbor-wire` until AFTER `sessions` gate & auth, and authenticate against routed branch (`startup_flow.rs:176-184,254-275`, `auth.rs:146`) — **Wave 35**.
- [ ] **P0**: Close MCP protected-branch guard bypass (`pgarbor_explain(analyze=false)` multi-statement injection, mutating SQL functions inside `SELECT`, `validate_read_only_filter` quote desync, immutable engine-level read-only session) (`cmd/mcp.rs:799-996,1326-1361,1537-1601`) — **Wave 35**.
- [ ] **P0**: Enforce `rolreplication || rolsuper` in `logical_repl.rs` (drop `internal: true`) & support `replication` HBA selector (`logical_repl.rs:274-489`, `hba.rs:84,142`) — **Wave 35**.
- [ ] **P0**: Guard `signals::send_signal(pid: u32, sig)` against `u32::MAX` -> `kill(-1, sig)` (`signals.rs:146-152`) — **Wave 35**.
- [ ] **P0**: Add `untrustedWorkspaces: { supported: false }` & `"scope": "machine"` on `pgarbor.binaryPath` in `editors/vscode/package.json` — **Wave 35**.
- [ ] **P1**: Fix wire `MsgWriter::finish` length saturation, non-local HBA `trust` + `VALID UNTIL`, `FrameReader` 3× OOM & slowloris deadline, TLS stuck `write_timeout`/busy-spin/`GSSENCRequest`/optional CRL, `logical_repl` SQL queries/Extended commits/`wal_level`/`confirmed_flush_lsn`, `simple_query` column-name raw-byte guard, Windows `cmd /C start` injection, control socket `/tmp` hijack & `chmod` race, `--key-file` `0600` & 32-byte passphrase & per-DB salt, `serve.rs` `|_| false` expiry sweeper & `PidFile` leak & `SIGHUP` reload, `postgres_front` `.sh` init order & `ssl_crl_file`, `pull` `sslmode`/HMAC salt/encryption key/`pk_def`, MCP `reset` `allow_protected`/`ephemeral_query` purge/`read_line`/TOML/`0600` audit log, `bundle` format_version/RO/single-pass/`oci-manifest`, `migrate check` signal guard/data-only deltas/missing hazards, `pgarbor-ffi` `catch_unwind`/`nparams`/`LAST_ERROR`/`missing_safety_doc`, Python/Node/Go SDK bugs, WASM `"main"` & OPFS Safari, VS Code license/`--command-stdin`/dirty buffer/webview reuse, `plugins/pgarbor/server.mjs` stderr deadlock/`EPIPE`, `install.sh`/`install.ps1`/`entrypoint.sh`/`migration-review`/`setup-pgarbor` — **Wave 35–36**.

### E. `#465` — Dev Harness, `mise.toml`, Env, Script/MD Sprawl & Tooling Overhaul
- [ ] Remove `incremental = false` from `Cargo.toml:95` (keep `debug = 0`; CI sets `CARGO_INCREMENTAL=0`) — **Wave 35**.
- [ ] Deploy clean `mise.toml` (`[settings] auto_install = false`, `[env]` table removing boilerplate, Python `3.13`, `postgres = "18.7"`, `binaryen`, `ruff`, `shellcheck`, `actionlint`, `taplo`, `lefthook`, `cargo-deny`, `cargo-machete`, 1-command tasks) + `console/mise.toml` + `chmod 644 mise.lock` — **Wave 35**.
- [ ] Add `.cargo/config.toml` + `mise.local.toml.example` (wiring already-installed `sccache 0.19.0`) + root dev `pyproject.toml` (`psycopg[binary]`, `pytest`, `pyyaml`, `ruff`) — **Wave 35**.
- [ ] Add `lefthook.yml` (whitespace, `gitleaks`, `commit-msg` `Co-Authored-By:` & session-link guard, protected-path guard, `ruff`, `shellcheck`) + guard `alias ls=eza` with `[[ -t 1 ]]` — **Wave 35**.
- [ ] Delete 4 dead scripts (`scripts/startup_time.py`, `scripts/startup_time_test.py`, `scripts/paperclip-verify.sh`, `console/scripts/schema.mjs`) + empty root `runs/` — **Wave 35**.
- [ ] Prune landed `.claude/worktrees/` (396 dirs, >61.5 GB `target/`) & superseded `.claude/swarm/` archives (16 GB), reclaiming **100+ GB** — **Wave 35 (respect keep-list!)**.
- [ ] Replace stale 49 KB `docs/HANDOFF.md` (fixes wrong `MIT OR Apache-2.0` legal claim!) with lean `<100`-line `docs/STATUS.md`; archive old `PARITY.md` wave logs; add `CLAUDE.md -> AGENTS.md` symlink & lean `AGENTS.md` (`<=70` lines); update `.claude/agents/pgeng.md` & stale docs (`CI_AND_ORACLE.md`, `WASM.md`, `upgrading.md`, `KNOWN_GAPS.md`, `CLOUD.md`, `README.md`) — **Wave 35**.
- [ ] Consolidate `pr-source.yml` + `gate.yml` + `prerelease.yml` into clean unified workflows; migrate `console/scripts/*-check.mjs` to `node --test` — **Wave 36**.

### F. `#466` — Deterministic Code-Health & Lint Ratchet Gate
- [ ] Remove `-- -A warnings` from `.github/workflows/ci.yml:474`, add `[workspace.lints.clippy]` denies (`result_large_err = "deny"`, `missing_safety_doc = "deny"`, `undocumented_unsafe_blocks = "deny"`, `let_underscore_must_use = "deny"`, `allow_attributes_without_reason = "deny"`, `unsafe_op_in_unsafe_fn = "deny"`), and fix `scripts/ci-affected.py` blind spots — **Wave 35**.
- [ ] Build `scripts/check_code_health.py` + `scripts/code_health_baseline.json` + CI `code-health` job (hard checks + file/fn/`#[allow]`/`unsafe`/NUL-sentinel/GUC/planner-fallback ratchets + `include/pgarbor.h` ↔ FFI 1:1 check + `CONTRIB_EXTENSIONS` ∩ `CONTROLS` disjointness + `empty_list.inc` staleness + signed `.abs()` ban) — **Wave 35**.
- [ ] Add automated CI suites: all-52-extension install/update/non-superuser/non-default-schema/drop test, extension symbol bijectivity test, `EncryptedVfs` & deferred-commit matrix, C11 `pgarbor-pg-host` `-Werror` + ASan/UBSan, `bindings/node` & `editors/vscode` & `plugins/pgarbor` & `install.sh --self-test`, and PG 18.7 `regress`+`isolation` nightly/merge-queue gate (`#188`) — **Wave 35–36**.
- [ ] Fix `scripts/bench_vector_scale.py::start_pgarbor_server` flags (`serve <db.pga> --host 127.0.0.1 --port <port> --auth trust` instead of `--data-dir`/`--listen`) & capture live 10k/100k SIMD HNSW numbers — **Wave 35**.
