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
