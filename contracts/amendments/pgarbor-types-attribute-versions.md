# pgarbor-types: attribute versions, and composite values that say with which they were made

Replaces `pgarbor-types-altered-composite-values`. PostgreSQL 18.7 gives every attribute a version and stamps
composite datums with it (`src/backend/catalog/README.attver.md`). A value its type can no longer read is refused with
22P07, or treated as `composite_type_mismatch` says. PGArbor used to guess from the types of the fields.

## Versions

- `Column.version: u64` (serde default 0: from a file without versions). It is shown first in
  `pg_attribute.attoptions` as `pg_attver=N`, but kept apart from `Column.options`: ALTER COLUMN SET / RESET of it is
  ignored, and dumps leave it out. PGArbor's own system relations have none.
- A new relation has one version for all its attributes, an added attribute gets one of its own, and ALTER ... TYPE,
  to the same type too, gives the attribute and every later one a new one. A drop changes none.
- `OidSource::next_attribute_version(above)` gives them out for the whole file. The number is larger than any given
  before, than the commit position and than `above`, and is not rolled back. The meta record `attribute_version` keeps
  it with each commit and prepared transaction; exports and detached branches take it along.
- A version above `i64::MAX` was written into the catalog by hand; counting past it is XX000 "version of attribute is
  not increasing".
- `branch apply` disregards a difference in versions alone, unless a column, domain or range is made of the row type
  (rows of the branch would then carry versions the parent does not know).
- PGArbor is never in binary upgrade mode: all `binary_upgrade_*` functions raise PostgreSQL's 55P02 for that.

## Values

`Datum::Record` holds a `Record`: the fields and `Option<Stamp>` (type OID and version of the last attribute).
`Datum::record(fields)` makes an anonymous row.

- A value **with** a stamp has a field for every attribute by position, dropped ones included, and possibly fewer than
  there are now. It keeps its type where it is seen as `record` or as a domain (`record_version::own_type`).
- A value **without** one is an anonymous row, or comes from a file of an older build. Only such a value is still judged
  by its field types (`fit_by_types`), so nothing is refused that was read before. Where its type stops being named (an
  aggregate over `record`) it gets a stamp (`record_version::named`).
- `record_version::{stamped, planned}` make values, `check_fields` / `readable` check them, `attributes` pairs fields
  with the live attributes. `RowExpr.version` is the version at the time the row was bound, so a row that an earlier
  plan makes after an ALTER is refused like in PostgreSQL. Equality of `Record` compares the fields only.
- PL/pgSQL variables hold live fields and a `RowLayout`, the definition they were assigned under. A variable goes into
  another without a version check if both know the same attributes, else 55000. One that holds no row takes it as
  any value.

## File format

- Tuple tag `T_COMPOSITE` (0x22, row format 2): type OID, version, count, fields. Rows without composite values are
  byte for byte what they were.
- `FEATURE_COMPOSITE_VERSIONS` (1 << 37) is required once a value with a stamp is stored, so an older build refuses the
  file instead of misreading it. A file that was only read, or holds no composite values, stays open to older builds.
- ALTER TYPE ADD / DROP ATTRIBUTE rebuilds the indexes of the tables that store the type, whose keys have a part for
  each attribute. Stored values are rewritten only when they have no stamp and an attribute was dropped.
- Such a rebuild, like the ones of CLUSTER and VACUUM FULL, checks no constraint, as in PostgreSQL: a drop can make
  keys of a unique index equal. The index keeps the other rows of a key under `[key][rowid]`, the form deferrable
  indexes use, and a unique index on a type of the database looks for such entries before it calls a key free.
- PostgreSQL keeps the entries of an index whose key expression makes composite values, also in a table that does
  not store the type, and compares them with the missing attributes as NULLs. PGArbor writes such indexes again, so it
  evaluates the expression during ALTER TYPE: an expression that fails under the new attributes (a function that still
  assigns a dropped field) makes the ALTER TYPE fail, where PostgreSQL only fails at the next row.

## Not covered

- PostgreSQL keeps the cached plans of functions and prepared statements when only a row type they have a constant of
  is altered, and refuses the constant. PGArbor plans again and gives the value in the new type.
- A change that another session commits while a statement runs, or that a function the statement calls makes itself,
  is seen by the next statement, not in the middle. PostgreSQL sees it at the next lock or command, and so refuses
  the earlier values in the isolation tests rowtypes-alter and eval-plan-qual-rowtype-alter; PGArbor gives the values
  as they were when the statement began.
- Under `composite_type_mismatch = warn` a value is read again from its PostgreSQL layout for bool, the integer and
  float types, text and bytea. Other field types are 0A000 after the warning.
