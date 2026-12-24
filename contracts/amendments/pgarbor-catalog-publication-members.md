# Publication membership and subscriptions

- `ExtObject` gains `PublicationRel`, `PublicationSchema` and `Subscription`, appended after
  `Publication` (persisted encoding). `ObjClass` gains the matching three classes, so membership
  follows the ordinary dependency rules (dropped with its table, schema or publication; a column
  list or row filter blocks DROP COLUMN).
- `ExtDdl` gains `AlterPublicationMembers` and the three subscription statements;
  `CreatePublication` carries the tables and schemas the binder resolved.
- `pg_publication*`, `pg_subscription` and `pg_stat_subscription_stats` are produced from those rows.
- A subscription never connects: whatever would reach the publisher is 0A000
  `SQL-SUBSCRIPTION-CONNECT`.
- `pgarbor-core`: `BranchHead` implements `KvRead`, reading shared rows from the shared tree. The
  committed catalog of a database other than `postgres` is read this way.
