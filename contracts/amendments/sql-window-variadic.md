# `VARIADIC` flag on `WindowFunc` IR (sql)

- Adds `pub variadic: bool` to `pgarbor_sql::ir::WindowFunc` so `SQL-12` preserves `VARIADIC`
  across binding and deparsing for window functions and aggregates invoked with `OVER (...)`.
