# p19-small-d: session output settings in printed views, unchecked local-time conversion

Two changes to CONTRACT items in pgarbor-types and pgarbor-catalog.

1. `pgarbor-catalog` `CatalogEnv` carries the session's output settings (`IoConfig`) through
   `with_io_config` / `io_config()`. The environment is rebuilt when they change. The definition
   printer (`pgarbor-sql` printer and `rewrite.rs` binder helpers) binds and prints stored text with
   them, as PostgreSQL prints a stored parse tree through the reading session's output functions
   (`pg_get_viewdef` under `DateStyle = Postgres` shows `Fri Jul 07 19:38:00 1978 UTC`). Constants
   that the deparser prints from the session `IoConfig` now use the session setting, not the default.

2. `pgarbor-types` gains `calendar::tm2timestamp_unchecked`: fields to µs without the range check.
   Zone-offset lookups in `datetime/decode.rs` (`local_micros`) use it, as PostgreSQL's
   `DetermineTimeZoneOffset` does. A local time just before the representable range, such as
   `'Sun Nov 23 16:00:00 4714 PST BC'` under `America/Los_Angeles`, is then accepted.
   `tm2timestamp` keeps its behavior.
