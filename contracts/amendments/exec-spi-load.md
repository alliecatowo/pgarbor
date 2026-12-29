# Amendment: `exec-spi-load`

## Summary
Adds `EngineServices::load_library(&self, guc: &dyn GucAccess, file: &str, is_superuser: bool) -> Result<Vec<PgError>>` so `LOAD 'library'` executes inside SPI (functions and `DO` blocks) with the same built-in library registry, `$libdir/plugins/` non-superuser restriction, `reserve_prefix` warnings, and `SQL-14` / `58P01` errors as top-level `LOAD`.

## Contract
- `EngineServices::load_library(&self, _guc: &dyn GucAccess, _file: &str, _is_superuser: bool) -> Result<Vec<PgError>>` defaults to `Err(PgError::internal("LOAD requires a session"))` for hosts without a session GUC table.
- `Session`'s implementation delegates to `crate::session_load::load_library(guc, is_superuser, file)`, passing the live `RoleGraph::is_superuser(current_user)` privilege (top-level passes `self.guc.show("is_superuser")? == "on"`).
- SPI callers must enforce `restricted_operation(cx, "LOAD")?` and deliver every returned warning via `cx.notice(warning)`.
