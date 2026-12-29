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
use std::collections::HashMap;
use std::ops::Bound;

use pgarbor_common::kv::prefix_upper_bound;
use pgarbor_common::{Oid, PgError, Result, SqlState, FIRST_NORMAL_OID};
use pgarbor_core::locks::LockMode;
use pgarbor_core::WaitPolicy;
use pgarbor_sql::ir::{BoundExpr, ExprKind};
use pgarbor_types::{Datum, TypeId};

use crate::analyze::sizes::{self, BuiltIndex};
use crate::error;
use crate::index_key::{self, EntryKey};
use crate::index_method::{self, compared};
use crate::index_unfinished;
use crate::rowstore::{self, HeapCursor, RowLock};
use crate::runtime::Executor;
use crate::tabledesc::{table_desc, IdxKeyDesc, IndexDesc, TableDesc};
use crate::txn::{kv_scan_vec, LatestRead};
use crate::visible;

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
enum KeyState {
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
fn lock_key(ex: &mut Executor, td: &TableDesc, idx: &IndexDesc, probe: &[u8], wait: bool) -> Result<KeyState> {
    lock_key_as(ex, td, idx, probe, wait, false, None)
}

/// Whether an index can hold rows with equal keys that no recheck waits for: a key column of a type of
/// this database may hold a composite value, which compares without its dropped attributes.
fn can_hold_equal_keys(idx: &IndexDesc) -> bool {
    idx.unique && idx.key_cols.iter().any(|c| c.ty.oid >= FIRST_NORMAL_OID)
}

/// A row other than `own` that has the key `probe` in a suffixed entry.
fn suffixed_holder(ex: &mut Executor, idx: &IndexDesc, probe: &[u8], own: Option<u64>) -> Result<Option<u64>> {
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
fn taken_probe(ex: &mut Executor, td: &TableDesc, idx: &IndexDesc, probe: &[u8], values: &[Datum]) -> Result<PgError> {
    ex.txn().note_write(probe)?;
    taken_key(ex, td, idx, values)
}

/// Make this transaction, which holds the lock of the unique key `probe`, store `value` under it. A
/// transaction snapshot may still have the row that had the key before: that row stays reachable for
/// this transaction's own scans under a suffixed entry which is never committed.
fn put_owner(ex: &mut Executor, probe: &[u8], key: &[u8], value: &[u8]) -> Result<()> {
    if !ex.txn().isolation().uses_statement_snapshot() {
        if let Some(seen) = ex.txn().snapshot_get(probe)? {
            let rowid = index_key::rowid_of_entry_value(&seen)?;
            if ex.txn().get_untracked(probe)?.as_deref() == Some(&seen[..]) {
                ex.txn().put_private(&index_key::with_rowid(probe, rowid), &seen)?;
            }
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
    let owned = !matches!(lock_key_for(ex, &td, idx, probe, rowid)?, KeyState::Free);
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
        return Err(taken_probe(ex, &td, idx, probe, &e.values)?);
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
        if let Some(cols) = modified_cols {
            if !index_touched(idx, cols) {
                continue;
            }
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
        if let (Some(o), Some(n)) = (&old_e, &new_e) {
            if o.key == n.key {
                // Same key bytes (equal key values, same rowid): at most the stored columns changed.
                if o.value != n.value {
                    let value = n.value.clone();
                    let key = stored_key(ex, idx, n.clone(), rowid)?;
                    ex.txn().lock_current(&key, LockMode::ForUpdate, WaitPolicy::Block)?;
                    ex.txn().put_fresh(&key, &value)?;
                }
                continue;
            }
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

fn is_arbiter(idx: &IndexDesc, arbiters: Option<&[Oid]>) -> bool {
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
            if excluding {
                if let Some(lock) = compared::lock_busy(ex, idx, row)? {
                    return Ok(Probe::Wait(lock));
                }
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
            if let Some(c) = conflicting_row(ex, td, idx, entry.rowid, None, mode)? {
                if compared::same_key(ex, idx, row, &c.row)? {
                    return Ok(Probe::Done(Some(c)));
                }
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
            if idx.keys.iter().any(|k| k.column.is_none()) {
                if let Some(image) = crate::exclusion::latest_image(ex, td, rowid)? {
                    let found = rowstore::decode_row(td, &image, None)?;
                    index_key::make_entry(ex, idx, rowid, &found)?;
                }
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
        if let Some(probe) = &e.probe {
            if let Some(first) = seen.insert(probe.clone(), rowid) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{ExecContext, NoGuc, NoServices, SessionEnv};
    use crate::memtxn::MemTxn;
    use crate::runtime::Runtime;
    use crate::tabledesc::{ColDesc, IdxKeyDesc};
    use pgarbor_catalog::model::{IndexMethod, RelKind};
    use pgarbor_types::context::IoConfig;
    use pgarbor_types::keycodec::KeyColumn;
    use std::cell::Cell;

    /// Table 16400 with one column `a int4` and a unique index 16401 on it.
    fn test_table() -> TableDesc {
        TableDesc {
            oid: 16400,
            schema: "public".into(),
            name: "t".into(),
            kind: RelKind::Table,
            cols: vec![ColDesc {
                attnum: 1,
                name: "a".into(),
                ty: TypeId::INT4,
                not_null: false,
                dropped: false,
                generated: None,
                identity: None,
                missing: None,
                storage: None,
            compression: None,
            collation: 0,
            }],
            unfinished: Vec::new(),
            indexes: vec![IndexDesc {
                valid: true,
                stale: None,
                oid: 16401,
                name: "t_a_key".into(),
                unique: true,
                primary: false,
                deferrable: false,
                nulls_not_distinct: false,
                include: Vec::new(),
                keys: vec![IdxKeyDesc {
                    column: Some(1),
                    expr: None,
                    ty: TypeId::INT4,
                    descending: false,
                    nulls_first: false,
                    label: "a".into(),
                }],
                key_cols: vec![KeyColumn::asc(TypeId::INT4)],
                predicate: None,
                constraint: None,
                method: IndexMethod::Btree,
                exclusion: Vec::new(),
                without_overlaps: false,
                checks: Vec::new(),
                rules: vec![pgarbor_catalog::index_am::KeyRule::Ordered],
                key_options: Vec::new(),
                returned: Vec::new(),
                support: vec![None],
                options: Vec::new(),
            }],
            checks: Vec::new(),
            virtual_not_null: Vec::new(),
            stored_generated: Vec::new(),
            renamed_labels: None,
            toast_target: None,
            fill_reserve: 0,
            fks_out: Vec::new(),
            fks_in: Vec::new(),
        }
    }

    /// Runs `body` with an executor over `txn` (a MemTxn with the bootstrapped catalog).
    fn run_with_ex(txn: &mut MemTxn, body: &mut dyn FnMut(&mut Executor<'_, '_, '_>) -> Result<()>) -> Result<()> {
        let (_, catalog) = pgarbor_catalog::testing::bootstrapped()?;
        let guc = NoGuc;
        let services = NoServices;
        let rng = Cell::new(1u128);
        let se = SessionEnv::new(catalog, IoConfig::default(), &guc, &services, &rng, 0, 0);
        let mut cx = ExecContext::new(txn, se);
        let mut rt = Runtime::default();
        let mut ex = Executor::new(&mut rt, &mut cx);
        body(&mut ex)
    }

    fn all_keys(ex: &mut Executor) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        kv_scan_vec(&*ex.txn(), Bound::Unbounded, Bound::Unbounded, usize::MAX)
    }

    #[test]
    fn duplicate_key_insert_is_23505() -> Result<()> {
        let td = test_table();
        let mut txn = MemTxn::new();
        run_with_ex(&mut txn, &mut |ex: &mut Executor<'_, '_, '_>| {
            insert_entries(ex, &td, 1, &[Datum::Int4(1)])?;
            let err = match insert_entries(ex, &td, 2, &[Datum::Int4(1)]) {
                Err(e) => e,
                Ok(_) => return Err(PgError::internal("duplicate insert was accepted")),
            };
            assert_eq!(err.sqlstate.code(), "23505");
            assert_eq!(err.message, "duplicate key value violates unique constraint \"t_a_key\"");
            assert_eq!(err.detail.as_deref(), Some("Key (a)=(1) already exists."));
            Ok(())
        })
    }

    #[test]
    fn null_keys_do_not_conflict() -> Result<()> {
        let td = test_table();
        let mut txn = MemTxn::new();
        run_with_ex(&mut txn, &mut |ex: &mut Executor<'_, '_, '_>| {
            insert_entries(ex, &td, 1, &[Datum::Null])?;
            insert_entries(ex, &td, 2, &[Datum::Null])?;
            assert_eq!(all_keys(ex)?.len(), 2);
            Ok(())
        })
    }

    #[test]
    fn update_with_unchanged_key_writes_nothing() -> Result<()> {
        let td = test_table();
        let mut txn = MemTxn::new();
        run_with_ex(&mut txn, &mut |ex: &mut Executor<'_, '_, '_>| {
            insert_entries(ex, &td, 1, &[Datum::Int4(5)])?;
            let before = all_keys(ex)?;
            update_entries(ex, &td, 1, &[Datum::Int4(5)], &[Datum::Int4(5)], None)?;
            assert_eq!(all_keys(ex)?, before);
            Ok(())
        })
    }

    #[test]
    fn update_that_changes_key_moves_entry() -> Result<()> {
        let td = test_table();
        let mut txn = MemTxn::new();
        run_with_ex(&mut txn, &mut |ex: &mut Executor<'_, '_, '_>| {
            insert_entries(ex, &td, 1, &[Datum::Int4(5)])?;
            update_entries(ex, &td, 1, &[Datum::Int4(5)], &[Datum::Int4(6)], Some(&[1i16][..]))?;
            // The old key is free again, the new key is taken.
            insert_entries(ex, &td, 2, &[Datum::Int4(5)])?;
            assert!(insert_entries(ex, &td, 3, &[Datum::Int4(6)]).is_err());
            Ok(())
        })
    }

    #[test]
    fn delete_removes_entry() -> Result<()> {
        let td = test_table();
        let mut txn = MemTxn::new();
        run_with_ex(&mut txn, &mut |ex: &mut Executor<'_, '_, '_>| {
            insert_entries(ex, &td, 1, &[Datum::Int4(7)])?;
            delete_entries(ex, &td, 1, &[Datum::Int4(7)])?;
            assert!(all_keys(ex)?.is_empty());
            Ok(())
        })
    }

    #[test]
    fn find_conflict_returns_live_row() -> Result<()> {
        let td = test_table();
        let mut txn = MemTxn::new();
        run_with_ex(&mut txn, &mut |ex: &mut Executor<'_, '_, '_>| {
            let rowid = rowstore::insert_heap(ex, &td, &[Datum::Int4(9)])?;
            insert_entries(ex, &td, rowid, &[Datum::Int4(9)])?;
            let found = find_conflict(ex, &td, &[Datum::Int4(9)], None, Some(LockMode::ForUpdate))?;
            let found = found.ok_or_else(|| PgError::internal("expected a conflicting row"))?;
            assert_eq!(found.rowid, rowid);
            assert_eq!(found.row, vec![Datum::Int4(9)]);
            assert!(find_conflict(ex, &td, &[Datum::Int4(10)], None, Some(LockMode::ForUpdate))?.is_none());
            Ok(())
        })
    }

    #[test]
    fn find_conflict_reports_a_non_arbiter_conflict_while_it_arbitrates_exclusion() -> Result<()> {
        // The arbiter is an exclusion constraint on `a`, so the insert must not run unprotected.
        let mut td = test_table();
        let mut arbiter = td.indexes[0].clone();
        arbiter.oid = 16402;
        arbiter.name = "arb".into();
        arbiter.unique = false;
        // int4eq; with no row in the heap it is never called.
        arbiter.exclusion = vec![pgarbor_sql::ir::OpRef { op: 96, proc: 65, name: "=".into(), volatility: pgarbor_types::catalog_data::Volatility::Immutable, strict: true, collation: 0 }];
        td.indexes.push(arbiter);
        let mut txn = MemTxn::new();
        run_with_ex(&mut txn, &mut |ex: &mut Executor<'_, '_, '_>| {
            let key = index_key::make_entry(ex, &td.indexes[0], 1, &[Datum::Int4(9)])?
                .ok_or_else(|| PgError::internal("expected an entry"))?;
            ex.txn().put(&key.key, &index_key::entry_value(1))?;
            // No row is in the heap, so the arbiter is clear; `t_a_key` holds the key.
            let found = find_conflict(ex, &td, &[Datum::Int4(9)], Some(&[16402]), Some(LockMode::ForUpdate));
            assert_eq!(found.err().map(|e| e.sqlstate), Some(SqlState::UNIQUE_VIOLATION));
            Ok(())
        })
    }

    #[test]
    fn deferred_unique_recheck_after_same_txn_owner_delete() -> Result<()> {
        let mut td = test_table();
        td.indexes[0].deferrable = true;
        let mut txn = MemTxn::new();
        run_with_ex(&mut txn, &mut |ex: &mut Executor<'_, '_, '_>| {
            // Row 1 owns key 1 (unsuffixed entry).
            assert!(insert_entries(ex, &td, 1, &[Datum::Int4(1)])?.is_empty());
            // Row 2 conflicts with row 1 and is stored under a suffixed entry awaiting recheck.
            assert_eq!(insert_entries(ex, &td, 2, &[Datum::Int4(1)])?, vec![16401]);
            // Deleting the previous owner frees the unsuffixed key in the same transaction.
            delete_entries(ex, &td, 1, &[Datum::Int4(1)])?;
            // Recheck promotes row 2 from its suffixed entry to the unsuffixed owner.
            recheck(ex, &td, &td.indexes[0], 2, &[Datum::Int4(1)])?;
            let entries = all_keys(ex)?;
            assert_eq!(entries.len(), 1);
            assert_eq!(index_key::rowid_of_entry_value(&entries[0].1)?, 2);
            // A third row inserted with the same key sees row 2 as owner and fails recheck with 23505.
            assert_eq!(insert_entries(ex, &td, 3, &[Datum::Int4(1)])?, vec![16401]);
            let err = recheck(ex, &td, &td.indexes[0], 3, &[Datum::Int4(1)]).expect_err("row 2 still owns key 1");
            assert_eq!(err.sqlstate, SqlState::UNIQUE_VIOLATION);
            Ok(())
        })
    }

    #[test]
    fn deferred_unique_recheck_suffixed_holder_ignores_own_and_detects_other() -> Result<()> {
        let mut td = test_table();
        td.indexes[0].deferrable = true;
        let mut txn = MemTxn::new();
        run_with_ex(&mut txn, &mut |ex: &mut Executor<'_, '_, '_>| {
            let e1 = index_key::make_entry(ex, &td.indexes[0], 1, &[Datum::Int4(7)])?
                .ok_or_else(|| PgError::internal("expected entry"))?;
            let probe = e1.probe.clone().ok_or_else(|| PgError::internal("expected probe"))?;
            let v2 = index_key::entry_value(2);
            let v3 = index_key::entry_value(3);
            // Simulate row 1 (previous owner) already deleted while rows 2 and 3 hold suffixed entries.
            ex.txn().put(&index_key::with_rowid(&probe, 2), &v2)?;
            ex.txn().put(&index_key::with_rowid(&probe, 3), &v3)?;
            // Mark the key column with a user-defined OID so `can_hold_equal_keys` / `suffixed_holder` run.
            td.indexes[0].key_cols[0].ty = TypeId { oid: FIRST_NORMAL_OID, typmod: -1 };
            assert_eq!(suffixed_holder(ex, &td.indexes[0], &probe, Some(2))?, Some(3));
            assert_eq!(suffixed_holder(ex, &td.indexes[0], &probe, Some(3))?, Some(2));
            // Once row 3 is deleted, `suffixed_holder` ignores row 2's own entry and reports free.
            ex.txn().delete(&index_key::with_rowid(&probe, 3))?;
            assert_eq!(suffixed_holder(ex, &td.indexes[0], &probe, Some(2))?, None);
            assert!(matches!(lock_key_for(ex, &td, &td.indexes[0], &probe, 2)?, KeyState::Free));
            Ok(())
        })
    }
}
