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
use pgarbor::{ColumnInfo, Datum, PgError, Session, Severity, StatementOutput, StatementResult};
use pgarbor_types::oids;
use pgarbor_types::text::encoding::{has_raw_bytes, TextCodec, UTF8};

use crate::buf::MsgWriter;
use crate::consts::{B_COMMAND_COMPLETE, B_DATA_ROW, B_ROW_DESCRIPTION};
use crate::error::{WireError, WireResult};
use crate::session_loop::SessionCtx;

thread_local! {
    /// Reusable per-thread buffer coalescing `RowDescription`, `DataRow`s, and `CommandComplete`
    /// for single-result UTF-8 scalar simple queries so each lookup avoids per-column heap allocs
    /// and intermediate `ConnIo::scratch` copies.
    static SIMPLE_WIRE_BUF: std::cell::RefCell<Vec<u8>> = std::cell::RefCell::new(Vec::with_capacity(1024));
}

struct WireBufGuard(Vec<u8>);

impl WireBufGuard {
    fn take() -> Self {
        let mut buf = SIMPLE_WIRE_BUF.with(|cell| std::mem::take(&mut *cell.borrow_mut()));
        buf.clear();
        Self(buf)
    }
}

impl Drop for WireBufGuard {
    fn drop(&mut self) {
        let mut returned = std::mem::take(&mut self.0);
        returned.clear();
        if returned.capacity() <= 64 * 1024 {
            SIMPLE_WIRE_BUF.with(|cell| {
                let mut slot = cell.borrow_mut();
                if returned.capacity() >= slot.capacity() {
                    *slot = returned;
                }
            });
        }
    }
}

enum PreparedStatement {
    Direct { msg_count: u64, warnings: Vec<PgError>, codec: TextCodec },
    Encoded(crate::result_encode::EncodedRows),
}

#[inline]
fn is_plain_scalar_oid(oid: u32) -> bool {
    matches!(oid, oids::BOOL | oids::INT2 | oids::INT4 | oids::INT8 | oids::TEXT)
}

#[inline]
fn matches_plain_scalar(oid: u32, d: &Datum) -> bool {
    match (oid, d) {
        (_, Datum::Null) => true,
        (oids::BOOL, Datum::Bool(_)) => true,
        (oids::INT2, Datum::Int2(_)) => true,
        (oids::INT4, Datum::Int4(_)) => true,
        (oids::INT8, Datum::Int8(_)) => true,
        (oids::TEXT, Datum::Text(s)) => i32::try_from(s.len()).is_ok() && !has_raw_bytes(s),
        _ => false,
    }
}

#[inline]
fn format_i64_ascii(v: i64, out: &mut [u8; 24]) -> &[u8] {
    let neg = v < 0;
    let mut n = v.unsigned_abs();
    let mut i = out.len();
    if n == 0 {
        i -= 1;
        out[i] = b'0';
    } else {
        while n > 0 {
            i -= 1;
            out[i] = b'0' + (n % 10) as u8;
            n /= 10;
        }
    }
    if neg {
        i -= 1;
        out[i] = b'-';
    }
    &out[i..]
}

/// Directly encode a single-result UTF-8 plain-scalar `SELECT` (`RowDescription`, `DataRow`s,
/// `CommandComplete`) into `out`, returning the number of framed messages written.
/// Returns `None` for any case requiring the general `result_encode` path.
fn try_encode_simple_rows(
    output: &StatementOutput,
    codec: TextCodec,
    out: &mut Vec<u8>,
) -> Option<u64> {
    if !output.earlier.is_empty()
        || !output.result_formats.is_empty()
        || codec.server != UTF8
        || codec.client != UTF8
    {
        return None;
    }
    let StatementResult::Rows { columns, rows, tag } = &output.result else {
        return None;
    };
    if columns.len() > i16::MAX as usize {
        return None;
    }
    if !columns
        .iter()
        .all(|c| {
            c.record_shape == -1
                && c.type_mod == -1
                && is_plain_scalar_oid(c.type_oid)
                && !has_raw_bytes(&c.name)
        })
        || has_raw_bytes(tag)
    {
        return None;
    }
    if !rows.iter().all(|row| {
        row.len() == columns.len()
            && row
                .iter()
                .zip(columns.iter())
                .all(|(d, c)| matches_plain_scalar(c.type_oid, d))
    }) {
        return None;
    }
    if write_direct_rows(columns, rows, tag, out).is_err() {
        out.clear();
        return None;
    }
    Some(rows.len() as u64 + 2)
}

fn write_direct_rows(
    columns: &[ColumnInfo],
    rows: &[Vec<Datum>],
    tag: &str,
    out: &mut Vec<u8>,
) -> pgarbor_common::Result<()> {
    out.clear();
    let mut rd = MsgWriter::begin(out, B_ROW_DESCRIPTION);
    let col_count = i16::try_from(columns.len()).map_err(|_| {
        PgError::new(
            pgarbor_common::SqlState::PROGRAM_LIMIT_EXCEEDED,
            "too many columns for wire format",
        )
    })?;
    rd.put_i16(col_count);
    for c in columns {
        rd.put_cstr(&c.name);
        rd.put_u32(c.table_oid);
        rd.put_i16(c.column_attnum);
        rd.put_u32(c.type_oid);
        rd.put_i16(c.type_len);
        rd.put_i32(c.type_mod);
        rd.put_i16(0);
    }
    rd.finish()?;

    let mut num_buf = [0u8; 24];
    for row in rows {
        let mut dr = MsgWriter::begin(out, B_DATA_ROW);
        let row_cols = i16::try_from(row.len()).map_err(|_| {
            PgError::new(
                pgarbor_common::SqlState::PROGRAM_LIMIT_EXCEEDED,
                "too many columns for wire format",
            )
        })?;
        dr.put_i16(row_cols);
        for d in row {
            match d {
                Datum::Null => dr.put_i32(-1),
                Datum::Bool(b) => {
                    dr.put_i32(1);
                    dr.put_u8(if *b { b't' } else { b'f' });
                }
                Datum::Int2(v) => {
                    let s = format_i64_ascii(i64::from(*v), &mut num_buf);
                    dr.put_i32(s.len() as i32);
                    dr.put_bytes(s);
                }
                Datum::Int4(v) => {
                    let s = format_i64_ascii(i64::from(*v), &mut num_buf);
                    dr.put_i32(s.len() as i32);
                    dr.put_bytes(s);
                }
                Datum::Int8(v) => {
                    let s = format_i64_ascii(*v, &mut num_buf);
                    dr.put_i32(s.len() as i32);
                    dr.put_bytes(s);
                }
                Datum::Text(s) => {
                    let len = i32::try_from(s.len()).map_err(|_| {
                        PgError::new(
                            pgarbor_common::SqlState::PROGRAM_LIMIT_EXCEEDED,
                            "value too long for wire format",
                        )
                    })?;
                    dr.put_i32(len);
                    dr.put_bytes(s.as_bytes());
                }
                _ => {}
            }
        }
        dr.finish()?;
    }

    let mut cc = MsgWriter::begin(out, B_COMMAND_COMPLETE);
    cc.put_cstr(tag);
    cc.finish()
}

/// Handle one Query message (module docs).
pub fn handle(ctx: &mut SessionCtx<'_>, session: &mut Session, sql: &str) -> WireResult<()> {
    // COPY shares the connection I/O through its channel. Never retain a RefCell borrow while the
    // session executes; the sink below runs only between statements.
    let io = &ctx.io;
    let copy = ctx.copy.as_ref();
    let streamed = ctx.rows.as_ref();
    let reporter = &mut ctx.reporter;
    let mut transport_error = None;
    let wire_buf = std::cell::RefCell::new(WireBufGuard::take());
    let prepared = std::cell::RefCell::new(None);
    let mut synced_codec = false;
    let mut client_encoding_changed = false;
    let before_head = crate::logical_repl::capture_before_head(ctx.shared, session);
    let started = ctx.shared.config.metrics.as_ref().map(|_| std::time::Instant::now());
    let out = session.simple_query_streaming_checked_output(sql, |session, output| {
        let has_transcript = io.borrow().transcript.is_some();
        if !has_transcript {
            let codec = session.text_codec()?;
            let mut wb = wire_buf.borrow_mut();
            if let Some(msg_count) = try_encode_simple_rows(output, codec, &mut wb.0) {
                let warnings = session.take_output_warnings();
                *prepared.borrow_mut() = Some(PreparedStatement::Direct { msg_count, warnings, codec });
                return Ok(());
            }
        }
        *prepared.borrow_mut() = Some(PreparedStatement::Encoded(
            crate::result_encode::prepare_statement_rows(session, output)?,
        ));
        Ok(())
    }, |session, statement| {
        let sent = (|| {
            if let Some(copy) = copy {
                copy.finish_statement(true, io)?;
            }
            let item = prepared
                .borrow_mut()
                .take()
                .ok_or_else(|| WireError::Pg(PgError::internal("missing checked result")))?;
            let header_sent = streamed.is_some_and(|s| s.borrow_mut().take_header_sent());
            match item {
                PreparedStatement::Direct { msg_count, warnings, codec } => {
                    let effective_codec = if statement
                        .param_status
                        .iter()
                        .any(|(k, _)| k == "client_encoding")
                    {
                        client_encoding_changed = true;
                        session.text_codec()?
                    } else {
                        codec
                    };
                    let mut io_ref = io.borrow_mut();
                    if io_ref.codec != effective_codec {
                        io_ref.codec = effective_codec;
                    }
                    synced_codec = true;
                    if header_sent {
                        return crate::result_encode::send_streamed_end(
                            &mut io_ref,
                            reporter,
                            &statement,
                        );
                    }
                    if !statement.notices.is_empty() {
                        crate::result_encode::send_notices(&mut io_ref, &statement.notices)?;
                    }
                    if !warnings.is_empty() {
                        crate::result_encode::send_notices(&mut io_ref, &warnings)?;
                    }
                    let wb = wire_buf.borrow();
                    io_ref.writer.push_raw(&wb.0);
                    io_ref.seq += msg_count;
                    if io_ref.writer.pending() > crate::framing::AUTO_FLUSH_BYTES {
                        io_ref.flush()?;
                    }
                    if !statement.param_status.is_empty() {
                        reporter.note_all(&statement.param_status);
                    }
                    Ok(())
                }
                PreparedStatement::Encoded(rows) => {
                    let codec = session.text_codec()?;
                    let mut io_ref = io.borrow_mut();
                    if io_ref.codec != codec {
                        io_ref.codec = codec;
                    }
                    synced_codec = true;
                    if statement
                        .param_status
                        .iter()
                        .any(|(k, _)| k == "client_encoding")
                    {
                        client_encoding_changed = true;
                    }
                    if header_sent {
                        // Its RowDescription and rows are on the way: only the end is left.
                        return crate::result_encode::send_streamed_end(
                            &mut io_ref,
                            reporter,
                            &statement,
                        );
                    }
                    crate::result_encode::send_prepared_statement_output(
                        &mut io_ref,
                        reporter,
                        &statement,
                        rows,
                    )
                }
            }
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
    drop(wire_buf);
    if let Some(m) = &ctx.shared.config.metrics {
        m.inc_queries();
        if let Some(t) = started {
            m.observe_query_duration(t.elapsed());
        }
    }
    if (out.error.is_some() || transport_error.is_some())
        && let Some(sink) = streamed
    {
        // A failed statement leaves its mark behind.
        sink.borrow_mut().take_header_sent();
    }
    if let Some(e) = transport_error {
        return Err(e);
    }
    if let Some(copy) = copy {
        copy.finish_statement(false, io)?;
    }

    let mut io_ref = io.borrow_mut();
    if !synced_codec || client_encoding_changed || out.error.is_some() {
        let codec = session.text_codec()?;
        if io_ref.codec != codec {
            io_ref.codec = codec;
        }
    }
    if let Some(err) = &out.error {
        session.log_error_statement(err, sql, None);
        if matches!(err.severity, Severity::Fatal | Severity::Panic) {
            crate::result_encode::send_notices(&mut io_ref, &out.error_notices)?;
            return Err(WireError::Pg(err.clone()));
        }
        if crate::session_loop::exit_on_error(session) {
            crate::result_encode::send_notices(&mut io_ref, &out.error_notices)?;
            return Err(WireError::Pg(err.clone().with_severity(Severity::Fatal)));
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
        if let Some(m) = &ctx.shared.config.metrics {
            m.inc_errors();
        }
    }

    crate::logical_repl::after_sql_statement(ctx.shared, session, before_head, sql);
    drop(io_ref);
    ctx.finish_command_cycle(session, out.status, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{encode_backend, Backend};
    use crate::result_encode::row_fields;

    #[test]
    fn direct_simple_rows_match_encode_backend_bytes() {
        let columns = vec![
            ColumnInfo {
                record_shape: -1,
                name: "id".to_string(),
                type_oid: oids::INT4,
                type_mod: -1,
                type_len: 4,
                table_oid: 16384,
                column_attnum: 1,
            },
            ColumnInfo {
                record_shape: -1,
                name: "val".to_string(),
                type_oid: oids::TEXT,
                type_mod: -1,
                type_len: -1,
                table_oid: 16384,
                column_attnum: 2,
            },
            ColumnInfo {
                record_shape: -1,
                name: "flag".to_string(),
                type_oid: oids::BOOL,
                type_mod: -1,
                type_len: 1,
                table_oid: 16384,
                column_attnum: 3,
            },
            ColumnInfo {
                record_shape: -1,
                name: "big".to_string(),
                type_oid: oids::INT8,
                type_mod: -1,
                type_len: 8,
                table_oid: 16384,
                column_attnum: 4,
            },
        ];
        let rows = vec![vec![
            Datum::Int4(i32::MIN),
            Datum::text("v42"),
            Datum::Bool(true),
            Datum::Int8(i64::MIN),
        ], vec![
            Datum::Int4(0),
            Datum::Null,
            Datum::Bool(false),
            Datum::Int8(123_456_789),
        ]];
        let output = StatementOutput {
            earlier: Vec::new(),
            result: StatementResult::Rows {
                columns: columns.clone(),
                rows: rows.clone(),
                tag: "SELECT 2".to_string(),
            },
            notices: Vec::new(),
            param_status: Vec::new(),
            result_formats: Vec::new(),
        };

        let mut actual = Vec::new();
        let count = try_encode_simple_rows(&output, TextCodec::default(), &mut actual);
        assert_eq!(count, Some(4));

        let mut expected = Vec::new();
        encode_backend(&Backend::RowDescription(row_fields(&columns, &[])), TextCodec::default(), &mut expected)
            .ok();
        encode_backend(
            &Backend::DataRow(vec![
                Some(i32::MIN.to_string().into_bytes()),
                Some(b"v42".to_vec()),
                Some(b"t".to_vec()),
                Some(i64::MIN.to_string().into_bytes()),
            ]),
            TextCodec::default(),
            &mut expected,
        )
        .ok();
        encode_backend(
            &Backend::DataRow(vec![
                Some(b"0".to_vec()),
                None,
                Some(b"f".to_vec()),
                Some(b"123456789".to_vec()),
            ]),
            TextCodec::default(),
            &mut expected,
        )
        .ok();
        encode_backend(&Backend::CommandComplete { tag: "SELECT 2".to_string() }, TextCodec::default(), &mut expected)
            .ok();
        assert_eq!(actual, expected);
    }

    #[test]
    fn direct_simple_rows_declines_raw_byte_escaped_text() {
        let escaped = pgarbor_types::text::encoding::encode_raw_bytes(b"caf\xc3\x00");
        let output = StatementOutput {
            earlier: Vec::new(),
            result: StatementResult::Rows {
                columns: vec![ColumnInfo {
                    record_shape: -1,
                    name: "s".to_string(),
                    type_oid: oids::TEXT,
                    type_mod: -1,
                    type_len: -1,
                    table_oid: 0,
                    column_attnum: 0,
                }],
                rows: vec![vec![Datum::Text(escaped)]],
                tag: "SELECT 1".to_string(),
            },
            notices: Vec::new(),
            param_status: Vec::new(),
            result_formats: Vec::new(),
        };
        let mut buf = Vec::new();
        assert_eq!(try_encode_simple_rows(&output, TextCodec::default(), &mut buf), None);
        assert!(buf.is_empty());
    }

    #[test]
    fn direct_simple_rows_declines_non_utf8_and_non_scalar() {
        let output = StatementOutput {
            earlier: Vec::new(),
            result: StatementResult::Rows {
                columns: vec![ColumnInfo {
                    record_shape: -1,
                    name: "x".to_string(),
                    type_oid: oids::INT4,
                    type_mod: -1,
                    type_len: 4,
                    table_oid: 0,
                    column_attnum: 0,
                }],
                rows: vec![vec![Datum::Int4(1)]],
                tag: "SELECT 1".to_string(),
            },
            notices: Vec::new(),
            param_status: Vec::new(),
            result_formats: Vec::new(),
        };
        let mut buf = Vec::new();
        let non_utf8 = TextCodec { client: 0, server: UTF8 };
        assert_eq!(try_encode_simple_rows(&output, non_utf8, &mut buf), None);
        assert!(buf.is_empty());
    }
}
