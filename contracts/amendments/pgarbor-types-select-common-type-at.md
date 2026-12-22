# Amendment: pgarbor-types `select_common_type_at`

Scope: `crates/pgarbor-types/src/resolve/coerce.rs` (CONTRACT section `select_common_type`).

Added `select_common_type_at(env, types, context) -> Result<Oid, (PgError, Option<usize>)>`, which
returns the index into `types` of the input whose type could not be merged (the `cannot be matched`
failure). `select_common_type` keeps its signature and behavior; it delegates and drops the index.

Reason: PG reports `UNION/CASE/COALESCE types X and Y cannot be matched` at the location of the
offending expression. The binder (`pgarbor-sql` `coerce_to_common`) needs the index to attach it.
