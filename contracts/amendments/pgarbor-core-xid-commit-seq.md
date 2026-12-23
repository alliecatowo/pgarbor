# Snapshot of in-flight ids

- `Activity` gains `xid_commit_seq`: set while a transaction commits, so that a snapshot whose data
  shows the commit does not list its id as running.
