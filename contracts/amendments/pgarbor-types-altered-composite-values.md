# pgarbor-types: composite values read after their row type was altered

PostgreSQL 18.7 stamps composite datums with attribute versions (`src/backend/catalog/README.attver.md`)
and refuses to deform a stale one (22P07). `composite_type_mismatch` downgrades or disables that.

## Change

`IoConfig` gains `composite_mismatch: CompositeMismatch` (`Error` default, `Warn`, `Disabled`).
`record_version::check_fields` is called by `record_out`, `record_send`, field selection and the
places PL/pgSQL takes a composite value in. It gives back the fields to use under `warn`.

## What a value knows about its type

Nothing: `Datum::Record` and stored values are unchanged, so files of older builds read as before.
A field value carries its own representation, and a value is stale when a field's representation no
longer fits the attribute's type. Added and dropped attributes keep earlier values readable.

## Which layout a value has

A field value holds every attribute by position (possibly fewer than now) or the live ones only (PL/pgSQL
row variables, trigger rows). `check_fields` tells by the field types and gives a value that is not of the
full length back filled up to it. Where both layouts fit, as many fields as there are live attributes are
the live ones.

## Not covered (needs attribute versions)

- A change that keeps the representation (`bytea` to `bytea`, `varchar` to `text`) is not reported.
- Where the types of both layouts fit (an attribute added after one of the same type was dropped), an
  older value is read as holding the live attributes.
- `using outdated tuple descriptor when deforming row type` is never raised.
- `pg_attribute.attoptions` holds no `pg_attver`, and `binary_upgrade_set_next_attribute_versions`
  stays unimplemented.
- Under `composite_type_mismatch = warn` a stale value is read again from its PostgreSQL layout.
  That covers bool, the integer and float types, text and bytea. It is 0A000 after the warning for
  other field types, and where PostgreSQL reads past the value or returns bytes that are not text.

Building versions means a version per attribute in the catalog's `Column` (absent = 0) and one in
`Datum::Record`, where "unknown" is never reported, so that older values are not refused.
