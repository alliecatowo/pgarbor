//! Per-transaction statistics collector ([`TxnStats`]) extracted from `relstats.rs`.
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex};

use super::{
    lock, now_us, Aborted, ChangeMark, Changes, Consistency, Data, FunctionStats, Maintenance,
    Pending, Prepared, RelStats, ScanCounter, StatScope, StatsStore,
};
use crate::serverstats::ServerStats;
use crate::Oid;

/// The statistics of one transaction.
#[derive(Debug)]
pub struct TxnStats {
    /// `track_counts` is off: what happens to relations is not counted.
    off: AtomicBool,
    store: Arc<StatsStore>,
    scope: StatScope,
    pending: Mutex<Pending>,
    /// The process ID of the session; 0 for work of the engine's own.
    backend: AtomicI32,
    /// The end of the transaction was counted in its database.
    ended: AtomicBool,
    /// Counts as a commit whichever way it ends (`ROLLBACK PREPARED`).
    ends_committed: AtomicBool,
    /// Whether this transaction wrote to temporary relations and/or non-temporary relations.
    wrote_temp: AtomicBool,
    wrote_non_temp: AtomicBool,
}

impl TxnStats {
    pub fn new(store: Arc<StatsStore>, scope: StatScope) -> TxnStats {
        TxnStats {
            store,
            scope,
            pending: Mutex::default(),
            off: AtomicBool::new(false),
            backend: AtomicI32::new(0),
            ended: AtomicBool::new(false),
            ends_committed: AtomicBool::new(false),
            wrote_temp: AtomicBool::new(false),
            wrote_non_temp: AtomicBool::new(false),
        }
    }

    /// Record whether a relation modified by this transaction is temporary (`pg_temp_*`).
    pub fn note_write_locality(&self, is_temp: bool) {
        if is_temp {
            self.wrote_temp.store(true, Ordering::Relaxed);
        } else {
            self.wrote_non_temp.store(true, Ordering::Relaxed);
        }
    }

    /// The transaction is one of session `pid`: its end counts in the statistics of the database.
    pub fn set_backend(&self, pid: i32) {
        self.backend.store(pid, Ordering::Relaxed);
    }

    pub fn server(&self) -> &ServerStats {
        &self.store.server
    }

    pub fn scope(&self) -> StatScope {
        self.scope
    }

    pub fn count_as_commit(&self) {
        self.ends_committed.store(true, Ordering::Relaxed);
    }

    /// `PREPARE TRANSACTION gid`: reads are flushed now, what was changed waits for the outcome.
    pub fn prepare(&self, gid: &str) {
        let (changes, dropped) = {
            let mut pending = lock(&self.pending);
            (std::mem::take(&mut pending.changes), std::mem::take(&mut pending.dropped))
        };
        lock(&self.store.prepared).insert((self.scope, gid.to_string()), Prepared { changes, dropped });
        self.ended.store(true, Ordering::Relaxed);
        self.finish(true);
    }

    /// The outcome of the prepared transaction `gid`, decided by a transaction of another session.
    pub fn resolve_prepared(&self, gid: &str, committed: bool) {
        let Some(Prepared { changes, dropped }) = lock(&self.store.prepared).remove(&(self.scope, gid.to_string())) else {
            return;
        };
        let other = TxnStats::new(Arc::clone(&self.store), self.scope);
        {
            let mut pending = lock(&other.pending);
            (pending.changes, pending.dropped) = (changes, dropped);
        }
        other.finish(committed);
    }

    // ---- counting ------------------------------------------------------------------------------

    /// Whether `track_counts` is on for what runs from here on.
    pub fn set_counting(&self, on: bool) {
        self.off.store(!on, Ordering::Relaxed);
    }

    fn counting(&self) -> bool {
        !self.off.load(Ordering::Relaxed)
    }

    /// The read counter of a relation.
    pub fn reads(&self, rel: Oid) -> Arc<ScanCounter> {
        if !self.counting() {
            // Counted into nothing.
            return Arc::default();
        }
        Arc::clone(lock(&self.pending).reads.entry(rel).or_default())
    }

    /// Rows inserted, updated and deleted by subtransaction `subxact`.
    pub fn changed(&self, subxact: u32, rel: Oid, inserted: i64, updated: i64, deleted: i64) {
        if !self.counting() {
            return;
        }
        let mut pending = lock(&self.pending);
        let changes = pending.changes.entry(rel).or_default().level(subxact);
        changes.inserted += inserted;
        changes.updated += updated;
        changes.deleted += deleted;
    }

    pub fn truncated(&self, subxact: u32, rel: Oid) {
        if !self.counting() {
            return;
        }
        let mut pending = lock(&self.pending);
        let changes = pending.changes.entry(rel).or_default().level(subxact);
        let before = changes.truncated.unwrap_or((changes.inserted, changes.updated, changes.deleted));
        *changes = Changes { truncated: Some(before), ..Changes::default() };
    }

    /// A tracked function starts. The result goes to [`Self::leave_call`].
    pub fn enter_call(&self, function: Oid) -> i64 {
        // PG `pgstat_init_function_usage`: the function has statistics from its first call on.
        let key = (self.scope, function);
        let mut data = lock(&self.store.data);
        if !data.gone.contains(&(self.scope, true, function)) {
            data.functions.entry(key).or_default();
        }
        drop(data);
        std::mem::take(&mut lock(&self.pending).nested_us)
    }

    pub fn leave_call(&self, function: Oid, before: i64, total_us: i64, count: bool) {
        let mut pending = lock(&self.pending);
        let nested = std::mem::replace(&mut pending.nested_us, before + total_us);
        if count {
            let f = pending.functions.entry(function).or_default();
            f.calls += 1;
            f.total_us += total_us;
            f.self_us += (total_us - nested).max(0);
        }
    }

    pub fn dropped(&self, subxact: u32, function: bool, oid: Oid) {
        lock(&self.pending).dropped.push((subxact, function, oid));
    }

    /// What the transaction has counted of its own changes, to go back to if a statement is run again.
    pub fn mark_changes(&self) -> ChangeMark {
        let pending = lock(&self.pending);
        ChangeMark { changes: pending.changes.clone(), dropped: pending.dropped.len() }
    }

    pub fn restore_changes(&self, mark: ChangeMark) {
        let mut pending = lock(&self.pending);
        pending.changes = mark.changes;
        pending.dropped.truncate(mark.dropped);
    }

    // ---- transaction boundaries ----------------------------------------------------------------

    pub fn release_subxacts(&self, from: u32, parent: u32) {
        let mut pending = lock(&self.pending);
        pending.changes.values_mut().for_each(|c| c.release(from, parent));
        for entry in &mut pending.dropped {
            if entry.0 >= from {
                entry.0 = parent;
            }
        }
    }

    pub fn rollback_subxacts(&self, from: u32) {
        let mut pending = lock(&self.pending);
        pending.changes.values_mut().for_each(|c| c.rollback_to(from));
        pending.dropped.retain(|d| d.0 < from);
    }

    /// The end of the transaction: flush what it counted.
    pub fn finish(&self, committed: bool) {
        let pending = std::mem::take(&mut *lock(&self.pending));
        let mut db = crate::serverstats::DbStats::default();
        if pending.reads.is_empty()
            && pending.changes.is_empty()
            && pending.maintenance.is_empty()
            && pending.functions.is_empty()
            && pending.dropped.is_empty()
        {
            self.flush_server(committed, db);
            return;
        }
        let now = now_us();
        let pid = self.backend.load(Ordering::Relaxed);
        let needs_meta = pid == 0
            || !pending.maintenance.is_empty()
            || !pending.dropped.is_empty()
            || pending.changes.values().any(|p| {
                p.levels.iter().any(|(_, c)| c.truncated.is_some() || (committed && c.deleted > c.inserted))
            });
        if !needs_meta {
            let mut shard = lock(&self.store.shard(pid).0);
            for (rel, counter) in &pending.reads {
                let [scans, returned, fetched, hot, newpage] = counter.load();
                let [blocks_fetched, blocks_hit] = counter.blocks();
                if ([scans, returned, fetched, hot, newpage], blocks_fetched) == ([0; 5], 0) {
                    continue;
                }
                db.tuples_returned += returned;
                db.tuples_fetched += fetched;
                let s = shard.relations.entry((self.scope, *rel)).or_default();
                s.numscans += scans;
                s.blocks_fetched += blocks_fetched;
                s.blocks_hit += blocks_hit;
                s.tuples_returned += returned;
                s.tuples_fetched += fetched;
                s.tuples_hot_updated += hot;
                s.tuples_newpage_updated += newpage;
                if scans > 0 {
                    s.lastscan = Some(now);
                }
            }
            for (rel, p) in pending.changes {
                let s = shard.relations.entry((self.scope, rel)).or_default();
                let Aborted { inserted, updated, deleted } = p.aborted;
                db.tuples_inserted += inserted;
                db.tuples_updated += updated;
                db.tuples_deleted += deleted;
                s.tuples_inserted += inserted;
                s.tuples_updated += updated;
                s.tuples_deleted += deleted;
                s.dead_tuples += inserted + updated;
                for (_, mut c) in p.levels {
                    if !committed {
                        c.untruncate();
                    }
                    db.tuples_inserted += c.inserted;
                    db.tuples_updated += c.updated;
                    db.tuples_deleted += c.deleted;
                    s.tuples_inserted += c.inserted;
                    s.tuples_updated += c.updated;
                    s.tuples_deleted += c.deleted;
                    if committed {
                        s.live_tuples += c.inserted - c.deleted;
                        s.dead_tuples += c.updated + c.deleted;
                        s.mod_since_analyze += c.inserted + c.updated + c.deleted;
                    } else {
                        s.dead_tuples += c.inserted + c.updated;
                    }
                    s.ins_since_vacuum += c.inserted;
                }
                s.ins_since_vacuum += inserted;
            }
            for (oid, f) in pending.functions {
                let s = shard.functions.entry((self.scope, oid)).or_default();
                s.calls += f.calls;
                s.total_us += f.total_us;
                s.self_us += f.self_us;
            }
            drop(shard);
            self.flush_server(committed, db);
            return;
        }
        let mut data = lock(&self.store.data);
        for (rel, counter) in &pending.reads {
            let [scans, returned, fetched, hot, newpage] = counter.load();
            let [blocks_fetched, blocks_hit] = counter.blocks();
            if ([scans, returned, fetched, hot, newpage], blocks_fetched) == ([0; 5], 0) || data.gone.contains(&(self.scope, false, *rel)) {
                continue;
            }
            db.tuples_returned += returned;
            db.tuples_fetched += fetched;
            let s = data.relations.entry((self.scope, *rel)).or_default();
            s.numscans += scans;
            s.blocks_fetched += blocks_fetched;
            s.blocks_hit += blocks_hit;
            s.tuples_returned += returned;
            s.tuples_fetched += fetched;
            s.tuples_hot_updated += hot;
            s.tuples_newpage_updated += newpage;
            if scans > 0 {
                s.lastscan = Some(now);
            }
        }
        for (rel, p) in pending.changes {
            if data.gone.contains(&(self.scope, false, rel)) {
                continue;
            }
            if p.levels.iter().any(|(_, c)| c.truncated.is_some() || (committed && c.deleted > c.inserted)) {
                self.store.fold_relation(&mut data, self.scope, rel);
            }
            let s = data.relations.entry((self.scope, rel)).or_default();
            let Aborted { inserted, updated, deleted } = p.aborted;
            db.tuples_inserted += inserted;
            db.tuples_updated += updated;
            db.tuples_deleted += deleted;
            s.tuples_inserted += inserted;
            s.tuples_updated += updated;
            s.tuples_deleted += deleted;
            s.dead_tuples += inserted + updated;
            for (_, mut c) in p.levels {
                if !committed {
                    c.untruncate();
                }
                db.tuples_inserted += c.inserted;
                db.tuples_updated += c.updated;
                db.tuples_deleted += c.deleted;
                s.tuples_inserted += c.inserted;
                s.tuples_updated += c.updated;
                s.tuples_deleted += c.deleted;
                if committed {
                    if c.truncated.is_some() {
                        (s.live_tuples, s.dead_tuples, s.ins_since_vacuum) = (0, 0, 0);
                    }
                    s.live_tuples = (s.live_tuples + c.inserted - c.deleted).max(0);
                    s.dead_tuples += c.updated + c.deleted;
                    s.mod_since_analyze += c.inserted + c.updated + c.deleted;
                } else {
                    s.dead_tuples += c.inserted + c.updated;
                }
                s.ins_since_vacuum += c.inserted;
            }
            s.ins_since_vacuum += inserted;
        }
        for (rel, work) in pending.maintenance.into_iter().filter(|_| committed) {
            if !data.gone.contains(&(self.scope, false, rel)) {
                self.store.fold_relation(&mut data, self.scope, rel);
                work.apply(data.relations.entry((self.scope, rel)).or_default(), true);
            }
        }
        for (oid, f) in pending.functions {
            if data.gone.contains(&(self.scope, true, oid)) {
                continue;
            }
            let s = data.functions.entry((self.scope, oid)).or_default();
            s.calls += f.calls;
            s.total_us += f.total_us;
            s.self_us += f.self_us;
        }
        for (_, function, oid) in pending.dropped.into_iter().filter(|_| committed) {
            data.gone.insert((self.scope, function, oid));
            let key = (self.scope, oid);
            if function {
                data.functions.remove(&key);
                for shard in self.store.shards.iter() {
                    lock(&shard.0).functions.remove(&key);
                }
            } else {
                data.relations.remove(&key);
                for shard in self.store.shards.iter() {
                    lock(&shard.0).relations.remove(&key);
                }
            }
        }
        drop(data);
        self.flush_server(committed, db);
    }

    /// The end of the transaction for the statistics of its database and of the server.
    fn flush_server(&self, committed: bool, tuples: crate::serverstats::DbStats) {
        let pid = self.backend.load(Ordering::Relaxed);
        let ends = pid != 0 && !self.ended.swap(true, Ordering::Relaxed);
        let committed = committed || self.ends_committed.load(Ordering::Relaxed);
        let mut io = crate::iocounts::take();
        if self.wrote_temp.swap(false, Ordering::Relaxed) && !self.wrote_non_temp.swap(false, Ordering::Relaxed) {
            crate::iocounts::reclassify_writes_as_local(&mut io);
        } else {
            self.wrote_non_temp.store(false, Ordering::Relaxed);
        }
        self.store.server.flush_txn(self.scope, pid, io, committed, ends, tuples);
    }

    /// Pruning of a page freed the line pointers of `removed` dead versions (PG `heap_page_prune_opt`). Not
    /// transactional.
    pub fn pruned(&self, rel: Oid, removed: usize) {
        if removed == 0 || !self.counting() {
            return;
        }
        let mut data = lock(&self.store.data);
        self.store.fold_relation(&mut data, self.scope, rel);
        if let Some(s) = data.relations.get_mut(&(self.scope, rel)) {
            s.dead_tuples = (s.dead_tuples - i64::try_from(removed).unwrap_or(i64::MAX)).max(0);
        }
    }

    /// VACUUM of a relation that now holds `live` rows. Not transactional.
    pub fn vacuumed(&self, rel: Oid, live: i64, dead: i64, elapsed_us: i64) {
        self.maintained(rel, Maintenance::Vacuum { live, dead, elapsed_us });
    }

    /// VACUUM of a TOAST relation, whose rows are not counted.
    pub fn vacuum_counted(&self, rel: Oid, elapsed_us: i64) {
        self.maintained(rel, Maintenance::ToastVacuum { elapsed_us });
    }

    /// ANALYZE of a relation with `live` rows. Not transactional.
    pub fn analyzed(&self, rel: Oid, live: i64, dead: i64, elapsed_us: i64) {
        self.maintained(rel, Maintenance::Analyze { live, dead, elapsed_us });
    }

    /// A client's command counts at once. An autovacuum worker's counts wait for its commit: who sees
    /// them sees the estimates it wrote (PostgreSQL writes those in place, before it reports), and a
    /// commit that fails leaves the table to be done again.
    fn maintained(&self, rel: Oid, work: Maintenance) {
        if !self.counting() {
            return;
        }
        if self.by_autovacuum() {
            lock(&self.pending).maintenance.push((rel, work));
            return;
        }
        let mut data = lock(&self.store.data);
        self.store.fold_relation(&mut data, self.scope, rel);
        work.apply(data.relations.entry((self.scope, rel)).or_default(), false);
    }

    fn by_autovacuum(&self) -> bool {
        lock(&self.store.autovacuum).contains(&self.backend.load(Ordering::Relaxed))
    }

    // ---- reading -------------------------------------------------------------------------------

    fn read<T: Copy>(
        &self,
        consistency: Consistency,
        oid: Oid,
        seen: fn(&mut Pending) -> &mut HashMap<Oid, Option<T>>,
        merged: fn(&StatsStore, &Data, StatScope, Oid) -> Option<T>,
        of: fn(&Data) -> &HashMap<(StatScope, Oid), T>,
    ) -> Option<T> {
        let mut pending = lock(&self.pending);
        match consistency {
            Consistency::None => {
                let data = lock(&self.store.data);
                merged(&self.store, &data, self.scope, oid)
            }
            Consistency::Cache => *seen(&mut pending).entry(oid).or_insert_with(|| {
                let data = lock(&self.store.data);
                merged(&self.store, &data, self.scope, oid)
            }),
            Consistency::Snapshot => of(self.take_snapshot(&mut pending)).get(&(self.scope, oid)).copied(),
        }
    }

    /// The snapshot of `stats_fetch_consistency = snapshot`, which the first read of any statistics
    /// takes of all of them.
    fn take_snapshot<'a>(&self, pending: &'a mut Pending) -> &'a Data {
        let seen_slru = &mut pending.seen_slru;
        let (_, data) = pending.snapshot.get_or_insert_with(|| {
            *seen_slru = Some(self.store.server.server().slru_zeroed);
            let data = lock(&self.store.data);
            (now_us(), Arc::new(self.store.merged_data(&data)))
        });
        data
    }

    /// `pg_stat_slru.blks_zeroed` as this transaction sees it.
    pub fn slru_zeroed(&self, consistency: Consistency) -> [i64; 8] {
        let live = || self.store.server.server().slru_zeroed;
        let mut pending = lock(&self.pending);
        match consistency {
            Consistency::None => live(),
            Consistency::Cache => *pending.seen_slru.get_or_insert_with(live),
            Consistency::Snapshot => {
                self.take_snapshot(&mut pending);
                pending.seen_slru.unwrap_or_else(live)
            }
        }
    }

    pub fn relation(&self, rel: Oid, consistency: Consistency) -> Option<RelStats> {
        self.read(consistency, rel, |p| &mut p.seen_relations, StatsStore::read_relation_merged, |d| &d.relations)
    }

    pub fn function(&self, function: Oid, consistency: Consistency) -> Option<FunctionStats> {
        self.read(consistency, function, |p| &mut p.seen_functions, StatsStore::read_function_merged, |d| &d.functions)
    }

    /// Pages of a relation that this transaction alone asked for, and those found in the cache.
    pub fn xact_blocks(&self, rel: Oid) -> [i64; 2] {
        lock(&self.pending).reads.get(&rel).map_or([0; 2], |c| c.blocks())
    }

    /// The counts of this transaction alone: `[scans, returned, fetched, inserted, updated, deleted, hot updated, new-page updated]`.
    pub fn xact_relation(&self, rel: Oid) -> [i64; 8] {
        let pending = lock(&self.pending);
        let mut out = [0; 8];
        if let Some(c) = pending.reads.get(&rel) {
            [out[0], out[1], out[2], out[6], out[7]] = c.load();
        }
        if let Some(p) = pending.changes.get(&rel) {
            let Aborted { inserted, updated, deleted } = p.aborted;
            (out[3], out[4], out[5]) = (inserted, updated, deleted);
            for (_, c) in &p.levels {
                out[3] += c.inserted;
                out[4] += c.updated;
                out[5] += c.deleted;
            }
        }
        out
    }

    pub fn xact_function(&self, function: Oid) -> Option<FunctionStats> {
        lock(&self.pending).functions.get(&function).copied()
    }

    /// Whether the store holds statistics of the object.
    pub fn exists(&self, function: bool, oid: Oid) -> bool {
        let data = lock(&self.store.data);
        if function {
            self.store.read_function_merged(&data, self.scope, oid).is_some()
        } else {
            self.store.read_relation_merged(&data, self.scope, oid).is_some()
        }
    }

    pub fn snapshot_time(&self) -> Option<i64> {
        lock(&self.pending).snapshot.as_ref().map(|(at, _)| *at)
    }

    /// `pg_stat_clear_snapshot()`.
    pub fn clear_snapshot(&self) {
        let mut pending = lock(&self.pending);
        pending.seen_relations.clear();
        pending.seen_functions.clear();
        pending.snapshot = None;
        pending.seen_slru = None;
    }

    /// `pg_stat_reset()`: everything this database counted starts again at zero.
    pub fn reset(&self) {
        let mut data = lock(&self.store.data);
        data.relations.iter_mut().filter(|(k, _)| k.0 == self.scope).for_each(|(_, s)| *s = RelStats::default());
        data.functions.iter_mut().filter(|(k, _)| k.0 == self.scope).for_each(|(_, s)| *s = FunctionStats::default());
        for shard in self.store.shards.iter() {
            let mut guard = lock(&shard.0);
            guard.relations.iter_mut().filter(|(k, _)| k.0 == self.scope).for_each(|(_, s)| *s = RelStats::default());
            guard.functions.iter_mut().filter(|(k, _)| k.0 == self.scope).for_each(|(_, s)| *s = FunctionStats::default());
        }
    }

    /// `pg_stat_reset_single_table_counters` / `_function_counters`.
    pub fn reset_one(&self, function: bool, oid: Oid) {
        let mut data = lock(&self.store.data);
        let key = (self.scope, oid);
        if function {
            let had = data.functions.contains_key(&key)
                || self.store.shards.iter().any(|s| lock(&s.0).functions.contains_key(&key));
            if had {
                data.functions.insert(key, FunctionStats::default());
                for shard in self.store.shards.iter() {
                    lock(&shard.0).functions.remove(&key);
                }
            }
        } else {
            let had = data.relations.contains_key(&key)
                || self.store.shards.iter().any(|s| lock(&s.0).relations.contains_key(&key));
            if had {
                data.relations.insert(key, RelStats::default());
                for shard in self.store.shards.iter() {
                    lock(&shard.0).relations.remove(&key);
                }
            }
        }
        drop(data);
        let mut pending = lock(&self.pending);
        if function {
            pending.seen_functions.remove(&oid);
        } else {
            pending.seen_relations.remove(&oid);
        }
    }
}

