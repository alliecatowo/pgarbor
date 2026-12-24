//! Delivery of a query's rows while it runs ([`pgarbor_exec::outlet`]): they are encoded here and
//! passed to the [`RowSink`] the wire layer installed.
use std::cell::RefCell;
use std::rc::Rc;

use pgarbor_common::Result;
use pgarbor_exec::context::{reaches_client, ExecContext};
use pgarbor_exec::outlet::{RowOutlet, SharedOutlet};
use pgarbor_exec::{ExecResult, Row};

use crate::portal::{column_formats, encode_row_with};
use crate::session::Session;
use pgarbor_types::text::encoding::TextCodec;
use crate::{ColumnInfo, EncodedRow, FormatCode, PgError};

/// One batch of a result that is still being produced.
pub struct RowBatch<'a> {
    /// The columns, when no Describe has announced them: the RowDescription goes before the first batch.
    pub header: Option<(&'a [ColumnInfo], &'a [FormatCode])>,
    /// Raised before the query ran: they go before the header.
    pub early: Vec<PgError>,
    /// Each goes before the row of this index (`rows.len()`: after the last).
    pub notices: Vec<(usize, PgError)>,
    pub codec: TextCodec,
    pub rows: Vec<EncodedRow>,
}

/// The client's end of a streamed result.
pub trait RowSink {
    /// Deliver a batch. Blocks while the client does not read; an error ends the query.
    fn send(&mut self, batch: RowBatch<'_>) -> Result<()>;
}

/// The [`RowOutlet`] of one statement.
pub(crate) struct Outlet {
    sink: Rc<RefCell<dyn RowSink>>,
    columns: Vec<ColumnInfo>,
    formats: Vec<FormatCode>,
    /// Send the columns with the first batch.
    header: bool,
    codec: TextCodec,
    client_min: String,
    /// Something reached the client: the statement cannot be run again.
    pub(crate) sent: bool,
    /// Rows delivered.
    pub(crate) rows: usize,
}

impl RowOutlet for Outlet {
    fn put(&mut self, cx: &mut ExecContext, rows: Vec<Row>, early: usize, marks: &[(usize, usize)]) -> Result<()> {
        let ctx = cx.se.io_ctx();
        // A row that cannot be encoded ends the result; the rows before it have left.
        let mut encoded = Vec::with_capacity(rows.len());
        let mut failed = None;
        for row in &rows {
            match encode_row_with(&ctx, &self.columns, &self.formats, row) {
                Ok(row) => encoded.push(row),
                Err(error) => {
                    failed = Some(error);
                    break;
                }
            }
        }
        let mut before = cx.se.take_notices();
        let during = before.split_off(early.min(before.len()));
        before.retain(|n| reaches_client(n.severity, &self.client_min));
        // What an attempt given up sent ahead of a wait, the client has.
        cx.stmt.sent_ahead.drop_sent(&mut before);
        let mut mark = 0;
        let notices = during
            .into_iter()
            .enumerate()
            .filter_map(|(i, notice)| {
                while marks.get(mark).is_some_and(|&(raised, _)| raised <= early + i) {
                    mark += 1;
                }
                let at = marks.get(mark).map_or(rows.len(), |&(_, row)| row);
                // Nothing was raised after a row that could not be encoded.
                (at <= encoded.len() && reaches_client(notice.severity, &self.client_min) && !cx.stmt.sent_ahead.take_sent(notice.severity))
                    .then_some((at, notice))
            })
            .collect();
        self.sent = true;
        cx.txn.set_output_left(true);
        self.rows += encoded.len();
        let header = std::mem::take(&mut self.header).then_some((self.columns.as_slice(), self.formats.as_slice()));
        self.sink.borrow_mut().send(RowBatch { header, early: before, notices, codec: self.codec, rows: encoded })?;
        failed.map_or(Ok(()), Err)
    }
}

impl Session {
    /// Where the rows of a running query go (`None` = results are returned whole).
    pub fn set_row_sink(&mut self, sink: Option<Rc<RefCell<dyn RowSink>>>) {
        self.row_sink = sink;
    }

    /// The outlet for one query with these result columns, if the session has a sink.
    pub(crate) fn row_outlet(&self, columns: Vec<ColumnInfo>, formats: &[FormatCode], header: bool) -> Result<Option<Rc<RefCell<Outlet>>>> {
        let Some(sink) = self.row_sink.clone() else { return Ok(None) };
        let formats = column_formats(columns.len(), formats)?;
        let codec = self.text_codec()?;
        let client_min = self.guc.show("client_min_messages").unwrap_or_default();
        Ok(Some(Rc::new(RefCell::new(Outlet { sink, columns, formats, header, codec, client_min, sent: false, rows: 0 }))))
    }
}

/// A result that began to leave ends the same way: its last rows go through the outlet too.
pub(crate) fn put_last(outlet: Option<&Rc<RefCell<Outlet>>>, cx: &mut ExecContext, result: &mut Result<ExecResult>) {
    let (Some(outlet), Ok(ExecResult::Rows { rows, .. })) = (outlet, &mut *result) else { return };
    if outlet.borrow().sent {
        let last = std::mem::take(rows);
        if let Err(error) = outlet.borrow_mut().put(cx, last, 0, &[]) {
            *result = Err(error);
        }
    }
}

pub(crate) fn as_exec(outlet: &Rc<RefCell<Outlet>>) -> SharedOutlet {
    outlet.clone()
}
