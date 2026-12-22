# PL/pgSQL cursors in pg_cursors

- `EngineServices::cursors()` also returns the cursors that routines opened (`pgarbor_exec::cursors::listed`), read
  when the view is scanned, since they come and go within one statement. A FOR loop over a query holds a portal of
  its own while it runs, as in PostgreSQL, so it takes an `<unnamed portal N>` name.
- `cursors::Portal` knows the savepoint level it was opened at (`begin_level`, `end_block`, `end_savepoint`): rolling
  the level back closes it. `end_transaction(pid)` closes all but the portals that a running loop reads (`pinned`).
- `Portal::creation_ms` is now `creation_ts` (timestamptz microseconds). Without SCROLL or NO SCROLL, the plan decides
  whether a cursor can be read backwards; the scan of the query text is gone.
