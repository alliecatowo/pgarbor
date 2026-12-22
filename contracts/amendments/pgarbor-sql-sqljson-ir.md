# pgarbor-sql: SQL/JSON expression nodes

`ExprKind` gains `SqlJson` (`JSON_EXISTS`, `JSON_QUERY`, `JSON_VALUE`), `JsonTable` (only as the
expression of a function FROM item), `IsJson` and `JsonCtor`.

- `SqlJsonExpr::coercion` is an expression over `CaseTestValue` (of type `coerce_from`) that turns
  the selected item, already read by the returning type's base input, into the returning type.
- A `JsonTable` function item yields one `record` per row with the columns in declaration order.
- `parser_sqljson` rewrites the clauses sqlparser cannot parse into calls of functions whose names
  contain NUL, for both statements and stored expression text.
