# pgarbor-sql: relations a statement locks

- `BindOutput.views: Vec<Oid>`: every view the statement reads, nested ones included. Views are
  expanded by the binder and never scanned, so the session takes their ACCESS SHARE locks.
- `BoundLock.recursive: Vec<Oid>`: `LOCK TABLE` targets written without `ONLY`, and the tables a
  named view reads with their children. After locking one, the executor finds its inheritance
  descendants in the latest catalog and locks them without a privilege check of their own (PG
  `LockTableRecurse`).
- `VACUUM` / `ANALYZE` lock through `BoundVacuum { full, skip_locked }`: `VACUUM FULL` takes ACCESS
  EXCLUSIVE; `CLUSTER` takes ACCESS EXCLUSIVE in `exec_maintenance`.
