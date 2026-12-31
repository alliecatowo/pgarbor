//! Sizes PostgreSQL would give to stored values, rows and pages (amendment
//! `pgarbor-types-physical-size`).
//!
//! PGArbor stores rows in its own format. Several visible results are defined by PostgreSQL's heap
//! format all the same: `pg_stats.avg_width`, `pg_class.relpages`, the sequential-scan cost that is
//! computed from it, and which rows a `TABLESAMPLE` block holds. This module computes those numbers
//! from the values themselves: varlena headers and alignment, the heap tuple header with its null
//! bitmap, and line pointers on 8 kB pages.
//!
//! Values of rows above the TOAST target are compressed and moved out of the row as PostgreSQL does it,
//! with the bytes PostgreSQL would store ([`varlena`]). A type whose bytes are not known there counts as
//! one that does not compress.
use crate::context::TypeEnv;
use crate::datum::{Datum, TypeId};
use crate::oids;
use crate::varlena::{self, Compression};
use pgarbor_common::{Oid, PgError, Result};

#[path = "physical_size.rs"]
mod size;
#[path = "physical_layout.rs"]
mod layout;

pub use layout::{btree_dedup_pages, btree_pages, FreeSpaceLayout, HeapLayout};
pub use size::{stored_size, value_size};
use size::{header_size, stored_size_of};

/// `BLCKSZ`.
pub const PAGE_SIZE: usize = 8192;
/// `SizeOfPageHeaderData`.
pub const PAGE_HEADER: usize = 24;
/// `sizeof(ItemIdData)`.
pub const LINE_POINTER: usize = 4;
/// `SizeofHeapTupleHeader`, before the null bitmap.
pub const TUPLE_HEADER: usize = 23;
/// `TOAST_TUPLE_THRESHOLD` = `TOAST_TUPLE_TARGET`.
const TOAST_THRESHOLD: usize = 2032;
/// `TOAST_TUPLE_TARGET_MAIN` (one tuple per page).
const TOAST_TARGET_MAIN: usize = PAGE_SIZE - max_align(PAGE_HEADER + LINE_POINTER);
/// `TOAST_POINTER_SIZE`.
const TOAST_POINTER: usize = 18;
/// `VARHDRSZ`: a full varlena length word.
const VARHDRSZ: usize = 4;
/// Longest value (header excluded) that can take a 1-byte varlena header.
const MAX_SHORT: usize = 126;

/// `n` rounded up to a multiple of `align` (a power of two).
pub const fn align_up(n: usize, align: usize) -> usize {
    (n + align - 1) & !(align - 1)
}

/// `MAXALIGN`.
pub const fn max_align(n: usize) -> usize {
    align_up(n, 8)
}

const fn align_bytes(align: u8) -> usize {
    match align {
        b'c' => 1,
        b's' => 2,
        b'd' => 8,
        _ => 4,
    }
}

/// Storage properties of a type (`typlen`, `typalign`, `typstorage`), domains resolved.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Shape {
    pub(crate) len: i16,
    pub(crate) align: usize,
    storage: u8,
}

impl Shape {
    pub(crate) fn of(env: &dyn TypeEnv, oid: Oid) -> Result<Shape> {
        let info = env.type_info(oid).ok_or_else(|| PgError::internal(format!("cache lookup failed for type {oid}")))?;
        Ok(Shape { len: info.len, align: align_bytes(info.align), storage: info.storage })
    }
}

fn shape(env: &dyn TypeEnv, oid: Oid) -> Result<Shape> {
    Shape::of(env, oid)
}

/// A column as rows are stored: its type and `attstorage`, `None` for the `typstorage` of the type.
#[derive(Clone, Copy, Debug)]
pub struct StoredColumn {
    pub ty: TypeId,
    pub storage: Option<u8>,
    /// How a value of the row is compressed if it has to be.
    pub compression: Compression,
    /// The value of the row arrives compressed, from the row version it is copied from.
    pub compressed: bool,
    /// The value of the row is out of line already, by PostgreSQL's decision when it wrote the row: its
    /// pointer stays, whatever the size of the row.
    pub pinned: bool,
    /// `toast_tuple_target` of the table: how short a row that is too long is made.
    pub toast_target: Option<u16>,
}

impl From<TypeId> for StoredColumn {
    fn from(ty: TypeId) -> StoredColumn {
        StoredColumn { ty, storage: None, compression: Compression::default(), compressed: false, pinned: false, toast_target: None }
    }
}

struct MeasuredAttr {
    shape: Shape,
    compression: Compression,
    size: usize,
    packed: bool,
    /// The compressed content, if the value is compressed.
    compressed: Option<Vec<u8>>,
    /// Out of line already: its pointer stays.
    pinned: bool,
    /// Bytes the value takes in the TOAST table, if it is there, and how many of the row's values were
    /// moved there before it.
    external: Option<(usize, usize)>,
}

impl MeasuredAttr {
    /// Compress the value in the row, if that makes it smaller.
    fn compress(&mut self, env: &dyn TypeEnv, value: &Datum) -> Result<()> {
        if let Some(compressed) = varlena::content(env, value)?.and_then(|c| self.compression.compress(&c)) {
            self.size = compressed.len() + VARHDRSZ;
            self.packed = false;
            self.compressed = Some(compressed);
        }
        Ok(())
    }

    /// Move the value to the TOAST table and leave a pointer in the row.
    fn move_out(&mut self, before: usize) {
        self.external = Some((self.size - if self.packed { 1 } else { VARHDRSZ }, before));
        self.size = TOAST_POINTER;
        self.packed = true;
    }
}

/// A value of so many bytes always stays in its row, uncompressed.
pub const NEVER_MOVED: usize = max_align(TOAST_POINTER);

/// How many values are in the TOAST table.
fn moved_out(attrs: &[Option<MeasuredAttr>]) -> usize {
    attrs.iter().flatten().filter(|a| a.external.is_some()).count()
}

/// `TOAST_MAX_CHUNK_SIZE`: bytes of a value in one row of a TOAST table.
pub const TOAST_CHUNK: usize = 1996;

/// Lengths of the TOAST table rows that hold `bytes` bytes of a value: a tuple header, `chunk_id`,
/// `chunk_seq` and `chunk_data` with a four-byte length.
pub fn chunk_tuples(bytes: usize) -> impl Iterator<Item = usize> {
    (0..bytes.div_ceil(TOAST_CHUNK)).map(move |i| max_align(TUPLE_HEADER) + 8 + VARHDRSZ + (bytes - i * TOAST_CHUNK).min(TOAST_CHUNK))
}

/// Length of a full row of a TOAST table.
pub const FULL_CHUNK_TUPLE: usize = max_align(TUPLE_HEADER) + 8 + VARHDRSZ + TOAST_CHUNK;

/// How a row keeps the value of one column.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StoredValue {
    /// Its bytes in the row with their header, or in the TOAST table without (`pg_column_size`).
    pub size: usize,
    /// For a value in the TOAST table, how many values of the row were stored there before it.
    pub external: Option<usize>,
    /// The length word and the compressed bytes, for a compressed value.
    pub compressed: Option<Vec<u8>>,
}

/// `heap_compute_data_size` over already measured attributes.
fn data_size(attrs: &[Option<MeasuredAttr>]) -> usize {
    attrs.iter().flatten().fold(0, |at, a| {
        // A varlena with a 1-byte header or an out-of-line pointer is not aligned. Compressed
        // inline values still have a four-byte aligned header, even when very small.
        (if a.packed { at } else { align_up(at, a.shape.align) }) + a.size
    })
}

fn measure(env: &dyn TypeEnv, columns: &[impl Copy + Into<StoredColumn>], row: &[Datum]) -> Result<Vec<Option<MeasuredAttr>>> {
    columns.iter().zip(row).map(|(column, d)| match d {
        Datum::Null => Ok(None),
        d => {
            let StoredColumn { ty, storage, compression, compressed: arrives_compressed, pinned, .. } = (*column).into();
            // A dropped attribute of a composite value has no type left and reads as null.
            if ty.oid == 0 {
                return Ok(None);
            }
            let mut shape = shape(env, ty.oid)?;
            let size = stored_size_of(env, ty, d)?;
            // The header follows the type: a query forms the row before it knows the column.
            let packed = shape.len == -1 && size <= MAX_SHORT + 1 && shape.storage != b'p';
            shape.storage = storage.unwrap_or(shape.storage);
            let mut attr = MeasuredAttr { shape, compression, size, packed, compressed: None, pinned, external: None };
            if arrives_compressed {
                attr.compress(env, d)?;
            }
            Ok(Some(attr))
        }
    }).collect()
}

/// `toast_tuple_try_compression` over the widest attributes of one storage class while the tuple is
/// over the TOAST target. The EXTENDED pass also visits EXTERNAL attributes, which cannot shrink, and
/// moves a value that alone exceeds the data budget out of line before choosing another. A value whose
/// stored form is not known ([`varlena::content`]) counts as one that does not compress.
fn compress_attrs(env: &dyn TypeEnv, attrs: &mut [Option<MeasuredAttr>], row: &[Datum], header: usize, target: usize, main: bool) -> Result<()> {
    let mut attempted = vec![false; attrs.len()];
    while header + data_size(attrs) > target {
        let widest = attrs.iter().enumerate().rev().filter_map(|(i, a)| a.as_ref().map(|a| (i, a)))
            .filter(|(i, a)| !attempted[*i] && a.shape.len == -1 && a.size > max_align(TOAST_POINTER)
                && if main { a.shape.storage == b'm' } else { matches!(a.shape.storage, b'x' | b'e') })
            .max_by_key(|(_, a)| a.size).map(|(i, _)| i);
        let Some(i) = widest else { break };
        attempted[i] = true;
        let moved = moved_out(attrs);
        let Some(attr) = attrs[i].as_mut() else { continue };
        if attr.shape.storage != b'e' && attr.compressed.is_none()
            && let Some(d) = row.get(i) {
                attr.compress(env, d)?;
            }
        if !main && attr.size > target.saturating_sub(header) {
            attr.move_out(moved);
        }
    }
    Ok(())
}

fn tuple_size_untoasted(env: &dyn TypeEnv, columns: &[impl Copy + Into<StoredColumn>], row: &[Datum]) -> Result<usize> {
    Ok(header_size(row) + data_size(&measure(env, columns, row)?))
}

/// Whether a table of these columns gets a TOAST table: a row could exceed the TOAST threshold and has
/// a column that can be stored out of line.
pub fn needs_toast_table(env: &dyn TypeEnv, columns: &[impl Copy + Into<StoredColumn>]) -> Result<bool> {
    let mut length = 0;
    let (mut toastable, mut unbounded) = (false, false);
    for column in columns {
        let StoredColumn { ty, storage, .. } = (*column).into();
        let s = shape(env, ty.oid)?;
        length = align_up(length, s.align);
        if let Ok(fixed) = usize::try_from(s.len) {
            length += fixed;
            continue;
        }
        match max_varlena_size(ty) {
            Some(max) => length += max,
            None => unbounded = true,
        }
        toastable |= s.len == -1 && storage.unwrap_or(s.storage) != b'p';
    }
    Ok(toastable && (unbounded || max_align(TUPLE_HEADER + columns.len().div_ceil(8)) + max_align(length) > TOAST_THRESHOLD))
}

/// Widest value a type modifier allows, in the UTF-8 database encoding; `None` without a limit.
fn max_varlena_size(ty: TypeId) -> Option<usize> {
    const MAX_CHAR_BYTES: usize = 4;
    let limit = usize::try_from(ty.typmod).ok()?;
    match ty.oid {
        oids::VARCHAR | oids::BPCHAR => Some(limit.checked_sub(VARHDRSZ)? * MAX_CHAR_BYTES + VARHDRSZ),
        oids::BIT | oids::VARBIT => Some(limit.div_ceil(8) + 2 * VARHDRSZ),
        oids::NUMERIC => {
            // Four decimal digits per 2-byte group, with one spare group at each end, after an 8-byte header.
            let precision = (limit.checked_sub(VARHDRSZ)? >> 16) & 0xffff;
            Some((precision + 6) / 4 * 2 + 2 + 2 * VARHDRSZ)
        }
        _ => None,
    }
}

/// Average width assumed for a type without statistics (`get_typavgwidth`).
pub fn typical_width(env: &dyn TypeEnv, ty: TypeId) -> usize {
    let len = env.type_info(ty.oid).map_or(-1, |t| t.len);
    if let Ok(fixed) = usize::try_from(len) {
        return fixed;
    }
    match max_varlena_size(ty) {
        // Blank-padded values always have their full length.
        Some(max) if ty.oid == oids::BPCHAR || max <= 32 => max,
        Some(max) if max < 1000 => 32 + (max - 32) / 2,
        Some(_) => 32 + (1000 - 32) / 2,
        None => 32,
    }
}

/// Rows of these columns expected on a full page of a table without statistics.
pub fn rows_per_page(env: &dyn TypeEnv, types: impl IntoIterator<Item = TypeId>) -> u32 {
    rows_per_page_with_fillfactor(env, types, 100)
}

/// Rows of these columns expected on a page of an unanalyzed table with the given `fillfactor` (PG `tableam.c`).
pub fn rows_per_page_with_fillfactor(env: &dyn TypeEnv, types: impl IntoIterator<Item = TypeId>, fillfactor: u32) -> u32 {
    let width: usize = types.into_iter().map(|ty| typical_width(env, ty)).sum();
    let row = width + max_align(TUPLE_HEADER) + LINE_POINTER;
    let usable = (PAGE_SIZE - PAGE_HEADER) * usize::try_from(fillfactor.clamp(1, 100)).unwrap_or(100) / 100;
    u32::try_from(usable / row).unwrap_or(0).max(1)
}

/// Rows whose values take `width` bytes that fit on a page.
pub fn rows_of_width(width: usize) -> u32 {
    let row = max_align(max_align(TUPLE_HEADER) + width) + LINE_POINTER;
    u32::try_from((PAGE_SIZE - PAGE_HEADER) / row).unwrap_or(0).max(1)
}

/// Length of the heap tuple of `row` (`t_len`), after moving the widest values out of line while it is
/// over the TOAST threshold. A dropped column must be NULL in `row`; its type is not looked at.
pub fn tuple_size(env: &dyn TypeEnv, columns: &[impl Copy + Into<StoredColumn>], row: &[Datum]) -> Result<usize> {
    toast(env, columns, row).map(|(size, _)| size)
}

/// Uncompressed, inline length of the heap tuple of `row` (e.g. a detoasted `MinimalTuple` held in memory).
pub fn raw_tuple_size(env: &dyn TypeEnv, columns: &[impl Copy + Into<StoredColumn>], row: &[Datum]) -> Result<usize> {
    let attrs = measure(env, columns, row)?;
    Ok(header_size(row) + data_size(&attrs))
}

/// A value of an index entry is compressed when it is longer than this (`TOAST_INDEX_TARGET`).
const TOAST_INDEX_TARGET: usize = (PAGE_SIZE - max_align(PAGE_HEADER + LINE_POINTER)) / 16;

/// Length of the index tuple with these values (`index_form_tuple`).
pub fn index_tuple_size(env: &dyn TypeEnv, columns: &[StoredColumn], values: &[Datum]) -> Result<usize> {
    let mut attrs = measure(env, columns, values)?;
    for (attr, value) in attrs.iter_mut().zip(values) {
        if let Some(attr) = attr
            && attr.shape.len == -1 && attr.size > TOAST_INDEX_TARGET && matches!(attr.shape.storage, b'x' | b'm') {
                attr.compress(env, value)?;
            }
    }
    // The bitmap has room for INDEX_MAX_KEYS columns whatever the index has.
    const INDEX_TUPLE_HEADER: usize = 8;
    const BITMAP: usize = 4;
    let header = if values.iter().any(Datum::is_null) { INDEX_TUPLE_HEADER + BITMAP } else { INDEX_TUPLE_HEADER };
    Ok(max_align(max_align(header) + data_size(&attrs)))
}

/// [`tuple_size`] of one row, and the bytes in the TOAST table of each value moved out of it.
pub fn stored_row(env: &dyn TypeEnv, columns: &[StoredColumn], row: &[Datum]) -> Result<(usize, Vec<usize>)> {
    let (size, attrs) = toast(env, columns, row)?;
    Ok((size, attrs.iter().flatten().filter_map(|a| a.external).map(|(bytes, _)| bytes).collect()))
}

/// [`tuple_size`] of one row, and how it keeps the value of each column; `None` for NULL.
pub fn stored_values(
    env: &dyn TypeEnv,
    columns: &[StoredColumn],
    row: &[Datum],
) -> Result<(usize, Vec<Option<StoredValue>>)> {
    let (size, attrs) = toast(env, columns, row)?;
    let value = |a: MeasuredAttr| StoredValue {
        size: a.external.map_or(a.size, |(bytes, _)| bytes),
        external: a.external.map(|(_, before)| before),
        compressed: a.compressed,
    };
    Ok((size, attrs.into_iter().map(|a| a.map(value)).collect()))
}

/// The columns whose values may leave the row, for a row that is too long to be stored as it is, the
/// widest value first: the order in which they are considered.
pub fn movable_columns(env: &dyn TypeEnv, columns: &[StoredColumn], row: &[Datum]) -> Result<Vec<usize>> {
    let attrs = measure(env, columns, row)?;
    if header_size(row) + data_size(&attrs) <= TOAST_THRESHOLD {
        return Ok(Vec::new());
    }
    let movable = |a: &MeasuredAttr| a.shape.len == -1 && a.shape.storage != b'p' && a.size > max_align(TOAST_POINTER);
    let mut found: Vec<(usize, usize)> =
        attrs.iter().enumerate().filter_map(|(i, a)| a.as_ref().filter(|a| movable(a)).map(|a| (a.size, i))).collect();
    found.sort_by_key(|(size, i)| (std::cmp::Reverse(*size), *i));
    Ok(found.into_iter().map(|(_, i)| i).collect())
}

/// The size of the heap tuple of `row`, and what became of its values.
fn toast(
    env: &dyn TypeEnv,
    columns: &[impl Copy + Into<StoredColumn>],
    row: &[Datum],
) -> Result<(usize, Vec<Option<MeasuredAttr>>)> {
    let mut attrs = measure(env, columns, row)?;
    let header = header_size(row);
    // A pinned value keeps its pointer before any other value is moved: PostgreSQL does not look at its size.
    for i in 0..attrs.len() {
        if attrs[i].as_ref().is_some_and(|a| a.pinned && a.shape.len == -1) {
            let moved = moved_out(&attrs);
            if let Some(a) = attrs[i].as_mut() {
                a.move_out(moved);
            }
        }
    }
    // `heap_prepare_insert`: the threshold says which rows are too long, the target how far they are cut.
    if header + data_size(&attrs) <= TOAST_THRESHOLD {
        return Ok((header + data_size(&attrs), attrs));
    }
    let cut = columns.first().and_then(|c| (*c).into().toast_target).map_or(TOAST_THRESHOLD, usize::from);
    for (target, main) in [(cut, false), (TOAST_TARGET_MAIN, true)] {
        // EXTENDED compression precedes externalization at the normal target; MAIN compression
        // is tried only after EXTENDED/EXTERNAL storage has done what it can.
        compress_attrs(env, &mut attrs, row, header, cut, main)?;
        while header + data_size(&attrs) > target {
            let moved = moved_out(&attrs);
            let widest = attrs
                .iter_mut()
                .flatten()
                // max_by_key keeps the last equal candidate; reverse to keep the first attribute.
                .rev()
                .filter(|a| {
                    a.shape.len == -1 && (if main { a.shape.storage == b'm' } else { matches!(a.shape.storage, b'x' | b'e') })
                        && a.size > max_align(TOAST_POINTER)
                })
                .max_by_key(|a| a.size);
            match widest {
                Some(a) => a.move_out(moved),
                None => break,
            }
        }
    }
    Ok((header + data_size(&attrs), attrs))
}

#[cfg(test)]
#[path = "physical_tests.rs"]
mod tests;
