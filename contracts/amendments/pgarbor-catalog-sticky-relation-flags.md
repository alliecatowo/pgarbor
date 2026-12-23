# pgarbor-catalog: sticky `relhassubclass` / `relhasindex`

`Relation` gains `had_subclass` and `had_index` (serde default false), set by `CatalogTxn` when a parent
edge or an index goes away and cleared when ANALYZE stores statistics, as PostgreSQL does.
