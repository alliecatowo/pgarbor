//! Serializable Snapshot Isolation (TXN-11). Lease CORE-16 (opus).
//!
//! Implements the Cahill/Ports-Grittner algorithm as in PostgreSQL's
//! `src/backend/storage/lmgr/predicate.c` (README-SSI), adapted to PGArbor's key-value model:
//! - "SIREAD locks" are key RANGES read by a SERIALIZABLE transaction (a point get is a one-key
//!   range, a scan is its bounds), tracked per (branch, database). Unlike PG there is no
//!   granularity promotion except a hull collapse beyond [`MAX_READ_RANGES`] ranges per
//!   transaction (more false positives, never false negatives).
//! - An index without an order of its entries (GiST, SP-GiST) has no such range. What a search of it looks for
//!   is kept as it is, and so is every key stored in it. The executor compares the two ([`SsiTracker::on_search`],
//!   [`SsiTracker::on_index_key`]) and reports the conflicts. PG locks the index pages a search visits.
//! - rw-antidependency `R -> W` exists when R read a key range that W (concurrent with R) wrote.
//! - A dangerous structure `T1 -> T2 -> T3` where T3 is the first to commit (and, when T1 is
//!   READ ONLY, T3 committed before T1's snapshot) aborts one participant with 40001
//!   `could not serialize access due to read/write dependencies among transactions`. The pivot
//!   T2 is preferred as the victim when still active, else T1 (predicate.c
//!   `OnConflict_CheckForSerializationFailure` / `PreCommit_CheckForSerializationFailure`).
//! - A victim that is not the calling transaction is "doomed" and fails at its next hook call.
//!
//! # Time model
//! Snapshot ordering uses the container's durable commit sequence (`Txn::snapshot().commit_seq`).
//! A committing transaction records `commit_lo` (container seq just before its commit; its real
//! seq is `> commit_lo`) at `pre_commit` and `commit_hi` (container seq after) at `on_finish`.
//! "Committed before snapshot S" is only claimed when certain (`commit_hi <= S`), "after S" only
//! when certain (`commit_lo >= S`); uncertainty is resolved toward reporting a conflict. The
//! relative commit ORDER of transactions uses an internal counter assigned at `pre_commit`.
//!
//! # Hooks
//! `begin` takes the first snapshot of a SERIALIZABLE transaction and registers it atomically, so
//! no conflict history it may still need is dropped. `on_read`/`on_write` (txn_kv.rs) record key
//! accesses of user relations (catalogs and sequences are not predicate-locked, as in PG),
//! `pre_commit` runs before every commit, and `on_finish` on commit, abort, rollback and drop.
//! Committed transactions are retained until every active one can see them; what a dropped one
//! contributed to dangerous structures survives as `Xact::gone_out`.
//!
//! # READ ONLY DEFERRABLE
//! `begin` waits until every read-write transaction concurrent with the snapshot has finished, and
//! retries with a new snapshot if one of them committed with a conflict out to a transaction the
//! snapshot sees (`GetSafeSnapshot`). The resulting safe snapshot is not tracked at all.
use crate::txn::{Txn, TxnSnapshot};
use crate::types::{IsolationLevel, SessionId};
use pgarbor_common::{BranchId, Oid, PgError, Result, SqlState, TxnId, FIRST_NORMAL_OID};
use std::any::Any;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::ops::Bound;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// Beyond this many distinct read ranges a transaction's reads of one relation collapse into their hull.
const MAX_READ_RANGES: usize = 1024;
const NEVER: u64 = u64::MAX;

type Scope = (BranchId, Oid);

/// A search or a key of an index, which only the executor can read.
pub type IndexItem = Arc<dyn Any + Send + Sync>;
/// What another transaction does with an index, to be compared with what the caller does.
pub type IndexItems = Vec<(TxnId, Vec<IndexItem>)>;

const MESSAGE: &str = "could not serialize access due to read/write dependencies among transactions";

fn failure(reason: &str) -> PgError {
    PgError::new(SqlState::SERIALIZATION_FAILURE, MESSAGE)
        .with_detail(format!("Reason code: {reason}."))
        .with_hint("The transaction might succeed if retried.")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Read,
    Write,
}

impl Phase {
    fn pivot_ctx(self) -> &'static str {
        match self {
            Phase::Read => "conflict out checking",
            Phase::Write => "write",
        }
    }
    fn verb(self) -> &'static str {
        match self {
            Phase::Read => "read",
            Phase::Write => "write",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Status {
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

fn own(b: Bound<&[u8]>) -> Bound<Vec<u8>> {
    match b {
        Bound::Included(k) => Bound::Included(k.to_vec()),
        Bound::Excluded(k) => Bound::Excluded(k.to_vec()),
        Bound::Unbounded => Bound::Unbounded,
    }
}

impl KeyRange {
    fn is_empty(&self) -> bool {
        match (&self.lo, &self.hi) {
            (Bound::Included(a), Bound::Included(b)) => a > b,
            (Bound::Included(a), Bound::Excluded(b))
            | (Bound::Excluded(a), Bound::Included(b))
            | (Bound::Excluded(a), Bound::Excluded(b)) => a >= b,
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

    fn is_point(&self) -> bool {
        matches!((&self.lo, &self.hi), (Bound::Included(a), Bound::Included(b)) if a == b)
    }

    fn contains(&self, key: &[u8]) -> bool {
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

    fn covers(&self, other: &KeyRange) -> bool {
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

    fn hits_any(&self, keys: &BTreeSet<Vec<u8>>) -> bool {
        if keys.is_empty() || self.is_empty() {
            return false;
        }
        keys.range::<[u8], _>(self.bounds()).next().is_some()
    }
}

#[derive(Debug)]
struct Xact {
    scope: Scope,
    /// Backend that runs it (pid of `pg_locks`); -1 for a prepared transaction.
    session: SessionId,
    snap_seq: u64,
    read_only: bool,
    status: Status,
    reads: Vec<KeyRange>,
    writes: BTreeSet<Vec<u8>>,
    /// Searches of indexes without an order, and the keys stored in such indexes, by index.
    searches: HashMap<Oid, Vec<IndexItem>>,
    index_keys: HashMap<Oid, Vec<IndexItem>>,
    /// Readers R with `R -> self`.
    ins: HashSet<TxnId>,
    /// Writers W with `self -> W`.
    outs: HashSet<TxnId>,
    doomed: Option<String>,
    /// Taken up again after a restart: the indexes it searched and stored keys in.
    searched_before: Vec<Oid>,
    keyed_before: Vec<Oid>,
    /// Internal commit order; `NEVER` until `pre_commit`.
    order: u64,
    commit_lo: u64,
    commit_hi: u64,
    /// Earliest `(order, commit_lo)` among the dropped committed writers W with `self -> W`.
    gone_out: Option<(u64, u64)>,
}

impl Xact {
    /// Could this transaction's effects be invisible to a snapshot taken at `snap`?
    fn concurrent_with(&self, snap: u64) -> bool {
        self.status != Status::Committed || self.commit_hi > snap
    }

    /// As a reader. A commit without writes does not advance the commit sequence, so a snapshot
    /// at `commit_hi` may still have overlapped it.
    fn read_concurrently_with(&self, snap: u64) -> bool {
        self.concurrent_with(snap) || (self.writes.is_empty() && self.commit_hi == snap)
    }

    fn add_read(&mut self, range: KeyRange) {
        if self.reads.iter().any(|r| r.covers(&range)) {
            return;
        }
        self.reads.push(range);
        if self.reads.len() > MAX_READ_RANGES {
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
struct Waiter {
    snap_seq: u64,
    /// Read-write transactions that were running when the snapshot was taken.
    pending: HashSet<TxnId>,
    safe: bool,
}

#[derive(Debug, Default)]
struct Inner {
    xacts: HashMap<TxnId, Xact>,
    next_order: u64,
    /// Committed transactions in commit order.
    finished: VecDeque<TxnId>,
    waiters: HashMap<TxnId, Waiter>,
}

impl Inner {
    fn register(&mut self, id: TxnId, scope: Scope, snap_seq: u64, read_only: bool, session: SessionId) {
        self.xacts.entry(id).or_insert_with(|| Xact {
            scope,
            session,
            snap_seq,
            read_only,
            status: Status::Active,
            reads: Vec::new(),
            writes: BTreeSet::new(),
            searches: HashMap::new(),
            index_keys: HashMap::new(),
            ins: HashSet::new(),
            outs: HashSet::new(),
            doomed: None,
            searched_before: Vec::new(),
            keyed_before: Vec::new(),
            order: NEVER,
            commit_lo: 0,
            commit_hi: NEVER,
            gone_out: None,
        });
    }

    fn is_active(&self, id: TxnId) -> bool {
        self.xacts.get(&id).is_some_and(|x| x.status == Status::Active)
    }

    /// `(order, commit_lo)` of the writers W with `id -> W` that committed or are committing.
    fn committed_outs(&self, id: TxnId) -> Vec<(u64, u64)> {
        let Some(x) = self.xacts.get(&id) else { return Vec::new() };
        x.outs
            .iter()
            .filter_map(|o| self.xacts.get(o))
            .filter(|y| y.status != Status::Active)
            .map(|y| (y.order, y.commit_lo))
            .chain(x.gone_out)
            .collect()
    }

    /// Is `T1 -> T2 -> T3` a dangerous structure (T3 committed first, read-only T1 rule)? T3 is
    /// given by its `(order, commit_lo)` from [`Inner::committed_outs`].
    fn dangerous(&self, t1: TxnId, t2: TxnId, (order3, lo3): (u64, u64)) -> bool {
        if t1 == t2 {
            return false;
        }
        let (Some(x1), Some(x2)) = (self.xacts.get(&t1), self.xacts.get(&t2)) else {
            return false;
        };
        if order3 >= x2.order || order3 > x1.order {
            return false;
        }
        // A read-only T1 only matters if T3 may be visible to its snapshot.
        !(x1.read_only && lo3 >= x1.snap_seq)
    }

    /// A new edge `a -> b` was added; look for dangerous structures it completes. `me` is the
    /// calling transaction.
    fn check_new_edge(&mut self, a: TxnId, b: TxnId, me: TxnId, phase: Phase) -> Result<()> {
        let mut structs: Vec<(TxnId, TxnId, (u64, u64))> =
            self.committed_outs(b).into_iter().map(|t3| (a, b, t3)).collect();
        if let (Some(xa), Some(xb)) = (self.xacts.get(&a), self.xacts.get(&b))
            && xb.status != Status::Active {
                structs.extend(xa.ins.iter().map(|&t1| (t1, a, (xb.order, xb.commit_lo))));
            }
        for (t1, t2, t3) in structs {
            if !self.dangerous(t1, t2, t3) {
                continue;
            }
            let (victim, pivot) = if self.is_active(t2) {
                (t2, true)
            } else if self.is_active(t1) {
                (t1, false)
            } else {
                continue;
            };
            let reason = if pivot {
                format!("Canceled on identification as a pivot, during {}", phase.pivot_ctx())
            } else {
                format!("Canceled on conflict out to pivot {}, during {}", t2.0, phase.verb())
            };
            if let Some(x) = self.xacts.get_mut(&victim)
                && x.doomed.is_none() {
                    x.doomed = Some(reason.clone());
                }
            if victim == me {
                return Err(failure(&reason));
            }
        }
        Ok(())
    }

    fn doomed_error(&self, id: TxnId) -> Result<()> {
        match self.xacts.get(&id).and_then(|x| x.doomed.as_deref()) {
            Some(r) => Err(failure(r)),
            None => Ok(()),
        }
    }

    /// `seen`: commit sequence the data was read at. The query of a foreign key reads newer data than the
    /// transaction's snapshot, and what it sees of another transaction is no conflict.
    fn read(&mut self, id: TxnId, range: KeyRange, seen: u64) -> Result<()> {
        let (scope, snap) = match self.xacts.get(&id) {
            Some(x) => (x.scope, x.snap_seq.max(seen)),
            None => return Ok(()),
        };
        self.doomed_error(id)?;
        if range.is_empty() {
            return Ok(());
        }
        let targets: Vec<TxnId> = self
            .xacts
            .iter()
            .filter(|(oid, x)| **oid != id && x.scope == scope && x.concurrent_with(snap) && range.hits_any(&x.writes))
            .map(|(oid, _)| *oid)
            .collect();
        if let Some(me) = self.xacts.get_mut(&id) {
            me.add_read(range);
        }
        targets.into_iter().try_for_each(|w| self.add_edge(id, w, id, Phase::Read))
    }

    /// `reader` did not see what `writer` wrote. `me` is the one of the two that found out.
    fn add_edge(&mut self, reader: TxnId, writer: TxnId, me: TxnId, phase: Phase) -> Result<()> {
        // One that rolled back meanwhile is gone.
        if !self.xacts.contains_key(&reader) || !self.xacts.contains_key(&writer) {
            return Ok(());
        }
        let fresh = self.xacts.get_mut(&reader).is_some_and(|r| r.outs.insert(writer));
        if let Some(w) = self.xacts.get_mut(&writer) {
            w.ins.insert(reader);
        }
        if fresh { self.check_new_edge(reader, writer, me, phase) } else { Ok(()) }
    }

    /// Remember a search of `index` and return the keys that transactions `id` does not see stored there.
    fn search(&mut self, id: TxnId, index: Oid, search: IndexItem, seen: u64) -> Result<IndexItems> {
        let Some((scope, snap)) = self.xacts.get(&id).map(|x| (x.scope, x.snap_seq.max(seen))) else {
            return Ok(Vec::new());
        };
        self.doomed_error(id)?;
        if let Some(me) = self.xacts.get_mut(&id) {
            me.searches.entry(index).or_default().push(search);
        }
        let restored = self.restored(id, scope, |x| x.keyed_before.contains(&index));
        restored.into_iter().try_for_each(|w| self.add_edge(id, w, id, Phase::Read))?;
        Ok(self.items(id, |x| if x.scope == scope && x.concurrent_with(snap) { x.index_keys.get(&index) } else { None }))
    }

    /// Remember a key stored in `index` and return the searches of transactions that do not see it.
    fn index_key(&mut self, id: TxnId, index: Oid, key: IndexItem) -> Result<IndexItems> {
        let Some((scope, snap)) = self.xacts.get(&id).map(|x| (x.scope, x.snap_seq)) else { return Ok(Vec::new()) };
        self.doomed_error(id)?;
        if let Some(me) = self.xacts.get_mut(&id) {
            me.index_keys.entry(index).or_default().push(key);
        }
        let restored = self.restored(id, scope, |x| x.searched_before.contains(&index));
        restored.into_iter().try_for_each(|r| self.add_edge(r, id, id, Phase::Write))?;
        Ok(self.items(id, |x| if x.scope == scope && x.read_concurrently_with(snap) { x.searches.get(&index) } else { None }))
    }

    /// The unfinished transactions of `scope` other than `id` that `of` picks.
    fn restored(&self, id: TxnId, scope: Scope, of: impl Fn(&Xact) -> bool) -> Vec<TxnId> {
        let others = self.xacts.iter().filter(|(other, x)| **other != id && x.scope == scope && x.status != Status::Committed);
        others.filter(|(_, x)| of(x)).map(|(other, _)| *other).collect()
    }

    fn items<'a>(&'a self, id: TxnId, of: impl Fn(&'a Xact) -> Option<&'a Vec<IndexItem>>) -> IndexItems {
        self.xacts.iter().filter(|(other, _)| **other != id).filter_map(|(other, x)| Some((*other, of(x)?.clone()))).collect()
    }

    /// Whether a write of `key` by `writer` changes something `reader` read. A read of the one key saw
    /// one version of the row: when another transaction has committed a newer one since the reader's
    /// snapshot, the write replaces that one, which the reader never saw (PG locks the tuple version).
    /// The conflict is then with the other transaction only. A range read stays a conflict, as PG
    /// locks the pages or the relation for those.
    fn read_replaced(&self, writer: TxnId, reader: &Xact, key: &[u8]) -> bool {
        let mut holding = reader.reads.iter().filter(|r| r.contains(key)).peekable();
        if holding.peek().is_none() {
            return false;
        }
        holding.any(|r| !r.is_point())
            || !self.xacts.iter().any(|(oid, x)| {
                *oid != writer
                    && x.scope == reader.scope
                    && x.status == Status::Committed
                    && x.commit_lo >= reader.snap_seq
                    && x.writes.contains(key)
            })
    }

    fn write(&mut self, id: TxnId, key: &[u8]) -> Result<()> {
        let (scope, snap) = match self.xacts.get(&id) {
            Some(x) => (x.scope, x.snap_seq),
            None => return Ok(()),
        };
        self.doomed_error(id)?;
        let targets: Vec<TxnId> = self
            .xacts
            .iter()
            .filter(|(oid, x)| {
                **oid != id && x.scope == scope && x.read_concurrently_with(snap) && self.read_replaced(id, x, key)
            })
            .map(|(oid, _)| *oid)
            .collect();
        if let Some(me) = self.xacts.get_mut(&id)
            && !me.writes.contains(key) {
                me.writes.insert(key.to_vec());
            }
        targets.into_iter().try_for_each(|r| self.add_edge(r, id, id, Phase::Write))
    }

    fn revert_committing(&mut self, id: TxnId, reason: &str) {
        if let Some(x) = self.xacts.get_mut(&id) {
            x.status = Status::Active;
            x.order = NEVER;
            x.commit_lo = 0;
            x.doomed = Some(reason.to_string());
        }
    }

    fn pre_commit(&mut self, id: TxnId, seq_now: u64) -> Result<()> {
        if !self.xacts.contains_key(&id) {
            return Ok(());
        }
        self.doomed_error(id)?;
        let order = self.next_order;
        self.next_order += 1;
        let ins: Vec<TxnId> = match self.xacts.get_mut(&id) {
            Some(x) => {
                x.status = Status::Committing;
                x.order = order;
                x.commit_lo = seq_now;
                x.ins.iter().copied().collect()
            }
            None => return Ok(()),
        };
        const PIVOT: &str = "Canceled on identification as a pivot, during commit attempt";
        const PREPARED: &str = "Canceled on commit attempt with conflict in from prepared pivot";
        // 1. We are the pivot: T1 -> me -> T3 with T3 already committed first.
        let outs = self.committed_outs(id);
        for &t1 in &ins {
            for &t3 in &outs {
                if self.dangerous(t1, id, t3) {
                    self.revert_committing(id, PIVOT);
                    return Err(failure(PIVOT));
                }
            }
        }
        // 2. We are T3 (first committer): every pivot P with P -> me and some T1 -> P is dangerous.
        let mut to_doom: Vec<TxnId> = Vec::new();
        for &p in &ins {
            let t1s: Vec<TxnId> = match self.xacts.get(&p) {
                Some(xp) => xp.ins.iter().copied().collect(),
                None => continue,
            };
            for t1 in t1s {
                if !self.dangerous(t1, p, (order, seq_now)) {
                    continue;
                }
                if self.is_active(p) {
                    to_doom.push(p);
                    break;
                }
                // Pivot already committing/committed: we cannot commit first after all.
                self.revert_committing(id, PREPARED);
                return Err(failure(PREPARED));
            }
        }
        for p in to_doom {
            if let Some(x) = self.xacts.get_mut(&p)
                && x.doomed.is_none() {
                    x.doomed = Some(PIVOT.to_string());
                }
        }
        Ok(())
    }

    fn remove_xact(&mut self, id: TxnId) {
        if let Some(x) = self.xacts.remove(&id) {
            for o in x.outs {
                if let Some(y) = self.xacts.get_mut(&o) {
                    y.ins.remove(&id);
                }
            }
            for i in x.ins {
                if let Some(y) = self.xacts.get_mut(&i) {
                    y.outs.remove(&id);
                }
            }
        }
    }

    /// Tell DEFERRABLE waiters that `id` finished.
    fn notify_waiters(&mut self, id: TxnId, committed: bool) {
        // The earliest commit this transaction has a conflict out to, if it committed first.
        let first_out = self.xacts.get(&id).filter(|_| committed).and_then(|x| {
            self.committed_outs(id).into_iter().filter(|(order, _)| *order < x.order).map(|(_, lo)| lo).min()
        });
        for w in self.waiters.values_mut() {
            if w.pending.remove(&id) && first_out.is_some_and(|lo| lo < w.snap_seq) {
                w.safe = false;
            }
        }
    }

    fn finish(&mut self, id: TxnId, committed: bool, seq_now: u64) {
        if !committed {
            self.notify_waiters(id, false);
            self.remove_xact(id);
            self.finished.retain(|f| *f != id);
        } else if let Some(x) = self.xacts.get_mut(&id) {
            if x.order == NEVER {
                x.order = self.next_order;
                self.next_order += 1;
                x.commit_lo = seq_now;
            }
            x.status = Status::Committed;
            x.commit_hi = seq_now.max(x.commit_lo);
            self.finished.push_back(id);
            self.notify_waiters(id, true);
        }
        self.cleanup();
    }

    /// Drop committed writers visible to every remaining active transaction, and completed readers
    /// that can no longer conflict with a transaction capable of writing. A read-only transaction
    /// cannot serve as T2 or T3 in a dangerous structure and does not pin other readers.
    fn cleanup(&mut self) {
        let mut horizons: HashMap<Scope, (u64, u64)> = HashMap::new();
        for x in self.xacts.values().filter(|x| x.status != Status::Committed) {
            let (all, writers) = horizons.entry(x.scope).or_insert((NEVER, NEVER));
            *all = (*all).min(x.snap_seq);
            if !x.read_only {
                *writers = (*writers).min(x.snap_seq);
            }
        }
        let finished = std::mem::take(&mut self.finished);
        for id in finished {
            if let Some(x) = self.xacts.get(&id) {
                let (all, writers) = horizons.get(&x.scope).copied().unwrap_or((NEVER, NEVER));
                let horizon = if x.writes.is_empty() { writers } else { all };
                if x.read_concurrently_with(horizon) {
                    self.finished.push_back(id);
                    continue;
                }
                let summary = (x.order, x.commit_lo);
                for reader in x.ins.clone() {
                    if let Some(r) = self.xacts.get_mut(&reader) {
                        r.gone_out = Some(r.gone_out.map_or(summary, |g| g.min(summary)));
                    }
                }
            }
            self.remove_xact(id);
        }
    }

}

// CONTRACT
#[derive(Debug, Default)]
pub struct SsiTracker {
    inner: Mutex<Inner>,
    /// Signalled when a transaction a DEFERRABLE one may be waiting for finishes.
    finished_cv: Condvar,
}

impl SsiTracker {
    pub fn new() -> SsiTracker {
        SsiTracker::default()
    }

    /// True: all hooks are implemented (module docs). The hooks are no-ops for non-SERIALIZABLE
    /// transactions, so callers may invoke them unconditionally once wired.
    pub fn is_active(&self) -> bool {
        true
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn applies(txn: &Txn) -> bool {
        txn.isolation() == IsolationLevel::Serializable
    }

    fn seq_now(txn: &Txn) -> u64 {
        txn.engine().container().commit_seq().0
    }

    /// Take the first snapshot of a SERIALIZABLE transaction through `take` and start tracking it,
    /// or wait for a safe one (module docs) when it is READ ONLY DEFERRABLE.
    pub(crate) fn begin(&self, txn: &Txn, mut take: impl FnMut() -> Result<TxnSnapshot>) -> Result<TxnSnapshot> {
        let (id, scope) = (txn.id(), (txn.branch(), txn.database()));
        loop {
            let mut g = self.lock();
            let snapshot = take()?;
            let snap_seq = snapshot.commit_seq.0;
            if !(txn.is_read_only() && txn.is_deferrable()) {
                g.register(id, scope, snap_seq, txn.is_read_only(), txn.session.id);
                return Ok(snapshot);
            }
            let pending: HashSet<TxnId> = g
                .xacts
                .iter()
                .filter(|(_, x)| x.scope == scope && x.status != Status::Committed && !x.read_only)
                .map(|(other, _)| *other)
                .collect();
            g.waiters.insert(id, Waiter { snap_seq, pending, safe: true });
            loop {
                match g.waiters.get(&id) {
                    Some(w) if w.safe && !w.pending.is_empty() => {
                        txn.session().update_activity(|a| {
                            a.wait = Some(crate::session::WaitEvent { event_type: "IPC", event: "SafeSnapshot" });
                        });
                    }
                    w => {
                        let safe = w.is_some_and(|w| w.safe);
                        g.waiters.remove(&id);
                        txn.session().update_activity(|a| a.wait = None);
                        if safe {
                            return Ok(snapshot);
                        }
                        break;
                    }
                }
                if let Err(e) = txn.check_interrupts() {
                    g.waiters.remove(&id);
                    txn.session().update_activity(|a| a.wait = None);
                    return Err(e);
                }
                // Timed, to notice cancellation.
                g = self.finished_cv.wait_timeout(g, Duration::from_millis(10)).unwrap_or_else(|e| e.into_inner()).0;
            }
        }
    }

    /// The transactions a READ ONLY DEFERRABLE one waits for before it takes its snapshot as safe (PG
    /// `GetSafeSnapshotBlockingPids`); empty when `waiter` does not wait.
    pub fn safe_snapshot_blockers(&self, waiter: TxnId) -> Vec<TxnId> {
        self.lock().waiters.get(&waiter).map_or_else(Vec::new, |w| w.pending.iter().copied().collect())
    }

    /// The SIREAD ranges of every transaction the tracker still retains, by transaction id.
    pub(crate) fn siread_holders(&self) -> Vec<SireadHolder> {
        let mut holders: Vec<SireadHolder> = self
            .lock()
            .xacts
            .iter()
            .filter(|(_, x)| !x.reads.is_empty())
            .map(|(id, x)| SireadHolder { scope: x.scope, session: x.session, txn: *id, reads: x.reads.clone() })
            .collect();
        holders.sort_by_key(|h| h.txn);
        holders
    }

    /// Record a SIREAD range for a SERIALIZABLE txn.
    pub fn on_read(&self, txn: &Txn, lower: Bound<&[u8]>, upper: Bound<&[u8]>) -> Result<()> {
        let system = matches!(upper, Bound::Included(k) | Bound::Excluded(k) if k <= FIRST_NORMAL_OID.to_be_bytes().as_slice());
        if !Self::applies(txn) || system {
            return Ok(());
        }
        let seen = txn.snapshot().map_or(0, |s| s.commit_seq.0);
        self.lock().read(txn.id(), KeyRange { lo: own(lower), hi: own(upper) }, seen)
    }

    /// Record a write and create rw-conflict edges.
    pub fn on_write(&self, txn: &Txn, key: &[u8]) -> Result<()> {
        if !Self::applies(txn) || key < FIRST_NORMAL_OID.to_be_bytes().as_slice() {
            return Ok(());
        }
        self.lock().write(txn.id(), key)
    }

    /// `txn` searches `index`, whose entries have no order. Returns the keys other transactions stored there
    /// that it does not see: the caller reports with [`SsiTracker::conflict_with_writer`] whose key the search
    /// would have found.
    pub fn on_search(&self, txn: &Txn, index: Oid, search: IndexItem) -> Result<IndexItems> {
        if !Self::applies(txn) {
            return Ok(Vec::new());
        }
        let seen = txn.snapshot().map_or(0, |s| s.commit_seq.0);
        self.lock().search(txn.id(), index, search, seen)
    }

    /// `txn` stores a key in such an index. Returns the searches of other transactions that do not see it, for
    /// [`SsiTracker::conflict_with_reader`].
    pub fn on_index_key(&self, txn: &Txn, index: Oid, key: IndexItem) -> Result<IndexItems> {
        if !Self::applies(txn) {
            return Ok(Vec::new());
        }
        self.lock().index_key(txn.id(), index, key)
    }

    pub fn conflict_with_writer(&self, txn: &Txn, writer: TxnId) -> Result<()> {
        self.lock().add_edge(txn.id(), writer, txn.id(), Phase::Read)
    }

    pub fn conflict_with_reader(&self, txn: &Txn, reader: TxnId) -> Result<()> {
        self.lock().add_edge(reader, txn.id(), txn.id(), Phase::Write)
    }

    /// What the record of a prepared transaction stores of its conflicts.
    pub(crate) fn prepared_reads(&self, id: TxnId) -> PreparedReads {
        let inner = self.lock();
        let Some(x) = inner.xacts.get(&id) else { return PreparedReads::default() };
        let mut searched: Vec<Oid> = x.searches.keys().copied().collect();
        let mut keyed: Vec<Oid> = x.index_keys.keys().copied().collect();
        searched.sort_unstable();
        keyed.sort_unstable();
        PreparedReads { reads: x.reads.clone(), writes: x.writes.clone(), searched, keyed }
    }

    /// Track a prepared transaction again after a restart. Who it had conflicts with is lost, so as in
    /// PG `predicatelock_twophase_recover` it counts as having one out: whoever reads what it wrote fails.
    pub(crate) fn restore(&self, id: TxnId, scope: Scope, snap_seq: u64, state: PreparedReads) {
        let mut inner = self.lock();
        inner.register(id, scope, snap_seq, false, SessionId(-1));
        if let Some(x) = inner.xacts.get_mut(&id) {
            x.status = Status::Committing;
            x.reads = state.reads;
            x.writes = state.writes;
            x.searched_before = state.searched;
            x.keyed_before = state.keyed;
            // A transaction that committed before all others.
            x.gone_out = Some((0, 0));
        }
    }

    /// Dangerous-structure check at commit.
    pub fn pre_commit(&self, txn: &Txn) -> Result<()> {
        if !Self::applies(txn) {
            return Ok(());
        }
        let seq = Self::seq_now(txn);
        self.lock().pre_commit(txn.id(), seq)
    }

    /// Transaction finished (commit or abort): release / age out its SIREAD state.
    pub fn on_finish(&self, txn: &Txn, committed: bool) -> Result<()> {
        if !Self::applies(txn) {
            return Ok(());
        }
        let seq = Self::seq_now(txn);
        self.lock().finish(txn.id(), committed, seq);
        self.finished_cv.notify_all();
        Ok(())
    }
}

/// Commit (`committed`, called after durability) or rollback hook of the transaction `txn`. A free
/// function so `Txn` gains no methods; a no-op unless the transaction is SERIALIZABLE.
pub(crate) fn finish_txn(txn: &Txn, committed: bool) {
    let _ = txn.engine().ssi().on_finish(txn, committed);
}

#[cfg(test)]
mod tests {
    use super::*;

    const SC: Scope = (BranchId([1; 16]), 5);

    fn t(n: u64) -> TxnId {
        TxnId(n)
    }

    fn reg(i: &mut Inner, id: u64, snap: u64, ro: bool) {
        i.register(t(id), SC, snap, ro, SessionId(1));
    }

    fn rd(i: &mut Inner, id: u64, lo: &[u8], hi: &[u8]) -> Result<()> {
        i.read(t(id), KeyRange { lo: Bound::Included(lo.to_vec()), hi: Bound::Included(hi.to_vec()) }, 0)
    }

    fn is_ssi(e: &PgError) -> bool {
        e.sqlstate == SqlState::SERIALIZATION_FAILURE
            && e.message == MESSAGE
            && e.hint.as_deref() == Some("The transaction might succeed if retried.")
            && e.detail.as_deref().is_some_and(|d| d.starts_with("Reason code: Canceled on "))
    }

    #[test]
    fn idle_reader_does_not_retain_completed_readers() {
        let mut i = Inner::default();
        reg(&mut i, 1, 1, true);
        rd(&mut i, 1, b"x", b"x").unwrap();
        for id in 2..100 {
            reg(&mut i, id, 1, true);
            rd(&mut i, id, b"x", b"x").unwrap();
            i.pre_commit(t(id), 1).unwrap();
            i.finish(t(id), true, 1);
            assert_eq!(i.xacts.len(), 1);
            assert!(i.finished.is_empty());
        }
        // A capable writer can conflict with a completed reader, so retain it until the writer finishes.
        reg(&mut i, 100, 1, false);
        reg(&mut i, 101, 1, true);
        rd(&mut i, 101, b"x", b"x").unwrap();
        i.pre_commit(t(101), 1).unwrap();
        i.finish(t(101), true, 1);
        assert!(i.xacts.contains_key(&t(101)));
        i.write(t(100), b"x").unwrap();
        assert!(i.xacts[&t(101)].outs.contains(&t(100)));
        i.finish(t(100), false, 1);
        assert_eq!(i.xacts.len(), 1);
    }

    #[test]
    fn write_skew_two_doctors_aborts_one() {
        let mut i = Inner::default();
        reg(&mut i, 1, 1, false);
        reg(&mut i, 2, 1, false);
        rd(&mut i, 1, b"doc1", b"doc2").unwrap();
        rd(&mut i, 2, b"doc1", b"doc2").unwrap();
        i.write(t(1), b"doc1").unwrap();
        i.write(t(2), b"doc2").unwrap();
        i.pre_commit(t(1), 1).unwrap();
        i.finish(t(1), true, 2);
        let e = i.pre_commit(t(2), 2).unwrap_err();
        assert!(is_ssi(&e), "{e:?}");
        assert_eq!(
            e.detail.as_deref(),
            Some("Reason code: Canceled on identification as a pivot, during commit attempt.")
        );
        i.finish(t(2), false, 2);
        assert!(i.xacts.is_empty());
    }

    #[test]
    fn write_skew_second_committer_fails_at_write() {
        let mut i = Inner::default();
        reg(&mut i, 1, 1, false);
        reg(&mut i, 2, 1, false);
        rd(&mut i, 1, b"doc1", b"doc2").unwrap();
        rd(&mut i, 2, b"doc1", b"doc2").unwrap();
        i.write(t(1), b"doc1").unwrap();
        i.pre_commit(t(1), 1).unwrap();
        i.finish(t(1), true, 2);
        let e = i.write(t(2), b"doc2").unwrap_err();
        assert!(is_ssi(&e), "{e:?}");
    }

    #[test]
    fn pivot_aborted_at_own_commit_when_not_yet_doomed() {
        // T1 -> T2 -> T3, T3 commits first; T2 (pivot) must fail.
        let mut i = Inner::default();
        reg(&mut i, 1, 1, false);
        reg(&mut i, 2, 1, false);
        reg(&mut i, 3, 1, false);
        rd(&mut i, 2, b"x", b"x").unwrap(); // T2 -> T3 (T3 writes x)
        i.write(t(3), b"x").unwrap();
        rd(&mut i, 1, b"y", b"y").unwrap(); // T1 -> T2 (T2 writes y)
        i.write(t(2), b"y").unwrap();
        i.pre_commit(t(3), 1).unwrap();
        i.finish(t(3), true, 2);
        let e = i.pre_commit(t(2), 2).unwrap_err();
        assert!(is_ssi(&e));
    }

    #[test]
    fn disjoint_ranges_never_conflict() {
        let mut i = Inner::default();
        reg(&mut i, 1, 1, false);
        reg(&mut i, 2, 1, false);
        rd(&mut i, 1, b"a1", b"a9").unwrap();
        rd(&mut i, 2, b"b1", b"b9").unwrap();
        i.write(t(1), b"a5").unwrap();
        i.write(t(2), b"b5").unwrap();
        i.pre_commit(t(1), 1).unwrap();
        i.finish(t(1), true, 2);
        i.pre_commit(t(2), 2).unwrap();
        i.finish(t(2), true, 3);
        assert!(i.xacts.is_empty());
    }

    #[test]
    fn adjacent_exclusive_bounds_do_not_touch() {
        let mut i = Inner::default();
        reg(&mut i, 1, 1, false);
        reg(&mut i, 2, 1, false);
        i.read(t(1), KeyRange { lo: Bound::Included(b"a".to_vec()), hi: Bound::Excluded(b"m".to_vec()) }, 0).unwrap();
        i.write(t(2), b"m").unwrap();
        assert!(i.xacts[&t(1)].outs.is_empty());
        i.write(t(2), b"l").unwrap();
        assert!(i.xacts[&t(1)].outs.contains(&t(2)));
    }

    #[test]
    fn empty_and_inverted_ranges_are_ignored() {
        let mut i = Inner::default();
        reg(&mut i, 1, 1, false);
        reg(&mut i, 2, 1, false);
        i.write(t(2), b"k").unwrap();
        rd(&mut i, 1, b"z", b"a").unwrap();
        i.read(t(1), KeyRange { lo: Bound::Excluded(b"k".to_vec()), hi: Bound::Excluded(b"k".to_vec()) }, 0).unwrap();
        assert!(i.xacts[&t(1)].outs.is_empty());
    }

    #[test]
    fn visible_committed_writer_is_not_concurrent() {
        let mut i = Inner::default();
        reg(&mut i, 1, 1, false);
        i.write(t(1), b"k").unwrap();
        reg(&mut i, 3, 2, false); // older snapshot: concurrent
        i.pre_commit(t(1), 2).unwrap();
        i.finish(t(1), true, 3);
        reg(&mut i, 2, 3, false); // snapshot includes seq 3
        rd(&mut i, 2, b"k", b"k").unwrap();
        assert!(i.xacts[&t(2)].outs.is_empty());
        rd(&mut i, 3, b"k", b"k").unwrap();
        assert!(i.xacts[&t(3)].outs.contains(&t(1)));
    }

    /// PG docs / README-SSI read-only anomaly: T2 (receipt) reads batch, T3 (close batch) commits,
    /// T1 (report, READ ONLY) snapshots after T3 and reads receipts T2 is about to add.
    #[test]
    fn read_only_anomaly_aborts_pivot() {
        let mut i = Inner::default();
        reg(&mut i, 2, 5, false);
        rd(&mut i, 2, b"batch", b"batch").unwrap();
        reg(&mut i, 3, 5, false);
        i.write(t(3), b"batch").unwrap(); // T2 -> T3
        i.pre_commit(t(3), 5).unwrap();
        i.finish(t(3), true, 6);
        i.write(t(2), b"receipt").unwrap();
        reg(&mut i, 1, 6, true); // report snapshot sees T3
        rd(&mut i, 1, b"batch", b"batch").unwrap();
        rd(&mut i, 1, b"receipt", b"receipt").unwrap(); // T1 -> T2: dangerous
        let e = i.pre_commit(t(2), 6).unwrap_err();
        assert!(is_ssi(&e));
        i.finish(t(2), false, 6);
        i.pre_commit(t(1), 6).unwrap();
        i.finish(t(1), true, 6);
    }

    #[test]
    fn read_only_before_t3_commit_is_safe() {
        let mut i = Inner::default();
        reg(&mut i, 2, 5, false);
        rd(&mut i, 2, b"batch", b"batch").unwrap();
        reg(&mut i, 1, 5, true); // report snapshots BEFORE T3 commits
        reg(&mut i, 3, 5, false);
        i.write(t(3), b"batch").unwrap();
        i.pre_commit(t(3), 5).unwrap();
        i.finish(t(3), true, 6);
        i.write(t(2), b"receipt").unwrap();
        rd(&mut i, 1, b"receipt", b"receipt").unwrap();
        i.pre_commit(t(2), 6).unwrap();
        i.finish(t(2), true, 7);
        i.pre_commit(t(1), 7).unwrap();
        i.finish(t(1), true, 7);
    }

    #[test]
    fn rolled_back_transactions_leave_no_edges() {
        let mut i = Inner::default();
        reg(&mut i, 1, 1, false);
        reg(&mut i, 2, 1, false);
        rd(&mut i, 1, b"a", b"z").unwrap();
        i.write(t(2), b"k").unwrap();
        assert!(i.xacts[&t(1)].outs.contains(&t(2)));
        i.finish(t(2), false, 1);
        assert!(i.xacts[&t(1)].outs.is_empty());
        i.finish(t(1), true, 1);
        assert!(i.xacts.is_empty());
    }

    #[test]
    fn committed_state_is_garbage_collected() {
        let mut i = Inner::default();
        reg(&mut i, 1, 1, false);
        reg(&mut i, 2, 1, false);
        i.write(t(1), b"k").unwrap();
        i.pre_commit(t(1), 1).unwrap();
        i.finish(t(1), true, 2);
        assert!(i.xacts.contains_key(&t(1))); // T2 may still not see it
        i.finish(t(2), false, 2);
        assert!(i.xacts.is_empty());
    }

    #[test]
    fn read_ranges_collapse_but_still_conflict() {
        let mut i = Inner::default();
        reg(&mut i, 1, 1, false);
        for n in 0..(MAX_READ_RANGES as u32 + 5) {
            let k = n.to_be_bytes();
            i.read(t(1), KeyRange { lo: Bound::Included(k.to_vec()), hi: Bound::Included(k.to_vec()) }, 0).unwrap();
        }
        assert!(i.xacts[&t(1)].reads.len() <= MAX_READ_RANGES);
        reg(&mut i, 2, 1, false);
        i.write(t(2), &3u32.to_be_bytes()).unwrap();
        assert!(i.xacts[&t(1)].outs.contains(&t(2)));
    }

    #[test]
    fn range_cover_ordering() {
        let a = KeyRange { lo: Bound::Unbounded, hi: Bound::Unbounded };
        let b = KeyRange { lo: Bound::Included(b"a".to_vec()), hi: Bound::Excluded(b"b".to_vec()) };
        assert!(a.covers(&b));
        assert!(!b.covers(&a));
        let c = KeyRange { lo: Bound::Excluded(b"a".to_vec()), hi: Bound::Included(b"b".to_vec()) };
        assert!(!b.covers(&c) && !c.covers(&b));
    }

    #[test]
    fn index_items_are_handed_out_to_concurrent_transactions_only() {
        let mut i = Inner::default();
        reg(&mut i, 1, 5, false);
        reg(&mut i, 2, 5, false);
        let item = |n: i32| Arc::new(n) as IndexItem;
        let seen = |items: IndexItems| {
            items.into_iter().map(|(t, v)| (t.0, v.iter().map(|x| *x.downcast_ref::<i32>().unwrap()).collect::<Vec<_>>())).collect::<Vec<_>>()
        };
        assert!(seen(i.search(t(1), 7, item(10), 0).unwrap()).is_empty());
        assert_eq!(seen(i.index_key(t(2), 7, item(20)).unwrap()), [(1, vec![10])]);
        assert!(seen(i.index_key(t(2), 8, item(21)).unwrap()).is_empty());
        assert_eq!(seen(i.search(t(1), 7, item(11), 0).unwrap()), [(2, vec![20])]);
        // Another database's index with that OID.
        i.register(t(3), (BranchId([1; 16]), 6), 5, false, SessionId(1));
        assert!(seen(i.search(t(3), 7, item(12), 0).unwrap()).is_empty());
        // 1 -> 2 and 2 -> 1: whoever is second to commit fails. An edge to one that rolled back is none.
        i.add_edge(t(1), t(2), t(1), Phase::Read).unwrap();
        i.add_edge(t(2), t(9), t(2), Phase::Read).unwrap();
        i.add_edge(t(2), t(1), t(2), Phase::Read).unwrap();
        i.pre_commit(t(1), 5).unwrap();
        i.finish(t(1), true, 6);
        assert!(is_ssi(&i.pre_commit(t(2), 6).unwrap_err()));
        // A transaction that begins after the commit sees what 1 stored, and searches nothing 1 did.
        reg(&mut i, 4, 6, false);
        assert_eq!(seen(i.search(t(4), 7, item(13), 0).unwrap()), [(2, vec![20])]);
    }

    #[test]
    fn many_reads_collapse_within_their_relation() {
        let mut i = Inner::default();
        reg(&mut i, 1, 5, false);
        let key = |relation: u32, n: u32| [relation.to_be_bytes(), n.to_be_bytes()].concat();
        rd(&mut i, 1, &key(20, 7), &key(20, 7)).unwrap();
        for n in 0..=MAX_READ_RANGES as u32 {
            rd(&mut i, 1, &key(30, n * 2), &key(30, n * 2)).unwrap();
        }
        let hit = |i: &Inner, k: Vec<u8>| i.xacts[&t(1)].reads.iter().any(|r| r.contains(&k));
        assert!(i.xacts[&t(1)].reads.len() < 5);
        assert!(hit(&i, key(20, 7)) && hit(&i, key(30, 1)) && hit(&i, key(30, 4)));
        assert!(!hit(&i, key(20, 8)) && !hit(&i, key(25, 0)));
    }
}

#[cfg(test)]
mod siread_holder_tests {
    use super::*;

    const SC: Scope = (BranchId([1; 16]), 5);

    fn row_key(relid: u32, rowid: u64) -> Vec<u8> {
        let mut key = relid.to_be_bytes().to_vec();
        key.extend_from_slice(&rowid.to_be_bytes());
        key
    }

    #[test]
    fn holders_carry_the_backend_and_go_with_the_transaction() {
        let t = SsiTracker::new();
        let point = row_key(16384, 7);
        {
            let mut g = t.lock();
            g.register(TxnId(1), SC, 0, false, SessionId(42));
            g.register(TxnId(2), SC, 0, false, SessionId(43));
            g.read(TxnId(1), KeyRange { lo: Bound::Included(point.clone()), hi: Bound::Included(point) }, 0).unwrap();
            let scan = KeyRange { lo: Bound::Included(16384u32.to_be_bytes().to_vec()), hi: Bound::Excluded(16385u32.to_be_bytes().to_vec()) };
            g.read(TxnId(2), scan, 0).unwrap();
        }
        let holders = t.siread_holders();
        assert_eq!(holders.len(), 2);
        assert_eq!((holders[0].txn, holders[0].session, holders[0].scope), (TxnId(1), SessionId(42), SC));
        assert_eq!((holders[1].txn, holders[1].session), (TxnId(2), SessionId(43)));
        assert_eq!(holders[1].reads.len(), 1);
        // A rolled back transaction releases its SIREAD ranges at once.
        t.lock().finish(TxnId(1), false, 0);
        let left = t.siread_holders();
        assert_eq!(left.iter().map(|h| h.txn).collect::<Vec<_>>(), vec![TxnId(2)]);
    }

    #[test]
    fn read_replaced_ignores_commits_in_other_scopes() {
        let mut inner = Inner::default();
        let sc_a: Scope = (BranchId([1; 16]), 5);
        let sc_b: Scope = (BranchId([2; 16]), 5);
        let key = row_key(16384, 1);

        // Reader T1 in branch A reads `key` at snapshot 1.
        inner.register(TxnId(1), sc_a, 1, false, SessionId(1));
        inner.read(TxnId(1), KeyRange { lo: Bound::Included(key.clone()), hi: Bound::Included(key.clone()) }, 1).unwrap();

        // Writer T2 in branch B writes the exact same raw key bytes and commits at seq 2.
        inner.register(TxnId(2), sc_b, 1, false, SessionId(2));
        inner.write(TxnId(2), &key).unwrap();
        inner.finish(TxnId(2), true, 2);

        // Writer T3 in branch A writes `key` — branch B's commit MUST NOT suppress the conflict!
        inner.register(TxnId(3), sc_a, 1, false, SessionId(3));
        inner.write(TxnId(3), &key).unwrap();
        assert!(inner.xacts[&TxnId(1)].outs.contains(&TxnId(3)));
        assert!(inner.xacts[&TxnId(3)].ins.contains(&TxnId(1)));
    }
}
