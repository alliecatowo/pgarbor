# Rows of a running query (pgarbor, pgarbor-exec, pgarbor-wire)

- `pgarbor_exec::outlet`: `ExecContext::stmt.outlet`, when set, takes the full batches of a top-level SELECT
  while `execute_plan` runs it; a result smaller than one batch is returned as before. On an error the
  rows produced before it are put first.
- `pgarbor::Session::set_row_sink` (`row_stream::RowSink`): with a sink installed, simple Query, SQL
  EXECUTE and Execute on a query portal deliver those batches through it, and their results carry no rows
  for them. A statement that sent rows is not restarted after a catalog change.
- Without a sink (embedded API) nothing changes.
