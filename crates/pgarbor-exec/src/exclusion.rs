//! Exclusion constraint enforcement (PG `check_exclusion_or_unique_constraint`): no two rows may make
//! every `existing[i] OP new[i]` true. A NULL value or a partial-index predicate that is not true takes
//! a row out of the constraint.
//!
//! Writers of one constraint are serialized by a key lock on the index prefix, held to the end of the
//! transaction; after it is granted the latest committed rows are read, not the statement snapshot's.
//! The search is a scan of the heap, not of the index.
use std::ops::Bound;

use pgarbor_common::kv::prefix_upper_bound;
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_core::locks::LockMode;
use pgarbor_core::WaitPolicy;
use pgarbor_types::{Datum, TypeId};

use crate::eval_call::call_operator;
use crate::index_key;
use crate::rowstore::{self, SCAN_BATCH};
use crate::runtime::Executor;
use crate::tabledesc::{IndexDesc, TableDesc};

/// The values of `row` that take part in the constraint, `None` when the row cannot conflict.
fn values_of(ex: &mut Executor, idx: &IndexDesc, row: &[Datum]) -> Result<Option<Vec<Datum>>> {
    if !index_key::row_in_index(ex, idx, row)? {
        return Ok(None);
    }
    let values = index_key::index_values(ex, idx, row)?;
    Ok((!values.iter().any(Datum::is_null)).then_some(values))
}

fn conflicts(ex: &mut Executor, idx: &IndexDesc, existing: &[Datum], new: &[Datum]) -> Result<bool> {
    for (i, op) in idx.exclusion.iter().enumerate() {
        let (Some(a), Some(b), Some(key)) = (existing.get(i), new.get(i), idx.keys.get(i)) else {
            return Err(PgError::internal(format!("index \"{}\" has no key for operator {i}", idx.name)));
        };
        let (a, b, ty) = (a.clone(), b.clone(), key.ty);
        if call_operator(ex, op, &[a, b], &[ty, ty], TypeId::BOOL)? != Datum::Bool(true) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// A row that conflicts with the proposed `row`.
pub(crate) struct Conflict {
    pub rowid: u64,
    pub row: Vec<Datum>,
    values: Vec<Datum>,
    new_values: Vec<Datum>,
}

/// Lock the constraint and look for a row other than `own` that conflicts with `row`.
pub(crate) fn find(
    ex: &mut Executor,
    td: &TableDesc,
    idx: &IndexDesc,
    own: Option<u64>,
    row: &[Datum],
) -> Result<Option<Conflict>> {
    let Some(new_values) = values_of(ex, idx, row)? else { return Ok(None) };
    ex.txn().lock_and_read_latest(&index_key::index_prefix(idx.oid), LockMode::ForUpdate, WaitPolicy::Block)?;
    let prefix = rowstore::row_key(td.oid, 0)[..4].to_vec();
    let upper = prefix_upper_bound(&prefix);
    let mut last: Option<Vec<u8>> = None;
    let mut ticks = 0u32;
    loop {
        let batch = ex.txn().latest_scan_vec(
            last.as_deref().map_or(Bound::Included(prefix.as_slice()), Bound::Excluded),
            upper.as_deref().map_or(Bound::Unbounded, Bound::Excluded),
            SCAN_BATCH,
        )?;
        for (key, value) in &batch {
            ex.tick(&mut ticks)?;
            let rowid = rowstore::rowid_of_key(key)?;
            if Some(rowid) == own {
                continue;
            }
            let other = rowstore::decode_row(td, value, None)?;
            let Some(values) = values_of(ex, idx, &other)? else { continue };
            if conflicts(ex, idx, &values, &new_values)? {
                return Ok(Some(Conflict { rowid, row: other, values, new_values }));
            }
        }
        if batch.len() < SCAN_BATCH {
            return Ok(None);
        }
        last = batch.into_iter().last().map(|(k, _)| k);
    }
}

fn violation(ex: &Executor, td: &TableDesc, idx: &IndexDesc, c: &Conflict, building: bool) -> Result<PgError> {
    let new = crate::index_maint::key_desc(ex, idx, &c.new_values)?;
    let old = crate::index_maint::key_desc(ex, idx, &c.values)?;
    // `Key (a)=(1)` reads `key (a)=(1)` in the middle of the sentence.
    let old = old.replacen("Key", "key", 1);
    let name = idx.violation_name();
    let (message, detail) = if building {
        (format!("could not create exclusion constraint \"{name}\""), format!("{new} conflicts with {old}."))
    } else {
        (
            format!("conflicting key value violates exclusion constraint \"{name}\""),
            format!("{new} conflicts with existing {old}."),
        )
    };
    let mut e = PgError::new(SqlState::EXCLUSION_VIOLATION, message).with_detail(detail);
    e = e.with_table(&td.schema, &td.name).with_constraint(name);
    Ok(e)
}

/// 23P01 if the stored row `rowid` conflicts with another row.
pub(crate) fn check(ex: &mut Executor, td: &TableDesc, idx: &IndexDesc, rowid: u64, row: &[Datum]) -> Result<()> {
    match find(ex, td, idx, Some(rowid), row)? {
        Some(c) => Err(violation(ex, td, idx, &c, false)?),
        None => Ok(()),
    }
}

/// Verify the rows of a table whose exclusion index was just built.
pub(crate) fn check_all(ex: &mut Executor, td: &TableDesc, idx: &IndexDesc) -> Result<()> {
    let mut cursor = rowstore::HeapCursor::new(td.oid);
    let mut ticks = 0u32;
    while let Some((rowid, row)) = cursor.next(ex, td, None)? {
        ex.tick(&mut ticks)?;
        if let Some(c) = find(ex, td, idx, Some(rowid), &row)? {
            return Err(violation(ex, td, idx, &c, true)?);
        }
    }
    Ok(())
}
