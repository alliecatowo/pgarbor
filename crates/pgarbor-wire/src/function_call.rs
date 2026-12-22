//! The FunctionCall message (PG `HandleFunctionRequest`): function OID, argument formats, arguments
//! and the result format; answered with FunctionCallResponse or ErrorResponse, then ReadyForQuery.

use pgarbor::{FormatCode, Session};
use pgarbor_common::{PgError, Result, SqlState};

use crate::backend::Backend;
use crate::buf::MsgReader;
use crate::error::WireResult;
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
    let count = |r: &mut MsgReader<'_>| -> Result<usize> {
        usize::try_from(r.read_i16()?)
            .map_err(|_| PgError::new(SqlState::PROTOCOL_VIOLATION, "invalid message format"))
    };
    let formats = count(&mut r)?;
    let mut arg_formats = Vec::new();
    for _ in 0..formats {
        arg_formats.push(FormatCode::from_i16(r.read_i16()?)?);
    }
    let arguments = count(&mut r)?;
    let mut args = Vec::new();
    for _ in 0..arguments {
        args.push(match r.read_i32()? {
            -1 => None,
            length => {
                let length = usize::try_from(length).map_err(|_| {
                    PgError::new(SqlState::PROTOCOL_VIOLATION, "invalid argument size in function call message")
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
        Err(err) => result_encode::send_error_cycle(&mut io, &mut ctx.reporter, &[], &err, &[])?,
    }
    result_encode::finish_cycle(&mut io, &mut ctx.reporter, session.txn_status())
}
