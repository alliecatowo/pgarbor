# pgarbor-exec / pgarbor-core: writes to temporary relations in read-only transactions

PostgreSQL lets a read-only transaction run DML on temporary relations. `Txn::set_temp_writes` and
the defaulted `ExecTxn::set_temp_writes` lift the key-value layer's read-only refusal. ModifyTable
sets it around its own writes for a temporary target; function and trigger calls clear it.
