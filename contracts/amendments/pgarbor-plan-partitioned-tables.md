# pgarbor-plan / exec: partitioned tables a plan reads

`Plan::partitioned` lists the partitioned tables whose partitions the plan reads, without those that were pruned.
`open_plan` locks them in the mode of the scans below them, as PostgreSQL does, so DETACH PARTITION CONCURRENTLY
can wait for their readers. Analysis locks the relations a `PREPARE` or `Parse` names until the transaction ends.

`ExecTxn::wait_for_readers_as_of` is `wait_for_older_snapshots` for a transaction that keeps its own snapshot.
