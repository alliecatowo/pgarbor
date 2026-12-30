# Parallel DDL: own/temp row types and `ANALYZE`/`VACUUM` sticky flag clearing

Amends [`catalog-parallel-ddl.md`](catalog-parallel-ddl.md) for two parallel-group concurrency races:

1. **Own and own-temp row types in `ddl_driver`.**
   `is_external_row_type(cx, oid)` treats a relation row type (or its array type) as safe for parallel DDL
   when its owning `Relation` (`r.rowtype == oid || r.array_type == oid`) satisfies
   `own_or_own_temp_relation(cx, rel.oid)` (created in the current transaction or living in this session's
   temporary namespace). No concurrent `DROP` from another session can remove such a type.
   `free_column` and `free_parent` check `is_external_row_type` instead of `is_row_type`, and
   `parallel_create_composite` returns `Result<bool>`. Thus a transaction that creates a composite type
   (for example `CREATE TYPE t_rec AS (x numeric)`) and then runs `CREATE TEMP TABLE pdt (id int, a t_rec)`
   stays on `ForShare` for `cat:version` instead of upgrading to `ForUpdate` and risking an AB-AB
   `ShareLock` deadlock. Committed external row types remain non-parallel.

2. **`clear_sticky_flags` in `ANALYZE`/`VACUUM`.**
   `ANALYZE` and `VACUUM` hold `ShareUpdateExclusive` on the target relation, which excludes concurrent
   inheritance, index, and trigger DDL on that relation. When clearing stale `pg_class` sticky flags
   (`had_subclass`, `had_index`, `had_trigger`) via `CatalogTxn::clear_sticky_flags`:
   - If `own_relation(cx, oid)` is true, run `run_ddl` under `with_parallel_ddl(cx, true, ...)` without
     `try_lock_ddl(false)` `ForUpdate` `SkipLocked`, so concurrent parallel DDL holding `ForShare` on
     `cat:version` cannot leave `relhassubclass` stale.
   - If `own_relation(cx, oid)` is false (committed relation), run both `try_lock_ddl(false)` and `run_ddl`
     under `with_parallel_ddl(cx, true, ...)`, so `ANALYZE`/`VACUUM` takes `ForShare` `SkipLocked` and
     shares `cat:version` with concurrent parallel DDL while still skipping without blocking when an
     exclusive `ForUpdate` DDL writer holds the lock.
   - Note on `lock_catalog_version`: if another transaction commits parallel DDL after the statement
     snapshot began, `lock_key` reports `LockOutcome::Changed` even when this transaction already holds
     `ForShare` on `cat:version`. Because statistics row keys are excluded from `note_catalog_write` and
     `own_stats_stamp_key` lives in `SpaceId::BRANCH_META` (not `SpaceId::CATALOG`),
     `catalog_written_this_statement()` remains false after `store::store`, so `lock_catalog_version`
     returns `catalog_retry()` instead of leaving flags stale. Inside `BEGIN;` blocks, `run_stmt.rs:426`
     retries under all isolation levels (calling `renew_catalog()` under `REPEATABLE READ`/`SERIALIZABLE`)
     and clears the flags; outside `BEGIN;`, `vacuum_in_own_transactions` retries under `READ COMMITTED`. `lock_catalog_version` is intentionally left
     unchanged so general parallel DDL in multi-statement transactions still restarts on concurrent
     catalog commits.
