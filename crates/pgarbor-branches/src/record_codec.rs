//! Binary encode/decode for [`BranchRecord`] (little-endian, versions 1 and 2).
use super::{
    BranchRecord, BranchState, DatabaseRoot, ForkBase, ForkPoint, NamedSnapshot, SnapshotKind,
    FLAG_HAS_PARENT, FLAG_ROOTS_RETAINED, RECORD_FORMAT_VERSION, RECORD_FORMAT_VERSION_V1,
};
use crate::error;
use pgarbor_common::{BranchId, CommitSeq, PageId, PgError, Result};

const FORK_NOT_RECORDED: u8 = 0;
const FORK_RETAINED: u8 = 1;
const FORK_RELEASED: u8 = 2;

/// Fixed-size prefix of a record up to and excluding `name_len` (version..deleted_unix_ms).
const FIXED_PREFIX_LEN: usize = 99;
/// Smallest possible snapshot entry: label_len(2) + root(8) + created_seq(8) + created_unix_ms(8) + kind(1).
const MIN_SNAPSHOT_LEN: usize = 27;
/// One extra-database entry: db_oid(4) + root(8).
const DATABASE_ENTRY_LEN: usize = 12;

impl BranchRecord {
    /// Serialize per the byte format in the module docs: version 2 when a fork point is recorded,
    /// else version 1.
    /// Errors: `validate()` failure → `PgError::internal("invalid branch record: <msg>")`.
    pub fn encode(&self) -> Result<Vec<u8>> {
        if let Some(msg) = self.validate() {
            return Err(PgError::internal(format!("invalid branch record: {msg}")));
        }
        let name_len = u16::try_from(self.name.len())
            .map_err(|_| PgError::internal("invalid branch record: name too long"))?;
        let snapshot_count = u32::try_from(self.snapshots.len())
            .map_err(|_| PgError::internal("invalid branch record: too many snapshots"))?;
        let database_count = u32::try_from(self.extra_databases.len())
            .map_err(|_| PgError::internal("invalid branch record: too many databases"))?;

        let mut out = Vec::with_capacity(
            FIXED_PREFIX_LEN
                + self.name.len()
                + 4
                + self.snapshots.len() * MIN_SNAPSHOT_LEN
                + self.snapshots.iter().map(|s| s.label.len()).sum::<usize>()
                + 4
                + self.extra_databases.len() * DATABASE_ENTRY_LEN,
        );
        let has_forks = self.fork.is_some() || self.snapshots.iter().any(|s| s.fork.is_some());
        out.push(if has_forks { RECORD_FORMAT_VERSION } else { RECORD_FORMAT_VERSION_V1 });
        out.extend_from_slice(&self.id.0);
        out.push(match self.state {
            BranchState::Active => 0,
            BranchState::Deleted => 1,
        });
        let mut flags = 0u8;
        if self.parent.is_some() {
            flags |= FLAG_HAS_PARENT;
        }
        if self.roots_retained {
            flags |= FLAG_ROOTS_RETAINED;
        }
        out.push(flags);
        match self.parent {
            Some(p) => out.extend_from_slice(&p.0),
            None => out.extend_from_slice(&[0u8; 16]),
        }
        out.extend_from_slice(&self.data_root.0.to_le_bytes());
        out.extend_from_slice(&self.created_at_seq.0.to_le_bytes());
        out.extend_from_slice(&self.head_seq.0.to_le_bytes());
        out.extend_from_slice(&self.created_unix_ms.to_le_bytes());
        out.extend_from_slice(&self.updated_unix_ms.to_le_bytes());
        out.extend_from_slice(&self.generation.to_le_bytes());
        out.extend_from_slice(&self.deleted_at_seq.0.to_le_bytes());
        out.extend_from_slice(&self.deleted_unix_ms.to_le_bytes());
        out.extend_from_slice(&name_len.to_le_bytes());
        out.extend_from_slice(self.name.as_bytes());

        out.extend_from_slice(&snapshot_count.to_le_bytes());
        for s in &self.snapshots {
            let label_len = u16::try_from(s.label.len())
                .map_err(|_| PgError::internal("invalid branch record: snapshot label too long"))?;
            out.extend_from_slice(&label_len.to_le_bytes());
            out.extend_from_slice(s.label.as_bytes());
            out.extend_from_slice(&s.root.0.to_le_bytes());
            out.extend_from_slice(&s.created_seq.0.to_le_bytes());
            out.extend_from_slice(&s.created_unix_ms.to_le_bytes());
            out.push(s.kind.to_byte());
        }

        encode_databases(&mut out, database_count, &self.extra_databases);
        if has_forks {
            encode_fork(&mut out, self.fork.as_ref())?;
            for s in &self.snapshots {
                encode_fork(&mut out, s.fork.as_ref())?;
            }
        }
        Ok(out)
    }

    /// Parse per the byte format and decoding rules in the module docs.
    pub fn decode(bytes: &[u8]) -> Result<BranchRecord> {
        let Some(&version) = bytes.first() else {
            return Err(corrupt("empty branch record"));
        };
        if version != RECORD_FORMAT_VERSION_V1 && version != RECORD_FORMAT_VERSION {
            return Err(error::unsupported_record_format(version));
        }
        let mut c = Cursor::new(bytes);
        c.u8()?; // version, already checked
        let id = BranchId(c.array()?);
        let state = match c.u8()? {
            0 => BranchState::Active,
            1 => BranchState::Deleted,
            other => return Err(invalid_record(format!("unknown state {other}"))),
        };
        let flags = c.u8()?;
        if flags & !(FLAG_HAS_PARENT | FLAG_ROOTS_RETAINED) != 0 {
            return Err(invalid_record(format!("unknown flag bits {flags:#04x}")));
        }
        let parent_bytes: [u8; 16] = c.array()?;
        let parent = if flags & FLAG_HAS_PARENT != 0 {
            Some(BranchId(parent_bytes))
        } else if parent_bytes != [0u8; 16] {
            return Err(invalid_record("parent id is set but has_parent flag is clear"));
        } else {
            None
        };
        let roots_retained = flags & FLAG_ROOTS_RETAINED != 0;

        let data_root = PageId(c.u64()?);
        let created_at_seq = CommitSeq(c.u64()?);
        let head_seq = CommitSeq(c.u64()?);
        let created_unix_ms = c.u64()?;
        let updated_unix_ms = c.u64()?;
        let generation = c.u64()?;
        let deleted_at_seq = CommitSeq(c.u64()?);
        let deleted_unix_ms = c.u64()?;

        let name_len = usize::from(c.u16()?);
        let name = utf8_string(c.take(name_len)?, "name is not valid UTF-8")?;

        let snapshot_count = usize::try_from(c.u32()?).unwrap_or(usize::MAX);
        let mut snapshots = Vec::with_capacity(snapshot_count.min(c.remaining() / MIN_SNAPSHOT_LEN));
        for _ in 0..snapshot_count {
            let label_len = usize::from(c.u16()?);
            let label = utf8_string(c.take(label_len)?, "snapshot label is not valid UTF-8")?;
            let root = PageId(c.u64()?);
            let created_seq = CommitSeq(c.u64()?);
            let created_unix_ms = c.u64()?;
            let kind_byte = c.u8()?;
            let kind = SnapshotKind::from_byte(kind_byte)
                .ok_or_else(|| invalid_record(format!("unknown snapshot kind {kind_byte}")))?;
            snapshots.push(NamedSnapshot { label, root, created_seq, created_unix_ms, kind, fork: None });
        }

        let extra_databases = decode_databases(&mut c)?;
        let mut fork = None;
        if version == RECORD_FORMAT_VERSION {
            fork = decode_fork(&mut c)?;
            for s in snapshots.iter_mut() {
                s.fork = decode_fork(&mut c)?;
            }
        }

        if c.remaining() != 0 {
            return Err(invalid_record("trailing bytes after the last field"));
        }

        let record = BranchRecord {
            id,
            name,
            state,
            parent,
            data_root,
            created_at_seq,
            head_seq,
            created_unix_ms,
            updated_unix_ms,
            generation,
            deleted_at_seq,
            deleted_unix_ms,
            roots_retained,
            snapshots,
            extra_databases,
            fork,
        };
        // Rules 4 and 5 (active-with-deletion fields, bad database lists, misplaced fork points).
        if let Some(msg) = record.validate() {
            return Err(invalid_record(msg));
        }
        Ok(record)
    }
}

/// Shorthand used by decoders: XX001 `branch directory is corrupt: <what>`.
pub fn corrupt(what: impl AsRef<str>) -> PgError {
    error::directory_corrupt(what)
}

fn encode_databases(out: &mut Vec<u8>, count: u32, databases: &[DatabaseRoot]) {
    out.extend_from_slice(&count.to_le_bytes());
    for d in databases {
        out.extend_from_slice(&d.db_oid.to_le_bytes());
        out.extend_from_slice(&d.root.0.to_le_bytes());
    }
}

fn decode_databases(c: &mut Cursor<'_>) -> Result<Vec<DatabaseRoot>> {
    let count = usize::try_from(c.u32()?).unwrap_or(usize::MAX);
    let mut out = Vec::with_capacity(count.min(c.remaining() / DATABASE_ENTRY_LEN));
    for _ in 0..count {
        let db_oid = c.u32()?;
        let root = PageId(c.u64()?);
        out.push(DatabaseRoot { db_oid, root });
    }
    Ok(out)
}

fn encode_fork(out: &mut Vec<u8>, fork: Option<&ForkPoint>) -> Result<()> {
    let Some(f) = fork else {
        out.push(FORK_NOT_RECORDED);
        return Ok(());
    };
    out.push(if f.is_retained() { FORK_RETAINED } else { FORK_RELEASED });
    out.extend_from_slice(&f.source.0);
    out.extend_from_slice(&f.seq.0.to_le_bytes());
    out.extend_from_slice(&f.unix_ms.to_le_bytes());
    match &f.base {
        ForkBase::Retained { root, databases } => {
            let count = u32::try_from(databases.len())
                .map_err(|_| PgError::internal("invalid branch record: too many databases"))?;
            out.extend_from_slice(&root.0.to_le_bytes());
            encode_databases(out, count, databases);
        }
        ForkBase::Released { released_unix_ms } => out.extend_from_slice(&released_unix_ms.to_le_bytes()),
    }
    Ok(())
}

fn decode_fork(c: &mut Cursor<'_>) -> Result<Option<ForkPoint>> {
    let tag = c.u8()?;
    if tag == FORK_NOT_RECORDED {
        return Ok(None);
    }
    if tag != FORK_RETAINED && tag != FORK_RELEASED {
        return Err(invalid_record(format!("unknown fork point tag {tag}")));
    }
    let source = BranchId(c.array()?);
    let seq = CommitSeq(c.u64()?);
    let unix_ms = c.u64()?;
    let base = if tag == FORK_RETAINED {
        ForkBase::Retained { root: PageId(c.u64()?), databases: decode_databases(c)? }
    } else {
        ForkBase::Released { released_unix_ms: c.u64()? }
    };
    Ok(Some(ForkPoint { source, seq, unix_ms, base }))
}

/// XX001 `branch directory is corrupt: invalid branch record: <what>`.
fn invalid_record(what: impl AsRef<str>) -> PgError {
    corrupt(format!("invalid branch record: {}", what.as_ref()))
}

fn truncated() -> PgError {
    corrupt("truncated branch record")
}

fn utf8_string(bytes: &[u8], what: &str) -> Result<String> {
    std::str::from_utf8(bytes).map(str::to_owned).map_err(|_| invalid_record(what))
}

/// Bounds-checked little-endian reader. Never indexes; every short read is XX001.
struct Cursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(buf: &'a [u8]) -> Cursor<'a> {
        Cursor { buf, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let buf: &'a [u8] = self.buf;
        let end = self.pos.checked_add(n).ok_or_else(truncated)?;
        let slice = buf.get(self.pos..end).ok_or_else(truncated)?;
        self.pos = end;
        Ok(slice)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        let slice = self.take(N)?;
        <[u8; N]>::try_from(slice).map_err(|_| truncated())
    }

    fn u8(&mut self) -> Result<u8> {
        let [b] = self.array::<1>()?;
        Ok(b)
    }

    fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.array()?))
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.array()?))
    }
}
