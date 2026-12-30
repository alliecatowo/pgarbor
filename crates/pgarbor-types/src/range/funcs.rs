//! SQL-callable range and multirange functions, dispatched by `prosrc`.
//!
//! The mixed range/multirange operators share one implementation per relation by viewing a range as
//! the zero- or one-element list of its non-empty ranges ([`span`]).
use super::{
    cmp_multirange, cmp_range, make_multirange, make_range, multirange_arg, range_arg, range_info, range_of_multirange,
    Multirange, Range, RangeBound, Subtype,
};
use crate::hash_builtin::hash_element_ctx;
use crate::catalog_data::BuiltinProc;
use crate::compare::{pg_hash_uint32, pg_hash_uint32_extended};
use crate::context::{FuncCtx, TypeEnv};
use crate::datum::{type_mismatch, Datum};
use crate::func::{FuncImpl, ScalarFn, SetIter};
use crate::numeric::Numeric;
use crate::registry;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use std::cmp::Ordering;

/// Function registry hook (see `crate::func`).
pub(crate) fn lookup(proc: &BuiltinProc) -> Option<FuncImpl> {
    lookup_prosrc(proc.prosrc)
}

/// Implementation of a range support function by C symbol. Also used for the constructors that
/// `CREATE TYPE ... AS RANGE` creates, which are `LANGUAGE internal` functions with these symbols.
pub fn lookup_prosrc(prosrc: &str) -> Option<FuncImpl> {
    let f: ScalarFn = match prosrc {
        "range_constructor2" => |a, c| construct(a, c, true, false),
        "range_constructor3" => constructor3,
        "multirange_constructor0" | "multirange_constructor1" | "multirange_constructor2" => construct_multirange,

        "range_lower" => |a, _| Ok(bound_value(range_arg(&a[0])?.lower())),
        "range_upper" => |a, _| Ok(bound_value(range_arg(&a[0])?.upper())),
        "range_empty" => |a, _| Ok(Datum::Bool(range_arg(&a[0])?.is_empty())),
        "range_lower_inc" => |a, _| Ok(is_inclusive(range_arg(&a[0])?.lower())),
        "range_upper_inc" => |a, _| Ok(is_inclusive(range_arg(&a[0])?.upper())),
        "range_lower_inf" => |a, _| Ok(is_infinite(range_arg(&a[0])?.lower())),
        "range_upper_inf" => |a, _| Ok(is_infinite(range_arg(&a[0])?.upper())),
        "multirange_lower" => |a, _| Ok(bound_value(first_lower(multirange_arg(&a[0])?))),
        "multirange_upper" => |a, _| Ok(bound_value(last_upper(multirange_arg(&a[0])?))),
        "multirange_empty" => |a, _| Ok(Datum::Bool(multirange_arg(&a[0])?.ranges.is_empty())),
        "multirange_lower_inc" => |a, _| Ok(is_inclusive(first_lower(multirange_arg(&a[0])?))),
        "multirange_upper_inc" => |a, _| Ok(is_inclusive(last_upper(multirange_arg(&a[0])?))),
        "multirange_lower_inf" => |a, _| Ok(is_infinite(first_lower(multirange_arg(&a[0])?))),
        "multirange_upper_inf" => |a, _| Ok(is_infinite(last_upper(multirange_arg(&a[0])?))),

        "range_eq" | "multirange_eq" => |a, c| ordered(a, c, Ordering::is_eq),
        "range_ne" | "multirange_ne" => |a, c| ordered(a, c, Ordering::is_ne),
        "range_lt" | "multirange_lt" => |a, c| ordered(a, c, Ordering::is_lt),
        "range_le" | "multirange_le" => |a, c| ordered(a, c, Ordering::is_le),
        "range_gt" | "multirange_gt" => |a, c| ordered(a, c, Ordering::is_gt),
        "range_ge" | "multirange_ge" => |a, c| ordered(a, c, Ordering::is_ge),
        "range_cmp" | "multirange_cmp" => |a, c| Ok(Datum::Int4(order(a, c)? as i32)),
        "hash_range" | "hash_multirange" => |a, c| Ok(Datum::Int4(hash(c, &a[0], None)? as u32 as i32)),
        "hash_range_extended" | "hash_multirange_extended" => |a, c| match &a[1] {
            Datum::Int8(seed) => Ok(Datum::Int8(hash(c, &a[0], Some(*seed as u64))? as i64)),
            other => Err(type_mismatch("int8", other)),
        },

        "range_overlaps" | "range_overlaps_multirange" | "multirange_overlaps_range"
        | "multirange_overlaps_multirange" => |a, c| relation(a, c, overlaps),
        "range_contains" | "range_contains_multirange" | "multirange_contains_range"
        | "multirange_contains_multirange" => |a, c| relation(a, c, contains),
        "range_contained_by" | "multirange_contained_by_range" | "range_contained_by_multirange"
        | "multirange_contained_by_multirange" => |a, c| relation(a, c, |s, x, y| contains(s, y, x)),
        "range_contains_elem" | "multirange_contains_elem" => |a, c| contains_element(c, &a[0], &a[1]),
        "elem_contained_by_range" | "elem_contained_by_multirange" => |a, c| contains_element(c, &a[1], &a[0]),
        "range_adjacent" | "range_adjacent_multirange" | "multirange_adjacent_range"
        | "multirange_adjacent_multirange" => |a, c| relation(a, c, adjacent),
        "range_before" | "range_before_multirange" | "multirange_before_range" | "multirange_before_multirange" => {
            |a, c| relation(a, c, before)
        }
        "range_after" | "range_after_multirange" | "multirange_after_range" | "multirange_after_multirange" => {
            |a, c| relation(a, c, |s, x, y| before(s, y, x))
        }
        "range_overleft" | "range_overleft_multirange" | "multirange_overleft_range"
        | "multirange_overleft_multirange" => |a, c| {
            relation(a, c, |s, x, y| both(x.last(), y.last(), |x, y| s.overleft(x, y)))
        },
        "range_overright" | "range_overright_multirange" | "multirange_overright_range"
        | "multirange_overright_multirange" => |a, c| {
            relation(a, c, |s, x, y| both(x.first(), y.first(), |x, y| s.overright(x, y)))
        },

        "range_union" => |a, c| range_union(a, c, true),
        "range_merge" => |a, c| range_union(a, c, false),
        "range_merge_from_multirange" => merge_multirange,
        "range_intersect" | "range_intersect_agg_transfn" => |a, c| {
            let (x, y) = (range_arg(&a[0])?, range_arg(&a[1])?);
            Ok(Datum::Range(Box::new(subtype_of(c, x)?.intersect(x, y)?)))
        },
        "range_minus" => range_minus,
        "multirange_union" => |a, c| {
            let (x, y) = (multirange_arg(&a[0])?, multirange_arg(&a[1])?);
            let ranges = x.ranges.iter().chain(&y.ranges).cloned().collect();
            Ok(Datum::Multirange(Box::new(make_multirange(c.env, x.type_oid, ranges)?)))
        },
        "multirange_intersect" | "multirange_intersect_agg_transfn" => |a, c| {
            let r = intersect_multiranges(c.env, multirange_arg(&a[0])?, multirange_arg(&a[1])?)?;
            Ok(Datum::Multirange(Box::new(r)))
        },
        "multirange_minus" => multirange_minus,

        "int4range_canonical" | "int8range_canonical" | "daterange_canonical" => |a, c| {
            let r = range_arg(&a[0])?;
            match &r.bounds {
                None => Ok(a[0].clone()),
                Some((l, u)) => Ok(Datum::Range(Box::new(make_range(c.env, r.type_oid, l.clone(), u.clone())?))),
            }
        },
        "int4range_subdiff" | "int8range_subdiff" | "daterange_subdiff" | "numrange_subdiff" | "tsrange_subdiff"
        | "tstzrange_subdiff" => subtype_diff,

        "multirange_unnest" => return Some(FuncImpl::Set(unnest)),
        _ => return None,
    };
    Some(FuncImpl::Scalar(f))
}

fn subtype_of<'a>(ctx: &FuncCtx<'a>, r: &Range) -> Result<Subtype<'a>> {
    Subtype::of_range(ctx.env, r.type_oid)
}

/// The type a constructor builds: the call's result type, below any domain.
fn result_oid(ctx: &FuncCtx) -> Oid {
    registry::base_type(ctx.env, ctx.result_type.oid)
}

fn construct(args: &[Datum], ctx: &FuncCtx, lower_inclusive: bool, upper_inclusive: bool) -> Result<Datum> {
    let lower = RangeBound::new(args[0].clone(), lower_inclusive);
    let upper = RangeBound::new(args[1].clone(), upper_inclusive);
    Ok(Datum::Range(Box::new(make_range(ctx.env, result_oid(ctx), lower, upper)?)))
}

fn constructor3(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let flags = match &args[2] {
        Datum::Null => {
            return Err(PgError::new(
                SqlState::DATA_EXCEPTION,
                "range constructor flags argument must not be null",
            ));
        }
        Datum::Text(s) => s.as_str(),
        other => return Err(type_mismatch("text", other)),
    };
    let (lower, upper) = match flags {
        "[]" => (true, true),
        "[)" => (true, false),
        "(]" => (false, true),
        "()" => (false, false),
        _ => {
            return Err(PgError::new(SqlState::SYNTAX_ERROR, "invalid range bound flags")
                .with_hint("Valid values are \"[]\", \"[)\", \"(]\", and \"()\"."));
        }
    };
    construct(args, ctx, lower, upper)
}

/// All three constructors: no argument, one range, or the variadic array of ranges.
fn construct_multirange(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let ranges = match args.first() {
        None => Vec::new(),
        Some(Datum::Range(r)) => vec![(**r).clone()],
        Some(Datum::Array(a)) => {
            if a.dims.len() > 1 {
                return Err(PgError::new(
                    SqlState::CARDINALITY_VIOLATION,
                    "multiranges cannot be constructed from multidimensional arrays",
                ));
            }
            a.items
                .iter()
                .map(|item| match item {
                    Datum::Null => Err(PgError::new(
                        SqlState::NULL_VALUE_NOT_ALLOWED,
                        "multirange values cannot contain null members",
                    )),
                    other => range_arg(other).cloned(),
                })
                .collect::<Result<Vec<_>>>()?
        }
        Some(other) => return Err(type_mismatch("range", other)),
    };
    // `multirange(anyrange)` is declared polymorphic; the result type names the concrete multirange.
    Ok(Datum::Multirange(Box::new(make_multirange(ctx.env, result_oid(ctx), ranges)?)))
}

fn first_lower(m: &Multirange) -> Option<&RangeBound> {
    m.ranges.first().and_then(|r| r.lower())
}

fn last_upper(m: &Multirange) -> Option<&RangeBound> {
    m.ranges.last().and_then(|r| r.upper())
}

fn bound_value(b: Option<&RangeBound>) -> Datum {
    b.and_then(|b| b.value.clone()).unwrap_or(Datum::Null)
}

fn is_inclusive(b: Option<&RangeBound>) -> Datum {
    Datum::Bool(b.is_some_and(|b| b.inclusive))
}

fn is_infinite(b: Option<&RangeBound>) -> Datum {
    Datum::Bool(b.is_some_and(|b| b.value.is_none()))
}

fn order(args: &[Datum], ctx: &FuncCtx) -> Result<Ordering> {
    match (&args[0], &args[1]) {
        (Datum::Range(a), Datum::Range(b)) => cmp_range(ctx.env, a, b),
        (Datum::Multirange(a), Datum::Multirange(b)) => cmp_multirange(ctx.env, a, b),
        (_, other) => Err(type_mismatch("range", other)),
    }
}

fn ordered(args: &[Datum], ctx: &FuncCtx, accept: fn(Ordering) -> bool) -> Result<Datum> {
    Ok(Datum::Bool(accept(order(args, ctx)?)))
}

/// The non-empty ranges of a range or multirange, in order.
pub(super) fn span(d: &Datum) -> Result<&[Range]> {
    match d {
        Datum::Range(r) if r.is_empty() => Ok(&[]),
        Datum::Range(r) => Ok(std::slice::from_ref(&**r)),
        Datum::Multirange(m) => Ok(&m.ranges),
        other => Err(type_mismatch("range", other)),
    }
}

type Relation = fn(&Subtype, &[Range], &[Range]) -> Result<bool>;

fn relation(args: &[Datum], ctx: &FuncCtx, holds: Relation) -> Result<Datum> {
    let type_oid = match (&args[0], &args[1]) {
        (Datum::Range(r), _) | (_, Datum::Range(r)) => r.type_oid,
        (Datum::Multirange(m), _) => range_of_multirange(ctx.env, m.type_oid)?,
        (other, _) => return Err(type_mismatch("range", other)),
    };
    let sub = Subtype::of_range(ctx.env, type_oid)?;
    Ok(Datum::Bool(holds(&sub, span(&args[0])?, span(&args[1])?)?))
}

/// Applies `test` when both sides have a range; relations of an empty side are false.
fn both(a: Option<&Range>, b: Option<&Range>, test: impl Fn(&Range, &Range) -> Result<bool>) -> Result<bool> {
    match (a, b) {
        (Some(a), Some(b)) => test(a, b),
        _ => Ok(false),
    }
}

pub(super) fn overlaps(sub: &Subtype, a: &[Range], b: &[Range]) -> Result<bool> {
    // Both lists are sorted and disjoint, so the earlier range can always be passed over.
    let (mut i, mut j) = (0, 0);
    while let (Some(x), Some(y)) = (a.get(i), b.get(j)) {
        if sub.before(x, y)? {
            i += 1;
        } else if sub.before(y, x)? {
            j += 1;
        } else {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(super) fn contains(sub: &Subtype, a: &[Range], b: &[Range]) -> Result<bool> {
    let mut candidates = a.iter().peekable();
    for inner in b {
        while let Some(outer) = candidates.peek() {
            if !sub.before(outer, inner)? {
                break;
            }
            candidates.next();
        }
        match candidates.peek() {
            Some(outer) if sub.contains(outer, inner)? => {}
            _ => return Ok(false),
        }
    }
    Ok(true)
}

fn adjacent(sub: &Subtype, a: &[Range], b: &[Range]) -> Result<bool> {
    // Only the outermost ends can touch: anything else would lie inside the other operand's span.
    let ends_at = |x: Option<&Range>, y: Option<&Range>| {
        both(x, y, |x, y| match (x.upper(), y.lower()) {
            (Some(u), Some(l)) => sub.bounds_adjacent(x.type_oid, u, l),
            _ => Ok(false),
        })
    };
    Ok(ends_at(a.last(), b.first())? || ends_at(b.last(), a.first())?)
}

fn before(sub: &Subtype, a: &[Range], b: &[Range]) -> Result<bool> {
    both(a.last(), b.first(), |x, y| sub.before(x, y))
}

fn contains_element(ctx: &FuncCtx, container: &Datum, value: &Datum) -> Result<Datum> {
    let ranges = span(container)?;
    let Some(first) = ranges.first() else { return Ok(Datum::Bool(false)) };
    let sub = subtype_of(ctx, first)?;
    for r in ranges {
        if sub.contains_value(r, value)? {
            return Ok(Datum::Bool(true));
        }
    }
    Ok(Datum::Bool(false))
}

fn range_union(args: &[Datum], ctx: &FuncCtx, strict: bool) -> Result<Datum> {
    let (a, b) = (range_arg(&args[0])?, range_arg(&args[1])?);
    Ok(Datum::Range(Box::new(subtype_of(ctx, a)?.union(a, b, strict)?)))
}

fn merge_multirange(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let m = multirange_arg(&args[0])?;
    let range = match (m.ranges.first(), m.ranges.last()) {
        (Some(first), Some(last)) => subtype_of(ctx, first)?.union(first, last, false)?,
        _ => Range::empty(range_of_multirange(ctx.env, m.type_oid)?),
    };
    Ok(Datum::Range(Box::new(range)))
}

fn range_minus(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let (a, b) = (range_arg(&args[0])?, range_arg(&args[1])?);
    let range = match subtype_of(ctx, a)?.subtract(a, b)? {
        (Some(_), Some(_)) => {
            return Err(PgError::new(
                SqlState::DATA_EXCEPTION,
                "result of range difference would not be contiguous",
            ));
        }
        (Some(r), None) | (None, Some(r)) => r,
        (None, None) => Range::empty(a.type_oid),
    };
    Ok(Datum::Range(Box::new(range)))
}

pub(super) fn intersect_multiranges(env: &dyn TypeEnv, a: &Multirange, b: &Multirange) -> Result<Multirange> {
    let mut out = Vec::new();
    if let Some(first) = a.ranges.first() {
        let sub = Subtype::of_range(env, first.type_oid)?;
        let (mut i, mut j) = (0, 0);
        while let (Some(x), Some(y)) = (a.ranges.get(i), b.ranges.get(j)) {
            let common = sub.intersect(x, y)?;
            if !common.is_empty() {
                out.push(common);
            }
            // The range that ends first cannot meet anything further along the other list.
            if sub.overleft(x, y)? {
                i += 1;
            } else {
                j += 1;
            }
        }
    }
    make_multirange(env, a.type_oid, out)
}

fn multirange_minus(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let (a, b) = (multirange_arg(&args[0])?, multirange_arg(&args[1])?);
    let mut out = Vec::new();
    for range in &a.ranges {
        let sub = subtype_of(ctx, range)?;
        let mut rest = Some(range.clone());
        for cut in &b.ranges {
            let Some(current) = rest.take() else { break };
            let (left, right) = sub.subtract(&current, cut)?;
            out.extend(left);
            rest = right;
        }
        out.extend(rest);
    }
    Ok(Datum::Multirange(Box::new(make_multirange(ctx.env, a.type_oid, out)?)))
}

fn unnest(args: &[Datum], _ctx: &FuncCtx) -> Result<SetIter> {
    let ranges = multirange_arg(&args[0])?.ranges.clone();
    Ok(Box::new(ranges.into_iter().map(|r| Ok(Datum::Range(Box::new(r))))))
}

/// The `subtype_diff` functions of the builtin ranges: `a - b` as float8 (seconds for timestamps).
fn subtype_diff(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let micros = |a: i64, b: i64| (a as f64 - b as f64) / 1_000_000.0;
    Ok(Datum::Float8(match (&args[0], &args[1]) {
        (Datum::Int4(a), Datum::Int4(b)) => f64::from(*a) - f64::from(*b),
        (Datum::Int8(a), Datum::Int8(b)) => *a as f64 - *b as f64,
        (Datum::Date(a), Datum::Date(b)) => f64::from(*a) - f64::from(*b),
        (Datum::Timestamp(a), Datum::Timestamp(b)) | (Datum::TimestampTz(a), Datum::TimestampTz(b)) => micros(*a, *b),
        (Datum::Numeric(a), Datum::Numeric(b)) => numeric_diff(a, b)?,
        (other, _) => return Err(type_mismatch("range subtype", other)),
    }))
}

/// `numrange_subdiff` (PostgreSQL 18.7): a difference beyond the numeric range saturates to an
/// infinity of its sign, rather than raising an error.
fn numeric_diff(a: &Numeric, b: &Numeric) -> Result<f64> {
    match crate::numeric::arith::sub(a, b) {
        Ok(d) => numeric_to_f64_no_overflow(&d),
        Err(e) if e.sqlstate == SqlState::NUMERIC_VALUE_OUT_OF_RANGE => {
            Ok(if a.pg_cmp(b).is_lt() { f64::NEG_INFINITY } else { f64::INFINITY })
        }
        Err(e) => Err(e),
    }
}

/// `numeric_float8_no_overflow`: the double nearest to the value, infinite beyond the range and
/// zero below it, as strtod gives.
fn numeric_to_f64_no_overflow(d: &Numeric) -> Result<f64> {
    match d {
        Numeric::Finite(_) => {
            let text = crate::numeric::io::format_numeric(d)?;
            text.parse::<f64>().map_err(|_| PgError::internal(format!("cannot parse numeric text {text} as double precision")))
        }
        _ => crate::numeric::funcs::to_f64(d),
    }
}

/// PostgreSQL's hash value (`hash_range`, `hash_multirange`), or the seeded 64-bit variant.
pub(crate) fn hash(ctx: &FuncCtx<'_>, d: &Datum, seed: Option<u64>) -> Result<u64> {
    match d {
        Datum::Range(r) => hash_one(ctx, r, seed),
        Datum::Multirange(m) => {
            let mut result: u64 = 1;
            for r in &m.ranges {
                result = (result << 5).wrapping_sub(result).wrapping_add(hash_one(ctx, r, seed)?);
            }
            Ok(if seed.is_some() { result } else { result & u64::from(u32::MAX) })
        }
        other => Err(type_mismatch("range", other)),
    }
}

fn hash_one(ctx: &FuncCtx<'_>, r: &Range, seed: Option<u64>) -> Result<u64> {
    let subtype = range_info(ctx.env, r.type_oid)?.subtype;
    let bound = |b: Option<&RangeBound>| match b.and_then(|b| b.value.as_ref()) {
        Some(v) => hash_element_ctx(ctx, subtype, v, seed),
        None => Ok(0),
    };
    let flags = u32::from(r.flags());
    let (lower, upper) = (bound(r.lower())?, bound(r.upper())?);
    Ok(match seed {
        None => u64::from((pg_hash_uint32(flags)? ^ lower as u32).rotate_left(1) ^ upper as u32),
        Some(seed) => {
            let h = pg_hash_uint32_extended(flags, seed)? ^ lower;
            // Rotate each 32-bit half left by one, carrying the bits across as PG's macro does.
            let rotated = ((h << 1) & 0xffff_fffe_ffff_fffe) | ((h >> 31) & 0x0000_0001_0000_0001);
            rotated ^ upper
        }
    })
}
