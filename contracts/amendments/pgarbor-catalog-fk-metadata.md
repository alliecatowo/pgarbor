# Amendment: pg_get_catalog_foreign_keys() returns the catalog foreign keys

Scope: `pgarbor-catalog`, `sysfuncs/introspect.rs` (the `CONTRACT` set-returning dispatch).

Change: `pg_get_catalog_foreign_keys()` was `0A000` (CAT-49). It now returns the 219 rows PostgreSQL 18.6
returns, in PostgreSQL's order, from `sysfuncs/catalog_fk.rs`. The data is PostgreSQL's
`sys_fk_relationships`, produced by running its `genbki.pl` over the catalog headers; it is data, not code.

Reason: the `oidjoins` regression file calls the function for every catalog foreign key.
