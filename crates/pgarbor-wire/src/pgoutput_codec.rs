//! Binary wire encoder and decoder functions extracted from `pgoutput.rs`.
use pgarbor_common::{PgError, Result, SqlState};

use crate::buf::MsgReader;

use super::{
    PgOutputColumn, PgOutputMessage, PgOutputRelation, PgOutputTupleValue, MAX_COLUMNS,
    MAX_PAYLOAD_BYTES, MAX_PROTO_VERSION, MIN_PROTO_VERSION, TAG_BEGIN, TAG_COMMIT, TAG_DELETE,
    TAG_INSERT, TAG_MESSAGE, TAG_ORIGIN, TAG_RELATION, TAG_STREAM_ABORT, TAG_STREAM_COMMIT,
    TAG_STREAM_START, TAG_STREAM_STOP, TAG_TRUNCATE, TAG_TYPE, TAG_UPDATE, TRUNCATE_CASCADE,
    TRUNCATE_RESTART_IDENTITY,
};

fn pv(msg: impl Into<String>) -> PgError {
    PgError::new(SqlState::PROTOCOL_VIOLATION, msg)
}

fn read_i64(r: &mut MsgReader<'_>) -> Result<i64> {
    let b = r.take(8)?;
    Ok(i64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]))
}

fn read_u64(r: &mut MsgReader<'_>) -> Result<u64> {
    Ok(read_i64(r)? as u64)
}

fn put_u8(out: &mut Vec<u8>, v: u8) {
    out.push(v);
}

fn put_i16(out: &mut Vec<u8>, v: i16) {
    out.extend_from_slice(&v.to_be_bytes());
}

fn put_i32(out: &mut Vec<u8>, v: i32) {
    out.extend_from_slice(&v.to_be_bytes());
}

fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_be_bytes());
}

fn put_i64(out: &mut Vec<u8>, v: i64) {
    out.extend_from_slice(&v.to_be_bytes());
}

fn put_u64(out: &mut Vec<u8>, v: u64) {
    put_i64(out, v as i64);
}

fn put_cstr(out: &mut Vec<u8>, s: &str) -> Result<()> {
    if s.as_bytes().contains(&0) {
        return Err(pv("pgoutput string contains interior NUL byte"));
    }
    out.extend_from_slice(s.as_bytes());
    out.push(0);
    Ok(())
}

fn encode_tuple(out: &mut Vec<u8>, values: &[PgOutputTupleValue]) -> Result<()> {
    if values.len() > MAX_COLUMNS {
        return Err(pv(format!("tuple column count {} exceeds maximum {MAX_COLUMNS}", values.len())));
    }
    put_i16(out, values.len() as i16);
    for value in values {
        match value {
            PgOutputTupleValue::Null => put_u8(out, b'n'),
            PgOutputTupleValue::UnchangedToast => put_u8(out, b'u'),
            PgOutputTupleValue::Text(s) => {
                if s.len() > MAX_PAYLOAD_BYTES {
                    return Err(pv("pgoutput text column exceeds maximum message size"));
                }
                put_u8(out, b't');
                put_i32(out, s.len() as i32);
                out.extend_from_slice(s.as_bytes());
            }
            PgOutputTupleValue::Binary(b) => {
                if b.len() > MAX_PAYLOAD_BYTES {
                    return Err(pv("pgoutput binary column exceeds maximum message size"));
                }
                put_u8(out, b'b');
                put_i32(out, b.len() as i32);
                out.extend_from_slice(b);
            }
        }
    }
    Ok(())
}

fn decode_tuple(r: &mut MsgReader<'_>) -> Result<Vec<PgOutputTupleValue>> {
    let ncols = r.read_i16()?;
    if ncols < 0 || (ncols as usize) > MAX_COLUMNS {
        return Err(pv(format!("invalid pgoutput tuple column count: {ncols}")));
    }
    let mut values = Vec::with_capacity(ncols as usize);
    for _ in 0..ncols {
        let kind = r.read_u8()?;
        match kind {
            b'n' => values.push(PgOutputTupleValue::Null),
            b'u' => values.push(PgOutputTupleValue::UnchangedToast),
            b't' => {
                let len = r.read_i32()?;
                if len < 0 || (len as usize) > MAX_PAYLOAD_BYTES {
                    return Err(pv(format!("invalid pgoutput text column length: {len}")));
                }
                let raw = r.take(len as usize)?;
                let text = std::str::from_utf8(raw)
                    .map_err(|_| pv("invalid UTF-8 in pgoutput text column"))?
                    .to_owned();
                values.push(PgOutputTupleValue::Text(text));
            }
            b'b' => {
                let len = r.read_i32()?;
                if len < 0 || (len as usize) > MAX_PAYLOAD_BYTES {
                    return Err(pv(format!("invalid pgoutput binary column length: {len}")));
                }
                let raw = r.take(len as usize)?;
                values.push(PgOutputTupleValue::Binary(raw.to_vec()));
            }
            other => {
                return Err(pv(format!("unknown pgoutput tuple value kind: 0x{other:02x}")));
            }
        }
    }
    Ok(values)
}

fn is_valid_replica_identity(b: u8) -> bool {
    matches!(b, b'd' | b'n' | b'f' | b'i')
}

/// Encode a single [`PgOutputMessage`] into its binary wire payload (without `XLogData` header).
pub fn encode_message(msg: &PgOutputMessage, proto_version: u32) -> Result<Vec<u8>> {
    if !(MIN_PROTO_VERSION..=MAX_PROTO_VERSION).contains(&proto_version) {
        return Err(PgError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            format!("unsupported pgoutput proto_version {proto_version}"),
        ));
    }
    let mut out = Vec::new();
    match msg {
        PgOutputMessage::Begin { final_lsn, commit_time_us, xid } => {
            put_u8(&mut out, TAG_BEGIN);
            put_u64(&mut out, *final_lsn);
            put_i64(&mut out, *commit_time_us);
            put_u32(&mut out, *xid);
        }
        PgOutputMessage::Commit { flags, commit_lsn, end_lsn, commit_time_us } => {
            put_u8(&mut out, TAG_COMMIT);
            put_u8(&mut out, *flags);
            put_u64(&mut out, *commit_lsn);
            put_u64(&mut out, *end_lsn);
            put_i64(&mut out, *commit_time_us);
        }
        PgOutputMessage::Origin { origin_lsn, origin_name } => {
            put_u8(&mut out, TAG_ORIGIN);
            put_u64(&mut out, *origin_lsn);
            put_cstr(&mut out, origin_name)?;
        }
        PgOutputMessage::Relation { stream_xid, relation } => {
            if !is_valid_replica_identity(relation.replica_identity) {
                return Err(pv(format!("invalid replica identity byte: 0x{:02x}", relation.replica_identity)));
            }
            if relation.columns.len() > MAX_COLUMNS {
                return Err(pv(format!(
                    "relation column count {} exceeds maximum {MAX_COLUMNS}",
                    relation.columns.len()
                )));
            }
            put_u8(&mut out, TAG_RELATION);
            if let Some(xid) = stream_xid {
                if proto_version >= 2 {
                    put_u32(&mut out, *xid);
                } else {
                    return Err(pv("streaming relation message requires proto_version >= 2"));
                }
            }
            put_u32(&mut out, relation.rel_id);
            put_cstr(&mut out, &relation.namespace)?;
            put_cstr(&mut out, &relation.name)?;
            put_u8(&mut out, relation.replica_identity);
            let ncols = i16::try_from(relation.columns.len())
                .map_err(|_| pv("relation column count overflow"))?;
            put_i16(&mut out, ncols);
            for col in &relation.columns {
                put_u8(&mut out, col.flags);
                put_cstr(&mut out, &col.name)?;
                put_u32(&mut out, col.type_oid);
                put_i32(&mut out, col.type_mod);
            }
        }
        PgOutputMessage::Type { stream_xid, type_oid, namespace, name } => {
            put_u8(&mut out, TAG_TYPE);
            if let Some(xid) = stream_xid {
                if proto_version >= 2 {
                    put_u32(&mut out, *xid);
                } else {
                    return Err(pv("streaming type message requires proto_version >= 2"));
                }
            }
            put_u32(&mut out, *type_oid);
            put_cstr(&mut out, namespace)?;
            put_cstr(&mut out, name)?;
        }
        PgOutputMessage::Insert { stream_xid, rel_id, new_tuple } => {
            put_u8(&mut out, TAG_INSERT);
            if let Some(xid) = stream_xid {
                if proto_version >= 2 {
                    put_u32(&mut out, *xid);
                } else {
                    return Err(pv("streaming insert message requires proto_version >= 2"));
                }
            }
            put_u32(&mut out, *rel_id);
            put_u8(&mut out, b'N');
            encode_tuple(&mut out, new_tuple)?;
        }
        PgOutputMessage::Update { stream_xid, rel_id, old_key, old_tuple, new_tuple } => {
            if old_key.is_some() && old_tuple.is_some() {
                return Err(pv("pgoutput UPDATE cannot carry both old_key and old_tuple"));
            }
            put_u8(&mut out, TAG_UPDATE);
            if let Some(xid) = stream_xid {
                if proto_version >= 2 {
                    put_u32(&mut out, *xid);
                } else {
                    return Err(pv("streaming update message requires proto_version >= 2"));
                }
            }
            put_u32(&mut out, *rel_id);
            if let Some(key) = old_key {
                put_u8(&mut out, b'K');
                encode_tuple(&mut out, key)?;
            } else if let Some(old) = old_tuple {
                put_u8(&mut out, b'O');
                encode_tuple(&mut out, old)?;
            }
            put_u8(&mut out, b'N');
            encode_tuple(&mut out, new_tuple)?;
        }
        PgOutputMessage::Delete { stream_xid, rel_id, old_key, old_tuple } => {
            if old_key.is_some() == old_tuple.is_some() {
                return Err(pv("pgoutput DELETE requires exactly one of old_key or old_tuple"));
            }
            put_u8(&mut out, TAG_DELETE);
            if let Some(xid) = stream_xid {
                if proto_version >= 2 {
                    put_u32(&mut out, *xid);
                } else {
                    return Err(pv("streaming delete message requires proto_version >= 2"));
                }
            }
            put_u32(&mut out, *rel_id);
            if let Some(key) = old_key {
                put_u8(&mut out, b'K');
                encode_tuple(&mut out, key)?;
            } else if let Some(old) = old_tuple {
                put_u8(&mut out, b'O');
                encode_tuple(&mut out, old)?;
            }
        }
        PgOutputMessage::Truncate { stream_xid, options, rel_ids } => {
            if rel_ids.len() > i32::MAX as usize {
                return Err(pv("pgoutput TRUNCATE relation count overflow"));
            }
            put_u8(&mut out, TAG_TRUNCATE);
            if let Some(xid) = stream_xid {
                if proto_version >= 2 {
                    put_u32(&mut out, *xid);
                } else {
                    return Err(pv("streaming truncate message requires proto_version >= 2"));
                }
            }
            put_i32(&mut out, rel_ids.len() as i32);
            put_u8(&mut out, *options);
            for &rel_id in rel_ids {
                put_u32(&mut out, rel_id);
            }
        }
        PgOutputMessage::Message { stream_xid, flags, lsn, prefix, content } => {
            if content.len() > MAX_PAYLOAD_BYTES {
                return Err(pv("pgoutput logical message content exceeds maximum size"));
            }
            put_u8(&mut out, TAG_MESSAGE);
            if let Some(xid) = stream_xid {
                if proto_version >= 2 {
                    put_u32(&mut out, *xid);
                } else {
                    return Err(pv("streaming logical message requires proto_version >= 2"));
                }
            }
            put_u8(&mut out, *flags);
            put_u64(&mut out, *lsn);
            put_cstr(&mut out, prefix)?;
            put_i32(&mut out, content.len() as i32);
            out.extend_from_slice(content);
        }
        PgOutputMessage::StreamStart { xid, first_segment } => {
            if proto_version < 2 {
                return Err(pv("StreamStart requires proto_version >= 2"));
            }
            put_u8(&mut out, TAG_STREAM_START);
            put_u32(&mut out, *xid);
            put_u8(&mut out, u8::from(*first_segment));
        }
        PgOutputMessage::StreamStop => {
            if proto_version < 2 {
                return Err(pv("StreamStop requires proto_version >= 2"));
            }
            put_u8(&mut out, TAG_STREAM_STOP);
        }
        PgOutputMessage::StreamCommit { xid, flags, commit_lsn, end_lsn, commit_time_us } => {
            if proto_version < 2 {
                return Err(pv("StreamCommit requires proto_version >= 2"));
            }
            put_u8(&mut out, TAG_STREAM_COMMIT);
            put_u32(&mut out, *xid);
            put_u8(&mut out, *flags);
            put_u64(&mut out, *commit_lsn);
            put_u64(&mut out, *end_lsn);
            put_i64(&mut out, *commit_time_us);
        }
        PgOutputMessage::StreamAbort { xid, subxact_xid, abort_lsn, abort_time_us } => {
            if proto_version < 2 {
                return Err(pv("StreamAbort requires proto_version >= 2"));
            }
            put_u8(&mut out, TAG_STREAM_ABORT);
            put_u32(&mut out, *xid);
            put_u32(&mut out, *subxact_xid);
            if proto_version >= 4
                && let (Some(lsn), Some(ts)) = (abort_lsn, abort_time_us)
            {
                put_u64(&mut out, *lsn);
                put_i64(&mut out, *ts);
            }
        }
    }
    Ok(out)
}

/// Decode a single [`PgOutputMessage`] from its binary wire payload.
pub fn decode_message(data: &[u8], proto_version: u32, in_stream: bool) -> Result<PgOutputMessage> {
    if !(MIN_PROTO_VERSION..=MAX_PROTO_VERSION).contains(&proto_version) {
        return Err(PgError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            format!("unsupported pgoutput proto_version {proto_version}"),
        ));
    }
    let mut r = MsgReader::new(data);
    let tag = r.read_u8()?;
    let read_stream_xid = |r: &mut MsgReader<'_>| -> Result<Option<u32>> {
        if in_stream && proto_version >= 2 {
            Ok(Some(r.read_u32()?))
        } else {
            Ok(None)
        }
    };
    let msg = match tag {
        TAG_BEGIN => {
            let final_lsn = read_u64(&mut r)?;
            let commit_time_us = read_i64(&mut r)?;
            let xid = r.read_u32()?;
            PgOutputMessage::Begin { final_lsn, commit_time_us, xid }
        }
        TAG_COMMIT => {
            let flags = r.read_u8()?;
            let commit_lsn = read_u64(&mut r)?;
            let end_lsn = read_u64(&mut r)?;
            let commit_time_us = read_i64(&mut r)?;
            PgOutputMessage::Commit { flags, commit_lsn, end_lsn, commit_time_us }
        }
        TAG_ORIGIN => {
            let origin_lsn = read_u64(&mut r)?;
            let origin_name = r.read_cstr()?.to_owned();
            PgOutputMessage::Origin { origin_lsn, origin_name }
        }
        TAG_RELATION => {
            let stream_xid = read_stream_xid(&mut r)?;
            let rel_id = r.read_u32()?;
            let namespace = r.read_cstr()?.to_owned();
            let name = r.read_cstr()?.to_owned();
            let replica_identity = r.read_u8()?;
            if !is_valid_replica_identity(replica_identity) {
                return Err(pv(format!("invalid pgoutput replica identity byte: 0x{replica_identity:02x}")));
            }
            let ncols = r.read_i16()?;
            if ncols < 0 || (ncols as usize) > MAX_COLUMNS {
                return Err(pv(format!("invalid pgoutput relation column count: {ncols}")));
            }
            let mut columns = Vec::with_capacity(ncols as usize);
            for _ in 0..ncols {
                let flags = r.read_u8()?;
                let col_name = r.read_cstr()?.to_owned();
                let type_oid = r.read_u32()?;
                let type_mod = r.read_i32()?;
                columns.push(PgOutputColumn { flags, name: col_name, type_oid, type_mod });
            }
            PgOutputMessage::Relation {
                stream_xid,
                relation: PgOutputRelation { rel_id, namespace, name, replica_identity, columns },
            }
        }
        TAG_TYPE => {
            let stream_xid = read_stream_xid(&mut r)?;
            let type_oid = r.read_u32()?;
            let namespace = r.read_cstr()?.to_owned();
            let name = r.read_cstr()?.to_owned();
            PgOutputMessage::Type { stream_xid, type_oid, namespace, name }
        }
        TAG_INSERT => {
            let stream_xid = read_stream_xid(&mut r)?;
            let rel_id = r.read_u32()?;
            let marker = r.read_u8()?;
            if marker != b'N' {
                return Err(pv(format!("expected 'N' in pgoutput INSERT, got 0x{marker:02x}")));
            }
            let new_tuple = decode_tuple(&mut r)?;
            PgOutputMessage::Insert { stream_xid, rel_id, new_tuple }
        }
        TAG_UPDATE => {
            let stream_xid = read_stream_xid(&mut r)?;
            let rel_id = r.read_u32()?;
            let mut marker = r.read_u8()?;
            let mut old_key = None;
            let mut old_tuple = None;
            if marker == b'K' {
                old_key = Some(decode_tuple(&mut r)?);
                marker = r.read_u8()?;
            } else if marker == b'O' {
                old_tuple = Some(decode_tuple(&mut r)?);
                marker = r.read_u8()?;
            }
            if marker != b'N' {
                return Err(pv(format!("expected 'N' in pgoutput UPDATE, got 0x{marker:02x}")));
            }
            let new_tuple = decode_tuple(&mut r)?;
            PgOutputMessage::Update { stream_xid, rel_id, old_key, old_tuple, new_tuple }
        }
        TAG_DELETE => {
            let stream_xid = read_stream_xid(&mut r)?;
            let rel_id = r.read_u32()?;
            let marker = r.read_u8()?;
            let (old_key, old_tuple) = match marker {
                b'K' => (Some(decode_tuple(&mut r)?), None),
                b'O' => (None, Some(decode_tuple(&mut r)?)),
                other => {
                    return Err(pv(format!("expected 'K' or 'O' in pgoutput DELETE, got 0x{other:02x}")));
                }
            };
            PgOutputMessage::Delete { stream_xid, rel_id, old_key, old_tuple }
        }
        TAG_TRUNCATE => {
            let stream_xid = read_stream_xid(&mut r)?;
            let nrels = r.read_i32()?;
            if nrels < 0 {
                return Err(pv(format!("invalid pgoutput TRUNCATE relation count: {nrels}")));
            }
            let options = r.read_u8()?;
            if options & !(TRUNCATE_CASCADE | TRUNCATE_RESTART_IDENTITY) != 0 {
                return Err(pv(format!("invalid pgoutput TRUNCATE options: 0x{options:02x}")));
            }
            let needed = (nrels as usize).checked_mul(4).ok_or_else(|| pv("pgoutput TRUNCATE count overflow"))?;
            if needed > r.remaining() {
                return Err(pv("insufficient data left in message"));
            }
            let mut rel_ids = Vec::with_capacity(nrels as usize);
            for _ in 0..nrels {
                rel_ids.push(r.read_u32()?);
            }
            PgOutputMessage::Truncate { stream_xid, options, rel_ids }
        }
        TAG_MESSAGE => {
            let stream_xid = read_stream_xid(&mut r)?;
            let flags = r.read_u8()?;
            let lsn = read_u64(&mut r)?;
            let prefix = r.read_cstr()?.to_owned();
            let len = r.read_i32()?;
            if len < 0 || (len as usize) > MAX_PAYLOAD_BYTES {
                return Err(pv(format!("invalid pgoutput message length: {len}")));
            }
            let content = r.take(len as usize)?.to_vec();
            PgOutputMessage::Message { stream_xid, flags, lsn, prefix, content }
        }
        TAG_STREAM_START => {
            if proto_version < 2 {
                return Err(pv("StreamStart requires proto_version >= 2"));
            }
            let xid = r.read_u32()?;
            let first = r.read_u8()?;
            if first > 1 {
                return Err(pv(format!("invalid StreamStart first_segment byte: {first}")));
            }
            PgOutputMessage::StreamStart { xid, first_segment: first == 1 }
        }
        TAG_STREAM_STOP => {
            if proto_version < 2 {
                return Err(pv("StreamStop requires proto_version >= 2"));
            }
            PgOutputMessage::StreamStop
        }
        TAG_STREAM_COMMIT => {
            if proto_version < 2 {
                return Err(pv("StreamCommit requires proto_version >= 2"));
            }
            let xid = r.read_u32()?;
            let flags = r.read_u8()?;
            let commit_lsn = read_u64(&mut r)?;
            let end_lsn = read_u64(&mut r)?;
            let commit_time_us = read_i64(&mut r)?;
            PgOutputMessage::StreamCommit { xid, flags, commit_lsn, end_lsn, commit_time_us }
        }
        TAG_STREAM_ABORT => {
            if proto_version < 2 {
                return Err(pv("StreamAbort requires proto_version >= 2"));
            }
            let xid = r.read_u32()?;
            let subxact_xid = r.read_u32()?;
            let (abort_lsn, abort_time_us) = if proto_version >= 4 && r.remaining() > 0 {
                (Some(read_u64(&mut r)?), Some(read_i64(&mut r)?))
            } else {
                (None, None)
            };
            PgOutputMessage::StreamAbort { xid, subxact_xid, abort_lsn, abort_time_us }
        }
        other => {
            return Err(pv(format!("unknown pgoutput message type: 0x{other:02x}")));
        }
    };
    r.finish()?;
    Ok(msg)
}
