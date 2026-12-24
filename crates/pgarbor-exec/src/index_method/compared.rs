//! btree indexes with a key in the order of a user comparison function
//! (`pgarbor_catalog::index_am::KeyRule::Compared`).
//!
//! ## Layout (ON-DISK FORMAT)
//! ```text
//! entry key   := [index oid u32 BE] [rowid u64 BE]
//! entry value := [rowid u64 BE] [tuple::encode_row(key values)]
//! ```
//! Byte order cannot stand for the order of an arbitrary function, so the entries are kept in row
//! order and carry their keys. A search compares every entry with its bounds and puts the entries it
//! keeps in index order, all with support function 1 of each key's operator class (keys with a builtin
//! class use the key encoding). The heap is read only for the rows found. A search therefore calls the
//! function once per entry, where PostgreSQL's tree calls it a logarithmic number of times.
//!
//! ## Uniqueness
//! Keys are equal when the function returns 0. Two such keys can have different bytes, so a key lock on
//! the bytes cannot keep two writers apart. The protocol is that of `exclusion`: checks of a unique index
//! are serialized by a lock on the index prefix, held only while one looks, and compare the latest
//! committed entries and the keys other transactions have written but not committed, which each
//! announces once its check has passed. A writer that deletes a row or changes its key holds the
//! entry's key until it ends. Nobody waits for another transaction while holding the index lock, so
//! only writers of equal keys wait for each other. An ON CONFLICT probe that finds nothing keeps the
//! lock until the insert has been checked.
use std::cmp::Ordering;
use std::ops::Bound;

use pgarbor_catalog::index_am::KeyRule;
use pgarbor_common::kv::prefix_upper_bound;
use pgarbor_common::{PgError, Result};
use pgarbor_core::locks::LockMode;
use pgarbor_core::WaitPolicy;
use pgarbor_types::context::TypeEnv;
use pgarbor_types::keycodec::{self, KeyColumn};
use pgarbor_types::{tuple, Datum, TypeId};

use super::{keys_of, query_scan};
use crate::error;
use crate::eval_call::call_operator;
use crate::exclusion;
use crate::index_key::{self, entry_value, index_prefix, rowid_of_entry_value};
use crate::rowstore::{HeapCursor, SCAN_BATCH};
use crate::runtime::Executor;
use pgarbor_types::compare::try_sort_by;
use crate::tabledesc::{IndexDesc, TableDesc};
use crate::txn::LatestRead;

/// One index entry.
#[derive(Clone, Debug)]
pub(crate) struct Entry {
    pub rowid: u64,
    pub keys: Vec<Datum>,
}

/// Bounds of a search, in the terms of an index scan: the values the leading columns may equal (NULL
/// for `IS NULL`), then a range `(value, inclusive)` on the next column.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Bounds<'a> {
    pub eq: &'a [Vec<Datum>],
    pub lower: Option<&'a (Datum, bool)>,
    pub upper: Option<&'a (Datum, bool)>,
    /// The next column must not be NULL.
    pub not_null: bool,
}

fn entry_key(idx: &IndexDesc, rowid: u64) -> Vec<u8> {
    [&index_prefix(idx.oid)[..], &rowid.to_be_bytes()].concat()
}

/// The key of the entry of row `rowid`, as [`entry`] would make it, if the index holds one for `row`. Unlike
/// [`entry`] this builds no value, so an oversized row, which no write stores, does not fail here.
pub(super) fn entry_keys(ex: &mut Executor, idx: &IndexDesc, rowid: u64, row: &[Datum]) -> Result<Vec<Vec<u8>>> {
    if index_key::row_in_index(ex, idx, row)? {
        Ok(vec![entry_key(idx, rowid)])
    } else {
        Ok(Vec::new())
    }
}

pub(crate) fn decode(value: &[u8]) -> Result<Entry> {
    let (rowid, keys) = value
        .split_at_checked(8)
        .ok_or_else(|| PgError::corruption(format!("invalid index entry value of length {}", value.len())))?;
    Ok(Entry { rowid: rowid_of_entry_value(rowid)?, keys: tuple::decode_row(keys)? })
}

/// Key and value of the entry of row `rowid`, whose key values are `keys`.
pub(super) fn entry(ex: &Executor, idx: &IndexDesc, rowid: u64, row: &[Datum], keys: &[Datum]) -> Result<(Vec<u8>, Vec<u8>)> {
    let value = [&entry_value(rowid)[..], &tuple::encode_row(keys)?].concat();
    index_key::check_entry_size(ex, idx, rowid, keys, row, value.len())?;
    Ok((entry_key(idx, rowid), value))
}

fn store(ex: &mut Executor, idx: &IndexDesc, rowid: u64, row: &[Datum], keys: &[Datum], fresh: bool) -> Result<()> {
    let (key, value) = entry(ex, idx, rowid, row, keys)?;
    if value.get(8..).is_some_and(|encoded| tuple::has_stamps(keys, encoded)) {
        ex.txn().note_composite_versions();
    }
    if fresh {
        ex.txn().put_fresh(&key, &value)
    } else {
        ex.txn().put(&key, &value)
    }
}

/// How many entries [`probe`] looks among for the search path of a new key, so that a write costs the same
/// however large the index is.
const PROBE_ENTRIES: usize = 64;

/// Call the comparison function on a new key, so that a key it rejects fails the write, as descending
/// PostgreSQL's tree does. A unique index compares every entry ([`find_equal`]); another one compares
/// those a binary search for the new entry's place visits among the first [`PROBE_ENTRIES`] in row order,
/// which in an index no larger than that are the ones PostgreSQL visits on a tree of one page.
fn probe(ex: &mut Executor, idx: &IndexDesc, rowid: u64, keys: &[Datum]) -> Result<()> {
    if (idx.unique && can_conflict(idx, keys)) || keys.first().is_none_or(Datum::is_null) {
        return Ok(());
    }
    let prefix = index_prefix(idx.oid);
    let upper = prefix_upper_bound(&prefix);
    let mut last: Option<Vec<u8>> = None;
    let mut entries = Vec::new();
    // Comparing with NULL calls nothing, so NULLs alone are no sample.
    let mut has_key = false;
    let mut ticks = 0u32;
    loop {
        let lower = last.as_deref().map_or(Bound::Included(&prefix[..]), Bound::Excluded);
        let batch = ex.txn().latest_scan_vec(lower, upper.as_deref().map_or(Bound::Unbounded, Bound::Excluded), PROBE_ENTRIES)?;
        for (_, value) in &batch {
            ex.tick(&mut ticks)?;
            let entry = decode(value)?;
            let keyed = entry.keys.first().is_some_and(|k| !k.is_null());
            if entries.len() < PROBE_ENTRIES || (keyed && !has_key) {
                has_key |= keyed;
                entries.push(entry);
            }
        }
        if batch.len() < PROBE_ENTRIES || (entries.len() >= PROBE_ENTRIES && has_key) {
            break;
        }
        last = batch.into_iter().last().map(|(k, _)| k);
    }
    while !entries.is_empty() {
        let (below, middle, above) = split_at_median(ex, idx, entries)?;
        let order = compare_keys(ex, idx, keys, &middle.keys)?.then(rowid.cmp(&middle.rowid));
        entries = if order == Ordering::Less { below } else { above };
    }
    Ok(())
}

/// The entry in the middle of the index order of `entries`, with those before and after it. The entries
/// are stored in row order, so this selects without sorting them and compares only stored keys.
fn split_at_median(ex: &mut Executor, idx: &IndexDesc, mut entries: Vec<Entry>) -> Result<(Vec<Entry>, Entry, Vec<Entry>)> {
    let mut rank = entries.len() / 2;
    let (mut below, mut above) = (Vec::new(), Vec::new());
    let mut ticks = 0u32;
    loop {
        // The middle one in row order is the median when rows were inserted in key order.
        if entries.is_empty() {
            return Err(PgError::internal(format!("no median in index \"{}\"", idx.name)));
        }
        let pivot = entries.remove(entries.len() / 2);
        let (mut less, mut greater) = (Vec::new(), Vec::new());
        for entry in entries {
            ex.tick(&mut ticks)?;
            let order = compare_keys(ex, idx, &entry.keys, &pivot.keys)?.then(entry.rowid.cmp(&pivot.rowid));
            if order == Ordering::Less { less.push(entry) } else { greater.push(entry) }
        }
        match rank.cmp(&less.len()) {
            Ordering::Less => {
                above.push(pivot);
                above.append(&mut greater);
                entries = less;
            }
            Ordering::Greater => {
                rank -= less.len() + 1;
                below.append(&mut less);
                below.push(pivot);
                entries = greater;
            }
            Ordering::Equal => {
                below.append(&mut less);
                above.append(&mut greater);
                return Ok((below, pivot, above));
            }
        }
    }
}

pub(super) fn insert(ex: &mut Executor, idx: &IndexDesc, rowid: u64, row: &[Datum]) -> Result<()> {
    match keys_of(ex, idx, row)? {
        Some(keys) => {
            probe(ex, idx, rowid, &keys)?;
            store(ex, idx, rowid, row, &keys, true)
        }
        None => Ok(()),
    }
}

pub(super) fn delete(ex: &mut Executor, idx: &IndexDesc, rowid: u64, old_row: &[Datum]) -> Result<()> {
    if index_key::row_in_index(ex, idx, old_row)? {
        ex.txn().delete_without_existence_read(&entry_key(idx, rowid))?;
    }
    Ok(())
}

pub(super) fn update(ex: &mut Executor, idx: &IndexDesc, rowid: u64, old_row: &[Datum], new_row: &[Datum]) -> Result<()> {
    match keys_of(ex, idx, new_row)? {
        Some(keys) => {
            probe(ex, idx, rowid, &keys)?;
            store(ex, idx, rowid, new_row, &keys, false)
        }
        None => delete(ex, idx, rowid, old_row),
    }
}

/// Whether both images of a row have the same entry.
pub(crate) fn unchanged(ex: &mut Executor, idx: &IndexDesc, old_row: &[Datum], new_row: &[Datum]) -> Result<bool> {
    let (old, new) = (keys_of(ex, idx, old_row)?, keys_of(ex, idx, new_row)?);
    let encoded = |keys: Option<Vec<Datum>>| keys.map(|k| tuple::encode_row(&k)).transpose();
    Ok(encoded(old)? == encoded(new)?)
}

/// Fill the index from the rows of the table; 23505 when a unique index would hold equal keys.
pub(super) fn build(ex: &mut Executor, td: &TableDesc, idx: &IndexDesc) -> Result<u64> {
    let mut cursor = HeapCursor::new(td.oid);
    let mut ticks = 0u32;
    let mut entries = Vec::new();
    while let Some((rowid, row)) = cursor.next(ex, td, None)? {
        ex.tick(&mut ticks)?;
        if let Some(keys) = keys_of(ex, idx, &row)? {
            store(ex, idx, rowid, &row, &keys, false)?;
            entries.push(Entry { rowid, keys });
        }
    }
    let count = entries.len() as u64;
    // Sorting also calls the comparison function for a plain index, so that its errors are reported
    // by the statement that builds the index.
    sort(ex, idx, &mut entries)?;
    if idx.unique {
        for pair in entries.windows(2) {
            let [a, b] = pair else { continue };
            if can_conflict(idx, &a.keys) && equal(ex, idx, &a.keys, &b.keys)? {
                return Err(crate::index_maint::duplicate_key(ex, td, idx, &b.keys)?);
            }
        }
    }
    Ok(count)
}

// ------------------------------------------------------------------------------------ comparison

/// Order of two non-NULL values of key column `column` in the operator class, before DESC.
fn compare_values(ex: &mut Executor, idx: &IndexDesc, column: usize, a: &Datum, b: &Datum) -> Result<Ordering> {
    let KeyColumn { ty, collation, .. } = idx.key_cols.get(column).copied().ok_or_else(|| {
        PgError::internal(format!("index \"{}\" has no key column {column}", idx.name))
    })?;
    let Some(function) = idx.support.get(column).and_then(Option::as_ref) else {
        let env: &dyn TypeEnv = &ex.cx.se.env;
        let encoded = |v: &Datum| {
            let mut out = Vec::new();
            keycodec::encode_value(env, &KeyColumn::asc(ty).collated(collation), v, &mut out).map(|()| out)
        };
        return Ok(encoded(a)?.cmp(&encoded(b)?));
    };
    match call_operator(ex, function, &[a.clone(), b.clone()], &[ty, ty], TypeId::INT4)? {
        Datum::Int4(n) => Ok(n.cmp(&0)),
        Datum::Null => Err(PgError::internal(format!("function {} returned NULL", function.proc))),
        _ => Err(PgError::internal(format!("comparison function {} did not return an integer", function.proc))),
    }
}

/// Order of two values of key column `column` in the index: DESC and the place of NULLs applied.
fn compare_column(ex: &mut Executor, idx: &IndexDesc, column: usize, a: &Datum, b: &Datum) -> Result<Ordering> {
    let (desc, nulls_first) = idx.key_cols.get(column).map_or((false, false), |k| (k.desc, k.nulls_first));
    let null_side = if nulls_first { Ordering::Less } else { Ordering::Greater };
    Ok(match (a.is_null(), b.is_null()) {
        (true, true) => Ordering::Equal,
        (true, false) => null_side,
        (false, true) => null_side.reverse(),
        (false, false) => {
            let order = compare_values(ex, idx, column, a, b)?;
            if desc { order.reverse() } else { order }
        }
    })
}

fn compare_keys(ex: &mut Executor, idx: &IndexDesc, a: &[Datum], b: &[Datum]) -> Result<Ordering> {
    for (column, (x, y)) in a.iter().zip(b).enumerate() {
        let order = compare_column(ex, idx, column, x, y)?;
        if order != Ordering::Equal {
            return Ok(order);
        }
    }
    Ok(Ordering::Equal)
}

fn equal(ex: &mut Executor, idx: &IndexDesc, a: &[Datum], b: &[Datum]) -> Result<bool> {
    Ok(compare_keys(ex, idx, a, b)? == Ordering::Equal)
}

/// Index order; equal keys keep the order of their rows.
fn sort(ex: &mut Executor, idx: &IndexDesc, entries: &mut Vec<Entry>) -> Result<()> {
    try_sort_by(entries, |a, b| compare_keys(ex, idx, &a.keys, &b.keys))
}

// ---------------------------------------------------------------------------------------- search

/// Whether `keys` lies within the bounds.
fn within(ex: &mut Executor, idx: &IndexDesc, keys: &[Datum], bounds: &Bounds<'_>) -> Result<bool> {
    for (column, values) in bounds.eq.iter().enumerate() {
        let Some(key) = keys.get(column) else { return Ok(false) };
        let mut found = false;
        for v in values {
            if compare_column(ex, idx, column, key, v)? == Ordering::Equal {
                found = true;
                break;
            }
        }
        if !found {
            return Ok(false);
        }
    }
    let column = bounds.eq.len();
    if bounds.not_null && keys.get(column).is_none_or(Datum::is_null) {
        return Ok(false);
    }
    for (bound, side) in [(bounds.lower, Ordering::Greater), (bounds.upper, Ordering::Less)] {
        let Some((value, inclusive)) = bound else { continue };
        let Some(key) = keys.get(column).filter(|k| !k.is_null()) else { return Ok(false) };
        let order = compare_values(ex, idx, column, key, value)?;
        if order != side && !(*inclusive && order == Ordering::Equal) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The entries within `bounds` that the running query sees, in index order.
pub(crate) fn search(ex: &mut Executor, idx: &IndexDesc, bounds: &Bounds<'_>) -> Result<Vec<Entry>> {
    idx.check_usable()?;
    let prefix = index_prefix(idx.oid);
    let upper = prefix_upper_bound(&prefix);
    let mut last: Option<Vec<u8>> = None;
    let mut found = Vec::new();
    let mut ticks = 0u32;
    loop {
        let lower = last.as_deref().map_or(Bound::Included(&prefix[..]), Bound::Excluded);
        let batch = query_scan(ex, lower, upper.as_deref().map_or(Bound::Unbounded, Bound::Excluded), SCAN_BATCH)?;
        for (_, value) in &batch {
            ex.tick(&mut ticks)?;
            let entry = decode(value)?;
            if within(ex, idx, &entry.keys, bounds)? {
                found.push(entry);
            }
        }
        if batch.len() < SCAN_BATCH {
            break;
        }
        last = batch.into_iter().last().map(|(k, _)| k);
    }
    sort(ex, idx, &mut found)?;
    Ok(found)
}

// ------------------------------------------------------------------------------------ uniqueness

/// Whether another row may not have an equal key: NULLs are distinct unless NULLS NOT DISTINCT.
fn can_conflict(idx: &IndexDesc, keys: &[Datum]) -> bool {
    idx.nulls_not_distinct || !keys.iter().any(Datum::is_null)
}

/// The key of the lock that serializes the writers of a unique index.
pub(crate) fn lock_key(idx: &IndexDesc) -> Vec<u8> {
    index_prefix(idx.oid).to_vec()
}

/// Whether two images of a row have keys that conflict with each other.
pub(crate) fn same_key(ex: &mut Executor, idx: &IndexDesc, a: &[Datum], b: &[Datum]) -> Result<bool> {
    let Some(a) = keys_of(ex, idx, a)?.filter(|k| can_conflict(idx, k)) else { return Ok(false) };
    match keys_of(ex, idx, b)? {
        Some(b) => equal(ex, idx, &a, &b),
        None => Ok(false),
    }
}

/// Take the lock [`find_equal`] needs for `row`, unless that means waiting: then its key.
pub(crate) fn lock_busy(ex: &mut Executor, idx: &IndexDesc, row: &[Datum]) -> Result<Option<Vec<u8>>> {
    if !keys_of(ex, idx, row)?.is_some_and(|k| can_conflict(idx, &k)) {
        return Ok(None);
    }
    let prefix = index_prefix(idx.oid);
    let read = ex.txn().lock_and_read_latest(&prefix, LockMode::ForUpdate, WaitPolicy::NoWait)?;
    Ok(matches!(read, LatestRead::NotAvailable).then(|| prefix.to_vec()))
}

/// What one look for an equal key found.
pub(crate) enum Look {
    Clear,
    /// The entry of another row with an equal key, and the key values looked for.
    Conflict(Entry, Vec<Datum>),
    /// The unfinished writer of such an entry decides: wait for this key and look again.
    Wait(Vec<u8>),
}

/// Whether an entry that [`look`] found equal counts for the probe.
pub(crate) enum Count {
    Yes,
    No,
    /// Only the unfinished transaction that writes this key decides: wait for it, then look again.
    Undecided(Vec<u8>),
}

/// Lock the unique index and look for the entry of a row other than `own` with the key of `row`. The
/// lock is still held on return; give it up before waiting for [`Look::Wait`].
pub(crate) fn look(ex: &mut Executor, idx: &IndexDesc, own: Option<u64>, row: &[Datum]) -> Result<Look> {
    look_that(ex, idx, own, row, &mut |_, _, _, _| Ok(Count::Yes))
}

/// [`look`] among the entries `counts` accepts.
fn look_that(
    ex: &mut Executor,
    idx: &IndexDesc,
    own: Option<u64>,
    row: &[Datum],
    counts: &mut dyn FnMut(&mut Executor, &[u8], &[u8], u64) -> Result<Count>,
) -> Result<Look> {
    let Some(keys) = keys_of(ex, idx, row)?.filter(|k| can_conflict(idx, k)) else { return Ok(Look::Clear) };
    let prefix = index_prefix(idx.oid);
    ex.txn().lock_and_read_latest(&prefix, LockMode::ForUpdate, WaitPolicy::Block)?;
    // The pending keys first: one committed in between is then found by the scan.
    let pending = exclusion::announcer(ex, idx, |ex, other| equal(ex, idx, &decode(other)?.keys, &keys))?;
    if let Some(writer) = pending {
        return Ok(Look::Wait(writer));
    }
    let upper = prefix_upper_bound(&prefix);
    let mut last: Option<Vec<u8>> = None;
    let mut ticks = 0u32;
    'scan: loop {
        let batch = ex.txn().latest_scan_vec(
            last.as_deref().map_or(Bound::Included(&prefix[..]), Bound::Excluded),
            upper.as_deref().map_or(Bound::Unbounded, Bound::Excluded),
            SCAN_BATCH,
        )?;
        for (key, value) in &batch {
            ex.tick(&mut ticks)?;
            let entry = decode(value)?;
            if Some(entry.rowid) == own || !equal(ex, idx, &entry.keys, &keys)? {
                continue;
            }
            if !ex.txn().wait_for_key(key, WaitPolicy::NoWait)? {
                return Ok(Look::Wait(key.clone()));
            }
            // The writer may have committed between the scan and the look at its lock.
            let range = Bound::Included(key.as_slice());
            if ex.txn().latest_scan_vec(range, range, 1)?.first().is_some_and(|(_, now)| now == value) {
                match counts(ex, key, value, entry.rowid)? {
                    Count::Yes => return Ok(Look::Conflict(entry, keys)),
                    Count::No => continue,
                    Count::Undecided(writer) => return Ok(Look::Wait(writer)),
                }
            }
            // It did: scan again.
            last = None;
            continue 'scan;
        }
        if batch.len() < SCAN_BATCH {
            return Ok(Look::Clear);
        }
        last = batch.into_iter().last().map(|(k, _)| k);
    }
}

/// [`look`] until no unfinished writer is in the way, and give up the index lock.
pub(crate) fn find_equal(
    ex: &mut Executor,
    idx: &IndexDesc,
    own: Option<u64>,
    row: &[Datum],
) -> Result<Option<(Entry, Vec<Datum>)>> {
    find_equal_that(ex, idx, own, row, &mut |_, _, _, _| Ok(Count::Yes))
}

/// [`find_equal`] among the entries `counts` accepts, given key, value and row of each. Waits for the
/// unfinished writers that decide.
pub(crate) fn find_equal_that(
    ex: &mut Executor,
    idx: &IndexDesc,
    own: Option<u64>,
    row: &[Datum],
    counts: &mut dyn FnMut(&mut Executor, &[u8], &[u8], u64) -> Result<Count>,
) -> Result<Option<(Entry, Vec<Datum>)>> {
    let mut ticks = 0u32;
    loop {
        ex.tick(&mut ticks)?;
        match find_equal_once(ex, idx, own, row, None, counts)? {
            Look::Clear => return Ok(None),
            Look::Conflict(entry, keys) => return Ok(Some((entry, keys))),
            Look::Wait(writer) => {
                ex.txn().wait_for_key(&writer, WaitPolicy::Block)?;
            }
        }
    }
}

/// One look of [`find_equal_that`], which does not wait: [`Look::Wait`] is returned with the index lock
/// given up, so that the caller may wait after it has let go of what it holds. `adds` is the entry of row
/// `own` that the caller has yet to store, if the index does not have it.
pub(crate) fn find_equal_once(
    ex: &mut Executor,
    idx: &IndexDesc,
    own: Option<u64>,
    row: &[Datum],
    adds: Option<&[u8]>,
    counts: &mut dyn FnMut(&mut Executor, &[u8], &[u8], u64) -> Result<Count>,
) -> Result<Look> {
    let found = look_that(ex, idx, own, row, counts)?;
    if let Look::Clear = found {
        // Before the lock goes: the next check must see these keys.
        if let Some(rowid) = own {
            publish(ex, idx, rowid, adds)?;
        }
    }
    ex.txn().release_key(&index_prefix(idx.oid))?;
    Ok(found)
}

/// Let other transactions' checks see the entry of row `rowid`, whose keys have just passed this one's.
fn publish(ex: &mut Executor, idx: &IndexDesc, rowid: u64, adds: Option<&[u8]>) -> Result<()> {
    let value = match adds {
        Some(value) => value.to_vec(),
        None => {
            let Some(value) = ex.txn().get(&entry_key(idx, rowid))? else { return Ok(()) };
            value
        }
    };
    if !can_conflict(idx, &decode(&value)?.keys) {
        return Ok(());
    }
    exclusion::announce_row(ex, idx.oid, rowid, &value)
}

/// 23505 if the stored row `rowid` has the key of another row.
pub(crate) fn check_unique(ex: &mut Executor, td: &TableDesc, idx: &IndexDesc, rowid: u64, row: &[Datum]) -> Result<()> {
    match find_equal(ex, idx, Some(rowid), row)? {
        Some((_, keys)) => Err(crate::index_maint::taken_key(ex, td, idx, &keys)?),
        None => Ok(()),
    }
}

impl IndexDesc {
    /// Whether the index data is that of this module instead of the ordered keys of `index_key`.
    pub fn is_compared(&self) -> bool {
        self.rules.contains(&KeyRule::Compared)
    }
}
