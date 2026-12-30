//! The FunctionCall message (PG `HandleFunctionRequest`): function OID, argument formats, arguments
//! and the result format; answered with FunctionCallResponse or ErrorResponse, then ReadyForQuery.

use pgarbor::{FormatCode, Session};
use pgarbor_common::{PgError, Result, Severity, SqlState};

use crate::backend::Backend;
use crate::buf::MsgReader;
use crate::error::{WireError, WireResult};
use crate::result_encode;
use crate::session_loop::SessionCtx;

struct Call {
    function: u32,
    arg_formats: Vec<FormatCode>,
    args: Vec<Option<Vec<u8>>>,
    result_format: FormatCode,
}

fn decode(body: &[u8]) -> Result<Call> {
    let mut r = MsgReader::new(body);
    let function = r.read_u32()?;
    // PG `fastpath.c`: `pq_getmsgint(msgBuf, 2)` reads unsigned 16-bit counts.
    let formats = usize::from(r.read_i16()? as u16);
    if formats > r.remaining() / 2 {
        return Err(PgError::new(SqlState::PROTOCOL_VIOLATION, "insufficient data left in message"));
    }
    let mut arg_formats = Vec::new();
    for _ in 0..formats {
        arg_formats.push(FormatCode::from_i16(r.read_i16()?)?);
    }
    let arguments = usize::from(r.read_i16()? as u16);
    if arguments > r.remaining() / 4 {
        return Err(PgError::new(SqlState::PROTOCOL_VIOLATION, "insufficient data left in message"));
    }
    let mut args = Vec::new();
    for _ in 0..arguments {
        args.push(match r.read_i32()? {
            -1 => None,
            length => {
                let length = usize::try_from(length).map_err(|_| {
                    PgError::new(SqlState::PROTOCOL_VIOLATION, format!("invalid argument size {length} in function call message"))
                })?;
                Some(r.take(length)?.to_vec())
            }
        });
    }
    let result_format = FormatCode::from_i16(r.read_i16()?)?;
    r.finish()?;
    Ok(Call { function, arg_formats, args, result_format })
}

/// Run one FunctionCall in its own implicit transaction (or the open one).
pub(crate) fn handle(ctx: &mut SessionCtx<'_>, session: &mut Session, body: &[u8]) -> WireResult<()> {
    let outcome = decode(body).and_then(|call| {
        session.function_call(call.function, &call.arg_formats, &call.args, call.result_format)
    });
    // Ends the implicit transaction; a commit failure replaces the result.
    let ended = session.sync();
    let mut io = ctx.io.borrow_mut();
    match outcome.and_then(|output| ended.map(|_| output)) {
        Ok(output) => {
            result_encode::send_notices(&mut io, &output.notices)?;
            ctx.reporter.note_all(&output.param_status);
            let value = output.rows.into_iter().next().and_then(|row| row.into_iter().next()).flatten();
            io.send(&Backend::FunctionCallResponse(value))?;
        }
        Err(err) => {
            if matches!(err.severity, Severity::Fatal | Severity::Panic) {
                return Err(WireError::Pg(err));
            }
            if crate::session_loop::exit_on_error(session) {
                return Err(WireError::Pg(err.with_severity(Severity::Fatal)));
            }
            result_encode::send_error_cycle(&mut io, &mut ctx.reporter, &[], &err, &[])?;
        }
    }
    drop(io);
    ctx.finish_command_cycle(session, session.txn_status(), false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn negative_argument_size_reports_pg_wording_with_value() {
        let mut body = Vec::new();
        body.extend_from_slice(&1397u32.to_be_bytes());
        body.extend_from_slice(&0u16.to_be_bytes());
        body.extend_from_slice(&1u16.to_be_bytes());
        body.extend_from_slice(&(-5i32).to_be_bytes());
        body.extend_from_slice(&0u16.to_be_bytes());
        let err = decode(&body).err().expect("negative argsize");
        assert_eq!(err.sqlstate.code(), "08P01");
        assert_eq!(err.message, "invalid argument size -5 in function call message");
    }

    #[test]
    fn oversized_unsigned_counts_do_not_spin_or_overallocate() {
        let mut body = Vec::new();
        body.extend_from_slice(&1397u32.to_be_bytes());
        body.extend_from_slice(&40_000u16.to_be_bytes());
        let err = decode(&body).err().expect("truncated format array");
        assert_eq!(err.sqlstate.code(), "08P01");
        assert_eq!(err.message, "insufficient data left in message");
    }
}
