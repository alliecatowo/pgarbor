# Drop-In Verification Matrix (`#189`)

Live verification run on **2026-12-29** against `pgarbor-wave36` (`pgarbor 0.1.0-pre-alpha.5`, base commit `eb5ba6825`) using **only locally installed tools, offline caches, and already-running Docker containers** (zero downloads, zero `pip install` / `npm install` / `docker pull`).

PostgreSQL 18.7 CLI tools were executed from the existing `pgarbor-oracle-187` container connecting over TCP to PGArbor served with `--host 0.0.0.0 --allow-nonloopback --auth scram-sha-256` (no plaintext credentials on argv or logs).

## Summary

| Suite | Command | Versions | Pass | Fail | Skip |
|---|---|---|---:|---:|---:|
| CLI / Backup / `pgbench` / GUI catalog (`--self-test`) | `python3 tests/apps/dropin_tools_matrix.py --self-test` | Python 3.14.10 (stdlib) | 6 | 0 | 0 |
| CLI / Backup / `pgbench` / GUI catalog (live) | `python3 tests/apps/dropin_tools_matrix.py --pgarbor-bin <pgarbor-wave36> --docker-pg-container pgarbor-oracle-187` | `psql`/`pg_dump`/`pg_dumpall`/`pg_restore`/`pgbench` 18.7 (Debian `18.7-1.pgdg13+5`) | **47** | **2** | 0 |
| Supabase / PostgREST / CDC / `pg_dump` | `uv run --offline --no-project --with 'psycopg[binary]' python3 tests/apps/supabase_dropin_matrix.py --docker-pg-container pgarbor-oracle-187` | `psycopg` 3.3.11, PG 18.7 oracle (`pgarbor-harness-pg187`), `wal_level=logical` | **48** | 0 | 0 |
| SQLAlchemy / `pgvector` / MCP | `uv run --offline --no-project --with sqlalchemy --with 'psycopg[binary]' --with pgvector python3 tests/apps/orm_dropin_matrix.py --pgarbor-bin <pgarbor-wave36>` | SQLAlchemy 2.1.10, `psycopg` 3.3.11, `pgvector` 0.5.1, 13 MCP tools | **13** | 0 | 0 |
| Multi-ORM & drivers | `uv run --offline --no-project --with django --with 'psycopg[binary]' --with asyncpg --with psycopg2-binary python3 tests/apps/multi_orm_matrix.py --pgarbor-bin <pgarbor-wave36>` | Django 6.1.4, `asyncpg` 0.32.0, `psycopg2` 2.9.13, Go `pgx` v5.13.0 (`go1.27.3`) | **27** | 0 | 0 |

Total live checks executed: **135 passed, 2 failed (`CAT-49`), 0 skipped** (plus 6/6 self-tests).

## Breakdown: `tests/apps/dropin_tools_matrix.py`

| Category | Pass | Fail | Key checks |
|---|---:|---:|---|
| `psql` meta-commands | 22 | **2** | `\l`, `\dn+`, `\du+`, `\dg+`, `\dt+`, `\d+` (incl. FK/trigger/partitioned table), `\di+`, `\dv+`, `\dm+`, `\ds+`, `\df+`, `\dT+`, `\dD`, `\dC`, `\dS`, `\dx`, `\dp`, `\conninfo`, `\x` + `\timing`, `\copy` CSV TO/FROM round-trip. Failures: `\l+` and `\db+` with >1 DB (`CAT-49`). |
| GUI introspection (DBeaver / pgAdmin queries) | 12 | 0 | `pg_database`, `pg_namespace`, `pg_class`/`relrowsecurity`, `pg_attribute`/`col_description`, `pg_constraint`, `pg_index`/`pg_am`, `pg_proc`, `pg_roles`/`pg_auth_members`, `pg_enum`/`pg_trigger`, `pg_extension`/`pg_available_extensions`, `pg_stat_activity`/`pg_locks`/`pg_settings`, `pg_stat_user_tables`/`pg_statio_user_tables`/`pg_stat_user_indexes`, `pg_publication`/`pg_replication_slots`/`pg_event_trigger`/`pg_depend`/`pg_shdepend`/`pg_rewrite`/`pg_collation`/`pg_ts_config`/`pg_inherits`/`pg_opclass`, `pg_get_partkeydef`. |
| `pg_dumpall` | 4 | 0 | Roles (`app_group`, `app_reader`), `SCRAM-SHA-256` password verifier dump & restored TCP login, role GUCs (`ALTER ROLE ... SET statement_timeout = '5s'`), DB GUCs (`ALTER DATABASE app_extra SET work_mem = '8MB'`), role membership, object & `ALTER DEFAULT PRIVILEGES` grants, `DOMAIN`, `PARTITION BY RANGE` + `ATTACH PARTITION`, and 2 databases (`postgres` + `app_extra`). Full dump: `15,175 B`. |
| `pg_dump` / `pg_restore` | 2 | 0 | `pg_dump -Fc` (`11,116 B`) and `pg_dump -Ft` (`24,576 B`) restored into fresh PGArbor instances with `--exit-on-error`. |
| `pgbench` | 6 | 0 | All 6 smoke runs completed with `0` failed transactions; TPC-B balance invariants (`sum(abalance) = sum(bbalance) = sum(tbalance)`) verified on both fast and durable runs. |

### `pgbench` Results (explicit durability disclosure)

All `pgbench` runs used PostgreSQL 18.7 `pgbench` inside `pgarbor-oracle-187` over Docker-to-host bridged TCP (`host.docker.internal`) with `scale = 1` (100,000 rows in `pgbench_accounts`). Numbers are single-run smoke measurements, not cross-engine benchmarks.

| Check | Durability flags | Protocol / workload | Clients / threads | Txns | Failed | TPS | Avg latency | Balance invariant |
|---|---|---|---:|---:|---:|---:|---:|---|
| `tpcb_fsync_off_smoke` | `fsync=off, synchronous_commit=off` | TPC-B (`-T 3`) | 4 / 2 | 1,746 | 0 | 582.06 | 6.872 ms | `100000\|98550\|98550\|98550` |
| `select_only_fsync_off_smoke` | `fsync=off, synchronous_commit=off` | Select-only (`-S -T 2`) | 4 / 2 | 9,571 | 0 | 4,813.26 | 0.831 ms | n/a |
| `tpcb_protocol_simple_fsync_off` | `fsync=off, synchronous_commit=off` | `-M simple -t 50` | 2 / 2 | 100 | 0 | 540.63 | 3.699 ms | n/a |
| `tpcb_protocol_extended_fsync_off` | `fsync=off, synchronous_commit=off` | `-M extended -t 50` | 2 / 2 | 100 | 0 | 658.46 | 3.037 ms | n/a |
| `tpcb_protocol_prepared_fsync_off` | `fsync=off, synchronous_commit=off` | `-M prepared -t 50` | 2 / 2 | 100 | 0 | 422.28 | 4.736 ms | n/a |
| `tpcb_fsync_on_smoke` | `fsync=on, synchronous_commit=on` | TPC-B (`-t 20`, durable) | 2 / 2 | 40 | 0 | 110.65 | 18.074 ms | `100000\|8893\|8893\|8893` |

## Real Gaps & Notes Caught

1. **`CAT-49` (`0A000`) — Multi-database size calls break `psql \l+` and `\db+` (real gap):**
   - `psql \l+` with >1 database returns:
     `ERROR:  size of a database other than the current one is not supported by PGArbor yet` (`DETAIL: pgarbor-unimplemented: CAT-49`)
   - `psql \db+` with >1 database returns:
     `ERROR:  size of a tablespace that another database uses is not supported by PGArbor yet` (`DETAIL: pgarbor-unimplemented: CAT-49`)
   - Any GUI client (pgAdmin / DBeaver) that calls `pg_database_size(d.oid)` or `pg_tablespace_size(t.oid)` across all databases on a multi-DB PGArbor instance will hit `CAT-49`.
2. **`pg_dumpall` restore into a fresh cluster (expected PostgreSQL 18.7 behavior):**
   - `pg_dumpall` unconditionally emits `CREATE ROLE postgres;` (identical to PG 18.7's own `pg_dumpall --globals-only`), so restoring into a freshly initialized PGArbor cluster emits 1 expected `ERROR:  role "postgres" already exists` line.
   - Restoring without `--no-role-passwords` overwrites the destination `postgres` password with the source's `SCRAM-SHA-256` verifier (also identical to PG 18.7); `psql`'s subsequent `\connect <db>` requires matching credentials.
3. **PG 18.7 compatibility check (not a bug):**
   - `pg_get_partdef(oid)` does not exist in PostgreSQL 18.7 either; PG 18.7 provides `pg_get_partkeydef(oid)` and `pg_get_partition_constraintdef(oid)`, and PGArbor matches (`pg_get_partkeydef` returned `RANGE (day)`).

## Zero-Regression Re-Runs

- `tests/apps/supabase_dropin_matrix.py` (`wal_level=logical`): **48/48 PASS** (PostgREST introspection, RLS/JWT, `pgcrypto`/`uuid-ossp`/`pg_trgm`/`pg_stat_statements`, `pgvector` HNSW/iterative/quantized, `pgjwt`/`supabase_vault`/`pg_cron`/`pg_net`/`pg_jsonschema`, `LISTEN`/`NOTIFY`, live `pgoutput` CDC, `psycopg3` binary wire, PgBouncer-style statement reuse, bidirectional plain & `-Fc` `pg_dump`).
- `tests/apps/orm_dropin_matrix.py`: **13/13 PASS** (SQLAlchemy 2.1.10 declarative/relationships/views/inspect/savepoints/bulk RETURNING/CTE+window/FK cascade/DDL migrations, `pgvector` 0.5.1 binary wire + typmod + HNSW, 13/13 MCP stdio JSON-RPC tools).
- `tests/apps/multi_orm_matrix.py`: **27/27 PASS** (Django 6.1.4 `8/8`, `asyncpg` 0.32.0 `6/6`, `psycopg2` 2.9.13 `6/6`, Go `pgx` v5.13.0 `7/7`).

## Unverified Stacks (Need Owner-Approved Installs / Downloads)

These tools/packages are **not** installed or cached offline on this machine and were honestly skipped:

| Stack | Local status | What is needed to verify live |
|---|---|---|
| **PgBouncer** | Not installed; no Docker image | Install `pgbouncer` or approve pulling `pgbouncer` image for live transaction-mode pooling E2E |
| **PostgREST** | Not installed; no Docker image | Install `postgrest` or approve pulling `postgrest/postgrest` image for live HTTP API E2E (SQL introspection queries already pass 21/21 in `supabase_dropin_matrix.py`) |
| **Alembic** | Not installed; not in offline `uv` cache | Approve `uv` install of `alembic` |
| **Prisma** (`tests/apps/prisma`) | `node` v24.22.2 & `pnpm` 12.18.0 present; `node_modules` missing | Approve `pnpm install --frozen-lockfile` in `tests/apps/prisma` |
| **Drizzle** (`tests/apps/drizzle`) | `node` v24.22.2 & `pnpm` 12.18.0 present; `node_modules` missing | Approve `pnpm install --frozen-lockfile` in `tests/apps/drizzle` |
| **`node-pg` + `node-pg-migrate`** (`tests/apps/node-pg`) | `node` v24.22.2 & `pnpm` 12.18.0 present; `node_modules` missing | Approve `pnpm install --frozen-lockfile` in `tests/apps/node-pg` |
| **`sqlx` 0.8.6** (`tests/apps/sqlx`) | `cargo` 1.97.0 present; offline `cargo metadata --locked` reports missing crates | Approve `cargo build --release --locked` with network access |
| **JDBC / Flyway** | No JDK (`java` is macOS stub only); no `mvn`/`gradle` | Install JDK + Flyway / PostgreSQL JDBC driver |
| **Npgsql (.NET)** | `dotnet` 10.0.405 present; Npgsql NuGet package not cached | Approve `dotnet restore` of `Npgsql` |
| **Rails ActiveRecord** | System `ruby` 2.6.10 / Bundler 1.17.2 only; no `pg` or `activerecord` gem | Install modern Ruby + `pg` + `activerecord` |
| **PHP PDO_PGSQL** | Not installed | Install PHP with `pdo_pgsql` |
| **DBeaver / pgAdmin desktop apps** | Not installed | Catalog SQL queries verified above; desktop UI click-through unverified |
| **Testcontainers** | Not installed | Install Testcontainers SDK (Python/Node/Java/Go) |
