//! COPY IN / COPY OUT over the wire (lease WIR-13; WIRE-08). PG: `commands/copyfromparse.c`
//! (`ReceiveCopyBegin`, `CopyGetData`), `commands/copyto.c` (`SendCopyBegin`, `SendCopyEnd`),
//! `protocol.sgml` "COPY Operations".
//!
//! The executor (`pgarbor_exec::copy::execute_copy`) talks to the client through a byte channel with
//! `read_chunk` / `write_chunk` (trait `pgarbor_exec::copy::CopyChannel`, installed with
//! `Session::set_copy_channel`). [`WireCopyChannel`] is that channel for a network connection.
//!
//! [`WireCopyChannel`] implements `pgarbor::CopyChannel`; [`install`] boxes it into the session. The
//! executor calls `start` once per COPY (amendment `pgarbor-wire-05`), which sends the COPY response
//! with the real overall format and column count before any data moves.
//! In a multi-statement string COPY data follows the results of the earlier statements, which are queued
//! before the next statement runs (`simple_query.rs`, amendment `pgarbor-wire-01`).
//!
//! ## COPY FROM STDIN (client -> server)
//! `start` queues `CopyInResponse{overall_format: binary as u8, column_formats: [binary; ncols]}` and
//! flushes. Then each `read_chunk` loops reading raw frames (`ConnIo::poll_raw`):
//! * `d` CopyData -> return `Some(body)`;
//! * `c` CopyDone -> mark finished, return `None` (and on later calls keep returning `None`);
//! * `f` CopyFail(message) -> `Err(57014 "COPY from stdin failed: <message>")` (the colon and space
//!   are always present, as in PG);
//! * `H` Flush and `S` Sync -> ignored (PG ignores them during COPY IN);
//! * EOF, a bad length word, or a message other than CopyData over 10000 bytes -> `Err(08006
//!   "unexpected EOF on client connection with an open transaction")`;
//! * anything else -> `Err(08P01 "unexpected message type 0x%02X during COPY from stdin")` with the tag
//!   as two UPPERCASE hex digits.
//!
//! After the last two the message stream cannot be trusted any more: the statement's error is followed by
//! FATAL 08P01 "terminating connection because protocol synchronization was lost"
//! ([`CopyHandle::check_sync`]) and the connection closes. While it waits, a COPY notices that its session
//! is being terminated (FATAL 57P01); a query cancel waits for the client's next message, as in PG.
//!
//! ## COPY TO STDOUT (server -> client)
//! `start` queues `CopyOutResponse` as above; every `write_chunk` queues one `CopyData(chunk)`
//! (auto-flush handles volume). [`CopyHandle::finish_statement`]`(true)` queues `CopyDone` when output
//! had started and flushes; `finish_statement(false)` queues nothing.
//! An error while the channel is in COPY OUT mode is delivered as the normal ErrorResponse; the
//! client's libpq understands that. Notices raised while the COPY runs are sent between the rows
//! (`CopyChannel::notices`).
//!
//! ## State sharing
//! The channel is moved into the `Session`; the wire layer keeps a [`CopyHandle`] clone of the same
//! `Rc<RefCell<CopyShared>>` to learn whether data flowed and to emit CopyDone.
use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use pgarbor::{CancelToken, CopyChannel, CopyDirection, Session};
use pgarbor_common::{PgError, Result, SqlState, Severity};

use crate::backend::{Backend, CopyResponse};
use crate::buf::MsgReader;
use crate::consts::{F_COPY_DATA, F_COPY_DONE, F_COPY_FAIL, SMALL_MESSAGE_LIMIT};
use crate::error::{WireError, WireResult};
use crate::framing::{Frame, Polled};
use crate::session_loop::SharedIo;

/// Progress shared between the channel (inside the session) and the wire loop.
#[derive(Debug, Default)]
pub struct CopyShared {
    /// CopyInResponse/CopyOutResponse already queued for the current statement.
    pub started: bool,
    pub direction_out: bool,
    /// CopyDone received (IN) / sent (OUT) for the current statement.
    pub finished: bool,
    /// The client's messages cannot be followed any more (module docs). Never reset.
    pub sync_lost: bool,
}

/// Wire-side handle (see module docs).
#[derive(Clone, Debug, Default)]
pub struct CopyHandle {
    pub(crate) shared: Rc<RefCell<CopyShared>>,
}

impl CopyHandle {
    /// After a statement's error was sent: `Err` with the FATAL that ends the connection when that error
    /// left the message stream out of step.
    pub fn check_sync(&self) -> WireResult<()> {
        if !self.shared.borrow().sync_lost {
            return Ok(());
        }
        Err(WireError::fatal(PgError::new(
            SqlState::PROTOCOL_VIOLATION,
            "terminating connection because protocol synchronization was lost",
        )))
    }

    /// End-of-statement hook (module docs). Resets the shared state for the next statement.
    pub fn finish_statement(&self, ok: bool, io: &SharedIo) -> WireResult<()> {
        let send_done = {
            let mut state = self.shared.borrow_mut();
            let send_done = ok && state.started && state.direction_out && !state.finished;
            if send_done {
                state.finished = true;
            }
            send_done
        };
        if send_done {
            let mut conn = io.borrow_mut();
            conn.send(&Backend::CopyDone)?;
            conn.flush()?;
        }
        let mut state = self.shared.borrow_mut();
        state.started = false;
        state.direction_out = false;
        state.finished = false;
        Ok(())
    }
}

/// The channel handed to the session (module docs).
pub struct WireCopyChannel {
    pub(crate) io: SharedIo,
    pub(crate) shared: Rc<RefCell<CopyShared>>,
    /// The session's interrupts, looked at every `poll` while waiting for the client.
    interrupts: CancelToken,
    poll: Duration,
}

impl WireCopyChannel {
    pub fn new(io: SharedIo, interrupts: CancelToken, poll: Duration) -> (WireCopyChannel, CopyHandle) {
        let shared = Rc::new(RefCell::new(CopyShared::default()));
        let poll = poll.max(Duration::from_millis(1));
        (WireCopyChannel { io, shared: Rc::clone(&shared), interrupts, poll }, CopyHandle { shared })
    }

    /// The client's messages are out of step: `error` now, the end of the connection after it.
    fn sync_lost(&self, error: PgError) -> PgError {
        self.shared.borrow_mut().sync_lost = true;
        error
    }

    /// COPY IN: next chunk (`None` = CopyDone). Module docs.
    pub fn read_chunk(&mut self) -> Result<Option<Vec<u8>>> {
        {
            let state = self.shared.borrow();
            if state.finished {
                return Ok(None);
            }
            if !state.started {
                return Err(not_started());
            }
        }
        loop {
            let polled = self.io.borrow_mut().poll_raw(Some(self.poll));
            let polled = match polled {
                Ok(Polled::Ready(Frame { tag: F_COPY_DONE | F_COPY_FAIL | b'H' | b'S', body }))
                    if body.len() + 4 > SMALL_MESSAGE_LIMIT => return Err(self.sync_lost(client_gone())),
                Ok(polled) => polled,
                Err(WireError::Shutdown) => return Err(wire_to_pg(WireError::Shutdown)),
                // A bad length word, or the connection broke.
                Err(_) => return Err(self.sync_lost(client_gone())),
            };
            match polled {
                Polled::Ready(Frame { tag: F_COPY_DATA, body }) => return Ok(Some(body)),
                Polled::Ready(Frame { tag: F_COPY_DONE, .. }) => {
                    self.shared.borrow_mut().finished = true;
                    return Ok(None);
                }
                Polled::Ready(Frame { tag: F_COPY_FAIL, body }) => {
                    let mut reader = MsgReader::new(&body);
                    let message = reader.read_text(self.io.borrow().codec)?;
                    return Err(PgError::new(SqlState::QUERY_CANCELED, format!("COPY from stdin failed: {message}")));
                }
                Polled::Ready(Frame { tag: b'H' | b'S', .. }) => continue,
                Polled::Ready(Frame { tag, .. }) => return Err(self.sync_lost(PgError::new(
                    SqlState::PROTOCOL_VIOLATION,
                    format!("unexpected message type 0x{tag:02X} during COPY from stdin"),
                ))),
                Polled::Eof => return Err(self.sync_lost(client_gone())),
                Polled::TimedOut if self.interrupts.is_terminating() => return Err(wire_to_pg(WireError::Shutdown)),
                Polled::TimedOut => continue,
            }
        }
    }

    /// COPY OUT: send one chunk. Module docs.
    pub fn write_chunk(&mut self, data: &[u8]) -> Result<()> {
        let state = self.shared.borrow_mut();
        if state.finished {
            return Ok(());
        }
        let mut conn = self.io.borrow_mut();
        if !state.started {
            return Err(not_started());
        }
        conn.send(&Backend::CopyData(data.to_vec())).map_err(wire_to_pg)
    }
}

impl WireCopyChannel {
    /// `CopyChannel::start`: send CopyInResponse / CopyOutResponse with the real overall format and one
    /// format code per column (binary = 1 everywhere, text and CSV = 0), then flush so the client can
    /// start sending data.
    pub fn start_copy(&mut self, direction: CopyDirection, binary: bool, column_count: usize) -> Result<()> {
        let outbound = matches!(direction, CopyDirection::To);
        let response = CopyResponse {
            overall_format: u8::from(binary),
            column_formats: vec![i16::from(binary); column_count],
        };
        let message = if outbound { Backend::CopyOutResponse(response) } else { Backend::CopyInResponse(response) };
        {
            let mut state = self.shared.borrow_mut();
            state.started = true;
            state.direction_out = outbound;
            state.finished = false;
        }
        let mut conn = self.io.borrow_mut();
        conn.send(&message).map_err(wire_to_pg)?;
        conn.flush().map_err(wire_to_pg)
    }
}

impl CopyChannel for WireCopyChannel {
    fn start(&mut self, direction: CopyDirection, binary: bool, column_count: usize) -> Result<()> {
        self.start_copy(direction, binary, column_count)
    }

    fn read_chunk(&mut self) -> Result<Option<Vec<u8>>> {
        WireCopyChannel::read_chunk(self)
    }

    fn write_chunk(&mut self, data: &[u8]) -> Result<()> {
        WireCopyChannel::write_chunk(self, data)
    }

    fn notices(&mut self, queue: &mut Vec<PgError>) -> Result<()> {
        let notices = std::mem::take(queue);
        crate::result_encode::send_notices(&mut self.io.borrow_mut(), &notices).map_err(wire_to_pg)
    }
}

/// The client stopped sending in the middle of a COPY FROM STDIN.
fn client_gone() -> PgError {
    PgError::new(SqlState::CONNECTION_FAILURE, "unexpected EOF on client connection with an open transaction")
}

/// The executor sends COPY data only after `start`; reaching the channel earlier is an engine bug.
fn not_started() -> PgError {
    PgError::internal("COPY data moved before the COPY response was sent")
}

fn wire_to_pg(error: WireError) -> PgError {
    match error {
        WireError::Pg(e) => e,
        WireError::Io(e) => PgError::io("COPY protocol I/O", &e),
        WireError::Closed => PgError::new(SqlState::CONNECTION_FAILURE, "connection closed by peer"),
        WireError::Shutdown => PgError::new(SqlState::ADMIN_SHUTDOWN, "terminating connection due to administrator command").with_severity(Severity::Fatal),
    }
}

/// Create the channel, install it into `session` and return the handle the wire loop keeps in
/// `SessionCtx::copy`. Module docs.
pub fn install(session: &mut Session, io: &SharedIo, poll: Duration) -> CopyHandle {
    let (channel, handle) = WireCopyChannel::new(io.clone(), session.cancel_token(), poll);
    session.set_copy_channel(Some(Box::new(channel)));
    handle
}
