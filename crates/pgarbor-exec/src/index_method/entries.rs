//! Methods that store entries per row: hash and GIN.
//!
//! ## Layout (ON-DISK FORMAT)
//! ```text
//! entry key   := [index oid u32 BE] [key column u8] [item] [rowid u64 BE]
//! entry value := rowid u64 BE [held columns]
//! ```
//! The entries of the first key column of a GiST or SP-GiST index also hold the columns an index-only scan returns
//! (`index_key::method_entry_value`, amendment `exec-method-index-scans`).
//!
//! An item is a prefix-free byte string, so `[oid][column][item]` is the prefix of exactly the rows that
//! have the item (the posting list), in rowid order.
//!
//! | rule | items of a non-NULL key |
//! |---|---|
//! | `Hash` | the 64-bit hash of the key encoding |
//! | `HashBy` | the same, of the integer the hash function of the operator class returns |
//! | `GinArray` | each distinct element (`keycodec`, NULL elements too) |
//! | `GinJsonb` | each object key and string element, each other scalar |
//! | `GinJsonbPath` | for each scalar, a 64-bit hash of the object keys above it and the scalar |
//! | `TsVector` | each distinct lexeme (positions and weights are not indexed); GIN and GiST |
//!
//! A key without items (empty array, `{}`) has the single item [`EMPTY`]. A NULL key has no entry: every
//! operator these methods answer is strict. An item longer than [`MAX_ITEM`] is cut and completed with a
//! hash of the whole; a search for such an item is always rechecked. PostgreSQL instead refuses an
//! array element that does not fit an index tuple.
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;

use pgarbor_catalog::index_am::KeyRule;
use pgarbor_catalog::index_am::KeyCheck;
use pgarbor_catalog::index_am::{bool_option, int_option};
use pgarbor_catalog::model::IndexMethod;
use crate::memory_model::bytes;
use pgarbor_common::kv::prefix_upper_bound;
use pgarbor_common::Oid;
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_types::compare::pg_hash_bytes_extended;
use pgarbor_types::context::TypeEnv;
use pgarbor_types::json::Jsonb;
use pgarbor_types::keycodec::{self, KeyColumn};
use pgarbor_types::{registry, Datum, TypeId};

use super::{keys_of, query_scan, rule};
use crate::eval_call::call_operator;
use crate::index_key::{self, entry_value, index_prefix, rowid_of_entry_value};
use crate::rowstore::{HeapCursor, SCAN_BATCH};
use crate::runtime::Executor;
use crate::tabledesc::{IndexDesc, TableDesc};

#[path = "entries_search.rs"]
mod entries_search;
pub(super) use entries_search::search;

/// Item of a key that has no items. `keycodec` tags are 0x00, 0x80 and 0xFF; the jsonb tags are letters.
pub(super) const EMPTY: [u8; 1] = [0x01];
/// Items of [`KeyRule::Scan`]: a non-NULL key and a NULL key.
pub(super) const PRESENT: [u8; 1] = [0x02];
pub(super) const ABSENT: [u8; 1] = [0x03];
/// Longest item stored as is.
pub(super) const MAX_ITEM: usize = 512;

/// A set of items, each without its index and column prefix.
pub(super) type Items = BTreeSet<Vec<u8>>;

// ---------------------------------------------------------------------------------------- items

pub(super) fn encoded(env: &dyn TypeEnv, ty: TypeId, v: &Datum) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    keycodec::encode_value(env, &KeyColumn::asc(ty), v, &mut out)?;
    Ok(out)
}

/// The item as stored, and whether it had to be shortened.
pub(super) fn bounded(mut item: Vec<u8>) -> Result<(Vec<u8>, bool)> {
    if item.len() <= MAX_ITEM {
        return Ok((item, false));
    }
    let hash = pg_hash_bytes_extended(&item, 0)?;
    item.truncate(MAX_ITEM);
    item.extend_from_slice(&hash.to_be_bytes());
    Ok((item, true))
}

/// Add an item, noting in `cut` whether it was shortened.
fn add(items: &mut Items, item: Vec<u8>, cut: &mut bool) -> Result<()> {
    let (item, short) = bounded(item)?;
    *cut |= short;
    items.insert(item);
    Ok(())
}

pub(super) fn unexpected(what: &str) -> PgError {
    PgError::internal(format!("index search got a value that is not {what}"))
}

pub(super) fn hash_item(env: &dyn TypeEnv, ty: TypeId, v: &Datum) -> Result<Vec<u8>> {
    Ok(pg_hash_bytes_extended(&encoded(env, ty, v)?, 0)?.to_be_bytes().to_vec())
}

/// The hash function of a user operator class applied to a non-NULL key or search value: the entry is
/// made from the integer it returns, as if that were the key.
pub(super) fn hashed_by(ex: &mut Executor, idx: &IndexDesc, column: usize, v: &Datum) -> Result<Datum> {
    let ty = idx.key_cols.get(column).map(|k| k.ty);
    let function = idx.support.get(column).and_then(Option::as_ref);
    let (Some(ty), Some(function)) = (ty, function) else {
        return Err(PgError::internal(format!("index \"{}\" has no hash function for key column {column}", idx.name)));
    };
    match call_operator(ex, function, std::slice::from_ref(v), &[ty], TypeId::INT4)? {
        Datum::Null => Err(PgError::internal(format!("function {} returned NULL", function.proc))),
        hash => Ok(hash),
    }
}

/// Element type of the array type `ty` (or of the array under a domain).
pub(super) fn element_type(env: &dyn TypeEnv, ty: TypeId) -> Result<TypeId> {
    let info = registry::type_info(env, registry::base_type(env, ty.oid))?;
    Ok(TypeId::of(info.elem))
}

pub(super) fn elements(v: &Datum) -> Result<&[Datum]> {
    match v {
        Datum::Array(a) => Ok(&a.items),
        _ => Err(unexpected("an array")),
    }
}

/// Tagged item of an object key or of a string that is an array element: `?` looks for both.
pub(super) fn json_key(env: &dyn TypeEnv, s: &str) -> Result<Vec<u8>> {
    tagged(env, b'K', TypeId::TEXT, &Datum::text(s))
}

pub(super) fn tagged(env: &dyn TypeEnv, tag: u8, ty: TypeId, v: &Datum) -> Result<Vec<u8>> {
    let mut out = vec![tag];
    keycodec::encode_value(env, &KeyColumn::asc(ty), v, &mut out)?;
    Ok(out)
}

/// Tagged item of a scalar that is not a key.
pub(super) fn json_scalar(env: &dyn TypeEnv, j: &Jsonb) -> Result<Vec<u8>> {
    match j {
        Jsonb::Null => Ok(vec![b'N']),
        Jsonb::Bool(b) => Ok(vec![if *b { b'T' } else { b'F' }]),
        Jsonb::Number(n) => tagged(env, b'M', TypeId::NUMERIC, &Datum::Numeric(n.clone())),
        Jsonb::String(s) => tagged(env, b'S', TypeId::TEXT, &Datum::text(s)),
        Jsonb::Array(_) | Jsonb::Object(_) => Err(unexpected("a jsonb scalar")),
    }
}

/// Items of `jsonb_ops`. A scalar document counts as an array with one element.
fn json_items(env: &dyn TypeEnv, j: &Jsonb, is_element: bool, out: &mut Items, cut: &mut bool) -> Result<()> {
    match j {
        Jsonb::Array(a) => a.iter().try_for_each(|e| json_items(env, e, true, out, cut)),
        Jsonb::Object(o) => o.iter().try_for_each(|(k, v)| {
            add(out, json_key(env, k)?, cut)?;
            json_items(env, v, false, out, cut)
        }),
        Jsonb::String(s) if is_element => add(out, json_key(env, s)?, cut),
        scalar => add(out, json_scalar(env, scalar)?, cut),
    }
}

/// Item of `jsonb_path_ops` for a scalar below the object keys whose hash is `path`.
pub(super) fn json_path_item(env: &dyn TypeEnv, scalar: &Jsonb, path: u64) -> Result<Vec<u8>> {
    Ok(pg_hash_bytes_extended(&json_scalar(env, scalar)?, path)?.to_be_bytes().to_vec())
}

/// Items of `jsonb_path_ops`; `path` is the hash of the object keys above `j`.
fn json_paths(env: &dyn TypeEnv, j: &Jsonb, path: u64, out: &mut Items) -> Result<()> {
    match j {
        Jsonb::Array(a) => a.iter().try_for_each(|e| json_paths(env, e, path, out)),
        Jsonb::Object(o) => o.iter().try_for_each(|(k, v)| {
            let below = pg_hash_bytes_extended(&json_key(env, k)?, path)?;
            json_paths(env, v, below, out)
        }),
        scalar => {
            out.insert(json_path_item(env, scalar, path)?);
            Ok(())
        }
    }
}

/// Items of the non-NULL key `v` of type `ty`, and whether one was shortened. Empty when it has none.
pub(super) fn items_of(env: &dyn TypeEnv, rule: KeyRule, ty: TypeId, v: &Datum) -> Result<(Items, bool)> {
    let mut out = Items::new();
    let mut cut = false;
    match (rule, v) {
        (KeyRule::Hash, _) => {
            out.insert(hash_item(env, ty, v)?);
        }
        (KeyRule::Scan, _) => {
            out.insert(PRESENT.to_vec());
        }
        (KeyRule::GinArray, _) => {
            let elem = element_type(env, ty)?;
            for e in elements(v)? {
                add(&mut out, encoded(env, elem, e)?, &mut cut)?;
            }
        }
        (KeyRule::GinJsonb, Datum::Jsonb(j)) => json_items(env, j, true, &mut out, &mut cut)?,
        (KeyRule::GinJsonbPath, Datum::Jsonb(j)) => json_paths(env, j, 0, &mut out)?,
        (KeyRule::GinJsonb | KeyRule::GinJsonbPath, _) => return Err(unexpected("a jsonb document")),
        (KeyRule::TsVector, Datum::TsVector(v)) => {
            for lexeme in v.lexemes() {
                add(&mut out, tagged(env, b'L', TypeId::TEXT, &Datum::text(&lexeme.word))?, &mut cut)?;
            }
        }
        (KeyRule::TsVector, _) => return Err(unexpected("a tsvector")),
        (KeyRule::Ordered | KeyRule::Compared | KeyRule::HashBy | KeyRule::MinMax | KeyRule::MinMaxMulti | KeyRule::Bloom, _) => return Err(PgError::internal("key rule without entries")),
    }
    Ok((out, cut))
}

/// Entry keys of row `rowid`.
fn entry_keys(ex: &mut Executor, idx: &IndexDesc, rowid: u64, keys: &[Datum]) -> Result<BTreeSet<Vec<u8>>> {
    let mut out = BTreeSet::new();
    for (column, v) in keys.iter().enumerate() {
        let rule = rule(idx, column)?;
        let hash = match rule {
            KeyRule::HashBy if !v.is_null() => Some(hashed_by(ex, idx, column, v)?),
            _ => None,
        };
        if let Some(Some(check)) = idx.checks.get(column) {
            check_key(*check, v)?;
        }
        let env: &dyn TypeEnv = &ex.cx.se.env;
        let (mut items, _) = match v {
            Datum::Null if rule == KeyRule::Scan => (Items::from([ABSENT.to_vec()]), false),
            Datum::Null => continue,
            _ if hash.is_some() => items_of(env, KeyRule::Hash, TypeId::INT4, hash.as_ref().unwrap_or(v))?,
            _ => items_of(env, rule, idx.key_cols[column].ty, v)?,
        };
        if items.is_empty() {
            items.insert(EMPTY.to_vec());
        }
        let prefix = column_prefix(idx, column)?;
        out.extend(items.iter().map(|item| entry_key(&prefix, item, rowid)));
    }
    Ok(out)
}

/// What the compress function of the key's operator class would refuse.
fn check_key(check: KeyCheck, key: &Datum) -> Result<()> {
    let KeyCheck::IntArray { most } = check;
    let Some(array) = key.as_array() else { return Ok(()) };
    if array.has_nulls() {
        return Err(PgError::new(SqlState::NULL_VALUE_NOT_ALLOWED, "array must not contain nulls"));
    }
    let Some(most) = most else { return Ok(()) };
    let distinct: BTreeSet<i32> = array.items.iter().filter_map(|d| if let Datum::Int4(n) = d { Some(*n) } else { None }).collect();
    if distinct.len() > most {
        return Err(PgError::new(
            SqlState::PROGRAM_LIMIT_EXCEEDED,
            format!("input array is too big ({most} maximum allowed, {} current), use gist__intbig_ops opclass instead", distinct.len()),
        ));
    }
    Ok(())
}

pub(super) fn column_prefix(idx: &IndexDesc, column: usize) -> Result<Vec<u8>> {
    let column = u8::try_from(column).map_err(|_| PgError::internal(format!("key column {column} is out of range")))?;
    let mut out = index_prefix(idx.oid).to_vec();
    out.push(column);
    Ok(out)
}

pub(super) fn entry_key(prefix: &[u8], item: &[u8], rowid: u64) -> Vec<u8> {
    [prefix, item, &rowid.to_be_bytes()].concat()
}

// ---------------------------------------------------------------------------------- maintenance

/// The entries of row `rowid`. Those of the first key column of a GiST or SP-GiST index, one per row, also hold
/// what an index-only scan returns.
fn entries_of(ex: &mut Executor, idx: &IndexDesc, rowid: u64, keys: &[Datum], row: &[Datum]) -> Result<BTreeMap<Vec<u8>, Vec<u8>>> {
    let entries = entry_keys(ex, idx, rowid, keys)?;
    let holds = idx.rules.first() == Some(&KeyRule::Scan);
    let first = column_prefix(idx, 0)?;
    let mut out = BTreeMap::new();
    for key in entries {
        let value = if holds && key.starts_with(&first) {
            index_key::method_entry_value(idx, rowid, keys, row)?
        } else {
            entry_value(rowid).to_vec()
        };
        out.insert(key, value);
    }
    Ok(out)
}

/// The keys of a row in the index, and the row.
pub(super) type Indexed<'r> = (&'r [Datum], &'r [Datum]);

pub(super) fn row_entries(ex: &mut Executor, idx: &IndexDesc, rowid: u64, (keys, row): Indexed) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    Ok(entries_of(ex, idx, rowid, keys, row)?.into_iter().collect())
}

pub(super) fn insert(ex: &mut Executor, idx: &IndexDesc, rowid: u64, (keys, row): Indexed) -> Result<()> {
    let entries = entries_of(ex, idx, rowid, keys, row)?;
    add_pending(ex, idx, entries.keys());
    for (key, value) in entries {
        ex.txn().put_fresh(&key, &value)?;
    }
    Ok(())
}

pub(super) fn delete(ex: &mut Executor, idx: &IndexDesc, rowid: u64, keys: &[Datum]) -> Result<()> {
    for key in entry_keys(ex, idx, rowid, keys)? {
        ex.txn().delete_without_existence_read(&key)?;
    }
    Ok(())
}

pub(super) fn update(
    ex: &mut Executor,
    idx: &IndexDesc,
    rowid: u64,
    old: Option<Indexed>,
    new: Option<Indexed>,
) -> Result<()> {
    let mut entries = |indexed: Option<Indexed>| match indexed {
        Some((keys, row)) => entries_of(ex, idx, rowid, keys, row),
        None => Ok(BTreeMap::new()),
    };
    let (old, new) = (entries(old)?, entries(new)?);
    // PG's new row version adds all its entries, unless it is a heap-only one. Whether it is depends on the room on
    // its page when no indexed column changed; such an update adds nothing here.
    if old != new {
        add_pending(ex, idx, new.keys());
    }
    for key in old.keys().filter(|key| !new.contains_key(*key)) {
        ex.txn().delete(key)?;
    }
    for (key, value) in new.iter().filter(|(key, value)| old.get(*key) != Some(*value)) {
        ex.txn().put(key, value)?;
    }
    Ok(())
}

/// The index tuples of `keys` go on the pending list of GIN index `idx` while `fastupdate` is on.
fn add_pending<'k>(ex: &mut Executor, idx: &IndexDesc, keys: impl Iterator<Item = &'k Vec<u8>>) {
    if idx.method != IndexMethod::Gin || !bool_option(&idx.options, "fastupdate", true) {
        return;
    }
    // A key is [index oid] [key column] [item] [rowid]; the tuple is a header of 8 bytes and the item.
    let around = index_prefix(idx.oid).len() + 1 + 8;
    let sizes: Vec<u64> = keys.map(|key| (8 + key.len().saturating_sub(around) as u64).next_multiple_of(8)).collect();
    let limit = match int_option(&idx.options, "gin_pending_list_limit", -1) {
        -1 => ex.cx.se.guc.get("gin_pending_list_limit").and_then(|v| bytes(&v)).map_or(4 << 20, |b| b as u64),
        kb => u64::try_from(kb).unwrap_or(0).saturating_mul(1024),
    };
    ex.txn().pending_list(idx.oid, &mut |list| list.add(&sizes, limit));
}

/// Merge the pending list of `idx` and return the pages it had.
pub(super) fn clean_pending(ex: &mut Executor, idx: Oid) -> u64 {
    let mut pages = 0;
    ex.txn().pending_list(idx, &mut |list| pages = std::mem::take(list).pages);
    pages
}

pub(super) fn build(ex: &mut Executor, td: &TableDesc, idx: &IndexDesc) -> Result<u64> {
    let mut cursor = HeapCursor::new(td.oid);
    let (mut rows, mut ticks) = (0u64, 0u32);
    while let Some((rowid, row)) = cursor.next(ex, td, None)? {
        ex.tick(&mut ticks)?;
        if let Some(keys) = keys_of(ex, idx, &row)? {
            insert(ex, idx, rowid, (&keys, &row))?;
            rows += 1;
        }
    }
    // The rows the build put in the index are not on the pending list.
    clean_pending(ex, idx.oid);
    Ok(rows)
}

/// Every row of a GiST or SP-GiST index, with the columns its entries hold.
pub(crate) struct HeldRows {
    prefix: Vec<u8>,
    batch: std::vec::IntoIter<(Vec<u8>, Vec<u8>)>,
    last_key: Option<Vec<u8>>,
    done: bool,
}

impl HeldRows {
    pub fn of(idx: &IndexDesc) -> Result<HeldRows> {
        if super::rule(idx, 0)? != KeyRule::Scan {
            return Err(PgError::internal(format!("the entries of index \"{}\" do not hold its columns", idx.name)));
        }
        Ok(HeldRows { prefix: column_prefix(idx, 0)?, batch: Vec::new().into_iter(), last_key: None, done: false })
    }

    /// Restrict the scan to only non-NULL (`present == true`) or only NULL (`present == false`) entries of column 0.
    pub(crate) fn for_presence(idx: &IndexDesc, present: bool) -> Result<HeldRows> {
        if super::rule(idx, 0)? != KeyRule::Scan {
            return Err(PgError::internal(format!("the entries of index \"{}\" do not hold its columns", idx.name)));
        }
        let mut prefix = column_prefix(idx, 0)?;
        prefix.extend_from_slice(if present { &PRESENT } else { &ABSENT });
        Ok(HeldRows { prefix, batch: Vec::new().into_iter(), last_key: None, done: false })
    }

    /// Row id and value (`index_key::method_entry_row`) of the next entry.
    pub fn next(&mut self, ex: &Executor) -> Result<Option<(u64, Vec<u8>)>> {
        loop {
            if let Some((key, value)) = self.batch.next() {
                let rowid = rowid_of_entry_value(&value)?;
                self.last_key = Some(key);
                return Ok(Some((rowid, value)));
            }
            if self.done {
                return Ok(None);
            }
            ex.check_interrupts()?;
            let upper = prefix_upper_bound(&self.prefix);
            let from = self.last_key.as_deref().map_or(Bound::Included(self.prefix.as_slice()), Bound::Excluded);
            let batch = query_scan(ex, from, upper.as_deref().map_or(Bound::Unbounded, Bound::Excluded), SCAN_BATCH)?;
            self.done = batch.len() < SCAN_BATCH;
            self.batch = batch.into_iter();
        }
    }
}
