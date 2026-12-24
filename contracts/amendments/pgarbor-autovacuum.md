# Autovacuum

PostgreSQL 18.6 vacuums and analyzes changed tables in the background.

- An open `Database` starts one thread (`pgarbor-autovacuum`) at its first client session; the last
  handle's drop, and `close()`, stop and join it. The browser build has no threads and no autovacuum.
- `pgarbor_core::SessionRequest::autovacuum` and `SessionShared::{autovacuum, autovacuum_task}` (new
  fields). Such a session takes no `max_sessions` slot.
- `LockManager::set_yielding`: a waiter cancels such a worker after `deadlock_timeout`, before any
  deadlock check of its own.
- Drop or copy of a database and deletion of a branch terminate its workers and wait for them.
- `RelStats` counts autovacuum's runs apart (`autovacuum_count`, `last_autoanalyze`, ...).
- A worker waits 200 ms at most for another lock (except against wraparound): catalog rows changed by an
  open schema change are held, where PostgreSQL's workers update estimates in place.
