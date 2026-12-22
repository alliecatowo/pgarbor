# pgarbor-catalog: TOAST relations

- `Relation` has `toast: Option<ToastTable { table, index }>` (serde default `None`). `CatalogTxn::ensure_toast`
  allocates both OIDs when a table or materialized view first has rows that may not fit a page. They stay when the
  columns change and are dropped with the relation. `CatalogData::max_oid` and `oid_in_use` cover them.
- Long values are still stored with their row. The TOAST table and its index are catalog objects only, derived from
  the owner by `Relation::toast_objects` in the snapshot builder. `CatalogSnapshot::relation`, `index`, `class` and
  name lookup find them; `user_relations` and `CatalogData` do not list them. Use `toast_tables`, `toast_indexes`
  and `toast_owner`.
- Commands treat them as PostgreSQL does (`IsSystemClass`). Granting privileges on a TOAST table returns
  0A000. Reading the chunks: amendment `exec-toast-values`.
- Without TOAST relations: temporary tables (no `pg_toast_temp_N` schemas), system catalogs, and tables created
  before this change until a column is added or retyped.
