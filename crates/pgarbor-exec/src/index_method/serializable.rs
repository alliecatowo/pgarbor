//! What a SERIALIZABLE transaction reads of an index whose entries are not looked up by key range, and which
//! writes it therefore conflicts with. The tracker (`pgarbor_core::ssi`) knows key ranges only.
//!
//! * GiST and SP-GiST: PostgreSQL locks the pages a search visits, those whose keys may pass. Entries here are
//!   in row order, so the conditions of the search are kept instead, and every key another transaction stores
//!   is held against them. That finds every conflict PostgreSQL finds and none for a key the search rejects.
//! * GIN: a row goes to the pending list while `fastupdate` is on. The list may hold any key, so every search
//!   reads all of it (`ginHeapTupleFastInsert`, `scanPendingInsert`). Without the list the entries of the
//!   items searched for tell the conflicts.
use std::sync::Arc;

use pgarbor_catalog::index_am::bool_option;
use pgarbor_catalog::model::IndexMethod;
use pgarbor_common::Result;
use pgarbor_core::ssi::IndexItem;
use pgarbor_core::IsolationLevel;
use pgarbor_types::{Datum, TypeId};

use super::{Search, SearchTest};
use crate::eval_call::call_operator;
use crate::index_key::index_prefix;
use crate::runtime::Executor;
use crate::tabledesc::IndexDesc;

/// Conditions of one search, all of which a key must pass.
struct Conditions(Vec<Search>);

/// The key values of one row.
struct Key(Vec<Datum>);

fn is_serializable(ex: &mut Executor) -> bool {
    ex.txn().isolation() == IsolationLevel::Serializable
}

/// Whether a search reads the entries of all rows, whatever it looks for.
pub(crate) fn reads_every_entry(idx: &IndexDesc) -> bool {
    matches!(idx.method, IndexMethod::Gist | IndexMethod::SpGist)
}

/// The transaction searches `idx`.
pub(super) fn note_search(ex: &mut Executor, idx: &IndexDesc, conds: &[Search]) -> Result<()> {
    if !is_serializable(ex) {
        return Ok(());
    }
    if idx.method == IndexMethod::Gin {
        return ex.txn().note_read(&index_prefix(idx.oid));
    }
    if !reads_every_entry(idx) {
        return Ok(());
    }
    let unseen = ex.txn().note_search(idx.oid, Arc::new(Conditions(conds.to_vec())))?;
    for (writer, keys) in unseen {
        if any(ex, &keys, |ex, key: &Key| finds(ex, idx, conds, &key.0))? {
            ex.txn().conflict_with_writer(writer)?;
        }
    }
    Ok(())
}

/// The transaction stores a row with these key values in `idx`.
pub(super) fn note_insert(ex: &mut Executor, idx: &IndexDesc, keys: &[Datum]) -> Result<()> {
    if !is_serializable(ex) {
        return Ok(());
    }
    if idx.method == IndexMethod::Gin && bool_option(&idx.options, "fastupdate", true) {
        return ex.txn().note_write(&index_prefix(idx.oid));
    }
    if !reads_every_entry(idx) {
        return Ok(());
    }
    let blind = ex.txn().note_index_key(idx.oid, Arc::new(Key(keys.to_vec())))?;
    for (reader, searches) in blind {
        if any(ex, &searches, |ex, conds: &Conditions| finds(ex, idx, &conds.0, keys))? {
            ex.txn().conflict_with_reader(reader)?;
        }
    }
    Ok(())
}

fn any<T: 'static>(
    ex: &mut Executor,
    items: &[IndexItem],
    mut hit: impl FnMut(&mut Executor, &T) -> Result<bool>,
) -> Result<bool> {
    let mut ticks = 0u32;
    for item in items {
        ex.tick(&mut ticks)?;
        // Anything else cannot be told apart from a hit.
        if item.downcast_ref::<T>().map_or(Ok(true), |item| hit(ex, item))? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether a search with `conds` finds a row with these key values.
fn finds(ex: &mut Executor, idx: &IndexDesc, conds: &[Search], keys: &[Datum]) -> Result<bool> {
    for cond in conds {
        let (Some(key), Some(ty)) = (keys.get(cond.column), idx.keys.get(cond.column).map(|k| k.ty)) else { continue };
        let found = match &cond.test {
            SearchTest::Null(null) => key.is_null() == *null,
            _ if key.is_null() => false,
            SearchTest::Op(_, value) => passes(ex, cond, key, ty, value)?,
            SearchTest::AnyOf(_, values) => {
                let mut found = false;
                for value in values {
                    found = found || passes(ex, cond, key, ty, value)?;
                }
                found
            }
        };
        if !found {
            return Ok(false);
        }
    }
    Ok(true)
}

fn passes(ex: &mut Executor, cond: &Search, key: &Datum, ty: TypeId, value: &Datum) -> Result<bool> {
    let Some((op, value_ty)) = &cond.op else { return Ok(true) };
    if value.is_null() {
        return Ok(false);
    }
    let result = ex.untracked(|ex| call_operator(ex, op, &[key.clone(), value.clone()], &[ty, *value_ty], TypeId::BOOL));
    match result {
        Ok(passed) => Ok(passed == Datum::Bool(true)),
        // An operator that fails on the other transaction's value is not this statement's error, and does not
        // rule the conflict out either. A cancelled statement ends here.
        Err(_) => ex.check_interrupts().map(|()| true),
    }
}
