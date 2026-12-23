# Amendment: type-string parse errors carry no inner position

Status: landed with p17-errors-positions.

## Change

- `pgarbor-types::names::parse_type_string` (regtype input, `to_regtype`, `format`) drops the position
  of a syntax error inside the type string. That offset counts characters of the string, not of the
  statement, and it leaked into the statement's error (`select 'int x'::regtype` reported position 5).
- The error keeps its message and context `invalid type name "..."`. The caller places it at the
  string literal, as PG does (`select 'int x'::regtype` and `cast('int x' as regtype)` point at the literal).
- Runtime calls such as `to_regtype('int x')` still have no position here; PG points at the function name.
