//! Index maintenance and uniqueness enforcement (lease EXE-04, sonnet, north-star).
//! The rules below are those of btree indexes; every other access method is kept by `index_method`.
//! Entry layout: see `index_key`. PG references: `access/nbtree/nbtinsert.c` (`_bt_check_unique`),
//! `executor/execIndexing.c` (`ExecInsertIndexTuples`, `check_exclusion_or_unique_constraint`),
//! `access/index/genam.c` (`BuildIndexValueDescription`).
//!
//! ## Rules
//! * Indexes are maintained for every `IndexDesc` of the table (`td.indexes`, PRIMARY KEY first).
//! * **Unique check** of entry `e` with `e.probe = Some(p)`: `ExecTxn::lock_and_read_latest(p,
//!   ForUpdate, Block)` (waits for a concurrent inserter/deleter of the same key, then reports the
//!   latest committed value merged with own writes). `Locked{value: Some(_)}` = a live conflicting
//!   row -> 23505 via `error::unique_violation(schema, table, idx.violation_name(),
//!   key_description(idx key labels, key types, e.values))`. `Locked{value: None}` = free; write the
//!   entry (`put`; the key is already locked). `NotAvailable` cannot happen with `Block`.
//!   NEVER decide uniqueness from `kv.get` alone (module `txn` docs, item 2).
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
//! The caller (`dml_conflict`) then either skips the row (DO NOTHING) or updates the existing row.
//!
//! ## Building (`build_index`, FollowUp::BuildIndex)
//! Scan the whole table (`HeapCursor`), compute entries, and write them. For a unique index detect
//! duplicates among the rows themselves (hash set of probes; NOT through the transaction lock path,
//! the table is being scanned under the DDL's AccessExclusive lock) and fail with
//! `error::unique_build_violation(schema, table, index_name, key_description)` (`Key (a)=(1) is
//! duplicated.`); the first duplicate in rowid order is reported. Entries are `put_fresh`-style bulk
//! writes (use plain `put` when the index already has entries, e.g. REINDEX).
use std::collections::HashMap;
use std::ops::Bound;

use pgarbor_catalog::model::IndexMethod;
use pgarbor_common::kv::prefix_upper_bound;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_core::locks::LockMode;
use pgarbor_core::WaitPolicy;
use pgarbor_types::{Datum, TypeId};

use crate::analyze::sizes::{self, BuiltIndex};
use crate::error;
use crate::index_key::{self, EntryKey};
use crate::index_method::{self, compared};
use crate::rowstore::{self, HeapCursor, RowLock};
use crate::runtime::Executor;
use crate::tabledesc::{table_desc, IdxKeyDesc, IndexDesc, TableDesc};
use crate::txn::{kv_scan_vec, LatestRead};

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
fn put_entry(ex: &mut Executor, td: &TableDesc, idx: &IndexDesc, e: &EntryKey, rowid: u64, fresh_row: bool) -> Result<bool> {
    let value = &e.value;
    match &e.probe {
        Some(probe) if idx.deferrable => {
            let owned = match ex.txn().lock_and_read_latest(probe, LockMode::ForUpdate, WaitPolicy::SkipLocked)? {
                LatestRead::Locked { value, .. } => value.is_some(),
                LatestRead::NotAvailable => true,
            };
            let key = if owned { index_key::with_rowid(probe, rowid) } else { e.key.clone() };
            ex.txn().put(&key, value)?;
            Ok(owned)
        }
        Some(probe) => {
            let latest = ex.txn().lock_and_read_latest(probe, LockMode::ForUpdate, WaitPolicy::Block)?;
            match latest {
                LatestRead::Locked { value: Some(_), .. } => {
                    let desc = key_desc(ex, idx, &e.values)?;
                    Err(error::unique_violation(&td.schema, &td.name, idx.violation_name(), &desc))
                }
                LatestRead::Locked { value: None, .. } => ex.txn().put(&e.key, value).map(|()| false),
                LatestRead::NotAvailable => Err(PgError::internal(format!(
                    "unique probe lock on index \"{}\" not available under a blocking wait",
                    idx.name
                ))),
            }
        }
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

/// The key `e` of row `rowid` is stored under: in a deferrable unique index the row may not be the
/// owner of its key.
fn stored_key(ex: &mut Executor, idx: &IndexDesc, e: EntryKey, rowid: u64) -> Result<Vec<u8>> {
    match &e.probe {
        Some(probe) if idx.deferrable => {
            let suffixed = index_key::with_rowid(probe, rowid);
            Ok(if ex.txn().get(&suffixed)?.is_some() { suffixed } else { e.key })
        }
        _ => Ok(e.key),
    }
}

/// Fire an `AfterEvent::UniqueRecheck`: row `rowid` of `table`, if it still has a suffixed entry in
/// unique index `index`, must be the only one with its key (module docs, "Deferrable unique indexes").
pub fn fire_unique_recheck(ex: &mut Executor, table: Oid, index: Oid, rowid: u64) -> Result<()> {
    let td = table_desc(&*ex.cx, table)?;
    let idx = td.index(index).ok_or_else(|| PgError::internal(format!("cache lookup failed for index {index}")))?;
    let Some(row) = rowstore::get_row(ex, &td, rowid)? else { return Ok(()) };
    if !idx.exclusion.is_empty() {
        return crate::exclusion::check(ex, &td, idx, rowid, &row);
    }
    if idx.is_compared() {
        return compared::check_unique(ex, &td, idx, rowid, &row);
    }
    let Some(e) = index_key::make_entry(ex, idx, rowid, &row)? else { return Ok(()) };
    let Some(probe) = &e.probe else { return Ok(()) };
    let own = index_key::with_rowid(probe, rowid);
    if ex.txn().get(&own)?.is_none() {
        // Deleted, updated to another key, or already the owner.
        return Ok(());
    }
    // Waits for a transaction that is storing the same key.
    let owned = match ex.txn().lock_and_read_latest(probe, LockMode::ForUpdate, WaitPolicy::Block)? {
        LatestRead::Locked { value, .. } => value.is_some(),
        LatestRead::NotAvailable => {
            return Err(PgError::internal(format!(
                "unique probe lock on index \"{}\" not available under a blocking wait",
                idx.name
            )));
        }
    };
    let upper = prefix_upper_bound(probe);
    let upper = upper.as_deref().map_or(Bound::Unbounded, Bound::Excluded);
    // `own` is there, so a second entry is another row's.
    if owned || kv_scan_vec(&*ex.txn(), Bound::Included(probe.as_slice()), upper, 2)?.len() > 1 {
        let desc = key_desc(ex, idx, &e.values)?;
        return Err(error::unique_violation(&td.schema, &td.name, idx.violation_name(), &desc));
    }
    ex.txn().delete(&own)?;
    ex.txn().put(&e.key, &e.value)
}

/// Insert the entries of a NEW heap row `rowid` into every index of `td` (module docs). On a unique
/// violation returns 23505 and leaves already-written entries of this row in place (the statement
/// aborts and the transaction layer discards them). Returns the indexes that need a recheck of the row.
pub fn insert_entries(ex: &mut Executor, td: &TableDesc, rowid: u64, row: &[Datum]) -> Result<Vec<Oid>> {
    let mut rechecks = Vec::new();
    for idx in &td.indexes {
        if index_method::handles(idx) {
            index_method::insert(ex, idx, rowid, row)?;
        } else if let Some(e) = index_key::make_entry(ex, idx, rowid, row)? {
            if put_entry(ex, td, idx, &e, rowid, true)? {
                rechecks.push(idx.oid);
            }
        }
        check_exclusion(ex, td, idx, rowid, row, &mut rechecks)?;
    }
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
        if index_method::handles(idx) {
            index_method::delete(ex, idx, rowid, old_row)?;
        } else if let Some(e) = index_key::make_entry(ex, idx, rowid, old_row)? {
            let key = stored_key(ex, idx, e, rowid)?;
            ex.txn().delete_without_existence_read(&key)?;
        }
    }
    Ok(())
}

/// Whether an UPDATE assigning `cols` can change the entries of `idx`. Conservative: expression
/// keys and partial-index predicates are always treated as touched.
fn index_touched(idx: &IndexDesc, cols: &[i16]) -> bool {
    if idx.predicate.is_some() {
        return true;
    }
    // Entries of the other access methods do not hold the INCLUDE columns.
    let stored: &[IdxKeyDesc] = if index_method::handles(idx) { &[] } else { &idx.include };
    idx.keys.iter().chain(stored).any(|k| match k.column {
        Some(attnum) => cols.contains(&attnum),
        None => true,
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
        if let Some(cols) = modified_cols {
            if !index_touched(idx, cols) {
                continue;
            }
        }
        if idx.is_compared() && compared::unchanged(ex, idx, old_row, new_row)? {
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
                    ex.txn().put(&key, &value)?;
                }
                continue;
            }
        }
        // Delete the old entry first so the unique check does not see the row's own key.
        if let Some(o) = old_e {
            let key = stored_key(ex, idx, o, rowid)?;
            ex.txn().delete(&key)?;
        }
        if let Some(n) = new_e {
            if put_entry(ex, td, idx, &n, rowid, false)? {
                rechecks.push(idx.oid);
            }
        }
        check_exclusion(ex, td, idx, rowid, new_row, &mut rechecks)?;
    }
    Ok(rechecks)
}

/// Find a live row conflicting with `row` on a unique index (module docs, "ON CONFLICT probing").
pub fn find_conflict(ex: &mut Executor, td: &TableDesc, row: &[Datum], arbiters: Option<&[Oid]>) -> Result<Option<ConflictRow>> {
    for idx in td.indexes.iter().filter(|i| i.unique || !i.exclusion.is_empty()) {
        if let Some(list) = arbiters {
            if !list.contains(&idx.oid) {
                continue;
            }
        }
        if idx.deferrable {
            return Err(PgError::new(
                SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                "ON CONFLICT does not support deferrable unique constraints/exclusion constraints as arbiters",
            )
            .with_table(&td.schema, &td.name)
            .with_constraint(&idx.name));
        }
        if !idx.exclusion.is_empty() {
            if let Some(c) = crate::exclusion::find(ex, td, idx, None, row)? {
                return Ok(Some(ConflictRow { index: idx.oid, rowid: c.rowid, row: c.row, changed: false }));
            }
            continue;
        }
        if idx.is_compared() {
            match compared::find_equal(ex, idx, None, row)? {
                Some((entry, _)) => return conflicting_row(ex, td, idx, entry.rowid).map(Some),
                None => continue,
            }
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
        let latest = ex.txn().lock_and_read_latest(&probe, LockMode::ForUpdate, WaitPolicy::Block)?;
        let value = match latest {
            LatestRead::Locked { value: Some(v), .. } => v,
            LatestRead::Locked { value: None, .. } => continue,
            LatestRead::NotAvailable => {
                return Err(PgError::internal(format!(
                    "unique probe lock on index \"{}\" not available under a blocking wait",
                    idx.name
                )));
            }
        };
        let rowid = index_key::rowid_of_entry_value(&value)?;
        return conflicting_row(ex, td, idx, rowid).map(Some);
    }
    Ok(None)
}

/// Lock the row a unique index led to and describe it.
fn conflicting_row(ex: &mut Executor, td: &TableDesc, idx: &IndexDesc, rowid: u64) -> Result<ConflictRow> {
    let (row, changed) = match rowstore::lock_row(ex, td, rowid, LockMode::ForUpdate, WaitPolicy::Block)? {
        RowLock::Current(row) => (row, false),
        RowLock::Changed(row) => (row, true),
        RowLock::Gone => {
            return Err(PgError::corruption(format!("index \"{}\" has a live entry for missing row {rowid}", idx.name)));
        }
        RowLock::NotAvailable => {
            return Err(PgError::internal(format!("row lock for rowid {rowid} not available under a blocking wait")));
        }
    };
    Ok(ConflictRow { index: idx.oid, rowid, row, changed })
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
        None => Ok(None),
    }
}

/// Populate a NEW index from the table's rows (module docs, "Building") and return its size. As in PG `index_build`, the functions of an expression index run as the table's
/// owner, under `pg_catalog, pg_temp`, in a security-restricted operation.
pub(crate) fn build_index(ex: &mut Executor, td: &TableDesc, idx: &IndexDesc) -> Result<BuiltIndex> {
    let env = &ex.cx.se.env;
    let owner = env.snapshot().relation(td.oid).map_or_else(|| env.current_user(), |r| r.owner);
    let rt = &mut *ex.rt;
    let cx = &mut *ex.cx;
    crate::ctas::with_restricted_search_path(cx, owner, true, |cx| {
        let mut ex = Executor::new(rt, cx);
        let (entries, key_size) = build_index_in(&mut ex, td, idx)?;
        Ok(BuiltIndex { index: idx.oid, method: idx.method, entries, key_size })
    })
}

/// The index build itself, already running as the owner (see [`build_index`]).
fn build_index_in(ex: &mut Executor, td: &TableDesc, idx: &IndexDesc) -> Result<(u64, usize)> {
    if !idx.exclusion.is_empty() {
        crate::exclusion::check_all(ex, td, idx)?;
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
    // Entries of this index already present (REINDEX) need plain puts; a fresh index can use
    // put_fresh because the duplicate check below guarantees every key is written once.
    let existing = kv_scan_vec(&*ex.txn(), Bound::Included(&prefix[..]), upper_bound, 1)?;
    let fresh = existing.is_empty();

    let mut cursor = HeapCursor::new(td.oid);
    // The row that first had each unique key: PostgreSQL's error shows its values, which under a
    // nondeterministic collation can differ from those of the later row.
    let mut seen: HashMap<Vec<u8>, u64> = HashMap::new();
    let mut written: u64 = 0;
    let mut ticks: u32 = 0;
    let mut width = sizes::KeyWidth::default();
    while let Some((rowid, row)) = cursor.next(ex, td, None)? {
        ex.tick(&mut ticks)?;
        let e = match index_key::make_entry(ex, idx, rowid, &row)? {
            Some(e) => e,
            None => continue,
        };
        if !width.full() {
            let includes = idx.include.iter().map(|k| k.column.and_then(|a| row.get(usize::try_from(a - 1).ok()?)));
            width.add(ex, idx, e.values.iter().chain(includes.map(|v| v.unwrap_or(&Datum::Null))))?;
        }
        if let Some(probe) = &e.probe {
            if let Some(first) = seen.insert(probe.clone(), rowid) {
                let first_row = crate::rowstore::get_row(ex, td, first)?;
                let first_entry = match &first_row {
                    Some(row) => index_key::make_entry(ex, idx, first, row)?,
                    None => None,
                };
                let desc = key_desc(ex, idx, &first_entry.as_ref().unwrap_or(&e).values)?;
                return Err(error::unique_build_violation(&td.schema, &td.name, &idx.name, &desc));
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
    use pgarbor_catalog::model::RelKind;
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
            }],
            indexes: vec![IndexDesc {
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
                method: pgarbor_catalog::model::IndexMethod::Btree,
                exclusion: Vec::new(),
                rules: vec![pgarbor_catalog::index_am::KeyRule::Ordered],
                support: vec![None],
                options: Vec::new(),
            }],
            checks: Vec::new(),
            virtual_not_null: Vec::new(),
            stored_generated: Vec::new(),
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
            let found = find_conflict(ex, &td, &[Datum::Int4(9)], None)?;
            let found = found.ok_or_else(|| PgError::internal("expected a conflicting row"))?;
            assert_eq!(found.rowid, rowid);
            assert_eq!(found.row, vec![Datum::Int4(9)]);
            assert!(find_conflict(ex, &td, &[Datum::Int4(10)], None)?.is_none());
            Ok(())
        })
    }
}
