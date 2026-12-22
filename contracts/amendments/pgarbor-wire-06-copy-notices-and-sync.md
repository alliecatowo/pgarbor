Status: IMPLEMENTED (w2b-025).
Crates: pgarbor-exec (copy.rs, CONTRACT trait; context.rs), pgarbor (session.rs, types.rs, run_stmt.rs), pgarbor-wire (copy.rs, simple_query.rs, extended.rs)
Leases: WIR-13 (copy), WIR-11 (simple_query), WIR-12 (extended)

# pgarbor-wire-06: COPY notices in order, and loss of protocol synchronization

## Change
1. `pgarbor_exec::copy::CopyChannel` gains a defaulted method
   `fn notices(&mut self, queue: &mut Vec<PgError>) -> Result<()>`. `execute_copy` offers it the queued
   notices before `start` and before each row of COPY TO. A channel that can carry notices takes them out
   of `queue`; the default leaves them, and they are reported with the statement's result as before.
2. `Session::take_client_notices()` is `take_notices()` filtered by `client_min_messages`. The wire layer
   sends them before the ErrorResponse of a failed extended-protocol message and before the ReadyForQuery
   of a Sync.
3. `CancelToken::is_terminating()` lets a COPY that waits for its client end with FATAL 57P01.
4. `CopyHandle::check_sync()`: a message that does not belong to COPY FROM STDIN, or the end of the client's
   stream, fails the statement and then ends the connection with FATAL 08P01 `terminating connection because
   protocol synchronization was lost`.
5. A FATAL error is returned by the message handlers and sent once, by the connection.

This settles "Not covered" of amendment pgarbor-wire-05: PostgreSQL 18.6 reports a failed row at once, without
draining, and the command loop ignores the client's remaining CopyData.

## Not covered
- `COPY (INSERT/UPDATE/DELETE/MERGE ... RETURNING) TO STDOUT`: PGArbor runs such a plan to its end before
  the first row goes out, so all its notices, those of AFTER triggers included, precede the rows.
