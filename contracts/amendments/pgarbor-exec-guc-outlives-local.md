# Amendment: GucAccess::set_outlives_local

Crate: pgarbor-exec (trait `GucAccess`), pgarbor (impl on `GucTable`).

Adds a defaulted method `set_outlives_local(name) -> bool`: true when a plain `SET` (not
`SET LOCAL`) has replaced a local setting of `name` at the current transaction level. Used when a
function's `SET` clause ends: PostgreSQL keeps an ordinary `SET` made inside the body in force
(see CREATE FUNCTION, SET clause) and restores only the `SET LOCAL` value. The default returns
`false`, so adapters without a setting stack keep the previous behavior.
