//! Index methods other than btree: how a row turns into index data and how a search reads it.
//!
//! | method | module | stored per row |
//! |---|---|---|
//! | `hash` | [`entries`] | one entry (hash of the key), none for NULL |
//! | `gin` | [`entries`] | one entry per distinct item of each key column |
//! | `gist`, `spgist` | [`entries`] | one entry per row and key column (NULL or not) |
//! | `btree` with a user comparison function | [`compared`] | one entry per row that holds the key |
//! | `brin` | [`brin`] | nothing, or one entry when the summary of its range does not cover it |
//!
//! `index_maint` calls [`insert`] / [`delete`] / [`update`] / [`build`] for every index that is not a
//! btree in key encoding order ([`handles`]); `node_bitmap` calls [`search`]. What an operator class does is named by its
//! `pgarbor_catalog::index_am::KeyRule` (`IndexDesc::rules`), never decided here from type names.
//!
//! The answer of a search is a [`Bitmap`]. It always contains every matching row that is visible to the
//! reader; rows it may contain wrongly are in spans marked `recheck`.
pub mod bitmap;
pub mod brin;
pub(crate) mod compared;
pub mod entries;
pub(crate) mod gist_geo;
pub mod functions;
mod jsonpath;
mod tsquery;
pub(crate) mod serializable;

use std::ops::Bound;

use pgarbor_catalog::index_am::KeyRule;
use pgarbor_catalog::model::IndexMethod;
use pgarbor_common::{KvRead, PgError, Result};
use pgarbor_sql::ir::OpRef;
use pgarbor_types::{Datum, TypeId};

pub use bitmap::{Bitmap, Span};

use crate::index_key;
use crate::runtime::Executor;
use crate::tabledesc::{IndexDesc, TableDesc};
use crate::txn::kv_scan_vec;

/// One evaluated condition on key column `column` (`pgarbor_plan::plan::IndexProbe`).
#[derive(Clone, Debug)]
pub struct Search {
    pub column: usize,
    pub test: SearchTest,
    /// The operator of `test`, unless that is a NULL test, and the type of its right operand.
    pub op: Option<(OpRef, TypeId)>,
}

#[derive(Clone, Debug)]
pub enum SearchTest {
    /// `key OP value`, by operator family strategy.
    Op(i16, Datum),
    /// `key OP ANY (values)`.
    AnyOf(i16, Vec<Datum>),
    /// `key IS NULL` / `key IS NOT NULL`.
    Null(bool),
}

/// Key values of `row` when it belongs in the index.
fn keys_of(ex: &mut Executor, idx: &IndexDesc, row: &[Datum]) -> Result<Option<Vec<Datum>>> {
    if !index_key::row_in_index(ex, idx, row)? {
        return Ok(None);
    }
    idx.check_usable()?;
    index_key::index_values(ex, idx, row).map(Some)
}

fn not_here(idx: &IndexDesc) -> PgError {
    PgError::internal(format!("index \"{}\" of method {} is not kept by index_method", idx.name, idx.method.name()))
}

/// Whether this module keeps the data of `idx`; otherwise `index_key` describes it.
pub fn handles(idx: &IndexDesc) -> bool {
    idx.method != IndexMethod::Btree || idx.is_compared()
}

/// Add the index data of a new heap row.
pub fn insert(ex: &mut Executor, idx: &IndexDesc, rowid: u64, row: &[Datum]) -> Result<()> {
    if idx.is_compared() {
        return compared::insert(ex, idx, rowid, row);
    }
    let Some(keys) = keys_of(ex, idx, row)? else { return Ok(()) };
    serializable::note_insert(ex, idx, &keys)?;
    match idx.method {
        IndexMethod::Hash | IndexMethod::Gin | IndexMethod::Gist | IndexMethod::SpGist => entries::insert(ex, idx, rowid, (&keys, row)),
        IndexMethod::Brin => brin::put_row(ex, idx, rowid, &keys, true),
        IndexMethod::Btree => Err(not_here(idx)),
    }
}

/// Remove the index data of a deleted row, given the image that was stored.
pub fn delete(ex: &mut Executor, idx: &IndexDesc, rowid: u64, old_row: &[Datum]) -> Result<()> {
    if idx.is_compared() {
        return compared::delete(ex, idx, rowid, old_row);
    }
    let Some(keys) = keys_of(ex, idx, old_row)? else { return Ok(()) };
    match idx.method {
        IndexMethod::Hash | IndexMethod::Gin | IndexMethod::Gist | IndexMethod::SpGist => entries::delete(ex, idx, rowid, &keys),
        IndexMethod::Brin => brin::remove_row(ex, idx, rowid),
        IndexMethod::Btree => Err(not_here(idx)),
    }
}

/// Replace the index data of an updated row.
pub fn update(ex: &mut Executor, idx: &IndexDesc, rowid: u64, old_row: &[Datum], new_row: &[Datum]) -> Result<()> {
    if idx.is_compared() {
        return compared::update(ex, idx, rowid, old_row, new_row);
    }
    let old = keys_of(ex, idx, old_row)?;
    let new = keys_of(ex, idx, new_row)?;
    if let Some(keys) = &new {
        serializable::note_insert(ex, idx, keys)?;
    }
    match idx.method {
        IndexMethod::Hash | IndexMethod::Gin | IndexMethod::Gist | IndexMethod::SpGist => {
            entries::update(ex, idx, rowid, old.as_deref().map(|k| (k, old_row)), new.as_deref().map(|k| (k, new_row)))
        }
        IndexMethod::Brin => match new {
            Some(keys) => brin::put_row(ex, idx, rowid, &keys, false),
            None => brin::remove_row(ex, idx, rowid),
        },
        IndexMethod::Btree => Err(not_here(idx)),
    }
}

/// The entries of row `rowid`, key and value, as [`insert`] would make them now.
pub(crate) fn row_entries(ex: &mut Executor, idx: &IndexDesc, rowid: u64, row: &[Datum]) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    let Some(keys) = keys_of(ex, idx, row)? else { return Ok(Vec::new()) };
    if idx.is_compared() {
        return Ok(vec![compared::entry(ex, idx, rowid, row, &keys)?]);
    }
    match idx.method {
        IndexMethod::Hash | IndexMethod::Gin | IndexMethod::Gist | IndexMethod::SpGist => entries::row_entries(ex, idx, rowid, (&keys, row)),
        IndexMethod::Brin => Ok(brin::row_entry(ex, idx, rowid, &keys)?.into_iter().collect()),
        IndexMethod::Btree => Err(not_here(idx)),
    }
}

/// The keys row `rowid` can have entries under, given the image that was stored.
pub(crate) fn row_entry_keys(ex: &mut Executor, idx: &IndexDesc, rowid: u64, old_row: &[Datum]) -> Result<Vec<Vec<u8>>> {
    // Whether a row of a BRIN index has an entry depends on the summary too.
    if idx.method == IndexMethod::Brin {
        return Ok(brin::row_entry_key(ex, idx, rowid)?.into_iter().collect());
    }
    // A compared entry is keyed by its row ID alone: its size is checked by the write that makes it.
    if idx.is_compared() {
        return compared::entry_keys(ex, idx, rowid, old_row);
    }
    Ok(row_entries(ex, idx, rowid, old_row)?.into_iter().map(|(key, _)| key).collect())
}

/// The row an entry of `idx` belongs to; None for data about more than one row.
pub(crate) fn entry_owner(idx: &IndexDesc, key: &[u8], value: &[u8]) -> Result<Option<u64>> {
    match idx.method {
        IndexMethod::Brin => brin::entry_owner(key),
        _ => index_key::rowid_of_entry_value(value).map(Some),
    }
}

/// Fill an index that has no data from the rows of the table. Returns the number of rows indexed.
pub fn build(ex: &mut Executor, td: &TableDesc, idx: &IndexDesc) -> Result<u64> {
    if idx.is_compared() {
        return compared::build(ex, td, idx);
    }
    match idx.method {
        IndexMethod::Hash | IndexMethod::Gin | IndexMethod::Gist | IndexMethod::SpGist => entries::build(ex, td, idx),
        IndexMethod::Brin => brin::build(ex, td, idx),
        IndexMethod::Btree => Err(not_here(idx)),
    }
}

/// Every row a GiST or SP-GiST index has.
pub fn everything(ex: &mut Executor, idx: &IndexDesc) -> Result<Bitmap> {
    let with = search(ex, idx, &[Search { column: 0, test: SearchTest::Null(false), op: None }])?;
    let without = search(ex, idx, &[Search { column: 0, test: SearchTest::Null(true), op: None }])?;
    Ok(with.union(&without))
}

/// An index-only scan of `idx` begins. Returns whether it reads every entry whatever it looks for: its
/// conditions are then what a SERIALIZABLE transaction has read, and the scan of the entries counts for nothing.
pub(crate) fn note_entry_scan(ex: &mut Executor, idx: &IndexDesc, conds: &[Search]) -> Result<bool> {
    let every = serializable::reads_every_entry(idx);
    if every {
        serializable::note_search(ex, idx, conds)?;
    }
    Ok(every)
}

/// Rows that pass every condition. Without conditions the search is a planner error.
pub fn search(ex: &mut Executor, idx: &IndexDesc, conds: &[Search]) -> Result<Bitmap> {
    if conds.is_empty() {
        return Err(PgError::internal(format!("search of index \"{}\" without a condition", idx.name)));
    }
    // Every indexable operator is strict.
    if conds.iter().any(|c| matches!(&c.test, SearchTest::Op(_, v) if v.is_null())) {
        return Ok(Bitmap::default());
    }
    match idx.method {
        IndexMethod::Hash => entries::search(ex, idx, conds),
        IndexMethod::Gin | IndexMethod::Gist | IndexMethod::SpGist => {
            serializable::note_search(ex, idx, conds)?;
            if serializable::reads_every_entry(idx) {
                return ex.untracked(|ex| entries::search(ex, idx, conds));
            }
            entries::search(ex, idx, conds)
        }
        IndexMethod::Brin => brin::search(ex, idx, conds),
        IndexMethod::Btree => Err(not_here(idx)),
    }
}

/// The rule of key column `column`.
pub(crate) fn rule(idx: &IndexDesc, column: usize) -> Result<KeyRule> {
    idx.rules
        .get(column)
        .copied()
        .ok_or_else(|| PgError::internal(format!("index \"{}\" has no key column {column}", idx.name)))
}

/// Range scan of index data as the running query sees it (`StmtState::view`).
pub(crate) fn query_scan(ex: &Executor, lower: Bound<&[u8]>, upper: Bound<&[u8]>, limit: usize) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    match ex.cx.stmt.view.as_ref() {
        Some(view) => ex.cx.txn.view_scan_vec(view, lower, upper, limit),
        None => kv_scan_vec(&*ex.cx.txn, lower, upper, limit),
    }
}

/// Point read of index data as the running query sees it.
fn query_get(ex: &Executor, key: &[u8]) -> Result<Option<Vec<u8>>> {
    match ex.cx.stmt.view.as_ref() {
        Some(view) => ex.cx.txn.view_get(view, key),
        None => KvRead::get(&*ex.cx.txn, key),
    }
}
