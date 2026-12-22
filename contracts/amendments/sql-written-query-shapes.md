# sql / catalog: keep how a query was written

Stored views and rules print the shape the user wrote, so these types gained fields:

- `JoinItem`: `using`, `using_alias`.
- `WindowDef`: `copies`, `copied_order`.
- `GroupBy`: `written`, with the `GroupingNode` tree (ROLLUP, CUBE, GROUPING SETS as written).
- `ColumnNamer`: `merged_column`, the name of a merged JOIN USING column.

The fields carry printing information only; binding and execution do not read them.
