//! ON CONFLICT probing, point lookups, and index rebuild/build helpers for [`super`] (`index_maint`).

use std::collections::HashMap;
use std::ops::Bound;

use pgarbor_common::kv::prefix_upper_bound;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_core::locks::LockMode;
use pgarbor_core::WaitPolicy;
use pgarbor_types::Datum;

use super::{
    can_hold_equal_keys, duplicate_key, lock_key, suffixed_holder, taken_key, taken_probe,
    ConflictRow, KeyState,
};
use crate::analyze::sizes::{self, BuiltIndex};
use crate::index_key;
use crate::index_method::{self, compared};
use crate::index_unfinished;
use crate::rowstore::{self, HeapCursor, RowLock};
use crate::runtime::Executor;
use crate::tabledesc::{IndexDesc, TableDesc};
use crate::txn::kv_scan_vec;

/// Find a live row conflicting with `row` on a unique index (module docs, "ON CONFLICT probing").
///
/// `lock`: how to lock the conflicting row. `None` (DO NOTHING) leaves the row of a unique index unlocked, as
/// PG `ExecCheckIndexConstraints` does: its `ConflictRow::row` is then empty.
pub fn find_conflict(
    ex: &mut Executor,
    td: &TableDesc,
    row: &[Datum],
    arbiters: Option<&[Oid]>,
    lock: Option<LockMode>,
) -> Result<Option<ConflictRow>> {
    find_conflict_holding(ex, td, row, arbiters, lock, true)
}

/// Whether an arbiter's key runs user code, which PostgreSQL calls once more for the insert itself.
pub(crate) fn computed_arbiter(idx: &IndexDesc, arbiters: Option<&[Oid]>) -> bool {
    is_arbiter(idx, arbiters)
        && idx.exclusion.is_empty()
        && !idx.deferrable
        && !idx.is_compared()
        && !index_method::handles(idx)
        && idx.keys.iter().any(|k| k.column.is_none())
}

/// [`find_conflict`]; without `hold` a clear probe gives its keys up again.
pub(crate) fn find_conflict_holding(
    ex: &mut Executor,
    td: &TableDesc,
    row: &[Datum],
    arbiters: Option<&[Oid]>,
    lock: Option<LockMode>,
    hold: bool,
) -> Result<Option<ConflictRow>> {
    let excluding = td.indexes.iter().any(|i| !i.exclusion.is_empty() && is_arbiter(i, arbiters));
    let mut ticks = 0u32;
    loop {
        ex.tick(&mut ticks)?;
        crate::exclusion::lock_all(ex, td)?;
        let mut probed = Vec::new();
        let mut probe = probe_arbiters(ex, td, row, arbiters, lock, hold, &mut probed)?;
        if matches!(probe, Probe::Done(None)) && arbiters.is_none() {
            probe = match index_unfinished::look(ex, td, row)? {
                index_unfinished::Look::Clear => probe,
                index_unfinished::Look::Wait(writer) => Probe::Wait(writer),
                index_unfinished::Look::Conflict(idx, rowid) => {
                    crate::exclusion::release_all(ex, td)?;
                    if let Some(mode) = lock {
                        conflicting_row(ex, td, idx, rowid, None, mode)?.map_or(Probe::Again, |row| Probe::Done(Some(row)))
                    } else {
                        crate::exclusion::check_newest_visible(ex, td, rowid)?;
                        Probe::Done(Some(ConflictRow { index: idx.oid, rowid, row: Vec::new(), changed: false }))
                    }
                }
            };
        }
        let blocker = match probe {
            Probe::Done(None) if excluding => match blocked_insert(ex, td, row, arbiters, &mut probed)? {
                Some(blocker) => Some(blocker),
                None => return Ok(None),
            },
            Probe::Done(found) => {
                if let Some(conflict) = &found {
                    let counter = crate::stat_counts::reads(ex, conflict.index);
                    crate::stat_counts::found_by_probe(&counter);
                    // The row decides what the statement does, so SERIALIZABLE counts it as read even when
                    // nothing is written: DO UPDATE locks the newest image, which records no read (PG 18.7
                    // `check_exclusion_or_unique_constraint`).
                    if !ex.txn().isolation().uses_statement_snapshot() {
                        ex.txn().get(&rowstore::row_key(td.oid, conflict.rowid))?;
                    }
                }
                if found.is_none() && !hold {
                    for key in probed {
                        ex.txn().release_key(&key)?;
                    }
                }
                return Ok(found);
            }
            Probe::Wait(writer) => Some(Blocker::Writer(writer)),
            Probe::Again => None,
        };
        // The other transaction may need any lock this probe took before it can finish.
        crate::exclusion::release_all(ex, td)?;
        for key in probed {
            ex.txn().release_key(&key)?;
        }
        let Some(blocker) = blocker else { continue };
        match blocker {
            Blocker::Writer(writer) => {
                if !ex.txn().wait_for_speculative(&writer)? {
                    ex.txn().wait_for_key(&writer, WaitPolicy::Block)?;
                }
            }
            Blocker::ComparedKey(key) => {
                ex.txn().wait_for_key(&key, WaitPolicy::Block)?;
            }
            Blocker::UniqueKey(idx, key, values) => {
                // A key that is now taken fails the insert (PG does not arbitrate again).
                if !matches!(lock_key(ex, td, idx, &key, true)?, KeyState::Free) {
                    return Err(taken_probe(ex, td, idx, &key, &values)?);
                }
                ex.txn().release_key(&key)?;
            }
            Blocker::Exclusion(idx, mut writer) => loop {
                ex.tick(&mut ticks)?;
                ex.txn().wait_for_key(&writer, WaitPolicy::Block)?;
                let look = crate::exclusion::look(ex, td, idx, None, row, false)?;
                crate::exclusion::release_all(ex, td)?;
                match look {
                    crate::exclusion::Look::Wait(next) => writer = next,
                    // The insert fails on this constraint.
                    crate::exclusion::Look::Conflict(c) => return Err(crate::exclusion::violation(ex, td, idx, &c, false)?),
                    crate::exclusion::Look::Clear => break,
                }
            },
        }
    }
}

pub(super) fn is_arbiter(idx: &IndexDesc, arbiters: Option<&[Oid]>) -> bool {
    (idx.unique || !idx.exclusion.is_empty()) && arbiters.is_none_or(|list| list.contains(&idx.oid))
}

/// What an insert whose arbiters are clear would have to wait for.
enum Blocker<'a> {
    /// The unfinished writer of an arbiter's row.
    Writer(Vec<u8>),
    /// A key of another unique index, with the values it encodes.
    UniqueKey(&'a IndexDesc, Vec<u8>, Vec<Datum>),
    /// The lock of another unique index whose keys are compared.
    ComparedKey(Vec<u8>),
    /// The unfinished writer of a row of another exclusion constraint.
    Exclusion(&'a IndexDesc, Vec<u8>),
}

/// Go through the indexes that do not arbitrate, in the order the insert will: take their unique
/// keys, so that the insert does not wait for one, and find the first thing it would wait for. A
/// conflict is the insert's error. `probed` collects the compared index locks this pass took: each
/// covers its whole index, so the wait gives them up. The single keys stay locked, as PostgreSQL has
/// inserted their entries by the time it waits.
fn blocked_insert<'a>(
    ex: &mut Executor,
    td: &'a TableDesc,
    row: &[Datum],
    arbiters: Option<&[Oid]>,
    probed: &mut Vec<Vec<u8>>,
) -> Result<Option<Blocker<'a>>> {
    for idx in td.indexes.iter().filter(|i| !i.deferrable && !is_arbiter(i, arbiters)) {
        if !idx.exclusion.is_empty() {
            match crate::exclusion::look(ex, td, idx, None, row, false)? {
                crate::exclusion::Look::Clear => {}
                crate::exclusion::Look::Wait(writer) => return Ok(Some(Blocker::Exclusion(idx, writer))),
                crate::exclusion::Look::Conflict(c) => {
                    let error = crate::exclusion::violation(ex, td, idx, &c, false)?;
                    crate::exclusion::release_all(ex, td)?;
                    return Err(error);
                }
            }
        } else if idx.unique && idx.is_compared() {
            if let Some(lock) = compared::lock_busy(ex, idx, row)? {
                return Ok(Some(Blocker::ComparedKey(lock)));
            }
            probed.push(compared::lock_key(idx));
            match compared::look(ex, idx, None, row)? {
                compared::Look::Clear => {}
                compared::Look::Conflict(_, values) => {
                    crate::exclusion::release_all(ex, td)?;
                    return Err(taken_key(ex, td, idx, &values)?);
                }
                compared::Look::Wait(writer) => return Ok(Some(Blocker::Writer(writer))),
            }
        } else if idx.unique {
            let Some(entry) = index_key::make_entry(ex, idx, 0, row)? else { continue };
            let Some(probe) = entry.probe else { continue };
            match lock_key(ex, td, idx, &probe, false)? {
                KeyState::Free => {}
                KeyState::Taken(_) => {
                    crate::exclusion::release_all(ex, td)?;
                    return Err(taken_probe(ex, td, idx, &probe, &entry.values)?);
                }
                KeyState::Busy(_) => return Ok(Some(Blocker::UniqueKey(idx, probe, entry.values))),
            }
        }
    }
    Ok(None)
}

enum Probe {
    Done(Option<ConflictRow>),
    /// Wait for this key, holding none of the probe's locks, and probe again.
    Wait(Vec<u8>),
    /// The conflicting row is gone or has another key now: probe again.
    Again,
}

/// One pass over the arbiters. `probed` collects the unique locks this pass took and found free.
fn probe_arbiters(
    ex: &mut Executor,
    td: &TableDesc,
    row: &[Datum],
    arbiters: Option<&[Oid]>,
    lock: Option<LockMode>,
    hold: bool,
    probed: &mut Vec<Vec<u8>>,
) -> Result<Probe> {
    let excluding = td.indexes.iter().any(|i| !i.exclusion.is_empty());
    for idx in td.indexes.iter().filter(|i| is_arbiter(i, arbiters)) {
        crate::stat_counts::index_probe(ex, idx.oid, false);
        if idx.deferrable {
            return Err(PgError::new(
                SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                "ON CONFLICT does not support deferrable unique constraints/exclusion constraints as arbiters",
            )
            .with_table(&td.schema, &td.name)
            .with_constraint(&idx.name));
        }
        if !idx.exclusion.is_empty() {
            match crate::exclusion::look(ex, td, idx, None, row, false)? {
                crate::exclusion::Look::Clear => continue,
                crate::exclusion::Look::Wait(writer) => return Ok(Probe::Wait(writer)),
                crate::exclusion::Look::Conflict(c) => {
                    // Only DO NOTHING arbitrates on an exclusion constraint: the row is left alone,
                    // and no insert follows.
                    crate::exclusion::release_all(ex, td)?;
                    crate::exclusion::check_visible(ex, td, &c)?;
                    return Ok(Probe::Done(Some(ConflictRow { index: idx.oid, rowid: c.rowid, row: c.row, changed: false })));
                }
            }
        }
        if idx.is_compared() {
            // Do not wait for the index while holding a constraint lock.
            if excluding
                && let Some(lock) = compared::lock_busy(ex, idx, row)? {
                    return Ok(Probe::Wait(lock));
                }
            let found = compared::look(ex, idx, None, row)?;
            probed.push(compared::lock_key(idx));
            let entry = match found {
                compared::Look::Clear => continue,
                compared::Look::Wait(writer) => return Ok(Probe::Wait(writer)),
                compared::Look::Conflict(entry, _) => entry,
            };
            // Before the locks go: until then the version that conflicts is the newest one.
            if lock.is_none() {
                crate::exclusion::check_newest_visible(ex, td, entry.rowid)?;
            }
            crate::exclusion::release_all(ex, td)?;
            // No insert follows. The holder of the row may need any of these locks before it ends.
            for key in probed.drain(..) {
                ex.txn().release_key(&key)?;
            }
            let Some(mode) = lock else {
                return Ok(Probe::Done(Some(ConflictRow { index: idx.oid, rowid: entry.rowid, row: Vec::new(), changed: false })));
            };
            let row_key = rowstore::row_key(td.oid, entry.rowid);
            let held = ex.txn().holds_key(&row_key);
            if let Some(c) = conflicting_row(ex, td, idx, entry.rowid, None, mode)?
                && compared::same_key(ex, idx, row, &c.row)? {
                    return Ok(Probe::Done(Some(c)));
                }
            // The insert has nothing to do with the row any more, and may have to wait for others now.
            if !held {
                ex.txn().release_key(&row_key)?;
            }
            return Ok(Probe::Again);
        }
        // The probe does not depend on the rowid (unique entries without a NULL have no suffix), so
        // a placeholder rowid 0 is fine for the proposed row, which has none yet.
        let e = match index_key::make_entry(ex, idx, 0, row)? {
            Some(e) => e,
            None => continue,
        };
        let probe = match &e.probe {
            Some(p) => p.clone(),
            None => continue,
        };
        // Do not wait for a key while holding a constraint lock.
        let held = ex.txn().holds_key(&probe);
        // Nor wait for a key while holding the key of an earlier arbiter of this pass: the writer of this
        // key may need that one to finish. The blocker is returned, its waits come after the keys are let go.
        let state = if excluding || !probed.is_empty() {
            lock_key(ex, td, idx, &probe, false)?
        } else {
            check_key(ex, td, idx, &probe)?
        };
        let rowid = match state {
            KeyState::Taken(rowid) => rowid,
            KeyState::Free => {
                if !held {
                    // A speculative insertion keeps no key from one arbiter to the next.
                    if hold {
                        probed.push(probe);
                    } else {
                        ex.txn().release_key(&probe)?;
                    }
                }
                continue;
            }
            KeyState::Busy(held_by) => return Ok(Probe::Wait(held_by)),
        };
        // A conflict: no insert follows. The row may be locked by someone who then needs the key, so the
        // row alone is locked, which keeps the key where it is too.
        // Before the locks go, as above.
        if lock.is_none() {
            crate::exclusion::check_newest_visible(ex, td, rowid)?;
        }
        crate::exclusion::release_all(ex, td)?;
        if !held {
            ex.txn().release_key(&probe)?;
        }
        // No insert follows, so the free keys of the earlier arbiters go too.
        for key in probed.drain(..) {
            ex.txn().release_key(&key)?;
        }
        let Some(mode) = lock else {
            // PG computes the key of the row it found, to compare.
            if idx.keys.iter().any(|k| k.column.is_none())
                && let Some(image) = crate::exclusion::latest_image(ex, td, rowid)? {
                    let found = rowstore::decode_row(td, &image, None)?;
                    index_key::make_entry(ex, idx, rowid, &found)?;
                }
            return Ok(Probe::Done(Some(ConflictRow { index: idx.oid, rowid, row: Vec::new(), changed: false })));
        };
        return Ok(match conflicting_row(ex, td, idx, rowid, Some(&probe), mode)? {
            Some(found) => {
                // PG computes the key of the row it found, to compare (`check_exclusion_or_unique_constraint`).
                if idx.keys.iter().any(|k| k.column.is_none()) {
                    index_key::make_entry(ex, idx, rowid, &found.row)?;
                }
                Probe::Done(Some(found))
            }
            None => Probe::Again,
        });
    }
    Ok(Probe::Done(None))
}

/// [`lock_key`] for an arbiter's check. An expression index makes PG compute the key of the row it
/// finds before it waits for that row's writer.
fn check_key(ex: &mut Executor, td: &TableDesc, idx: &IndexDesc, probe: &[u8]) -> Result<KeyState> {
    if idx.keys.iter().all(|k| k.column.is_some()) {
        return lock_key(ex, td, idx, probe, true);
    }
    let mut ticks = 0u32;
    loop {
        ex.tick(&mut ticks)?;
        match lock_key(ex, td, idx, probe, false)? {
            KeyState::Busy(held) if held == probe => {
                for (rowid, bytes) in ex.txn().rows_behind_key(probe) {
                    let row = rowstore::stored_values(td, &bytes, None)?;
                    index_key::make_entry(ex, idx, rowid, &row)?;
                }
                if !ex.txn().wait_for_speculative(probe)? {
                    ex.txn().wait_for_key(probe, WaitPolicy::Block)?;
                }
            }
            KeyState::Busy(_) => return lock_key(ex, td, idx, probe, true),
            state => return Ok(state),
        }
    }
}

/// Whether the key `probe` is free for an insert to claim, after waiting for a writer of it. It is
/// then held.
pub(crate) fn claim_key(ex: &mut Executor, td: &TableDesc, idx: &IndexDesc, probe: &[u8]) -> Result<bool> {
    let held = ex.txn().holds_key(probe);
    if matches!(lock_key(ex, td, idx, probe, true)?, KeyState::Free) {
        return Ok(true);
    }
    if !held {
        ex.txn().release_key(probe)?;
    }
    Ok(false)
}

/// Lock the row a unique index led to and describe it. None: by the time the row was locked it had lost
/// the key `probe` (PG `ExecOnConflictUpdate` then starts over).
fn conflicting_row(
    ex: &mut Executor,
    td: &TableDesc,
    idx: &IndexDesc,
    rowid: u64,
    probe: Option<&[u8]>,
    mode: LockMode,
) -> Result<Option<ConflictRow>> {
    let row_key = rowstore::row_key(td.oid, rowid);
    let held = ex.txn().holds_key(&row_key);
    let (row, changed) = match rowstore::lock_row(ex, td, rowid, mode, WaitPolicy::Block)? {
        RowLock::Current(row) => (row, false),
        RowLock::Changed(row) => (row, true),
        RowLock::Gone => return Ok(None),
        RowLock::NotAvailable => {
            return Err(PgError::internal(format!("row lock for rowid {rowid} not available under a blocking wait")));
        }
    };
    if let Some(probe) = probe {
        let entry = ex.txn().latest_scan_vec(Bound::Included(probe), Bound::Included(probe), 1)?;
        let owner = entry.first().map(|(_, value)| index_key::rowid_of_entry_value(value)).transpose()?;
        let mut has_key = owner == Some(rowid);
        if !has_key && can_hold_equal_keys(idx) {
            let own = index_key::with_rowid(probe, rowid);
            has_key = !ex.txn().latest_scan_vec(Bound::Included(&own), Bound::Included(&own), 1)?.is_empty();
        }
        if !has_key {
            if !held {
                ex.txn().release_key(&row_key)?;
            }
            return Ok(None);
        }
    }
    Ok(Some(ConflictRow { index: idx.oid, rowid, row, changed }))
}

/// Point lookup in a UNIQUE index by key values (already cast to the index key types): the heap
/// rowid of the live row with that key, `None` if absent. Read-only (no lock): used by foreign-key
/// parent lookups, which lock the parent row separately.
pub fn lookup_unique(ex: &mut Executor, idx: &IndexDesc, values: &[Datum]) -> Result<Option<u64>> {
    if !idx.unique || values.len() != idx.key_cols.len() {
        return Err(PgError::internal(format!(
            "lookup_unique on index \"{}\" with {} key values for {} key columns",
            idx.name,
            values.len(),
            idx.key_cols.len()
        )));
    }
    idx.check_usable()?;
    // NULLs are distinct in a unique index unless NULLS NOT DISTINCT: such a key never matches.
    if !idx.nulls_not_distinct && values.iter().any(|v| v.is_null()) {
        return Ok(None);
    }
    if idx.is_compared() {
        let eq: Vec<Vec<Datum>> = values.iter().map(|v| vec![v.clone()]).collect();
        let found = compared::search(ex, idx, &compared::Bounds { eq: &eq, ..Default::default() })?;
        return Ok(found.first().map(|e| e.rowid));
    }
    let probe = index_key::encode_prefix(&ex.se().env, idx.oid, &idx.key_cols, values)?;
    match ex.txn().get(&probe)? {
        Some(v) => Ok(Some(index_key::rowid_of_entry_value(&v)?)),
        None => suffixed_holder(ex, idx, &probe, None),
    }
}

/// Write the data of every index of `td` again, after its rows got other images or places. Returns the
/// sizes of the valid ones.
pub(crate) fn rebuild_all(ex: &mut Executor, td: &TableDesc) -> Result<Vec<BuiltIndex>> {
    for idx in td.indexes.iter().chain(&td.unfinished) {
        rowstore::delete_relation_data(ex, idx.oid)?;
    }
    for idx in &td.unfinished {
        index_unfinished::refill(ex, td, idx)?;
    }
    td.indexes.iter().map(|idx| build_index(ex, td, idx)).collect()
}

/// [`rebuild_all`] where PostgreSQL leaves the constraints unchecked (ALTER TYPE, CLUSTER, VACUUM
/// FULL): rows with equal keys stay, and only later rows are refused.
pub(crate) fn rebuild_unchecked(ex: &mut Executor, td: &TableDesc) -> Result<()> {
    for idx in td.indexes.iter().chain(&td.unfinished) {
        rowstore::delete_relation_data(ex, idx.oid)?;
    }
    for idx in &td.unfinished {
        index_unfinished::refill(ex, td, idx)?;
    }
    for idx in &td.indexes {
        build_checking(ex, td, idx, false)?;
    }
    Ok(())
}

/// Populate a NEW index from the table's rows (module docs, "Building") and return its size. As in PG `index_build`, the functions of an expression index run as the table's
/// owner, under `pg_catalog, pg_temp`, in a security-restricted operation.
pub(crate) fn build_index(ex: &mut Executor, td: &TableDesc, idx: &IndexDesc) -> Result<BuiltIndex> {
    build_checking(ex, td, idx, true)
}

/// [`build_index`], without its uniqueness and exclusion checks unless `check`.
pub(crate) fn build_checking(ex: &mut Executor, td: &TableDesc, idx: &IndexDesc, check: bool) -> Result<BuiltIndex> {
    let env = &ex.cx.se.env;
    let owner = env.snapshot().relation(td.oid).map_or_else(|| env.current_user(), |r| r.owner);
    let rt = &mut *ex.rt;
    let cx = &mut *ex.cx;
    crate::ctas::with_restricted_search_path(cx, owner, true, |cx| {
        let mut ex = Executor::new(rt, cx);
        let (entries, key_size) = build_index_in(&mut ex, td, idx, check)?;
        let dedup_pages = crate::relsize::dedup_build_pages(&mut ex, idx, key_size)?;
        Ok(BuiltIndex { index: idx.oid, method: idx.method, entries, key_size, dedup_pages })
    })
}

/// Fill `idx`, which is invalid and holds no data, without checking its constraint. It runs as
/// [`build_index`] does.
pub(crate) fn refill_index(ex: &mut Executor, td: &TableDesc, idx: &IndexDesc) -> Result<()> {
    let env = &ex.cx.se.env;
    let owner = env.snapshot().relation(td.oid).map_or_else(|| env.current_user(), |r| r.owner);
    let rt = &mut *ex.rt;
    let cx = &mut *ex.cx;
    crate::ctas::with_restricted_search_path(cx, owner, true, |cx| {
        crate::index_unfinished::refill(&mut Executor::new(rt, cx), td, idx)
    })
}

/// The index build itself, already running as the owner (see [`build_index`]).
fn build_index_in(ex: &mut Executor, td: &TableDesc, idx: &IndexDesc, check: bool) -> Result<(u64, usize)> {
    if check && !idx.exclusion.is_empty() {
        crate::exclusion::check_all(ex, td, idx)?;
    }
    if crate::vector_index::handles(ex, idx) {
        let entries = crate::vector_index::build(ex, td, idx)?;
        let key_size = if entries == 0 { 0 } else { sizes::key_size(ex, td, idx)? };
        return Ok((entries, key_size));
    }
    if index_method::handles(idx) {
        let entries = index_method::build(ex, td, idx)?;
        let key_size = if entries == 0 { 0 } else { sizes::key_size(ex, td, idx)? };
        return Ok((entries, key_size));
    }
    let prefix = index_key::index_prefix(idx.oid);
    let upper = prefix_upper_bound(&prefix);
    let upper_bound = match &upper {
        Some(u) => Bound::Excluded(u.as_slice()),
        None => Bound::Unbounded,
    };
    // Entries of this index already present (REINDEX) need plain puts; a fresh index can use the
    // sorted bulk builder because duplicate checking guarantees every key is written once.
    let existing = kv_scan_vec(&*ex.txn(), Bound::Included(&prefix[..]), upper_bound, 1)?;
    let fresh = existing.is_empty();
    if fresh {
        let stats = crate::index_build::build_sorted_btree_index(ex, td, idx, true, check)?;
        return Ok((stats.entries, stats.avg_key_width));
    }

    let mut cursor = HeapCursor::new(td.oid);
    // The row that first had each unique key: PostgreSQL's error shows its values, which under a
    // nondeterministic collation can differ from those of the later row.
    let mut seen: HashMap<Vec<u8>, u64> = HashMap::new();
    let mut written: u64 = 0;
    let mut ticks: u32 = 0;
    let mut width = sizes::KeyWidth::default();
    let deduplicates = index_key::deduplicates(&ex.cx.se.env, idx);
    while let Some((rowid, row)) = cursor.next(ex, td, None)? {
        ex.tick(&mut ticks)?;
        let mut e = match index_key::make_entry(ex, idx, rowid, &row)? {
            Some(e) => e,
            None => continue,
        };
        e.check_size(ex, idx, rowid, &row)?;
        if deduplicates {
            index_key::mark_built(&mut e.value);
        }
        if !width.full() {
            let includes = idx.include.iter().map(|k| k.column.and_then(|a| row.get(usize::try_from(a - 1).ok()?)));
            width.add(ex, idx, e.values.iter().chain(includes.map(|v| v.unwrap_or(&Datum::Null))))?;
        }
        if let Some(probe) = &e.probe
            && let Some(first) = seen.insert(probe.clone(), rowid) {
                if !check {
                    ex.txn().put(&index_key::with_rowid(probe, rowid), &e.value)?;
                    written += 1;
                    continue;
                }
                let first_row = crate::rowstore::get_row(ex, td, first)?;
                let first_entry = match &first_row {
                    Some(row) => index_key::make_entry(ex, idx, first, row)?,
                    None => None,
                };
                return Err(duplicate_key(ex, td, idx, &first_entry.as_ref().unwrap_or(&e).values)?);
            }
        if fresh {
            ex.txn().put_fresh(&e.key, &e.value)?;
        } else {
            ex.txn().put(&e.key, &e.value)?;
        }
        written += 1;
    }
    Ok((written, width.average()))
}
