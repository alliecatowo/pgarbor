# pgarbor-catalog: sticky `relhassubclass` / `relhasindex`

`Relation` gains `had_subclass` and `had_index` (serde default false), set by `CatalogTxn` when a parent
edge or an index goes away and cleared when ANALYZE stores statistics, as PostgreSQL does.

## Triggers, and who clears the flags

`Relation` also has `had_trigger` (serde default false): `relhastriggers` stays true after the last trigger or
foreign key goes. `pg_tables` and `pg_matviews` report the same flags as `pg_class`. Only ANALYZE and VACUUM
clear them, through `CatalogTxn::clear_sticky_flags`; writing statistics no longer does.
