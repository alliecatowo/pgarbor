//! Index entry layout and key-interval arithmetic (lease EXE-03, north-star). ON-DISK FORMAT
//! (amendment `pgarbor-exec-01-unique-null-entries`, extends ARCHITECTURE §4).
//!
//! ## Entry layout (btree indexes; frozen v1)
//! ```text
//! entry key   := [index oid u32 BE] [keycodec::encode_key(key columns)] [rowid u64 BE]?   -- suffix rules below
//! entry value := rowid u64 BE (8 bytes) [tuple::encode_row(stored columns)]?
//! ```
//! * The key columns are encoded with `pgarbor_types::keycodec` using `IndexDesc::key_cols`
//!   (type, DESC, NULLS FIRST/LAST).
//! * The rowid is always present, and scans read it from the VALUE.
//! * **Stored columns** (amendment `exec-index-stored-columns`) let an index-only scan answer without the
//!   table: the key columns from the first one on that the key bytes do not lead back to
//!   (`keycodec::reproduces`), then the INCLUDE columns. An expression key is stored as NULL, since no
//!   scan reads it. Without any such column the value ends after the rowid. So does an entry written
//!   before the amendment, whose row has to be fetched.
//! * **Non-unique index**: the rowid SUFFIX is always appended (distinct entries per row).
//! * **Unique index, no NULL among the key columns, or `nulls_not_distinct`**: NO suffix. The key
//!   itself is unique: a point `get` on `[oid][encoded key]` is the uniqueness probe.
//! * **Unique index with a NULL key column and not `nulls_not_distinct`** (NULLs are distinct in a
//!   unique index): the rowid SUFFIX is appended so equal-looking NULL keys of different rows do not
//!   collide. Such entries are never uniqueness conflicts.
//! * **Unique index of a DEFERRABLE constraint**: until its recheck ran, a row whose key another row may
//!   have too is stored with the rowid SUFFIX (`index_maint`, "Deferrable unique indexes"). Never
//!   committed.
//! * **Partial index**: a row gets an entry only if the predicate evaluates to TRUE.
//! * Expression keys are evaluated over the full table row.
//!   Because keycodec bodies are prefix-free, `[oid][enc(values)]` is a PREFIX of exactly the entries
//!   with those key values (with or without suffix): equality scans use prefix range scans.
//!
//! ## Interval arithmetic for scans
//! Per column tag bytes (never inverted by DESC): NULL = `0x00` if `nulls_first` else `0xFF`;
//! non-NULL = `0x80` followed by the (DESC-inverted) body. Hence the non-NULL region of a column
//! after prefix `P` is `[P ++ 0x80, P ++ 0x81)`. [`interval_for_bounds`] converts SQL-level bounds to a
//! byte interval:
//! * equality prefix `eq` (k values) -> `P = [oid] ++ enc(eq)`;
//! * no range: `[P, upper_bound(P))`;
//! * range on column k with `lower`/`upper` SQL bounds `(value, inclusive)`; for an ASCENDING column
//!   `lower` is the start and `upper` the end side; for a DESCENDING column the byte order is
//!   mirrored: SQL `col >= x` (lower) is the byte END side (`<= enc(x)` region), SQL `col <= x` the
//!   START side. Inclusive vs exclusive: inclusive start = `Included(P ++ enc(x))`, exclusive start =
//!   `Included(upper_bound(P ++ enc(x)))` (skips every entry having that value, suffix included);
//!   inclusive end = `Excluded(upper_bound(P ++ enc(x)))`, exclusive end = `Excluded(P ++ enc(x))`.
//! * a missing side is bounded by the non-NULL region (`P ++ 0x80` as start, `upper_bound(P ++ 0x80)`
//!   as end) because a range predicate never matches NULL.
//!   `upper_bound(x)` = `pgarbor_common::kv::prefix_upper_bound` (smallest key greater than all keys
//!   with prefix `x`).
use std::ops::Bound;

use pgarbor_catalog::model::IndexMethod;
use pgarbor_common::kv::prefix_upper_bound;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::compare::not_distinct;
use pgarbor_types::context::TypeEnv;
use pgarbor_types::keycodec::{self, KeyColumn};
use pgarbor_types::physical::{index_tuple_size, StoredColumn};
use pgarbor_types::tid::rowid_text;
use pgarbor_types::varlena::Compression;
use pgarbor_types::{tuple, Datum};

use crate::eval;
use crate::runtime::Executor;
use crate::tabledesc::{IdxKeyDesc, IndexDesc, TableDesc};

/// A computed index entry for one row.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct EntryKey {
    /// The full entry key (module docs), including the rowid suffix when applicable.
    pub key: Vec<u8>,
    /// `[oid][enc(values)]` prefix when the entry takes part in uniqueness checking (unique index
    /// whose key has no NULL, or `nulls_not_distinct`); `None` when it can never conflict.
    pub probe: Option<Vec<u8>>,
    /// The evaluated key column values (for `Key (a)=(1)` details).
    pub values: Vec<Datum>,
    /// The entry value: the rowid and the stored columns (module docs).
    pub value: Vec<u8>,
}

/// `[oid]` prefix of every key of index `oid`.
pub fn index_prefix(oid: Oid) -> [u8; 4] {
    oid.to_be_bytes()
}

/// Entry value for `rowid`, without stored columns.
pub fn entry_value(rowid: u64) -> [u8; 8] {
    rowid.to_be_bytes()
}

/// How many leading key columns of an index an entry's key bytes lead back to.
fn reproduced(env: &dyn TypeEnv, key_cols: &[KeyColumn]) -> usize {
    key_cols.iter().take_while(|c| keycodec::reproduces(env, c)).count()
}

/// The value of the entry of row `rowid` with these key and INCLUDE values (module docs).
fn entry_value_of(env: &dyn TypeEnv, idx: &IndexDesc, rowid: u64, keys: &[Datum], includes: Vec<Datum>) -> Result<Vec<u8>> {
    let mut value = entry_value(rowid).to_vec();
    let from = reproduced(env, &idx.key_cols);
    let later = idx.keys.iter().zip(keys).skip(from);
    if includes.is_empty() && later.clone().all(|(k, _)| k.column.is_none()) {
        return Ok(value);
    }
    let mut stored: Vec<Datum> = later.map(|(k, v)| if k.column.is_some() { v.clone() } else { Datum::Null }).collect();
    stored.extend(includes);
    value.extend(tuple::encode_row(&stored)?);
    Ok(value)
}

/// The value of the entry of row `rowid` in an index whose key bytes say nothing about the value (GiST, SP-GiST): the
/// keys the method can return (`IndexDesc::returned`; NULL for the others), then the INCLUDE columns. Like PostgreSQL,
/// an index-only scan does not work on what does not fit an index tuple: such an entry has the row id alone.
pub(crate) fn method_entry_value(idx: &IndexDesc, rowid: u64, keys: &[Datum], row: &[Datum]) -> Result<Vec<u8>> {
    let mut value = entry_value(rowid).to_vec();
    if idx.include.is_empty() && !idx.returned.contains(&true) {
        return Ok(value);
    }
    let kept = |(i, k): (usize, &IdxKeyDesc)| k.column.is_some() && idx.returned.get(i) == Some(&true);
    let mut held: Vec<Datum> = idx
        .keys
        .iter()
        .enumerate()
        .zip(keys)
        .map(|(k, v)| if kept(k) { v.clone() } else { Datum::Null })
        .collect();
    held.extend(include_values(idx, row)?);
    let bytes = tuple::encode_row(&held)?;
    if bytes.len() <= MAX_INDEX_TUPLE_SIZE {
        value.extend(bytes);
    }
    Ok(value)
}

/// The columns of a table row of `width` values that an entry made by [`method_entry_value`] holds, with NULL for the
/// others. `None` when the entry has the row id alone.
pub(crate) fn method_entry_row(idx: &IndexDesc, value: &[u8], width: usize) -> Result<Option<Vec<Datum>>> {
    let Some(bytes) = value.get(8..).filter(|b| !b.is_empty()) else { return Ok(None) };
    let values = tuple::decode_row(bytes)?;
    if values.len() != idx.keys.len() + idx.include.len() {
        return Err(PgError::corruption(format!("an entry of index \"{}\" does not have its stored columns", idx.name)));
    }
    let mut row = vec![Datum::Null; width];
    let returned = idx.returned.iter().copied().chain(std::iter::repeat(true));
    for ((k, v), _) in idx.keys.iter().chain(&idx.include).zip(values).zip(returned).filter(|(_, returned)| *returned) {
        let Some(attnum) = k.column else { continue };
        let slot = usize::try_from(attnum - 1).ok().and_then(|i| row.get_mut(i));
        *slot.ok_or_else(|| PgError::internal(format!("index column {attnum} is outside a table row of {width} values")))? = v;
    }
    Ok(Some(row))
}

/// The columns of a table row of `width` values that the entry `(key, value)` of `idx` holds, with NULL for
/// the others. `None` when the entry was written without its stored columns.
pub fn entry_row(env: &dyn TypeEnv, idx: &IndexDesc, key: &[u8], value: &[u8], width: usize) -> Result<Option<Vec<Datum>>> {
    let mut row = vec![Datum::Null; width];
    let mut set = |column: Option<i16>, v: Datum| -> Result<()> {
        let Some(attnum) = column else { return Ok(()) };
        let slot = usize::try_from(attnum - 1).ok().and_then(|i| row.get_mut(i));
        *slot.ok_or_else(|| PgError::internal(format!("index column {attnum} is outside a table row of {width} values")))? = v;
        Ok(())
    };
    let from = reproduced(env, &idx.key_cols);
    let mut rest = key.get(4..).ok_or_else(|| PgError::corruption("invalid key of an index entry"))?;
    for (k, col) in idx.keys.iter().zip(&idx.key_cols).take(from) {
        set(k.column, keycodec::decode_value(env, col, &mut rest)?)?;
    }
    if idx.include.is_empty() && idx.keys.iter().skip(from).all(|k| k.column.is_none()) {
        return Ok(Some(row));
    }
    let values = match value.get(8..) {
        Some(bytes) if !bytes.is_empty() => tuple::decode_row(bytes)?,
        _ => return Ok(None),
    };
    if values.len() != idx.keys.len() - from + idx.include.len() {
        return Err(PgError::corruption(format!("an entry of index \"{}\" does not have its stored columns", idx.name)));
    }
    for (k, v) in idx.keys.iter().skip(from).chain(&idx.include).zip(values) {
        set(k.column, v)?;
    }
    Ok(Some(row))
}

/// `probe` with the suffix of row `rowid`: the entry of a row that does not own its key in a deferrable
/// unique index (`index_maint`).
pub fn with_rowid(probe: &[u8], rowid: u64) -> Vec<u8> {
    let mut key = Vec::with_capacity(probe.len() + 8);
    key.extend_from_slice(probe);
    key.extend_from_slice(&rowid.to_be_bytes());
    key
}

/// Set in the rowid of an entry that the index was built with: PostgreSQL keeps those of equal keys in one
/// posting list, which a backward scan returns in ascending row order.
const BUILT: u8 = 0x80;

/// Whether two values of one key of `idx` say the same, however they got there.
pub(crate) fn same_entry(idx: &IndexDesc, a: &[u8], b: &[u8]) -> bool {
    let marked = !crate::index_method::handles(idx);
    a == b || marked && a.get(1..) == b.get(1..) && a.first().map(|x| x & !BUILT) == b.first().map(|x| x & !BUILT)
}

/// Marks the value of an entry written by an index build.
pub fn mark_built(value: &mut [u8]) {
    if let Some(first) = value.first_mut() {
        *first |= BUILT;
    }
}

/// Whether the entry `(key, value)` was built into a posting list, and the key without its rowid suffix.
pub fn posting<'k>(key: &'k [u8], value: &[u8]) -> Option<&'k [u8]> {
    value.first().filter(|b| *b & BUILT != 0)?;
    key.len().checked_sub(8).map(|end| &key[..end])
}

/// Whether PostgreSQL would deduplicate the entries of `idx` as it builds it (`_bt_allequalimage`).
pub fn deduplicates(env: &dyn TypeEnv, idx: &IndexDesc) -> bool {
    !idx.unique
        && idx.include.is_empty()
        && idx.key_cols.iter().all(|c| {
            !matches!(c.ty.oid, pgarbor_types::oids::FLOAT4 | pgarbor_types::oids::FLOAT8 | pgarbor_types::oids::NUMERIC | pgarbor_types::oids::JSONB) && keycodec::reproduces(env, c)
        })
}

/// The rowid of an entry value; XX001 `invalid index entry value` when it is too short to have one.
pub fn rowid_of_entry_value(v: &[u8]) -> Result<u64> {
    let (rowid, _) = v
        .split_first_chunk::<8>()
        .ok_or_else(|| PgError::corruption(format!("invalid index entry value of length {}", v.len())))?;
    Ok(u64::from_be_bytes(*rowid) & !(u64::from(BUILT) << 56))
}

/// Evaluate the key column values of `idx` over a full table row (`row[attnum-1]` for column keys,
/// `eval` for expression keys). Result length = `idx.keys.len()`.
pub fn index_values(ex: &mut Executor, idx: &IndexDesc, row: &[Datum]) -> Result<Vec<Datum>> {
    let mut out = Vec::with_capacity(idx.keys.len());
    for k in &idx.keys {
        let v = if let Some(expr) = &k.expr {
            eval::eval(ex, expr, row)?
        } else if let Some(attnum) = k.column {
            column_value(row, attnum)?
        } else {
            return Err(PgError::internal(format!(
                "index \"{}\" has a key with neither a column nor an expression",
                idx.name
            )));
        };
        out.push(v);
    }
    Ok(out)
}

/// Value of table column `attnum` (1-based) in a full table row.
fn column_value(row: &[Datum], attnum: i16) -> Result<Datum> {
    if attnum < 1 {
        return Err(PgError::internal(format!("invalid index key column number {attnum}")));
    }
    row.get(attnum as usize - 1).cloned().ok_or_else(|| {
        PgError::internal(format!("index key column {attnum} is outside a table row of {} values", row.len()))
    })
}

/// True when the row belongs in the index (no predicate, or the predicate is TRUE).
pub fn row_in_index(ex: &mut Executor, idx: &IndexDesc, row: &[Datum]) -> Result<bool> {
    match &idx.predicate {
        None => Ok(true),
        Some(pred) => Ok(eval::eval_bool3(ex, pred, row)? == Some(true)),
    }
}

/// The entry of `row` (stored at heap `rowid`) in `idx`, or `None` if a partial index excludes it
/// (module docs for the layout).
pub fn make_entry(ex: &mut Executor, idx: &IndexDesc, rowid: u64, row: &[Datum]) -> Result<Option<EntryKey>> {
    if !row_in_index(ex, idx, row)? {
        return Ok(None);
    }
    idx.check_usable()?;
    let values = index_values(ex, idx, row)?;
    if values.len() != idx.key_cols.len() {
        return Err(PgError::internal(format!(
            "index \"{}\" has {} key values but {} key columns",
            idx.name,
            values.len(),
            idx.key_cols.len()
        )));
    }
    let includes = include_values(idx, row)?;
    let has_null = values.iter().any(|v| v.is_null());
    // Unique key without a NULL (or NULLS NOT DISTINCT): the key itself is the uniqueness probe and
    // carries no rowid suffix. Everything else (non-unique, or unique with a NULL) gets the suffix.
    let own_key = idx.unique && (!has_null || idx.nulls_not_distinct);
    let env: &dyn TypeEnv = &ex.cx.se.env;
    let mut key = Vec::with_capacity(4 + 16 * values.len() + 8);
    key.extend_from_slice(&index_prefix(idx.oid));
    keycodec::encode_key(env, &idx.key_cols, &values, &mut key)?;
    let probe = if own_key { Some(key.clone()) } else { None };
    if !own_key {
        key.extend_from_slice(&rowid.to_be_bytes());
    }
    let value = entry_value_of(env, idx, rowid, &values, includes)?;
    Ok(Some(EntryKey { key, probe, values, value }))
}

/// An entry with a probe, made before its row had a rowid, as the entry of row `rowid`.
pub(crate) fn entry_for_row(mut entry: EntryKey, rowid: u64) -> EntryKey {
    if let Some(stored) = entry.value.first_chunk_mut::<8>() {
        *stored = entry_value(rowid);
    }
    entry
}

/// Values of the INCLUDE columns of `idx` over a full table row.
fn include_values(idx: &IndexDesc, row: &[Datum]) -> Result<Vec<Datum>> {
    let mut out = Vec::with_capacity(idx.include.len());
    for k in &idx.include {
        let attnum = k.column.ok_or_else(|| {
            PgError::internal(format!("index \"{}\" has an INCLUDE column without a table attnum", idx.name))
        })?;
        out.push(column_value(row, attnum)?);
    }
    Ok(out)
}

/// PG's index tuple size limit (`INDEX_SIZE_MASK`, enforced by `index_form_tuple`).
pub const MAX_INDEX_TUPLE_SIZE: usize = 8191;
/// The longest entry of a B-tree (`BTMaxItemSize`): three fit on a page.
pub const MAX_BTREE_ENTRY_SIZE: usize = 2704;
/// An entry whose stored form is shorter than this is within every limit.
const SURELY_SHORT: usize = 512;

/// Enforce PG's limits on the length of the entry for row `rowid`, which is about to be stored in `idx`.
/// PG forms the index tuple over EVERY index column, INCLUDE columns too, and compresses long values
/// first. `stored` is the length of the entry here.
pub(crate) fn check_entry_size(ex: &Executor, idx: &IndexDesc, rowid: u64, keys: &[Datum], row: &[Datum], stored: usize) -> Result<()> {
    // A hash index stores the hash codes of its keys. `stored` leaves out the INCLUDE values, which PG's
    // index tuple holds too, so an index with INCLUDE columns always takes the full calculation.
    if idx.include.is_empty() && (stored < SURELY_SHORT || idx.method == IndexMethod::Hash) {
        return Ok(());
    }
    let env = &ex.cx.se.env;
    let snap = env.snapshot();
    let table = snap.index(idx.oid).and_then(|i| snap.relation(i.table));
    let default = ex.se().guc.get("default_toast_compression").and_then(|name| Compression::from_name(&name)).unwrap_or_default();
    let columns: Vec<StoredColumn> = idx
        .keys
        .iter()
        .chain(&idx.include)
        .map(|key| {
            let column = key.column.and_then(|attnum| table?.columns.iter().find(|c| c.attnum == attnum));
            let compression = column.and_then(|c| c.compression).and_then(Compression::from_char).unwrap_or(default);
            StoredColumn { storage: column.and_then(|c| c.storage), compression, ..StoredColumn::from(key.ty) }
        })
        .collect();
    let mut values = keys.to_vec();
    values.extend(include_values(idx, row)?);
    let size = index_tuple_size(env, &columns, &values)?;
    if size > MAX_INDEX_TUPLE_SIZE {
        return Err(PgError::new(
            SqlState::PROGRAM_LIMIT_EXCEEDED,
            format!("index row requires {size} bytes, maximum size is {MAX_INDEX_TUPLE_SIZE}"),
        ));
    }
    if idx.method == IndexMethod::Btree && size > MAX_BTREE_ENTRY_SIZE {
        let schema = table.and_then(|t| snap.namespace(t.namespace)).map_or("", |n| n.name.as_str());
        let table = table.map_or("", |t| t.name.as_str());
        return Err(PgError::new(
            SqlState::PROGRAM_LIMIT_EXCEEDED,
            format!("index row size {size} exceeds btree version 4 maximum {MAX_BTREE_ENTRY_SIZE} for index \"{}\"", idx.name),
        )
        .with_detail(format!("Index row references tuple {} in relation \"{table}\".", rowid_text(rowid)?))
        .with_hint(
            "Values larger than 1/3 of a buffer page cannot be indexed.\nConsider a function index of an MD5 hash of \
             the value, or use full text indexing.",
        )
        .with_table(schema, table)
        .with_constraint(&idx.name));
    }
    Ok(())
}

impl EntryKey {
    /// [`check_entry_size`] before this entry of `row` is stored.
    pub fn check_size(&self, ex: &Executor, idx: &IndexDesc, rowid: u64, row: &[Datum]) -> Result<()> {
        check_entry_size(ex, idx, rowid, &self.values, row, self.key.len() + self.value.len())
    }
}

/// `[oid] ++ keycodec::encode_key(env, cols, values)` for a (possibly partial) list of leading key
/// values: the prefix shared by every entry with those leading values.
pub fn encode_prefix(env: &dyn TypeEnv, oid: Oid, cols: &[KeyColumn], values: &[Datum]) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(4 + 16 * values.len());
    out.extend_from_slice(&index_prefix(oid));
    keycodec::encode_key(env, cols, values, &mut out)?;
    Ok(out)
}

/// A byte interval over entry keys (`scan(start, end)`).
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyInterval {
    pub start: Bound<Vec<u8>>,
    pub end: Bound<Vec<u8>>,
}

/// SQL-level `(value, inclusive)` bound of [`interval_for_bounds`].
pub type SqlBound<'a> = Option<(&'a Datum, bool)>;

/// Byte interval of an index scan (module docs, "Interval arithmetic"). `eq` = values of the
/// leading equality columns, `lower`/`upper` constrain key column `eq.len()`. A NULL equality value
/// selects the NULL entries of its column (`IS NULL`; callers drop `=` conditions with a NULL operand).
/// A NULL range bound means the scan matches nothing: return `Ok(None)`.
pub fn interval_for_bounds(
    env: &dyn TypeEnv,
    oid: Oid,
    cols: &[KeyColumn],
    eq: &[Datum],
    lower: SqlBound,
    upper: SqlBound,
) -> Result<Option<KeyInterval>> {
    interval(env, oid, cols, eq, lower, upper, false)
}

/// [`interval_for_bounds`] for `IS NOT NULL` on key column `eq.len()`.
pub fn non_null_interval(env: &dyn TypeEnv, oid: Oid, cols: &[KeyColumn], eq: &[Datum]) -> Result<Option<KeyInterval>> {
    interval(env, oid, cols, eq, None, None, true)
}

fn interval(
    env: &dyn TypeEnv,
    oid: Oid,
    cols: &[KeyColumn],
    eq: &[Datum],
    lower: SqlBound,
    upper: SqlBound,
    not_null: bool,
) -> Result<Option<KeyInterval>> {
    if eq.len() > cols.len() {
        return Err(PgError::internal(format!(
            "index scan has {} equality values but {} key columns",
            eq.len(),
            cols.len()
        )));
    }
    if lower.is_some_and(|(v, _)| v.is_null()) || upper.is_some_and(|(v, _)| v.is_null()) {
        return Ok(None);
    }
    let mut prefix = Vec::with_capacity(4 + 16 * eq.len());
    prefix.extend_from_slice(&index_prefix(oid));
    keycodec::encode_key(env, &cols[..eq.len()], eq, &mut prefix)?;

    if lower.is_none() && upper.is_none() && !not_null {
        let end = match prefix_upper_bound(&prefix) {
            Some(e) => Bound::Excluded(e),
            None => Bound::Unbounded,
        };
        return Ok(Some(KeyInterval { start: Bound::Included(prefix), end }));
    }

    let k = eq.len();
    if k >= cols.len() {
        return Err(PgError::internal(format!(
            "index scan range on key column {} but the index has {} key columns",
            k + 1,
            cols.len()
        )));
    }
    let col = &cols[k];

    // Non-NULL region of column k after the prefix: [P ++ 0x80, P ++ 0x81). Tags are never inverted
    // by DESC, so this holds for both directions.
    let mut non_null_lo = prefix.clone();
    non_null_lo.push(0x80);
    let non_null_hi = match prefix_upper_bound(&non_null_lo) {
        Some(e) => Bound::Excluded(e),
        None => Bound::Unbounded,
    };

    // DESC mirrors the byte order: the SQL lower bound is the byte END side and vice versa.
    let (start_sql, end_sql) = if col.desc { (upper, lower) } else { (lower, upper) };

    let start = match start_sql {
        None => Bound::Included(non_null_lo),
        Some((x, inclusive)) => {
            let at = value_prefix(env, &prefix, col, x)?;
            if inclusive {
                Bound::Included(at)
            } else {
                match prefix_upper_bound(&at) {
                    Some(after) => Bound::Included(after),
                    // No key can follow every key of this value: nothing matches.
                    None => return Ok(None),
                }
            }
        }
    };
    let end = match end_sql {
        None => non_null_hi,
        Some((x, inclusive)) => {
            let at = value_prefix(env, &prefix, col, x)?;
            if inclusive {
                match prefix_upper_bound(&at) {
                    Some(after) => Bound::Excluded(after),
                    None => Bound::Unbounded,
                }
            } else {
                Bound::Excluded(at)
            }
        }
    };
    // An empty interval (start at or past end) matches nothing; scanning it would be an invalid range.
    if let (Bound::Included(s), Bound::Excluded(e)) = (&start, &end)
        && s >= e {
            return Ok(None);
        }
    Ok(Some(KeyInterval { start, end }))
}

/// `P ++ enc(x)` for column `col`: the prefix shared by every entry whose column value is `x`.
fn value_prefix(env: &dyn TypeEnv, prefix: &[u8], col: &KeyColumn, x: &Datum) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(prefix.len() + 16);
    out.extend_from_slice(prefix);
    keycodec::encode_value(env, col, x, &mut out)?;
    Ok(out)
}

/// Convenience used by DML: the heap rowid referenced by entry `(key, value)`.
pub fn entry_rowid(_key: &[u8], value: &[u8]) -> Result<u64> {
    rowid_of_entry_value(value)
}

/// Compare two evaluated key-value lists for index-key equality under unique semantics
/// (`compare::not_distinct` on each column; used to skip index maintenance when an UPDATE does not
/// change any key column).
pub fn same_key_values(env: &dyn TypeEnv, td: &TableDesc, idx: &IndexDesc, a: &[Datum], b: &[Datum]) -> Result<bool> {
    // The table description is not needed: key types come from the index itself.
    let _ = td;
    if a.len() != idx.keys.len() || b.len() != idx.keys.len() {
        return Err(PgError::internal(format!(
            "index \"{}\" key comparison over {} and {} values, expected {}",
            idx.name,
            a.len(),
            b.len(),
            idx.keys.len()
        )));
    }
    for (i, k) in idx.keys.iter().enumerate() {
        if !not_distinct(env, k.ty, &a[i], &b[i])? {
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(test)]
#[path = "index_key_tests.rs"]
mod tests;
