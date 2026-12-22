# Bundled extensions (CAT-EXT-05)

- `CREATE EXTENSION` installs `citext` 1.8 and `hstore` 1.8 through the ordinary DDL paths
  (`ddl/contrib.rs`; object lists in `ddl/contrib_scripts.rs`, taken from PostgreSQL 18.6 catalogs).
  Their `LANGUAGE c` functions are built in (`pgarbor_types::contrib`); users still cannot create
  C functions.
- `ExtDdl` gains `DependsOnExtension`; `ExtObjRef` gains `Relation`, `Type`, `Schema`, `Routine` and
  `Trigger`. The SQL AST gains `ExtStmt::DependsOnExtension` and `ObjectRef::Trigger`.
- `CatalogTxn::create_extension` takes the `VERSION` and `CASCADE` clauses.
- A user base type over a builtin type's I/O code is binary compatible with that type when an
  `internal` function is declared over it.

Not provided: btree/hash/gin/gist operator classes and their support functions, `citext`'s SQL-bodied
text functions, `hstore` subscripting, record conversion, hashing and binary I/O, non-default
versions, non-superuser installation.
