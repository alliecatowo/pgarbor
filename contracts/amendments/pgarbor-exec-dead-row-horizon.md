# pgarbor-exec: how long dead rows stay

`ExecTxn` gains three methods, each with a default for a transaction without other sessions:

- `removable_before(temporary)`: rows deleted by transactions with a lower id are gone for every session.
- `dead_entries_marked_before(index)` and `mark_dead_entries(index, xid)`: which index entries of dead rows a
  scan has marked, so that later scans pass over them (PostgreSQL's `LP_DEAD` hint).

VACUUM, ANALYZE and `Heap Fetches` use them. The marks are hints held in memory and are not stored.
