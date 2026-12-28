//! The cumulative statistics of relations and functions (PG `pgstat_relation.c`, `pgstat_function.c`).
//!
//! A transaction keeps what it counted in [`TxnStats`] and hands it to the [`StatsStore`] of the
//! engine when it ends, as a backend flushes its pending statistics. Counts of rows changed follow
//! the transaction and its subtransactions: those of rolled back changes leave dead rows behind.
//! Counts of reads and of function calls stand however the transaction ends. The store lives in
//! memory: a database opened again starts counting anew.
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use crate::serverstats::ServerStats;
use crate::time::{SystemTime, UNIX_EPOCH};
use crate::{BranchId, Oid};

/// What one database of one branch counts apart from the others.
pub type StatScope = (BranchId, Oid);

/// The counters of one table or index. Times are microseconds since 2000-01-01.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RelStats {
    pub numscans: i64,
    /// Pages of the relation asked for, and those of them found in the cache.
    pub blocks_fetched: i64,
    pub blocks_hit: i64,
    pub lastscan: Option<i64>,
    pub tuples_returned: i64,
    pub tuples_fetched: i64,
    pub tuples_inserted: i64,
    pub tuples_updated: i64,
    pub tuples_deleted: i64,
    pub tuples_hot_updated: i64,
    pub tuples_newpage_updated: i64,
    pub live_tuples: i64,
    pub dead_tuples: i64,
    pub mod_since_analyze: i64,
    pub ins_since_vacuum: i64,
    pub last_vacuum: Option<i64>,
    pub last_analyze: Option<i64>,
    pub vacuum_count: i64,
    pub analyze_count: i64,
    /// Microseconds spent in VACUUM and in ANALYZE.
    pub total_vacuum_us: i64,
    pub total_analyze_us: i64,
    /// The same for what autovacuum did, which is counted apart.
    pub last_autovacuum: Option<i64>,
    pub last_autoanalyze: Option<i64>,
    pub autovacuum_count: i64,
    pub autoanalyze_count: i64,
    pub total_autovacuum_us: i64,
    pub total_autoanalyze_us: i64,
}

impl RelStats {
    fn count_vacuum(&mut self, auto: bool, elapsed_us: i64) {
        let (last, count, total) = if auto {
            (&mut self.last_autovacuum, &mut self.autovacuum_count, &mut self.total_autovacuum_us)
        } else {
            (&mut self.last_vacuum, &mut self.vacuum_count, &mut self.total_vacuum_us)
        };
        *last = Some(now_us());
        *count += 1;
        *total += elapsed_us;
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FunctionStats {
    pub calls: i64,
    pub total_us: i64,
    pub self_us: i64,
}

const STATS_SHARDS: usize = 64;

#[derive(Clone, Debug, Default)]
struct ShardData {
    relations: HashMap<(StatScope, Oid), RelStats>,
    functions: HashMap<(StatScope, Oid), FunctionStats>,
}

#[repr(align(64))]
#[derive(Debug, Default)]
struct StatsShard(Mutex<ShardData>);

fn merge_opt_max(dst: &mut Option<i64>, src: Option<i64>) {
    *dst = match (*dst, src) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    };
}

fn merge_rel(dst: &mut RelStats, src: &RelStats) {
    dst.numscans += src.numscans;
    dst.blocks_fetched += src.blocks_fetched;
    dst.blocks_hit += src.blocks_hit;
    merge_opt_max(&mut dst.lastscan, src.lastscan);
    dst.tuples_returned += src.tuples_returned;
    dst.tuples_fetched += src.tuples_fetched;
    dst.tuples_inserted += src.tuples_inserted;
    dst.tuples_updated += src.tuples_updated;
    dst.tuples_deleted += src.tuples_deleted;
    dst.tuples_hot_updated += src.tuples_hot_updated;
    dst.tuples_newpage_updated += src.tuples_newpage_updated;
    dst.live_tuples += src.live_tuples;
    dst.dead_tuples += src.dead_tuples;
    dst.mod_since_analyze += src.mod_since_analyze;
    dst.ins_since_vacuum += src.ins_since_vacuum;
    merge_opt_max(&mut dst.last_vacuum, src.last_vacuum);
    merge_opt_max(&mut dst.last_analyze, src.last_analyze);
    dst.vacuum_count += src.vacuum_count;
    dst.analyze_count += src.analyze_count;
    dst.total_vacuum_us += src.total_vacuum_us;
    dst.total_analyze_us += src.total_analyze_us;
    merge_opt_max(&mut dst.last_autovacuum, src.last_autovacuum);
    merge_opt_max(&mut dst.last_autoanalyze, src.last_autoanalyze);
    dst.autovacuum_count += src.autovacuum_count;
    dst.autoanalyze_count += src.autoanalyze_count;
    dst.total_autovacuum_us += src.total_autovacuum_us;
    dst.total_autoanalyze_us += src.total_autoanalyze_us;
}

fn merge_fn(dst: &mut FunctionStats, src: &FunctionStats) {
    dst.calls += src.calls;
    dst.total_us += src.total_us;
    dst.self_us += src.self_us;
}

#[derive(Clone, Debug, Default)]
struct Data {
    relations: HashMap<(StatScope, Oid), RelStats>,
    functions: HashMap<(StatScope, Oid), FunctionStats>,
    /// Dropped objects, whether a function: what a session counted before it saw the drop is not kept.
    gone: HashSet<(StatScope, bool, Oid)>,
}

/// The statistics all sessions of an engine share.
///
/// Lock order: always `data` -> `shards[0..STATS_SHARDS]`.
#[derive(Debug)]
pub struct StatsStore {
    data: Mutex<Data>,
    /// Per-backend delta shards so steady-state `TxnStats::finish` does not contend on `data`.
    shards: Box<[StatsShard; STATS_SHARDS]>,
    server: ServerStats,
    /// What transactions waiting for `COMMIT PREPARED` changed, by identifier.
    prepared: Mutex<HashMap<(StatScope, String), Prepared>>,
    /// The backend ids of running autovacuum workers.
    autovacuum: Mutex<HashSet<i32>>,
}

impl Default for StatsStore {
    fn default() -> StatsStore {
        StatsStore {
            data: Mutex::default(),
            shards: Box::new(std::array::from_fn(|_| StatsShard::default())),
            server: ServerStats::default(),
            prepared: Mutex::default(),
            autovacuum: Mutex::default(),
        }
    }
}

impl StatsStore {
    pub fn server(&self) -> &ServerStats {
        &self.server
    }

    fn shard(&self, pid: i32) -> &StatsShard {
        &self.shards[(pid as usize) & (STATS_SHARDS - 1)]
    }

    fn fold_relation(&self, data: &mut Data, scope: StatScope, rel: Oid) {
        let key = (scope, rel);
        let mut combined = data.relations.get(&key).copied();
        for shard in self.shards.iter() {
            if let Some(s) = lock(&shard.0).relations.remove(&key) {
                match &mut combined {
                    Some(dst) => merge_rel(dst, &s),
                    None => combined = Some(s),
                }
            }
        }
        if let Some(mut s) = combined {
            s.live_tuples = s.live_tuples.max(0);
            data.relations.insert(key, s);
        }
    }

    fn read_relation_merged(&self, data: &Data, scope: StatScope, rel: Oid) -> Option<RelStats> {
        if data.gone.contains(&(scope, false, rel)) {
            return None;
        }
        let key = (scope, rel);
        let mut combined = data.relations.get(&key).copied();
        for shard in self.shards.iter() {
            if let Some(s) = lock(&shard.0).relations.get(&key) {
                match &mut combined {
                    Some(dst) => merge_rel(dst, s),
                    None => combined = Some(*s),
                }
            }
        }
        if let Some(s) = &mut combined {
            s.live_tuples = s.live_tuples.max(0);
        }
        combined
    }

    fn read_function_merged(&self, data: &Data, scope: StatScope, oid: Oid) -> Option<FunctionStats> {
        if data.gone.contains(&(scope, true, oid)) {
            return None;
        }
        let key = (scope, oid);
        let mut combined = data.functions.get(&key).copied();
        for shard in self.shards.iter() {
            if let Some(s) = lock(&shard.0).functions.get(&key) {
                match &mut combined {
                    Some(dst) => merge_fn(dst, s),
                    None => combined = Some(*s),
                }
            }
        }
        combined
    }

    fn merged_data(&self, data: &Data) -> Data {
        let mut out = data.clone();
        for shard in self.shards.iter() {
            let guard = lock(&shard.0);
            for (&(scope, oid), s) in &guard.relations {
                if !out.gone.contains(&(scope, false, oid)) {
                    merge_rel(out.relations.entry((scope, oid)).or_default(), s);
                }
            }
            for (&(scope, oid), f) in &guard.functions {
                if !out.gone.contains(&(scope, true, oid)) {
                    merge_fn(out.functions.entry((scope, oid)).or_default(), f);
                }
            }
        }
        for s in out.relations.values_mut() {
            s.live_tuples = s.live_tuples.max(0);
        }
        out
    }

    /// What the backend `pid` vacuums and analyzes counts as autovacuum's while `on`.
    pub fn set_autovacuum_backend(&self, pid: i32, on: bool) {
        let mut pids = lock(&self.autovacuum);
        if on {
            pids.insert(pid);
        } else {
            pids.remove(&pid);
        }
    }

    /// What is counted of a relation now.
    pub fn relation(&self, scope: StatScope, rel: Oid) -> Option<RelStats> {
        let data = lock(&self.data);
        self.read_relation_merged(&data, scope, rel)
    }

    /// The relations with changes that no VACUUM or ANALYZE has taken in yet, by database.
    pub fn changed_relations(&self) -> HashMap<StatScope, Vec<(Oid, RelStats)>> {
        let merged = {
            let data = lock(&self.data);
            self.merged_data(&data)
        };
        let mut changed: HashMap<StatScope, Vec<(Oid, RelStats)>> = HashMap::new();
        for ((scope, rel), s) in merged.relations {
            if s.mod_since_analyze > 0 || s.dead_tuples > 0 || s.ins_since_vacuum > 0 {
                changed.entry(scope).or_default().push((rel, s));
            }
        }
        changed
    }
}

#[derive(Debug, Default)]
struct Prepared {
    changes: HashMap<Oid, RelPending>,
    dropped: Vec<(u32, bool, Oid)>,
}

/// Reads of one relation by the running transaction, counted by the scans that hold it.
#[derive(Debug, Default)]
pub struct ScanCounter {
    pub scans: AtomicI64,
    pub returned: AtomicI64,
    pub fetched: AtomicI64,
    pub hot_updated: AtomicI64,
    pub newpage_updated: AtomicI64,
    pub blocks_fetched: AtomicI64,
    pub blocks_hit: AtomicI64,
}

impl ScanCounter {
    /// Pages asked for and pages found in the cache.
    fn blocks(&self) -> [i64; 2] {
        [&self.blocks_fetched, &self.blocks_hit].map(|c| c.load(Ordering::Relaxed))
    }

    fn load(&self) -> [i64; 5] {
        [&self.scans, &self.returned, &self.fetched, &self.hot_updated, &self.newpage_updated]
            .map(|c| c.load(Ordering::Relaxed))
    }
}

/// Rows a subtransaction changed in one relation.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Changes {
    inserted: i64,
    updated: i64,
    deleted: i64,
    /// The relation was truncated: the counts above are those made since, and these those before.
    truncated: Option<(i64, i64, i64)>,
}

impl Changes {
    /// Take back a TRUNCATE that does not stay.
    fn untruncate(&mut self) {
        if let Some((inserted, updated, deleted)) = self.truncated.take() {
            (self.inserted, self.updated, self.deleted) = (inserted, updated, deleted);
        }
    }
}

/// What rolled back changes leave: they happened, and their rows are dead.
#[derive(Clone, Copy, Debug, Default)]
struct Aborted {
    inserted: i64,
    updated: i64,
    deleted: i64,
}

#[derive(Clone, Debug, Default)]
struct RelPending {
    /// Ascending by subtransaction, one entry each.
    levels: Vec<(u32, Changes)>,
    aborted: Aborted,
}

impl RelPending {
    fn level(&mut self, subxact: u32) -> &mut Changes {
        if self.levels.last().is_none_or(|(s, _)| *s != subxact) {
            self.levels.push((subxact, Changes::default()));
        }
        let at = self.levels.len() - 1;
        &mut self.levels[at].1
    }

    fn abort(&mut self, mut changes: Changes) {
        changes.untruncate();
        self.aborted.inserted += changes.inserted;
        self.aborted.updated += changes.updated;
        self.aborted.deleted += changes.deleted;
    }

    fn rollback_to(&mut self, from: u32) {
        while let Some(&(subxact, changes)) = self.levels.last() {
            if subxact < from {
                break;
            }
            self.levels.pop();
            self.abort(changes);
        }
    }

    fn release(&mut self, from: u32, parent: u32) {
        let at = self.levels.partition_point(|(s, _)| *s < from);
        let children: Vec<(u32, Changes)> = self.levels.drain(at..).collect();
        for (_, child) in children {
            let into = self.level(parent);
            if child.truncated.is_some() {
                let before = into.truncated.unwrap_or((into.inserted, into.updated, into.deleted));
                *into = Changes { truncated: Some(before), ..child };
            } else {
                into.inserted += child.inserted;
                into.updated += child.updated;
                into.deleted += child.deleted;
            }
        }
    }
}

#[derive(Debug, Default)]
struct Pending {
    changes: HashMap<Oid, RelPending>,
    reads: HashMap<Oid, Arc<ScanCounter>>,
    functions: HashMap<Oid, FunctionStats>,
    /// Time the calls made by the running tracked function have taken.
    nested_us: i64,
    /// Objects the transaction dropped, by subtransaction: their statistics go away when the drop commits.
    dropped: Vec<(u32, bool, Oid)>,
    /// What `stats_fetch_consistency` makes the transaction keep seeing.
    seen_relations: HashMap<Oid, Option<RelStats>>,
    seen_functions: HashMap<Oid, Option<FunctionStats>>,
    snapshot: Option<(i64, Arc<Data>)>,
    seen_slru: Option<[i64; 8]>,
    /// VACUUM and ANALYZE of an autovacuum worker, counted when its transaction has committed.
    maintenance: Vec<(Oid, Maintenance)>,
}

/// What a finished VACUUM or ANALYZE counts.
#[derive(Clone, Copy, Debug)]
enum Maintenance {
    Vacuum { live: i64, dead: i64, elapsed_us: i64 },
    ToastVacuum { elapsed_us: i64 },
    Analyze { live: i64, dead: i64, elapsed_us: i64 },
}

impl Maintenance {
    fn apply(self, s: &mut RelStats, auto: bool) {
        match self {
            Maintenance::Vacuum { live, dead, elapsed_us } => {
                (s.live_tuples, s.dead_tuples, s.ins_since_vacuum) = (live, dead, 0);
                s.count_vacuum(auto, elapsed_us);
            }
            Maintenance::ToastVacuum { elapsed_us } => {
                s.ins_since_vacuum = 0;
                s.count_vacuum(auto, elapsed_us);
            }
            Maintenance::Analyze { live, dead, elapsed_us } => {
                if auto && s.dead_tuples > dead {
                    // Concurrent DML committed after this autoanalyze's snapshot;
                    // keep the newer dead-tuple count so autovacuum still vacuums it.
                    let concurrent_dead = s.dead_tuples - dead;
                    s.live_tuples = (live - concurrent_dead).max(0);
                    s.mod_since_analyze = concurrent_dead;
                } else {
                    (s.live_tuples, s.dead_tuples, s.mod_since_analyze) = (live, dead, 0);
                }
                let (last, count, total) = if auto {
                    (&mut s.last_autoanalyze, &mut s.autoanalyze_count, &mut s.total_autoanalyze_us)
                } else {
                    (&mut s.last_analyze, &mut s.analyze_count, &mut s.total_analyze_us)
                };
                *last = Some(now_us());
                *count += 1;
                *total += elapsed_us;
            }
        }
    }
}

/// `stats_fetch_consistency`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Consistency {
    None,
    Cache,
    Snapshot,
}

/// Now, in microseconds since 2000-01-01.
pub(crate) fn now_us() -> i64 {
    const PG_EPOCH_OFFSET_US: i64 = 946_684_800_000_000;
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_micros() as i64).unwrap_or(0) - PG_EPOCH_OFFSET_US
}

/// [`TxnStats::mark_changes`].
#[derive(Debug)]
pub struct ChangeMark {
    changes: HashMap<Oid, RelPending>,
    dropped: usize,
}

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

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn rolled_back_and_truncated_changes_count_as_postgresql_does() {
        let store = Arc::new(StatsStore::default());
        let scope = (BranchId([1; 16]), 5);
        let stats = TxnStats::new(Arc::clone(&store), scope);
        let rel = 100;
        stats.changed(0, rel, 2, 0, 0);
        stats.truncated(0, rel);
        stats.changed(0, rel, 1, 0, 0);
        stats.changed(1, rel, 3, 1, 0);
        stats.rollback_subxacts(1);
        stats.finish(true);
        let s = TxnStats::new(store, scope).relation(rel, Consistency::None).unwrap_or_default();
        assert_eq!((s.tuples_inserted, s.tuples_updated, s.live_tuples, s.dead_tuples), (4, 1, 1, 0));
    }

    #[test]
    fn sharded_finish_merges_reads_updates_deletes_and_drops() {
        let store = Arc::new(StatsStore::default());
        let scope = (BranchId([4; 16]), 5);
        let rel = 16384;
        for pid in 1000..1008 {
            store.server().session_started(scope, pid);
        }
        let handles: Vec<_> = (1000..1008)
            .map(|pid| {
                let store = Arc::clone(&store);
                thread::spawn(move || {
                    for _ in 0..50 {
                        let tx = TxnStats::new(Arc::clone(&store), scope);
                        tx.set_backend(pid);
                        let reads = tx.reads(rel);
                        reads.scans.fetch_add(1, Ordering::Relaxed);
                        reads.fetched.fetch_add(1, Ordering::Relaxed);
                        reads.blocks_hit.fetch_add(2, Ordering::Relaxed);
                        reads.blocks_fetched.fetch_add(2, Ordering::Relaxed);
                        tx.changed(0, rel, 0, 1, 0);
                        tx.finish(true);
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().expect("join thread");
        }
        let got = store.relation(scope, rel).expect("relation stats");
        assert_eq!(got.numscans, 400);
        assert_eq!(got.tuples_fetched, 400);
        assert_eq!(got.tuples_updated, 400);
        assert_eq!(got.dead_tuples, 400);
        assert_eq!(got.blocks_hit, 800);
        assert!(got.lastscan.is_some());
        assert_eq!(store.server().database(scope).tuples_updated, 400);
        assert_eq!(store.server().database(scope).xact_commit, 400);

        // Net delete folds shards and clamps live_tuples to 0.
        let del = TxnStats::new(Arc::clone(&store), scope);
        del.set_backend(1000);
        del.changed(0, rel, 0, 0, 5);
        del.finish(true);
        let after_del = store.relation(scope, rel).expect("after delete");
        assert_eq!(after_del.live_tuples, 0);
        assert_eq!(after_del.tuples_deleted, 5);

        // Dropping removes from both base and shards.
        let drop_tx = TxnStats::new(Arc::clone(&store), scope);
        drop_tx.set_backend(1001);
        drop_tx.dropped(0, false, rel);
        drop_tx.finish(true);
        assert!(store.relation(scope, rel).is_none());
        assert!(!TxnStats::new(Arc::clone(&store), scope).exists(false, rel));
    }

    #[test]
    fn empty_finish_skips_relation_store_and_commits_db_stat() {
        let store = Arc::new(StatsStore::default());
        let scope = (BranchId([5; 16]), 5);
        store.server().session_started(scope, 1000);
        let tx = TxnStats::new(Arc::clone(&store), scope);
        tx.set_backend(1000);
        tx.finish(true);
        assert_eq!(store.server().database(scope).xact_commit, 1);
        assert!(store.changed_relations().is_empty());
    }

    #[test]
    fn autoanalyze_preserves_concurrent_dead_tuples() {
        let store = Arc::new(StatsStore::default());
        let scope = (BranchId([6; 16]), 5);
        let rel = 16385;
        store.server().session_started(scope, 1000);
        store.server().session_started(scope, 1001);
        store.set_autovacuum_backend(1001, true);

        let ins = TxnStats::new(Arc::clone(&store), scope);
        ins.set_backend(1000);
        ins.changed(0, rel, 1000, 0, 0);
        ins.finish(true);

        // Autovacuum snapshots the table before concurrent deletes commit.
        let av = TxnStats::new(Arc::clone(&store), scope);
        av.set_backend(1001);
        av.analyzed(rel, 1000, 0, 10);

        let del = TxnStats::new(Arc::clone(&store), scope);
        del.set_backend(1000);
        del.changed(0, rel, 0, 0, 499);
        del.finish(true);

        av.finish(true);
        let s = store.relation(scope, rel).expect("relation stats");
        assert_eq!(s.dead_tuples, 499);
        assert_eq!(s.live_tuples, 501);
        assert_eq!(s.mod_since_analyze, 499);
        assert_eq!(s.autoanalyze_count, 1);
    }
}
