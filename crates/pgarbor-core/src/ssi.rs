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
use crate::types::SessionId;
use pgarbor_common::{BranchId, Oid, PgError, Result, SqlState, TxnId};
use std::any::Any;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::Arc;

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

#[path = "ssi_types.rs"]
mod ssi_types;
use ssi_types::{own, Phase, Status, Waiter, Xact};
pub(crate) use ssi_types::{KeyRange, PreparedReads, SireadHolder};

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
    #[cfg(test)]
    fn read(&mut self, id: TxnId, range: KeyRange, seen: u64) -> Result<()> {
        self.read_with_limit(id, range, seen, MAX_READ_RANGES)
    }

    fn read_with_limit(&mut self, id: TxnId, range: KeyRange, seen: u64, limit: usize) -> Result<()> {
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
            me.add_read(range, limit);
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

#[path = "ssi_tracker.rs"]
mod ssi_tracker;
pub use ssi_tracker::SsiTracker;
pub(crate) use ssi_tracker::finish_txn;
