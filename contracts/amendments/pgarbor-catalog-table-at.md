# pgarbor_table_at(branch, table)

Contract change: `SessionInfo::table_at`, `GucAccess::session_overrides`,
`CatalogEnv::with_branch_catalogs`, `branch_read::BranchCatalogs`, procs 9911 and 9912.

`SELECT * FROM pgarbor_table_at('dev', 'public.t')` reads a table or view as branch `dev` has it.

- Columns, rows, views, row security and privileges are that branch's. The current role must exist
  there under the same name and OID. The session's changed user settings, custom ones included, apply.
- Each call reads the latest committed state of that branch, in its own read-only transaction,
  whatever the isolation level of the caller. `session_user` there is the current role.
- Both arguments are literal text: the columns are resolved when the statement is analyzed. The call
  is rewritten to a three-argument form carrying them; if they have changed by execution (prepared
  statements, views) the statement fails (0A000) instead of returning other data.
- Refused: the current branch (22023), a missing table (42P01), a column of a user type that differs
  between the branches, table row types, column definition lists, use outside FROM (0A000).
- Rows are fetched as the outer plan pulls them (`SessionInfo::table_at` returns `BranchRows`), so a
  row limit ends the read early. The read's transaction, and its locks on that branch, last until the
  last row or until the outer plan is dropped, which for an open cursor or portal is when it closes.
  Snapshots cannot be read yet.
