# Cursors run their query as their rows are fetched

- `RowSource` gains `read_both_ways` (default: false) and `prev` (default: XX000). A plan whose nodes
  cannot be read backwards gets a `Materialize` on top when a cursor needs to go back.
- `ExecTxn::pin_view` keeps the snapshot of an open query; the default clones the view.
- `EngineServices::session_key` tells the sessions of a process apart (default: from `backend_pid`).
  `pgarbor_exec::cursors` holds every cursor, of SQL and of PL/pgSQL, by that key; the session keeps none.
- `StmtState` gains `for_cursor` (open the query only), `cursor_source` (what was opened) and `executable`
  (the functions whose EXECUTE right was checked when the plan started).
