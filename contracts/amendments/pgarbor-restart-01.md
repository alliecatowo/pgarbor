# pgarbor-restart-01: a statement that is run again leaves nothing behind

`error::catalog_retry` makes the session run a statement again in the same transaction. The attempt given up
must have no effect, and row locks must stay.

## Core

`Txn::mark_attempt` / `keep_attempt` / `abandon_attempt` (`pgarbor_core::attempt`). Abandoning undoes the
overlay writes, ended/moved/rekeyed row versions, command id, new table storage, storage changes, guarded
writes and database operations since the mark. It releases no lock and takes no subtransaction id. A mark of
a transaction that has ended meanwhile does nothing. While a mark is open the overlay keeps its undo log; a
transaction that had written nothing needs none (abandoning forgets every write). Otherwise the log grows with
the statement's writes, as it does under a savepoint.

`nextval`, `setval` and session-level advisory lock/unlock are not undone by PostgreSQL's rollback either.
Sequence calls are remembered per sequence in the order made (`Txn`), and the next attempt is handed their
results; a call that differs drops the rest. `Txn::forget_attempts` ends this with the statement.

Advisory locks are counted by the lock manager (`locks::balance`, new field `LockTable::advisory`): per key,
how many more times the session holds it than PostgreSQL would. A spare one is handed to the next call, a
release already made answers the next unlock, and `LockManager::advisory_settle` releases or retakes the rest
when the statement ends. A lock the abandoned attempt took and released is taken again, waiting if need be.
A release that cannot be taken back (the wait failed) stays owed and is asked for again, without waiting, when a
later statement ends. A session reads its own advisory locks in `pg_locks` without the spare ones and with the
owed ones (`LockManager::snapshot_as`).
Transaction-level advisory locks of an abandoned attempt are released when the statement ends.

`Txn::storage_matches_head`: no TRUNCATE or rewrite of one relation was committed since the snapshot.

## Session (`with_exec`)

Around every execution: the mark, a settings level (left alone where the statement ended its transaction; CALL and DO have one too), NOTIFY,
large object descriptor and cursor levels, deferred trigger events. All are undone when the error is
`catalog_retry`. Functions' queued PREPARE/DEALLOCATE are dropped. Notices already sent ahead of a lock wait
are not sent again. PL/pgSQL handlers, `WHEN others` included, never catch `catalog_retry`.


## Fewer restarts

* All queries of a rewritten statement are locked before the first runs.
* A write lock (and the binding check after `lock_views` / `lock_prepared`) restarts the statement only if
  `invalidation::writes_differ` for that relation, or its storage changed. Other relations coming and going do
  not count. Records are compared, not counted: domain constraints, types, row types used as column types,
  schema rights and parameter rights among them. After a wait, the checks are as before.

## Callers of `catalog_retry` / `is_catalog_retry`

| Place | What happens |
|---|---|
| `run_stmt::run_attempts`, `portal::start_stream` | run again (100 attempts), undone by `with_exec`; not after output has left or a procedure's commit |
| `run_stmt::vacuum_in_own_transactions` | the relation's own transaction is rolled back and redone |
| `txn_block` deferred events at COMMIT | run again, undone by `with_exec` |
| `txn_block::remove_temp_objects` | whole transaction rolled back and redone |
| `prepared` PREPARE | raised by `lock_prepared`, before any write; bound again |
| `spi` statement of a function | run again only if it wrote nothing; else passed up to the session. Sequence values, settings and notices (`restart::attempt`) are treated as by the session |
| `spi::run_current` (after a procedure committed) | the statement is undone (`restart::attempt`) and run again, also if it wrote |
| `concurrent_index`, `detach::as_of_now` | loops around taking a lock, before writes of that step |
| `index_method::brin` | without a blocking policy: skips summarizing |
| `ddl_objects` CREATE | turned into PostgreSQL's duplicate-name error where the name is now taken |
| `txn::ExecCatalogStore` | after a row was written: XX000 `tuple concurrently updated` |
| raised by `txn.rs` locks, `node_scan`, `analyze`, `utility` LOCK TABLE, `partition` routing | handled by the loops above |

## Catalog rows the statement has written

A statement that waited for a table lock is run again also when it has written the catalog itself (CTAS,
SELECT INTO, a DO block or function that creates a table): the attempt is undone, the catalog rows with it.

## Output that has left

Rows sent while the query runs, and COPY data, cannot be taken back. The first of either sets
`Txn::output_left`. From then on the statement gets the locks it asks for and goes on with its snapshot and
catalog, as PostgreSQL does. A statement of a function can still be run again by itself. Notices the client has
from an abandoned attempt are not sent again, by the lock-wait sender or with the rows.

Abandoning an attempt also restores what it counted for the table statistics.

## What remains different

A restart still happens when a relation the statement uses was changed while it ran. Effects outside the
database that a function had before that (a file written by `lo_export` or `COPY TO`) happen again, with the
same content.
