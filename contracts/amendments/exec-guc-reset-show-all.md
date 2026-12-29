# Amendment: `exec-guc-reset-show-all`

**Date:** 2026-12-29
**Wave:** 58 (`EXE-06`)
**Affected contract:** `crates/pgarbor-exec/src/context.rs` (`GucAccess`)

## Change

Add two default methods to `pgarbor_exec::context::GucAccess`:

```rust
/// `RESET ALL`.
fn reset_all(&self) -> Result<()> {
    Err(PgError::internal("settings can only be reset in a session"))
}
/// `SHOW ALL` rows `(name, setting, description)` sorted by name (hidden excluded).
fn show_all(&self) -> Result<Vec<(String, String, String)>> {
    Err(PgError::internal("settings can only be shown in a session"))
}
```

Implement both in `impl pgarbor_exec::GucAccess for GucTable` (`crates/pgarbor/src/guc.rs`), delegating directly to `GucTable::reset_all(self)` and `GucTable::show_all(self)`.

## Rationale

PostgreSQL 18.7 allows `RESET ALL` and `SHOW ALL` inside procedural/SPI functions (e.g., `DO $$ BEGIN RESET ALL; END $$`, `RETURN QUERY SHOW ALL`). Exposing `GucTable::reset_all` and `GucTable::show_all` via `GucAccess` preserves unit-formatted display values, `auto_explain` placeholders, `GUC_NO_RESET_ALL` exclusions, and transaction rollback semantics while keeping non-session test adapters unchanged via default methods.
