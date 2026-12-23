# Foreign data objects

- New `ExtObject` variants, appended last: `ForeignDataWrapper`, `ForeignServer`, `UserMapping`, with the
  `ObjClass` variants of the same names. A server has a NORMAL dependency on its wrapper, a mapping on its
  server, a wrapper on its handler and validator functions. The role of a mapping counts as its owner
  (`DROP ROLE`, `DROP OWNED`).
- `AclObject` gains `ForeignDataWrapper` and `ForeignServer` (USAGE; no default for PUBLIC).
- `ExtDdl::Foreign(ForeignDdl)` holds all statements (`ddl/foreign.rs`). `postgresql_fdw_validator` runs in the
  catalog crate. For a validator that is a user function `CatalogTxn::run_foreign` returns the finished row
  instead of storing it. The executor runs the function, then stores that row with `CatalogTxn::store_foreign`; a
  validator that wrote the row to alter makes the statement fail with 55000, as in PostgreSQL.
- `vrel/foreign.rs` serves the system relations over these objects, which used to be `EmptyRelation`s.
- `Relation::foreign` (`ForeignTable`: server, options, column options) marks a foreign table; kind `f`, no storage,
  NORMAL dependency on the server. `CreateTableExtra::foreign` carries the clauses of CREATE FOREIGN TABLE, which
  `pgarbor-sql::foreign_table` takes out of the statement before it goes the way of CREATE TABLE.
- `PlannerState::note_relation` is fallible: a foreign table without a handler is 55000 at planning, as in
  PostgreSQL. `build_table_desc` raises the same error for paths without a plan (COPY FROM, routed rows).
- No wrapper has a handler PGArbor can run, so a handler function is refused with CAT-13 when a table is read.
