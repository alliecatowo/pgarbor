//! Foreign-key locking, referenced-row lookup, and referential actions (split from `fk.rs`).
use std::rc::Rc;

use pgarbor_catalog::model::{FkAction, IndexMethod, RelKind, StoredExpr, TriggerEvent};
use pgarbor_catalog::publication_dml::{check_replica_identity, RowChange};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_core::locks::LockMode;
use pgarbor_core::WaitPolicy;
use pgarbor_types::cast::{find_cast, CastContext};
use pgarbor_types::keycodec;
use pgarbor_types::{Datum, TypeId};

use super::fk_check::{
    cast_all, check_period_gone, declaring_table, index_order, key_matches, operand_cast, referenced_types,
    referencing_probe, reorder, row_references, share_row, still_referenced_error,
};
use super::{as_owner, col_type, col_types, missing_col, set_col};
use crate::dml_delete::apply_delete;
use crate::dml_inherit::{update_or_move, MemberUpdateCols};
use crate::error::row_lock_not_available;
use crate::eval::eval;
use crate::fk_probe::Probe;
use crate::index_key::{entry_rowid, index_prefix};
use crate::index_maint;
use crate::rowstore::{self, HeapCursor, RowLock};
use crate::runtime::Executor;
use crate::tabledesc::{
    bind_column_default_text, columns_to_input_refs, leaf_partitions, move_referenced_side, table_desc, FkDesc, IndexDesc, TableDesc,
};

/// The table lock of a check's query, once for each statement: ROW SHARE for `SELECT ... FOR KEY SHARE`, ROW
/// EXCLUSIVE for an action that writes. What holders of conflicting locks committed counts from here on, so a
/// caller describes the table only after this.
pub(crate) fn lock_checked_table(ex: &mut Executor, relid: Oid, mode: LockMode) -> Result<()> {
    lock_checked_table_with_indexes(ex, relid, mode, mode)
}

pub(super) fn lock_checked_table_with_indexes(
    ex: &mut Executor,
    relid: Oid,
    table_mode: LockMode,
    index_mode: LockMode,
) -> Result<()> {
    if ex.rt.checked_tables.contains(&(relid, table_mode)) && table_mode == index_mode {
        return Ok(());
    }
    // The check reads the latest rows, so waiting makes nothing stale.
    ex.txn().lock_more(relid, table_mode)?;
    let env = ex.cx.se.env.clone();
    for index in env.snapshot().indexes_of(relid) {
        ex.txn().lock_more(index.oid, index_mode)?;
    }
    crate::utility::follow_definitions(ex.cx)?;
    if table_mode == index_mode {
        ex.rt.checked_tables.push((relid, table_mode));
    }
    Ok(())
}

/// The partitions of the referenced table that can have `key`, the values of the leading columns of the
/// referenced key, each locked and then described, with `fk` as it applies to it.
pub(super) fn referenced_partitions(ex: &mut Executor, fk: &FkDesc, key: &[Datum]) -> Result<Vec<(Rc<TableDesc>, FkDesc)>> {
    let cols = fk.ref_cols.get(..key.len()).ok_or_else(|| PgError::internal("foreign key without columns"))?;
    let held = crate::partition::lock_for_key(ex, fk.ref_table, cols, key, LockMode::RowShare)?;
    let mut sides = Vec::new();
    for leaf in leaf_partitions(ex.cx.se.env.snapshot(), fk.ref_table)? {
        if held.contains(&leaf) {
            let mut on_leaf = fk.clone();
            move_referenced_side(ex.cx.se.env.snapshot(), &mut on_leaf, leaf)?;
            sides.push((table_desc(&*ex.cx, leaf)?, on_leaf));
        }
    }
    Ok(sides)
}

/// Find and lock the row of `ref_td` holding the referenced key `probe_ref`.
pub(super) fn referenced_row_exists(
    ex: &mut Executor,
    ref_td: &TableDesc,
    fk: &FkDesc,
    ref_types: &[TypeId],
    probe_ref: &[Datum],
    partitioned: bool,
    per_row: bool,
) -> Result<bool> {
    let idx = ref_td.index(fk.ref_index).ok_or_else(|| {
        PgError::internal(format!("unique index {} of relation {} does not exist", fk.ref_index, ref_td.oid))
    })?;
    if per_row {
        lock_checked_table(ex, ref_td.oid, LockMode::RowShare)?;
    } else {
        lock_checked_table_with_indexes(ex, ref_td.oid, LockMode::RowShare, LockMode::AccessShare)?;
    }
    let pos = index_order(idx, &fk.ref_cols)?;
    let probe = reorder(probe_ref, &pos)?;
    // Under READ COMMITTED PG's check takes a new snapshot, so a parent committed during the
    // statement counts. A transaction snapshot stays as it is.
    // It does so too for a partitioned referenced table, whatever the isolation level
    // (`RI_FKey_check` passes `detectNewRows`), to find the partitions' latest keys.
    let renews = ex.txn().isolation().uses_statement_snapshot();
    let found = if renews || partitioned {
        with_latest_read(ex, |ex| index_maint::lookup_unique(ex, idx, &probe))?
    } else {
        index_maint::lookup_unique(ex, idx, &probe)?
    };
    // PG looks the key up in the partition it routes to alone.
    if found.is_some() || !partitioned {
        crate::stat_counts::index_probe(ex, idx.oid, found.is_some());
    }
    // A row the transaction snapshot shows is locked like any other, so that a concurrent delete of
    // it waits, and one that committed since the snapshot is a serialization failure.
    let found = match partitioned && !renews {
        true => match index_maint::lookup_unique(ex, idx, &probe)? {
            None => found,
            visible => return lock_referenced(ex, ref_td, fk, ref_types, probe_ref, visible),
        },
        false => found,
    };
    if partitioned && !renews {
        let Some(rowid) = found else { return Ok(false) };
        let Some(img) = share_row(ex, ref_td, rowid, true)? else { return Ok(false) };
        return key_matches(&ex.cx.se.env, ref_td, &img, &fk.ref_cols, ref_types, probe_ref);
    }
    lock_referenced(ex, ref_td, fk, ref_types, probe_ref, found)
}

/// `SELECT ... FOR KEY SHARE` of the referenced row found, and whether it still has the key.
fn lock_referenced(
    ex: &mut Executor,
    ref_td: &TableDesc,
    fk: &FkDesc,
    ref_types: &[TypeId],
    probe_ref: &[Datum],
    found: Option<u64>,
) -> Result<bool> {
    Ok(match found {
        None => false,
        Some(rowid) => match rowstore::lock_row_for_select(ex, ref_td, rowid, LockMode::ForKeyShare, WaitPolicy::Block)
            .map_err(|e| rowstore::wait_context(ex, e, ref_td, rowid, "locking"))?
        {
            RowLock::Gone => {
                rowstore::check_not_moved(ex, ref_td.oid, rowid)?;
                false
            }
            RowLock::NotAvailable => return Err(row_lock_not_available(&ref_td.name)),
            RowLock::Current(img) | RowLock::Changed(img) => {
                // PG runs `SELECT ... FOR KEY SHARE` for every row it checks.
                ex.txn().next_command()?;
                rowstore::mark_locked(ex, ref_td.oid, rowid, LockMode::ForKeyShare)?;
                key_matches(&ex.cx.se.env, ref_td, &img, &fk.ref_cols, ref_types, probe_ref)?
            }
        },
    })
}

/// NO ACTION check for a vanished referenced key (module docs).
pub(super) fn check_parent_gone(ex: &mut Executor, fk_td: &TableDesc, fk: &FkDesc, old_key: &[Datum]) -> Result<()> {
    if fk.period {
        return check_period_gone(ex, fk_td, fk, old_key);
    }
    // PG looks for the key and then for rows that refer to it with two `SELECT ... FOR KEY SHARE`.
    ex.txn().next_command()?;
    let ref_td = table_desc(&*ex.cx, fk.ref_table)?;
    let ref_types = col_types(&ref_td, &fk.ref_cols)?;
    // A partitioned referenced table (the target of a cross-partition UPDATE) stores its keys in
    // its leaves' partitions of the index.
    let mut sides = Vec::new();
    if ref_td.kind == RelKind::PartitionedTable {
        sides = referenced_partitions(ex, fk, old_key)?;
    } else {
        sides.push((ref_td, fk.clone()));
    }
    for (side_td, side) in &sides {
        let idx = side_td.index(side.ref_index).ok_or_else(|| {
            PgError::internal(format!("unique index {} of relation {} does not exist", side.ref_index, side_td.oid))
        })?;
        let probe = reorder(old_key, &index_order(idx, &side.ref_cols)?)?;
        lock_checked_table(ex, side_td.oid, LockMode::RowShare)?;
        let found = with_latest_read(ex, |ex| index_maint::lookup_unique(ex, idx, &probe))?.is_some();
        crate::stat_counts::index_probe(ex, idx.oid, found);
        if found {
            return Ok(());
        }
    }
    ex.txn().next_command()?;
    let fk_types = col_types(fk_td, &fk.cols)?;
    let Some(probe) = referencing_probe(ex, fk, old_key, &ref_types, &fk_types)? else { return Ok(()) };
    if find_referencing(ex, fk_td, fk, &probe, 1, LockMode::RowShare)?.is_empty() {
        return Ok(());
    }
    Err(still_referenced_error(ex, fk, old_key, &ref_types)?)
}

// ---------------------------------------------------------------------------------------------
// Referencing-row discovery
// ---------------------------------------------------------------------------------------------

/// An index of the FK table whose leading plain key columns are exactly `attnums` (partial indexes
/// are excluded: they do not contain every referencing row).
fn index_leads_with(idx: &IndexDesc, attnums: &[i16]) -> bool {
    idx.method == IndexMethod::Btree
        && !idx.is_compared()
        && idx.predicate.is_none()
        && idx.keys.len() >= attnums.len()
        && idx.key_cols.len() >= attnums.len()
        && idx.keys.iter().zip(attnums.iter()).all(|(k, a)| k.column == Some(*a) && k.expr.is_none())
}

/// Heap rowids of the index entries whose leading `n` key values equal `key`.
fn referencing_rowids(ex: &mut Executor, idx: &IndexDesc, n: usize, key: &[Datum]) -> Result<Vec<u64>> {
    let cols = idx
        .key_cols
        .get(..n)
        .ok_or_else(|| PgError::internal("index key description is shorter than the foreign key"))?;
    idx.check_usable()?;
    let mut prefix = index_prefix(idx.oid).to_vec();
    let enc = keycodec::encode_key_vec(&ex.cx.se.env, cols, key)?;
    prefix.extend_from_slice(&enc);
    let mut rowids = Vec::new();
    for item in ex.txn().scan_prefix(&prefix)? {
        let (k, v) = item?;
        rowids.push(entry_rowid(&k, &v)?);
    }
    Ok(rowids)
}

/// Run an RI query over the latest committed rows. PG runs them with a fresh snapshot even in a
/// REPEATABLE READ transaction (`ri_triggers.c`, `detectNewRows`): a referential action then fails
/// with 40001 when it locks a row the transaction snapshot lacks. `query` must not lock or write.
pub(super) fn with_latest_read<T>(ex: &mut Executor, query: impl FnOnce(&mut Executor) -> Result<T>) -> Result<T> {
    let prior = ex.txn().begin_latest_read()?;
    let out = query(ex);
    if let Some(prior) = prior {
        ex.txn().end_latest_read(prior);
    }
    out
}

/// Rowids of the referencing rows whose FK columns equal `fk_key` (FK-column types), at most `limit`.
/// `mode` is the table lock of the query that looks for them.
pub(super) fn find_referencing(
    ex: &mut Executor,
    fk_td: &TableDesc,
    fk: &FkDesc,
    probe: &Probe,
    limit: usize,
    mode: LockMode,
) -> Result<Vec<u64>> {
    lock_checked_table(ex, fk_td.oid, mode)?;
    // The scan runs as the owner of the declaring table too, so a cast the probe calls does (see `referencing_key`).
    let declared = declaring_table(ex, fk)?;
    as_owner(ex, declared, |ex| with_latest_read(ex, |ex| scan_referencing(ex, fk_td, fk, probe, limit)))
}

fn scan_referencing(ex: &mut Executor, fk_td: &TableDesc, fk: &FkDesc, probe: &Probe, limit: usize) -> Result<Vec<u64>> {
    let mut found: Vec<u64> = Vec::new();
    // A cast on the column keeps its index from being used.
    if let Some(idx) = fk_td.indexes.iter().find(|i| probe.cast_to.is_none() && index_leads_with(i, &fk.cols)) {
        let rowids = referencing_rowids(ex, idx, fk.cols.len(), &probe.key)?;
        let counter = crate::stat_counts::reads(ex, idx.oid);
        crate::stat_counts::add(&counter, |c| &c.scans);
        for rowid in rowids {
            if found.len() >= limit {
                break;
            }
            crate::stat_counts::add(&counter, |c| &c.returned);
            if let Some(row) = rowstore::get_row(ex, fk_td, rowid)? {
                crate::stat_counts::add(&counter, |c| &c.fetched);
                if row_references(ex, fk_td, fk, &row, probe)? {
                    found.push(rowid);
                }
            }
        }
    } else {
        let mut cursor = HeapCursor::new(fk_td.oid);
        let counter = crate::stat_counts::reads(ex, fk_td.oid);
        crate::stat_counts::add(&counter, |c| &c.scans);
        while found.len() < limit {
            let Some((rowid, row)) = cursor.next(ex, fk_td, None)? else {
                break;
            };
            crate::stat_counts::add(&counter, |c| &c.returned);
            if row_references(ex, fk_td, fk, &row, probe)? {
                found.push(rowid);
            }
        }
    }
    Ok(found)
}

/// Lock a referencing row and return its current image if it still references `fk_key`.
fn lock_matching(
    ex: &mut Executor,
    fk_td: &TableDesc,
    fk: &FkDesc,
    rowid: u64,
    mode: LockMode,
    probe: &Probe,
) -> Result<Option<Vec<Datum>>> {
    let img = match rowstore::lock_row(ex, fk_td, rowid, mode, WaitPolicy::Block)? {
        RowLock::Gone => return rowstore::check_not_moved(ex, fk_td.oid, rowid).map(|()| None),
        RowLock::NotAvailable => return Err(row_lock_not_available(&fk_td.name)),
        // The scan has matched this version: a cast function is not run for it again.
        RowLock::Current(img) if probe.cast_to.is_some() => return Ok(Some(img)),
        RowLock::Current(img) | RowLock::Changed(img) => img,
    };
    if row_references(ex, fk_td, fk, &img, probe)? {
        Ok(Some(img))
    } else {
        Ok(None)
    }
}

// ---------------------------------------------------------------------------------------------
// Parent side
// ---------------------------------------------------------------------------------------------

/// SET DEFAULT's value for column `attnum` of the partition or table `fk_td`. It is the default of the
/// same-named column of `declared`, which PG's action statement targets: a partition's own default
/// does not apply (NULL when there is none).
fn column_default(ex: &mut Executor, declared: &TableDesc, fk_td: &TableDesc, attnum: i16) -> Result<Datum> {
    let missing = || PgError::internal("referential action column is missing from the table");
    let name = &fk_td.cols.iter().find(|c| c.attnum == attnum).ok_or_else(missing)?.name;
    let attnum = declared.cols.iter().find(|c| c.name == *name).ok_or_else(missing)?.attnum;
    let default: Option<(StoredExpr, String)> = ex
        .cx
        .se
        .env
        .snapshot()
        .relation(declared.oid)
        .and_then(|rel| rel.columns.iter().find(|c| c.attnum == attnum))
        .and_then(|c| c.default.as_ref().map(|d| (d.expr.clone(), c.name.clone())));
    let Some((stored, name)) = default else {
        return Ok(Datum::Null);
    };
    // Bound as an INSERT binds it: assignment-coerced to the column (or domain) type.
    let bound = bind_column_default_text(&ex.cx.se, &stored, declared.oid, &name, col_type(declared, attnum)?)?;
    let expr = columns_to_input_refs(bound)?;
    eval(ex, &expr, &[])
}

/// CASCADE / SET NULL / SET DEFAULT over every referencing row (module docs). PostgreSQL runs the
/// change as a statement of its own on the table that declares the key, as that table's owner
/// (`ri_PerformCheck`): an update through a partitioned table can move a row to another partition.
pub(super) fn change_referencing(
    ex: &mut Executor,
    fk_td: &TableDesc,
    fk: &FkDesc,
    action: FkAction,
    old_key: &[Datum],
    new_key: Option<&[Datum]>,
) -> Result<()> {
    let declared = ex.cx.se.env.snapshot().constraint(fk.oid).map(|c| c.table);
    let declared = table_desc(&*ex.cx, declared.ok_or_else(|| PgError::internal("foreign key constraint is missing"))?)?;
    let snapshot = ex.cx.se.env.snapshot();
    // Its BEFORE triggers may write the rows it is about to change.
    let has_triggers = snapshot
        .triggers_of(fk_td.oid)
        .any(|t| t.row && t.timing == pgarbor_catalog::model::TriggerTiming::Before);
    let view = if has_triggers { ex.cx.txn.open_read_view() } else { None };
    let caller_view = std::mem::replace(&mut ex.cx.stmt.view, view);
    let out = as_owner(ex, declared.oid, |ex| change_referencing_rows(ex, &declared, fk_td, fk, action, old_key, new_key));
    ex.cx.stmt.view = caller_view;
    out
}

fn change_referencing_rows(
    ex: &mut Executor,
    declared: &TableDesc,
    fk_td: &TableDesc,
    fk: &FkDesc,
    action: FkAction,
    old_key: &[Datum],
    new_key: Option<&[Datum]>,
) -> Result<()> {
    let fk_types = col_types(fk_td, &fk.cols)?;
    let ref_types = referenced_types(ex, fk)?;
    let Some(probe) = referencing_probe(ex, fk, old_key, &ref_types, &fk_types)? else { return Ok(()) };
    let new_fk_vals: Option<Vec<Datum>> = match new_key {
        Some(nk) => {
            // ON UPDATE CASCADE assigns the new key: PG's UPDATE is refused when it is planned.
            if action == FkAction::Cascade
                && let Some(err) = unassignable_key(ex, declared, fk_td, fk, &ref_types, &fk_types)? {
                    return Err(err);
                }
            Some(cast_all(ex, nk, &ref_types, &fk_types)?)
        }
        None => None,
    };
    let set_cols: Vec<i16> = if new_key.is_none() && !fk.delete_set_columns.is_empty() {
        fk.delete_set_columns.clone()
    } else {
        fk.cols.clone()
    };
    // The action is a DELETE or UPDATE of the referencing table, which a publication may refuse before it looks for
    // a row (PG `CheckValidResultRel`).
    let change = match (action, new_key) {
        (FkAction::Cascade, None) => RowChange::Delete,
        _ => RowChange::Update,
    };
    if let Err(e) = check_replica_identity(ex.cx.se.env.snapshot(), fk_td.oid, change) {
        return Err(e.with_context_line(referencing_action_sql(ex, declared, fk_td, fk, action, &set_cols, new_key.is_some())?));
    }
    let mode = if new_key.is_some() { LockMode::ForNoKeyUpdate } else { LockMode::ForUpdate };
    let act = RefAction { fk, action, probe: &probe, new_fk_vals: new_fk_vals.as_deref(), set_cols: &set_cols, mode };
    for rowid in find_referencing(ex, fk_td, fk, &probe, usize::MAX, LockMode::RowExclusive)? {
        if let Err(e) = change_referencing_row(ex, declared, fk_td, &act, rowid) {
            // PG runs these actions as SPI statements, so an error of the referencing row's constraints
            // or triggers is reported with the statement as its CONTEXT (`ri_triggers.c`).
            let sql = referencing_action_sql(ex, declared, fk_td, fk, action, &set_cols, act.new_fk_vals.is_some())?;
            return Err(e.with_context_line(sql));
        }
    }
    Ok(())
}

/// PG's error for an action statement that assigns a key to a column with no cast from its type.
fn unassignable_key(
    ex: &Executor,
    declared: &TableDesc,
    fk_td: &TableDesc,
    fk: &FkDesc,
    ref_types: &[TypeId],
    fk_types: &[TypeId],
) -> Result<Option<PgError>> {
    let env = &ex.cx.se.env;
    for ((a, from), to) in fk.cols.iter().zip(ref_types).zip(fk_types) {
        if find_cast(env, from.oid, to.oid, CastContext::Assignment)?.is_some() {
            continue;
        }
        let name = &fk_td.cols.iter().find(|c| c.attnum == *a).ok_or_else(|| missing_col(fk_td, *a))?.name;
        let type_name = |ty: &TypeId| pgarbor_types::names::format_type(env, ty.oid, -1);
        let sql = referencing_action_sql(ex, declared, fk_td, fk, FkAction::Cascade, &fk.cols, true)?;
        let query = sql.strip_prefix("SQL statement \"").and_then(|q| q.strip_suffix('"')).unwrap_or(&sql);
        let mut err = PgError::new(
            SqlState::DATATYPE_MISMATCH,
            format!("column \"{name}\" is of type {} but expression is of type {}", type_name(to)?, type_name(from)?),
        )
        .with_hint("You will need to rewrite or cast the expression.");
        err.internal_query = Some(query.to_string());
        err.internal_position = query.find('$').and_then(|at| u32::try_from(query[..at].chars().count() + 1).ok());
        return Ok(Some(err));
    }
    Ok(None)
}

struct RefAction<'a> {
    fk: &'a FkDesc,
    action: FkAction,
    probe: &'a Probe,
    new_fk_vals: Option<&'a [Datum]>,
    set_cols: &'a [i16],
    mode: LockMode,
}

/// Apply the action to one referencing row, unless it stopped referencing the old key.
fn change_referencing_row(
    ex: &mut Executor,
    declared: &TableDesc,
    fk_td: &TableDesc,
    act: &RefAction<'_>,
    rowid: u64,
) -> Result<()> {
    let RefAction { fk, action, probe, new_fk_vals, set_cols, mode } = *act;
    // Only the table's own BEFORE triggers, fired for an earlier row, can have written this one.
    // PostgreSQL notices while fetching the row for them and says "updated" for a DELETE as well.
    rowstore::check_not_self_modified(ex, fk_td.oid, rowid, "updated")?;
    let Some(img) = lock_matching(ex, fk_td, fk, rowid, mode, probe)? else { return Ok(()) };
    let mut row = img.clone();
    let changed = match (action, new_fk_vals) {
        (FkAction::Cascade, None) => {
            if apply_delete(ex, fk_td, rowid, &img, "deleted")? {
                let old = crate::partition::convert_row(fk_td, declared, &img);
                crate::triggers::record_change(ex.cx, declared, TriggerEvent::Delete, Some(&old), None);
            }
            return Ok(());
        }
        (FkAction::Cascade, Some(vals)) => {
            for (a, v) in fk.cols.iter().zip(vals.iter()) {
                set_col(&mut row, *a, v.clone())?;
            }
            fk.cols.as_slice()
        }
        (FkAction::SetNull | FkAction::SetDefault, _) => {
            for a in set_cols {
                let v = if action == FkAction::SetNull {
                    Datum::Null
                } else {
                    column_default(ex, declared, fk_td, *a)?
                };
                set_col(&mut row, *a, v)?;
            }
            set_cols
        }
        (FkAction::NoAction | FkAction::Restrict, _) => {
            return Err(PgError::internal("unexpected referential action in cascade"));
        }
    };
    let cols = MemberUpdateCols { modified: changed, computed: changed };
    if let Some((moved_to, stored)) = update_or_move(ex, declared, fk_td, rowid, &img, row, cols)? {
        let old = crate::partition::convert_row(fk_td, declared, &img);
        let new = crate::partition::convert_row(moved_to.as_deref().unwrap_or(fk_td), declared, &stored);
        crate::triggers::record_change(ex.cx, declared, TriggerEvent::Update, Some(&old), Some(&new));
    }
    Ok(())
}

/// The statement PG's RI trigger runs on the referencing table: `UPDATE ONLY` for SET NULL /
/// SET DEFAULT / ON UPDATE CASCADE (`$1..$n` bind the new key for the update form), and the
/// quoting always double-quotes names as `ri_triggers.c` does.
fn referencing_action_sql(
    ex: &Executor,
    declared: &TableDesc,
    fk_td: &TableDesc,
    fk: &FkDesc,
    action: FkAction,
    set_cols: &[i16],
    cascade_update: bool,
) -> Result<String> {
    let q = |s: &str| format!("\"{}\"", s.replace('"', "\"\""));
    let col_name = |attnum: i16| -> Result<String> {
        fk_td
            .cols
            .iter()
            .find(|c| c.attnum == attnum)
            .map(|c| q(&c.name))
            .ok_or_else(|| PgError::internal("referential action column is missing from the table"))
    };
    let n = fk.cols.len();
    let mut sets: Vec<String> = Vec::new();
    let mut wheres: Vec<String> = Vec::new();
    let mut where_base = 0;
    match action {
        FkAction::Cascade if cascade_update => {
            for (i, a) in fk.cols.iter().enumerate() {
                sets.push(format!("{} = ${}", col_name(*a)?, i + 1));
            }
            where_base = n;
        }
        FkAction::SetNull | FkAction::SetDefault => {
            let value = if action == FkAction::SetNull { "NULL" } else { "DEFAULT" };
            for a in set_cols {
                sets.push(format!("{} = {value}", col_name(*a)?));
            }
        }
        _ => {}
    }
    let snapshot = ex.cx.se.env.snapshot();
    let operators = snapshot.constraint(fk.oid).and_then(|c| c.fk.as_ref()).map(|f| &f.pf_eq_ops);
    for (i, a) in fk.cols.iter().enumerate() {
        let operator = operators.and_then(|ops| ops.get(i)).and_then(|op| ex.cx.se.env.operator_info(*op));
        let have = fk_td.cols.iter().find(|c| c.attnum == *a).map(|c| c.ty);
        let cast = match have {
            Some(have) => operand_cast(ex, have, operator.map(|op| op.right))?,
            None => String::new(),
        };
        wheres.push(format!("${} OPERATOR(pg_catalog.=) {}{cast}", where_base + i + 1, col_name(*a)?));
    }
    let table = format!("{}.{}", q(&fk.fk_schema), q(&fk.fk_table_name));
    // `ri_triggers.c` leaves out ONLY for a partitioned referencing table.
    let only = if declared.kind == RelKind::PartitionedTable { "" } else { "ONLY " };
    let head = match action {
        FkAction::Cascade if !cascade_update => format!("DELETE FROM {only}{table}"),
        _ => format!("UPDATE {only}{table} SET {}", sets.join(", ")),
    };
    Ok(format!("SQL statement \"{head} WHERE {}\"", wheres.join(" AND ")))
}
