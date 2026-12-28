//! Simple Query protocol (lease WIR-11). PG: `tcop/postgres.c` `exec_simple_query`,
//! `protocol.sgml` "Simple Query".
//!
//! [`handle`] runs one `Q` message:
//! 1. `simple_query_streaming_checked_output` encodes result rows while the statement still belongs to
//!    its transaction. A row-encoding error rolls back the statement.
//! 2. On successful statement completion, finish COPY and send the prepared rows and command tag.
//!    On failure, do not emit CopyDone or CommandComplete.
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
    let io = &ctx.io;
    let copy = ctx.copy.as_ref();
    let streamed = ctx.rows.as_ref();
    let reporter = &mut ctx.reporter;
    let mut transport_error = None;
    let prepared = std::cell::RefCell::new(None);
    let before_head = crate::logical_repl::capture_before_head(ctx.shared, session);
    let out = session.simple_query_streaming_checked_output(sql, |session, output| {
        *prepared.borrow_mut() = Some(crate::result_encode::prepare_statement_rows(session, output)?);
        Ok(())
    }, |session, statement| {
        let sent = (|| {
            let codec = session.text_codec()?;
            {
                let mut io_ref = io.borrow_mut();
                if io_ref.codec != codec {
                    io_ref.codec = codec;
                }
            }
            if let Some(copy) = copy {
                copy.finish_statement(true, io)?;
            }
            let rows = prepared.borrow_mut().take().ok_or_else(|| WireError::Pg(PgError::internal("missing checked result")))?;
            if streamed.is_some_and(|s| s.borrow_mut().take_header_sent()) {
                // Its RowDescription and rows are on the way: only the end is left.
                return crate::result_encode::send_streamed_end(&mut io.borrow_mut(), reporter, &statement);
            }
            crate::result_encode::send_prepared_statement_output(&mut io.borrow_mut(), reporter, &statement, rows)
        })();
        match sent {
            Ok(()) => Ok(()),
            // A protocol-level error stops the query string.
            Err(WireError::Pg(e)) => Err(e),
            // The connection is unusable: stop the string; the transport error is returned below.
            Err(e) => {
                transport_error = Some(e);
                Err(PgError::internal("could not send query results"))
            }
        }
    });
    if out.error.is_some() || transport_error.is_some() {
        if let Some(sink) = streamed {
            // A failed statement leaves its mark behind.
            sink.borrow_mut().take_header_sent();
        }
    }
    if let Some(e) = transport_error {
        return Err(e);
    }
    if let Some(copy) = copy {
        copy.finish_statement(false, io)?;
    }

    let codec = session.text_codec()?;
    let mut io_ref = io.borrow_mut();
    if io_ref.codec != codec {
        io_ref.codec = codec;
    }
    if let Some(err) = &out.error {
        if matches!(err.severity, Severity::Fatal | Severity::Panic) {
            crate::result_encode::send_notices(&mut io_ref, &out.error_notices)?;
            return Err(WireError::Pg(err.clone()));
        }
        crate::result_encode::send_error_cycle(
            &mut io_ref,
            reporter,
            &out.error_notices,
            err,
            &out.error_param_status,
        )?;
        if let Some(copy) = copy {
            copy.check_sync()?;
        }
    }

    crate::logical_repl::after_sql_statement(ctx.shared, session, before_head, sql);
    crate::notify_out::queue(&mut io_ref, session)?;
    crate::result_encode::finish_cycle(&mut io_ref, reporter, out.status)
}
