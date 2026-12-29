//! Binary codec for two-phase commit prepared transaction records.
//!
//! The record, little-endian, in field order. It starts with the format byte, the branch and the database
//! (`pgarbor_branches::directory::require_no_prepared` reads the branch).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Bound;

use pgarbor_common::{BranchId, PgError, Result, SqlState, TxnId};

use super::{PreparedInfo, Record, MAX_MARK_SPAN};
use crate::later::StorageChange;
use crate::locks::{LockMode, LockTag};
use crate::rowmarks::{EndedRun, Marked, StorageKey};
use crate::ssi::{KeyRange, PreparedReads};
use crate::txn::GuardedWrite;
use crate::types::{IsolationLevel, SubXactId};
use crate::versions::{NewStorage, TxnVersions};

const FORMAT_V1: u8 = 1;
const FORMAT: u8 = 2;

struct Out(Vec<u8>);

impl Out {
    fn u8(&mut self, v: u8) { self.0.push(v); }
    fn u32(&mut self, v: u32) { self.0.extend_from_slice(&v.to_le_bytes()); }
    fn u64(&mut self, v: u64) { self.0.extend_from_slice(&v.to_le_bytes()); }
    fn len(&mut self, v: usize) -> Result<()> {
        let v = u32::try_from(v).map_err(|_| {
            PgError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, "two-phase state file maximum length exceeded")
        })?;
        self.u32(v);
        Ok(())
    }
    fn bytes(&mut self, v: &[u8]) -> Result<()> { self.len(v.len())?; self.0.extend_from_slice(v); Ok(()) }
    fn optional(&mut self, v: Option<&[u8]>) -> Result<()> {
        self.u8(u8::from(v.is_some()));
        v.map_or(Ok(()), |v| self.bytes(v))
    }
    fn bound(&mut self, bound: &Bound<Vec<u8>>) -> Result<()> {
        match bound {
            Bound::Unbounded => self.u8(0),
            Bound::Included(key) => {
                self.u8(1);
                self.bytes(key)?;
            }
            Bound::Excluded(key) => {
                self.u8(2);
                self.bytes(key)?;
            }
        }
        Ok(())
    }
    fn tag(&mut self, tag: &LockTag) -> Result<()> {
        match tag {
            LockTag::Relation { branch, database, relid } => {
                self.u8(0);
                self.0.extend_from_slice(&branch.0);
                self.u32(*database);
                self.u32(*relid);
            }
            LockTag::Key { branch, database, key } => {
                self.u8(1);
                self.0.extend_from_slice(&branch.0);
                self.u32(*database);
                self.bytes(key)?;
            }
            LockTag::Advisory { branch, database, key1, key2, field4 } => {
                self.u8(2);
                self.0.extend_from_slice(&branch.0);
                self.u32(*database);
                self.u32(*key1);
                self.u32(*key2);
                self.u32(u32::from(*field4));
            }
            LockTag::Object { branch, database, classid, objid, objsubid } => {
                self.u8(3);
                self.0.extend_from_slice(&branch.0);
                self.u32(*database);
                self.u32(*classid);
                self.u32(*objid);
                self.u32(*objsubid as u32);
            }
            LockTag::VirtualTransaction { .. } | LockTag::SpeculativeToken { .. } => {
                return Err(PgError::internal("a transaction's own lock cannot be stored"));
            }
        }
        Ok(())
    }
    fn mode(&mut self, mode: LockMode) {
        let at = MODES.iter().position(|m| *m == mode).unwrap_or(0);
        self.u8(at as u8);
    }
    fn storage_key(&mut self, key: &StorageKey) {
        self.0.extend_from_slice(&key.branch.0);
        self.u32(key.database);
        self.u32(key.relid);
        self.u64(key.storage);
    }
    fn runs(&mut self, runs: &[EndedRun]) -> Result<()> {
        self.len(runs.len())?;
        for run in runs {
            self.u64(run.xid);
            self.storage_key(&run.key);
            self.u64(run.first);
            self.u64(run.last);
        }
        Ok(())
    }
}

const MODES: [LockMode; 12] = [
    LockMode::AccessShare,
    LockMode::RowShare,
    LockMode::RowExclusive,
    LockMode::ShareUpdateExclusive,
    LockMode::Share,
    LockMode::ShareRowExclusive,
    LockMode::Exclusive,
    LockMode::AccessExclusive,
    LockMode::ForKeyShare,
    LockMode::ForShare,
    LockMode::ForNoKeyUpdate,
    LockMode::ForUpdate,
];

pub(super) fn corrupted() -> PgError {
    PgError::corruption("corrupted record of a prepared transaction")
}

struct In<'a>(&'a [u8]);

impl<'a> In<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let (head, rest) = self.0.split_at_checked(n).ok_or_else(corrupted)?;
        self.0 = rest;
        Ok(head)
    }
    fn u8(&mut self) -> Result<u8> { Ok(*self.take(1)?.first().ok_or_else(corrupted)?) }
    fn u32(&mut self) -> Result<u32> { Ok(u32::from_le_bytes(self.take(4)?.try_into().map_err(|_| corrupted())?)) }
    fn u64(&mut self) -> Result<u64> { Ok(u64::from_le_bytes(self.take(8)?.try_into().map_err(|_| corrupted())?)) }
    fn many<T>(&mut self, mut one: impl FnMut(&mut Self) -> Result<T>) -> Result<Vec<T>> {
        let n = self.u32()?;
        let mut out = Vec::new();
        for _ in 0..n {
            out.push(one(self)?);
        }
        Ok(out)
    }
    fn bytes(&mut self) -> Result<Vec<u8>> {
        let n = self.u32()? as usize;
        Ok(self.take(n)?.to_vec())
    }
    fn bound(&mut self) -> Result<Bound<Vec<u8>>> {
        match self.u8()? {
            0 => Ok(Bound::Unbounded),
            1 => Ok(Bound::Included(self.bytes()?)),
            2 => Ok(Bound::Excluded(self.bytes()?)),
            _ => Err(corrupted()),
        }
    }
    fn optional(&mut self) -> Result<Option<Vec<u8>>> {
        match self.u8()? {
            0 => Ok(None),
            _ => self.bytes().map(Some),
        }
    }
    fn branch(&mut self) -> Result<BranchId> {
        Ok(BranchId(self.take(16)?.try_into().map_err(|_| corrupted())?))
    }
    fn tag(&mut self) -> Result<LockTag> {
        let kind = self.u8()?;
        let (branch, database) = (self.branch()?, self.u32()?);
        Ok(match kind {
            0 => LockTag::Relation { branch, database, relid: self.u32()? },
            1 => LockTag::Key { branch, database, key: self.bytes()? },
            2 => {
                let (key1, key2) = (self.u32()?, self.u32()?);
                let field4 = u16::try_from(self.u32()?).map_err(|_| corrupted())?;
                LockTag::Advisory { branch, database, key1, key2, field4 }
            }
            3 => {
                let (classid, objid) = (self.u32()?, self.u32()?);
                LockTag::Object { branch, database, classid, objid, objsubid: self.u32()? as i32 }
            }
            _ => return Err(corrupted()),
        })
    }
    fn mode(&mut self) -> Result<LockMode> {
        MODES.get(usize::from(self.u8()?)).copied().ok_or_else(corrupted)
    }
    fn storage_key(&mut self) -> Result<StorageKey> {
        Ok(StorageKey { branch: self.branch()?, database: self.u32()?, relid: self.u32()?, storage: self.u64()? })
    }
    fn runs(&mut self) -> Result<Vec<EndedRun>> {
        self.many(|r| Ok(EndedRun { xid: r.u64()?, key: r.storage_key()?, first: r.u64()?, last: r.u64()? }))
    }
}

fn isolation_code(level: IsolationLevel) -> u8 {
    match level {
        IsolationLevel::ReadUncommitted => 0,
        IsolationLevel::ReadCommitted => 1,
        IsolationLevel::RepeatableRead => 2,
        IsolationLevel::Serializable => 3,
    }
}

pub(super) fn encode(r: &Record) -> Result<Vec<u8>> {
    let mut o = Out(vec![FORMAT]);
    o.0.extend_from_slice(&r.info.branch.0);
    o.u32(r.info.database);
    o.u32(r.info.owner);
    o.u64(r.info.xid);
    o.u64(r.info.prepared_unix_us);
    o.u64(r.id.0);
    o.u64(r.generation);
    o.u8(isolation_code(r.isolation));
    o.len(r.locks.len())?;
    for (tag, mode, subxact) in &r.locks {
        o.tag(tag)?;
        o.mode(*mode);
        o.u32(subxact.0);
    }
    o.len(r.overlay.len())?;
    for (key, value) in &r.overlay {
        o.bytes(key)?;
        o.optional(value.as_deref())?;
    }
    o.len(r.guarded.len())?;
    for write in &r.guarded {
        o.bytes(&write.key)?;
        o.optional(write.value.as_deref())?;
        let base = write.base.as_deref().unwrap_or_default();
        o.len(base.len())?;
        for (key, before) in write.unchanged.iter().zip(base) {
            o.bytes(key)?;
            o.optional(before.as_deref())?;
        }
    }
    let v = &r.versions;
    o.u32(v.command);
    o.len(v.sub_xids.len())?;
    for (subxact, xid) in &v.sub_xids {
        o.u32(*subxact);
        o.u64(*xid);
    }
    o.len(v.own.len())?;
    v.own.iter().for_each(|x| o.u64(*x));
    o.runs(&v.ended)?;
    o.runs(&v.moved_away)?;
    o.runs(&v.rekeyed)?;
    o.len(v.storages.len())?;
    for (relid, new) in &v.storages {
        o.u32(*relid);
        o.u64(new.id);
        o.u64(new.next);
    }
    o.len(v.moved.len())?;
    v.moved.iter().for_each(|relid| o.u32(*relid));
    o.len(r.marks.len())?;
    for m in &r.marks {
        o.storage_key(&m.key);
        o.u64(m.first);
        o.u64(m.last);
        o.u64(m.xid);
        o.mode(m.mode);
        o.u8(u8::from(m.ended.is_some()));
        o.u32(m.ended.unwrap_or(0));
    }
    o.len(r.announced.len())?;
    for (tag, subxact, item, value) in &r.announced {
        o.tag(tag)?;
        o.u32(subxact.0);
        o.u64(*item);
        o.bytes(value)?;
    }
    o.len(r.storage_changes.len())?;
    for (subxact, relid, change) in &r.storage_changes {
        o.u32(subxact.0);
        o.u32(*relid);
        o.u8(u8::from(*change == StorageChange::Frozen));
    }
    o.len(r.counters.len())?;
    for (relid, rowid, slot) in &r.counters {
        o.u32(*relid);
        o.u64(*rowid);
        o.u64(*slot);
    }
    o.u32(r.next_oid.unwrap_or(0));
    let c = &r.conflicts;
    o.len(c.reads.len())?;
    for range in &c.reads {
        o.bound(&range.lo)?;
        o.bound(&range.hi)?;
    }
    o.len(c.writes.len())?;
    for key in &c.writes {
        o.bytes(key)?;
    }
    o.len(c.searched.len())?;
    c.searched.iter().for_each(|index| o.u32(*index));
    o.len(c.keyed.len())?;
    c.keyed.iter().for_each(|index| o.u32(*index));
    o.len(r.range_deletes.len())?;
    for (start, end) in &r.range_deletes {
        o.bytes(start)?;
        o.bytes(end)?;
    }
    o.u64(r.features);
    Ok(o.0)
}

pub(super) fn decode(gid: &str, bytes: &[u8]) -> Result<Record> {
    let mut i = In(bytes);
    let version = i.u8()?;
    if version != FORMAT_V1 && version != FORMAT {
        return Err(corrupted());
    }
    let (branch, database, owner) = (i.branch()?, i.u32()?, i.u32()?);
    let (xid, prepared_unix_us) = (i.u64()?, i.u64()?);
    let info = PreparedInfo { gid: gid.to_string(), xid, prepared_unix_us, owner, database, branch };
    let (id, generation) = (TxnId(i.u64()?), i.u64()?);
    let isolation = match i.u8()? {
        0 => IsolationLevel::ReadUncommitted,
        1 => IsolationLevel::ReadCommitted,
        2 => IsolationLevel::RepeatableRead,
        3 => IsolationLevel::Serializable,
        _ => return Err(corrupted()),
    };
    let locks = i.many(|r| Ok((r.tag()?, r.mode()?, SubXactId(r.u32()?))))?;
    let overlay = i.many(|r| Ok((r.bytes()?, r.optional()?)))?;
    let guarded = i.many(|r| {
        let (key, value) = (r.bytes()?, r.optional()?);
        let (unchanged, base): (Vec<_>, Vec<_>) = r.many(|r| Ok((r.bytes()?, r.optional()?)))?.into_iter().unzip();
        Ok(GuardedWrite { key, value, unchanged, base: Some(base) })
    })?;
    let versions = TxnVersions {
        command: i.u32()?,
        sub_xids: i.many(|r| Ok((r.u32()?, r.u64()?)))?.into_iter().collect::<BTreeMap<_, _>>(),
        own: i.many(In::u64)?.into_iter().collect::<BTreeSet<_>>(),
        ended: i.runs()?,
        moved_away: i.runs()?,
        rekeyed: i.runs()?,
        storages: i
            .many(|r| Ok((r.u32()?, NewStorage { id: r.u64()?, next: r.u64()?, fill: Default::default() })))?
            .into_iter()
            .collect(),
        // Forgotten by a restart: its line pointers stay until VACUUM.
        heap_only: Default::default(),
        // No trigger runs when a transaction is prepared.
        pinned: Default::default(),
        moved: i.many(In::u32)?.into_iter().collect(),
        command_used: false,
        combos: HashMap::new(),
    };
    let marks = i.many(|r| {
        let (key, first, last, xid, mode) = (r.storage_key()?, r.u64()?, r.u64()?, r.u64()?, r.mode()?);
        if first > last || (last - first) >= MAX_MARK_SPAN {
            return Err(corrupted());
        }
        let (ended, cid) = (r.u8()? != 0, r.u32()?);
        Ok(Marked { key, first, last, xid, mode, ended: ended.then_some(cid) })
    })?;
    let announced = i.many(|r| Ok((r.tag()?, SubXactId(r.u32()?), r.u64()?, r.bytes()?)))?;
    let storage_changes = i.many(|r| {
        let (subxact, relid) = (SubXactId(r.u32()?), r.u32()?);
        let change = if r.u8()? == 0 { StorageChange::Emptied } else { StorageChange::Frozen };
        Ok((subxact, relid, change))
    })?;
    let counters = i.many(|r| Ok((r.u32()?, r.u64()?, r.u64()?)))?;
    let next_oid = Some(i.u32()?).filter(|o| *o != 0);
    let conflicts = PreparedReads {
        reads: i.many(|r| Ok(KeyRange { lo: r.bound()?, hi: r.bound()? }))?,
        writes: i.many(In::bytes)?.into_iter().collect(),
        searched: i.many(In::u32)?,
        keyed: i.many(In::u32)?,
    };
    let (range_deletes, features) = if version >= FORMAT {
        let rd = i.many(|r| Ok((r.bytes()?, r.bytes()?)))?;
        let feat = i.u64()?;
        (rd, feat)
    } else {
        (Vec::new(), 0)
    };
    if !i.0.is_empty() {
        return Err(corrupted());
    }
    Ok(Record {
        info,
        id,
        generation,
        isolation,
        locks,
        overlay,
        range_deletes,
        features,
        guarded,
        versions,
        marks,
        announced,
        storage_changes,
        counters,
        next_oid,
        conflicts,
    })
}
