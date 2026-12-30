//! Typed, transcript-aware connection I/O (lease WIR-06): the object every protocol handler
//! receives. Wraps a [`FrameReader`] and a [`FrameWriter`] over two clones of one socket.
//!
//! ## Responsibilities
//! * `send(&Backend)`: transcript record (S2C) + `FrameWriter::push`.
//! * `flush()`: write buffered output.
//! * `poll(timeout)` / `recv()`: read one frame, record it (C2S), decode with
//!   `frontend::decode_frontend`. **Before blocking on a read, any pending output is flushed**
//!   (the classic hang otherwise). A decode error is returned as `WireError::Pg` with the original
//!   `08P01` error (non-fatal: the frame boundary is intact, so the caller reports it and continues).
//! * startup-phase helpers: `poll_startup` (record the raw packet), `write_ssl_answer(b'N')`
//!   (single byte, flushed immediately, recorded as `SSLResponse`).
//! * `shutdown()`: best-effort flush then `shutdown(Both)` on the socket.
//!
//! The transcript `seq` counter is per connection and shared by both directions; `elapsed_us` is
//! measured from `ConnIo::new`.
use std::time::{Duration, Instant};

use pgarbor::{ColumnInfo, FormatCode};
use pgarbor_common::{PgError, SqlState};
use pgarbor_types::text::encoding::TextCodec;

use crate::backend::{encode_backend, format_for_column, Backend};
use crate::buf::MsgWriter;
use crate::config::ServerConfig;
use crate::consts::{B_COMMAND_COMPLETE, B_READY_FOR_QUERY, B_ROW_DESCRIPTION, CANCEL_REQUEST_CODE, GSSENC_REQUEST_CODE, MAX_STARTUP_PACKET_LEN, SSL_REQUEST_CODE};
use crate::error::{WireError, WireResult};
use crate::framing::{Frame, FrameReader, FrameWriter, Polled};
use crate::frontend::Frontend;
use crate::transcript::{TranscriptDirection, TranscriptEntry, TranscriptHandle};
use crate::transport::{PeerInfo, Stream};

/// Connection I/O (module docs).
pub struct ConnIo {
    pub(crate) reader: FrameReader,
    pub(crate) writer: FrameWriter,
    pub(crate) peer: PeerInfo,
    pub(crate) local: Option<std::net::SocketAddr>,
    pub(crate) conn_id: u64,
    pub(crate) seq: u64,
    pub(crate) started: Instant,
    pub(crate) transcript: Option<TranscriptHandle>,
    /// Between the client's encoding and the database's; the session loop keeps it current.
    pub(crate) codec: TextCodec,
    /// The last message read belongs to the extended protocol.
    pub(crate) extended: bool,
    /// Reusable encode buffer so a response batch avoids per-message heap allocations.
    scratch: Vec<u8>,
}

impl ConnIo {
    /// Wrap `stream`: `try_clone` for the writer half, apply `tcp_nodelay`, capture the peer.
    /// `cfg.max_frame_bytes` bounds frames, `cfg.transcript` enables recording.
    pub fn new(stream: Stream, conn_id: u64, cfg: &ServerConfig) -> WireResult<ConnIo> {
        let peer = stream.peer_info();
        let local = stream.local_addr();
        stream.set_nodelay(cfg.tcp_nodelay)?;
        let writer_stream = stream.try_clone()?;
        Ok(ConnIo {
            reader: FrameReader::new(stream, cfg.max_frame_bytes),
            writer: FrameWriter::new(writer_stream),
            peer,
            local,
            conn_id,
            seq: 0,
            started: Instant::now(),
            transcript: cfg.transcript.clone(),
            codec: TextCodec::default(),
            extended: false,
            scratch: Vec::with_capacity(1024),
        })
    }

    pub fn peer(&self) -> &PeerInfo {
        &self.peer
    }

    pub fn local_addr(&self) -> Option<std::net::SocketAddr> {
        self.local
    }

    pub fn conn_id(&self) -> u64 {
        self.conn_id
    }

    /// Queue a backend message (module docs). Encodes with `backend::encode_backend` into the
    /// reusable scratch buffer so a response batch avoids per-message allocations and flushes once
    /// at `ReadyForQuery` (or past `AUTO_FLUSH_BYTES` for large streams).
    pub fn send(&mut self, msg: &Backend) -> WireResult<()> {
        self.scratch.clear();
        encode_backend(msg, self.codec, &mut self.scratch)?;
        self.push_scratch(msg.tag(), msg.name())
    }

    /// Encode and queue a `RowDescription` directly into the reusable scratch buffer without
    /// allocating `Vec<RowField>` or cloning column names.
    pub fn send_row_description(&mut self, columns: &[ColumnInfo], formats: &[FormatCode]) -> WireResult<()> {
        if columns.len() > i16::MAX as usize {
            return Err(WireError::Pg(PgError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, "too many columns")));
        }
        self.scratch.clear();
        let mut w = MsgWriter::begin(&mut self.scratch, B_ROW_DESCRIPTION);
        w.put_i16(columns.len() as i16);
        for (i, c) in columns.iter().enumerate() {
            w.put_text(self.codec, &c.name)?;
            w.put_u32(c.table_oid);
            w.put_i16(c.column_attnum);
            w.put_u32(c.type_oid);
            w.put_i16(c.type_len);
            w.put_i32(c.type_mod);
            w.put_i16(format_for_column(formats, i).as_i16());
        }
        w.finish()?;
        self.push_scratch(B_ROW_DESCRIPTION, "RowDescription")
    }

    /// Encode and queue a `CommandComplete` directly into the reusable scratch buffer without
    /// cloning `tag`.
    pub fn send_command_complete(&mut self, tag: &str) -> WireResult<()> {
        self.scratch.clear();
        let mut w = MsgWriter::begin(&mut self.scratch, B_COMMAND_COMPLETE);
        w.put_text(self.codec, tag)?;
        w.finish()?;
        self.push_scratch(B_COMMAND_COMPLETE, "CommandComplete")
    }

    /// Encode and queue a `ReadyForQuery` directly into the reusable scratch buffer.
    pub fn send_ready(&mut self, status: pgarbor::TxnStatus) -> WireResult<()> {
        self.scratch.clear();
        let mut w = MsgWriter::begin(&mut self.scratch, B_READY_FOR_QUERY);
        w.put_u8(status.byte());
        w.finish()?;
        self.push_scratch(B_READY_FOR_QUERY, "ReadyForQuery")
    }

    fn push_scratch(&mut self, tag: u8, name: &str) -> WireResult<()> {
        if let Some(t) = &self.transcript {
            let entry = TranscriptEntry {
                conn_id: self.conn_id,
                seq: self.seq,
                direction: TranscriptDirection::ServerToClient,
                tag: Some(tag),
                name: name.to_string(),
                body: self.scratch.get(5..).unwrap_or_default().to_vec(),
                elapsed_us: self.started.elapsed().as_micros() as u64,
            };
            t.0.record(entry);
        }
        self.seq += 1;
        self.writer.push_raw(&self.scratch);
        if self.writer.pending() > crate::framing::AUTO_FLUSH_BYTES {
            self.writer.flush()?;
        }
        Ok(())
    }

    /// Flush buffered output.
    pub fn flush(&mut self) -> WireResult<()> {
        self.writer.flush()
    }

    /// Send + flush (used for auth requests and fatal errors).
    pub fn send_flush(&mut self, msg: &Backend) -> WireResult<()> {
        self.send(msg)?;
        self.flush()
    }

    /// Wait up to `timeout` for one decoded frontend message (module docs). `Eof` = clean close.
    pub fn poll(&mut self, timeout: Option<Duration>) -> WireResult<Polled<Frontend>> {
        match self.poll_raw_inner(timeout, None, false)? {
            Polled::Ready(frame) => match crate::frontend::decode_frontend(frame.tag, &frame.body, self.codec) {
                Ok(frontend) => {
                    self.record(TranscriptDirection::ClientToServer, Some(frame.tag), frontend.name(), &frame.body);
                    Ok(Polled::Ready(frontend))
                }
                Err(err) => {
                    self.record(TranscriptDirection::ClientToServer, Some(frame.tag), "Invalid", &frame.body);
                    Err(WireError::Pg(err))
                }
            },
            Polled::TimedOut => Ok(Polled::TimedOut),
            Polled::Eof => Ok(Polled::Eof),
        }
    }

    /// Blocking receive; EOF -> `WireError::Closed`.
    pub fn recv(&mut self) -> WireResult<Frontend> {
        match self.poll(None)? {
            Polled::Ready(m) => Ok(m),
            Polled::Eof => Err(WireError::Closed),
            Polled::TimedOut => Err(WireError::Io(std::io::Error::new(std::io::ErrorKind::TimedOut, "timed out"))),
        }
    }

    /// Next RAW frame without decoding (authentication reads `p` messages by context, COPY mode
    /// needs the tag to produce PG's `unexpected message type` error). Records it like `poll`.
    pub fn poll_raw(&mut self, timeout: Option<Duration>) -> WireResult<Polled<Frame>> {
        self.poll_raw_inner(timeout, None, true)
    }

    /// Next RAW frame bounded by an absolute `deadline` (prevents slowloris byte-trickle resets).
    pub fn poll_raw_deadline(&mut self, deadline: Instant) -> WireResult<Polled<Frame>> {
        self.poll_raw_inner(None, Some(deadline), true)
    }

    fn poll_raw_inner(
        &mut self,
        timeout: Option<Duration>,
        deadline: Option<Instant>,
        record_now: bool,
    ) -> WireResult<Polled<Frame>> {
        // PG `pq_getbyte`: flush pending output only when about to block on the socket.
        if self.writer.pending() > 0 && !self.reader.has_buffered_data() {
            self.writer.flush()?;
        }
        let polled = match deadline {
            Some(dl) => self.reader.poll_frame_deadline(dl)?,
            None => self.reader.poll_frame(timeout)?,
        };
        match polled {
            Polled::Ready(frame) => {
                // `b'S'` (Sync) is intentionally excluded so a malformed Sync frame (when not
                // already skipping until Sync) routes through `finish_command_cycle` and emits
                // `ReadyForQuery` rather than entering `skipping_until_sync` indefinitely.
                self.extended = matches!(frame.tag, b'P' | b'B' | b'D' | b'E' | b'C' | b'H');
                if record_now {
                    let name = crate::frontend::tag_name(frame.tag);
                    self.record(TranscriptDirection::ClientToServer, Some(frame.tag), name, &frame.body);
                }
                Ok(Polled::Ready(frame))
            }
            Polled::TimedOut => Ok(Polled::TimedOut),
            Polled::Eof => Ok(Polled::Eof),
        }
    }

    /// Read the untagged first packet (`FrameReader::poll_startup`) and record it (`tag = None`,
    /// body = the bytes after the length field). The recorded name is derived from the leading
    /// Int32 code: `"SSLRequest"`, `"GSSENCRequest"`, `"CancelRequest"`, otherwise `"StartupMessage"`.
    pub fn poll_startup(&mut self, timeout: Option<Duration>) -> WireResult<Polled<Vec<u8>>> {
        if self.writer.pending() > 0 {
            self.writer.flush()?;
        }
        match self.reader.poll_startup(timeout, MAX_STARTUP_PACKET_LEN)? {
            Polled::Ready(packet) => {
                let name = startup_name(&packet);
                self.record(TranscriptDirection::ClientToServer, None, name, &packet);
                Ok(Polled::Ready(packet))
            }
            Polled::TimedOut => Ok(Polled::TimedOut),
            Polled::Eof => Ok(Polled::Eof),
        }
    }

    /// Read the untagged first packet bounded by an absolute `deadline`.
    pub fn poll_startup_deadline(&mut self, deadline: Instant) -> WireResult<Polled<Vec<u8>>> {
        if self.writer.pending() > 0 {
            self.writer.flush()?;
        }
        match self.reader.poll_startup_deadline(deadline, MAX_STARTUP_PACKET_LEN)? {
            Polled::Ready(packet) => {
                let name = startup_name(&packet);
                self.record(TranscriptDirection::ClientToServer, None, name, &packet);
                Ok(Polled::Ready(packet))
            }
            Polled::TimedOut => Ok(Polled::TimedOut),
            Polled::Eof => Ok(Polled::Eof),
        }
    }

    /// Answer an SSLRequest / GSSENCRequest: write the single byte (`b'N'`) immediately, flushed,
    /// recorded as `SSLResponse`.
    pub fn write_ssl_answer(&mut self, answer: u8) -> WireResult<()> {
        self.writer.push_raw(&[answer]);
        self.writer.flush()?;
        self.record(TranscriptDirection::ServerToClient, None, "SSLResponse", &[answer]);
        Ok(())
    }

    /// True when the reader holds unconsumed bytes (pipelining).
    pub fn has_buffered_input(&self) -> bool {
        self.reader.has_buffered_data()
    }

    /// True when no unread bytes are buffered and the underlying peer socket has disconnected.
    ///
    /// Only call this on blocking session sockets.
    pub fn check_peer_disconnected(&self) -> bool {
        !self.reader.has_buffered_data() && self.reader.stream().is_peer_disconnected()
    }

    /// Bytes waiting to be flushed.
    pub fn pending_output(&self) -> usize {
        self.writer.pending()
    }

    /// Best-effort flush, then close both directions.
    pub fn shutdown(&mut self) {
        let _ = self.writer.flush();
        if let Stream::Tls { state, .. } = self.writer.stream() {
            if let Ok(mut session) = state.lock() {
                session.send_close_notify();
            }
            let _ = self.writer.flush();
        }
        let _ = self.writer.stream().shutdown_both();
    }

    /// Record one entry (shared by the methods above).
    pub(crate) fn record(&mut self, dir: TranscriptDirection, tag: Option<u8>, name: &str, body: &[u8]) {
        if let Some(t) = &self.transcript {
            let entry = TranscriptEntry {
                conn_id: self.conn_id,
                seq: self.seq,
                direction: dir,
                tag,
                name: name.to_string(),
                body: body.to_vec(),
                elapsed_us: self.started.elapsed().as_micros() as u64,
            };
            t.0.record(entry);
        }
        self.seq += 1;
    }
}

fn startup_name(packet: &[u8]) -> &'static str {
    match packet.get(..4).and_then(|b| <[u8; 4]>::try_from(b).ok()).map(u32::from_be_bytes) {
        Some(SSL_REQUEST_CODE) => "SSLRequest",
        Some(GSSENC_REQUEST_CODE) => "GSSENCRequest",
        Some(CANCEL_REQUEST_CODE) => "CancelRequest",
        _ => "StartupMessage",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_packet_names_use_request_codes() {
        assert_eq!(startup_name(&SSL_REQUEST_CODE.to_be_bytes()), "SSLRequest");
        assert_eq!(startup_name(&GSSENC_REQUEST_CODE.to_be_bytes()), "GSSENCRequest");
        assert_eq!(startup_name(&CANCEL_REQUEST_CODE.to_be_bytes()), "CancelRequest");
        assert_eq!(startup_name(&[0, 3, 0, 0]), "StartupMessage");
        assert_eq!(startup_name(&[1, 2]), "StartupMessage");
    }

    #[test]
    fn direct_encoders_match_encode_backend_bytes() {
        use std::io::Read;
        use std::net::{TcpListener, TcpStream};
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let mut client = TcpStream::connect(addr).expect("connect");
        client.set_read_timeout(Some(Duration::from_secs(1))).expect("timeout");
        let (server, _) = listener.accept().expect("accept");
        let cfg = ServerConfig::loopback("main");
        let mut io = ConnIo::new(Stream::Tcp(server), 1, &cfg).expect("conn_io");
        let cols = vec![ColumnInfo {
            name: "id\0col".to_string(),
            type_oid: 23,
            type_mod: -1,
            type_len: 4,
            table_oid: 16384,
            column_attnum: 1,
            record_shape: -1,
        }];
        let mut expected = Vec::new();
        encode_backend(
            &Backend::RowDescription(crate::result_encode::row_fields(&cols, &[FormatCode::Binary])),
            io.codec,
            &mut expected,
        )
        .expect("enc rowdesc");
        encode_backend(&Backend::CommandComplete { tag: "SELECT 1".to_string() }, io.codec, &mut expected)
            .expect("enc cc");
        encode_backend(&Backend::ready(pgarbor::TxnStatus::Idle), io.codec, &mut expected).expect("enc ready");

        io.send_row_description(&cols, &[FormatCode::Binary]).expect("send rowdesc");
        io.send_command_complete("SELECT 1").expect("send cc");
        io.send_ready(pgarbor::TxnStatus::Idle).expect("send ready");
        io.flush().expect("flush");
        drop(io);

        let mut actual = Vec::new();
        client.read_to_end(&mut actual).expect("read");
        assert_eq!(actual, expected);
    }
}
