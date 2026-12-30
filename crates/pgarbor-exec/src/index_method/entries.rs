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

use super::jsonpath::{self, Need};
use super::tsquery;
use super::{keys_of, query_get, query_scan, rule, Bitmap, Search, SearchTest};
use crate::eval_call::call_operator;
use crate::index_key::{self, entry_value, index_prefix, rowid_of_entry_value};
use crate::rowstore::{HeapCursor, SCAN_BATCH};
use crate::runtime::Executor;
use crate::tabledesc::{IndexDesc, TableDesc};

/// Item of a key that has no items. `keycodec` tags are 0x00, 0x80 and 0xFF; the jsonb tags are letters.
const EMPTY: [u8; 1] = [0x01];
/// Items of [`KeyRule::Scan`]: a non-NULL key and a NULL key.
const PRESENT: [u8; 1] = [0x02];
const ABSENT: [u8; 1] = [0x03];
/// Longest item stored as is.
pub(super) const MAX_ITEM: usize = 512;

/// A set of items, each without its index and column prefix.
type Items = BTreeSet<Vec<u8>>;

/// What a condition asks of the items of a row.
#[derive(Debug, PartialEq)]
enum Query {
    /// No row can match.
    Nothing,
    /// Every row with a non-NULL key.
    Everything { recheck: bool },
    /// Rows with at least one of the items.
    Any { items: Items, recheck: bool },
    /// Rows with all of the items.
    All { items: Items, recheck: bool },
    /// Rows with the items a jsonpath or a tsquery requires, to be rechecked.
    Path(Need),
}

// ---------------------------------------------------------------------------------------- items

fn encoded(env: &dyn TypeEnv, ty: TypeId, v: &Datum) -> Result<Vec<u8>> {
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

fn unexpected(what: &str) -> PgError {
    PgError::internal(format!("index search got a value that is not {what}"))
}

fn hash_item(env: &dyn TypeEnv, ty: TypeId, v: &Datum) -> Result<Vec<u8>> {
    Ok(pg_hash_bytes_extended(&encoded(env, ty, v)?, 0)?.to_be_bytes().to_vec())
}

/// The hash function of a user operator class applied to a non-NULL key or search value: the entry is
/// made from the integer it returns, as if that were the key.
fn hashed_by(ex: &mut Executor, idx: &IndexDesc, column: usize, v: &Datum) -> Result<Datum> {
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
fn element_type(env: &dyn TypeEnv, ty: TypeId) -> Result<TypeId> {
    let info = registry::type_info(env, registry::base_type(env, ty.oid))?;
    Ok(TypeId::of(info.elem))
}

fn elements(v: &Datum) -> Result<&[Datum]> {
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
fn items_of(env: &dyn TypeEnv, rule: KeyRule, ty: TypeId, v: &Datum) -> Result<(Items, bool)> {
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

fn column_prefix(idx: &IndexDesc, column: usize) -> Result<Vec<u8>> {
    let column = u8::try_from(column).map_err(|_| PgError::internal(format!("key column {column} is out of range")))?;
    let mut out = index_prefix(idx.oid).to_vec();
    out.push(column);
    Ok(out)
}

fn entry_key(prefix: &[u8], item: &[u8], rowid: u64) -> Vec<u8> {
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

// --------------------------------------------------------------------------------------- search

/// The items a condition needs (strategy numbers: `pg_amop` of the GIN and hash families).
fn query_of(env: &dyn TypeEnv, rule: KeyRule, ty: TypeId, test: &SearchTest) -> Result<Query> {
    let unknown = || PgError::internal("index search with a condition its operator class does not answer");
    let (strategy, value) = match (rule, test) {
        (KeyRule::Scan, SearchTest::Op(..) | SearchTest::Null(_)) => {
            let item = if matches!(test, SearchTest::Null(true)) { ABSENT } else { PRESENT };
            return Ok(Query::All { items: Items::from([item.to_vec()]), recheck: true });
        }
        (KeyRule::Hash, SearchTest::Op(1, v)) => {
            return Ok(Query::All { items: Items::from([hash_item(env, ty, v)?]), recheck: true });
        }
        (KeyRule::Hash, SearchTest::AnyOf(1, values)) => {
            let items =
                values.iter().filter(|v| !v.is_null()).map(|v| hash_item(env, ty, v)).collect::<Result<Items>>()?;
            return Ok(Query::Any { items, recheck: true });
        }
        (KeyRule::GinArray | KeyRule::GinJsonb | KeyRule::GinJsonbPath | KeyRule::TsVector, SearchTest::Op(s, v)) => {
            (*s, v)
        }
        _ => return Err(unknown()),
    };
    let everything_or = |items: Items, recheck: bool| {
        if items.is_empty() {
            Query::Everything { recheck }
        } else {
            Query::All { items, recheck }
        }
    };
    match (rule, strategy) {
        (KeyRule::GinArray, 1..=4) => {
            let has_null = elements(value)?.iter().any(|e| e.is_null());
            let (mut items, cut) = items_of(env, rule, ty, value)?;
            let null_item = encoded(env, element_type(env, ty)?, &Datum::Null)?;
            Ok(match strategy {
                // `&&`: a NULL element equals nothing.
                1 => {
                    items.remove(&null_item);
                    Query::Any { items, recheck: cut }
                }
                // `@>`: a NULL element is in no array, the empty array is in every one.
                2 if has_null => Query::Nothing,
                2 => everything_or(items, cut),
                // `<@`: a row may have other elements too. The empty array is in every array.
                3 => {
                    items.remove(&null_item);
                    items.insert(EMPTY.to_vec());
                    Query::Any { items, recheck: true }
                }
                // `=`: NULL elements are equal, order and repeats are not in the index.
                _ => {
                    if items.is_empty() {
                        items.insert(EMPTY.to_vec());
                    }
                    Query::All { items, recheck: true }
                }
            })
        }
        // `@@` and `@@@`.
        (KeyRule::TsVector, 1 | 2) => match value {
            Datum::TsQuery(query) => Ok(match &query.root {
                None => Query::Nothing,
                Some(root) => tsquery::need(env, root)?.map_or(Query::Everything { recheck: true }, Query::Path),
            }),
            _ => Err(unexpected("a tsquery")),
        },
        (KeyRule::GinJsonb | KeyRule::GinJsonbPath, 7) => Ok(everything_or(items_of(env, rule, ty, value)?.0, true)),
        (KeyRule::GinJsonb | KeyRule::GinJsonbPath, 15 | 16) => {
            // A jsonpath value is its text.
            let Datum::Text(text) = value else { return Err(unexpected("a jsonpath")) };
            let path = pgarbor_types::jsonpath::parse(text)?;
            let by_path = rule == KeyRule::GinJsonbPath;
            let need = if strategy == 15 {
                jsonpath::exists(env, by_path, &path)?
            } else {
                jsonpath::matches(env, by_path, &path)?
            };
            Ok(need.map_or(Query::Everything { recheck: true }, Query::Path))
        }
        (KeyRule::GinJsonb, 9) => match value {
            Datum::Text(s) => {
                Ok(Query::All { items: Items::from([bounded(json_key(env, s)?)?.0]), recheck: true })
            }
            _ => Err(unexpected("text")),
        },
        (KeyRule::GinJsonb, 10 | 11) => {
            let mut items = Items::new();
            for e in elements(value)? {
                match e {
                    Datum::Null => {}
                    Datum::Text(s) => {
                        items.insert(bounded(json_key(env, s)?)?.0);
                    }
                    _ => return Err(unexpected("text")),
                }
            }
            Ok(if strategy == 10 { Query::Any { items, recheck: true } } else { everything_or(items, true) })
        }
        _ => Err(unknown()),
    }
}

pub(super) fn search(ex: &mut Executor, idx: &IndexDesc, conds: &[Search]) -> Result<Bitmap> {
    let mut found: Option<Bitmap> = None;
    for c in conds {
        if found.as_ref().is_some_and(Bitmap::is_empty) {
            break;
        }
        let mut rule = rule(idx, c.column)?;
        let hashed;
        let mut test = &c.test;
        if rule == KeyRule::HashBy {
            hashed = hash_test(ex, idx, c.column, test)?;
            test = &hashed;
            rule = KeyRule::Hash;
        }
        let rows = match test {
            SearchTest::AnyOf(strategy, values) if rule != KeyRule::Hash => {
                // GiST and SP-GiST read the same entries whatever the value is.
                let values = if rule == KeyRule::Scan { values.get(..1).unwrap_or_default() } else { values };
                let mut any = Bitmap::default();
                for v in values {
                    any = any.union(&search_one(ex, idx, c.column, rule, &SearchTest::Op(*strategy, v.clone()))?);
                }
                any
            }
            test => search_one(ex, idx, c.column, rule, test)?,
        };
        found = Some(match found {
            Some(f) => f.intersect(&rows),
            None => rows,
        });
    }
    let mut bitmap = found.unwrap_or_default();
    if idx.method == IndexMethod::Gin
        && let Some(limit) = ex.cx.se.guc.get("gin_fuzzy_search_limit").and_then(|v| v.parse::<i64>().ok())
        && limit > 0
        && let Ok(cap) = usize::try_from(limit)
    {
        bitmap.truncate_rows(cap);
    }
    Ok(bitmap)
}

/// `test` with each value replaced by its hash ([`hashed_by`]).
fn hash_test(ex: &mut Executor, idx: &IndexDesc, column: usize, test: &SearchTest) -> Result<SearchTest> {
    Ok(match test {
        SearchTest::Op(strategy, v) => SearchTest::Op(*strategy, hashed_by(ex, idx, column, v)?),
        SearchTest::AnyOf(strategy, values) => {
            let mut hashes = Vec::with_capacity(values.len());
            for v in values.iter().filter(|v| !v.is_null()) {
                hashes.push(hashed_by(ex, idx, column, v)?);
            }
            SearchTest::AnyOf(*strategy, hashes)
        }
        SearchTest::Null(null) => SearchTest::Null(*null),
    })
}

/// Rows whose key passes one condition with a single value (or `= ANY` on a hash index).
fn search_one(ex: &mut Executor, idx: &IndexDesc, column: usize, rule: KeyRule, test: &SearchTest) -> Result<Bitmap> {
    let ty = match self::rule(idx, column)? {
        KeyRule::HashBy => TypeId::INT4,
        _ => idx.key_cols.get(column).map(|k| k.ty).ok_or_else(|| {
            PgError::internal(format!("index \"{}\" has no key column {column}", idx.name))
        })?,
    };
    let query = query_of(&ex.cx.se.env, rule, ty, test)?;
    let prefix = column_prefix(idx, column)?;
    Ok(match query {
        Query::Nothing => Bitmap::default(),
        Query::Everything { recheck } => {
            // Entries are in item order here, so a row comes up once per item.
            let mut ids = Posting::open(ex, prefix)?.rest(ex)?;
            ids.sort_unstable();
            Bitmap::from_sorted(ids, recheck)
        }
        Query::Any { items, recheck } => {
            let mut ids = Vec::new();
            for item in &items {
                ids.append(&mut Posting::open(ex, [prefix.as_slice(), item].concat())?.rest(ex)?);
            }
            ids.sort_unstable();
            Bitmap::from_sorted(ids, recheck)
        }
        Query::All { items, recheck } => Bitmap::from_sorted(rows_with_all(ex, &prefix, &items)?, recheck),
        Query::Path(need) => rows_with(ex, &prefix, &need)?,
    })
}

/// Rows with the items `need` asks for, all to be rechecked.
fn rows_with(ex: &mut Executor, prefix: &[u8], need: &Need) -> Result<Bitmap> {
    match need {
        Need::Item(item) => {
            let ids = Posting::open(ex, [prefix, item.as_slice()].concat())?.rest(ex)?;
            Ok(Bitmap::from_sorted(ids, true))
        }
        Need::Prefix(item) => {
            // The entries of one item after another, so a row can come up several times.
            let mut ids = Posting::open(ex, [prefix, item.as_slice()].concat())?.rest(ex)?;
            ids.sort_unstable();
            ids.dedup();
            Ok(Bitmap::from_sorted(ids, true))
        }
        Need::Any(parts) => parts.iter().try_fold(Bitmap::default(), |all, p| Ok(all.union(&rows_with(ex, prefix, p)?))),
        Need::All(parts) => {
            let items: Items = parts.iter().filter_map(|p| if let Need::Item(i) = p { Some(i.clone()) } else { None }).collect();
            let mut found = match items.is_empty() {
                true => None,
                false => Some(Bitmap::from_sorted(rows_with_all(ex, prefix, &items)?, true)),
            };
            for p in parts.iter().filter(|p| !matches!(p, Need::Item(_))) {
                if found.as_ref().is_some_and(Bitmap::is_empty) {
                    break;
                }
                let rows = rows_with(ex, prefix, p)?;
                found = Some(found.map_or_else(|| rows.clone(), |f| f.intersect(&rows)));
            }
            Ok(found.unwrap_or_default())
        }
    }
}

/// Rowids that have every item, ascending. Starts from an item with few rows and looks the others up
/// row by row; reads the lists side by side when every item is common.
fn rows_with_all(ex: &mut Executor, prefix: &[u8], items: &Items) -> Result<Vec<u64>> {
    let mut lists = Vec::with_capacity(items.len());
    for item in items {
        lists.push((item, Posting::open(ex, [prefix, item.as_slice()].concat())?));
    }
    lists.sort_by_key(|(_, p)| (!p.done, p.rows.len()));
    let mut lists = lists.into_iter();
    let Some((_, first)) = lists.next() else { return Ok(Vec::new()) };
    let probe = first.done;
    let mut ids = first.rest(ex)?;
    for (item, list) in lists {
        if ids.is_empty() {
            break;
        }
        if probe {
            let mut kept = Vec::with_capacity(ids.len());
            for id in ids {
                if query_get(ex, &entry_key(prefix, item, id))?.is_some() {
                    kept.push(id);
                }
            }
            ids = kept;
        } else {
            let other = list.rest(ex)?;
            let mut at = 0;
            ids.retain(|id| {
                while other.get(at).is_some_and(|o| o < id) {
                    at += 1;
                }
                other.get(at) == Some(id)
            });
        }
    }
    Ok(ids)
}

/// Rowids of the entries under a key prefix, read in batches.
struct Posting {
    prefix: Vec<u8>,
    rows: Vec<u64>,
    last_key: Option<Vec<u8>>,
    /// `rows` holds the whole list.
    done: bool,
}

impl Posting {
    /// Read the first batch.
    fn open(ex: &Executor, prefix: Vec<u8>) -> Result<Posting> {
        let mut p = Posting { prefix, rows: Vec::new(), last_key: None, done: false };
        p.read(ex)?;
        Ok(p)
    }

    fn read(&mut self, ex: &Executor) -> Result<()> {
        ex.check_interrupts()?;
        let upper = prefix_upper_bound(&self.prefix);
        let batch = query_scan(
            ex,
            self.last_key.as_deref().map_or(Bound::Included(self.prefix.as_slice()), Bound::Excluded),
            upper.as_deref().map_or(Bound::Unbounded, Bound::Excluded),
            SCAN_BATCH,
        )?;
        self.done = batch.len() < SCAN_BATCH;
        for (_, v) in &batch {
            self.rows.push(rowid_of_entry_value(v)?);
        }
        self.last_key = batch.into_iter().last().map(|(k, _)| k);
        Ok(())
    }

    /// The whole list.
    fn rest(mut self, ex: &Executor) -> Result<Vec<u64>> {
        while !self.done {
            self.read(ex)?;
        }
        Ok(self.rows)
    }
}
