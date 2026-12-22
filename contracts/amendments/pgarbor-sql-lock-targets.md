# pgarbor-sql: relations a statement locks

- `BindOutput.views: Vec<Oid>`: every view the statement reads, nested ones included. Views are
  expanded by the binder and never scanned, so the session takes their ACCESS SHARE locks.
- `BoundLock.descendants: Vec<Oid>`: inheritance descendants of `LOCK TABLE` targets written without
  `ONLY`. The executor locks them without a privilege check of their own (PG `LockTableRecurse`).
- `VACUUM` / `ANALYZE` lock through `BoundVacuum { full, skip_locked }`: `VACUUM FULL` takes ACCESS
  EXCLUSIVE; `CLUSTER` takes ACCESS EXCLUSIVE in `exec_maintenance`.
