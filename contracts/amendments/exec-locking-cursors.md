# Core, exec, session: cursors that lock rows

- A cursor whose query has a locking clause runs only as far as it is fetched. PostgreSQL locks, and checks, each
  row then. Other cursors are still materialized when they open.
- `PlanStream::suspend` takes what the query needs at DECLARE or OPEN: a pinned read view, its command id, and the
  table locks. `execute_plan` hands the stream over in `StmtState::unfetched`; `cursors::Rest` holds it for SQL and
  PL/pgSQL cursors alike.
- `LockRows` under a pinned view (`ReadView::is_pinned`) compares the version it locks with the version the view
  shows, because the snapshot of the FETCH statement is newer than the cursor's. A changed row goes through the
  conditions of the query again and is dropped if it does not match. That holds for every locking read of one table
  under READ COMMITTED, cursor or not.
- `PlanStream::pin_snapshot` now also pins a plan that locks rows: a suspended portal of the extended protocol keeps
  its snapshot.
- A cursor whose query failed stays unusable after ROLLBACK TO: 55000 `portal "c" cannot be run`.

Known differences: the conditions of a join are not checked again for a changed row, DDL on a table that an open
cursor reads is not refused (55006), and `FOR ... IN SELECT ... FOR UPDATE LOOP` in PL/pgSQL still locks all rows
at once, where PostgreSQL reads ahead 10 and then 50 rows.
