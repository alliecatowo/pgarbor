# pgarbor-sql: element and field assignment in INSERT, array elements in UPDATE

Supersedes the scope line of `pgarbor-sql-subscript-assign.md` ("Only point, line, lseg and box bind to
it"): array element and slice assignment now bind in UPDATE `SET` and in INSERT column lists.

## IR (CONTRACT)

- `SubscriptAssignExpr` gains `is_slice: bool`, and `subscripts` becomes `Vec<SubscriptItem>` (the read
  form, so a slice keeps its bounds). A NULL array container is an empty array (PG `array_set`). A written
  slice or index bound that evaluates to NULL is 22004; an omitted slice bound is open.
- New `ExprKind::FieldAssign(FieldAssignExpr { container, field, field_name, value })`: PG `FieldStore`.
  A NULL composite container reads as a row of NULL fields, so the result is never NULL.
- `InsertTargetCol` gains `indirect: Option<Indirect>`. `Indirect { kind: IndirectKind, pos }` names the
  part a cell assigns into (`Element` or `Field(name)`) and the column entry's position. It selects PG's
  coercion wording: `subscripted assignment to "c" requires type T but expression is of type U` or
  `subfield "f" is of type T but expression is of type U` (42804, with the rewrite hint).

## Binding

- A parenthesised INSERT column-list entry with subscripts or fields is one marker identifier,
  `INSERT_TARGET_MARKER` followed by its source text (the ON CONFLICT expression marker's pattern). The
  binder parses the text with `parse_expr_text` (`binder/insert_target.rs`).
- The entries of one target column fold into one value in source order, starting from the column's NULL
  base (`fold`). The folded value is assignment-coerced to the column type, so domain checks run.
  Duplicates: a whole column with any part of it is 42701; parts may repeat (later wins).
- `DEFAULT` into a part is 0A000 with the wording of the first step (`cannot set a subfield to DEFAULT`,
  `cannot set an array element to DEFAULT`).

## Still 0A000 (SQL-28)

- Subscript assignment into a fixed-length geometric column in INSERT.
- Indirected INSERT entries under OVERRIDING USER VALUE, and indirected MERGE INSERT entries.
- Field assignment in UPDATE `SET c.f = ..` (not part of this amendment).
