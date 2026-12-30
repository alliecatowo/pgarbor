//! I/O context buckets and atomic accumulators for `pg_stat_io` and server-wide `IoCounts`.

use std::sync::atomic::{AtomicU64, Ordering};

use crate::iocounts::IoCounts;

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
pub(super) struct AtomicContextIo {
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
pub(super) struct AtomicIoCounts {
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
    temp_files: AtomicU64,
    temp_bytes: AtomicU64,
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

macro_rules! with_io_fields {
    ($cb:ident $(, $arg:expr)*) => {
        $cb!(
            $($arg,)*
            hits, local_hits, local_reads, local_read_bytes, local_writes, local_write_bytes,
            local_extends, local_extend_bytes, local_evictions, reads, read_bytes, writes,
            write_bytes, extends, extend_bytes, evictions, syncs, wal_records, wal_bytes,
            wal_syncs, deadlocks, temp_files, temp_bytes, parallel_workers_to_launch,
            parallel_workers_launched, read_ns, write_ns, active_us, idle_in_xact_us
        )
    };
}

impl AtomicIoCounts {
    pub(super) fn add(&self, io: IoCounts) {
        with_io_fields!(atomic_io_add, self, io);
    }

    pub(super) fn load(&self) -> IoCounts {
        with_io_fields!(atomic_io_load, self)
    }

    pub(super) fn zero(&self) {
        with_io_fields!(atomic_io_zero, self);
    }
}

impl AtomicContextIo {
    pub(super) fn add(&self, src: ContextIo) {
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

    pub(super) fn load(&self) -> ContextIo {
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

    pub(super) fn zero(&self) {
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
