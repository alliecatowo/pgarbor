# pgarbor-catalog amendment: built-in typmod procedures and C probin

- `pg_type.typmodin` / `typmodout` of a built-in type are the procedures named in PostgreSQL's catalog data.
  The reference dump has no such columns, so they come from `crates/pgarbor-types/gen/pg_type_typmod.csv`
  (oid, typmodin, typmodout names; a read-only SELECT on the oracle) into the generated `BUILTIN_TYPMOD`.
  Replaces the 0 this module documented for them.
- `pg_proc.probin` of a built-in C function is its library, e.g. `$libdir/cyrillic_and_mic`, from
  `crates/pgarbor-types/gen/pg_proc_probin.csv` into the generated `BUILTIN_PROBIN`. The reference dump
  has no probin column either. `contracts/reference` is unchanged.
