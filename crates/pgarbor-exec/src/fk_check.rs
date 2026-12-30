//! Foreign-key comparison, diagnostics, and child-side checks (split from `fk.rs`).
use std::rc::Rc;

use pgarbor_catalog::model::{FkAction, FkMatch, RelKind};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_core::locks::LockMode;
use pgarbor_core::WaitPolicy;
use pgarbor_types::cast::{find_cast, CastContext, CastPathway};
use pgarbor_types::compare::{not_distinct, sql_eq};
use pgarbor_types::context::TypeEnv;
use pgarbor_types::range::period;
use pgarbor_types::record::values_image_eq;
use pgarbor_types::text::collate::with_collation;
use pgarbor_types::{Datum, TypeId};

use super::fk_action::{referenced_partitions, referenced_row_exists, with_latest_read};
use super::{as_owner, col_names, col_type, col_types, col_val, key_vals};
use crate::error::{fk_missing_parent, fk_still_referenced, key_description, row_lock_not_available};
use crate::fk_probe::{self, Probe};
use crate::rowstore::{self, HeapCursor, RowLock};
use crate::runtime::Executor;
use crate::tabledesc::{table_desc, FkDesc, IndexDesc, TableDesc};

/// True when some column in `attnums` differs (`IS DISTINCT FROM`) between the two row images.
pub(super) fn cols_changed(env: &dyn TypeEnv, td: &TableDesc, attnums: &[i16], old: &[Datum], new: &[Datum]) -> Result<bool> {
    for a in attnums {
        let ty = col_type(td, *a)?;
        let o = col_val(old, *a)?;
        let n = col_val(new, *a)?;
        if !not_distinct(env, ty, &o, &n)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The referenced key changed (PG `ri_KeysEqual` on the PK side, `datum_image_eq`): a value that only
/// compares equal (`1.0` and `1.00`, `1 day` and `24 hours`) still counts as changed and propagates.
pub(super) fn pk_cols_changed(attnums: &[i16], old: &[Datum], new: &[Datum]) -> Result<bool> {
    let key = |row: &[Datum]| attnums.iter().map(|a| col_val(row, *a)).collect::<Result<Vec<_>>>();
    Ok(!values_image_eq(&key(old)?, &key(new)?)?)
}

/// The new key of a referencing row is not implied by its old one (PG `ri_KeysEqual`): a period that only
/// shrinks is still covered.
pub(super) fn needs_new_parent(env: &dyn TypeEnv, td: &TableDesc, fk: &FkDesc, old: &[Datum], new: &[Datum]) -> Result<bool> {
    let (Some((period, equal)), true) = (fk.cols.split_last(), fk.period) else {
        return cols_changed(env, td, &fk.cols, old, new);
    };
    let (was, is) = (col_val(old, *period)?, col_val(new, *period)?);
    Ok(cols_changed(env, td, equal, old, new)? || was.is_null() || is.is_null() || !period::contained_by(env, &is, &was)?)
}

/// `needs_new_parent` for a key with a column that a cast function takes to the type the constraint compares (PG
/// `ri_CompareWithCast`): the old and the new value are cast and compared, by a role that may execute the cast.
/// `None` for every other key.
pub(super) fn changed_through_casts(ex: &mut Executor, td: &TableDesc, fk: &FkDesc, old: &[Datum], new: &[Datum]) -> Result<Option<bool>> {
    if fk.period {
        return Ok(None);
    }
    let fk_types = col_types(td, &fk.cols)?;
    let snapshot = ex.cx.se.env.snapshot();
    let Some(ops) = snapshot.constraint(fk.oid).and_then(|c| c.fk.as_ref()).map(|f| f.pf_eq_ops.clone()) else {
        return Ok(None);
    };
    let mut casts = Vec::with_capacity(fk_types.len());
    for (from, op) in fk_types.iter().zip(ops) {
        let to = ex.cx.se.env.operator_info(op).map(|op| op.right);
        casts.push(match to {
            Some(to) => match find_cast(&ex.cx.se.env, from.oid, to, CastContext::Implicit)? {
                Some(CastPathway::Func(function)) => Some((function, TypeId::of(to))),
                _ => None,
            },
            None => None,
        });
    }
    if casts.iter().all(Option::is_none) {
        return Ok(None);
    }
    // A key with a NULL is checked (or, MATCH FULL, refused) without calling anything.
    if key_vals(new, &fk.cols)?.iter().any(Datum::is_null) {
        return Ok(Some(true));
    }
    for ((attnum, from), cast) in fk.cols.iter().zip(&fk_types).zip(casts) {
        let (was, is) = (col_val(old, *attnum)?, col_val(new, *attnum)?);
        if was.is_null() {
            return Ok(Some(true));
        }
        let equal = match cast {
            Some((function, to)) => {
                match ex.cx.se.env.snapshot().function(function) {
                    Some(f) => crate::perm::require_function_privilege(&ex.cx.se, f)?,
                    None => crate::perm::require_builtin_privilege(&ex.cx.se, function)?,
                }
                let is = crate::eval_cast::cast_value(ex.cx, is, *from, to, CastContext::Implicit)?;
                let was = crate::eval_cast::cast_value(ex.cx, was, *from, to, CastContext::Implicit)?;
                !is.is_null() && not_distinct(&ex.cx.se.env, to, &was, &is)?
            }
            None => not_distinct(&ex.cx.se.env, *from, &was, &is)?,
        };
        if !equal {
            return Ok(Some(true));
        }
    }
    Ok(Some(false))
}

/// `key` matches the row's values of `attnums`: the last one overlaps, the others are equal. The row's
/// period, if so.
pub(super) fn matching_period(
    env: &dyn TypeEnv,
    td: &TableDesc,
    row: &[Datum],
    attnums: &[i16],
    types: &[TypeId],
    key: &[Datum],
) -> Result<Option<Datum>> {
    let (Some((attnum, equal)), Some((_, types)), Some((period, key))) = (attnums.split_last(), types.split_last(), key.split_last())
    else {
        return Err(PgError::internal("foreign key without columns"));
    };
    let value = col_val(row, *attnum)?;
    let matches = key_matches(env, td, row, equal, types, key)? && !value.is_null() && period::overlap(env, &value, period)?;
    Ok(matches.then_some(value))
}

/// `key` (values of `attnums`) equals the values of this row of `td` under SQL `=` (NULL never matches), with
/// the collations of the columns: a key pair that differs in them has deterministic ones only.
pub(super) fn key_matches(env: &dyn TypeEnv, td: &TableDesc, row: &[Datum], attnums: &[i16], types: &[TypeId], key: &[Datum]) -> Result<bool> {
    if attnums.len() != types.len() || attnums.len() != key.len() {
        return Err(PgError::internal("foreign key arity mismatch"));
    }
    for ((a, t), k) in attnums.iter().zip(types.iter()).zip(key.iter()) {
        let v = col_val(row, *a)?;
        let collation = td.cols.iter().find(|c| c.attnum == *a).map_or(0, |c| c.collation);
        if !eq_under(env, collation, *t, &v, k)? {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(crate) fn eq_under(env: &dyn TypeEnv, collation: u32, ty: TypeId, a: &Datum, b: &Datum) -> Result<bool> {
    Ok(with_collation(env, collation, |env| sql_eq(env, ty, a, b))? == Some(true))
}

/// Whether this referencing row still refers to the probed key.
pub(super) fn row_references(ex: &mut Executor, fk_td: &TableDesc, fk: &FkDesc, row: &[Datum], probe: &Probe) -> Result<bool> {
    let fk_types = col_types(fk_td, &fk.cols)?;
    let Some(cast_to) = &probe.cast_to else {
        return key_matches(&ex.cx.se.env, fk_td, row, &fk.cols, &fk_types, &probe.key);
    };
    let mut values = Vec::with_capacity(fk.cols.len());
    for a in &fk.cols {
        let collation = fk_td.cols.iter().find(|c| c.attnum == *a).map_or(0, |c| c.collation);
        values.push((col_val(row, *a)?, collation));
    }
    fk_probe::cast_column_matches(ex, &values, &fk_types, cast_to, &probe.key)
}

/// The probe for the rows that refer to `old_key`, or None when none can.
pub(super) fn referencing_probe(ex: &mut Executor, fk: &FkDesc, old_key: &[Datum], ref_types: &[TypeId], fk_types: &[TypeId]) -> Result<Option<Probe>> {
    if fk_probe::needs_column_cast(&ex.cx.se.env, ref_types, fk_types) {
        return Ok(Some(Probe { key: old_key.to_vec(), cast_to: Some(ref_types.to_vec()) }));
    }
    Ok(referencing_key(ex, fk, old_key, ref_types, fk_types)?.map(|key| Probe { key, cast_to: None }))
}

/// Does a referencing row with this key take part in the constraint (module docs, MATCH rules)?
pub(super) fn needs_parent(key: &[Datum], fk: &FkDesc) -> bool {
    match fk.match_type {
        FkMatch::Simple => !key.iter().any(Datum::is_null),
        FkMatch::Full | FkMatch::Partial => !key.iter().all(Datum::is_null),
    }
}

/// 23503 for a MATCH FULL key that is only partly NULL.
pub(super) fn mixed_nulls_error(fk: &FkDesc) -> PgError {
    PgError::new(
        SqlState::FOREIGN_KEY_VIOLATION,
        format!("insert or update on table \"{}\" violates foreign key constraint \"{}\"", fk.fk_table_name, fk.name),
    )
    .with_detail("MATCH FULL does not allow mixing of null and nonnull key values.")
    .with_table(fk.fk_schema.as_str(), fk.fk_table_name.as_str())
    .with_constraint(fk.name.as_str())
}

/// The referenced key `old_key` in the referencing columns' types, or None when those types cannot
/// hold it, so that no row references it. PG compares through cross-type operators; an `int4` key
/// behind an `int2` column is found by its value, and one out of `int2` range matches nothing.
pub(super) fn referencing_key(
    ex: &mut Executor,
    fk: &FkDesc,
    old_key: &[Datum],
    ref_types: &[TypeId],
    fk_types: &[TypeId],
) -> Result<Option<Vec<Datum>>> {
    let declared = declaring_table(ex, fk)?;
    as_owner(ex, declared, |ex| referencing_key_as_owner(ex, old_key, ref_types, fk_types))
}

/// The table that declares the foreign key. The query over the referencing table runs as its owner, so
/// does a cast it calls (18.7 CVE-2026-116303). The owner of a partition of that table has no say.
pub(super) fn declaring_table(ex: &Executor, fk: &FkDesc) -> Result<Oid> {
    let declared = ex.cx.se.env.snapshot().constraint(fk.oid).map(|c| c.table);
    declared.ok_or_else(|| PgError::internal("foreign key constraint is missing"))
}

fn referencing_key_as_owner(ex: &mut Executor, old_key: &[Datum], ref_types: &[TypeId], fk_types: &[TypeId]) -> Result<Option<Vec<Datum>>> {
    let key = match cast_all(ex, old_key, ref_types, fk_types) {
        Ok(key) => key,
        Err(e) if e.sqlstate == SqlState::NUMERIC_VALUE_OUT_OF_RANGE => return Ok(None),
        Err(e) => return Err(e),
    };
    // A conversion that rounds or truncates the value would find rows that reference another key.
    let back = cast_all(ex, &key, fk_types, ref_types)?;
    for ((b, old), ty) in back.iter().zip(old_key).zip(ref_types) {
        if !old.is_null() && sql_eq(&ex.cx.se.env, *ty, b, old)? != Some(true) {
            return Ok(None);
        }
    }
    Ok(Some(key))
}

/// Cast one value between two types (no-op when the type OIDs are equal).
fn cast_value(ex: &mut Executor, v: &Datum, from: TypeId, to: TypeId) -> Result<Datum> {
    if from.oid == to.oid || v.is_null() {
        return Ok(v.clone());
    }
    crate::eval_cast::cast_value(ex.cx, v.clone(), from, to, CastContext::Assignment)
}

pub(super) fn cast_all(ex: &mut Executor, values: &[Datum], from: &[TypeId], to: &[TypeId]) -> Result<Vec<Datum>> {
    if values.len() != from.len() || values.len() != to.len() {
        return Err(PgError::internal("foreign key arity mismatch"));
    }
    let mut out = Vec::with_capacity(values.len());
    for ((v, f), t) in values.iter().zip(from.iter()).zip(to.iter()) {
        out.push(cast_value(ex, v, *f, *t)?);
    }
    Ok(out)
}

pub(super) fn referenced_types(ex: &mut Executor, fk: &FkDesc) -> Result<Vec<TypeId>> {
    let ref_td = table_desc(&*ex.cx, fk.ref_table)?;
    col_types(&ref_td, &fk.ref_cols)
}

/// Position of each unique-index key column inside `attnums` (the FK's referenced columns), so that
/// a key given in `attnums` order can be probed in the index's own column order.
pub(super) fn index_order(idx: &IndexDesc, attnums: &[i16]) -> Result<Vec<usize>> {
    if idx.keys.len() != attnums.len() {
        return Err(PgError::internal(format!("unique index {} does not match its foreign key", idx.oid)));
    }
    idx.keys
        .iter()
        .map(|k| -> Result<usize> {
            let col = k
                .column
                .ok_or_else(|| PgError::internal(format!("unique index {} has an expression key", idx.oid)))?;
            attnums
                .iter()
                .position(|a| *a == col)
                .ok_or_else(|| PgError::internal(format!("unique index {} does not match its foreign key", idx.oid)))
        })
        .collect()
}

pub(super) fn reorder<T: Clone>(values: &[T], pos: &[usize]) -> Result<Vec<T>> {
    pos.iter()
        .map(|p| {
            values
                .get(*p)
                .cloned()
                .ok_or_else(|| PgError::internal("unique index column mapping is out of range"))
        })
        .collect()
}

/// The FK constraint `fk_oid` as it applies to rows of `table`, with that table's description.
pub(super) fn find_fk(ex: &mut Executor, table: Oid, fk_oid: Oid) -> Result<(Rc<TableDesc>, FkDesc)> {
    let td = table_desc(&*ex.cx, table)?;
    let fk = td
        .fks_out
        .iter()
        .find(|f| f.oid == fk_oid)
        .cloned()
        .ok_or_else(|| PgError::internal(format!("foreign key {fk_oid} not found on relation {table}")))?;
    Ok((td, fk))
}

/// Stands for `Key (a)=(1)` when the current user may not read the key.
const HIDDEN_KEY: &str = "Key";

pub(super) fn missing_parent_error(ex: &mut Executor, fk_td: &TableDesc, fk: &FkDesc, key: &[Datum]) -> Result<PgError> {
    let names = col_names(fk_td, &fk.cols)?;
    let types = col_types(fk_td, &fk.cols)?;
    let desc = match crate::visible::key(ex, fk_td.oid, fk.cols.iter().map(|c| Some(*c)))? {
        true => key_description(&ex.cx.se.io_ctx(), &names, &types, key)?,
        false => HIDDEN_KEY.to_string(),
    };
    Ok(fk_missing_parent(&fk.fk_schema, &fk.fk_table_name, &fk.name, &desc, &fk.ref_table_name))
}

pub(super) fn still_referenced_error(ex: &mut Executor, fk: &FkDesc, ref_key: &[Datum], ref_types: &[TypeId]) -> Result<PgError> {
    parent_reference_error(ex, fk, ref_key, ref_types, FkAction::NoAction)
}

pub(super) fn parent_reference_error(
    ex: &mut Executor,
    fk: &FkDesc,
    ref_key: &[Datum],
    ref_types: &[TypeId],
    action: FkAction,
) -> Result<PgError> {
    let ref_td = table_desc(&*ex.cx, fk.ref_table)?;
    let names = col_names(&ref_td, &fk.ref_cols)?;
    let desc = match crate::visible::key(ex, fk.ref_table, fk.ref_cols.iter().map(|c| Some(*c)))? {
        true => key_description(&ex.cx.se.io_ctx(), &names, ref_types, ref_key)?,
        false => HIDDEN_KEY.to_string(),
    };
    Ok(parent_reference_diagnostic(fk, &desc, action))
}

pub(super) fn parent_reference_diagnostic(fk: &FkDesc, desc: &str, action: FkAction) -> PgError {
    // PostgreSQL ri_triggers.c: ri_ReportViolation distinguishes RESTRICT from NO ACTION.
    if action == FkAction::Restrict {
        PgError::new(
            SqlState::RESTRICT_VIOLATION,
            format!(
                "update or delete on table \"{}\" violates RESTRICT setting of foreign key constraint \"{}\" on table \"{}\"",
                fk.ref_table_name, fk.name, fk.fk_table_name
            ),
        )
        .with_detail(format!("{desc} is referenced from table \"{}\".", fk.fk_table_name))
        .with_table(fk.fk_schema.as_str(), fk.fk_table_name.as_str())
        .with_constraint(fk.name.as_str())
    } else {
        fk_still_referenced(&fk.fk_schema, &fk.ref_table_name, &fk.name, &fk.fk_table_name, desc)
    }
}

// ---------------------------------------------------------------------------------------------
// Child side
// ---------------------------------------------------------------------------------------------

/// Verify that the referenced row for `key` (FK-column types) exists and is still live (module docs).
pub(super) fn check_child_key(ex: &mut Executor, fk_td: &TableDesc, fk: &FkDesc, key: &[Datum], per_row: bool) -> Result<()> {
    let fk_types = col_types(fk_td, &fk.cols)?;
    let ref_td = table_desc(&*ex.cx, fk.ref_table)?;
    let ref_types = col_types(&ref_td, &fk.ref_cols)?;
    // The query over the referenced table runs as its owner, so does a cast it calls (18.7 CVE-2026-116303).
    let cast = |ex: &mut Executor| cast_all(ex, key, &fk_types, &ref_types);
    let probe_ref = match if per_row { as_owner(ex, fk.ref_table, cast) } else { cast(ex) } {
        // PG compares across the integer types: a value the referenced type cannot hold equals no key.
        Err(e)
            if e.sqlstate == SqlState::NUMERIC_VALUE_OUT_OF_RANGE
                && !fk_probe::needs_column_cast(&ex.cx.se.env, &ref_types, &fk_types) =>
        {
            return Err(missing_parent_error(ex, fk_td, fk, key)?)
        }
        Ok(probe) => probe,
        Err(e) => return Err(e.with_context_line(check_query_sql(ex, &ref_td, fk, &ref_types, &fk_types)?)),
    };
    let present = if fk.period {
        // Under READ COMMITTED the check takes a new snapshot, as in `referenced_row_exists`.
        let latest = ex.txn().isolation().uses_statement_snapshot();
        let cover = referenced_periods(ex, fk, &ref_types, &probe_ref, latest)?;
        let period = probe_ref.last().ok_or_else(|| PgError::internal("foreign key without columns"))?;
        period::is_covered(&ex.cx.se.env, period, None, &cover)?
    } else {
        match find_referenced(ex, fk, &ref_td, &ref_types, &probe_ref, per_row) {
            Ok(present) => present,
            Err(e) => return Err(e.with_context_line(check_query_sql(ex, &ref_td, fk, &ref_types, &fk_types)?)),
        }
    };
    if present {
        Ok(())
    } else {
        Err(missing_parent_error(ex, fk_td, fk, key)?)
    }
}

/// Rowids of the rows of `td` that [`matching_period`] finds. A scan of the heap, like the check of the
/// key itself (`exclusion`).
pub(super) fn overlapping_rowids(ex: &mut Executor, td: &TableDesc, attnums: &[i16], types: &[TypeId], key: &[Datum]) -> Result<Vec<u64>> {
    let mut cursor = HeapCursor::new(td.oid);
    let mut ticks = 0u32;
    let mut found = Vec::new();
    while let Some((rowid, row)) = cursor.next(ex, td, None)? {
        ex.tick(&mut ticks)?;
        if matching_period(&ex.cx.se.env, td, &row, attnums, types, key)?.is_some() {
            found.push(rowid);
        }
    }
    Ok(found)
}

/// `SELECT ... FOR KEY SHARE` of one row by its id: the row, unless it is gone. With `latest` a transaction
/// snapshot does not matter: once the row's writers are done, its latest version counts. No lock is kept
/// then, as a transaction that takes the row away later checks against the rows this one has changed.
pub(super) fn share_row(ex: &mut Executor, td: &TableDesc, rowid: u64, latest: bool) -> Result<Option<Vec<Datum>>> {
    if latest && !ex.txn().isolation().uses_statement_snapshot() {
        ex.txn().wait_for_key(&rowstore::row_key(td.oid, rowid), WaitPolicy::Block)?;
        return with_latest_read(ex, |ex| rowstore::get_row(ex, td, rowid));
    }
    let row = match rowstore::lock_row_for_select(ex, td, rowid, LockMode::ForKeyShare, WaitPolicy::Block)? {
        RowLock::Gone => return Ok(None),
        RowLock::NotAvailable => return Err(row_lock_not_available(&td.name)),
        RowLock::Current(row) | RowLock::Changed(row) => row,
    };
    rowstore::mark_locked(ex, td.oid, rowid, LockMode::ForKeyShare)?;
    Ok(Some(row))
}

/// Lock the referenced rows that have the leading columns of `key` and overlap its period, and return
/// their periods. `latest`: look at the latest committed rows, not the snapshot's.
pub(super) fn referenced_periods(ex: &mut Executor, fk: &FkDesc, ref_types: &[TypeId], key: &[Datum], latest: bool) -> Result<Vec<Datum>> {
    let ref_td = table_desc(&*ex.cx, fk.ref_table)?;
    let mut sides = Vec::new();
    if ref_td.kind == RelKind::PartitionedTable {
        // The period is the last column, and is not compared for equality.
        let scalar = key.get(..key.len().saturating_sub(1)).unwrap_or_default();
        let found = referenced_partitions(ex, fk, scalar)?;
        sides.extend(found.into_iter().map(|(td, on_leaf)| (td, on_leaf.ref_cols)));
    } else {
        sides.push((ref_td, fk.ref_cols.clone()));
    }
    let mut periods = Vec::new();
    ex.txn().next_command()?;
    for (td, cols) in &sides {
        let rowids = match latest {
            true => with_latest_read(ex, |ex| overlapping_rowids(ex, td, cols, ref_types, key))?,
            false => overlapping_rowids(ex, td, cols, ref_types, key)?,
        };
        for rowid in rowids {
            let Some(row) = share_row(ex, td, rowid, latest)? else { continue };
            periods.extend(matching_period(&ex.cx.se.env, td, &row, cols, ref_types, key)?);
        }
    }
    Ok(periods)
}

/// NO ACTION check for a referenced period that is gone or changed: what a referencing row shares with it
/// must still be covered by the rows that are left.
pub(super) fn check_period_gone(ex: &mut Executor, fk_td: &TableDesc, fk: &FkDesc, old_key: &[Datum]) -> Result<()> {
    let ref_types = referenced_types(ex, fk)?;
    let cover = referenced_periods(ex, fk, &ref_types, old_key, true)?;
    let fk_types = col_types(fk_td, &fk.cols)?;
    let Some(fk_key) = referencing_key(ex, fk, old_key, &ref_types, &fk_types)? else { return Ok(()) };
    let uncovered = |ex: &Executor, row: &[Datum]| -> Result<bool> {
        let env = &ex.cx.se.env;
        match matching_period(env, fk_td, row, &fk.cols, &fk_types, &fk_key)? {
            Some(period) => Ok(!period::is_covered(env, &period, fk_key.last(), &cover)?),
            None => Ok(false),
        }
    };
    ex.txn().next_command()?;
    for rowid in with_latest_read(ex, |ex| overlapping_rowids(ex, fk_td, &fk.cols, &fk_types, &fk_key))? {
        let row = with_latest_read(ex, |ex| rowstore::get_row(ex, fk_td, rowid))?;
        let Some(row) = row else { continue };
        if !uncovered(ex, &row)? {
            continue;
        }
        // A writer that is about to delete or change the row decides first.
        let Some(row) = share_row(ex, fk_td, rowid, true)? else { continue };
        if uncovered(ex, &row)? {
            return Err(still_referenced_error(ex, fk, old_key, &ref_types)?);
        }
    }
    Ok(())
}

/// Find and lock the referenced row, in a partitioned table's partitions too.
fn find_referenced(
    ex: &mut Executor,
    fk: &FkDesc,
    ref_td: &TableDesc,
    ref_types: &[TypeId],
    probe_ref: &[Datum],
    per_row: bool,
) -> Result<bool> {
    Ok(if ref_td.kind == RelKind::PartitionedTable {
        let mut found = false;
        for (leaf_td, on_leaf) in referenced_partitions(ex, fk, probe_ref)? {
            if referenced_row_exists(ex, &leaf_td, &on_leaf, ref_types, probe_ref, true, per_row)? {
                found = true;
                break;
            }
        }
        found
    } else {
        referenced_row_exists(ex, ref_td, fk, ref_types, probe_ref, false, per_row)?
    })
}

/// An operand that is not of the operator's type is cast to it (PG `ri_GenerateQual`).
pub(super) fn operand_cast(ex: &Executor, have: TypeId, want: Option<Oid>) -> Result<String> {
    let snapshot = ex.cx.se.env.snapshot();
    let Some(name) = want.filter(|t| *t != have.oid).and_then(|t| snapshot.type_name(t)) else { return Ok(String::new()) };
    Ok(format!("::pg_catalog.{}", pgarbor_types::text::format::quote_identifier(&name)?))
}

/// The CONTEXT of an error of the query PG `RI_FKey_check` looks for the referenced row with.
fn check_query_sql(ex: &Executor, ref_td: &TableDesc, fk: &FkDesc, ref_types: &[TypeId], fk_types: &[TypeId]) -> Result<String> {
    let q = |s: &str| format!("\"{}\"", s.replace('"', "\"\""));
    let snapshot = ex.cx.se.env.snapshot();
    let operators = snapshot.constraint(fk.oid).and_then(|c| c.fk.as_ref()).map(|f| &f.pf_eq_ops);
    let cast = |have: TypeId, want: Option<Oid>| operand_cast(ex, have, want);
    let mut quals = Vec::new();
    for (i, attnum) in fk.ref_cols.iter().enumerate() {
        let column = ref_td.cols.iter().find(|c| c.attnum == *attnum);
        let name = &column.ok_or_else(|| PgError::internal("referenced column is missing from the table"))?.name;
        let operator = operators.and_then(|ops| ops.get(i)).and_then(|op| ex.cx.se.env.operator_info(*op));
        let sides = operator.map(|op| (op.left, op.right));
        let (Some(left), Some(right)) = (ref_types.get(i), fk_types.get(i)) else { continue };
        quals.push(format!(
            "{}{} OPERATOR(pg_catalog.=) ${}{}",
            q(name),
            cast(*left, sides.map(|s| s.0))?,
            i + 1,
            cast(*right, sides.map(|s| s.1))?,
        ));
    }
    let only = if ref_td.kind == RelKind::PartitionedTable { "" } else { "ONLY " };
    Ok(format!(
        "SQL statement \"SELECT 1 FROM {only}{}.{} x WHERE {} FOR KEY SHARE OF x\"",
        q(&ref_td.schema),
        q(&ref_td.name),
        quals.join(" AND ")
    ))
}
