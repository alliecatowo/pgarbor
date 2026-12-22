# sql — CoerceToDomain for container literals (INTEGRITY-VALUES)

`CoerceToDomain` (pgarbor-sql `ir/expr.rs`) now also stands for a literal of an array or composite
type that holds a domain somewhere inside (`'{1,-1}'::posint[]`, `'(-1,x)'::r`). The binder
(`binder/coerce.rs`, `coerce_unknown`) wraps such a literal, and the executor checks every element and
field value (`exec/eval_cast.rs`, `check_value_domains`), as PG's input function does while it builds
the value.

Changes to the marked struct:

- New field `pos: Option<u32>`. It is set only for the unknown-literal form, so that the error carries
  the literal's position (PG reports it). `None` elsewhere, including `ROW(...)` and `ARRAY[...]`.
- `PartialEq` is implemented by hand and ignores `pos`, like `ColumnRef`.

Removed: the binder's `unchecked_array_input`, which read an array of domains as the base element type
and relied on element `DomainCheck` steps of the array coercion.

New helper: `pgarbor_types::registry::contains_domain` (depth-limited walk over element and non-dropped
field types).
