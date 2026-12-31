//! CREATE INDEX CONCURRENTLY and REINDEX CONCURRENTLY (PG `DefineIndex`, `ReindexRelationConcurrently`):
//! an index is built while other sessions go on writing the table.
//!
//! The command holds a session lock in ShareUpdateExclusive mode, which keeps out DDL, VACUUM and other
//! builds but no writer, and works in several transactions:
//! 1. The index enters the catalog, not valid and not ready: nobody uses or writes it.
//! 2. The transactions that were writing the table end. The index is filled from one snapshot, and
//!    another transaction makes it *ready*: writers keep it up to date from now on (`index_unfinished`).
//! 3. The transactions that were writing the table without doing that end. Now the rows that changed since
//!    the snapshot of the build are the only ones the index can be wrong about, and it cannot become wrong
//!    about others. [`validate`] corrects them.
//! 4. The transactions that still read under an older snapshot end, and the index becomes valid.
//!
//! An error leaves the index behind as far as it got, for the user to drop or rebuild.
//!
//! ## Finding what to correct
//! PostgreSQL compares the whole table with the whole index in step 3. Trees here are copy-on-write, so
//! the difference between two snapshots of the table gives the rows that changed at a cost that follows
//! their number. The entries of these rows are found by reading the index once.
//!
//! Corrections do not wait for writers of the rows: each is committed only if the row is still what it was
//! made from (`Txn::write_if_unchanged`), and rows that may have changed are looked at again. A writer that
//! has changed the row but has not committed stores or removes the entries of its own image later, which
//! overrides the correction. Only for a unique key another transaction is about to change does the check
//! wait, as PostgreSQL does.
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ops::Bound;
use std::time::Duration;

use pgarbor_catalog::ddl::spec::IndexSpec;
use pgarbor_catalog::model::{IndexState, ObjClass, ObjectAddress};
use pgarbor_catalog::{CatalogSnapshot, CatalogTxn, DropBehavior, FollowUp};
use pgarbor_sql::ir::BoundDrop;
use pgarbor_common::kv::prefix_upper_bound;
use pgarbor_common::{KvRead, Oid, PgError, Result};
use pgarbor_core::locks::LockMode;
use pgarbor_core::txn::TxnSnapshot;
use pgarbor_core::types::{IsolationLevel, TxnOptions};
use pgarbor_core::WaitPolicy;

use crate::analyze::sizes::{self, BuiltIndex, Origin};
use crate::context::ExecContext;
use crate::ddl_driver::run_ddl;
use crate::ddl_followup::run_followups;
use crate::error::{self, is_catalog_retry};
use crate::index_unfinished::{self, Entry, Holder};
use crate::result::ExecResult;
use crate::rowstore::{self, row_key, rowid_of_key};
use crate::runtime::{Executor, Runtime};
use crate::tabledesc::{self, IndexDesc, TableDesc};
use crate::{index_key, index_maint, index_method, rel_locks, spi, utility};

/// Rows corrected in one transaction. Writers of these rows wait for it.
const ROWS_AT_ONCE: usize = 1000;

/// CREATE INDEX CONCURRENTLY of a permanent or unlogged table.
pub(crate) fn create(cx: &mut ExecContext, spec: &IndexSpec) -> Result<ExecResult> {
    let done = || Ok(ExecResult::command("CREATE INDEX"));
    let (index, outcome) = run_ddl(cx, |ddl| {
        let index = ddl.create_index(spec)?;
        if let Some(index) = index {
            ddl.set_index_valid(index, false)?;
        }
        Ok(index)
    })?;
    let Some(index) = index else { return done() };
    let now: Vec<_> = outcome.follow_ups.into_iter().filter(|f| !matches!(f, FollowUp::BuildIndex { .. })).collect();
    run_followups(cx, &now, None, &[])?;
    let mut held = SessionLocks::default();
    let built = held.lock(cx, spec.table).and_then(|()| {
        next_transaction(cx, true)?;
        fill(cx, spec.table, &[index], Origin::Created)?;
        next_transaction(cx, true)?;
        // Until the last commit this transaction holds the lock.
        lock_table(cx, spec.table)?;
        change_catalog(cx, |ddl| ddl.set_index_valid(index, true))
    });
    held.release(cx).and(built)?;
    done()
}

/// DROP INDEX CONCURRENTLY (PG `index_drop` with `concurrent`): the index stops being planned with,
/// then stops being written, and goes once nobody can be using it.
pub(crate) fn drop_index(cx: &mut ExecContext, table: Oid, index: Oid, d: &BoundDrop) -> Result<()> {
    // What forbids the drop is reported before the index is touched.
    if let Some(target) = d.targets.first() {
        pgarbor_catalog::ddl::drop_stmt::require_drop_relation(&cx.se.env, index, &target.name)?;
    }
    let address = ObjectAddress { class: ObjClass::Relation, oid: index, sub_id: 0 };
    pgarbor_catalog::drop::plan_drop(&cx.se.env, &[address], DropBehavior::Restrict)?;
    let mut held = SessionLocks::default();
    let dropped = drop_under(cx, table, index, &mut held);
    held.release(cx).and(dropped)
}

fn drop_under(cx: &mut ExecContext, table: Oid, index: Oid, held: &mut SessionLocks) -> Result<()> {
    // The index is named by OID from here on: the name may come to mean another index while the locks wait.
    let address = ObjectAddress { class: ObjClass::Relation, oid: index, sub_id: 0 };
    held.lock(cx, table)?;
    held.lock(cx, index)?;
    change_catalog(cx, |ddl| ddl.clear_index_valid(index))?;
    next_transaction(cx, true)?;
    wait_for_lockers(cx, table, LockMode::AccessExclusive)?;
    change_catalog(cx, |ddl| ddl.set_index_state(index, IndexState::Dead))?;
    next_transaction(cx, true)?;
    wait_for_lockers(cx, table, LockMode::AccessExclusive)?;
    // Not a plain lock: another session's schema change since the wait must not end this command, which has
    // committed already and cannot start again.
    lock_table(cx, table)?;
    let outcome = loop {
        cx.txn.check_interrupts()?;
        match cx.txn.lock_ddl() {
            Ok(()) => break run_ddl(cx, |ddl| ddl.drop_objects(&[address], DropBehavior::Restrict))?.1,
            Err(e) if is_catalog_retry(&e) => refresh(cx)?,
            Err(e) => return Err(e),
        }
    };
    run_followups(cx, &outcome.follow_ups, None, &[])
}

/// REINDEX CONCURRENTLY of the indexes `indexes` of one table. Their copies take their place, and an
/// error leaves whatever there is of the copies and originals by then. `whole`: the command names the table,
/// so the index of its TOAST table is replaced too.
pub(crate) fn rebuild(cx: &mut ExecContext, table: Oid, indexes: &[Oid], space: Option<Oid>, whole: bool) -> Result<()> {
    let mut held = SessionLocks::default();
    // An index expression must not drop an index while it is rebuilt (PG `CheckTableNotInUse`).
    let _open = crate::in_use::InUse::new(cx.se.services.session_key(), indexes.to_vec());
    let rebuilt = rebuild_under(cx, table, indexes, space, whole, &mut held);
    held.release(cx).and(rebuilt)
}

fn rebuild_under(
    cx: &mut ExecContext,
    table: Oid,
    indexes: &[Oid],
    space: Option<Oid>,
    whole: bool,
    held: &mut SessionLocks,
) -> Result<()> {
    for &oid in std::iter::once(&table).chain(indexes) {
        held.lock(cx, oid)?;
    }
    let copies = change_catalog(cx, |ddl| {
        let mut copies = Vec::with_capacity(indexes.len());
        for &index in indexes {
            let copy = ddl.copy_index(index)?;
            ddl.refresh_entry_order(copy)?;
            if let Some(space) = space {
                ddl.set_relation_tablespace(copy, space)?;
            }
            copies.push(copy);
        }
        Ok(copies)
    })?;
    for &copy in &copies {
        held.lock(cx, copy)?;
    }
    next_transaction(cx, true)?;
    fill(cx, table, &copies, Origin::Rebuilt)?;

    next_transaction(cx, true)?;
    change_catalog(cx, |ddl| {
        indexes.iter().zip(&copies).try_for_each(|(index, copy)| ddl.swap_index(*index, *copy))?;
        if whole { ddl.rebuilt_toast_index(table, true) } else { Ok(()) }
    })?;
    next_transaction(cx, true)?;
    // Plans made before the swap may still read the old indexes, and writers keep them up to date.
    wait_for_lockers(cx, table, LockMode::AccessExclusive)?;
    change_catalog(cx, |ddl| indexes.iter().try_for_each(|index| ddl.set_index_state(*index, IndexState::Dead)))?;
    next_transaction(cx, true)?;
    // Writers that still did so.
    wait_for_lockers(cx, table, LockMode::AccessExclusive)?;
    lock_table(cx, table)?;
    change_catalog(cx, |ddl| indexes.iter().try_for_each(|index| ddl.drop_swapped_index(*index)))?;
    let mut rt = Runtime::default();
    let mut ex = Executor::new(&mut rt, cx);
    indexes.iter().try_for_each(|index| rowstore::delete_relation_data(&mut ex, *index).map(drop))?;
    // The old indexes are gone even if an event trigger that runs at the end of the command fails.
    next_transaction(cx, true)
}

/// REINDEX CONCURRENTLY of the index of the TOAST table `toast` of `owner`. PGArbor keeps long values with
/// their rows, so there are no entries to build: the index gets a new identity, once the transactions that
/// write or delete such values are over.
pub(crate) fn rebuild_toast(cx: &mut ExecContext, owner: Oid, toast: Oid) -> Result<()> {
    let mut held = SessionLocks::default();
    let rebuilt = held.lock(cx, toast).and_then(|()| {
        next_transaction(cx, true)?;
        wait_for_lockers(cx, toast, LockMode::Share)?;
        change_catalog(cx, |ddl| ddl.rebuilt_toast_index(owner, true))?;
        next_transaction(cx, true)?;
        // Plans made before may still read the old index.
        wait_for_lockers(cx, toast, LockMode::AccessExclusive)
    });
    held.release(cx).and(rebuilt)
}

/// The relations the session has locked in ShareUpdateExclusive mode, over the transactions of a command.
#[derive(Default)]
struct SessionLocks(Vec<Oid>);

impl SessionLocks {
    fn lock(&mut self, cx: &mut ExecContext, relation: Oid) -> Result<()> {
        cx.txn.lock_relation_session(relation, LockMode::ShareUpdateExclusive)?;
        self.0.push(relation);
        Ok(())
    }

    fn release(self, cx: &mut ExecContext) -> Result<()> {
        let mut result = Ok(());
        for relation in self.0 {
            result = result.and(cx.txn.unlock_relation_session(relation, LockMode::ShareUpdateExclusive));
        }
        result
    }
}

/// End the transaction and start the next one. Whatever the session's defaults are, it reads what is
/// committed when it starts, and can write: the command was allowed to begin.
pub(crate) fn next_transaction(cx: &mut ExecContext, commit: bool) -> Result<()> {
    utility::restart_transaction(cx, commit, &|defaults| {
        Some(TxnOptions { isolation: IsolationLevel::ReadCommitted, read_only: false, ..defaults })
    })?;
    reload_catalog(cx)
}

/// Read what is committed now, after a wait at the start of a transaction.
pub(crate) fn refresh(cx: &mut ExecContext) -> Result<()> {
    cx.txn.refresh_snapshot()?;
    reload_catalog(cx)
}

/// Take the catalog from the transaction's snapshot. Other sessions have changed it since the command
/// was bound.
fn reload_catalog(cx: &mut ExecContext) -> Result<()> {
    let snapshot = CatalogSnapshot::load(&*cx.txn)?;
    cx.set_catalog_snapshot(snapshot);
    Ok(())
}

/// Run a catalog change as the first work of a transaction. In the first transaction of the command a
/// catalog that has changed since the command was bound makes the whole command start again.
pub(crate) fn change_catalog<T>(cx: &mut ExecContext, f: impl FnOnce(&mut CatalogTxn) -> Result<T>) -> Result<T> {
    loop {
        cx.txn.check_interrupts()?;
        match cx.txn.lock_ddl() {
            Ok(()) => return run_ddl(cx, f).map(|(value, _)| value),
            // Another session has changed the catalog since the snapshot. With the lock in hand that
            // cannot happen again.
            Err(e) if is_catalog_retry(&e) && cx.stmt.ended_transaction => refresh(cx)?,
            Err(e) => return Err(e),
        }
    }
}

/// Lock `table` as the first work of a later transaction, which reads the catalog as it is with the lock in hand.
pub(crate) fn lock_table(cx: &mut ExecContext, table: Oid) -> Result<()> {
    spi::run_current(cx, &mut |cx| rel_locks::lock_relation(cx, table, LockMode::ShareUpdateExclusive))
}

/// Wait for the transactions that hold a lock on `table` which conflicts with `mode`. The transaction
/// must not have done anything yet.
pub(crate) fn wait_for_lockers(cx: &mut ExecContext, table: Oid, mode: LockMode) -> Result<()> {
    cx.txn.wait_for_lockers(&[table], mode)?;
    refresh(cx)
}

/// Whether other builds can ignore the snapshots of this one: nothing but the table is read under them
/// (PG `PROC_IN_SAFE_IC`).
fn is_safe(cx: &ExecContext, index: Oid) -> bool {
    let index = cx.se.env.snapshot().index(index);
    index.is_some_and(|i| i.predicate.is_none() && i.keys.iter().all(|k| k.expr.is_none()))
}

/// The next transaction, for work on `index` alone.
fn next_for(cx: &mut ExecContext, index: Oid) -> Result<()> {
    next_transaction(cx, true)?;
    if is_safe(cx, index) {
        cx.txn.hide_snapshot();
    }
    Ok(())
}

/// Steps 2 to 4 of the module docs for new indexes of `table`, up to where they can become valid. Starts
/// and ends in a transaction that has done nothing.
fn fill(cx: &mut ExecContext, table: Oid, indexes: &[Oid], origin: Origin) -> Result<()> {
    wait_for_lockers(cx, table, LockMode::Share)?;
    let mut snapshots = Vec::with_capacity(indexes.len());
    for &index in indexes {
        cx.txn.check_interrupts()?;
        next_for(cx, index)?;
        snapshots.push(cx.txn.data_snapshot());
        let built = build(cx, table, index)?;
        // The entries come first: a catalog change of another session must not make the build start again.
        next_for(cx, index)?;
        change_catalog(cx, |ddl| ddl.set_index_state(index, IndexState::Ready))?;
        sizes::record_builds(cx, table, &[built], origin)?;
    }
    next_transaction(cx, true)?;
    wait_for_lockers(cx, table, LockMode::Share)?;
    for (&index, built_from) in indexes.iter().zip(&snapshots) {
        cx.txn.check_interrupts()?;
        next_for(cx, index)?;
        // Without a snapshot the transaction adapter has no other sessions.
        let Some(built_from) = built_from else { continue };
        let checked = validate(cx, table, index, built_from)?;
        next_transaction(cx, true)?;
        if let Some(checked) = checked {
            cx.txn.wait_for_older_snapshots(&checked)?;
            refresh(cx)?;
        }
    }
    Ok(())
}

fn build(cx: &mut ExecContext, table: Oid, index: Oid) -> Result<BuiltIndex> {
    let mut rt = Runtime::default();
    let mut ex = Executor::new(&mut rt, cx);
    let td = tabledesc::build_table_desc(ex.se(), table)?;
    let idx = tabledesc::any_index(ex.se(), index)?;
    index_maint::build_index(&mut ex, &td, &idx)
}

/// A row to look at, with the keys it may have entries under.
type Suspect = (u64, BTreeSet<Vec<u8>>);

/// Bounded exponential backoff when `validate()` hits contended row locks without a `wait_for` key.
const RETRY_BACKOFF_INITIAL: Duration = Duration::from_millis(1);
const RETRY_BACKOFF_MAX: Duration = Duration::from_millis(50);
const RETRY_SLEEP_SLICE: Duration = Duration::from_millis(5);

struct RetryBackoff {
    next: Duration,
}

impl RetryBackoff {
    fn new() -> Self {
        Self { next: RETRY_BACKOFF_INITIAL }
    }

    fn reset(&mut self) {
        self.next = RETRY_BACKOFF_INITIAL;
    }

    fn next_delay(&mut self) -> Duration {
        let delay = self.next.min(RETRY_BACKOFF_MAX);
        self.next = delay.saturating_mul(2).min(RETRY_BACKOFF_MAX);
        delay
    }

    fn sleep_interruptible(&mut self, check: impl Fn() -> Result<()>) -> Result<()> {
        let mut remaining = self.next_delay();
        while !remaining.is_zero() {
            check()?;
            let step = remaining.min(RETRY_SLEEP_SLICE);
            #[cfg(not(target_arch = "wasm32"))]
            std::thread::sleep(step);
            remaining = remaining.saturating_sub(step);
        }
        check()
    }
}

/// Correct the entries of the rows that changed after `built_from`, the snapshot the index was built from
/// (module docs). Returns a snapshot under which the index is right.
fn validate(cx: &mut ExecContext, table: Oid, index: Oid, built_from: &TxnSnapshot) -> Result<Option<TxnSnapshot>> {
    let mut suspects = suspects(cx, table, index, built_from)?;
    let mut backoff = RetryBackoff::new();
    while !suspects.is_empty() {
        cx.txn.check_interrupts()?;
        let batch: Vec<Suspect> = suspects.drain(..suspects.len().min(ROWS_AT_ONCE)).collect();
        let batch_len = batch.len();
        // The rows nobody else is changing stay as they are until the corrections are committed.
        let mut locked = BTreeSet::new();
        for (rowid, _) in &batch {
            let lock = cx.txn.lock_and_read_latest(&row_key(table, *rowid), LockMode::ForShare, WaitPolicy::NoWait)?;
            if matches!(lock, crate::txn::LatestRead::Locked { .. }) {
                locked.insert(*rowid);
            }
        }
        let any_unlocked = locked.len() < batch_len;
        cx.txn.refresh_snapshot()?;
        let (again, wait_for) = correct(cx, table, index, batch, &locked)?;
        let again_len = again.len();
        suspects.extend(again);
        next_for(cx, index)?;
        if let Some(key) = wait_for {
            backoff.reset();
            cx.txn.wait_for_key(&key, WaitPolicy::Block)?;
        } else if again_len > 0 && (again_len >= batch_len || (suspects.len() == again_len && any_unlocked)) {
            backoff.sleep_interruptible(|| cx.txn.check_interrupts())?;
        } else {
            backoff.reset();
        }
    }
    Ok(cx.txn.data_snapshot())
}

/// The rows that changed after `built_from`, in row order, and the entries the index has for them now.
fn suspects(cx: &mut ExecContext, table: Oid, index: Oid, built_from: &TxnSnapshot) -> Result<VecDeque<Suspect>> {
    let prefix = index_key::index_prefix(table);
    let mut rows: BTreeMap<u64, BTreeSet<Vec<u8>>> = BTreeMap::new();
    for key in cx.txn.changed_keys(built_from, &prefix, prefix_upper_bound(&prefix).as_deref())? {
        rows.insert(rowid_of_key(&key)?, BTreeSet::new());
    }
    if rows.is_empty() {
        return Ok(VecDeque::new());
    }
    let idx = tabledesc::any_index(&cx.se, index)?;
    let prefix = index_key::index_prefix(index);
    let upper = prefix_upper_bound(&prefix);
    let upper = upper.as_deref().map_or(Bound::Unbounded, Bound::Excluded);
    for (n, entry) in KvRead::scan(&*cx.txn, Bound::Included(&prefix[..]), upper)?.enumerate() {
        if n % 1024 == 0 {
            cx.txn.check_interrupts()?;
        }
        let (key, value) = entry?;
        if let Some(keys) = owner(&idx, &key, &value)?.and_then(|rowid| rows.get_mut(&rowid)) {
            keys.insert(key);
        }
    }
    Ok(rows.into_iter().collect())
}

/// The row an entry belongs to.
fn owner(idx: &IndexDesc, key: &[u8], value: &[u8]) -> Result<Option<u64>> {
    if index_method::handles(idx) {
        index_method::entry_owner(idx, key, value)
    } else {
        index_key::rowid_of_entry_value(value).map(Some)
    }
}

/// Prepare the corrections for the rows of `batch`, as the owner of the table. Returns the rows to look
/// at again, and a key to wait for before that.
fn correct(
    cx: &mut ExecContext,
    table: Oid,
    index: Oid,
    batch: Vec<Suspect>,
    locked: &BTreeSet<u64>,
) -> Result<(Vec<Suspect>, Option<Vec<u8>>)> {
    let owner = cx.se.env.snapshot().relation(table).ok_or_else(|| error::relation_vanished(table))?.owner;
    crate::ctas::with_restricted_search_path(cx, owner, true, |cx| {
        // Built here: the key names that errors show depend on the search path.
        let td = tabledesc::build_table_desc(&cx.se, table)?;
        let idx = tabledesc::any_index(&cx.se, index)?;
        let mut rt = Runtime::default();
        let mut ex = Executor::new(&mut rt, cx);
        let (mut again, mut wait_for) = (Vec::new(), None);
        let mut written = Written::default();
        let mut batch = batch.into_iter();
        while let Some((rowid, mut keys)) = batch.next() {
            match correct_row(&mut ex, &td, &idx, rowid, &mut keys, &mut written)? {
                Outcome::Deferred => {
                    again.push((rowid, keys));
                    again.extend(batch.by_ref());
                }
                Outcome::Right => {}
                Outcome::Corrected if locked.contains(&rowid) => {}
                Outcome::Corrected => again.push((rowid, keys)),
                Outcome::Unsettled(key) => {
                    again.push((rowid, keys));
                    wait_for = Some(key);
                }
            }
        }
        Ok((again, wait_for))
    })
}

/// The corrections queued for this commit. No read sees them, so a row whose check or change depends on
/// one of them waits for the next.
#[derive(Default)]
struct Written {
    keys: BTreeSet<Vec<u8>>,
    /// One of them claims a key of a compared unique index, and an equal key may have other bytes.
    compared_claim: bool,
}

enum Outcome {
    /// The entries of the row are right as of the snapshot, and its writers keep them so.
    Right,
    /// They are if the commit finds the row unchanged.
    Corrected,
    /// Wait for the transaction that holds this key.
    Unsettled(Vec<u8>),
    /// Look again after the corrections queued so far are committed.
    Deferred,
}

fn correct_row(
    ex: &mut Executor,
    td: &TableDesc,
    idx: &IndexDesc,
    rowid: u64,
    keys: &mut BTreeSet<Vec<u8>>,
    written: &mut Written,
) -> Result<Outcome> {
    let at = row_key(td.oid, rowid);
    let row = rowstore::get_row(ex, td, rowid)?;
    let entries = match &row {
        Some(row) => index_unfinished::row_entries(ex, idx, rowid, row)?,
        None => Vec::new(),
    };
    let claims_compared = idx.unique && !idx.deferrable && idx.is_compared();
    if (claims_compared && written.compared_claim)
        || keys.iter().chain(entries.iter().map(|e| &e.key)).any(|key| written.keys.contains(key))
    {
        return Ok(Outcome::Deferred);
    }
    let mut outcome = Outcome::Right;
    for key in keys.iter().filter(|key| entries.iter().all(|e| e.key != **key)) {
        if stored(ex, idx, rowid, key)?.is_some() {
            ex.txn().write_if_unchanged(key, None, &[&at, key])?;
            written.keys.insert(key.clone());
            outcome = Outcome::Corrected;
        }
    }
    for e in entries {
        if stored(ex, idx, rowid, &e.key)?.is_some_and(|value| index_key::same_entry(idx, &value, &e.value)) {
            keys.insert(e.key);
            continue;
        }
        if let Some(values) = &e.unique {
            match index_unfinished::holder(ex, td, idx, &e.key, Some(rowid))? {
                Holder::Nobody => {}
                Holder::Row(_) => {
                    // The row itself may have given the key up since the snapshot.
                    if has_now(ex, td, idx, rowid, &e)? {
                        return Err(index_maint::taken_key(ex, td, idx, values)?);
                    }
                }
                Holder::Unsettled(key) => return Ok(Outcome::Unsettled(key)),
            }
        } else if let (Some(row), true, false) = (&row, idx.is_compared(), idx.deferrable) {
            // Waiting here would hold this batch's row locks, which the writer of the other row may need.
            if let Some(key) = index_unfinished::compared_undecided(ex, td, idx, rowid, row, &e.value)? {
                return Ok(Outcome::Unsettled(key));
            }
        }
        ex.txn().write_if_unchanged(&e.key, Some(&e.value), &[&at])?;
        written.keys.insert(e.key.clone());
        written.compared_claim |= claims_compared;
        keys.insert(e.key);
        outcome = Outcome::Corrected;
    }
    Ok(outcome)
}

/// The value under `key` in the snapshot if it is an entry of row `rowid`.
fn stored(ex: &mut Executor, idx: &IndexDesc, rowid: u64, key: &[u8]) -> Result<Option<Vec<u8>>> {
    let Some(value) = ex.txn().get(key)? else { return Ok(None) };
    Ok((owner(idx, key, &value)? == Some(rowid)).then_some(value))
}

/// Whether the latest version of row `rowid` still has the entry `e`.
fn has_now(ex: &mut Executor, td: &TableDesc, idx: &IndexDesc, rowid: u64, e: &Entry) -> Result<bool> {
    let at = row_key(td.oid, rowid);
    let latest = ex.txn().latest_scan_vec(Bound::Included(&at[..]), Bound::Included(&at[..]), 1)?.pop();
    let Some((_, stored)) = latest else { return Ok(false) };
    let row = rowstore::decode_row(td, &stored, None)?;
    Ok(index_unfinished::row_entries(ex, idx, rowid, &row)?.iter().any(|now| now.key == e.key))
}

/// An index with an exclusion constraint cannot be built beside writers.
pub(crate) fn exclusion_not_supported() -> PgError {
    PgError::new(
        pgarbor_common::SqlState::FEATURE_NOT_SUPPORTED,
        "concurrent index creation for exclusion constraints is not supported",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn retry_backoff_is_bounded_and_resets() {
        let mut b = RetryBackoff::new();
        let seq: Vec<u128> = (0..10).map(|_| b.next_delay().as_millis()).collect();
        assert_eq!(seq, vec![1, 2, 4, 8, 16, 32, 50, 50, 50, 50]);
        b.reset();
        assert_eq!(b.next_delay(), RETRY_BACKOFF_INITIAL);
    }

    #[test]
    fn retry_backoff_sleep_checks_interrupts() {
        let mut b = RetryBackoff::new();
        let calls = Cell::new(0usize);
        let err = b
            .sleep_interruptible(|| {
                calls.set(calls.get() + 1);
                Err(PgError::new(pgarbor_common::SqlState::QUERY_CANCELED, "canceled"))
            })
            .expect_err("should propagate cancel");
        assert_eq!(err.sqlstate, pgarbor_common::SqlState::QUERY_CANCELED);
        assert_eq!(calls.get(), 1);
    }
}
