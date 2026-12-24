# Amendment: positions of type-string parse errors

Status: landed with p17-errors-positions.

## Change

- `pgarbor-types::names::parse_type_string` (regtype input, `to_regtype`, `format`) keeps the offset of a
  syntax error inside the type string, which PG 18.6 reports for a call made while the statement runs
  (`to_regtype('syntax error ((')` has position 8).
- A literal coerced while the statement is analyzed (`'int x'::regtype`, `cast('int x' as regtype)`) has the
  error at the literal instead, which replaces the offset.
