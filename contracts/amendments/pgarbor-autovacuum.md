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
- A worker waits 200 ms at most for another lock (except against wraparound). Statistics need only the table's
  lock ([pgarbor-catalog-statistics-writes](pgarbor-catalog-statistics-writes.md)); what still needs the schema's
  lock is a sticky flag of `pg_class` and `datfrozenxid`.

## The server log and the launcher

- `Database::on_server_log(sink)` receives what the server logs; without it the messages go to standard error.
  Autovacuum logs every failure (each time it happens) and, as `log_autovacuum_min_duration` and the table's
  option of that name say, what it did. The messages give the table and the elapsed time; PostgreSQL's page,
  tuple, buffer and CPU lines are not written.
- `pg_stat_activity` lists the `autovacuum launcher` (pid 999, below the first backend pid) while the thread runs
  and `autovacuum` and `track_counts` are on.
- `pg_stat_progress_vacuum` and `pg_stat_progress_analyze` are empty, for a manual command too.
