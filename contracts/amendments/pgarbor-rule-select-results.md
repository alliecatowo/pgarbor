# SELECT actions of rules return their rows

- `StatementOutput` gains `earlier: Vec<StatementResult>`: result sets that come before `result`. A statement
  of a simple Query message to which rules added SELECTs returns one result set for each of them. The last one is
  `result` and carries the statement's command tag; the others have an empty tag.
- On the wire each is a RowDescription and its DataRows; one CommandComplete follows the last (PostgreSQL
  `PortalRunMulti`). The extended protocol, PL/pgSQL and SQL functions do not see these rows, and neither does a
  statement that has RETURNING.
- `Session::simple_query_raw_with` and `simple_query_streaming_checked` call the check once per result set.
- `ExecStatementJson` gains `earlier`, left out when empty. The FFI `exec` returns each result set as a result.
