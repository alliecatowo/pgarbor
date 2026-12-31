//! The cumulative statistics of relations and functions (PG `pgstat_relation.c`, `pgstat_function.c`).
//!
//! A transaction keeps what it counted in [`TxnStats`] and hands it to the [`StatsStore`] of the
//! engine when it ends, as a backend flushes its pending statistics. Counts of rows changed follow
//! the transaction and its subtransactions: those of rolled back changes leave dead rows behind.
//! Counts of reads and of function calls stand however the transaction ends. The store lives in
//! memory: a database opened again starts counting anew.
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicI64, Ordering};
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
            let removed = lock(&shard.0).relations.remove(&key);
            if let Some(s) = removed {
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

#[path = "relstats_txn.rs"]
mod relstats_txn;
pub use relstats_txn::TxnStats;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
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
