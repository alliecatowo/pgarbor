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

/// Make `hits` and `reads` pages counted as shared those of temporary tables.
pub fn made_local(hits: u64, reads: u64) {
    note(|c| {
        (c.hits, c.local_hits) = (c.hits.saturating_sub(hits), c.local_hits + hits);
        (c.reads, c.local_reads) = (c.reads.saturating_sub(reads), c.local_reads + reads);
    });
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
