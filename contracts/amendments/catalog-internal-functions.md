# catalog / sql / types: LANGUAGE internal, CREATE LANGUAGE, transforms

* `CatalogTxn::create_function` accepts `LANGUAGE internal` from superusers; a symbol that no builtin
  has is 42883 (PG `fmgr_internal_validator`). `LANGUAGE c` stays 0A000.
* `pgarbor_types::catalog_data::procs_with_prosrc` is new.
* `ExtStmt` gains the CREATE / ALTER / DROP LANGUAGE and CREATE / DROP TRANSFORM variants.
* `pg_transform` lists the stored transforms instead of being an empty relation.
* The executor runs an internal function only when its declared signature fits a builtin with that
  symbol (`pgarbor-exec/src/internal_fn.rs`); otherwise 0A000. Routines in user-defined languages
  are still 0A000.
