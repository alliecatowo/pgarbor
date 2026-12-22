//! Simple Query protocol (lease WIR-11). PG: `tcop/postgres.c` `exec_simple_query`,
//! `protocol.sgml` "Simple Query".
//!
//! [`handle`] runs one `Q` message:
//! 1. `let out = session.simple_query_raw(sql)` (never fails; semantics - whole-string parse, implicit
//!    transaction block for multi-statement strings, error handling - live in `pgarbor`);
//!    COPY: if `ctx.copy` is `Some(h)`, call `h.finish_statement(true)` right after `simple_query_raw`
//!    returns and BEFORE step 2 (queues `CopyDone` when a COPY TO STDOUT streamed data; nothing
//!    otherwise); on a failing statement call `h.finish_statement(false)` (no CopyDone, PG sends the
//!    ErrorResponse straight after the last CopyData);
//! 2. for each `out.statements[i]`: `result_encode::send_statement_output(io, session, reporter, st)`.
//!    If it fails with a row-encoding error `e`: queue `send_error_cycle(.., &[], &e, &[])` and treat the
//!    remaining statements as skipped (the statement's effects already happened; PG would have raised
//!    the error during execution - documented gap);
//! 3. if `out.error` is `Some(e)`: `send_error_cycle(io, reporter, &out.error_notices, e,
//!    &out.error_param_status)`. A FATAL error (severity Fatal/Panic, e.g. 57P01 from
//!    `CancelToken::terminate`) is returned as `Err(WireError::Pg(e))`: the connection sends it and
//!    closes, WITHOUT ReadyForQuery. So does a COPY that lost track of the client's messages, after its
//!    own error (`CopyHandle::check_sync`);
//! 4. `result_encode::finish_cycle(io, reporter, out.status)` (ParameterStatus, `Z`, flush).
//!
//! An empty query string yields `StatementResult::Empty` from the session -> EmptyQueryResponse then
//! ReadyForQuery (PG behavior). Multi-statement strings produce one CommandComplete (and RowDescription
//! block) per statement, in order.
//!
//! Each statement's messages are queued as soon as it finishes, before the next statement runs, so the
//! COPY messages a later statement writes during execution follow the earlier results.
use pgarbor::{PgError, Session, Severity};

use crate::error::{WireError, WireResult};
use crate::session_loop::SessionCtx;

/// Handle one Query message (module docs).
pub fn handle(ctx: &mut SessionCtx<'_>, session: &mut Session, sql: &str) -> WireResult<()> {
    // COPY shares the connection I/O through its channel. Never retain a RefCell borrow while the
    // session executes; the sink below runs only between statements.
    let io = ctx.io.clone();
    let copy = ctx.copy.clone();
    let reporter = &mut ctx.reporter;
    let mut transport_error = None;
    let out = session.simple_query_streaming(sql, |session, statement| {
        let sent = (|| {
            if let Some(copy) = &copy {
                copy.finish_statement(true, &io)?;
            }
            crate::result_encode::send_statement_output(&mut io.borrow_mut(), session, reporter, &statement)
        })();
        match sent {
            Ok(()) => Ok(()),
            // A value that cannot be encoded is the statement's error.
            Err(WireError::Pg(e)) => Err(e),
            // The connection is unusable: stop the string; the transport error is returned below.
            Err(e) => {
                transport_error = Some(e);
                Err(PgError::internal("could not send query results"))
            }
        }
    });
    if let Some(e) = transport_error {
        return Err(e);
    }
    if let Some(copy) = &copy {
        copy.finish_statement(false, &io)?;
    }

    if let Some(err) = &out.error {
        let mut io = ctx.io.borrow_mut();
        if matches!(err.severity, Severity::Fatal | Severity::Panic) {
            crate::result_encode::send_notices(&mut io, &out.error_notices)?;
            return Err(WireError::Pg(err.clone()));
        }
        crate::result_encode::send_error_cycle(
            &mut io,
            &mut ctx.reporter,
            &out.error_notices,
            err,
            &out.error_param_status,
        )?;
        if let Some(copy) = &copy {
            copy.check_sync()?;
        }
    }

    let mut io = ctx.io.borrow_mut();
    crate::result_encode::finish_cycle(&mut io, &mut ctx.reporter, out.status)
}
