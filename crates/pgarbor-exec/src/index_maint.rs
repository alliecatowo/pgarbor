//! Index maintenance and uniqueness enforcement (lease EXE-04, sonnet, north-star).
//! The rules below are those of btree indexes; every other access method is kept by `index_method`.
//! Entry layout: see `index_key`. PG references: `access/nbtree/nbtinsert.c` (`_bt_check_unique`),
//! `executor/execIndexing.c` (`ExecInsertIndexTuples`, `check_exclusion_or_unique_constraint`),
//! `access/index/genam.c` (`BuildIndexValueDescription`).
//!
//! ## Rules
//! * Indexes are maintained for every `IndexDesc` of the table (`td.indexes`, PRIMARY KEY first), then
//!   those a concurrent build is not done with (`td.unfinished`), by the rules of `index_unfinished`.
//! * **Unique check** of entry `e` with `e.probe = Some(p)`: `ExecTxn::lock_and_read_latest(p,
//!   ForUpdate, Block)` (its `lock_current` form; waits for a concurrent inserter/deleter of the same key, then reports the
//!   latest committed value merged with own writes). `Locked{value: Some(_)}` = a live conflicting
//!   row -> 23505 via `error::unique_violation(schema, table, idx.violation_name(),
//!   key_description(idx key labels, key types, e.values))`. `Locked{value: None}` = free; write the
//!   entry (`put`; the key is already locked). `NotAvailable` cannot happen with `Block`.
//!   NEVER decide uniqueness from `kv.get` alone (module `txn` docs, item 2).
//!   The committed value decides under every isolation level: a key taken after the snapshot of a
//!   REPEATABLE READ transaction is a duplicate, one freed after it can be used (`shadow_entry` keeps
//!   the row the snapshot still sees reachable).
//!   A live row that another running transaction has deleted or replaced decides nothing yet: wait for
//!   that transaction without the key lock, which it may need, and look again ([`lock_key`]).
//! * Non-unique entries and unique entries with a NULL key (suffix form) are brand new keys when the
//!   rowid is new: use `put_fresh` for inserts of a new heap row, plain `put` otherwise.
//! * UPDATE: for each index recompute the entry of the OLD and NEW row; if `entry.key` is identical
//!   (same key values, same rowid) do nothing; else delete the old key and insert the new one (with
//!   the unique check, which must not report the row's own old entry: the old entry is deleted
//!   first).
//! * DELETE: delete the entry key of every index for the old row image (the caller passes the exact
//!   image that was stored; it is recomputed, not looked up).
//! * Multi-row statements check uniqueness row by row against the transaction view (own earlier rows
//!   included), like PG's immediate unique constraints.
//!
//! ## Keys that became equal
//! ALTER TYPE DROP ATTRIBUTE can take away the field that told two keys apart. PostgreSQL does not check
//! an index for that: the drop succeeds, and a later row with that key is a duplicate. The rebuild keeps
//! such rows under suffixed entries ([`rebuild_unchecked`]), which a check for a free key looks for in
//! the indexes that can have them ([`can_hold_equal_keys`]).
//!
//! ## Deferrable unique indexes (`IndexDesc::deferrable`)
//! The unsuffixed entry of a key belongs to one row, its owner. A row whose key has an owner already, or
//! may get one from a transaction still running, is stored under a suffixed entry (`[probe][rowid]`,
//! the form non-unique indexes use, so scans need no special case) and the caller queues a recheck of
//! it ([`insert_entries`] / [`update_entries`] report those indexes). [`fire_unique_recheck`] fails
//! with 23505 if any other row has the key by then, else makes the row the owner. Every suffixed entry
//! of a non-NULL key has a recheck that fires before COMMIT, so none is ever committed.
//!
//! ## ON CONFLICT probing (`find_conflict`)
//! Read-only: for each unique index in scope (all `td.unique_indexes()` when `arbiters` is None, else
//! those with an OID in the list) compute the probe of the proposed row; skip indexes whose entry has
//! no probe; `lock_and_read_latest` the probe (so the conflicting row cannot vanish/change under us);
//! first index with a live value wins: return the conflicting `rowid` and the LATEST committed image
//! of that heap row (via `rowstore::lock_row`), and keep the probe locks. No entries are written.
//! An index with a user comparison function has one lock for all its keys, so that one is not kept: on
//! a conflict the locks of the keys found free and of that index are released before the wait for the
//! row, and the arbiters are probed again if the row was deleted or changed its key meanwhile.
//! A probe that holds exclusion constraint locks never waits for a key or a writer: it gives its
//! locks up, waits and starts over.
//! An insert must not wait either while it holds the arbitration of an exclusion constraint: once the
//! arbiters are clear, [`find_conflict`] takes the keys of the other unique indexes and looks at the
//! other exclusion constraints, so any waiting happens before a row or entry is written, and
//! arbitrates again afterwards. A conflict found there is reported at once: the insert would run
//! without the arbitration, and could fail on an arbiter instead of skipping the row.
//! The caller (`dml_conflict`) then either skips the row (DO NOTHING) or updates the existing row.
//!
//! ## Building (`build_index`, FollowUp::BuildIndex)
//! Scan the whole table (`HeapCursor`), compute entries, and write them. For a unique index detect
//! duplicates among the rows themselves (hash set of probes; NOT through the transaction lock path,
//! the table is being scanned under the DDL's AccessExclusive lock) and fail with
//! `error::unique_build_violation(schema, table, index_name, key_description)` (`Key (a)=(1) is
//! duplicated.`); the first duplicate in physical order is reported. Entries are `put_fresh`-style bulk
//! writes (use plain `put` when the index already has entries, e.g. REINDEX).
use std::ops::Bound;

use pgarbor_common::kv::prefix_upper_bound;
use pgarbor_common::{Oid, PgError, Result, FIRST_NORMAL_OID};
use pgarbor_core::locks::LockMode;
use pgarbor_core::WaitPolicy;
use pgarbor_sql::ir::{BoundExpr, ExprKind};
use pgarbor_types::{Datum, TypeId};

use crate::error;
use crate::index_key::{self, EntryKey};
use crate::index_method::{self, compared};
use crate::index_unfinished;
use crate::rowstore;
use crate::runtime::Executor;
use crate::tabledesc::{table_desc, IdxKeyDesc, IndexDesc, TableDesc};
use crate::txn::LatestRead;
use crate::visible;

#[path = "index_maint_conflict.rs"]
mod index_maint_conflict;
pub use self::index_maint_conflict::{find_conflict, lookup_unique};
pub(crate) use self::index_maint_conflict::{
    build_checking, build_index, claim_key, computed_arbiter, find_conflict_holding,
    rebuild_all, rebuild_unchecked, refill_index,
};
use self::index_maint_conflict::is_arbiter;
#[cfg(test)]
#[path = "index_maint_tests.rs"]
mod tests;

/// A live row that conflicts with a proposed row (module docs, "ON CONFLICT probing").
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct ConflictRow {
    /// The unique index that found it.
    pub index: Oid,
    pub rowid: u64,
    /// Latest committed (merged with own writes) image of the conflicting row.
    pub row: Vec<Datum>,
    /// The latest image differs from the statement snapshot (READ COMMITTED).
    pub changed: bool,
}

/// `Key (a, b)=(1, 2)` for the key columns of `idx` and the given evaluated values.
pub(crate) fn key_desc(ex: &Executor, idx: &IndexDesc, values: &[Datum]) -> Result<String> {
    let names: Vec<String> = idx.keys.iter().map(|k| k.label.clone()).collect();
    let types: Vec<TypeId> = idx.keys.iter().map(|k| k.ty).collect();
    error::key_description(&ex.se().io_ctx(), &names, &types, values)
}

/// Write the entry `e` (rowid `rowid`) of index `idx`, enforcing uniqueness when `e` has a probe
/// (module docs, "Unique check"). `fresh_row`: the heap row is brand new (no existing entries).
/// Returns true when the row needs a recheck (module docs, "Deferrable unique indexes").
/// The 23505 for a key another row of `idx` holds.
pub(crate) fn taken_key(ex: &mut Executor, td: &TableDesc, idx: &IndexDesc, values: &[Datum]) -> Result<PgError> {
    let desc = key_desc(ex, idx, values)?;
    let e = error::unique_violation(&td.schema, &td.name, idx.violation_name(), &desc);
    let shown = visible::key(ex, td.oid, idx.keys.iter().map(|k| k.column))?;
    Ok(if shown { e } else { visible::with_detail(e, None) })
}

/// The 23505 for a key that two rows have while unique index `idx` is built.
pub(crate) fn duplicate_key(ex: &Executor, td: &TableDesc, idx: &IndexDesc, values: &[Datum]) -> Result<PgError> {
    let e = error::unique_build_violation(&td.schema, &td.name, &idx.name, &key_desc(ex, idx, values)?);
    let shown = visible::key(ex, td.oid, idx.keys.iter().map(|k| k.column))?;
    Ok(if shown { e } else { e.with_detail("Duplicate keys exist.") })
}

/// What a unique key belongs to, as of now.
pub(super) enum KeyState {
    /// Nobody; the key is locked for this transaction.
    Free,
    /// Row `rowid`, which no other running transaction has deleted or replaced. The key is locked too.
    Taken(u64),
    /// Another transaction holds the key or is changing its row, and the caller does not want to wait.
    /// What to wait for: the key, or the row.
    Busy(Vec<u8>),
}

/// Lock the unique key `probe` of `idx` and find out who has it (module docs, "Unique check"). With
/// `wait = false`, `Busy` stands for a key another transaction holds.
pub(super) fn lock_key(ex: &mut Executor, td: &TableDesc, idx: &IndexDesc, probe: &[u8], wait: bool) -> Result<KeyState> {
    lock_key_as(ex, td, idx, probe, wait, false, None)
}

/// Whether an index can hold rows with equal keys that no recheck waits for: a key column of a type of
/// this database may hold a composite value, which compares without its dropped attributes.
pub(super) fn can_hold_equal_keys(idx: &IndexDesc) -> bool {
    idx.unique && idx.key_cols.iter().any(|c| c.ty.oid >= FIRST_NORMAL_OID)
}

/// A row other than `own` that has the key `probe` in a suffixed entry.
pub(super) fn suffixed_holder(ex: &mut Executor, idx: &IndexDesc, probe: &[u8], own: Option<u64>) -> Result<Option<u64>> {
    if !can_hold_equal_keys(idx) {
        return Ok(None);
    }
    let upper = prefix_upper_bound(probe);
    let upper = upper.as_deref().map_or(Bound::Unbounded, Bound::Excluded);
    for (key, value) in ex.txn().latest_scan_vec(Bound::Included(probe), upper, usize::MAX)? {
        if key.len() == probe.len() || ex.txn().is_private(&key) {
            continue;
        }
        let rowid = index_key::rowid_of_entry_value(&value)?;
        if own != Some(rowid) {
            return Ok(Some(rowid));
        }
    }
    Ok(None)
}

/// `named`: the caller gives an error of the wait its CONTEXT. Else that is the row waited for, as when
/// PG checks before an insert. `own`: the stored row the key is locked for.
fn lock_key_as(
    ex: &mut Executor,
    td: &TableDesc,
    idx: &IndexDesc,
    probe: &[u8],
    wait: bool,
    named: bool,
    own: Option<u64>,
) -> Result<KeyState> {
    let mut ticks = 0u32;
    loop {
        ex.tick(&mut ticks)?;
        let held = ex.txn().holds_key(probe);
        let mut read = ex.txn().lock_current(probe, LockMode::ForUpdate, WaitPolicy::NoWait)?;
        if matches!(read, LatestRead::NotAvailable) {
            if !wait {
                return Ok(KeyState::Busy(probe.to_vec()));
            }
            // An ON CONFLICT probe may have left constraint locks, which the holder may need.
            crate::exclusion::release_all(ex, td)?;
            if ex.txn().wait_for_speculative(probe)? {
                continue;
            }
            read = ex.txn().lock_current(probe, LockMode::ForUpdate, WaitPolicy::Block)?;
        }
        let rowid = match read {
            LatestRead::Locked { value: None, .. } => match suffixed_holder(ex, idx, probe, own)? {
                Some(rowid) => rowid,
                None => return Ok(KeyState::Free),
            },
            LatestRead::Locked { value: Some(v), .. } => index_key::rowid_of_entry_value(&v)?,
            LatestRead::NotAvailable => {
                return Err(PgError::internal(format!(
                    "unique probe lock on index \"{}\" not available under a blocking wait",
                    idx.name
                )));
            }
        };
        if !row_unsettled(ex, td, rowid)? {
            return Ok(KeyState::Taken(rowid));
        }
        // The writer needs the key itself if it goes on to delete the row or to change its key.
        if !held {
            ex.txn().release_key(probe)?;
        }
        if !wait {
            return Ok(KeyState::Busy(rowstore::row_key(td.oid, rowid).to_vec()));
        }
        crate::exclusion::release_all(ex, td)?;
        if let Err(e) = ex.txn().wait_for_key(&rowstore::row_key(td.oid, rowid), WaitPolicy::Block) {
            return Err(if named { e } else { rowstore::wait_context(ex, e, td, rowid, "inserting index") });
        }
    }
}

/// Whether another running transaction has deleted or replaced the newest committed version of a row.
fn row_unsettled(ex: &mut Executor, td: &TableDesc, rowid: u64) -> Result<bool> {
    let version = rowstore::newest_version(ex, td.oid, rowid)?;
    Ok(version.is_some_and(|v| ex.txn().ended_by_other(td.oid, &v)))
}

/// [`lock_key`] for the entry of the stored row `rowid`: PG names it when the wait fails.
fn lock_key_for(ex: &mut Executor, td: &TableDesc, idx: &IndexDesc, probe: &[u8], rowid: u64) -> Result<KeyState> {
    lock_key_as(ex, td, idx, probe, true, true, Some(rowid)).map_err(|e| {
        let slot = ex.rt.versions.latest(td.oid, rowid).map_or(rowid, |v| v.slot);
        rowstore::wait_context_at(e, slot, &idx.name, "inserting index")
    })
}

/// Remove the entry `key` of a row this transaction has locked. The key itself is locked too, and in a
/// REPEATABLE READ transaction may be one that was freed after its snapshot.
fn remove_entry(ex: &mut Executor, key: &[u8]) -> Result<()> {
    if ex.txn().isolation().uses_statement_snapshot() {
        return ex.txn().delete_without_existence_read(key);
    }
    ex.txn().lock_current(key, LockMode::ForUpdate, WaitPolicy::Block)?;
    ex.txn().delete_fresh(key)
}

/// The 23505 for the key `probe`, which another row has.
pub(super) fn taken_probe(ex: &mut Executor, td: &TableDesc, idx: &IndexDesc, probe: &[u8], values: &[Datum]) -> Result<PgError> {
    ex.txn().note_write(probe)?;
    taken_key(ex, td, idx, values)
}

/// Make this transaction, which holds the lock of the unique key `probe`, store `value` under it. A
/// transaction snapshot may still have the row that had the key before: that row stays reachable for
/// this transaction's own scans under a suffixed entry which is never committed.
fn put_owner(ex: &mut Executor, probe: &[u8], key: &[u8], value: &[u8]) -> Result<()> {
    if !ex.txn().isolation().uses_statement_snapshot()
        && let Some(seen) = ex.txn().snapshot_get(probe)? {
            let rowid = index_key::rowid_of_entry_value(&seen)?;
            if ex.txn().get_untracked(probe)?.as_deref() == Some(seen.as_slice()) {
                ex.txn().put_private(&index_key::with_rowid(probe, rowid), &seen)?;
            }
        }
    ex.txn().put_fresh(key, value)
}

fn put_entry(ex: &mut Executor, td: &TableDesc, idx: &IndexDesc, e: &EntryKey, rowid: u64, fresh_row: bool) -> Result<bool> {
    let value = &e.value;
    match &e.probe {
        Some(probe) if idx.deferrable => match lock_key(ex, td, idx, probe, false)? {
            KeyState::Free => put_owner(ex, probe, &e.key, value).map(|()| false),
            KeyState::Taken(_) | KeyState::Busy(_) => {
                ex.txn().put(&index_key::with_rowid(probe, rowid), value)?;
                Ok(true)
            }
        },
        Some(probe) => match lock_key_for(ex, td, idx, probe, rowid)? {
            KeyState::Free => put_owner(ex, probe, &e.key, value).map(|()| false),
            KeyState::Taken(_) | KeyState::Busy(_) => Err(taken_probe(ex, td, idx, probe, &e.values)?),
        },
        None => {
            if fresh_row {
                ex.txn().put_fresh(&e.key, value)?;
            } else {
                ex.txn().put(&e.key, value)?;
            }
            Ok(false)
        }
    }
}

/// The key `e` of row `rowid` is stored under: in a deferrable unique index, and after keys became
/// equal, the row may not be the owner of its key.
fn stored_key(ex: &mut Executor, idx: &IndexDesc, e: EntryKey, rowid: u64) -> Result<Vec<u8>> {
    match &e.probe {
        Some(probe) if idx.deferrable || can_hold_equal_keys(idx) => {
            let suffixed = index_key::with_rowid(probe, rowid);
            Ok(if ex.txn().get_untracked(&suffixed)?.is_some() { suffixed } else { e.key })
        }
        _ => Ok(e.key),
    }
}

/// Fire an `AfterEvent::UniqueRecheck`: row `rowid` of `table`, if it still has a suffixed entry in
/// unique index `index`, must be the only one with its key (module docs, "Deferrable unique indexes").
pub fn fire_unique_recheck(ex: &mut Executor, table: Oid, index: Oid, rowid: u64) -> Result<()> {
    let td = table_desc(&*ex.cx, table)?;
    let Some(row) = rowstore::get_row(ex, &td, rowid)? else { return Ok(()) };
    match td.index(index) {
        Some(idx) => recheck(ex, &td, idx, rowid, &row)?,
        // REINDEX CONCURRENTLY has given the constraint its new index since.
        None if index_unfinished::is_unfinished(&td, index) => {
            if let Some(idx) = td.index(index_unfinished::checked_with(ex, index)) {
                recheck(ex, &td, idx, rowid, &row)?;
            }
        }
        None => return Err(PgError::internal(format!("cache lookup failed for index {index}"))),
    }
    index_unfinished::settle(ex, &td, index, rowid, &row)
}

/// [`fire_unique_recheck`] in one finished index, for the stored image `row`.
fn recheck(ex: &mut Executor, td: &TableDesc, idx: &IndexDesc, rowid: u64, row: &[Datum]) -> Result<()> {
    if !idx.exclusion.is_empty() {
        return crate::exclusion::check(ex, td, idx, rowid, row);
    }
    if idx.is_compared() {
        return compared::check_unique(ex, td, idx, rowid, row);
    }
    let Some(e) = index_key::make_entry(ex, idx, rowid, row)? else { return Ok(()) };
    let Some(probe) = &e.probe else { return Ok(()) };
    let own = index_key::with_rowid(probe, rowid);
    if ex.txn().get_untracked(&own)?.is_none() {
        // Deleted, updated to another key, or already the owner.
        return Ok(());
    }
    // Waits for a transaction that is storing the same key.
    let owned = !matches!(lock_key_for(ex, td, idx, probe, rowid)?, KeyState::Free);
    let upper = prefix_upper_bound(probe);
    let upper = upper.as_deref().map_or(Bound::Unbounded, Bound::Excluded);
    // `own` is there, so a second entry is another row's.
    // Entries of rows deleted meanwhile are in this transaction's snapshot only, so what is committed now is
    // read. What it keeps for its own scans ([`put_owner`]) is no row's entry either.
    let taken = owned || {
        let entries = ex.txn().latest_scan_vec(Bound::Included(probe.as_slice()), upper, usize::MAX)?;
        entries.iter().filter(|(key, _)| !ex.txn().is_private(key)).count() > 1
    };
    if taken {
        return Err(taken_probe(ex, td, idx, probe, &e.values)?);
    }
    ex.txn().delete(&own)?;
    put_owner(ex, probe, &e.key, &e.value)
}

/// Insert the entries of a NEW heap row `rowid` into every index of `td` (module docs). On a unique
/// violation returns 23505 and leaves already-written entries of this row in place (the statement
/// aborts and the transaction layer discards them). Returns the indexes that need a recheck of the row.
pub fn insert_entries(ex: &mut Executor, td: &TableDesc, rowid: u64, row: &[Datum]) -> Result<Vec<Oid>> {
    insert_entries_with(ex, td, rowid, row, &mut Vec::new())
}

/// What [`insert_speculative_entries`] found.
pub(crate) struct Speculative {
    /// Deferred checks to queue, as [`insert_entries`] returns them.
    pub(crate) rechecks: Vec<Oid>,
    /// Another row has an arbiter's key: the insertion must be taken back (PG `specConflict`).
    pub(crate) conflict: bool,
    /// The keys of the expression arbiters, with which a waiter computes this row's key.
    pub(crate) computed: Vec<Vec<u8>>,
}

/// [`insert_entries`] for a speculative insertion: a taken arbiter key is noted, not waited for or
/// reported, and the other indexes are still evaluated.
pub(crate) fn insert_speculative_entries(
    ex: &mut Executor,
    td: &TableDesc,
    rowid: u64,
    row: &[Datum],
    arbiters: Option<&[Oid]>,
) -> Result<Speculative> {
    let mut out = Speculative { rechecks: Vec::new(), conflict: false, computed: Vec::new() };
    for idx in &td.indexes {
        if crate::vector_index::handles(ex, idx) {
            crate::vector_index::insert(ex, idx, rowid, row)?;
        } else if index_method::handles(idx) {
            index_method::insert(ex, idx, rowid, row)?;
        } else if let Some(e) = index_key::make_entry(ex, idx, rowid, row)? {
            e.check_size(ex, idx, rowid, row)?;
            match &e.probe {
                Some(probe) if is_arbiter(idx, arbiters) => match lock_key(ex, td, idx, probe, false)? {
                    KeyState::Free => {
                        put_owner(ex, probe, &e.key, &e.value)?;
                        if idx.keys.iter().any(|k| k.column.is_none()) {
                            let bytes = rowstore::encode_row(td, row)?;
                            ex.txn().speculative_row(probe, rowid, bytes);
                            out.computed.push(probe.clone());
                        }
                    }
                    KeyState::Taken(_) | KeyState::Busy(_) => out.conflict = true,
                },
                _ => {
                    if put_entry(ex, td, idx, &e, rowid, true)? {
                        out.rechecks.push(idx.oid);
                    }
                }
            }
        }
        check_exclusion(ex, td, idx, rowid, row, &mut out.rechecks)?;
    }
    if !out.conflict {
        index_unfinished::row_changed(ex, td, rowid, None, Some(row))?;
    }
    Ok(out)
}

/// Whether `ON CONFLICT` can insert speculatively: every arbiter is a unique B-tree index whose keys
/// are stored as they are. The others are locked while the row is checked.
pub(crate) fn speculative_arbiters(td: &TableDesc, arbiters: Option<&[Oid]>) -> bool {
    let mut any = false;
    td.indexes.iter().filter(|i| is_arbiter(i, arbiters)).all(|i| {
        any = true;
        i.exclusion.is_empty() && !i.deferrable && !i.is_compared() && !index_method::handles(i)
    }) && any
}

/// [`insert_entries`] with the entries of `ready` (by index OID) already evaluated for `row`.
pub(crate) fn insert_entries_with(
    ex: &mut Executor,
    td: &TableDesc,
    rowid: u64,
    row: &[Datum],
    ready: &mut Vec<(Oid, EntryKey)>,
) -> Result<Vec<Oid>> {
    let mut rechecks = Vec::new();
    for idx in &td.indexes {
        if crate::vector_index::handles(ex, idx) {
            crate::vector_index::insert(ex, idx, rowid, row)?;
        } else if index_method::handles(idx) {
            index_method::insert(ex, idx, rowid, row)?;
        } else if let Some(e) = match ready.iter().position(|(oid, _)| *oid == idx.oid) {
            Some(at) => Some(index_key::entry_for_row(ready.swap_remove(at).1, rowid)),
            None => index_key::make_entry(ex, idx, rowid, row)?,
        } {
            e.check_size(ex, idx, rowid, row)?;
            if put_entry(ex, td, idx, &e, rowid, true)? {
                rechecks.push(idx.oid);
            }
        }
        check_exclusion(ex, td, idx, rowid, row, &mut rechecks)?;
    }
    index_unfinished::row_changed(ex, td, rowid, None, Some(row))?;
    Ok(rechecks)
}

/// Enforce the exclusion constraint of `idx`, or the uniqueness of a [`compared`] index, on a stored
/// row, or note that it is checked later.
fn check_exclusion(
    ex: &mut Executor,
    td: &TableDesc,
    idx: &IndexDesc,
    rowid: u64,
    row: &[Datum],
    rechecks: &mut Vec<Oid>,
) -> Result<()> {
    let unique = idx.unique && idx.is_compared();
    if idx.exclusion.is_empty() && !unique {
        return Ok(());
    }
    if idx.deferrable {
        crate::exclusion::reject_empty(ex, td, idx, row)?;
        rechecks.push(idx.oid);
        return Ok(());
    }
    if unique {
        return compared::check_unique(ex, td, idx, rowid, row);
    }
    crate::exclusion::check(ex, td, idx, rowid, row)
}

/// Remove the entries of the old image of row `rowid` from every index.
pub fn delete_entries(ex: &mut Executor, td: &TableDesc, rowid: u64, old_row: &[Datum]) -> Result<()> {
    for idx in &td.indexes {
        if !idx.exclusion.is_empty() {
            crate::exclusion::mark_writer(ex, idx, rowid)?;
        }
        if crate::vector_index::handles(ex, idx) {
            crate::vector_index::delete(ex, idx, rowid, old_row)?;
        } else if index_method::handles(idx) {
            index_method::delete(ex, idx, rowid, old_row)?;
        } else if let Some(e) = index_key::make_entry(ex, idx, rowid, old_row)? {
            let key = stored_key(ex, idx, e, rowid)?;
            remove_entry(ex, &key)?;
        }
    }
    index_unfinished::row_changed(ex, td, rowid, Some(old_row), None)
}

/// Whether an UPDATE assigning `cols` can change the entries of `idx`: it assigns a column the keys,
/// the stored columns, an expression or the predicate read. Else PG's update is heap-only and computes
/// no expression.
fn index_touched(idx: &IndexDesc, cols: &[i16]) -> bool {
    let reads = |e: &BoundExpr| {
        e.any(&mut |n| matches!(n.kind, ExprKind::InputRef(at) if cols.iter().any(|c| i64::from(*c) == i64::from(at) + 1)))
    };
    if idx.predicate.as_ref().is_some_and(reads) {
        return true;
    }
    // Entries of the other access methods do not hold the INCLUDE columns.
    let stored: &[IdxKeyDesc] = if index_method::handles(idx) { &[] } else { &idx.include };
    idx.keys.iter().chain(stored).any(|k| match (k.column, &k.expr) {
        (Some(attnum), _) => cols.contains(&attnum),
        (None, Some(expr)) => reads(expr),
        (None, None) => true,
    })
}

/// Replace the entries of an updated row (module docs). `modified_cols`: attnums assigned by the
/// UPDATE when known (lets the implementation skip indexes whose key columns, expressions and
/// predicate columns are untouched); `None` = recompute everything. Returns the indexes that need a
/// recheck of the row.
pub fn update_entries(
    ex: &mut Executor,
    td: &TableDesc,
    rowid: u64,
    old_row: &[Datum],
    new_row: &[Datum],
    modified_cols: Option<&[i16]>,
) -> Result<Vec<Oid>> {
    let mut rechecks = Vec::new();
    for idx in &td.indexes {
        // Whatever the update changed: until this transaction ends, nobody can tell whether the row stays.
        if !idx.exclusion.is_empty() {
            crate::exclusion::mark_writer(ex, idx, rowid)?;
        }
        if let Some(cols) = modified_cols
            && !index_touched(idx, cols) {
                continue;
            }
        if idx.is_compared() && compared::unchanged(ex, idx, old_row, new_row)? {
            continue;
        }
        if crate::vector_index::handles(ex, idx) {
            crate::vector_index::update(ex, idx, rowid, old_row, new_row)?;
            check_exclusion(ex, td, idx, rowid, new_row, &mut rechecks)?;
            continue;
        }
        if index_method::handles(idx) {
            index_method::update(ex, idx, rowid, old_row, new_row)?;
            check_exclusion(ex, td, idx, rowid, new_row, &mut rechecks)?;
            continue;
        }
        let old_e = index_key::make_entry(ex, idx, rowid, old_row)?;
        let new_e = index_key::make_entry(ex, idx, rowid, new_row)?;
        if let (Some(o), Some(n)) = (&old_e, &new_e)
            && o.key == n.key {
                // Same key bytes (equal key values, same rowid): at most the stored columns changed.
                if o.value != n.value {
                    let value = n.value.clone();
                    let key = stored_key(ex, idx, n.clone(), rowid)?;
                    ex.txn().lock_current(&key, LockMode::ForUpdate, WaitPolicy::Block)?;
                    ex.txn().put_fresh(&key, &value)?;
                }
                continue;
            }
        // Delete the old entry first so the unique check does not see the row's own key.
        if let Some(o) = old_e {
            let key = stored_key(ex, idx, o, rowid)?;
            remove_entry(ex, &key)?;
        }
        if let Some(n) = new_e {
            n.check_size(ex, idx, rowid, new_row)?;
            if put_entry(ex, td, idx, &n, rowid, false)? {
                rechecks.push(idx.oid);
            }
        }
        check_exclusion(ex, td, idx, rowid, new_row, &mut rechecks)?;
    }
    index_unfinished::row_changed(ex, td, rowid, Some(old_row), Some(new_row))?;
    Ok(rechecks)
}
