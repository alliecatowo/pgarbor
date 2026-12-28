//! The cumulative statistics of the server and of its databases (PG `pgstat_database.c`,
//! `pgstat_io.c`, `pgstat_wal.c`, `pgstat_checkpointer.c`, `pgstat_slru.c`). Like the statistics of
//! relations they live in memory.

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};

const BACKEND_SHARDS: usize = 64;

/// Public handshake metadata for a single live client backend. No keys or DER.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TlsStats {
    pub version: &'static str,
    pub cipher: &'static str,
    pub bits: i32,
    pub client_dn: Option<String>,
    /// Decimal, so a certificate serial never passes through a machine integer.
    pub client_serial: Option<String>,
    pub issuer_dn: Option<String>,
}

/// The SLRUs `pg_stat_slru` lists. PGArbor has none of them; only the pages PostgreSQL's notification
/// queue would zero are counted.
pub const SLRU_NAMES: [&str; 8] = [
    "commit_timestamp",
    "multixact_member",
    "multixact_offset",
    "notify",
    "serializable",
    "subtransaction",
    "transaction",
    "other",
];

/// Where `notify` is in [`SLRU_NAMES`].
const NOTIFY_SLRU: usize = 3;

/// What `pg_stat_database` counts for one database. Times are microseconds.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct DbStats {
    pub xact_commit: i64,
    pub xact_rollback: i64,
    pub blocks_read: i64,
    pub blocks_hit: i64,
    pub tuples_returned: i64,
    pub tuples_fetched: i64,
    pub tuples_inserted: i64,
    pub tuples_updated: i64,
    pub tuples_deleted: i64,
    pub deadlocks: i64,
    pub parallel_workers_to_launch: i64,
    pub parallel_workers_launched: i64,
    pub sessions: i64,
    pub session_us: i64,
    pub active_us: i64,
    pub idle_in_xact_us: i64,
    pub stats_reset: Option<i64>,
}

/// The counters of the server since each was last reset.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Server {
    pub archiver_reset: i64,
    pub bgwriter_reset: i64,
    pub checkpointer_reset: i64,
    pub wal_reset: i64,
    pub recovery_prefetch_reset: i64,
    pub io_reset: i64,
    pub slru_reset: [i64; 8],
    /// `pg_stat_slru.blks_zeroed`.
    pub slru_zeroed: [i64; 8],
    /// Checkpoints `CHECKPOINT` asked for; each is complete when it returns, as every commit is durable.
    pub checkpoints: i64,
    /// The log counts of `pg_stat_wal`.
    pub wal: IoCounts,
    /// The counts of `pg_stat_io`.
    pub io: IoCounts,
}

use crate::iocounts::IoCounts;
use crate::relstats::StatScope;
use crate::Oid;

/// I/O context buckets tracked directly for `pg_stat_io` (PG 18.7 `IOContext`), complementing the
/// thread-local `IoCounts` collected by the pager and container for `normal` operations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum IoContext {
    NormalRelation = 0,
    NormalTempRelation = 1,
    BulkRead = 2,
    BulkWrite = 3,
    Init = 4,
    Vacuum = 5,
}

impl IoContext {
    pub const COUNT: usize = 6;
}

/// Cumulative counts for one `(backend_type='client backend', object, context)` row in `pg_stat_io`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ContextIo {
    pub reads: u64,
    pub read_bytes: u64,
    pub writes: u64,
    pub write_bytes: u64,
    pub extends: u64,
    pub extend_bytes: u64,
    pub hits: u64,
    pub evictions: u64,
    pub reuses: u64,
}

impl ContextIo {
    pub fn plus(self, other: ContextIo) -> ContextIo {
        ContextIo {
            reads: self.reads.saturating_add(other.reads),
            read_bytes: self.read_bytes.saturating_add(other.read_bytes),
            writes: self.writes.saturating_add(other.writes),
            write_bytes: self.write_bytes.saturating_add(other.write_bytes),
            extends: self.extends.saturating_add(other.extends),
            extend_bytes: self.extend_bytes.saturating_add(other.extend_bytes),
            hits: self.hits.saturating_add(other.hits),
            evictions: self.evictions.saturating_add(other.evictions),
            reuses: self.reuses.saturating_add(other.reuses),
        }
    }
}

#[derive(Debug, Default)]
struct AtomicContextIo {
    reads: AtomicU64,
    read_bytes: AtomicU64,
    writes: AtomicU64,
    write_bytes: AtomicU64,
    extends: AtomicU64,
    extend_bytes: AtomicU64,
    hits: AtomicU64,
    evictions: AtomicU64,
    reuses: AtomicU64,
}

/// Atomic accumulator for `IoCounts` fields so `ServerStats::server()` never scans backend shards.
#[derive(Debug, Default)]
struct AtomicIoCounts {
    hits: AtomicU64,
    local_hits: AtomicU64,
    local_reads: AtomicU64,
    local_read_bytes: AtomicU64,
    local_writes: AtomicU64,
    local_write_bytes: AtomicU64,
    local_extends: AtomicU64,
    local_extend_bytes: AtomicU64,
    local_evictions: AtomicU64,
    reads: AtomicU64,
    read_bytes: AtomicU64,
    writes: AtomicU64,
    write_bytes: AtomicU64,
    extends: AtomicU64,
    extend_bytes: AtomicU64,
    evictions: AtomicU64,
    syncs: AtomicU64,
    wal_records: AtomicU64,
    wal_bytes: AtomicU64,
    wal_syncs: AtomicU64,
    deadlocks: AtomicU64,
    parallel_workers_to_launch: AtomicU64,
    parallel_workers_launched: AtomicU64,
    read_ns: AtomicU64,
    write_ns: AtomicU64,
    active_us: AtomicU64,
    idle_in_xact_us: AtomicU64,
}

macro_rules! atomic_io_add {
    ($dst:expr, $src:expr, $($field:ident),+ $(,)?) => {
        $(
            if $src.$field != 0 {
                $dst.$field.fetch_add($src.$field, Ordering::Relaxed);
            }
        )+
    };
}

macro_rules! atomic_io_load {
    ($src:expr, $($field:ident),+ $(,)?) => {
        IoCounts {
            $($field: $src.$field.load(Ordering::Relaxed),)+
        }
    };
}

macro_rules! atomic_io_zero {
    ($dst:expr, $($field:ident),+ $(,)?) => {
        $(
            $dst.$field.store(0, Ordering::Relaxed);
        )+
    };
}

impl AtomicIoCounts {
    fn add(&self, io: IoCounts) {
        atomic_io_add!(
            self,
            io,
            hits,
            local_hits,
            local_reads,
            local_read_bytes,
            local_writes,
            local_write_bytes,
            local_extends,
            local_extend_bytes,
            local_evictions,
            reads,
            read_bytes,
            writes,
            write_bytes,
            extends,
            extend_bytes,
            evictions,
            syncs,
            wal_records,
            wal_bytes,
            wal_syncs,
            deadlocks,
            parallel_workers_to_launch,
            parallel_workers_launched,
            read_ns,
            write_ns,
            active_us,
            idle_in_xact_us,
        );
    }

    fn load(&self) -> IoCounts {
        atomic_io_load!(
            self,
            hits,
            local_hits,
            local_reads,
            local_read_bytes,
            local_writes,
            local_write_bytes,
            local_extends,
            local_extend_bytes,
            local_evictions,
            reads,
            read_bytes,
            writes,
            write_bytes,
            extends,
            extend_bytes,
            evictions,
            syncs,
            wal_records,
            wal_bytes,
            wal_syncs,
            deadlocks,
            parallel_workers_to_launch,
            parallel_workers_launched,
            read_ns,
            write_ns,
            active_us,
            idle_in_xact_us,
        )
    }

    fn zero(&self) {
        atomic_io_zero!(
            self,
            hits,
            local_hits,
            local_reads,
            local_read_bytes,
            local_writes,
            local_write_bytes,
            local_extends,
            local_extend_bytes,
            local_evictions,
            reads,
            read_bytes,
            writes,
            write_bytes,
            extends,
            extend_bytes,
            evictions,
            syncs,
            wal_records,
            wal_bytes,
            wal_syncs,
            deadlocks,
            parallel_workers_to_launch,
            parallel_workers_launched,
            read_ns,
            write_ns,
            active_us,
            idle_in_xact_us,
        );
    }
}

impl AtomicContextIo {
    fn add(&self, src: ContextIo) {
        atomic_io_add!(
            self,
            src,
            reads,
            read_bytes,
            writes,
            write_bytes,
            extends,
            extend_bytes,
            hits,
            evictions,
            reuses,
        );
    }

    fn load(&self) -> ContextIo {
        ContextIo {
            reads: self.reads.load(Ordering::Relaxed),
            read_bytes: self.read_bytes.load(Ordering::Relaxed),
            writes: self.writes.load(Ordering::Relaxed),
            write_bytes: self.write_bytes.load(Ordering::Relaxed),
            extends: self.extends.load(Ordering::Relaxed),
            extend_bytes: self.extend_bytes.load(Ordering::Relaxed),
            hits: self.hits.load(Ordering::Relaxed),
            evictions: self.evictions.load(Ordering::Relaxed),
            reuses: self.reuses.load(Ordering::Relaxed),
        }
    }

    fn zero(&self) {
        atomic_io_zero!(
            self,
            reads,
            read_bytes,
            writes,
            write_bytes,
            extends,
            extend_bytes,
            hits,
            evictions,
            reuses,
        );
    }
}

#[derive(Debug, Default)]
struct MetaState {
    server: Server,
    /// Where the next entry of the notification queue would go, in bytes from its start.
    notify_head: u64,
    /// Committed/folded database counters (plus live-backend counters stored in `backends`).
    databases: HashMap<StatScope, DbStats>,
    /// When the statistics of a subscription were last reset.
    subscription_resets: HashMap<(StatScope, u32), i64>,
}

#[derive(Debug, Default)]
struct BackendEntry {
    scope: StatScope,
    /// Per-backend file work (`pg_stat_get_backend_io`), cleared by `reset_backend`.
    io: IoCounts,
    /// Per-backend strategy/context counts (`pg_stat_get_backend_io`), cleared by `reset_backend`.
    context_io: [ContextIo; IoContext::COUNT],
    /// Contributions to `DbStats` for `scope` since the last `reset_database(scope, true)`.
    db: DbStats,
    /// Last timestamp (us) up to which this session's lifetime was accounted in `db.session_us`.
    seen: i64,
}

#[repr(align(64))]
#[derive(Debug, Default)]
struct BackendShard(Mutex<HashMap<i32, BackendEntry>>);

impl BackendShard {
    fn lock(&self) -> MutexGuard<'_, HashMap<i32, BackendEntry>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

fn merge_db(dst: &mut DbStats, src: &DbStats) {
    dst.xact_commit += src.xact_commit;
    dst.xact_rollback += src.xact_rollback;
    dst.blocks_read += src.blocks_read;
    dst.blocks_hit += src.blocks_hit;
    dst.tuples_returned += src.tuples_returned;
    dst.tuples_fetched += src.tuples_fetched;
    dst.tuples_inserted += src.tuples_inserted;
    dst.tuples_updated += src.tuples_updated;
    dst.tuples_deleted += src.tuples_deleted;
    dst.deadlocks += src.deadlocks;
    dst.parallel_workers_to_launch += src.parallel_workers_to_launch;
    dst.parallel_workers_launched += src.parallel_workers_launched;
    dst.sessions += src.sessions;
    dst.session_us += src.session_us;
    dst.active_us += src.active_us;
    dst.idle_in_xact_us += src.idle_in_xact_us;
}

fn apply_flush_to_db(db: &mut DbStats, io: IoCounts, lived: i64, committed: bool, ends: bool, tuples: DbStats) {
    db.blocks_read += (io.reads + io.local_reads) as i64;
    db.blocks_hit += (io.hits + io.local_hits) as i64;
    db.deadlocks += io.deadlocks as i64;
    db.parallel_workers_to_launch += io.parallel_workers_to_launch as i64;
    db.parallel_workers_launched += io.parallel_workers_launched as i64;
    db.session_us += lived.max(0);
    db.active_us += io.active_us as i64;
    db.idle_in_xact_us += io.idle_in_xact_us as i64;
    db.xact_commit += i64::from(ends && committed);
    db.xact_rollback += i64::from(ends && !committed);
    db.tuples_returned += tuples.tuples_returned;
    db.tuples_fetched += tuples.tuples_fetched;
    db.tuples_inserted += tuples.tuples_inserted;
    db.tuples_updated += tuples.tuples_updated;
    db.tuples_deleted += tuples.tuples_deleted;
}

/// Part of [`crate::relstats::StatsStore`].
///
/// Lock order: always `meta` -> `backends[0..BACKEND_SHARDS]`.
#[derive(Debug)]
pub struct ServerStats {
    meta: RwLock<MetaState>,
    server_io: AtomicIoCounts,
    server_wal: AtomicIoCounts,
    context_io: [AtomicContextIo; IoContext::COUNT],
    cold_count: AtomicU64,
    cold_relations: RwLock<HashMap<(StatScope, Oid), u64>>,
    checkpoints: AtomicI64,
    backends: Box<[BackendShard; BACKEND_SHARDS]>,
}

impl Default for ServerStats {
    fn default() -> ServerStats {
        let now = crate::relstats::now_us();
        let server = Server {
            archiver_reset: now,
            bgwriter_reset: now,
            checkpointer_reset: now,
            wal_reset: now,
            recovery_prefetch_reset: now,
            io_reset: now,
            slru_reset: [now; 8],
            ..Server::default()
        };
        ServerStats {
            meta: RwLock::new(MetaState { server, ..MetaState::default() }),
            server_io: AtomicIoCounts::default(),
            server_wal: AtomicIoCounts::default(),
            context_io: std::array::from_fn(|_| AtomicContextIo::default()),
            cold_count: AtomicU64::new(0),
            cold_relations: RwLock::default(),
            checkpoints: AtomicI64::new(0),
            backends: Box::new(std::array::from_fn(|_| BackendShard::default())),
        }
    }
}

/// What `pg_stat_reset_shared` resets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shared {
    Archiver,
    Bgwriter,
    Checkpointer,
    Io,
    RecoveryPrefetch,
    Slru,
    Wal,
}

impl ServerStats {
    fn read_meta(&self) -> RwLockReadGuard<'_, MetaState> {
        self.meta.read().unwrap_or_else(|e| e.into_inner())
    }

    fn lock_meta(&self) -> RwLockWriteGuard<'_, MetaState> {
        self.meta.write().unwrap_or_else(|e| e.into_inner())
    }

    fn backend_shard(&self, pid: i32) -> &BackendShard {
        &self.backends[(pid as usize) & (BACKEND_SHARDS - 1)]
    }

    fn fold_backend_into_meta(meta: &mut MetaState, entry: BackendEntry) {
        merge_db(meta.databases.entry(entry.scope).or_default(), &entry.db);
    }

    /// Lock-free read of the `CHECKPOINT` counter (avoids taking `meta` on every commit).
    #[inline]
    pub fn checkpoints(&self) -> i64 {
        self.checkpoints.load(Ordering::Acquire)
    }

    pub fn server(&self) -> Server {
        let mut server = self.read_meta().server;
        server.io = self.server_io.load();
        server.wal = self.server_wal.load();
        server.checkpoints = self.checkpoints.load(Ordering::Acquire);
        server
    }

    pub fn database(&self, scope: StatScope) -> DbStats {
        let meta = self.read_meta();
        let mut db = meta.databases.get(&scope).copied().unwrap_or_default();
        for shard in self.backends.iter() {
            for entry in shard.lock().values() {
                if entry.scope == scope {
                    merge_db(&mut db, &entry.db);
                }
            }
        }
        db
    }

    pub fn update_database(&self, scope: StatScope, f: impl FnOnce(&mut DbStats)) {
        let mut meta = self.lock_meta();
        let db = meta.databases.entry(scope).or_default();
        for shard in self.backends.iter() {
            for entry in shard.lock().values_mut() {
                if entry.scope == scope {
                    merge_db(db, &entry.db);
                    entry.db = DbStats::default();
                }
            }
        }
        f(db);
    }

    /// `pg_stat_reset()` and the single-object resets note when the database was reset.
    pub fn reset_database(&self, scope: StatScope, counts: bool) {
        let now = crate::relstats::now_us();
        let mut meta = self.lock_meta();
        let db = meta.databases.entry(scope).or_default();
        if counts {
            *db = DbStats::default();
            for shard in self.backends.iter() {
                for entry in shard.lock().values_mut() {
                    if entry.scope == scope {
                        entry.db = DbStats::default();
                    }
                }
            }
        }
        db.stats_reset = Some(now);
    }

    /// `pg_stat_reset_subscription_stats` for one subscription.
    pub fn reset_subscription(&self, scope: StatScope, subscription: u32) {
        let now = crate::relstats::now_us();
        self.lock_meta().subscription_resets.insert((scope, subscription), now);
    }

    pub fn subscription_reset(&self, scope: StatScope, subscription: u32) -> Option<i64> {
        self.read_meta().subscription_resets.get(&(scope, subscription)).copied()
    }

    pub fn session_started(&self, scope: StatScope, pid: i32) {
        let now = crate::relstats::now_us();
        let mut meta = self.lock_meta();
        meta.databases.entry(scope).or_default().sessions += 1;
        let mut shard = self.backend_shard(pid).lock();
        if let Some(prev) = shard.insert(
            pid,
            BackendEntry {
                scope,
                io: IoCounts::default(),
                context_io: [ContextIo::default(); IoContext::COUNT],
                db: DbStats::default(),
                seen: now,
            },
        ) {
            Self::fold_backend_into_meta(&mut meta, prev);
        }
    }

    /// Record strategy/context I/O counts for `pg_stat_io` and `pg_stat_get_backend_io`.
    pub fn record_io(&self, pid: i32, ctx: IoContext, delta: ContextIo) {
        self.context_io[ctx as usize].add(delta);
        if pid != 0 {
            let mut shard = self.backend_shard(pid).lock();
            if let Some(entry) = shard.get_mut(&pid) {
                entry.context_io[ctx as usize] = entry.context_io[ctx as usize].plus(delta);
            }
        }
    }

    /// Load all server-wide strategy/context I/O buckets.
    pub fn context_io(&self) -> [ContextIo; IoContext::COUNT] {
        std::array::from_fn(|i| self.context_io[i].load())
    }

    /// Record that `rel`'s `pages` pages were rewritten outside shared buffers (e.g. tablespace
    /// move or `VACUUM (FULL)` beyond `wal_skip_threshold`), so the next scan reads them from disk.
    pub fn mark_cold(&self, scope: StatScope, rel: Oid, pages: u64) {
        if pages == 0 {
            return;
        }
        let mut cold = self.cold_relations.write().unwrap_or_else(|e| e.into_inner());
        if cold.insert((scope, rel), pages).is_none() {
            self.cold_count.fetch_add(1, Ordering::Release);
        }
    }

    /// Consume the cold page count for `rel`, if it was rewritten outside shared buffers.
    pub fn take_cold(&self, scope: StatScope, rel: Oid) -> Option<u64> {
        if self.cold_count.load(Ordering::Acquire) == 0 {
            return None;
        }
        let mut cold = self.cold_relations.write().unwrap_or_else(|e| e.into_inner());
        let removed = cold.remove(&(scope, rel));
        if removed.is_some() {
            self.cold_count.fetch_sub(1, Ordering::Release);
        }
        removed
    }

    /// Take over what backend `pid` did: file work, and the time its session has lived.
    pub fn flush(&self, scope: StatScope, pid: i32, io: IoCounts) {
        self.flush_txn(scope, pid, io, false, false, DbStats::default());
    }

    /// Combined transaction-end flush for backend I/O, server I/O/WAL, and database counters.
    /// In steady state, acquires only the backend's own shard mutex (no global lock contention).
    pub fn flush_txn(
        &self,
        scope: StatScope,
        pid: i32,
        io: IoCounts,
        committed: bool,
        ends: bool,
        tuples: DbStats,
    ) {
        let now = crate::relstats::now_us();
        self.server_io.add(io);
        self.server_wal.add(io);
        if pid != 0 {
            let mut shard = self.backend_shard(pid).lock();
            if let Some(entry) = shard.get_mut(&pid)
                && entry.scope == scope
            {
                entry.io = entry.io.plus(io);
                let lived = now - std::mem::replace(&mut entry.seen, now);
                apply_flush_to_db(&mut entry.db, io, lived, committed, ends, tuples);
                return;
            }
        }
        // Fallback when `pid == 0`, the backend is unregistered, or its scope differs.
        let mut meta = self.lock_meta();
        let mut lived = 0;
        if pid != 0 {
            let mut shard = self.backend_shard(pid).lock();
            if let Some(entry) = shard.get_mut(&pid) {
                entry.io = entry.io.plus(io);
                lived = now - std::mem::replace(&mut entry.seen, now);
            }
        }
        let db = meta.databases.entry(scope).or_default();
        apply_flush_to_db(db, io, lived, committed, ends, tuples);
    }

    /// The counts of a backend go with its session.
    pub fn session_ended(&self, pid: i32) {
        let mut meta = self.lock_meta();
        let removed = self.backend_shard(pid).lock().remove(&pid);
        if let Some(entry) = removed {
            Self::fold_backend_into_meta(&mut meta, entry);
        }
    }

    /// The file work of one live backend, `None` otherwise.
    pub fn backend(&self, pid: i32) -> Option<IoCounts> {
        self.backend_shard(pid).lock().get(&pid).map(|e| e.io)
    }

    /// The file work and strategy/context I/O counts of one live backend, `None` otherwise.
    pub fn backend_full(&self, pid: i32) -> Option<(IoCounts, [ContextIo; IoContext::COUNT])> {
        self.backend_shard(pid).lock().get(&pid).map(|e| (e.io, e.context_io))
    }

    pub fn reset_backend(&self, pid: i32) {
        if let Some(entry) = self.backend_shard(pid).lock().get_mut(&pid) {
            entry.io = IoCounts::default();
            entry.context_io = [ContextIo::default(); IoContext::COUNT];
        }
    }

    pub fn checkpoint(&self) {
        self.checkpoints.fetch_add(1, Ordering::Release);
    }

    pub fn reset(&self, what: Shared) {
        let now = crate::relstats::now_us();
        let mut meta = self.lock_meta();
        match what {
            Shared::Archiver => meta.server.archiver_reset = now,
            Shared::Bgwriter => meta.server.bgwriter_reset = now,
            Shared::Checkpointer => {
                meta.server.checkpointer_reset = now;
                self.checkpoints.store(0, Ordering::Release);
            }
            Shared::Io => {
                meta.server.io_reset = now;
                self.server_io.zero();
                for bucket in &self.context_io {
                    bucket.zero();
                }
            }
            Shared::RecoveryPrefetch => meta.server.recovery_prefetch_reset = now,
            Shared::Slru => {
                meta.server.slru_reset = [now; 8];
                meta.server.slru_zeroed = [0; 8];
            }
            Shared::Wal => {
                meta.server.wal_reset = now;
                self.server_wal.zero();
            }
        }
    }

    /// `pg_stat_reset_slru(target)`: a name PostgreSQL does not know resets `other`.
    pub fn reset_slru(&self, name: &str) {
        let at = SLRU_NAMES.iter().position(|n| *n == name).unwrap_or(SLRU_NAMES.len() - 1);
        let server = &mut self.lock_meta().server;
        (server.slru_reset[at], server.slru_zeroed[at]) = (crate::relstats::now_us(), 0);
    }

    /// Committed notifications, as `(channel length, payload length)`, go into the queue: count the
    /// pages PostgreSQL would zero for them (`asyncQueueAddEntries`).
    pub fn notify_queued(&self, entries: impl Iterator<Item = (usize, usize)>) {
        let mut entries = entries.peekable();
        if entries.peek().is_none() {
            return;
        }
        const PAGE: u64 = 8192;
        // An entry without channel and payload, aligned.
        const EMPTY: u64 = 24;
        let mut meta = self.lock_meta();
        let MetaState { server, notify_head, .. } = &mut *meta;
        let zeroed = &mut server.slru_zeroed[NOTIFY_SLRU];
        for (channel, payload) in entries {
            let length = (18 + channel + payload).next_multiple_of(8) as u64;
            if *notify_head == 0 {
                *zeroed += 1;
            }
            loop {
                let offset = *notify_head % PAGE;
                let fits = offset + length <= PAGE;
                let end = if fits { offset + length } else { PAGE };
                if end + EMPTY <= PAGE {
                    *notify_head += end - offset;
                } else {
                    *notify_head += PAGE - offset;
                    *zeroed += 1;
                }
                // What did not fit goes to the next page; no entry is as long as a page.
                if fits || offset == 0 {
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod notify_tests {
    use super::*;
    use crate::BranchId;
    use std::sync::Arc;
    use std::thread;

    #[test]
    fn large_notifications_take_a_new_page_each() {
        let stats = ServerStats::default();
        let zeroed = || stats.server().slru_zeroed[NOTIFY_SLRU];
        stats.notify_queued([(4, 4096)].into_iter());
        assert_eq!(zeroed(), 1);
        stats.notify_queued([(4, 4096)].into_iter());
        assert_eq!(zeroed(), 2);
        stats.notify_queued([(4, 1)].into_iter());
        assert_eq!(zeroed(), 2);
    }

    #[test]
    fn sharded_flush_txn_aggregates_and_resets_accurately() {
        let stats = Arc::new(ServerStats::default());
        let scope = (BranchId([3; 16]), 5);
        for pid in 1000..1008 {
            stats.session_started(scope, pid);
        }
        let handles: Vec<_> = (1000..1008)
            .map(|pid| {
                let stats = Arc::clone(&stats);
                thread::spawn(move || {
                    for _ in 0..50 {
                        let io = IoCounts { hits: 2, reads: 1, wal_records: 1, ..IoCounts::default() };
                        let tuples = DbStats { tuples_updated: 1, ..DbStats::default() };
                        stats.flush_txn(scope, pid, io, true, true, tuples);
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().expect("join thread");
        }
        let db = stats.database(scope);
        assert_eq!(db.sessions, 8);
        assert_eq!(db.xact_commit, 400);
        assert_eq!(db.tuples_updated, 400);
        assert_eq!(db.blocks_hit, 800);
        assert_eq!(db.blocks_read, 400);
        assert_eq!(stats.server().io.hits, 800);
        assert_eq!(stats.server().wal.wal_records, 400);
        assert_eq!(stats.backend(1000).unwrap().hits, 100);

        stats.reset_backend(1000);
        assert_eq!(stats.backend(1000).unwrap().hits, 0);
        assert_eq!(stats.server().io.hits, 800);

        stats.reset(Shared::Io);
        assert_eq!(stats.server().io.hits, 0);
        assert_eq!(stats.server().wal.wal_records, 400);

        stats.update_database(scope, |d| d.deadlocks += 7);
        assert_eq!(stats.database(scope).deadlocks, 7);
        assert_eq!(stats.database(scope).xact_commit, 400);

        for pid in 1000..1008 {
            stats.session_ended(pid);
        }
        assert_eq!(stats.database(scope).xact_commit, 400);
        assert_eq!(stats.server().wal.wal_records, 400);

        stats.reset_database(scope, true);
        let reset = stats.database(scope);
        assert_eq!(reset.xact_commit, 0);
        assert!(reset.stats_reset.is_some());

        stats.notify_queued(std::iter::empty());
        assert_eq!(stats.server().slru_zeroed[NOTIFY_SLRU], 0);
        stats.checkpoint();
        assert_eq!(stats.checkpoints(), 1);
        assert_eq!(stats.server().checkpoints, 1);
        stats.reset(Shared::Checkpointer);
        assert_eq!(stats.checkpoints(), 0);
    }
}
