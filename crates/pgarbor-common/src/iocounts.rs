//! What the running thread did with the database file. The pager and the container count here; the
//! statistics take the counts over at the end of a transaction, and EXPLAIN reads them around a node.
//! A thread of the engine runs one statement at a time, so what it counts meanwhile is that statement's.

use std::cell::Cell;

/// Counts of the file work of one thread (or a sum of such counts).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IoCounts {
    /// Pages found in the page cache.
    pub hits: u64,
    /// Pages of temporary tables found in the cache and read from the file, which are not among the two above.
    pub local_hits: u64,
    pub local_reads: u64,
    pub local_read_bytes: u64,
    pub local_writes: u64,
    pub local_write_bytes: u64,
    pub local_extends: u64,
    pub local_extend_bytes: u64,
    pub local_evictions: u64,
    /// Pages read from the file.
    pub reads: u64,
    pub read_bytes: u64,
    /// Pages written to the file.
    pub writes: u64,
    pub write_bytes: u64,
    /// Pages by which the file grew.
    pub extends: u64,
    pub extend_bytes: u64,
    pub evictions: u64,
    /// Every sync of the file, those of commit records included.
    pub syncs: u64,
    /// Commit records written, their bytes and their syncs: the log of the file.
    pub wal_records: u64,
    pub wal_bytes: u64,
    pub wal_syncs: u64,
    pub deadlocks: u64,
    /// Parallel workers Gather nodes requested and started (PG `pg_stat_database`).
    pub parallel_workers_to_launch: u64,
    pub parallel_workers_launched: u64,
    /// Temporary spill files closed and bytes written (PG `pg_stat_database`).
    pub temp_files: u64,
    pub temp_bytes: u64,
    /// Time spent reading pages from the file and writing them to it.
    pub read_ns: u64,
    pub write_ns: u64,
    /// Time the session spent running statements and idle inside a transaction.
    pub active_us: u64,
    pub idle_in_xact_us: u64,
}

macro_rules! each_count {
    ($a:expr, $b:expr, $op:ident) => {
        IoCounts {
            hits: $a.hits.$op($b.hits),
            local_hits: $a.local_hits.$op($b.local_hits),
            local_reads: $a.local_reads.$op($b.local_reads),
            local_read_bytes: $a.local_read_bytes.$op($b.local_read_bytes),
            local_writes: $a.local_writes.$op($b.local_writes),
            local_write_bytes: $a.local_write_bytes.$op($b.local_write_bytes),
            local_extends: $a.local_extends.$op($b.local_extends),
            local_extend_bytes: $a.local_extend_bytes.$op($b.local_extend_bytes),
            local_evictions: $a.local_evictions.$op($b.local_evictions),
            reads: $a.reads.$op($b.reads),
            read_bytes: $a.read_bytes.$op($b.read_bytes),
            writes: $a.writes.$op($b.writes),
            write_bytes: $a.write_bytes.$op($b.write_bytes),
            extends: $a.extends.$op($b.extends),
            extend_bytes: $a.extend_bytes.$op($b.extend_bytes),
            evictions: $a.evictions.$op($b.evictions),
            syncs: $a.syncs.$op($b.syncs),
            wal_records: $a.wal_records.$op($b.wal_records),
            wal_bytes: $a.wal_bytes.$op($b.wal_bytes),
            wal_syncs: $a.wal_syncs.$op($b.wal_syncs),
            deadlocks: $a.deadlocks.$op($b.deadlocks),
            parallel_workers_to_launch: $a.parallel_workers_to_launch.$op($b.parallel_workers_to_launch),
            parallel_workers_launched: $a.parallel_workers_launched.$op($b.parallel_workers_launched),
            temp_files: $a.temp_files.$op($b.temp_files),
            temp_bytes: $a.temp_bytes.$op($b.temp_bytes),
            read_ns: $a.read_ns.$op($b.read_ns),
            write_ns: $a.write_ns.$op($b.write_ns),
            active_us: $a.active_us.$op($b.active_us),
            idle_in_xact_us: $a.idle_in_xact_us.$op($b.idle_in_xact_us),
        }
    };
}

impl IoCounts {
    pub fn plus(self, other: IoCounts) -> IoCounts {
        each_count!(self, other, saturating_add)
    }

    pub fn minus(self, other: IoCounts) -> IoCounts {
        each_count!(self, other, saturating_sub)
    }
}

thread_local! {
    static COUNTS: Cell<IoCounts> = Cell::new(IoCounts::default());
    static TAKEN: Cell<IoCounts> = Cell::new(IoCounts::default());
    static GIVEN_BACK: Cell<IoCounts> = Cell::new(IoCounts::default());
}

/// Count something the thread did.
pub fn note(f: impl FnOnce(&mut IoCounts)) {
    COUNTS.with(|c| {
        let mut counts = c.get();
        f(&mut counts);
        c.set(counts);
    });
}

/// Everything the thread has done since it started.
pub fn current() -> IoCounts {
    COUNTS.with(Cell::get)
}

/// Make `hits`, `reads` and `read_bytes` pages counted as shared those of temporary tables.
pub fn made_local(hits: u64, reads: u64) {
    made_local_bytes(hits, reads, 0);
}

/// Make `hits`, `reads` and `read_bytes` pages counted as shared those of temporary tables.
pub fn made_local_bytes(hits: u64, reads: u64, read_bytes: u64) {
    note(|c| {
        (c.hits, c.local_hits) = (c.hits.saturating_sub(hits), c.local_hits + hits);
        (c.reads, c.local_reads) = (c.reads.saturating_sub(reads), c.local_reads + reads);
        (c.read_bytes, c.local_read_bytes) = (c.read_bytes.saturating_sub(read_bytes), c.local_read_bytes + read_bytes);
    });
}

/// Reclassify real write/extend/eviction deltas from shared to local when a commit only modified temp relations.
pub fn reclassify_writes_as_local(io: &mut IoCounts) {
    io.local_writes = io.local_writes.saturating_add(io.writes);
    io.writes = 0;
    io.local_write_bytes = io.local_write_bytes.saturating_add(io.write_bytes);
    io.write_bytes = 0;
    io.local_extends = io.local_extends.saturating_add(io.extends);
    io.extends = 0;
    io.local_extend_bytes = io.local_extend_bytes.saturating_add(io.extend_bytes);
    io.extend_bytes = 0;
    io.local_evictions = io.local_evictions.saturating_add(io.evictions);
    io.evictions = 0;
}

/// The pages the thread has found in the cache and read from the file (and bytes read) so far.
#[inline]
pub fn pages_with_bytes() -> (u64, u64, u64) {
    let counts = current();
    (counts.hits, counts.reads, counts.read_bytes)
}

/// The pages the thread has found in the cache and has read from the file so far.
#[inline]
pub fn pages() -> (u64, u64) {
    let counts = current();
    (counts.hits, counts.reads)
}

/// Add counts an earlier `take` returned to the next one.
pub fn give_back(counts: IoCounts) {
    GIVEN_BACK.with(|g| g.set(g.get().plus(counts)));
}

/// What the thread did since the last `take`, and what was given back.
pub fn take() -> IoCounts {
    let now = current();
    let before = TAKEN.with(|t| t.replace(now));
    now.minus(before).plus(GIVEN_BACK.with(Cell::take))
}
