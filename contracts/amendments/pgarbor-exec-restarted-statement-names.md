# pgarbor-exec: what a restarted statement named

`ExecTxn` gains `set_named_before_restart` and `take_named_before_restart` (default: nothing is kept).
A statement that resolves a name and then has to start again (`catalog_retry`) keeps the object it found,
so that a rename committed during the wait does not change what it acts on. DROP TABLESPACE uses it, as
PostgreSQL's `DropTableSpace` keeps the OID it read before it locked.
