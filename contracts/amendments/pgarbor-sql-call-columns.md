# pgarbor-sql: `BoundCall::columns`

`BoundCall` gains `columns: Vec<OutputColumn>`, the row a `CALL` returns (OUT / INOUT parameters,
polymorphic types resolved by the binder), and `BoundStatement::result_columns()` reports it.

Reason: the extended protocol describes a statement before running it. PostgreSQL sends a
`RowDescription` for a `CALL` with output parameters; without the columns at bind time the portal
described none and could not encode the returned row. The executor now uses the same list.
