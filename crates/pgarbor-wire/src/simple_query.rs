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
//!    `CancelToken::terminate`) is flushed and returned as `Err(WireError::Pg(e))` WITHOUT
//!    ReadyForQuery (the connection closes);
//! 4. `result_encode::finish_cycle(io, reporter, out.status)` (ParameterStatus, `Z`, flush).
//!
//! An empty query string yields `StatementResult::Empty` from the session -> EmptyQueryResponse then
//! ReadyForQuery (PG behavior). Multi-statement strings produce one CommandComplete (and RowDescription
//! block) per statement, in order.
//!
//! Known gap (documented in `contracts/crates/pgarbor-wire.md`): the session returns all results after
//! the whole string ran, so `COPY` inside a multi-statement string cannot interleave correctly (see
//! amendment pgarbor-wire-01).
use pgarbor::{PgError, Session, Severity};

use crate::error::{WireError, WireResult};
use crate::session_loop::SessionCtx;

/// Handle one Query message (module docs).
pub fn handle(ctx: &mut SessionCtx<'_>, session: &mut Session, sql: &str) -> WireResult<()> {
    // COPY data is written during execution, so it cannot follow the results of earlier statements in
    // the same string yet (amendment pgarbor-wire-01). Refuse before anything runs.
    if pgarbor::copy_in_multi_statement(sql) {
        let error = PgError::unimplemented("WIR-13", "COPY in a multi-statement query string (needs amendment pgarbor-wire-01)");
        let mut io = ctx.io.borrow_mut();
        crate::result_encode::send_error_cycle(&mut io, &mut ctx.reporter, &[], &error, &[])?;
        return crate::result_encode::finish_cycle(&mut io, &mut ctx.reporter, session.txn_status());
    }
    let out = session.simple_query_raw(sql);

    // COPY shares the connection I/O through its channel. Never retain a RefCell borrow while
    // invoking the session, which may itself write COPY data.
    if let Some(copy) = &ctx.copy {
        let io = ctx.io.clone();
        copy.finish_statement(out.error.is_none(), &io)?;
    }

    let mut encoding_error = false;
    for statement in &out.statements {
        let result = {
            let mut io = ctx.io.borrow_mut();
            crate::result_encode::send_statement_output(&mut io, session, &mut ctx.reporter, statement)
        };
        match result {
            Ok(()) => {}
            Err(WireError::Pg(e)) => {
                let mut io = ctx.io.borrow_mut();
                crate::result_encode::send_error_cycle(&mut io, &mut ctx.reporter, &[], &e, &[])?;
                encoding_error = true;
                break;
            }
            Err(e) => return Err(e),
        }
    }

    if !encoding_error {
        if let Some(err) = &out.error {
            let mut io = ctx.io.borrow_mut();
            crate::result_encode::send_error_cycle(
                &mut io,
                &mut ctx.reporter,
                &out.error_notices,
                err,
                &out.error_param_status,
            )?;
            if matches!(err.severity, Severity::Fatal | Severity::Panic) {
                return Err(WireError::Pg(err.clone()));
            }
        }
    }

    let mut io = ctx.io.borrow_mut();
    crate::result_encode::finish_cycle(&mut io, &mut ctx.reporter, out.status)
}
