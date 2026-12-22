# pgarbor-sql: `MaintenanceKind::ReindexNotOwner`

`ReindexNotOwner { schema, concurrently }` becomes `ReindexNotOwner { command, object, concurrently }`. `REINDEX
DATABASE | SYSTEM` need the owner of the database or `pg_maintain`, as `REINDEX SCHEMA` needs the owner of the
schema, and the check comes after the transaction-block check of `command`.
