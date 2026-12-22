# Amendment: pgarbor-sql INSERT target position and common-type error position

- `InsertTargetCol` gains `pos: Option<u32>`, the position of the column entry in the INSERT column
  list. `bind_insert_source` uses it for "INSERT has more target columns than expressions" (PG reports
  the first target column without an expression). Other constructors pass `None`.
- `coerce::coerce_to_common` attaches the position of the argument that first breaks the common type
  to the 42804 `<context> types A and B cannot be matched` error (PG `select_common_type` reports at
  `exprLocation(which_expr)`). Affects VALUES, UNION/INTERSECT/EXCEPT, CASE-like and IN lists that carry
  argument positions.
