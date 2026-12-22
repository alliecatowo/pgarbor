# pgarbor-catalog: shell, base, range and multirange types

`TypeDef` (CONTRACT) gains `Shell`, `Base(BaseTypeDef)`, `Range(RangeTypeDef)` and
`Multirange { range, constructors }`, so `CREATE TYPE` (shell, base and range forms) and
`ALTER TYPE ... SET (...)` can be recorded in the catalog and shown in `pg_type`.

A base type's I/O functions are `LANGUAGE internal`; its values are those of the builtin type that
owns the input function's C symbol. Constructor functions of a range type belong to the type and are
dropped with it.
