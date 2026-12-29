# Parallel CREATE TABLE for own-transaction / own-temp FKs & INHERITS (exec)

Extends `contracts/amendments/catalog-parallel-ddl.md`:

- `parallel_create_table` now returns `Result<bool>` and permits:
  - `FOREIGN KEY` constraints whose `ref_table` is `SELF_REL` or satisfies `own_or_own_temp_relation`
    (created in the current transaction or belonging to this session's `pg_temp_*` namespace).
  - `INHERITS` parents that all satisfy `own_or_own_temp_relation`.
- Relations outside the current transaction and outside this session's temp namespace remain on the
  exclusive `cat:version` lock as before.
- `temp::on_commit` keeps parallel DDL mode when dropping this session's `ON COMMIT DROP` temp tables
  provided every referencing FK table and every inheritance child also resides in the session's own
  temp namespace.

Reason: avoids an AB-AB `ForShare -> ForUpdate` upgrade deadlock on `cat:version` when a transaction
creates a temp table in parallel mode and then immediately creates a second temp table referencing or
inheriting from it inside the same transaction (e.g., PostgreSQL regression `temp.sql` running inside
its 18-test parallel group).
