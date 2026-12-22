# REINDEX by a role without the right to it

`MaintenanceKind::ReindexNotOwner` now covers `REINDEX DATABASE` and `REINDEX SYSTEM` as well as `REINDEX SCHEMA`.

- `schema: Option<Oid>`: the schema, or `None` for the current database.
- `command: &'static str`: the name for the transaction-block check, which comes before the 42501 error. It replaces
  `concurrently: bool`.
