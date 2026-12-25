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
use crate::geometry::Geo;
use crate::json::Jsonb;
use crate::numeric::Numeric;
use crate::oids;
use crate::range::Range;
use crate::tsearch::query::Node;
use crate::varlena::{self, Compression};
use pgarbor_common::{Oid, PgError, Result};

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

/// Bytes of a varlena value without its length header.
fn payload(env: &dyn TypeEnv, ty: Oid, d: &Datum) -> Result<usize> {
    Ok(match d {
        Datum::Null => 0,
        Datum::Text(s) | Datum::Json(s) => s.len(),
        Datum::Bytea(b) => b.len(),
        Datum::Bits(b) => 4 + (b.len() as usize).div_ceil(8),
        Datum::Numeric(n) => numeric_payload(n),
        Datum::Jsonb(j) => jsonb_payload(j),
        Datum::Array(a) => {
            let elem = shape(env, a.elem)?;
            let nulls = a.items.iter().any(Datum::is_null);
            let bitmap = if nulls { a.items.len().div_ceil(8) } else { 0 };
            // ArrayType: length word, ndim, data offset, element type, then dimensions and bounds.
            let mut size = max_align(16 + 8 * a.dims.len() + bitmap);
            if a.items.is_empty() {
                size = 16;
            }
            for item in a.items.iter().filter(|i| !i.is_null()) {
                size = align_up(size + value_size(env, a.elem, item)?, elem.align);
            }
            size - 4
        }
        Datum::Record(fields) => {
            // A domain over a composite type has the fields of that type.
            let mut base = ty;
            while let Some(info) = env.type_info(base).filter(|i| i.basetype != 0) {
                base = info.basetype;
            }
            let types: Vec<TypeId> = match env.composite_fields(base) {
                Some(f) => f.iter().map(|c| c.type_id).collect(),
                None => Vec::new(),
            };
            // A value stored before ALTER TYPE .. ADD ATTRIBUTE has fewer fields than its type.
            let Some(types) = types.get(..fields.len()) else {
                return Err(PgError::unimplemented("TYP-60", "physical size of an anonymous record"));
            };
            tuple_size_untoasted(env, types, fields)? - 4
        }
        // RangeType: length word, range type, the finite bounds, one flag byte.
        Datum::Range(r) => {
            let sub = range_subtype(env, r.type_oid)?;
            bounds_end(env, sub, r, RANGE_HEADER)? + 1 - 4
        }
        // MultirangeType: length word, type and count, then an offset for every range but the
        // first and a flag byte for each, then each range's bounds aligned to the subtype.
        Datum::Multirange(m) => {
            let range = env.range_of_multirange(m.type_oid)
                .ok_or_else(|| PgError::internal(format!("cache lookup failed for multirange type {}", m.type_oid)))?;
            let sub = range_subtype(env, range)?;
            let align = shape(env, sub)?.align;
            let n = m.ranges.len();
            let mut size = align_up(12 + 4 * n.saturating_sub(1) + n, align);
            for r in &m.ranges {
                size += align_up(bounds_end(env, sub, r, RANGE_HEADER)? - RANGE_HEADER, align);
            }
            size - 4
        }
        // inet_struct: family, prefix length and the address bytes.
        Datum::Inet(a) => 2 + if a.v6 { 16 } else { 4 },
        // Entry count and a 4-byte entry per lexeme; positions are a 2-byte aligned count and array.
        Datum::TsVector(v) => {
            let data = v.lexemes().iter().fold(0, |at, l| match l.positions.len() {
                0 => at + l.word.len(),
                n => align_up(at + l.word.len(), 2) + 2 + 2 * n,
            });
            4 + 4 * v.lexemes().len() + data
        }
        Datum::TsQuery(q) => 4 + q.root.as_ref().map_or(0, query_size),
        Datum::Geo(g) => match g.as_ref() {
            Geo::Path { points, .. } => 12 + 16 * points.len(),
            Geo::Polygon(points) => 36 + 16 * points.len(),
            _ => return Err(PgError::internal("fixed-width geometric value of a varlena type")),
        },
        // A fixed-width variant under a varlena type cannot occur (datum.rs table).
        other => return Err(PgError::internal(format!("{} value of a varlena type", other.variant_name()))),
    })
}

/// `sizeof(RangeType)`: the length word and the range type OID.
const RANGE_HEADER: usize = 8;

fn range_subtype(env: &dyn TypeEnv, range: Oid) -> Result<Oid> {
    env.range_info(range).map(|i| i.subtype).ok_or_else(|| PgError::internal(format!("cache lookup failed for range type {range}")))
}

/// End offset after writing the finite bounds of `r` at offset `at` (`range_serialize`): a short
/// varlena is not aligned.
fn bounds_end(env: &dyn TypeEnv, sub: Oid, r: &Range, mut at: usize) -> Result<usize> {
    let s = shape(env, sub)?;
    let Some((lower, upper)) = &r.bounds else { return Ok(at) };
    for value in [&lower.value, &upper.value].into_iter().flatten() {
        let size = stored_size(env, sub, value)?;
        let packed = s.len == -1 && size <= MAX_SHORT + 1 && s.storage != b'p';
        at = (if packed { at } else { align_up(at, s.align) }) + size;
    }
    Ok(at)
}

/// A `QueryItem` (12 bytes) per node, and each operand's text with its terminator.
fn query_size(node: &Node) -> usize {
    12 + match node {
        Node::Val(v) => v.word.len() + 1,
        Node::Not(a) => query_size(a),
        Node::And(a, b) | Node::Or(a, b) | Node::Phrase(a, b, _) => query_size(a) + query_size(b),
    }
}

/// Size of a value on its own: `typlen`, or the varlena size with a full 4-byte header
/// (`pg_column_size` of a computed value).
pub fn value_size(env: &dyn TypeEnv, ty: Oid, d: &Datum) -> Result<usize> {
    let s = shape(env, ty)?;
    match s.len {
        n if n > 0 => Ok(n as usize),
        // cstring: the text and its terminator.
        -2 => Ok(d.as_str().map_or(0, str::len) + 1),
        _ => Ok(4 + payload(env, ty, d)?),
    }
}

/// Size of a value inside a stored row (`VARSIZE_ANY`): short varlenas have a 1-byte header.
pub fn stored_size(env: &dyn TypeEnv, ty: Oid, d: &Datum) -> Result<usize> {
    let s = shape(env, ty)?;
    if s.len >= 0 || s.len == -2 {
        return value_size(env, ty, d);
    }
    let n = payload(env, ty, d)?;
    Ok(if n <= MAX_SHORT && s.storage != b'p' { n + 1 } else { n + 4 })
}

/// `NumericShort` (2-byte header) or `NumericLong` (4-byte) plus the base-10000 digits.
fn numeric_payload(n: &Numeric) -> usize {
    let Some(d) = n.as_decimal() else { return 2 };
    let (groups, weight) = crate::numeric::funcs::nbase_groups(d);
    let short = n.dscale() <= 63 && (-64..=63).contains(&weight);
    (if short { 2 } else { 4 }) + 2 * groups.len()
}

/// The jsonb container format (`jsonb_util.c`): a scalar is stored as a one-element array.
fn jsonb_payload(j: &Jsonb) -> usize {
    match j {
        Jsonb::Array(_) | Jsonb::Object(_) => jsonb_append(j, 0),
        scalar => jsonb_append(scalar, 8),
    }
}

/// End offset after writing `j` at offset `at`: containers and numerics are 4-byte aligned.
fn jsonb_append(j: &Jsonb, at: usize) -> usize {
    match j {
        Jsonb::Null | Jsonb::Bool(_) => at,
        Jsonb::String(s) => at + s.len(),
        Jsonb::Number(n) => align_up(at, 4) + 4 + numeric_payload(n),
        Jsonb::Array(items) => {
            let start = align_up(at, 4) + 4 + 4 * items.len();
            items.iter().fold(start, |at, v| jsonb_append(v, at))
        }
        Jsonb::Object(pairs) => {
            let start = align_up(at, 4) + 4 + 8 * pairs.len();
            let keys = pairs.iter().fold(start, |at, (k, _)| at + k.len());
            pairs.iter().fold(keys, |at, (_, v)| jsonb_append(v, at))
        }
    }
}

/// `t_hoff`: the tuple header with the null bitmap, aligned.
fn header_size(row: &[Datum]) -> usize {
    let bitmap = if row.iter().any(Datum::is_null) { row.len().div_ceil(8) } else { 0 };
    max_align(TUPLE_HEADER + bitmap)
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
            let size = stored_size(env, ty.oid, d)?;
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
        if attr.shape.storage != b'e' && attr.compressed.is_none() {
            if let Some(d) = row.get(i) {
                attr.compress(env, d)?;
            }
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
        if let Some(attr) = attr {
            if attr.shape.len == -1 && attr.size > TOAST_INDEX_TARGET && matches!(attr.shape.storage, b'x' | b'm') {
                attr.compress(env, value)?;
            }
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

/// Assigns heap positions to rows inserted one after the other (`RelationPutHeapTuple` with the free
/// space rule of `RelationGetBufferForTuple`).
#[derive(Clone, Debug)]
pub struct HeapLayout {
    reserve: usize,
    blocks: u32,
    offset: u16,
    free: usize,
}

impl HeapLayout {
    /// `fillfactor` in percent (100 = the default for tables).
    pub fn new(fillfactor: u32) -> HeapLayout {
        HeapLayout { reserve: PAGE_SIZE * (100 - fillfactor.min(100) as usize) / 100, blocks: 0, offset: 0, free: 0 }
    }

    /// `(block, offset number)` of the next row; blocks count from 0 and offsets from 1.
    pub fn place(&mut self, tuple_size: usize) -> (u32, u16) {
        let need = max_align(tuple_size) + LINE_POINTER;
        // An empty page takes any row, whatever the fill factor.
        if self.blocks == 0 || (self.offset > 0 && need + self.reserve > self.free) {
            self.blocks = self.blocks.saturating_add(1);
            self.offset = 0;
            self.free = PAGE_SIZE - PAGE_HEADER;
        }
        self.offset += 1;
        self.free = self.free.saturating_sub(need);
        (self.blocks - 1, self.offset)
    }

    /// Pages used so far.
    pub fn pages(&self) -> u32 {
        self.blocks
    }
}

/// Assigns heap positions as inserts with a free space map do (`RelationGetBufferForTuple`): a row that
/// does not fit the page in use goes to the first page left earlier with room for it. TOAST tables.
#[derive(Clone, Debug, Default)]
pub struct FreeSpaceLayout {
    /// Free bytes and rows of each page.
    pages: Vec<(usize, u16)>,
    current: usize,
}

impl FreeSpaceLayout {
    /// `(block, offset number)` of the next row.
    pub fn place(&mut self, tuple_size: usize) -> (u32, u16) {
        let need = max_align(tuple_size) + LINE_POINTER;
        if self.pages.get(self.current).is_none_or(|(free, _)| *free < need) {
            // The map records free space in steps of 32 bytes, without room for a line pointer.
            let wanted = max_align(tuple_size).div_ceil(32);
            self.current = self.pages.iter().position(|(free, _)| free.saturating_sub(LINE_POINTER) / 32 >= wanted).unwrap_or_else(|| {
                self.pages.push((PAGE_SIZE - PAGE_HEADER, 0));
                self.pages.len() - 1
            });
        }
        let Some((free, offset)) = self.pages.get_mut(self.current) else { return (0, 0) };
        *free = free.saturating_sub(need);
        *offset += 1;
        (u32::try_from(self.current).unwrap_or(u32::MAX), *offset)
    }
}

/// Estimated pages of a btree over `entries` keys of `key_size` bytes each: the metapage, leaves filled to
/// 90 %, and the levels above. An empty index has only the metapage.
pub fn btree_pages(entries: u64, key_size: usize) -> u32 {
    if entries == 0 {
        return 1;
    }
    // Index tuple header 8; page header 24 and btree special space 16.
    let item = max_align(8 + key_size) + LINE_POINTER;
    let usable = PAGE_SIZE - PAGE_HEADER - 16;
    let per_leaf = (usable * 9 / 10 / item).max(1) as u64;
    let per_inner = (usable * 7 / 10 / item).max(2) as u64;
    let mut level = entries.div_ceil(per_leaf);
    let mut pages = 1 + level;
    while level > 1 {
        level = level.div_ceil(per_inner);
        pages += level;
    }
    u32::try_from(pages).unwrap_or(u32::MAX)
}

/// Estimated pages of a btree built with deduplication (PG `_bt_load`, `_bt_dedup_save_htid`): the row ids of
/// equal keys, `groups` of them per key, share posting list tuples of at most a tenth of a page.
pub fn btree_dedup_pages(groups: impl Iterator<Item = u64>, key_size: usize) -> u32 {
    let base = max_align(8 + key_size);
    let usable = PAGE_SIZE - PAGE_HEADER - 16;
    let leaf = (usable * 9 / 10) as u64;
    let max_posting = (PAGE_SIZE / 10) / 8 * 8 - LINE_POINTER;
    let max_ids = (max_posting / 8 * 8).saturating_sub(base) / 6;
    let max_ids = max_ids.max(1) as u64;
    let posting = |ids: u64| {
        let ids = usize::try_from(ids).unwrap_or(1);
        (if ids > 1 { max_align(base + 6 * ids) } else { base } + LINE_POINTER) as u64
    };
    // How many tuples of each length there are: a page takes a whole number of them.
    let mut tuples = std::collections::BTreeMap::<u64, u64>::new();
    for group in groups {
        if group >= max_ids {
            *tuples.entry(posting(max_ids)).or_default() += group / max_ids;
        }
        if group % max_ids > 0 {
            *tuples.entry(posting(group % max_ids)).or_default() += 1;
        }
    }
    let filled: f64 = tuples.iter().map(|(size, n)| *n as f64 / (leaf / size).max(1) as f64).sum();
    let leaves = (filled - 1e-9).ceil().max(0.0) as u64;
    if leaves == 0 {
        return 1;
    }
    let item = base + LINE_POINTER;
    let per_inner = (usable * 7 / 10 / item).max(2) as u64;
    let mut level = leaves;
    let mut pages = 1 + level;
    while level > 1 {
        level = level.div_ceil(per_inner);
        pages += level;
    }
    u32::try_from(pages).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{IoConfig, IoCtx};
    use crate::io;
    use crate::registry::builtin_env;

    fn size(ty: Oid, text: &str) -> usize {
        let cfg = IoConfig::default();
        let d = io::input(&IoCtx::new(builtin_env(), &cfg), TypeId::of(ty), text).expect(text);
        stored_size(builtin_env(), ty, &d).expect(text)
    }

    /// `pg_column_size` of stored columns on PostgreSQL 18.6.
    #[test]
    fn stored_sizes_match_postgres() {
        for (text, want) in [("0", 3), ("1.5", 7), ("123456789.123", 11), ("1e100", 5), ("1e-73", 7), ("NaN", 3)] {
            assert_eq!(size(1700, text), want, "numeric {text}");
        }
        assert_eq!(size(25, ""), 1);
        assert_eq!(size(25, &"x".repeat(126)), 127);
        assert_eq!(size(25, &"x".repeat(127)), 131);
        for (text, want) in [("{}", 13), ("{1,2,3}", 33), ("{1,NULL,3}", 37), ("[5:6]={1,2}", 29)] {
            assert_eq!(size(1007, text), want, "int4[] {text}");
        }
        for (text, want) in [("{a,bcd}", 37), ("{{a,b},{c,d}}", 61), ("{NULL}", 29)] {
            assert_eq!(size(1009, text), want, "text[] {text}");
        }
        for (text, want) in [
            ("{}", 5),
            (r#"{"a":1,"b":"xy"}"#, 35),
            ("[1,2.5,[true,null]]", 49),
            (r#""str""#, 12),
            (r#"{"a":{"b":[1,2,{"c":1.25}]},"long":"value"}"#, 108),
            ("123", 17),
        ] {
            assert_eq!(size(3802, text), want, "jsonb {text}");
        }
        assert_eq!(size(1562, "101010101010"), 7);
        assert_eq!(size(16, "t"), 1);
        assert_eq!(size(1186, "1 day"), 16);
        // path and polygon.
        assert_eq!(size(602, "[(0,0),(1,1)]"), 45);
        assert_eq!(size(604, "((0,0),(1,1),(2,0))"), 85);
        // int4range, numrange, int8range.
        for (ty, text, want) in [
            (3904, "[1,5)", 14), (3904, "empty", 6), (3904, "(,3)", 10),
            (3906, "[1.5,2.25]", 20), (3906, "(1,]", 11), (3926, "(,5)", 14),
        ] {
            assert_eq!(size(ty, text), want, "range {text}");
        }
        // int4multirange, nummultirange, int8multirange.
        for (ty, text, want) in [
            (4451, "{[1,5),[7,9)}", 33), (4451, "{}", 9), (4532, "{[1,2],[3.5,4]}", 41),
            (4536, "{}", 13), (4536, "{[1,2),[4,6),[8,9)}", 69),
        ] {
            assert_eq!(size(ty, text), want, "multirange {text}");
        }
        assert_eq!(size(869, "1.2.3.4"), 7);
        assert_eq!(size(869, "::1"), 19);
    }

    fn incompressible_text(len: usize) -> String {
        let mut seed = 0x12345678u32;
        (0..len).map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            char::from(33 + (seed % 94) as u8)
        }).collect()
    }

    #[test]
    fn equal_toast_candidates_keep_attribute_order() {
        let env = builtin_env();
        let text = Datum::text(incompressible_text(1097));
        let types = [TypeId::TEXT, TypeId::BOOL, TypeId::TEXT];
        assert_eq!(tuple_size(env, &types, &[text.clone(), Datum::Bool(true), text]).expect("tuple"), 1145);
    }

    #[test]
    fn main_storage_is_compressed_and_stays_inline() {
        let env = builtin_env();
        let cfg = IoConfig::default();
        let ty = TypeId::of(1700);
        let numeric = io::input(&IoCtx::new(env, &cfg), ty, &"12345679".repeat(750)).expect("numeric");
        let inline = stored_size(env, ty.oid, &numeric).expect("size");
        assert!(inline > TOAST_THRESHOLD);
        assert!(inline < TOAST_TARGET_MAIN);
        // PostgreSQL 18.6: `pg_column_size` of the stored value is 52, of its row 76.
        assert_eq!(tuple_size(env, &[ty], &[numeric.clone()]).expect("tuple"), 76);
        // A long text beside it moves out of line and leaves a pointer.
        let text = Datum::Text(incompressible_text(5000));
        assert_eq!(tuple_size(env, &[ty, TypeId::TEXT], &[numeric, text]).expect("tuple"), 76 + TOAST_POINTER);
    }

    /// PostgreSQL 18.6 `lp_len`: a value too wide on its own leaves the row before another is tried.
    #[test]
    fn a_value_moved_out_of_line_spares_narrower_ones_from_compression() {
        let row = [Datum::Text(incompressible_text(5000)), Datum::Text("x".repeat(1000))];
        assert_eq!(tuple_size(builtin_env(), &[TypeId::TEXT, TypeId::TEXT], &row).expect("size"), 1048);
    }

    #[test]
    fn rows_fill_pages_like_postgres() {
        let env = builtin_env();
        let types = [TypeId::INT4, TypeId::INT4];
        let two_ints = tuple_size(env, &types, &[Datum::Int4(1), Datum::Int4(2)]).expect("size");
        assert_eq!(two_ints, 32);
        let mut heap = HeapLayout::new(100);
        let positions: Vec<_> = (0..100_000).map(|_| heap.place(two_ints)).collect();
        assert_eq!(positions[225], (0, 226));
        assert_eq!(positions[226], (1, 1));
        // PostgreSQL 18.6: relpages = 443.
        assert_eq!(heap.pages(), 443);
        // A NULL adds the bitmap; bigint after int is aligned.
        assert_eq!(tuple_size(env, &types, &[Datum::Null, Datum::Int4(2)]).expect("size"), 28);
        assert_eq!(tuple_size(env, &[TypeId::INT4, TypeId::INT8], &[Datum::Int4(1), Datum::Int8(2)]).expect("size"), 40);
        // Pinned PostgreSQL: repeat('x', 5000) compresses to 69 bytes and stays inline.
        let long = [Datum::Int4(1), Datum::Text("x".repeat(5000))];
        assert_eq!(tuple_size(env, &[TypeId::INT4, TypeId::TEXT], &long).expect("size"), 97);
        let incompressible = [Datum::Int4(1), Datum::Text(incompressible_text(5000))];
        assert_eq!(tuple_size(env, &[TypeId::INT4, TypeId::TEXT], &incompressible).expect("size"), 24 + 4 + 18);
        assert_eq!(btree_pages(0, 8), 1);
        assert_eq!(btree_pages(50, 8), 2);
    }
}
