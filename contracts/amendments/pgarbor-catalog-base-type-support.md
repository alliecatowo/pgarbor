# pgarbor-catalog: analyze and subscript functions of base types

`BaseTypeDef` gains `analyze: Oid` and `subscript: Oid` (0 = none), for `pg_type.typanalyze` and
`typsubscript`. Both are skipped when 0 and default to 0, so a catalog written before reads unchanged.

Also for `CREATE TYPE` / `ALTER TYPE SET`:

- `TYPMOD_IN` and `TYPMOD_OUT` may name the functions of `numeric`, `varchar`, `bpchar`, `bit` or `varbit`,
  when the type's input function is of that same type (or comes from a native library).
- A definition whose declared layout differs from the values of its input function is accepted, as in
  PostgreSQL. Its values are refused (0A000, CAT-18) where they are read or written.
