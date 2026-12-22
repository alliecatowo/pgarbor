# catalog / sql / exec: REINDEX CONCURRENTLY builds a copy

* `CatalogTxn::copy_index(index)` adds an invalid index like `index` named `<name>_ccnew`;
  `CatalogTxn::swap_index(index, copy)` gives `copy` the name, constraint, comments, statistics and
  extension dependencies of `index`, which stays as the invalid `<name>_ccold` until
  `CatalogTxn::drop_swapped_index(index)`. An index therefore has a new OID after
  REINDEX CONCURRENTLY, as in PostgreSQL.
* The executor commits the copies before it builds them, so a failed build leaves invalid `_ccnew` indexes.
* `MaintenanceKind::ReindexConcurrently` has the field `multiple` (SCHEMA, DATABASE, SYSTEM): only
  REINDEX TABLE reports a table without indexes.
