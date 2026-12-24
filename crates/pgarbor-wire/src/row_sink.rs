//! The connection's [`pgarbor::row_stream::RowSink`]: batches of a result that is still being produced
//! go straight to the socket. The write blocks while the client does not read, which holds the query
//! back, and at most one batch and the output buffer are in memory.
use std::cell::RefCell;
use std::rc::Rc;

use pgarbor::row_stream::{RowBatch, RowSink};
use pgarbor::{PgError, Result, Session, SqlState};

use crate::backend::Backend;
use crate::error::WireResult;
use crate::result_encode::{row_fields, send_notices};
use crate::session_loop::SharedIo;

pub struct WireRowSink {
    io: SharedIo,
    /// The RowDescription of the running statement has been sent.
    header_sent: bool,
}

pub type SharedRowSink = Rc<RefCell<WireRowSink>>;

impl WireRowSink {
    fn write(&mut self, batch: RowBatch<'_>) -> WireResult<()> {
        let mut io = self.io.borrow_mut();
        io.codec = batch.codec;
        send_notices(&mut io, &batch.early)?;
        if let Some((columns, formats)) = batch.header {
            io.send(&Backend::RowDescription(row_fields(columns, formats)))?;
            self.header_sent = true;
        }
        let mut notices = batch.notices.into_iter().peekable();
        for (index, row) in batch.rows.into_iter().enumerate() {
            while let Some((_, notice)) = notices.next_if(|(at, _)| *at <= index) {
                send_notices(&mut io, std::slice::from_ref(&notice))?;
            }
            io.send(&Backend::DataRow(row))?;
        }
        for (_, notice) in notices {
            send_notices(&mut io, std::slice::from_ref(&notice))?;
        }
        Ok(())
    }

    /// The statement is over: whether its RowDescription left already.
    pub(crate) fn take_header_sent(&mut self) -> bool {
        std::mem::take(&mut self.header_sent)
    }
}

impl RowSink for WireRowSink {
    fn send(&mut self, batch: RowBatch<'_>) -> Result<()> {
        // The connection is found broken again when the rest of the reply is written.
        self.write(batch).map_err(|_| PgError::new(SqlState(*b"08006"), "could not send data to client"))
    }
}

/// Create the sink and install it into `session`.
pub fn install(session: &mut Session, io: &SharedIo) -> SharedRowSink {
    let sink = Rc::new(RefCell::new(WireRowSink { io: io.clone(), header_sent: false }));
    session.set_row_sink(Some(sink.clone()));
    sink
}
