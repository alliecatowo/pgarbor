# Cross-branch table identity

The shaped `pgarbor_table_at` call carries the qualified target relation and its OID/namespace as well as its column shape. A changed target identity or shape is refused during execution. Both planning catalog lookup and the internal attachment inherit the caller's database identity; the supported database scope is otherwise unchanged.

The shape also carries the destination branch id, because sibling branches can reuse a name and a branch-local OID. `BranchCatalogs::env` returns the id with the catalog, and `relation_shape` takes it.

`SessionRequest` and `SessionShared` gain `internal`. The reader is registered with it, so it stays visible to locking, activity and cancellation but is not counted against role or database connection limits.

`LockTable` gains `serving`, and `LockManager::serve` records that a caller waits for its internal reader. Deadlock detection treats the two as one process, so cycles that cross branches raise 40P01.
