//! Turning embedded-API results into backend messages (lease WIR-14). PG: `access/common/printtup.c`
//! (`SendRowDescriptionMessage`, `printtup`), `tcop/dest.c` (`EndCommand`, `NullCommand`),
//! `tcop/postgres.c` (`ReadyForQuery` path: `ReportChangedGUCOptions` then `Z`).
//!
//! ## Message order for one simple-query statement result (`StatementOutput`)
//! 1. every `notices[i]` as NoticeResponse (`error_fields::notice_message`), in order;
//! 2. the rows of `earlier` (SELECTs that rules added), each as `RowDescription` and `DataRow`s without a
//!    `CommandComplete`, then the result:
//!    * `Empty` -> `EmptyQueryResponse`;
//!    * `Command{tag}` -> `CommandComplete{tag}`;
//!    * `Rows{columns, rows, tag}` -> `RowDescription` (formats from `out.result_formats`: text unless
//!      a BINARY cursor's FETCH set them), one `DataRow` per row, `CommandComplete{tag}`. Every row is
//!      encoded with `Session::encode_row(columns, &out.result_formats, row)` BEFORE the RowDescription is queued; if encoding fails
//!      the function returns that `PgError` having queued nothing for this result (the caller reports it
//!      as the statement's error);
//! 3. `param_status` is NOT written here: it is handed to the [`ParamReporter`], which emits
//!    ParameterStatus just before ReadyForQuery ([`finish_cycle`]).
//!
//! ## Error cycle (`send_error_cycle`)
//! notices raised by the failing statement, then ErrorResponse, then (after the caller's rollback
//! output) the reporter drains and ReadyForQuery. FATAL/PANIC errors are sent and flushed but NOT
//! followed by ReadyForQuery; the caller closes the connection.
use pgarbor::{ColumnInfo, FormatCode, Session, StatementOutput, StatementResult, TxnStatus};
use pgarbor_common::{PgError, Result};

use crate::backend::{format_for_column, Backend, RowField};
use crate::conn_io::ConnIo;
use crate::error::{WireError, WireResult};
use crate::error_fields::{error_message, notice_message};
use crate::param_report::ParamReporter;

/// RowDescription fields for `columns` with the result formats of a portal (empty slice = all text;
/// one entry applies to all columns; else one per column). Used for simple Query (empty formats),
/// Describe portal (the formats recorded at Bind) and Describe statement (empty formats).
pub fn row_fields(columns: &[ColumnInfo], formats: &[FormatCode]) -> Vec<RowField> {
    columns
        .iter()
        .enumerate()
        .map(|(i, c)| RowField {
            name: c.name.clone(),
            table_oid: c.table_oid,
            column_attnum: c.column_attnum,
            type_oid: c.type_oid,
            type_len: c.type_len,
            type_mod: c.type_mod,
            format: format_for_column(formats, i).as_i16(),
        })
        .collect()
}

/// Queue NoticeResponse messages for `notices` (module docs).
pub fn send_notices(io: &mut ConnIo, notices: &[PgError]) -> WireResult<()> {
    for notice in notices {
        io.send(&notice_message(notice))?;
    }
    Ok(())
}

/// Queue the messages of one statement result (module docs, steps 1-2) and hand `param_status` to
/// `reporter`. A row-encoding error is returned as `Err(WireError::Pg(e))` with nothing queued for
/// the result (notices of the statement stay queued).
pub fn send_statement_output(
    io: &mut ConnIo,
    session: &Session,
    reporter: &mut ParamReporter,
    out: &StatementOutput,
) -> WireResult<()> {
    send_notices(io, &out.notices)?;

    let encoded_rows = prepare_statement_rows(session, out).map_err(WireError::Pg)?;
    send_prepared_result(io, reporter, out, encoded_rows)
}

/// The rows of each result set of a statement (`StatementOutput::earlier`, then `result`), and the
/// warnings their conversion raised. Single-result statements avoid allocating an outer `Vec`.
pub struct EncodedRows {
    sets: EncodedSets,
    warnings: Vec<PgError>,
}

enum EncodedSets {
    Single(Vec<Vec<Option<Vec<u8>>>>),
    Multi(Vec<Vec<Vec<Option<Vec<u8>>>>>),
}

/// Convert the rows of a result before the statement commits. No protocol messages are sent at this point:
/// a failed conversion leaves no RowDescription or partial set of DataRows on the wire (printtup.c sends
/// each tuple only after its output functions have completed).
pub fn prepare_statement_rows(session: &Session, out: &StatementOutput) -> pgarbor::Result<EncodedRows> {
    let sets = if out.earlier.is_empty() {
        let rows = match &out.result {
            StatementResult::Rows { columns, rows, .. } => {
                rows.iter().map(|row| session.encode_row(columns, &out.result_formats, row)).collect::<pgarbor::Result<_>>()?
            }
            _ => Vec::new(),
        };
        EncodedSets::Single(rows)
    } else {
        let sets: pgarbor::Result<_> = out.earlier
            .iter()
            .chain([&out.result])
            .map(|result| match result {
                StatementResult::Rows { columns, rows, .. } => {
                    rows.iter().map(|row| session.encode_row(columns, &out.result_formats, row)).collect()
                }
                _ => Ok(Vec::new()),
            })
            .collect();
        EncodedSets::Multi(sets?)
    };
    Ok(EncodedRows { sets, warnings: session.take_output_warnings() })
}

/// Publish a result checked earlier, after the statement has committed.
pub fn send_prepared_statement_output(io: &mut ConnIo, reporter: &mut ParamReporter, out: &StatementOutput, encoded_rows: EncodedRows) -> WireResult<()> {
    send_notices(io, &out.notices)?;
    send_prepared_result(io, reporter, out, encoded_rows)
}

/// The end of a result whose rows were sent while the statement ran ([`crate::row_sink`]).
pub fn send_streamed_end(io: &mut ConnIo, reporter: &mut ParamReporter, out: &StatementOutput) -> WireResult<()> {
    send_notices(io, &out.notices)?;
    if let StatementResult::Rows { tag, .. } = &out.result {
        io.send_command_complete(tag)?;
    }
    reporter.note_all(&out.param_status);
    Ok(())
}

fn send_prepared_result(io: &mut ConnIo, reporter: &mut ParamReporter, out: &StatementOutput, encoded_rows: EncodedRows) -> WireResult<()> {
    send_notices(io, &encoded_rows.warnings)?;
    match encoded_rows.sets {
        EncodedSets::Single(rows) => {
            if let StatementResult::Rows { columns, .. } = &out.result {
                io.send_row_description(columns, &out.result_formats)?;
            }
            for row in rows {
                io.send(&Backend::DataRow(row))?;
            }
        }
        EncodedSets::Multi(sets) => {
            for (result, rows) in out.earlier.iter().chain([&out.result]).zip(sets) {
                if let StatementResult::Rows { columns, .. } = result {
                    io.send_row_description(columns, &out.result_formats)?;
                }
                for row in rows {
                    io.send(&Backend::DataRow(row))?;
                }
            }
        }
    }
    match &out.result {
        StatementResult::Empty => io.send(&Backend::EmptyQueryResponse)?,
        StatementResult::Command { tag } | StatementResult::Rows { tag, .. } => {
            io.send_command_complete(tag)?;
        }
    }
    reporter.note_all(&out.param_status);
    Ok(())
}

/// Queue the ErrorResponse for `err` (preceded by `notices`), hand `param_status` to the reporter,
/// and flush when `err` is FATAL/PANIC (the caller then closes).
pub fn send_error_cycle(
    io: &mut ConnIo,
    reporter: &mut ParamReporter,
    notices: &[PgError],
    err: &PgError,
    param_status: &[(String, String)],
) -> WireResult<()> {
    send_notices(io, notices)?;
    io.send(&error_message(err))?;
    reporter.note_all(param_status);
    if matches!(err.severity, pgarbor_common::Severity::Fatal | pgarbor_common::Severity::Panic) {
        io.flush()?;
    }
    Ok(())
}

/// End of a command cycle: queue the reporter's pending ParameterStatus messages, then
/// `ReadyForQuery(status)`, then flush.
pub fn finish_cycle(io: &mut ConnIo, reporter: &mut ParamReporter, status: TxnStatus) -> WireResult<()> {
    for message in reporter.drain() {
        io.send(&message)?;
    }
    io.send_ready(status)?;
    io.flush()
}

/// Session-level helper: `Result` -> `WireResult`.
pub fn lift<T>(r: Result<T>) -> WireResult<T> {
    r.map_err(WireError::Pg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn row_fields_preserve_metadata_and_use_text_for_simple_query() {
        let columns = vec![ColumnInfo {
            record_shape: -1,
            name: "answer".to_string(),
            type_oid: 23,
            type_mod: -1,
            type_len: 4,
            table_oid: 0,
            column_attnum: 0,
        }];
        let fields = row_fields(&columns, &[]);
        assert_eq!(fields.len(), 1);
        assert_eq!(fields[0].name, "answer");
        assert_eq!(fields[0].type_oid, 23);
        assert_eq!(fields[0].format, 0);
    }

    #[test]
    fn row_fields_broadcast_single_and_apply_per_column_formats() {
        let col = |name: &str, type_oid: u32| ColumnInfo {
            record_shape: -1,
            name: name.to_string(),
            type_oid,
            type_mod: -1,
            type_len: 4,
            table_oid: 0,
            column_attnum: 0,
        };
        let cols = vec![col("a", 23), col("b", 25), col("c", 16)];
        let empty: Vec<i16> = row_fields(&cols, &[]).into_iter().map(|f| f.format).collect();
        let single_bin: Vec<i16> = row_fields(&cols, &[FormatCode::Binary]).into_iter().map(|f| f.format).collect();
        let mixed: Vec<i16> = row_fields(&cols, &[FormatCode::Text, FormatCode::Binary, FormatCode::Text])
            .into_iter()
            .map(|f| f.format)
            .collect();
        assert_eq!(empty, vec![0, 0, 0]);
        assert_eq!(single_bin, vec![1, 1, 1]);
        assert_eq!(mixed, vec![0, 1, 0]);
    }

    #[test]
    fn error_cycle_and_finish_cycle_emit_notices_error_status_ready_in_order() {
        use std::io::Read;
        use std::net::{TcpListener, TcpStream};
        use std::time::Duration;
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let mut client = TcpStream::connect(addr).expect("connect");
        client.set_read_timeout(Some(Duration::from_secs(2))).expect("timeout");
        let (server, _) = listener.accept().expect("accept");
        let cfg = crate::config::ServerConfig::loopback("main");
        let mut io = ConnIo::new(crate::transport::Stream::Tcp(server), 1, &cfg).expect("conn_io");
        let mut reporter = ParamReporter::new(&[("application_name".into(), "init".into())]);
        let notice = PgError::new(pgarbor_common::SqlState::SUCCESSFUL_COMPLETION, "heads up")
            .with_severity(pgarbor_common::Severity::Notice);
        let err = PgError::new(pgarbor_common::SqlState::DIVISION_BY_ZERO, "division by zero");
        send_error_cycle(
            &mut io,
            &mut reporter,
            &[notice],
            &err,
            &[("application_name".into(), "next".into())],
        )
        .expect("send error cycle");
        finish_cycle(&mut io, &mut reporter, TxnStatus::Idle).expect("finish cycle");
        drop(io);

        let mut buf = Vec::new();
        client.read_to_end(&mut buf).expect("read");
        let mut pos = 0;
        let mut tags = Vec::new();
        while pos < buf.len() {
            tags.push(buf[pos]);
            let len = u32::from_be_bytes([buf[pos + 1], buf[pos + 2], buf[pos + 3], buf[pos + 4]]) as usize;
            pos += 1 + len;
        }
        assert_eq!(tags, vec![b'N', b'E', b'S', b'Z']);
    }
}
