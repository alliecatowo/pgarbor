//! Record comparison, binary image comparison, and hashing helpers (split from `record.rs`).
use super::{
    column_count_error, either_has_unknown, first_null_column, own_type, rec_type, readable,
    record_pair, record_values, two, typed_columns,
};
use crate::anon_record;
use crate::compare;
use crate::context::{FuncCtx, TypeEnv};
use crate::datum::{type_mismatch, Datum, Record, TypeId};
use crate::names;
use crate::oids;
use crate::record_version;
use crate::tuple;
use pgarbor_common::{PgError, Result, SqlState};
use std::cmp::Ordering;

// ---------------------------------------------------------------------------------------------
// Comparison (record_eq / record_cmp)
// ---------------------------------------------------------------------------------------------

/// PG `record_cmp` / `record_eq` over two anonymous records whose column types are both known.
/// Each column in turn must have the same type on both sides and a comparison for that type, NULL or
/// not; the column counts are compared only once every shared column is equal. NULL sorts last.
/// `None` when a side does not name its column types.
/// PG's check that two matching columns have the same type before they are compared.
fn check_column_types(env: &dyn TypeEnv, l: TypeId, r: TypeId, column: usize) -> Result<()> {
    if l.oid == r.oid {
        return Ok(());
    }
    Err(PgError::new(
        SqlState::DATATYPE_MISMATCH,
        format!(
            "cannot compare dissimilar column types {} and {} at record column {}",
            names::display_name(env, l.oid),
            names::display_name(env, r.oid),
            column + 1
        ),
    ))
}

fn typed_record_cmp(ctx: &FuncCtx, x: &Record, y: &Record, eq: bool) -> Result<Option<Ordering>> {
    let env = ctx.env;
    let (Some(x), Some(y)) = (typed_columns(ctx, 0, x), typed_columns(ctx, 1, y)) else { return Ok(None) };
    for (column, ((l, a), (r, b))) in x.iter().zip(&y).enumerate() {
        check_column_types(env, *l, *r, column)?;
        compare::require_comparable(env, l.oid, eq)?;
        let order = match (a.is_null(), b.is_null()) {
            (true, true) => Ordering::Equal,
            (true, false) => Ordering::Greater,
            (false, true) => Ordering::Less,
            (false, false) if eq => match compare::sql_eq(env, *l, a, b)? {
                Some(true) => Ordering::Equal,
                _ => Ordering::Less,
            },
            (false, false) => compare::cmp_datums(env, *l, a, b)?,
        };
        if order != Ordering::Equal {
            return Ok(Some(order));
        }
    }
    if x.len() != y.len() {
        return Err(column_count_error());
    }
    Ok(Some(Ordering::Equal))
}

/// `record_eq` semantics. Named composites use the column equality operators via `compare::sql_eq`.
/// Anonymous records without declared column types: columns are compared in order up to the first NULL; a
/// NULL column has no known type, so reaching one gives 42883 (PG's lookup of the unknown column's
/// equality operator).
/// Values of different widths. PG `record_cmp` and `record_eq` compare column by column and report the widths
/// only when every shared column is equal. `None` when the widths agree.
fn compare_uneven(ctx: &FuncCtx, a: &Datum, b: &Datum, eq: bool) -> Result<Option<Ordering>> {
    match (a, b) {
        (Datum::Record(x), Datum::Record(y)) if x.len() != y.len() => {
            typed_record_cmp(ctx, x, y, eq)?.map(Some).ok_or_else(column_count_error)
        }
        _ => Ok(None),
    }
}

pub(super) fn record_eq_value(ctx: &FuncCtx, a: &Datum, b: &Datum) -> Result<bool> {
    let (a, b) = (readable(ctx, 0, a)?, readable(ctx, 1, b)?);
    let (a, b) = (&*a, &*b);
    if let Some(order) = compare_uneven(ctx, a, b, true)? {
        return Ok(order == Ordering::Equal);
    }
    let ty = rec_type(ctx);
    if ty.oid != oids::RECORD && !either_has_unknown(ctx) && !differing_types(ctx) {
        return Ok(compare::sql_eq(ctx.env, ty, a, b)?.unwrap_or(false));
    }
    let (x, y) = record_pair(a, b)?;
    if let Some(order) = typed_record_cmp(ctx, x, y, true)? {
        return Ok(order == Ordering::Equal);
    }
    if ty.oid != oids::RECORD {
        return Ok(compare::sql_eq(ctx.env, ty, a, b)?.unwrap_or(false));
    }
    if x.len() != y.len() {
        return Err(column_count_error());
    }
    let k = first_null_column(x, y);
    if k > 0 {
        let eq = compare::sql_eq(
            ctx.env,
            ty,
            &Datum::record(x[..k].to_vec()),
            &Datum::record(y[..k].to_vec()),
        )?;
        if eq != Some(true) {
            return Ok(false);
        }
    }
    if k == x.len() {
        Ok(true)
    } else {
        Err(PgError::new(SqlState::UNDEFINED_FUNCTION, "could not identify an equality operator for type unknown"))
    }
}

/// The two arguments name different types. Each column is then checked against its own side's type, which
/// PG does before it looks at NULLs, so the column types of both sides are used rather than the first's.
fn differing_types(ctx: &FuncCtx) -> bool {
    ctx.arg_type(0).oid != ctx.arg_type(1).oid
}

/// `record_cmp` semantics (NULL sorts after non-NULL; NULL = NULL).
fn record_ord_value(ctx: &FuncCtx, a: &Datum, b: &Datum) -> Result<Ordering> {
    let (a, b) = (readable(ctx, 0, a)?, readable(ctx, 1, b)?);
    let (a, b) = (&*a, &*b);
    if let Some(order) = compare_uneven(ctx, a, b, false)? {
        return Ok(order);
    }
    if !a.is_null() && !b.is_null() && (rec_type(ctx).oid == oids::RECORD || either_has_unknown(ctx) || differing_types(ctx)) {
        let (x, y) = record_pair(a, b)?;
        if let Some(order) = typed_record_cmp(ctx, x, y, false)? {
            return Ok(order);
        }
    }
    compare::cmp_datums(ctx.env, rec_type(ctx), a, b)
}

pub(super) fn record_eq(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let (a, b) = two(args)?;
    Ok(Datum::Bool(record_eq_value(ctx, a, b)?))
}

pub(super) fn record_ne(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let (a, b) = two(args)?;
    Ok(Datum::Bool(!record_eq_value(ctx, a, b)?))
}

pub(super) fn record_lt(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let (a, b) = two(args)?;
    Ok(Datum::Bool(record_ord_value(ctx, a, b)? == Ordering::Less))
}

pub(super) fn record_le(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let (a, b) = two(args)?;
    Ok(Datum::Bool(record_ord_value(ctx, a, b)? != Ordering::Greater))
}

pub(super) fn record_gt(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let (a, b) = two(args)?;
    Ok(Datum::Bool(record_ord_value(ctx, a, b)? == Ordering::Greater))
}

pub(super) fn record_ge(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let (a, b) = two(args)?;
    Ok(Datum::Bool(record_ord_value(ctx, a, b)? != Ordering::Less))
}

pub(super) fn btrecordcmp(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let (a, b) = two(args)?;
    let v = match record_ord_value(ctx, a, b)? {
        Ordering::Less => -1,
        Ordering::Equal => 0,
        Ordering::Greater => 1,
    };
    Ok(Datum::Int4(v))
}

/// Argument `i` as the `record` result: it keeps the name of its type.
fn given_back(ctx: &FuncCtx, i: usize, value: &Datum) -> Result<Datum> {
    match value {
        Datum::Record(record) if record.stamp().is_none() && ctx.arg_type(i).oid != crate::oids::RECORD => {
            let type_oid = crate::registry::base_type(ctx.env, ctx.arg_type(i).oid);
            record_version::named(ctx.env, ctx.io.composite_mismatch, type_oid, record.clone()).map(Datum::Record)
        }
        _ => Ok(value.clone()),
    }
}

pub(super) fn record_larger(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let (a, b) = two(args)?;
    let i = if record_ord_value(ctx, a, b)? == Ordering::Greater { 0 } else { 1 };
    given_back(ctx, i, if i == 0 { a } else { b })
}

pub(super) fn record_smaller(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let (a, b) = two(args)?;
    let i = if record_ord_value(ctx, a, b)? == Ordering::Less { 0 } else { 1 };
    given_back(ctx, i, if i == 0 { a } else { b })
}

// ---------------------------------------------------------------------------------------------
// Binary image comparison (record_image_*): column-wise over `tuple::encode_value` bytes
// ---------------------------------------------------------------------------------------------

fn image_bytes(d: &Datum) -> Result<Vec<u8>> {
    let mut v = Vec::new();
    tuple::encode_value(d, &mut v)?;
    Ok(v)
}

/// The live columns of both sides, with their types when both name them (PG `record_image_cmp` and
/// `record_image_eq` check these column by column before each comparison).
type ImageColumns<'a> = Vec<(Option<TypeId>, &'a Datum)>;

fn image_columns<'a>(ctx: &FuncCtx, x: &'a Record, y: &'a Record) -> (ImageColumns<'a>, ImageColumns<'a>) {
    match (typed_columns(ctx, 0, x), typed_columns(ctx, 1, y)) {
        (Some(x), Some(y)) => {
            let known = |columns: Vec<(TypeId, &'a Datum)>| columns.into_iter().map(|(t, v)| (Some(t), v)).collect();
            (known(x), known(y))
        }
        _ => (x.iter().map(|v| (None, v)).collect(), y.iter().map(|v| (None, v)).collect()),
    }
}

fn check_image_column(ctx: &FuncCtx, l: Option<TypeId>, r: Option<TypeId>, column: usize) -> Result<()> {
    match (l, r) {
        (Some(l), Some(r)) => check_column_types(ctx.env, l, r, column),
        _ => Ok(()),
    }
}

/// Order two non-NULL column values the way PostgreSQL's `record_image_cmp` does. A pass-by-value
/// type compares its Datum word as unsigned (so a negative int4 sorts above 1, and float bits sort
/// by their pattern), and a fixed or variable length type compares its stored bytes with memcmp.
/// The stored image of a numeric is its header and base-10000 digits (`Numeric::stored_payload`).
/// Types without a stored image here keep the encoded-bytes order (open: see PARITY).
fn image_order_value(p: &Datum, q: &Datum) -> Result<Ordering> {
    fn word(d: &Datum) -> Option<u64> {
        Some(match d {
            Datum::Bool(v) => *v as u64,
            Datum::Int2(v) => *v as i64 as u64,
            Datum::Int4(v) | Datum::Date(v) => *v as i64 as u64,
            Datum::Int8(v) | Datum::Time(v) | Datum::Timestamp(v) | Datum::TimestampTz(v) => *v as u64,
            Datum::Float4(v) => v.to_bits() as u64,
            Datum::Float8(v) => v.to_bits(),
            Datum::Oid(v) => *v as u64,
            _ => return None,
        })
    }
    fn bytes(d: &Datum) -> Option<Vec<u8>> {
        Some(match d {
            Datum::Uuid(v) => v.to_vec(),
            Datum::TimeTz(t, zone) => [t.to_le_bytes().as_slice(), zone.to_le_bytes().as_slice()].concat(),
            Datum::Interval(i) => [
                i.micros.to_le_bytes().as_slice(),
                i.days.to_le_bytes().as_slice(),
                i.months.to_le_bytes().as_slice(),
            ]
            .concat(),
            Datum::Numeric(n) => n.stored_payload(),
            Datum::Text(t) | Datum::Json(t) => t.as_bytes().to_vec(),
            Datum::Bytea(v) => v.clone(),
            _ => return None,
        })
    }
    if let (Some(x), Some(y)) = (word(p), word(q)) {
        return Ok(x.cmp(&y));
    }
    if let (Some(x), Some(y)) = (bytes(p), bytes(q)) {
        return Ok(x.cmp(&y));
    }
    Ok(image_bytes(p)?.cmp(&image_bytes(q)?))
}

/// `record_image_cmp`: columns compare in order and stop at the first difference. A column-count
/// mismatch is an error only when every shared column is equal.
pub(super) fn image_ord_value(ctx: &FuncCtx, a: &Datum, b: &Datum) -> Result<Ordering> {
    let (a, b) = (readable(ctx, 0, a)?, readable(ctx, 1, b)?);
    let (x, y) = record_pair(&a, &b)?;
    let (x, y) = image_columns(ctx, x, y);
    for (column, (&(l, p), &(r, q))) in x.iter().zip(&y).enumerate() {
        check_image_column(ctx, l, r, column)?;
        let o = match (p.is_null(), q.is_null()) {
            (true, true) => Ordering::Equal,
            (true, false) => Ordering::Greater,
            (false, true) => Ordering::Less,
            (false, false) => image_order_value(p, q)?,
        };
        if o != Ordering::Equal {
            return Ok(o);
        }
    }
    if x.len() != y.len() {
        return Err(column_count_error());
    }
    Ok(Ordering::Equal)
}

/// `record_image_eq`: as `record_image_cmp`, a column-count mismatch is an error only when the
/// shared columns are all equal.
pub(super) fn image_eq_value(ctx: &FuncCtx, a: &Datum, b: &Datum) -> Result<bool> {
    let (a, b) = (readable(ctx, 0, a)?, readable(ctx, 1, b)?);
    let (x, y) = record_pair(&a, &b)?;
    let (x, y) = image_columns(ctx, x, y);
    for (column, (&(l, p), &(r, q))) in x.iter().zip(&y).enumerate() {
        check_image_column(ctx, l, r, column)?;
        match (p.is_null(), q.is_null()) {
            (true, true) => continue,
            (true, false) | (false, true) => return Ok(false),
            (false, false) => {}
        }
        if image_bytes(p)? != image_bytes(q)? {
            return Ok(false);
        }
    }
    if x.len() != y.len() {
        return Err(column_count_error());
    }
    Ok(true)
}

/// Bitwise comparison of two lists of column values (`record_image_eq`): NULL matches only NULL,
/// and non-NULL values must encode to identical bytes. Shared with the executor's builtin
/// `suppress_redundant_updates_trigger`.
pub fn values_image_eq(x: &[Datum], y: &[Datum]) -> Result<bool> {
    if x.len() != y.len() {
        return Err(column_count_error());
    }
    for (p, q) in x.iter().zip(y.iter()) {
        match (p.is_null(), q.is_null()) {
            (true, true) => continue,
            (true, false) | (false, true) => return Ok(false),
            (false, false) => {}
        }
        if image_bytes(p)? != image_bytes(q)? {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(super) fn record_image_eq(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let (a, b) = two(args)?;
    Ok(Datum::Bool(image_eq_value(ctx, a, b)?))
}

pub(super) fn record_image_ne(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let (a, b) = two(args)?;
    Ok(Datum::Bool(!image_eq_value(ctx, a, b)?))
}

pub(super) fn record_image_lt(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let (a, b) = two(args)?;
    Ok(Datum::Bool(image_ord_value(ctx, a, b)? == Ordering::Less))
}

pub(super) fn record_image_gt(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let (a, b) = two(args)?;
    Ok(Datum::Bool(image_ord_value(ctx, a, b)? == Ordering::Greater))
}

pub(super) fn record_image_le(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let (a, b) = two(args)?;
    Ok(Datum::Bool(image_ord_value(ctx, a, b)? != Ordering::Greater))
}

pub(super) fn record_image_ge(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let (a, b) = two(args)?;
    Ok(Datum::Bool(image_ord_value(ctx, a, b)? != Ordering::Less))
}

pub(super) fn btrecordimagecmp(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let (a, b) = two(args)?;
    let v = match image_ord_value(ctx, a, b)? {
        Ordering::Less => -1,
        Ordering::Equal => 0,
        Ordering::Greater => 1,
    };
    Ok(Datum::Int4(v))
}

// ---------------------------------------------------------------------------------------------
// hash_record / hash_record_extended (rowtypes.c: result = (result << 5) - result + element_hash)
// ---------------------------------------------------------------------------------------------

/// Type of an anonymous record's field, read from its value (None = NULL / unknown type).
pub(crate) fn value_type(d: &Datum) -> Option<TypeId> {
    let oid = match d {
        Datum::Null => return None,
        Datum::Bool(_) => oids::BOOL,
        Datum::Int2(_) => oids::INT2,
        Datum::Int4(_) => oids::INT4,
        Datum::Int8(_) => oids::INT8,
        Datum::Float4(_) => oids::FLOAT4,
        Datum::Float8(_) => oids::FLOAT8,
        Datum::Numeric(_) => oids::NUMERIC,
        Datum::Text(_) => oids::TEXT,
        Datum::Bytea(_) => oids::BYTEA,
        Datum::Bits(_) => oids::VARBIT,
        Datum::Uuid(_) => oids::UUID,
        Datum::Date(_) => oids::DATE,
        Datum::Time(_) => oids::TIME,
        Datum::TimeTz(..) => oids::TIMETZ,
        Datum::Timestamp(_) => oids::TIMESTAMP,
        Datum::TimestampTz(_) => oids::TIMESTAMPTZ,
        Datum::Interval(_) => oids::INTERVAL,
        Datum::Json(_) => oids::JSON,
        Datum::Jsonb(_) => oids::JSONB,
        // `hash_element_ctx` takes the element type from the array value itself.
        Datum::Array(_) => oids::ANYARRAY,
        Datum::Oid(_) => oids::OID,
        Datum::Char(_) => oids::CHAR,
        Datum::Record(_) => oids::RECORD,
        Datum::TsVector(_) => oids::TSVECTOR,
        Datum::TsQuery(_) => oids::TSQUERY,
        Datum::Range(r) => r.type_oid,
        Datum::Multirange(m) => m.type_oid,
        Datum::Geo(g) => g.type_oid(),
        Datum::Inet(_) => oids::INET,
        Datum::MacAddr(_) => oids::MACADDR,
        Datum::MacAddr8(_) => oids::MACADDR8,
    };
    Some(TypeId::of(oid))
}

/// `hash_record` body. `ty` is the composite type (or anonymous `record`). Without a seed the
/// accumulation is uint32 and the result is returned zero-extended.
pub(crate) fn hash_record_value(ctx: &FuncCtx, ty: TypeId, vals: &Record, seed: Option<u64>) -> Result<u64> {
    let ty = own_type(ty, vals);
    let vals = &*record_version::readable(ctx.env, ctx.io.composite_mismatch, ty.oid, vals)?;
    let anonymous = ty.oid == oids::RECORD;
    let pairs: Vec<(TypeId, &Datum)> = if anonymous {
        if let Some(types) = anon_record::field_types(ctx.env, ty).filter(|ts| ts.len() == vals.len()) {
            types.iter().copied().zip(vals).collect()
        } else {
            let mut out = Vec::with_capacity(vals.len());
            for v in vals {
                match value_type(v) {
                    Some(t) => out.push((t, v)),
                    None => {
                        return Err(PgError::new(
                            SqlState::UNDEFINED_FUNCTION,
                            crate::hash_builtin::missing_hash_function("unknown", seed.is_some()),
                        ))
                    }
                }
            }
            out
        }
    } else {
        record_version::attributes(ctx.env, ty.oid, vals)?.into_iter().map(|(f, v)| (f.type_id, v)).collect()
    };
    let mut r32: u32 = 0;
    let mut r64: u64 = 0;
    for (tid, v) in pairs {
        // PG `hash_record`: look up the column's hash function before checking for NULL.
        let base = crate::registry::base_type(ctx.env, tid.oid);
        if tid.oid == oids::UNKNOWN || crate::hash_builtin::lacks_hash_opclass(base) {
            return Err(PgError::new(
                SqlState::UNDEFINED_FUNCTION,
                crate::hash_builtin::missing_hash_function(&names::display_name(ctx.env, tid.oid), seed.is_some()),
            ));
        }
        let eh: u64 = if v.is_null() { 0 } else { crate::hash_builtin::hash_element_ctx(ctx, tid.oid, v, seed)? };
        match seed {
            None => {
                let e = eh as u32;
                r32 = r32.wrapping_shl(5).wrapping_sub(r32).wrapping_add(e);
            }
            Some(_) => {
                r64 = r64.wrapping_shl(5).wrapping_sub(r64).wrapping_add(eh);
            }
        }
    }
    Ok(match seed {
        None => u64::from(r32),
        Some(_) => r64,
    })
}

pub(super) fn hash_record(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let a = args.first().ok_or_else(|| PgError::internal("hash_record called without arguments"))?;
    let h = hash_record_value(ctx, rec_type(ctx), record_values(a)?, None)?;
    Ok(Datum::Int4(h as u32 as i32))
}

pub(super) fn hash_record_extended(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let (a, seed) = two(args)?;
    let seed = seed.as_i64().ok_or_else(|| type_mismatch("Int8", seed))?;
    let h = hash_record_value(ctx, rec_type(ctx), record_values(a)?, Some(seed as u64))?;
    Ok(Datum::Int8(h as i64))
}
