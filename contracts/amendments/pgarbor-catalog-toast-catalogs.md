# Amendment: system catalogs have their TOAST tables

Scope: `pgarbor-catalog` (`builtin/system_toasts.rs`, `builtin/mod.rs`, `snapshot/build.rs`, `vrel/pg_class.rs`).

Change: the 35 system catalogs that PostgreSQL 18.6 gives a TOAST table now report it in
`pg_class.reltoastrelid`. The table `pg_toast.pg_toast_<catalog oid>` (kind `t`) and its index
`pg_toast_<catalog oid>_index` appear in `pg_class`, with PostgreSQL's fixed OIDs from the bootstrap
(`declare toast` lines). Catalogs without one (pg_class, pg_attribute, pg_authid, pg_largeobject,
pg_largeobject_metadata, pg_replication_origin) still report 0.

This narrows the "no TOAST tables (`reltoastrelid` 0)" divergence in `contracts/crates/pgarbor-catalog.md`
to user-visible storage only: the catalog TOAST tables are virtual and hold no rows.
