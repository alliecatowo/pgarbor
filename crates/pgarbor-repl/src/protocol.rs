//! `PGAREP\x01\0` wire frame codec with SHA-256 checksums and strict pre-allocation bounds.
use std::io::{self, Read, Write};

use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_storage::format::SUPERBLOCK_SLOT_SIZE;
use sha2::{Digest, Sha256};

use crate::meta::{decode_history_entry, decode_writer_history, encode_history_entry, encode_writer_history};
use crate::{HistoryEntry, WriterHistoryEntry, MAX_REPL_FRAME_LEN};

pub(crate) const TAG_HELLO: u8 = 0x01;
pub(crate) const TAG_ACK: u8 = 0x02;
pub(crate) const TAG_PING: u8 = 0x03;
pub(crate) const TAG_BYE: u8 = 0x04;
pub(crate) const TAG_AUTH: u8 = 0x05;
pub(crate) const TAG_WELCOME: u8 = 0x10;
pub(crate) const TAG_PAGE_DATA: u8 = 0x11;
pub(crate) const TAG_COMMIT_BATCH: u8 = 0x12;
pub(crate) const TAG_ERROR: u8 = 0x1F;

pub(crate) const MODE_FULL: u8 = 0;
pub(crate) const MODE_INCREMENTAL: u8 = 1;

pub(crate) fn protocol_err(msg: impl Into<String>) -> PgError {
    PgError::new(SqlState::PROTOCOL_VIOLATION, msg)
}

pub(crate) fn read_u8(buf: &[u8], pos: &mut usize) -> Result<u8> {
    let b = *buf.get(*pos).ok_or_else(|| protocol_err("truncated replication payload"))?;
    *pos += 1;
    Ok(b)
}

pub(crate) fn read_bytes<'a>(buf: &'a [u8], pos: &mut usize, len: usize) -> Result<&'a [u8]> {
    let end = pos.checked_add(len).ok_or_else(|| protocol_err("replication payload length overflow"))?;
    let slice = buf.get(*pos..end).ok_or_else(|| protocol_err("truncated replication payload"))?;
    *pos = end;
    Ok(slice)
}

pub(crate) fn read_arr<const N: usize>(buf: &[u8], pos: &mut usize) -> Result<[u8; N]> {
    let s = read_bytes(buf, pos, N)?;
    <[u8; N]>::try_from(s).map_err(|_| protocol_err("truncated replication payload"))
}

pub(crate) fn read_u32_le(buf: &[u8], pos: &mut usize) -> Result<u32> {
    Ok(u32::from_le_bytes(read_arr(buf, pos)?))
}

pub(crate) fn read_u32_be(buf: &[u8], pos: &mut usize) -> Result<u32> {
    Ok(u32::from_be_bytes(read_arr(buf, pos)?))
}

pub(crate) fn read_u64_le(buf: &[u8], pos: &mut usize) -> Result<u64> {
    Ok(u64::from_le_bytes(read_arr(buf, pos)?))
}

pub(crate) fn read_u64_be(buf: &[u8], pos: &mut usize) -> Result<u64> {
    Ok(u64::from_be_bytes(read_arr(buf, pos)?))
}

pub(crate) fn read_i64_be(buf: &[u8], pos: &mut usize) -> Result<i64> {
    Ok(i64::from_be_bytes(read_arr(buf, pos)?))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HelloMsg {
    pub protocol_version: u32,
    pub standby_id: [u8; 16],
    pub has_state: bool,
    pub db_uuid: [u8; 16],
    pub writer_id: [u8; 16],
    pub writer_epoch: u64,
    pub page_generation: u64,
    pub commit_seq: u64,
    pub page_count: u64,
    pub allow_full_copy: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AckMsg {
    pub(crate) commit_seq: u64,
    pub(crate) flushed_page_count: u64,
    pub(crate) writer_epoch: u64,
    pub(crate) standby_id: [u8; 16],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WelcomeMsg {
    pub(crate) protocol_version: u32,
    pub(crate) page_size: u32,
    pub(crate) db_uuid: [u8; 16],
    pub(crate) writer_id: [u8; 16],
    pub(crate) writer_epoch: u64,
    pub(crate) page_generation: u64,
    pub(crate) commit_seq: u64,
    pub(crate) page_count: u64,
    pub(crate) mode: u8,
    pub(crate) writer_history: Vec<WriterHistoryEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CommitBatchMsg {
    pub(crate) commit_seq: u64,
    pub(crate) page_count: u64,
    pub(crate) directory_root: u64,
    pub(crate) superblock_image: Vec<u8>,
    pub(crate) writer_id: [u8; 16],
    pub(crate) writer_epoch: u64,
    pub(crate) page_generation: u64,
    pub(crate) pages_sent: u64,
    pub(crate) history_entries: Vec<HistoryEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ReplFrame {
    Auth { token: Vec<u8> },
    Hello(HelloMsg),
    Ack(AckMsg),
    Ping,
    Bye,
    Welcome(WelcomeMsg),
    PageData { page_id: u64, raw: Vec<u8> },
    CommitBatch(CommitBatchMsg),
    Error { sqlstate: String, message: String },
}

fn frame_checksum(tag: u8, len_be: [u8; 4], payload: &[u8]) -> [u8; 8] {
    let mut h = Sha256::new();
    h.update([tag]);
    h.update(len_be);
    h.update(payload);
    let digest = h.finalize();
    let mut out = [0u8; 8];
    out.copy_from_slice(&digest[..8]);
    out
}

fn write_frame(stream: &mut impl Write, tag: u8, payload: &[u8]) -> Result<()> {
    if payload.len() > MAX_REPL_FRAME_LEN {
        return Err(protocol_err(format!("replication frame exceeds {} bytes", MAX_REPL_FRAME_LEN)));
    }
    let len_be = (payload.len() as u32).to_be_bytes();
    let csum = frame_checksum(tag, len_be, payload);
    stream.write_all(&[tag]).map_err(|e| PgError::io("replication write", &e))?;
    stream.write_all(&len_be).map_err(|e| PgError::io("replication write", &e))?;
    stream.write_all(&csum).map_err(|e| PgError::io("replication write", &e))?;
    if !payload.is_empty() {
        stream.write_all(payload).map_err(|e| PgError::io("replication write", &e))?;
    }
    Ok(())
}

enum RawPoll {
    Ready(u8, Vec<u8>),
    TimedOut,
    Eof,
}

fn read_frame_raw_poll(stream: &mut impl Read) -> Result<RawPoll> {
    let mut tag = [0u8; 1];
    loop {
        match stream.read(&mut tag) {
            Ok(0) => return Ok(RawPoll::Eof),
            Ok(_) => break,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                return Ok(RawPoll::TimedOut);
            }
            Err(e) => return Err(PgError::io("replication read", &e)),
        }
    }
    let mut len_be = [0u8; 4];
    stream.read_exact(&mut len_be).map_err(|e| PgError::io("replication read", &e))?;
    let len = u32::from_be_bytes(len_be) as usize;
    if len > MAX_REPL_FRAME_LEN {
        return Err(protocol_err(format!("replication frame length {len} exceeds limit")));
    }
    let mut stored = [0u8; 8];
    stream.read_exact(&mut stored).map_err(|e| PgError::io("replication read", &e))?;
    let mut payload = vec![0u8; len];
    if len > 0 {
        stream.read_exact(&mut payload).map_err(|e| PgError::io("replication read", &e))?;
    }
    let computed = frame_checksum(tag[0], len_be, &payload);
    if computed != stored {
        return Err(PgError::corruption("replication frame checksum mismatch"));
    }
    Ok(RawPoll::Ready(tag[0], payload))
}

fn read_frame_raw(stream: &mut impl Read) -> Result<Option<(u8, Vec<u8>)>> {
    match read_frame_raw_poll(stream)? {
        RawPoll::Ready(tag, payload) => Ok(Some((tag, payload))),
        RawPoll::Eof => Ok(None),
        RawPoll::TimedOut => Err(PgError::io(
            "replication read",
            &io::Error::new(io::ErrorKind::TimedOut, "replication read timed out"),
        )),
    }
}

pub(crate) fn send_repl_frame(stream: &mut impl Write, frame: &ReplFrame) -> Result<()> {
    match frame {
        ReplFrame::Auth { token } => {
            if token.len() > 4096 {
                return Err(protocol_err("replication auth token exceeds 4096 bytes"));
            }
            write_frame(stream, TAG_AUTH, token)
        }
        ReplFrame::Hello(h) => {
            let mut p = Vec::with_capacity(82);
            p.extend_from_slice(&h.protocol_version.to_be_bytes());
            p.extend_from_slice(&h.standby_id);
            p.push(u8::from(h.has_state));
            p.extend_from_slice(&h.db_uuid);
            p.extend_from_slice(&h.writer_id);
            p.extend_from_slice(&h.writer_epoch.to_be_bytes());
            p.extend_from_slice(&h.page_generation.to_be_bytes());
            p.extend_from_slice(&h.commit_seq.to_be_bytes());
            p.extend_from_slice(&h.page_count.to_be_bytes());
            p.push(u8::from(h.allow_full_copy));
            write_frame(stream, TAG_HELLO, &p)
        }
        ReplFrame::Ack(a) => {
            let mut p = Vec::with_capacity(40);
            p.extend_from_slice(&a.commit_seq.to_be_bytes());
            p.extend_from_slice(&a.flushed_page_count.to_be_bytes());
            p.extend_from_slice(&a.writer_epoch.to_be_bytes());
            p.extend_from_slice(&a.standby_id);
            write_frame(stream, TAG_ACK, &p)
        }
        ReplFrame::Ping => write_frame(stream, TAG_PING, &[]),
        ReplFrame::Bye => write_frame(stream, TAG_BYE, &[]),
        ReplFrame::Welcome(w) => {
            let mut p = Vec::with_capacity(77 + w.writer_history.len() * 24);
            p.extend_from_slice(&w.protocol_version.to_be_bytes());
            p.extend_from_slice(&w.page_size.to_be_bytes());
            p.extend_from_slice(&w.db_uuid);
            p.extend_from_slice(&w.writer_id);
            p.extend_from_slice(&w.writer_epoch.to_be_bytes());
            p.extend_from_slice(&w.page_generation.to_be_bytes());
            p.extend_from_slice(&w.commit_seq.to_be_bytes());
            p.extend_from_slice(&w.page_count.to_be_bytes());
            p.push(w.mode);
            let hist = encode_writer_history(&w.writer_history);
            p.extend_from_slice(&hist);
            write_frame(stream, TAG_WELCOME, &p)
        }
        ReplFrame::PageData { page_id, raw } => {
            let mut p = Vec::with_capacity(8 + raw.len());
            p.extend_from_slice(&page_id.to_be_bytes());
            p.extend_from_slice(raw);
            write_frame(stream, TAG_PAGE_DATA, &p)
        }
        ReplFrame::CommitBatch(b) => {
            let mut p = Vec::with_capacity(76 + b.superblock_image.len() + b.history_entries.len() * 64);
            p.extend_from_slice(&b.commit_seq.to_be_bytes());
            p.extend_from_slice(&b.page_count.to_be_bytes());
            p.extend_from_slice(&b.directory_root.to_be_bytes());
            p.extend_from_slice(&b.writer_id);
            p.extend_from_slice(&b.writer_epoch.to_be_bytes());
            p.extend_from_slice(&b.page_generation.to_be_bytes());
            p.extend_from_slice(&b.pages_sent.to_be_bytes());
            let sb_len = u32::try_from(b.superblock_image.len()).map_err(|_| {
                PgError::new(
                    SqlState::PROGRAM_LIMIT_EXCEEDED,
                    "commit batch superblock_image exceeds u32::MAX",
                )
            })?;
            let hist_len = u32::try_from(b.history_entries.len()).map_err(|_| {
                PgError::new(
                    SqlState::PROGRAM_LIMIT_EXCEEDED,
                    "commit batch history_entries count exceeds u32::MAX",
                )
            })?;
            p.extend_from_slice(&sb_len.to_be_bytes());
            p.extend_from_slice(&b.superblock_image);
            p.extend_from_slice(&hist_len.to_be_bytes());
            for h in &b.history_entries {
                let enc = encode_history_entry(h)?;
                let enc_len = u32::try_from(enc.len()).map_err(|_| {
                    PgError::new(
                        SqlState::PROGRAM_LIMIT_EXCEEDED,
                        "encoded replication history entry exceeds u32::MAX",
                    )
                })?;
                p.extend_from_slice(&enc_len.to_be_bytes());
                p.extend_from_slice(&enc);
            }
            write_frame(stream, TAG_COMMIT_BATCH, &p)
        }
        ReplFrame::Error { sqlstate, message } => {
            let mut code = [b'X'; 5];
            for (dst, src) in code.iter_mut().zip(sqlstate.bytes()) {
                *dst = src;
            }
            let mut p = Vec::with_capacity(5 + message.len());
            p.extend_from_slice(&code);
            p.extend_from_slice(message.as_bytes());
            write_frame(stream, TAG_ERROR, &p)
        }
    }
}

pub(crate) fn recv_repl_frame_poll(stream: &mut impl Read) -> Result<Option<Option<ReplFrame>>> {
    match read_frame_raw_poll(stream)? {
        RawPoll::TimedOut => Ok(Some(None)),
        RawPoll::Eof => Ok(None),
        RawPoll::Ready(tag, payload) => decode_repl_frame(tag, &payload).map(|f| Some(Some(f))),
    }
}

pub(crate) fn recv_repl_frame(stream: &mut impl Read) -> Result<Option<ReplFrame>> {
    let Some((tag, payload)) = read_frame_raw(stream)? else {
        return Ok(None);
    };
    decode_repl_frame(tag, &payload).map(Some)
}

fn decode_repl_frame(tag: u8, payload: &[u8]) -> Result<ReplFrame> {
    let mut pos = 0;
    let frame = match tag {
        TAG_AUTH => {
            if payload.len() > 4096 {
                return Err(protocol_err("replication auth token exceeds 4096 bytes"));
            }
            ReplFrame::Auth { token: payload.to_vec() }
        }
        TAG_HELLO => {
            let protocol_version = read_u32_be(payload, &mut pos)?;
            let standby_id = read_arr::<16>(payload, &mut pos)?;
            let has_state = read_u8(payload, &mut pos)? != 0;
            let db_uuid = read_arr::<16>(payload, &mut pos)?;
            let writer_id = read_arr::<16>(payload, &mut pos)?;
            let writer_epoch = read_u64_be(payload, &mut pos)?;
            let page_generation = read_u64_be(payload, &mut pos)?;
            let commit_seq = read_u64_be(payload, &mut pos)?;
            let page_count = read_u64_be(payload, &mut pos)?;
            let allow_full_copy = read_u8(payload, &mut pos)? != 0;
            if pos != payload.len() {
                return Err(protocol_err("trailing bytes in Hello frame"));
            }
            ReplFrame::Hello(HelloMsg {
                protocol_version,
                standby_id,
                has_state,
                db_uuid,
                writer_id,
                writer_epoch,
                page_generation,
                commit_seq,
                page_count,
                allow_full_copy,
            })
        }
        TAG_ACK => {
            let commit_seq = read_u64_be(payload, &mut pos)?;
            let flushed_page_count = read_u64_be(payload, &mut pos)?;
            let writer_epoch = read_u64_be(payload, &mut pos)?;
            let standby_id = read_arr::<16>(payload, &mut pos)?;
            if pos != payload.len() {
                return Err(protocol_err("trailing bytes in Ack frame"));
            }
            ReplFrame::Ack(AckMsg { commit_seq, flushed_page_count, writer_epoch, standby_id })
        }
        TAG_PING => ReplFrame::Ping,
        TAG_BYE => ReplFrame::Bye,
        TAG_WELCOME => {
            let protocol_version = read_u32_be(payload, &mut pos)?;
            let page_size = read_u32_be(payload, &mut pos)?;
            let db_uuid = read_arr::<16>(payload, &mut pos)?;
            let writer_id = read_arr::<16>(payload, &mut pos)?;
            let writer_epoch = read_u64_be(payload, &mut pos)?;
            let page_generation = read_u64_be(payload, &mut pos)?;
            let commit_seq = read_u64_be(payload, &mut pos)?;
            let page_count = read_u64_be(payload, &mut pos)?;
            let mode = read_u8(payload, &mut pos)?;
            let writer_history = decode_writer_history(&payload[pos..])?;
            ReplFrame::Welcome(WelcomeMsg {
                protocol_version,
                page_size,
                db_uuid,
                writer_id,
                writer_epoch,
                page_generation,
                commit_seq,
                page_count,
                mode,
                writer_history,
            })
        }
        TAG_PAGE_DATA => {
            let page_id = read_u64_be(payload, &mut pos)?;
            let raw = payload[pos..].to_vec();
            ReplFrame::PageData { page_id, raw }
        }
        TAG_COMMIT_BATCH => {
            let commit_seq = read_u64_be(payload, &mut pos)?;
            let page_count = read_u64_be(payload, &mut pos)?;
            let directory_root = read_u64_be(payload, &mut pos)?;
            let writer_id = read_arr::<16>(payload, &mut pos)?;
            let writer_epoch = read_u64_be(payload, &mut pos)?;
            let page_generation = read_u64_be(payload, &mut pos)?;
            let pages_sent = read_u64_be(payload, &mut pos)?;
            let sb_len = read_u32_be(payload, &mut pos)? as usize;
            if sb_len != SUPERBLOCK_SLOT_SIZE {
                return Err(protocol_err(format!("invalid superblock image length {sb_len}")));
            }
            let superblock_image = read_bytes(payload, &mut pos, sb_len)?.to_vec();
            let hcount = read_u32_be(payload, &mut pos)? as usize;
            if hcount > 100_000 {
                return Err(protocol_err("too many history entries in CommitBatch"));
            }
            let mut history_entries = Vec::with_capacity(hcount);
            for _ in 0..hcount {
                let elen = read_u32_be(payload, &mut pos)? as usize;
                let enc = read_bytes(payload, &mut pos, elen)?;
                history_entries.push(decode_history_entry(enc)?);
            }
            if pos != payload.len() {
                return Err(protocol_err("trailing bytes in CommitBatch frame"));
            }
            ReplFrame::CommitBatch(CommitBatchMsg {
                commit_seq,
                page_count,
                directory_root,
                superblock_image,
                writer_id,
                writer_epoch,
                page_generation,
                pages_sent,
                history_entries,
            })
        }
        TAG_ERROR => {
            let code = read_arr::<5>(payload, &mut pos)?;
            let sqlstate = std::str::from_utf8(&code).unwrap_or("XX000").to_string();
            let message = String::from_utf8(payload[pos..].to_vec())
                .map_err(|_| protocol_err("invalid UTF-8 in replication error message"))?;
            ReplFrame::Error { sqlstate, message }
        }
        other => return Err(protocol_err(format!("unknown replication frame tag 0x{other:02x}"))),
    };
    Ok(frame)
}
