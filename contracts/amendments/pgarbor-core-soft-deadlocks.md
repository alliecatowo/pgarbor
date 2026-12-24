# pgarbor-core: soft deadlocks

`locks::deadlock::WaitForEdge` gains `soft: bool`: the blocker only stands ahead in the queue of the same table
lock, so another order of the queue removes the edge.

`deadlock::check(&LockTable, SessionId) -> Verdict` replaces the pair `wait_for_edges` + `find_cycle` as the entry
of the detector. It answers `Clear`, `Rearrange(orders)` (new orders of some queues that leave no cycle, as
PostgreSQL's `DeadLockCheck` does for `DS_SOFT_DEADLOCK`) or `Deadlock(cycle)`. `LockManager` applies the orders
and wakes who can run; only `Deadlock` ends in 40P01.

A table lock request whose holder-waiter conflict is mutual with one waiter (two upgrades of the same table) fails
with 40P01 at once and does not wait for `deadlock_timeout`; with `NoWait` it is `NotAvailable`.
