//! What a statement counts for the cumulative statistics (`pgarbor_common::relstats`).
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use pgarbor_common::relstats::ScanCounter;
use pgarbor_common::{Oid, Result};

use crate::context::ExecContext;
use crate::runtime::Executor;

/// Rows inserted, updated and deleted, for the subtransaction that runs.
pub(crate) fn changed(ex: &mut Executor, rel: Oid, [inserted, updated, deleted]: [i64; 3]) {
    let txn = ex.txn();
    let (_, subxact) = txn.writer_id();
    if let Some(stats) = txn.stats() {
        stats.changed(subxact, rel, inserted, updated, deleted);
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

/// Run a function and count the call, as `track_functions` asks for it: `pl` counts functions of procedural
/// languages only. A call that fails is not counted.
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
