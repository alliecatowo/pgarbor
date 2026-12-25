//! PostgreSQL 18.7 `pgoutput` binary logical replication wire codec
//! (`src/backend/replication/pgoutput/pgoutput.c`, `src/backend/replication/logical/proto.c`,
//! `docs/design/next-generation.md` §6, R3/R4).
//!
//! Encodes (publisher) and decodes (subscriber) all `pgoutput` v1-v4 protocol messages with
//! strict bounds validation (`08P01 PROTOCOL_VIOLATION` on any malformed frame) and zero panics.

use std::collections::BTreeMap;

use pgarbor_common::{Oid, PgError, Result, SqlState};

use crate::buf::MsgReader;

/// Maximum number of columns allowed in a single Relation or TupleData message (PG `MaxHeapAttributeNumber`).
pub const MAX_COLUMNS: usize = 1600;

/// Maximum length of a single text/binary column value or message content (256 MiB).
pub const MAX_PAYLOAD_BYTES: usize = 256 * 1024 * 1024;

/// Minimum and maximum supported `pgoutput` protocol versions (PostgreSQL 18.7).
pub const MIN_PROTO_VERSION: u32 = 1;
pub const MAX_PROTO_VERSION: u32 = 4;

// Message type tags from PostgreSQL `logical/proto.c`.
pub const TAG_BEGIN: u8 = b'B';
pub const TAG_COMMIT: u8 = b'C';
pub const TAG_ORIGIN: u8 = b'O';
pub const TAG_RELATION: u8 = b'R';
pub const TAG_TYPE: u8 = b'Y';
pub const TAG_INSERT: u8 = b'I';
pub const TAG_UPDATE: u8 = b'U';
pub const TAG_DELETE: u8 = b'D';
pub const TAG_TRUNCATE: u8 = b'T';
pub const TAG_MESSAGE: u8 = b'M';
pub const TAG_STREAM_START: u8 = b'S';
pub const TAG_STREAM_STOP: u8 = b'E';
pub const TAG_STREAM_COMMIT: u8 = b'c';
pub const TAG_STREAM_ABORT: u8 = b'A';

// Truncate option flag bits.
pub const TRUNCATE_CASCADE: u8 = 0x01;
pub const TRUNCATE_RESTART_IDENTITY: u8 = 0x02;

// Relation column flag bits.
pub const COL_FLAG_KEY: u8 = 0x01;

// Logical message flag bits.
pub const MESSAGE_TRANSACTIONAL: u8 = 0x01;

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

/// Streaming mode option for `pgoutput`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StreamingMode {
    #[default]
    Off,
    On,
    Parallel,
}

impl StreamingMode {
    pub fn as_str(self) -> &'static str {
        match self {
            StreamingMode::Off => "off",
            StreamingMode::On => "on",
            StreamingMode::Parallel => "parallel",
        }
    }

    pub fn is_enabled(self) -> bool {
        self != StreamingMode::Off
    }
}

/// Origin filtering mode for `pgoutput` (PG 16+ `origin` parameter).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OriginMode {
    #[default]
    Any,
    None,
}

impl OriginMode {
    pub fn as_str(self) -> &'static str {
        match self {
            OriginMode::Any => "any",
            OriginMode::None => "none",
        }
    }
}

/// Negotiated `pgoutput` plugin options from `START_REPLICATION ... (...)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PgOutputOptions {
    pub proto_version: u32,
    pub publication_names: Vec<String>,
    pub binary: bool,
    pub streaming: StreamingMode,
    pub messages: bool,
    pub two_phase: bool,
    pub origin: OriginMode,
}

impl Default for PgOutputOptions {
    fn default() -> Self {
        Self {
            proto_version: 1,
            publication_names: Vec::new(),
            binary: false,
            streaming: StreamingMode::Off,
            messages: false,
            two_phase: false,
            origin: OriginMode::Any,
        }
    }
}

impl PgOutputOptions {
    /// Parse `pgoutput` key/value options per PostgreSQL `parse_output_parameters`.
    pub fn parse(pairs: &[(String, String)]) -> Result<Self> {
        let mut opts = Self::default();
        let mut saw_version = false;
        let mut saw_pubs = false;
        for (key, value) in pairs {
            match key.to_ascii_lowercase().as_str() {
                "proto_version" => {
                    let v = value.parse::<u32>().map_err(|_| {
                        PgError::new(
                            SqlState::INVALID_PARAMETER_VALUE,
                            format!("could not parse value \"{value}\" for parameter \"proto_version\""),
                        )
                    })?;
                    if !(MIN_PROTO_VERSION..=MAX_PROTO_VERSION).contains(&v) {
                        return Err(PgError::new(
                            SqlState::FEATURE_NOT_SUPPORTED,
                            format!(
                                "unsupported proto_version \"{v}\": supported versions are {MIN_PROTO_VERSION} to {MAX_PROTO_VERSION}"
                            ),
                        ));
                    }
                    opts.proto_version = v;
                    saw_version = true;
                }
                "publication_names" => {
                    let names: Vec<String> = value
                        .split(',')
                        .map(|s| s.trim().trim_matches('"').to_owned())
                        .filter(|s| !s.is_empty())
                        .collect();
                    if names.is_empty() {
                        return Err(PgError::new(
                            SqlState::INVALID_PARAMETER_VALUE,
                            "publication_names option requires at least one publication name",
                        ));
                    }
                    opts.publication_names = names;
                    saw_pubs = true;
                }
                "binary" => opts.binary = parse_bool_opt("binary", value)?,
                "messages" => opts.messages = parse_bool_opt("messages", value)?,
                "two_phase" => opts.two_phase = parse_bool_opt("two_phase", value)?,
                "streaming" => {
                    opts.streaming = match value.trim().to_ascii_lowercase().as_str() {
                        "false" | "off" | "no" | "0" => StreamingMode::Off,
                        "true" | "on" | "yes" | "1" => StreamingMode::On,
                        "parallel" => StreamingMode::Parallel,
                        _ => {
                            return Err(PgError::new(
                                SqlState::INVALID_PARAMETER_VALUE,
                                format!("invalid value \"{value}\" for option \"streaming\""),
                            ));
                        }
                    };
                }
                "origin" => {
                    opts.origin = match value.trim().to_ascii_lowercase().as_str() {
                        "any" => OriginMode::Any,
                        "none" => OriginMode::None,
                        _ => {
                            return Err(PgError::new(
                                SqlState::INVALID_PARAMETER_VALUE,
                                format!("invalid value \"{value}\" for option \"origin\""),
                            )
                            .with_hint("Valid values are \"any\" and \"none\"."));
                        }
                    };
                }
                other => {
                    return Err(PgError::new(
                        SqlState::INVALID_PARAMETER_VALUE,
                        format!("unrecognized pgoutput option \"{other}\""),
                    ));
                }
            }
        }
        if !saw_version {
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                "proto_version option must be specified",
            ));
        }
        if !saw_pubs {
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                "publication_names option must be specified",
            ));
        }
        if opts.streaming.is_enabled() && opts.proto_version < 2 {
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                "streaming requires proto_version >= 2",
            ));
        }
        if opts.streaming == StreamingMode::Parallel && opts.proto_version < 4 {
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                "streaming = parallel requires proto_version >= 4",
            ));
        }
        Ok(opts)
    }

    /// Format options back to `START_REPLICATION ... (...)` key/value pairs.
    pub fn to_kv_pairs(&self) -> Vec<(String, String)> {
        let mut pairs = vec![
            ("proto_version".to_owned(), self.proto_version.to_string()),
            ("publication_names".to_owned(), self.publication_names.join(",")),
        ];
        if self.binary {
            pairs.push(("binary".to_owned(), "true".to_owned()));
        }
        if self.streaming != StreamingMode::Off {
            pairs.push(("streaming".to_owned(), self.streaming.as_str().to_owned()));
        }
        if self.messages {
            pairs.push(("messages".to_owned(), "true".to_owned()));
        }
        if self.two_phase {
            pairs.push(("two_phase".to_owned(), "true".to_owned()));
        }
        if self.origin != OriginMode::Any {
            pairs.push(("origin".to_owned(), self.origin.as_str().to_owned()));
        }
        pairs
    }
}

fn parse_bool_opt(name: &str, value: &str) -> Result<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "on" | "yes" | "1" | "t" => Ok(true),
        "false" | "off" | "no" | "0" | "f" => Ok(false),
        _ => Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("invalid boolean value \"{value}\" for option \"{name}\""),
        )),
    }
}

/// Column definition inside a `pgoutput` Relation (`R`) message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PgOutputColumn {
    /// Bit `0x01` = column is part of the replica identity key.
    pub flags: u8,
    pub name: String,
    pub type_oid: Oid,
    pub type_mod: i32,
}

impl PgOutputColumn {
    pub fn is_key(&self) -> bool {
        (self.flags & COL_FLAG_KEY) != 0
    }
}

/// Relation schema metadata (`R` message).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PgOutputRelation {
    pub rel_id: Oid,
    /// Schema name (`""` represents `pg_catalog` on the wire).
    pub namespace: String,
    pub name: String,
    /// Replica identity byte (`b'd'`, `b'n'`, `b'f'`, `b'i'`).
    pub replica_identity: u8,
    pub columns: Vec<PgOutputColumn>,
}

impl PgOutputRelation {
    /// Return `"pg_catalog"` when the wire namespace is empty.
    pub fn resolved_namespace(&self) -> &str {
        if self.namespace.is_empty() {
            "pg_catalog"
        } else {
            &self.namespace
        }
    }
}

/// Single column value in `pgoutput` `TupleData`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PgOutputTupleValue {
    /// `'n'` — SQL NULL.
    Null,
    /// `'u'` — unchanged TOASTed value (only in UPDATE new tuple).
    UnchangedToast,
    /// `'t'` — UTF-8 text representation.
    Text(String),
    /// `'b'` — binary `typsend` representation.
    Binary(Vec<u8>),
}

/// Decoded `pgoutput` protocol message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PgOutputMessage {
    Begin {
        final_lsn: u64,
        commit_time_us: i64,
        xid: u32,
    },
    Commit {
        flags: u8,
        commit_lsn: u64,
        end_lsn: u64,
        commit_time_us: i64,
    },
    Origin {
        origin_lsn: u64,
        origin_name: String,
    },
    Relation {
        stream_xid: Option<u32>,
        relation: PgOutputRelation,
    },
    Type {
        stream_xid: Option<u32>,
        type_oid: Oid,
        namespace: String,
        name: String,
    },
    Insert {
        stream_xid: Option<u32>,
        rel_id: Oid,
        new_tuple: Vec<PgOutputTupleValue>,
    },
    Update {
        stream_xid: Option<u32>,
        rel_id: Oid,
        old_key: Option<Vec<PgOutputTupleValue>>,
        old_tuple: Option<Vec<PgOutputTupleValue>>,
        new_tuple: Vec<PgOutputTupleValue>,
    },
    Delete {
        stream_xid: Option<u32>,
        rel_id: Oid,
        old_key: Option<Vec<PgOutputTupleValue>>,
        old_tuple: Option<Vec<PgOutputTupleValue>>,
    },
    Truncate {
        stream_xid: Option<u32>,
        options: u8,
        rel_ids: Vec<Oid>,
    },
    Message {
        stream_xid: Option<u32>,
        flags: u8,
        lsn: u64,
        prefix: String,
        content: Vec<u8>,
    },
    StreamStart {
        xid: u32,
        first_segment: bool,
    },
    StreamStop,
    StreamCommit {
        xid: u32,
        flags: u8,
        commit_lsn: u64,
        end_lsn: u64,
        commit_time_us: i64,
    },
    StreamAbort {
        xid: u32,
        subxact_xid: u32,
        /// Present only in `proto_version >= 4`.
        abort_lsn: Option<u64>,
        /// Present only in `proto_version >= 4`.
        abort_time_us: Option<i64>,
    },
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
            put_i16(&mut out, relation.columns.len() as i16);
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
            if proto_version >= 4 {
                if let (Some(lsn), Some(ts)) = (abort_lsn, abort_time_us) {
                    put_u64(&mut out, *lsn);
                    put_i64(&mut out, *ts);
                }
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

/// Stateful publisher encoder that tracks sent relation schemas and applies `origin = 'none'`.
#[derive(Clone, Debug)]
pub struct PgOutputEncoder {
    options: PgOutputOptions,
    sent_relations: BTreeMap<Oid, PgOutputRelation>,
}

impl PgOutputEncoder {
    pub fn new(options: PgOutputOptions) -> Self {
        Self { options, sent_relations: BTreeMap::new() }
    }

    pub fn options(&self) -> &PgOutputOptions {
        &self.options
    }

    /// Returns true if a transaction with `origin_name` should be emitted under `options.origin`.
    pub fn should_publish_origin(&self, origin_name: Option<&str>) -> bool {
        match self.options.origin {
            OriginMode::Any => true,
            OriginMode::None => origin_name.is_none(),
        }
    }

    /// Clear cached relation schemas (e.g. after catalog invalidation or reconnect).
    pub fn reset_schema_cache(&mut self) {
        self.sent_relations.clear();
    }

    /// Encode a Relation message only if not yet sent or if the schema changed.
    pub fn encode_relation_if_changed(&mut self, relation: PgOutputRelation) -> Result<Option<Vec<u8>>> {
        if self.sent_relations.get(&relation.rel_id) == Some(&relation) {
            return Ok(None);
        }
        let encoded = encode_message(
            &PgOutputMessage::Relation { stream_xid: None, relation: relation.clone() },
            self.options.proto_version,
        )?;
        self.sent_relations.insert(relation.rel_id, relation);
        Ok(Some(encoded))
    }

    /// Encode any single `pgoutput` message using the negotiated `proto_version`.
    pub fn encode(&self, msg: &PgOutputMessage) -> Result<Vec<u8>> {
        encode_message(msg, self.options.proto_version)
    }
}

/// Stateful subscriber decoder that tracks streaming state across `StreamStart`/`StreamStop`.
#[derive(Clone, Debug)]
pub struct PgOutputDecoder {
    proto_version: u32,
    in_stream: bool,
    current_stream_xid: Option<u32>,
}

impl PgOutputDecoder {
    pub fn new(proto_version: u32) -> Result<Self> {
        if !(MIN_PROTO_VERSION..=MAX_PROTO_VERSION).contains(&proto_version) {
            return Err(PgError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                format!("unsupported pgoutput proto_version {proto_version}"),
            ));
        }
        Ok(Self { proto_version, in_stream: false, current_stream_xid: None })
    }

    pub fn in_stream(&self) -> bool {
        self.in_stream
    }

    pub fn current_stream_xid(&self) -> Option<u32> {
        self.current_stream_xid
    }

    pub fn decode(&mut self, data: &[u8]) -> Result<PgOutputMessage> {
        let msg = decode_message(data, self.proto_version, self.in_stream)?;
        match &msg {
            PgOutputMessage::StreamStart { xid, .. } => {
                self.in_stream = true;
                self.current_stream_xid = Some(*xid);
            }
            PgOutputMessage::StreamStop => {
                self.in_stream = false;
                self.current_stream_xid = None;
            }
            _ => {}
        }
        Ok(msg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_relation() -> PgOutputRelation {
        PgOutputRelation {
            rel_id: 16384,
            namespace: "public".to_owned(),
            name: "items".to_owned(),
            replica_identity: b'd',
            columns: vec![
                PgOutputColumn { flags: COL_FLAG_KEY, name: "id".to_owned(), type_oid: 23, type_mod: -1 },
                PgOutputColumn { flags: 0, name: "body".to_owned(), type_oid: 25, type_mod: -1 },
                PgOutputColumn { flags: 0, name: "raw".to_owned(), type_oid: 17, type_mod: -1 },
            ],
        }
    }

    #[test]
    fn roundtrip_all_v1_messages() {
        let messages = vec![
            PgOutputMessage::Begin { final_lsn: 0x2000, commit_time_us: 123_456_789, xid: 42 },
            PgOutputMessage::Origin { origin_lsn: 0x1000, origin_name: "pg_16400".to_owned() },
            PgOutputMessage::Relation { stream_xid: None, relation: sample_relation() },
            PgOutputMessage::Type {
                stream_xid: None,
                type_oid: 16390,
                namespace: "public".to_owned(),
                name: "mood".to_owned(),
            },
            PgOutputMessage::Insert {
                stream_xid: None,
                rel_id: 16384,
                new_tuple: vec![
                    PgOutputTupleValue::Text("1".to_owned()),
                    PgOutputTupleValue::Text("hello".to_owned()),
                    PgOutputTupleValue::Null,
                ],
            },
            PgOutputMessage::Update {
                stream_xid: None,
                rel_id: 16384,
                old_key: Some(vec![PgOutputTupleValue::Text("1".to_owned())]),
                old_tuple: None,
                new_tuple: vec![
                    PgOutputTupleValue::Text("1".to_owned()),
                    PgOutputTupleValue::UnchangedToast,
                    PgOutputTupleValue::Binary(vec![0xde, 0xad, 0xbe, 0xef]),
                ],
            },
            PgOutputMessage::Delete {
                stream_xid: None,
                rel_id: 16384,
                old_key: None,
                old_tuple: Some(vec![
                    PgOutputTupleValue::Text("1".to_owned()),
                    PgOutputTupleValue::Text("hello".to_owned()),
                    PgOutputTupleValue::Null,
                ]),
            },
            PgOutputMessage::Truncate {
                stream_xid: None,
                options: TRUNCATE_CASCADE | TRUNCATE_RESTART_IDENTITY,
                rel_ids: vec![16384, 16385],
            },
            PgOutputMessage::Message {
                stream_xid: None,
                flags: MESSAGE_TRANSACTIONAL,
                lsn: 0x2000,
                prefix: "app.audit".to_owned(),
                content: b"payload".to_vec(),
            },
            PgOutputMessage::Commit {
                flags: 0,
                commit_lsn: 0x2000,
                end_lsn: 0x3000,
                commit_time_us: 123_456_799,
            },
        ];
        for msg in messages {
            let bytes = encode_message(&msg, 1).unwrap();
            let decoded = decode_message(&bytes, 1, false).unwrap();
            assert_eq!(decoded, msg);
        }
    }

    #[test]
    fn roundtrip_streaming_v4_messages() {
        let mut dec = PgOutputDecoder::new(4).unwrap();
        let start = PgOutputMessage::StreamStart { xid: 99, first_segment: true };
        let rel = PgOutputMessage::Relation { stream_xid: Some(99), relation: sample_relation() };
        let ins = PgOutputMessage::Insert {
            stream_xid: Some(99),
            rel_id: 16384,
            new_tuple: vec![PgOutputTupleValue::Text("7".to_owned())],
        };
        let stop = PgOutputMessage::StreamStop;
        let abort = PgOutputMessage::StreamAbort {
            xid: 99,
            subxact_xid: 100,
            abort_lsn: Some(0x5000),
            abort_time_us: Some(555),
        };
        assert_eq!(dec.decode(&encode_message(&start, 4).unwrap()).unwrap(), start);
        assert!(dec.in_stream());
        assert_eq!(dec.decode(&encode_message(&rel, 4).unwrap()).unwrap(), rel);
        assert_eq!(dec.decode(&encode_message(&ins, 4).unwrap()).unwrap(), ins);
        assert_eq!(dec.decode(&encode_message(&stop, 4).unwrap()).unwrap(), stop);
        assert!(!dec.in_stream());
        assert_eq!(dec.decode(&encode_message(&abort, 4).unwrap()).unwrap(), abort);
    }

    #[test]
    fn options_and_origin_filter() {
        let pairs = vec![
            ("proto_version".to_owned(), "4".to_owned()),
            ("publication_names".to_owned(), "pub_a, pub_b".to_owned()),
            ("streaming".to_owned(), "parallel".to_owned()),
            ("origin".to_owned(), "none".to_owned()),
            ("binary".to_owned(), "true".to_owned()),
        ];
        let opts = PgOutputOptions::parse(&pairs).unwrap();
        assert_eq!(opts.publication_names, vec!["pub_a", "pub_b"]);
        assert_eq!(opts.streaming, StreamingMode::Parallel);
        assert_eq!(opts.origin, OriginMode::None);
        assert!(opts.binary);

        let mut enc = PgOutputEncoder::new(opts);
        assert!(enc.should_publish_origin(None));
        assert!(!enc.should_publish_origin(Some("pg_16400")));
        assert!(enc.encode_relation_if_changed(sample_relation()).unwrap().is_some());
        assert!(enc.encode_relation_if_changed(sample_relation()).unwrap().is_none());
    }

    #[test]
    fn rejects_malformed_frames() {
        assert_eq!(decode_message(&[], 1, false).unwrap_err().sqlstate.code(), "08P01");
        assert_eq!(decode_message(b"Z\x00", 1, false).unwrap_err().sqlstate.code(), "08P01");
        assert_eq!(decode_message(b"B\x00\x00", 1, false).unwrap_err().sqlstate.code(), "08P01");
        let bad_insert = b"I\x00\x00\x40\x00X\x00\x00";
        assert_eq!(decode_message(bad_insert, 1, false).unwrap_err().sqlstate.code(), "08P01");
    }
}
