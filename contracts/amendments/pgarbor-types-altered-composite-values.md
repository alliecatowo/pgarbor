# pgarbor-types: composite values read after their row type was altered

PostgreSQL 18.7 stamps composite datums with attribute versions (`src/backend/catalog/README.attver.md`)
and refuses to deform a stale one (22P07). `composite_type_mismatch` downgrades or disables that.

## Change

`IoConfig` gains `composite_mismatch: CompositeMismatch` (`Error` default, `Warn`, `Disabled`).
`record_version::check_fields` is called by `record_out`, `record_send`, field selection and the
places PL/pgSQL takes a composite value in.

## What a value knows about its type

Nothing: `Datum::Record` and stored values are unchanged, so files of older builds read as before.
A field value carries its own representation, and a value is stale when a field's representation no
longer fits the attribute's type. Added and dropped attributes keep earlier values readable.

## Not covered (needs attribute versions)

- A change that keeps the representation (`bytea` to `bytea`, `varchar` to `text`) is not reported.
- `using outdated tuple descriptor when deforming row type` is never raised.
- `pg_attribute.attoptions` holds no `pg_attver`, and `binary_upgrade_set_next_attribute_versions`
  stays unimplemented.
- `composite_type_mismatch = warn` returns 0A000 on a mismatch: typed values cannot be read as
  another type, which is what PostgreSQL does after its warning.

Building versions means a version per attribute in the catalog's `Column` (absent = 0) and one in
`Datum::Record`, where "unknown" is never reported, so that older values are not refused.
