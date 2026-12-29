//! Message framing over a [`Stream`] (lease WIR-05): a resumable frame reader and a buffered writer.
//!
//! ## Why a custom reader
//! Connection threads must wake periodically while idle (server shutdown, NOTIFY delivery, idle
//! timeouts) but a read timeout in the middle of a message would lose the bytes already consumed
//! with `read_exact`. [`FrameReader`] therefore owns an accumulation buffer: `poll_frame` reads
//! whatever is available (honoring the socket read timeout) and returns a frame only when a COMPLETE
//! one is buffered; partial data stays buffered across timeouts.
//!
//! ## Frame format
//! Regular message: `tag: u8`, `len: Int32` (includes the 4 length bytes, excludes the tag), body of
//! `len - 4` bytes. Startup-phase packet: `len: Int32` (includes itself), body of `len - 4` bytes, no tag.
//!
//! ## Errors
//! * EOF before the first byte of a frame: [`Polled::Eof`] (clean close). EOF in the middle of a
//!   frame: `WireError::Io(UnexpectedEof)`.
//! * `len < 4`: FATAL `08P01` `invalid message length`.
//! * `len - 4 > max_body`: FATAL `08P01` `invalid message length` (the body is NOT read or
//!   allocated; the connection is closed).
//! * Startup packet: `len` outside `8..=max_startup` -> FATAL `08P01` `invalid length of startup packet`.
//! * `ErrorKind::WouldBlock` / `TimedOut` from the socket = timeout (not an error); `Interrupted` is
//!   retried.
//!
//! ## Writer
//! [`FrameWriter`] appends encoded messages to an in-memory buffer; `flush` writes it all
//! (`write_all`). It auto-flushes when the buffer exceeds [`AUTO_FLUSH_BYTES`] so a huge result set
//! streams instead of accumulating. Write errors (`BrokenPipe`, `ConnectionReset`) are returned as
//! `WireError::Io`.
use std::io::{Read, Write};
use std::time::{Duration, Instant};

use pgarbor::CancelToken;
use pgarbor_common::{PgError, SqlState};

use crate::backend::Backend;
use crate::error::{WireError, WireResult};
use crate::transport::Stream;

/// Flush the output buffer once it holds this many bytes.
pub const AUTO_FLUSH_BYTES: usize = 64 * 1024;

/// One tagged frontend frame.
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub tag: u8,
    /// Bytes after the length field.
    pub body: Vec<u8>,
}

/// Outcome of a timed read.
// CONTRACT
#[derive(Debug, PartialEq, Eq)]
pub enum Polled<T> {
    Ready(T),
    /// No complete frame arrived within the timeout; partial bytes stay buffered.
    TimedOut,
    /// Peer closed the connection at a frame boundary.
    Eof,
}

/// Resumable frame reader (module docs).
#[derive(Debug)]
pub struct FrameReader {
    stream: Stream,
    buf: Vec<u8>,
    /// Start of unconsumed data in `buf`.
    pos: usize,
    /// End of valid data in `buf` (`buf.len()` stays >= 8192 after first read to avoid zero-init and copies).
    end: usize,
    max_body: usize,
    /// Last timeout successfully applied via `stream.set_read_timeout`.
    last_timeout: Option<Option<Duration>>,
}

/// Outcome of reading another chunk directly into `FrameReader::buf`.
enum ReadChunk {
    Data,
    TimedOut,
    Eof,
}

const READ_CHUNK_BYTES: usize = 8192;
const MIN_READ_SPARE_BYTES: usize = 4096;
const MAX_IDLE_BUF_BYTES: usize = 1024 * 1024;

impl FrameReader {
    /// `max_body` bounds one message body (`ServerConfig::max_frame_bytes`).
    pub fn new(stream: Stream, max_body: usize) -> FrameReader {
        FrameReader {
            stream,
            buf: Vec::new(),
            pos: 0,
            end: 0,
            max_body,
            last_timeout: None,
        }
    }

    /// True when unconsumed bytes are buffered (a pipelined client sent more than one message).
    pub fn has_buffered_data(&self) -> bool {
        self.pos < self.end
    }

    fn compact(&mut self) {
        if self.pos == self.end {
            self.pos = 0;
            self.end = 0;
            if self.buf.len() > MAX_IDLE_BUF_BYTES {
                self.buf.truncate(READ_CHUNK_BYTES);
                self.buf.shrink_to(READ_CHUNK_BYTES);
            }
        } else if self.pos > self.end / 2 {
            self.buf.copy_within(self.pos..self.end, 0);
            self.end -= self.pos;
            self.pos = 0;
        }
    }

    fn set_read_timeout_cached(&mut self, timeout: Option<Duration>) -> WireResult<()> {
        if self.last_timeout != Some(timeout) {
            self.stream.set_read_timeout(timeout)?;
            self.last_timeout = Some(timeout);
        }
        Ok(())
    }

    /// Prepend already-read bytes ahead of future socket reads (used when optional TLS
    /// negotiation consumed a partial header that turned out to be plaintext).
    pub fn prepend(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let available = self.end.saturating_sub(self.pos);
        let needed = bytes.len().saturating_add(available);
        if self.buf.len() < needed {
            self.buf.resize(needed.max(READ_CHUNK_BYTES), 0);
        }
        if available > 0 {
            self.buf.copy_within(self.pos..self.end, bytes.len());
        }
        self.buf[..bytes.len()].copy_from_slice(bytes);
        self.pos = 0;
        self.end = needed;
    }

    fn read_more(
        &mut self,
        timeout: Option<Duration>,
        deadline: Option<Instant>,
        eof_message: &'static str,
        max_buf: usize,
        too_large_message: &'static str,
    ) -> WireResult<ReadChunk> {
        self.compact();
        if self.end >= max_buf {
            return Err(WireError::fatal(PgError::new(SqlState::PROTOCOL_VIOLATION, too_large_message)));
        }
        if self.buf.len().saturating_sub(self.end) < MIN_READ_SPARE_BYTES && self.buf.len() < max_buf {
            let next_len = if self.buf.is_empty() {
                READ_CHUNK_BYTES.min(max_buf.max(1))
            } else {
                self.buf
                    .len()
                    .saturating_mul(2)
                    .max(self.end.saturating_add(READ_CHUNK_BYTES))
                    .min(max_buf)
            };
            if next_len > self.buf.len() {
                self.buf.resize(next_len, 0);
            }
        }
        if self.end >= self.buf.len() {
            return Err(WireError::fatal(PgError::new(SqlState::PROTOCOL_VIOLATION, too_large_message)));
        }
        loop {
            let effective_timeout = match (timeout, deadline) {
                (_, Some(dl)) => {
                    let rem = dl.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        return Ok(ReadChunk::TimedOut);
                    }
                    Some(timeout.map_or(rem, |t| t.min(rem)))
                }
                (Some(t), None) => {
                    if t.is_zero() {
                        return Ok(ReadChunk::TimedOut);
                    }
                    Some(t)
                }
                (None, None) => None,
            };
            self.set_read_timeout_cached(effective_timeout)?;
            match self.stream.read(&mut self.buf[self.end..]) {
                Ok(0) => {
                    if self.pos == self.end {
                        return Ok(ReadChunk::Eof);
                    }
                    return Err(WireError::Io(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        eof_message,
                    )));
                }
                Ok(n) => {
                    self.end += n;
                    return Ok(ReadChunk::Data);
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock || e.kind() == std::io::ErrorKind::TimedOut => {
                    return Ok(ReadChunk::TimedOut);
                }
                Err(e) => return Err(WireError::Io(e)),
            }
        }
    }

    /// Wait up to `timeout` (`None` = forever) for one complete tagged frame.
    ///
    /// Algorithm: loop { if `buf[pos..end]` holds a full frame (>= 5 bytes and `5 + len - 4` total),
    /// validate the length (module docs), copy the body out, advance `pos`, compact the buffer
    /// when `pos` passes half of `end`, and return it; otherwise apply `set_read_timeout(timeout)`
    /// if changed and `read` directly into `buf[end..]`. A read of 0 bytes is EOF: `Eof` if nothing
    /// is buffered else `Io(UnexpectedEof)`. A timeout error returns `TimedOut`.}
    /// The timeout applies per `read` call, which is sufficient for idle polling.
    pub fn poll_frame(&mut self, timeout: Option<Duration>) -> WireResult<Polled<Frame>> {
        self.poll_frame_inner(timeout, None)
    }

    /// Wait until absolute `deadline` for one complete tagged frame so trickling bytes
    /// cannot reset the socket timeout indefinitely.
    pub fn poll_frame_deadline(&mut self, deadline: Instant) -> WireResult<Polled<Frame>> {
        self.poll_frame_inner(None, Some(deadline))
    }

    fn poll_frame_inner(&mut self, timeout: Option<Duration>, deadline: Option<Instant>) -> WireResult<Polled<Frame>> {
        loop {
            let available = self.end.saturating_sub(self.pos);
            if available >= 5 {
                let start = self.pos;
                let len = u32::from_be_bytes([
                    self.buf[start + 1], self.buf[start + 2], self.buf[start + 3], self.buf[start + 4],
                ]);
                if len < 4 || (len - 4) as u64 > self.max_body as u64 {
                    return Err(WireError::fatal(PgError::new(SqlState::PROTOCOL_VIOLATION, "invalid message length")));
                }
                let body_len = (len - 4) as usize;
                let total = 5usize.checked_add(body_len).ok_or_else(|| {
                    WireError::fatal(PgError::new(SqlState::PROTOCOL_VIOLATION, "invalid message length"))
                })?;
                if available >= total {
                    let tag = self.buf[start];
                    let body = self.buf[start + 5..start + total].to_vec();
                    self.pos += total;
                    self.compact();
                    return Ok(Polled::Ready(Frame { tag, body }));
                }
            }
            let max_buf = self.max_body.saturating_add(5);
            match self.read_more(timeout, deadline, "unexpected EOF while reading message", max_buf, "invalid message length")? {
                ReadChunk::Data => {}
                ReadChunk::TimedOut => return Ok(Polled::TimedOut),
                ReadChunk::Eof => return Ok(Polled::Eof),
            }
        }
    }

    /// Like [`FrameReader::poll_frame`] for the untagged first packet; returns the bytes after the
    /// length field. `max_len` is `MAX_STARTUP_PACKET_LEN`.
    pub fn poll_startup(&mut self, timeout: Option<Duration>, max_len: usize) -> WireResult<Polled<Vec<u8>>> {
        let deadline = timeout.and_then(|t| Instant::now().checked_add(t));
        self.poll_startup_inner(timeout, deadline, max_len)
    }

    /// Like [`FrameReader::poll_startup`], bounded by an absolute `deadline`.
    pub fn poll_startup_deadline(&mut self, deadline: Instant, max_len: usize) -> WireResult<Polled<Vec<u8>>> {
        self.poll_startup_inner(None, Some(deadline), max_len)
    }

    fn poll_startup_inner(&mut self, timeout: Option<Duration>, deadline: Option<Instant>, max_len: usize) -> WireResult<Polled<Vec<u8>>> {
        loop {
            let available = self.end.saturating_sub(self.pos);
            if available >= 4 {
                let start = self.pos;
                let len = u32::from_be_bytes([
                    self.buf[start], self.buf[start + 1], self.buf[start + 2], self.buf[start + 3],
                ]);
                if len < 8 || len as u64 > max_len as u64 {
                    return Err(WireError::fatal(PgError::new(SqlState::PROTOCOL_VIOLATION, "invalid length of startup packet")));
                }
                let total = len as usize;
                if available >= total {
                    let body = self.buf[start + 4..start + total].to_vec();
                    self.pos += total;
                    self.compact();
                    return Ok(Polled::Ready(body));
                }
            }
            match self.read_more(timeout, deadline, "unexpected EOF while reading startup packet", max_len, "invalid length of startup packet")? {
                ReadChunk::Data => {}
                ReadChunk::TimedOut => return Ok(Polled::TimedOut),
                ReadChunk::Eof => return Ok(Polled::Eof),
            }
        }
    }

    /// Blocking convenience: `poll_frame(None)`; `Eof` becomes `WireError::Closed`.
    pub fn read_frame(&mut self) -> WireResult<Frame> {
        match self.poll_frame(None)? {
            Polled::Ready(f) => Ok(f),
            Polled::Eof => Err(WireError::Closed),
            Polled::TimedOut => Err(WireError::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "unexpected timeout while reading a frame",
            ))),
        }
    }

    /// The underlying stream (for `set_read_timeout` / shutdown).
    pub fn stream(&self) -> &Stream {
        &self.stream
    }
}

/// Buffered writer (module docs).
pub struct FrameWriter {
    stream: Stream,
    buf: Vec<u8>,
    /// The backend whose termination ends a write that waits for the client.
    session: Option<CancelToken>,
}

/// How often a write that waits for the client looks for a termination request.
const WRITE_POLL: Duration = Duration::from_millis(100);

impl std::fmt::Debug for FrameWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FrameWriter").field("stream", &self.stream).field("pending", &self.buf.len()).finish_non_exhaustive()
    }
}

impl FrameWriter {
    pub fn new(stream: Stream) -> FrameWriter {
        FrameWriter { stream, buf: Vec::with_capacity(8192), session: None }
    }

    /// From now on a write blocked by a client that does not read ends when `session` is asked to
    /// terminate (PostgreSQL's `ProcessClientWriteInterrupt`). A cancel waits for the client, as there.
    pub fn end_on_terminate(&mut self, session: CancelToken) -> std::io::Result<()> {
        self.stream.set_write_timeout(Some(WRITE_POLL))?;
        self.session = Some(session);
        Ok(())
    }

    /// Bytes buffered and not yet written.
    pub fn pending(&self) -> usize {
        self.buf.len()
    }

    /// Encode `msg` (`backend::encode_backend`) into the buffer; auto-flush past [`AUTO_FLUSH_BYTES`].
    /// Encoding errors (`54000`) are returned as `WireError::Pg` and leave the buffer unchanged.
    pub fn push(&mut self, msg: &Backend) -> WireResult<()> {
        let mut encoded = Vec::new();
        crate::backend::encode_backend(msg, Default::default(), &mut encoded)?;
        self.buf.extend_from_slice(&encoded);
        if self.buf.len() > AUTO_FLUSH_BYTES {
            self.flush()?;
        }
        Ok(())
    }

    /// Append raw bytes (already framed).
    pub fn push_raw(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// Write the whole buffer to the socket and flush it; clears the buffer even on error (the
    /// connection is dead then).
    pub fn flush(&mut self) -> WireResult<()> {
        let result = self.write_buffered().and_then(|()| self.stream.flush());
        self.buf.clear();
        result.map_err(WireError::Io)
    }

    fn write_buffered(&mut self) -> std::io::Result<()> {
        use std::io::ErrorKind;
        let mut rest = self.buf.as_slice();
        while !rest.is_empty() {
            match self.stream.write(rest) {
                Ok(0) => return Err(ErrorKind::WriteZero.into()),
                Ok(n) => rest = rest.get(n..).unwrap_or_default(),
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    let Some(session) = &self.session else { return Err(e) };
                    if session.is_terminating() {
                        // Part of a message may have left: nothing more can be said on this socket.
                        let _ = self.stream.shutdown_both();
                        return Err(ErrorKind::BrokenPipe.into());
                    }
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    pub fn stream(&self) -> &Stream {
        &self.stream
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{TcpListener, TcpStream};
    use std::thread;

    fn connected() -> (Stream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test listener");
        let addr = listener.local_addr().expect("listener address");
        let client = TcpStream::connect(addr).expect("connect test client");
        let (server, _) = listener.accept().expect("accept test client");
        (Stream::Tcp(server), client)
    }

    #[test]
    fn partial_frame_survives_timeout() {
        let (stream, mut peer) = connected();
        let mut reader = FrameReader::new(stream, 1024);
        peer.write_all(b"Q\0\0").expect("write partial header");
        assert_eq!(reader.poll_frame(Some(Duration::from_millis(20))).expect("poll"), Polled::TimedOut);
        peer.write_all(b"\0\x06a\0").expect("write remainder");
        assert_eq!(reader.poll_frame(Some(Duration::from_secs(1))).expect("poll complete"), Polled::Ready(Frame { tag: b'Q', body: b"a\0".to_vec() }));
    }

    #[test]
    fn pipelined_frames_are_returned_one_at_a_time() {
        let (stream, mut peer) = connected();
        let mut reader = FrameReader::new(stream, 1024);
        peer.write_all(b"Q\0\0\0\x05aZ\0\0\0\x05b").expect("write frames");
        assert_eq!(reader.poll_frame(Some(Duration::from_secs(1))).expect("first"), Polled::Ready(Frame { tag: b'Q', body: b"a".to_vec() }));
        assert_eq!(reader.poll_frame(Some(Duration::from_secs(1))).expect("second"), Polled::Ready(Frame { tag: b'Z', body: b"b".to_vec() }));
    }

    #[test]
    fn invalid_length_is_fatal_before_body_read() {
        let (stream, mut peer) = connected();
        let mut reader = FrameReader::new(stream, 16);
        peer.write_all(b"Q\0\0\0\x03").expect("write invalid header");
        match reader.poll_frame(Some(Duration::from_secs(1))) {
            Err(WireError::Pg(e)) => {
                assert_eq!(e.sqlstate.code(), "08P01");
                assert_eq!(e.message, "invalid message length");
                assert_eq!(e.severity, pgarbor_common::Severity::Fatal);
            }
            _ => panic!("expected fatal protocol error"),
        }
    }

    #[test]
    fn oversized_length_is_rejected_from_header() {
        let (stream, mut peer) = connected();
        let mut reader = FrameReader::new(stream, 16);
        peer.write_all(b"Q\0\0\0\x15").expect("write oversized header");
        match reader.poll_frame(Some(Duration::from_secs(1))) {
            Err(WireError::Pg(e)) => {
                assert_eq!(e.sqlstate.code(), "08P01");
                assert_eq!(e.message, "invalid message length");
            }
            _ => panic!("expected protocol error"),
        }
    }

    #[test]
    fn startup_packet_is_bounded_and_returns_body() {
        let (stream, mut peer) = connected();
        let mut reader = FrameReader::new(stream, 1024);
        peer.write_all(b"\0\0\0\x08\x04\xd2\x16\x2f").expect("write startup packet");
        assert_eq!(reader.poll_startup(Some(Duration::from_secs(1)), 64).expect("startup"), Polled::Ready(vec![4, 210, 22, 47]));

        let (stream, mut peer) = connected();
        let mut reader = FrameReader::new(stream, 1024);
        peer.write_all(b"\0\0\0\x40").expect("write oversized startup header");
        match reader.poll_startup(Some(Duration::from_secs(1)), 32) {
            Err(WireError::Pg(e)) => {
                assert_eq!(e.sqlstate.code(), "08P01");
                assert_eq!(e.message, "invalid length of startup packet");
            }
            _ => panic!("expected startup protocol error"),
        }
    }

    #[test]
    fn eof_mid_frame_is_io_error_and_boundary_eof_is_clean() {
        let (stream, peer) = connected();
        let mut reader = FrameReader::new(stream, 1024);
        drop(peer);
        assert!(matches!(reader.poll_frame(None), Ok(Polled::Eof)));

        let (stream, mut peer) = connected();
        let mut reader = FrameReader::new(stream, 1024);
        peer.write_all(b"Q\0\0").expect("write partial frame");
        peer.shutdown(std::net::Shutdown::Write).expect("close write side");
        assert!(matches!(reader.poll_frame(None), Err(WireError::Io(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof));
    }

    #[test]
    fn writer_push_auto_flushes_large_messages() {
        let (stream, mut peer) = connected();
        peer.set_read_timeout(Some(Duration::from_secs(1))).expect("set test read timeout");
        let drain = thread::spawn(move || {
            let mut bytes = Vec::new();
            peer.read_to_end(&mut bytes).expect("read writer output");
            bytes
        });
        let mut writer = FrameWriter::new(stream);
        let msg = Backend::CopyData(vec![b'x'; AUTO_FLUSH_BYTES]);
        writer.push(&msg).expect("push large message");
        assert_eq!(writer.pending(), 0);
        writer.stream.shutdown_both().expect("close test stream");
        let received = drain.join().expect("join reader");
        assert!(received.len() > AUTO_FLUSH_BYTES);
    }

    #[test]
    fn timeout_is_cached_and_updated_on_change() {
        let (stream, mut peer) = connected();
        let mut reader = FrameReader::new(stream, 1024);
        assert_eq!(reader.last_timeout, None);

        let short = Some(Duration::from_millis(20));
        assert_eq!(reader.poll_frame(short).expect("first poll"), Polled::TimedOut);
        assert_eq!(reader.last_timeout, Some(short));
        assert_eq!(reader.poll_frame(short).expect("second poll"), Polled::TimedOut);
        assert_eq!(reader.last_timeout, Some(short));

        let long = Some(Duration::from_secs(1));
        peer.write_all(b"Q\0\0\0\x06a\0").expect("write frame");
        assert_eq!(
            reader.poll_frame(long).expect("poll ready"),
            Polled::Ready(Frame { tag: b'Q', body: b"a\0".to_vec() })
        );
        assert_eq!(reader.last_timeout, Some(long));
        assert!(!reader.has_buffered_data());

        peer.write_all(b"Z\0\0\0\x04").expect("write empty frame");
        assert_eq!(reader.read_frame().expect("read frame"), Frame { tag: b'Z', body: Vec::new() });
        assert_eq!(reader.last_timeout, Some(None));
    }

    #[test]
    fn large_multi_chunk_frame_and_compaction() {
        let (stream, mut peer) = connected();
        let mut reader = FrameReader::new(stream, 64 * 1024);
        let payload = vec![b'z'; 20_000];
        let mut wire = Vec::with_capacity(5 + payload.len() + 7);
        wire.push(b'Q');
        wire.extend_from_slice(&((payload.len() + 4) as u32).to_be_bytes());
        wire.extend_from_slice(&payload);
        wire.extend_from_slice(b"Q\0\0\0\x06ok");

        let writer = thread::spawn(move || {
            for chunk in wire.chunks(3000) {
                peer.write_all(chunk).expect("write chunk");
                thread::sleep(Duration::from_millis(2));
            }
        });

        assert_eq!(
            reader.poll_frame(Some(Duration::from_secs(2))).expect("large frame"),
            Polled::Ready(Frame { tag: b'Q', body: payload })
        );
        assert_eq!(
            reader.poll_frame(Some(Duration::from_secs(2))).expect("trailing frame"),
            Polled::Ready(Frame { tag: b'Q', body: b"ok".to_vec() })
        );
        assert!(!reader.has_buffered_data());
        writer.join().expect("join writer");
    }

    #[test]
    fn expired_deadline_times_out_immediately() {
        let (stream, _peer) = connected();
        let mut reader = FrameReader::new(stream, 1024);
        let past = Instant::now() - Duration::from_secs(1);
        assert_eq!(reader.poll_startup_deadline(past, 64).expect("startup"), Polled::TimedOut);
        assert_eq!(reader.poll_frame_deadline(past).expect("frame"), Polled::TimedOut);
    }

    #[test]
    fn startup_absolute_deadline_rejects_slow_byte_trickle() {
        let (stream, mut peer) = connected();
        let mut reader = FrameReader::new(stream, 1024);
        let writer = thread::spawn(move || {
            let pkt = b"\0\0\0\x10\0\x03\0\0user\0a\0\0";
            for b in pkt {
                if peer.write_all(&[*b]).is_err() {
                    break;
                }
                thread::sleep(Duration::from_millis(25));
            }
        });
        let start = Instant::now();
        let deadline = start + Duration::from_millis(90);
        assert_eq!(reader.poll_startup_deadline(deadline, 1024).expect("poll"), Polled::TimedOut);
        assert!(start.elapsed() < Duration::from_millis(300), "trickle extended deadline: {:?}", start.elapsed());
        let _ = writer.join();
    }

    #[test]
    fn frame_absolute_deadline_rejects_slow_byte_trickle() {
        let (stream, mut peer) = connected();
        let mut reader = FrameReader::new(stream, 1024);
        let writer = thread::spawn(move || {
            let pkt = b"p\0\0\0\x0csecret\0\0";
            for b in pkt {
                if peer.write_all(&[*b]).is_err() {
                    break;
                }
                thread::sleep(Duration::from_millis(25));
            }
        });
        let start = Instant::now();
        let deadline = start + Duration::from_millis(90);
        assert_eq!(reader.poll_frame_deadline(deadline).expect("poll"), Polled::TimedOut);
        assert!(start.elapsed() < Duration::from_millis(300), "trickle extended deadline: {:?}", start.elapsed());
        let _ = writer.join();
    }

    #[test]
    fn prepend_preserves_prefetched_header_bytes() {
        let (stream, mut peer) = connected();
        let mut reader = FrameReader::new(stream, 1024);
        reader.prepend(b"\0\0\0\x08");
        peer.write_all(b"\x04\xd2\x16\x2f").expect("write tail");
        assert_eq!(
            reader.poll_startup_deadline(Instant::now() + Duration::from_secs(1), 64).expect("startup"),
            Polled::Ready(vec![4, 210, 22, 47])
        );
    }
}
