# Foreign-data wrapper handlers (FDW-1)

PostgreSQL's handler is a C function returning callbacks. PGArbor knows handlers by their symbol
(`pgarbor_catalog::ddl::foreign::handler`), which a bundled extension's `LANGUAGE C` function carries.

- Plan: `NodeKind::ForeignScan(ForeignScan)`: table, local quals, the lines the wrapper adds to
  EXPLAIN. Output row as `SeqScan` (row identity and `tableoid` are NULL and the table's OID).
- Executor: `pgarbor_exec::fdw` holds one implementation per wrapper behind `ForeignRows`
  (next, rescan) and the option validators. A handler without modification callbacks refuses
  writes with PostgreSQL's messages; row locks skip foreign tables (`ROW_MARK_COPY`).
- `pgarbor-exec` may open files and start `/bin/sh -c` for `file_fdw`, under the same roles as
  PostgreSQL. The browser build refuses the extension.
- Still unimplemented: ANALYZE of a foreign table, `file_fdw`'s `default` option.

## The client for PostgreSQL's protocol (dblink)

`pgarbor_exec::fdw::pq` is a blocking client of protocol 3 over `std::net` and Unix sockets
(trust, password, md5, SCRAM-SHA-256). It is in `pgarbor-exec` because only the executor uses it
and `pgarbor-wire` is above the engine. Every wait polls every 20 ms for cancel, statement_timeout
and shutdown. No TLS: `sslmode=require` and above fail.

- `pgarbor_core::session::SessionShared::client_state` holds what a session keeps as a client
  (dblink's connections); it is taken out during a call, so no lock is held while waiting.
- Without `host` or `port`, a connection goes to the address the session itself came in on.
- `pgarbor_catalog::ddl::subscription::{conninfo_options, check_proxy_options}` are libpq's
  connection string parser and `libpqsrv_check_proxy_conninfo`.
- Not read: `service`, `passfile`, `hostaddr` (0A000). `dblink_get_pkey` returns OUT columns where
  PostgreSQL has the composite type `dblink_pkey_results`.
