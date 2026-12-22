# storage, exec: what a WAL position means

Amends `contracts/crates/pgarbor-storage.md` (`Container`) and `contracts/crates/pgarbor-exec.md` (`ExecTxn`).

PGArbor writes no write-ahead log. What it has is the sequence of commits of the `.pga` file: every commit
writes exactly one commit record, a superblock slot of 4096 bytes, numbered by `commit_seq`.

- `Container::commit_position()` is `commit_seq * 4096`: the end of the last durable commit record, counted in
  bytes of commit records since the file was created. It needs no new field, so files of every version have it.
- `ExecTxn::commit_position()` hands it to the executor; the default `None` is for a view without a file.
- `pg_current_wal_lsn()`, `pg_current_wal_insert_lsn()` and `pg_current_wal_flush_lsn()` return it. A commit is
  written and synced in one step and nothing of a transaction reaches the file earlier, so the three are equal.

What holds: the position never goes back, grows with every commit on any branch (a compaction is a commit too),
and is the same after a restart. A copy of the file starts from the position of its original.

What does not hold: the difference of two positions counts commits (4096 bytes each), not the bytes they changed,
and a position does not move inside a transaction that has not committed. PostgreSQL's insert position does.

`pg_walfile_name`, `pg_walfile_name_offset` and `pg_split_walfile_name` are arithmetic over a position with the
16 MB segments of `wal_segment_size` on timeline 1. No such file exists.

Still 0A000, because there is no log to act on: `pg_switch_wal`, `pg_create_restore_point`, `pg_backup_start`,
`pg_backup_stop`, `pg_available_wal_summaries`, `pg_wal_summary_contents`, `pg_get_wal_summarizer_state`.
