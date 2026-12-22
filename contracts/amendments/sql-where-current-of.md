# WHERE CURRENT OF

`ExprKind::CurrentOf(args)` (crate `pgarbor-sql`, `ir::expr`) is the WHERE clause of
`UPDATE | DELETE ... WHERE CURRENT OF cursor`. `args` are the cursor's name (a text constant, or a
`refcursor` parameter in PL/pgSQL), then `tableoid` and the int8 row id of the target's row. The planner
resolves the row id to the slot after the table's columns, which a DML target scan always has.

`RowSource::positions` (crate `pgarbor-exec`, `runtime`) reports the table rows behind the row an
operator returned last. Its default says nothing, which makes a cursor over that operator "not a simply
updatable scan". Cursors keep these per row (`cursors::CursorPositions`), because they hold their rows
from the time they are opened.
