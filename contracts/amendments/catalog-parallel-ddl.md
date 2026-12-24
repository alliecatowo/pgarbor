# Parallel DDL (catalog, core, common)

Before: every catalog write took the branch's `cat:version` key `FOR UPDATE`, so a second transaction's DDL
waited for the first one's end. PostgreSQL locks per object.

Catalog objects are rows of their own, and a commit applies them key by key onto the newest head, so two
transactions that write different objects both commit. What the one lock still provided is replaced by:

- **Lock mode.** A *parallel* statement takes `cat:version` `FOR SHARE`, every other statement `FOR UPDATE`.
  So a statement that is not parallel still runs alone.
- **Version key.** Parallel writers `put` it without upgrading their lock; the last commit wins. The value
  has a random stamp. `CatalogVersion` gained `over` and `shared_over`: for a version with uncommitted
  changes, the committed stamp below it (`KvRead::committed_get`, new, defaulting to `get`). A cached
  snapshot therefore never mixes one transaction's changes with another state of the committed catalog.
- **Names.** A `CREATE` locks `cat:name:<schema><name>` (never written) before its first write; a second
  creator waits and then gets PostgreSQL's 23505 on `pg_type` or `pg_class`. Names the statement chose
  itself (indexes, sequences) are locked and checked after the catalog operation.
- **Row writes** keep their row locks on the catalog keys.
- **No restart after writes.** A statement that has a catalog lock may have written, so later lock waits in
  it do not ask for a restart (`Txn::catalog_locked_this_statement`).

## Parallel statements

- `CREATE TABLE` without `INHERITS`, `PARTITION OF`, foreign keys, or a dependency on a relation or its row type.
- `CREATE INDEX` (not `CONCURRENTLY`) on a table or materialized view.
- `TRUNCATE` without `CASCADE`, `DROP TABLE` and `DROP INDEX` without `CASCADE`, when each table has no
  foreign keys, inheritance or triggers (or it and all tables tied to it are the transaction's own) and the
  database has no publication.
- `ALTER TABLE` of a table the transaction itself created, for adding and dropping columns and constraints,
  defaults and `NOT NULL`.
- None of these when the database has an event trigger.

## Still on the one lock

Everything else, among them `ALTER TABLE` of a committed table, `CREATE VIEW/SEQUENCE/TYPE/FUNCTION/SCHEMA`,
`COMMENT`, `GRANT`, `ANALYZE`, and the shared catalogs. Differences from PostgreSQL that remain:

- Such a statement waits for every transaction with uncommitted DDL.
- Two transactions that both did parallel DDL and then both run such a statement deadlock (40P01): each waits
  to upgrade the shared lock. Before, the second one waited at its first DDL statement.
- Two `CREATE INDEX` on the same table wait for each other on the table's catalog row.
