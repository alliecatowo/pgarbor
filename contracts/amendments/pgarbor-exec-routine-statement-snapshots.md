# Statements of a routine have their own snapshot

Under READ COMMITTED every statement that a VOLATILE function, a procedure or a `DO` block runs reads
what is committed when that statement starts, and uses the table definitions of then
(PG `_SPI_execute_plan`, `fmgr_sql`). STABLE and IMMUTABLE functions read as the calling statement does.

- `pgarbor_core`: `Txn::{push_statement_snapshot, pop_statement_snapshot, writes_so_far}` and
  `txn::OuterSnapshot`. The calling statement gets its snapshot back when the inner one ends.
- `pgarbor_exec`: the same three on `ExecTxn` (defaulted), and `spi::in_own_snapshot`, which also moves
  `cx.se.env` to the catalog of the new snapshot and back.

An inner statement that finds the catalog changed after a lock wait, and has written nothing, starts
again by itself. The session's restart of the whole command is impossible after a `COMMIT` in the routine.
