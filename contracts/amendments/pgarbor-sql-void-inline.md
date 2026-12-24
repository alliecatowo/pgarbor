# Amendment: VOID-returning SQL functions are inlined

Status: landed with p20-small-c (create_function_sql regress file).

## Change

- `pgarbor-sql::binder::inline::is_candidate` no longer excludes `RETURNS VOID` (PG
  `inline_function` has no such exclusion; `check_sql_fn_retval` decides).
- `analyze_body`: for a VOID function whose body's last statement does not return VOID, the call
  is not inlined (returns None, no 42P13). The body `SELECT a + 1` of `voidtest1` stays a call, and
  `voidtest2`, whose body is `SELECT voidtest1(a + b)`, is inlined to `voidtest1(33)`.
