# Relation sizes

- `pg_relation_size`, `pg_table_size`, `pg_indexes_size` and `pg_total_relation_size` report the pages
  PostgreSQL would use for the rows the transaction sees (`pgarbor_exec::relsize`, on the layout model in
  `pgarbor_types::physical` that ANALYZE uses). Each call reads the whole relation.
- `EngineServices::relation_size` is removed: the size comes from the transaction's rows, not from the engine.
- Differences from PostgreSQL: dead row versions take no space, there are no free-space or visibility maps,
  TOASTed values count uncompressed, and system relations raise 0A000.
