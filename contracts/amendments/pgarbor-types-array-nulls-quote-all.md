# Amendment: `array_nulls` and `quote_all_identifiers` in `IoConfig`

Status: landed with Wave 85 Lane C.

## Change

- `pgarbor-types::IoConfig` gains two boolean GUC-derived fields (both unchanged at PG 18.7 defaults):
  - `pub array_nulls: bool` (default `true`, PG GUC `array_nulls`).
  - `pub quote_all_identifiers: bool` (default `false`, PG GUC `quote_all_identifiers`).
- `pgarbor::guc_derive::io_config` populates both fields from the session `GucTable`.
- `pgarbor-types::array::io`: `read_array_token` takes `array_nulls: bool` from `ctx.config.array_nulls`;
  when `false`, unquoted `NULL` (any case) is read as a literal element instead of SQL NULL, matching
  PostgreSQL 18.7 `arrayfuncs.c`. `array_out` continues to quote `"NULL"` unchanged.
- `pgarbor-types::text::format`: adds `pub fn quote_identifier_with(ident: &str, quote_all: bool) -> Result<String>`
  (which always double-quotes with `""` escaping and runs `quote_ident_check` when `quote_all` is `true`).
  `quote_identifier(ident)` delegates to `quote_identifier_with(ident, false)` for backwards compatibility.
  Both `quote_ident` and `format('%I', ...)` pass `ctx.io.quote_all_identifiers`.
- `pgarbor-sql::deparse`: adds `DeparseCtx::quote_ident(&self, s: &str) -> Result<String>` and
  `Printer::quote_ident(&self, s: &str) -> Result<String>` delegating to
  `quote_identifier_with(s, self.io.quote_all_identifiers)`, and carries `quote_all: bool` on
  `ScopeNamer` so deparsed identifiers honor `quote_all_identifiers`.
