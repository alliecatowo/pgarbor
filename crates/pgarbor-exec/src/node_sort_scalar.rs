//! Fast single-column scalar sort path, split from `node_sort.rs`.
use pgarbor_sql::ir::ExprKind;
use pgarbor_types::{oids, Datum, TypeId};

use crate::runtime::Row;
use crate::sortutil::SortKeyRt;

/// 8-byte compact sort key entry for non-null 32-bit scalar keys (`int2`/`int4`/`bool`).
#[derive(Clone, Copy)]
struct ScalarEntry32 {
    key: u32,
    idx: u32,
}

/// Compact sort key entry used by the single-column scalar fast path.
/// 16 bytes (`8 + 4 + 1 + 3 pad`) for cache-friendly sorting.
#[derive(Clone, Copy)]
struct ScalarEntry {
    key: u64,
    idx: u32,
    null_rank: u8,
}

#[derive(Clone, Copy)]
enum ScalarKind {
    Int2,
    Int4,
    Int8,
    Float8,
    Bool,
}

impl ScalarKind {
    fn from_type(ty: TypeId) -> Option<Self> {
        match ty.oid {
            oids::INT2 => Some(Self::Int2),
            oids::INT4 => Some(Self::Int4),
            oids::INT8 => Some(Self::Int8),
            oids::FLOAT8 => Some(Self::Float8),
            oids::BOOL => Some(Self::Bool),
            _ => None,
        }
    }
}

/// Convert an `f64` into an order-preserving `u64` matching PostgreSQL `float8_cmp_internal`:
/// `-Inf < ... < -0.0 == +0.0 < ... < +Inf < NaN` (all NaNs equal).
#[inline]
pub(super) fn float8_order_key(v: f64) -> u64 {
    if v.is_nan() {
        return u64::MAX;
    }
    if v == 0.0 {
        return 1u64 << 63;
    }
    let bits = v.to_bits();
    if bits >> 63 != 0 {
        !bits
    } else {
        bits ^ (1u64 << 63)
    }
}

/// Convert a signed `i64` into an order-preserving `u64` (`i64::MIN -> 0`, `i64::MAX -> u64::MAX`).
#[inline]
fn i64_order_key(v: i64) -> u64 {
    (v as u64) ^ (1u64 << 63)
}

/// Convert a signed `i32` into an order-preserving `u32` (`i32::MIN -> 0`, `i32::MAX -> u32::MAX`).
#[inline]
fn i32_order_key(v: i32) -> u32 {
    (v as u32) ^ (1u32 << 31)
}

/// Fast path for non-null 32-bit scalar keys (`int2`/`int4`/`bool`) using 8-byte entries.
/// Returns `Ok(true)` if sorted, `Ok(false)` if a NULL was seen (caller falls back to 16-byte path),
/// or `Err(())` if a row was missing/mismatched type.
fn try_fast_scalar32_nonnull(
    kind: ScalarKind,
    col_idx: usize,
    descending: bool,
    rows: &mut Vec<Row>,
) -> std::result::Result<bool, ()> {
    let mut entries: Vec<ScalarEntry32> = Vec::with_capacity(rows.len());
    for (i, row) in rows.iter().enumerate() {
        let Some(datum) = row.get(col_idx) else {
            return Err(());
        };
        let raw_key = match (kind, datum) {
            (_, Datum::Null) => return Ok(false),
            (ScalarKind::Int2, Datum::Int2(v)) => i32_order_key(i32::from(*v)),
            (ScalarKind::Int4, Datum::Int4(v)) => i32_order_key(*v),
            (ScalarKind::Bool, Datum::Bool(v)) => u32::from(*v),
            _ => return Err(()),
        };
        let ord_key = if descending { !raw_key } else { raw_key };
        entries.push(ScalarEntry32 { key: ord_key, idx: i as u32 });
    }
    entries.sort_unstable_by_key(|e| e.key);
    let mut src = std::mem::take(rows);
    rows.reserve(entries.len());
    for e in entries {
        rows.push(std::mem::take(&mut src[e.idx as usize]));
    }
    Ok(true)
}

/// Fast in-memory sort for a single scalar `InputRef` key (`int2`/`int4`/`int8`/`float8`/`bool`,
/// no custom `USING` operator or collation). Returns `false` (leaving `rows` intact) if not eligible.
pub(super) fn try_fast_scalar_sort(keys: &[SortKeyRt], rows: &mut Vec<Row>) -> bool {
    if keys.len() != 1 || rows.len() > u32::MAX as usize {
        return false;
    }
    let key = &keys[0];
    if key.using_op.is_some() || key.collation != 0 {
        return false;
    }
    let Some(kind) = ScalarKind::from_type(key.ty) else {
        return false;
    };
    let ExprKind::InputRef(col) = key.expr.kind else {
        return false;
    };
    let col_idx = col as usize;
    if rows.len() <= 1 {
        return rows.first().is_none_or(|r| col_idx < r.len());
    }
    let descending = key.descending;
    if matches!(kind, ScalarKind::Int2 | ScalarKind::Int4 | ScalarKind::Bool) {
        match try_fast_scalar32_nonnull(kind, col_idx, descending, rows) {
            Ok(true) => return true,
            Ok(false) => {}
            Err(()) => return false,
        }
    }
    let null_ord: u8 = if key.nulls_first { 0 } else { 2 };

    let mut entries: Vec<ScalarEntry> = Vec::with_capacity(rows.len());
    let mut has_nulls = false;
    for (i, row) in rows.iter().enumerate() {
        let Some(datum) = row.get(col_idx) else {
            return false;
        };
        let (null_rank, raw_key) = match (kind, datum) {
            (_, Datum::Null) => {
                has_nulls = true;
                (null_ord, 0)
            }
            (ScalarKind::Int2, Datum::Int2(v)) => (1, i64_order_key(i64::from(*v))),
            (ScalarKind::Int4, Datum::Int4(v)) => (1, i64_order_key(i64::from(*v))),
            (ScalarKind::Int8, Datum::Int8(v)) => (1, i64_order_key(*v)),
            (ScalarKind::Bool, Datum::Bool(v)) => (1, u64::from(*v)),
            (ScalarKind::Float8, Datum::Float8(v)) => (1, float8_order_key(*v)),
            _ => return false,
        };
        let ord_key = if null_rank == 1 && descending { !raw_key } else { raw_key };
        entries.push(ScalarEntry { key: ord_key, idx: i as u32, null_rank });
    }

    if has_nulls {
        entries.sort_unstable_by_key(|e| (e.null_rank, e.key));
    } else {
        entries.sort_unstable_by_key(|e| e.key);
    }

    let mut src = std::mem::take(rows);
    rows.reserve(entries.len());
    for e in entries {
        rows.push(std::mem::take(&mut src[e.idx as usize]));
    }
    true
}
