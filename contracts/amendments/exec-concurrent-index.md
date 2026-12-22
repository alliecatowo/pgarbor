# exec: CREATE INDEX and REINDEX CONCURRENTLY let others write

* `concurrent_index` runs both commands as PostgreSQL does, in several transactions under a session lock in
  ShareUpdateExclusive mode. `index_unfinished` is what writers do with an index that is ready but not
  valid.
* `ExecTxn` has `data_snapshot`, `refresh_snapshot`, `hide_snapshot`, `wait_for_lockers`,
  `wait_for_older_snapshots`, `changed_keys` and `write_if_unchanged`; the defaults suit an adapter
  without other sessions.
* Commands that rewrite a table fill an unfinished index again; ALTER TABLE makes invalid ones valid, as in
  PostgreSQL.
