//! Internal state and range-lock types extracted from `ssi.rs`.
use super::{IndexItem, Scope};
use crate::types::SessionId;
use pgarbor_common::{Oid, TxnId};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::ops::Bound;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Phase {
    Read,
    Write,
}

impl Phase {
    pub(super) fn pivot_ctx(self) -> &'static str {
        match self {
            Phase::Read => "conflict out checking",
            Phase::Write => "write",
        }
    }
    pub(super) fn verb(self) -> &'static str {
        match self {
            Phase::Read => "read",
            Phase::Write => "write",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Status {
    Active,
    /// `pre_commit` passed: can no longer be chosen as a victim.
    Committing,
    Committed,
}

/// What a prepared serializable transaction has to keep over a restart (PG
/// `TwoPhasePredicateLockRecord`).
#[derive(Debug, Default)]
pub(crate) struct PreparedReads {
    pub(crate) reads: Vec<KeyRange>,
    /// Keys written, which a later reader must not miss.
    pub(crate) writes: BTreeSet<Vec<u8>>,
    /// Indexes without an order that it searched, and those it stored keys in. The searches and keys
    /// themselves cannot be stored, so after a restart any use of such an index conflicts.
    pub(crate) searched: Vec<Oid>,
    pub(crate) keyed: Vec<Oid>,
}

/// The SIREAD ranges one transaction holds, as `pg_locks` shows them (mode SIReadLock).
pub(crate) struct SireadHolder {
    pub(crate) scope: Scope,
    pub(crate) session: SessionId,
    pub(crate) txn: TxnId,
    pub(crate) reads: Vec<KeyRange>,
}

/// An owned key range (SIREAD lock).
#[derive(Clone, Debug)]
pub(crate) struct KeyRange {
    pub(crate) lo: Bound<Vec<u8>>,
    pub(crate) hi: Bound<Vec<u8>>,
}

pub(super) fn own(b: Bound<&[u8]>) -> Bound<Vec<u8>> {
    match b {
        Bound::Included(k) => Bound::Included(k.to_vec()),
        Bound::Excluded(k) => Bound::Excluded(k.to_vec()),
        Bound::Unbounded => Bound::Unbounded,
    }
}

impl KeyRange {
    pub(super) fn is_empty(&self) -> bool {
        match (&self.lo, &self.hi) {
            (Bound::Included(a), Bound::Included(b)) => a > b,
            (Bound::Included(a) | Bound::Excluded(a), Bound::Excluded(b))
            | (Bound::Excluded(a), Bound::Included(b)) => a >= b,
            _ => false,
        }
    }

    fn bounds(&self) -> (Bound<&[u8]>, Bound<&[u8]>) {
        let lo = match &self.lo {
            Bound::Included(k) => Bound::Included(k.as_slice()),
            Bound::Excluded(k) => Bound::Excluded(k.as_slice()),
            Bound::Unbounded => Bound::Unbounded,
        };
        let hi = match &self.hi {
            Bound::Included(k) => Bound::Included(k.as_slice()),
            Bound::Excluded(k) => Bound::Excluded(k.as_slice()),
            Bound::Unbounded => Bound::Unbounded,
        };
        (lo, hi)
    }

    pub(super) fn is_point(&self) -> bool {
        matches!((&self.lo, &self.hi), (Bound::Included(a), Bound::Included(b)) if a == b)
    }

    pub(super) fn contains(&self, key: &[u8]) -> bool {
        let lo_ok = match &self.lo {
            Bound::Unbounded => true,
            Bound::Included(a) => key >= a.as_slice(),
            Bound::Excluded(a) => key > a.as_slice(),
        };
        let hi_ok = match &self.hi {
            Bound::Unbounded => true,
            Bound::Included(a) => key <= a.as_slice(),
            Bound::Excluded(a) => key < a.as_slice(),
        };
        lo_ok && hi_ok
    }

    /// Orderable lower bound: `None` (unbounded) sorts first; included before excluded.
    fn lo_key(&self) -> Option<(&[u8], u8)> {
        match &self.lo {
            Bound::Unbounded => None,
            Bound::Included(a) => Some((a.as_slice(), 0u8)),
            Bound::Excluded(a) => Some((a.as_slice(), 1u8)),
        }
    }

    /// Orderable upper bound: unbounded sorts last; excluded before included.
    fn hi_key(&self) -> (u8, &[u8], u8) {
        match &self.hi {
            Bound::Unbounded => (1u8, &b""[..], 0u8),
            Bound::Excluded(a) => (0u8, a.as_slice(), 0u8),
            Bound::Included(a) => (0u8, a.as_slice(), 1u8),
        }
    }

    pub(super) fn covers(&self, other: &KeyRange) -> bool {
        self.lo_key() <= other.lo_key() && self.hi_key() >= other.hi_key()
    }

    /// The relation whose keys the range is among: both bounds start with its OID.
    fn relation(&self) -> Option<[u8; 4]> {
        let of = |b: &Bound<Vec<u8>>| match b {
            Bound::Included(k) | Bound::Excluded(k) => k.first_chunk::<4>().copied(),
            Bound::Unbounded => None,
        };
        let (lo, hi) = (of(&self.lo)?, of(&self.hi)?);
        // The end of a scan of the whole relation is the start of the next one.
        let next = matches!(&self.hi, Bound::Excluded(k) if k.len() == 4) && u32::from_be_bytes(lo).checked_add(1) == Some(u32::from_be_bytes(hi));
        (lo == hi || next).then_some(lo)
    }

    /// The smallest range that covers all of `ranges`.
    fn hull(ranges: Vec<KeyRange>) -> Option<KeyRange> {
        ranges.into_iter().reduce(|mut hull, r| {
            if r.lo_key() < hull.lo_key() {
                hull.lo = r.lo.clone();
            }
            if r.hi_key() > hull.hi_key() {
                hull.hi = r.hi;
            }
            hull
        })
    }

    pub(super) fn hits_any(&self, keys: &BTreeSet<Vec<u8>>) -> bool {
        if keys.is_empty() || self.is_empty() {
            return false;
        }
        keys.range::<[u8], _>(self.bounds()).next().is_some()
    }
}

#[derive(Debug)]
pub(super) struct Xact {
    pub(super) scope: Scope,
    /// Backend that runs it (pid of `pg_locks`); -1 for a prepared transaction.
    pub(super) session: SessionId,
    pub(super) snap_seq: u64,
    pub(super) read_only: bool,
    pub(super) status: Status,
    pub(super) reads: Vec<KeyRange>,
    pub(super) writes: BTreeSet<Vec<u8>>,
    /// Searches of indexes without an order, and the keys stored in such indexes, by index.
    pub(super) searches: HashMap<Oid, Vec<IndexItem>>,
    pub(super) index_keys: HashMap<Oid, Vec<IndexItem>>,
    /// Readers R with `R -> self`.
    pub(super) ins: HashSet<TxnId>,
    /// Writers W with `self -> W`.
    pub(super) outs: HashSet<TxnId>,
    pub(super) doomed: Option<String>,
    /// Taken up again after a restart: the indexes it searched and stored keys in.
    pub(super) searched_before: Vec<Oid>,
    pub(super) keyed_before: Vec<Oid>,
    /// Internal commit order; `NEVER` until `pre_commit`.
    pub(super) order: u64,
    pub(super) commit_lo: u64,
    pub(super) commit_hi: u64,
    /// Earliest `(order, commit_lo)` among the dropped committed writers W with `self -> W`.
    pub(super) gone_out: Option<(u64, u64)>,
}

impl Xact {
    /// Could this transaction's effects be invisible to a snapshot taken at `snap`?
    pub(super) fn concurrent_with(&self, snap: u64) -> bool {
        self.status != Status::Committed || self.commit_hi > snap
    }

    /// As a reader. A commit without writes does not advance the commit sequence, so a snapshot
    /// at `commit_hi` may still have overlapped it.
    pub(super) fn read_concurrently_with(&self, snap: u64) -> bool {
        self.concurrent_with(snap) || (self.writes.is_empty() && self.commit_hi == snap)
    }

    pub(super) fn add_read(&mut self, range: KeyRange, limit: usize) {
        if self.reads.iter().any(|r| r.covers(&range)) {
            return;
        }
        self.reads.push(range);
        if self.reads.len() > limit {
            self.collapse_reads();
        }
    }

    /// Replace the ranges of the relation with the most of them by their hull (PG promotes the locks of a
    /// relation to a lock on all of it).
    fn collapse_reads(&mut self) {
        let mut counts: HashMap<[u8; 4], usize> = HashMap::new();
        for relation in self.reads.iter().filter_map(KeyRange::relation) {
            *counts.entry(relation).or_default() += 1;
        }
        let most = counts.into_iter().max_by_key(|&(_, n)| n).filter(|&(_, n)| n > 1).map(|(relation, _)| relation);
        let (ranges, kept) = std::mem::take(&mut self.reads).into_iter().partition(|r| most.is_none() || r.relation() == most);
        self.reads = kept;
        self.reads.extend(KeyRange::hull(ranges));
    }
}

/// A DEFERRABLE transaction waiting to learn whether its snapshot is safe.
#[derive(Debug)]
pub(super) struct Waiter {
    pub(super) snap_seq: u64,
    /// Read-write transactions that were running when the snapshot was taken.
    pub(super) pending: HashSet<TxnId>,
    pub(super) safe: bool,
}
