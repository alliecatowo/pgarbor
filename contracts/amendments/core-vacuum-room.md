# core: VACUUM records room whoever else is active

Changes `core-page-space`.

- `ExecTxn::begin_free_slots(relid)` returns the first unused slot, the empty slots and the slots of versions
  of running transactions with their bytes. It no longer refuses because another transaction is open. The
  engine keeps those slots per table and transaction in memory.
- `ExecTxn::free_slots(relid, end, runs, rooms)` takes that first slot: rows appended meanwhile keep theirs.
- `ExecTxn::vacuum_removable_before` is `removable_before` without the VACUUM's own snapshot.
- `ExecTxn::has_restored_prepared`: the slots of a transaction prepared before the file was opened are not
  known, so VACUUM leaves alone a table such a transaction may be writing (its lock).
- A commit leaves the running transactions before its counts can be read, as PostgreSQL does.
