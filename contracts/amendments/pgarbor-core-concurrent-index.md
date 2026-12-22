# core / branches: what a concurrent index build waits for and reads

* `Txn::wait_for_lockers(relations, mode)` waits for the transactions that hold a conflicting lock at the
  time of the call, and `Txn::wait_for_older_snapshots(limit)` for those that read under a snapshot older
  than `limit`. Neither keeps anybody out. The wait is a lock wait on `LockTag::VirtualTransaction`
  (`virtualxid` in `pg_locks`), so timeouts, cancel, `pg_blocking_pids` and the deadlock check apply.
* `SessionShared::running` says which transaction a session runs and what snapshot it reads under.
  `Txn::hide_snapshot` leaves a transaction out of the second wait (PG `PROC_IN_SAFE_IC`).
* `Txn::write_if_unchanged(key, value, unchanged)` is applied by the commit only if every key in
  `unchanged` still has the value it has in the transaction's snapshot. It takes no locks.
* `Txn::changed_keys(since, lower, upper)` and `pgarbor_branches::changed_keys` list the keys of a range
  that differ between two snapshots, without reading the pages they share.
