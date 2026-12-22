# Unique keys are looked up as of now

`ExecTxn` separates locking a key from judging what happened to it since the snapshot:

- `lock_current(key, mode, policy)` locks and returns the latest value. It never fails with 40001.
- `lock_and_read_latest` is `lock_current` plus the 40001 of REPEATABLE READ / SERIALIZABLE. It is for rows
  an UPDATE or DELETE changes. `rowstore::lock_row_for_select` is the form for locking clauses and
  foreign-key queries, whose 40001 always says "concurrent update" (`nodeLockRows.c`).

Unique indexes use `lock_current`: a key committed after the snapshot is a duplicate (23505), a key freed
after it can be used. Rules that follow:

- A locked key is written with `put_fresh` / `delete_fresh`, which do not look at its committed value.
- The row of the snapshot that had the key before stays reachable for this transaction through a
  suffixed entry stored with `put_private`. `Overlay::committed_entries` leaves such entries out.
- A row that another running transaction has deleted or replaced (`ended_by_other`, from the row marks)
  decides nothing: the key lock is given back, the statement waits for that transaction and looks again.
- ON CONFLICT keeps no lock on a key that is taken. DO UPDATE locks the row, checks that the row still has the
  key, and starts over if not. DO NOTHING locks nothing.
- `note_write(key)` runs before a 23505, so that a SERIALIZABLE transaction reports the dependency instead
  (`_bt_check_unique`).

`SsiTracker::on_read` judges conflicts by the snapshot the data was read at, which for foreign-key queries
is newer than the transaction's.
