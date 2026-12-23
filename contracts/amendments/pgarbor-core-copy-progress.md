# Amendment: COPY progress for `pg_stat_progress_copy`

Status: landed with p20-small-c (copy regress file).

## Change

- `pgarbor-core::session::Activity` gains `copy: Option<CopyProgress>`, set while a session runs a
  COPY FROM. `CopyProgress` holds the table OID, the direction, FILE or PIPE, the bytes read and the
  file size, and the counts of inserted, WHERE-excluded and ON_ERROR-skipped rows.
- `pgarbor-core::diag::copy_rows` lists those progress entries for a branch.
- `pgarbor-catalog::session::CopyProgressRow` and `SessionInfo::copy_progress` (default: no rows).
- `pgarbor-exec::context::EngineServices` gains `publish_copy_progress` (default: no-op) and
  `copy_progress` (default: no rows). `pgarbor-exec::copy` publishes the entry at the start of
  COPY FROM, after each input row and before the statement triggers, and clears it when the COPY ends.
- `pg_stat_progress_copy` is a virtual relation (`vrel::runtime::PgStatProgressCopy`), no longer an
  empty one. As in PG, another role's COPY shows only pid and database unless the viewer is that
  role, a superuser, or a member of `pg_read_all_stats`; the other columns are NULL then.
- Not reported yet: COPY TO, and the PROGRAM and CALLBACK types.
