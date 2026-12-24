# catalog / core / exec / sql: tablespaces

PGArbor keeps everything in one file, so a tablespace is a named catalog object and has no directory. Each
relation, index and database records which tablespace it is in, and PostgreSQL's rules on names, privileges,
placement and removal apply. Where the pages are in the file does not depend on it.

## What is accepted

* Only an in-place tablespace can be created: `allow_in_place_tablespaces = on` and `LOCATION ''`. A directory
  passes PostgreSQL's checks of its text and is then 0A000 (`SQL-14`), because nothing would be stored in it.
* `pg_tablespace_location` of a tablespace is `pg_tblspc/<oid>`, as PostgreSQL shows an in-place one.
* `seq_page_cost`, `random_page_cost` and the I/O concurrency options are checked and stored. The planner has fixed
  page costs, so they have no effect, like the settings of the same names.

## Catalog

* `Tablespace { oid, name, owner, acl, options }` is `ObjKind::Tablespace`, stored with the shared rows (kind `T` in
  `pgarbor_common::shared_keys`). `pg_default` (1663) and `pg_global` (1664) are compiled in; a row for them is
  stored once they are changed.
* `Relation::tablespace` and `Index::tablespace` are `reltablespace`: 0 is the default of the database, which is
  never stored under its own OID. `Database::tablespace` is `dattablespace`. A file from before has none of these
  fields and reads as 0 and `pg_default`.
* `CatalogTxn` has `create_tablespace`, `drop_tablespace`, `rename_tablespace`, `alter_tablespace_options`,
  `target_tablespace`, `alter_relation_tablespace`, `set_relation_tablespace` and `relations_to_move`. A new relation
  is placed by the clause of its statement, its parent, then `TablespaceSettings` (`default_tablespace` and
  `temp_tablespaces`, which the executor reads for each statement).
* `drop_tablespace_of` drops by OID, for a DROP TABLESPACE that looked the name up before it waited.
* `create_database` takes the catalog of its template, to refuse a move that PostgreSQL refuses.
  `alter_database_tablespace` is now `check_move_database`, then `move_database` with the catalog of the database.

## Locks

A tablespace may be used by any database, but the catalog of another database is not part of a statement's
snapshot. So a statement that puts a relation into a tablespace other than the default takes the shared catalog lock
(`OidSource::lock_shared`), and so does DROP TABLESPACE, which then reads the committed catalog of every other database
(`ExecTxn::committed_database`). One of the two waits for the other, and neither can miss it. Moving a database also
needs it to be unused: `ExecTxn::require_unused_database`.

## SQL

* `ConstraintSpec::index_tablespace`, `IndexSpec::tablespace`, `ViewSpec::tablespace` and
  `CreateTableExtra::tablespace` carry the name that was written. `BoundStatement::Maintenance` has the tablespace of
  `REINDEX (TABLESPACE name)`.
* `ALTER TABLE ... ADD` of a PRIMARY KEY or UNIQUE constraint now keeps its `WITH (...)`; it was dropped before.

## Differences that stay

* `ALTER TABLE ALL IN TABLESPACE` leaves the tables of `information_schema` where they are, because PGArbor compiles
  them in. PostgreSQL moves them when their owner runs it.
* `pg_tablespace_size` is 0A000 for a tablespace that another database uses, as `pg_database_size` is for another
  database. For `pg_default` it counts the current database only.
* `pgarbor dump` refuses a database file with tablespaces of its own, because the dump could not name them.
