# pgarbor-core: `pg_locks` rows

`diag::LockRow` has `slot: Option<u64>` in place of `page` and `tuple`. Core does not know how many rows a page has;
the caller turns the slot of the row version into both (`pgarbor_types::tid`).

`LockManager::key_waits()` lists the sessions that wait for a row or a unique index entry, each with the sessions that
hold it and those ahead in the queue. From it `diag` shows what PostgreSQL does:

* the first in the queue for a row holds the `tuple` lock and waits for the `transactionid` of the holder;
* those behind it wait for the `tuple`, and `pg_blocking_pids` names only the ones ahead of them;
* a session that waits for a unique index entry waits for the `transactionid` alone.

A lock held in several scopes (session, transaction, savepoint) is one row for each mode. `fastpath` is true for the
weak locks of a relation while nobody holds or wants a strong one.
