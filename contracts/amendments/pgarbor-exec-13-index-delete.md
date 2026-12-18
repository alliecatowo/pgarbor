# Deleting index entries without reading their previous values

Index maintenance already has the old row and computes the exact index key.
It ignores the existence flag returned by KvWrite::delete. Add the object-safe
ExecTxn::delete_without_existence_read method for this case. Its default calls
the existing delete operation and discards the flag. Existing adapters need
no changes.

The TxnKv implementation skips only the old value lookup. It retains the
read-only guard, key lock, TXN-09 outcome check, snapshot requirement, single-key
serializable read and write tracking, overlay deletion and write bookkeeping.
Since no value is loaded, errors specific to reading the old payload can no
longer be surfaced by this operation. Callers needing visibility or the old
value must keep using the existing read and delete interfaces. The heap path
still tests existence. No transaction isolation, file format or wire changes.

Core tests exercise a missing snapshot, a read-only transaction, a concurrent
replacement under repeatable read, savepoint rollback and commit. The SQL
regression checks unique key reuse and secondary index query results.
