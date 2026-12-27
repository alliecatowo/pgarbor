//! What a statement counts for the cumulative statistics (`pgarbor_common::relstats`).
use crate::tabledesc::TableDesc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use pgarbor_common::relstats::ScanCounter;
use pgarbor_common::{Oid, Result};

use crate::context::ExecContext;
use crate::runtime::Executor;

/// Rows inserted, updated and deleted, for the subtransaction that runs.
pub(crate) fn changed(ex: &mut Executor, td: &TableDesc, [inserted, updated, deleted]: [i64; 3]) {
    let txn = ex.txn();
    let (_, subxact) = txn.writer_id();
    if let Some(stats) = txn.stats() {
        stats.note_write_locality(td.schema.starts_with("pg_temp_"));
        stats.changed(subxact, td.oid, inserted, updated, deleted);
    }
}

/// Where a scan counts what it reads of a relation or an index.
pub(crate) fn reads(ex: &mut Executor, rel: Oid) -> Option<Arc<ScanCounter>> {
    ex.txn().stats().map(|stats| stats.reads(rel))
}

/// One more of the count `of` picks.
pub(crate) fn add(counter: &Option<Arc<ScanCounter>>, of: fn(&ScanCounter) -> &AtomicI64) {
    if let Some(counter) = counter {
        of(counter).fetch_add(1, Ordering::Relaxed);
    }
}

/// What the thread had of pages before some work on a relation.
pub(crate) struct PageMark((u64, u64, u64));

pub(crate) fn mark_pages() -> PageMark {
    PageMark(pgarbor_common::iocounts::pages_with_bytes())
}

impl PageMark {
    /// Count the pages asked for since as those of the relation `counter` counts for.
    pub(crate) fn count(self, counter: &Option<Arc<ScanCounter>>, td: Option<&TableDesc>) {
        let (hits, reads, read_bytes) = pgarbor_common::iocounts::pages_with_bytes();
        let hit = hits.saturating_sub(self.0 .0);
        let read = reads.saturating_sub(self.0 .1);
        let bytes = read_bytes.saturating_sub(self.0 .2);
        let fetched = hit + read;
        // The pages of a temporary table are local buffers. The schema names that start so are reserved.
        if fetched > 0 && td.is_some_and(|td| td.schema.starts_with("pg_temp_")) {
            pgarbor_common::iocounts::made_local_bytes(hit, read, bytes);
        }
        if let Some(counter) = counter.as_ref().filter(|_| fetched > 0) {
            counter.blocks_fetched.fetch_add(fetched as i64, Ordering::Relaxed);
            counter.blocks_hit.fetch_add(hit as i64, Ordering::Relaxed);
        }
    }
}

/// Run a function and count the call, as `track_functions` asks for it: `pl` counts functions of procedural
/// languages only. A call that fails is not counted.
/// One search of the index `index` for a key, and whether it led to a row.
pub(crate) fn index_probe(ex: &mut Executor, index: Oid, found: bool) {
    let counter = reads(ex, index);
    add(&counter, |c| &c.scans);
    if found {
        found_by_probe(&counter);
    }
}

pub(crate) fn found_by_probe(counter: &Option<Arc<ScanCounter>>) {
    add(counter, |c| &c.returned);
    add(counter, |c| &c.fetched);
}

pub(crate) fn call<T>(
    cx: &mut ExecContext,
    function: Oid,
    procedural: bool,
    run: impl FnOnce(&mut ExecContext) -> Result<T>,
) -> Result<T> {
    let tracked = match cx.se.guc.get("track_functions").as_deref() {
        Some("all") => true,
        Some("pl") => procedural,
        _ => false,
    };
    if !tracked {
        return run(cx);
    }
    let Some(before) = cx.txn.stats().map(|stats| stats.enter_call(function)) else { return run(cx) };
    let started = Instant::now();
    let out = run(cx);
    let total = i64::try_from(started.elapsed().as_micros()).unwrap_or(i64::MAX);
    if let Some(stats) = cx.txn.stats() {
        stats.leave_call(function, before, total, out.is_ok());
    }
    out
}
