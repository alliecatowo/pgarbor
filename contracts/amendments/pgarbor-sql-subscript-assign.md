# pgarbor-sql: element assignment in UPDATE SET

`ExprKind` (CONTRACT) gains `SubscriptAssign(SubscriptAssignExpr { container, subscripts, value })`, PG's
`SubscriptingRef` with an assignment source. `AssignTarget` and `Assignment` are unchanged: `SET p[1] = v`
is an ordinary assignment of `SubscriptAssign(p, [1], v)` to `p`, and several element assignments to one
column nest. The parser passes the target and value to the binder as a call named by
`SUBSCRIPT_ASSIGN_MARKER`, which keeps their source positions.

Only `point`, `line`, `lseg` and `box` bind to it. Array and jsonb element assignment remain 0A000 SQL-28.
