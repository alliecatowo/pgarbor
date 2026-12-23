# A statement of a procedure starts again after a catalog change

`Overlay` (pgarbor-core) counts its changes: `Overlay::changes()` goes up with every write, undone ones
included. `ExecTxn::changes()` (pgarbor-exec) passes the number on; its default is 0, for adapters whose
transaction is the only one.

A statement that finds the catalog changed since it was bound fails with `error::catalog_retry` and the session
runs it again. A `CALL`, `DO` or `CREATE INDEX CONCURRENTLY` that has already ended a transaction cannot run
again as a whole. `spi::run_current` therefore runs its current step again, with a new snapshot and catalog,
if the step has written nothing (`changes()` is the same). PostgreSQL has no such error: it takes the lock
first and then reads the catalog.
