# pgarbor-exec: `GucAccess::routine_setting`

`routine_setting(name, values)` validates a routine's `SET` clause and returns the `proconfig` entry
(canonical name, list values flattened). It has a default for adapters without a setting table.
`pgarbor_catalog::Function.extensions` (serde default) records `DEPENDS ON EXTENSION`.
