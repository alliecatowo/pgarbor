# catalog: `pg_get_wal_summarizer_state()` when `summarize_wal = off`

Amends `contracts/amendments/storage-wal-positions.md`.

`pg_get_wal_summarizer_state()` is no longer `0A000` (`CAT-48`). Because PGArbor runs with
`summarize_wal = off` and has no WAL summarizer process, it returns the PostgreSQL 18.7
`GetWalSummarizerState()` disabled row:

- `summarized_tli`: `0::int8`
- `summarized_lsn`: `'0/0'::pg_lsn`
- `pending_lsn`: `'0/0'::pg_lsn`
- `summarizer_pid`: `NULL::int4`

The remaining entries listed in `contracts/amendments/storage-wal-positions.md` (`pg_switch_wal`,
`pg_create_restore_point`, `pg_backup_start`, `pg_backup_stop`, `pg_available_wal_summaries`,
`pg_wal_summary_contents`) stay `0A000`.
