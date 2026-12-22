# catalog: resolve_class reports a missing explicit schema as 3F000

`CatalogSnapshot`-side `resolve_class(schema, name)` (contract: `contracts/crates/pgarbor-catalog.md`,
CONTRACT-marked) now returns 3F000 `schema "s" does not exist` when an explicit schema `s` does not
exist. PostgreSQL's `RangeVarGetRelidExtended` raises that error before looking up the relation, so
`REFRESH MATERIALIZED VIEW nos.mv` (and every other relation name resolved through this method) fails
with the schema error instead of 42P01 `relation "nos.mv" does not exist`.

Unqualified names are unchanged. Explicit schemas that exist behave as before: a missing relation is
still 42P01 `relation "s.t" does not exist`.
