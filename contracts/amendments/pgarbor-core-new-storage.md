# core / exec: storage made by the current subtransaction

* `Txn::note_new_storage(table, created)` and `Txn::has_new_storage(table)`, with `ExecTxn` methods of the same
  names: which tables the transaction created or gave new storage, by subtransaction (PG `rd_createSubid`,
  `rd_newRelfilelocatorSubid`). RELEASE passes an entry on to the enclosing level, ROLLBACK TO forgets it.
* `COPY FROM ... (FREEZE)` is the only reader.
