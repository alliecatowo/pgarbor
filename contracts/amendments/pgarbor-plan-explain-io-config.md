# Deparsed constants are printed with the session's output settings

PostgreSQL deparses a constant with its type's output function under the current `DateStyle`, `TimeZone` and so on.

* `pgarbor_plan::context::PlanOptions` gains `io_config: IoConfig`, the session's settings (default outside a session).
* `pgarbor_sql::deparse::DeparseCtx` gains `io: &IoConfig`, and `deparse_viewdef` takes the same settings.
  EXPLAIN passes `PlanOptions::io_config`.
