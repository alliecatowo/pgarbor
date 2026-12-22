# w1a-033 — transform_null_equals in the binder

Extends SQL-01 `BindContext` (binder/context.rs) with `transform_null_equals: bool`, the session
value of the `transform_null_equals` GUC. The pgarbor crate fills it from the GUC table in
`bind_context`; every other `BindContext` site passes `false` (no session facts there).

When true, `=` with a bare `NULL` literal on either side (looking through parentheses, as the
grammar does) binds as `IS NULL` on the other operand, as PostgreSQL does for the raw `A_Const`
case. `NULL::type` and `<>` are not transformed.
