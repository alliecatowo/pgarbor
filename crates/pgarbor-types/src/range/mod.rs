//! Range and multirange values: `int4range`, `numrange`, ..., `CREATE TYPE x AS RANGE`.
//!
//! A value carries the OID of its range type (as PostgreSQL's on-disk format does), so comparison,
//! output and the operators never need the declared type of the expression. The subtype and the
//! canonicalization rule come from [`TypeEnv::range_info`].
//!
//! Invariants kept by [`make_range`] and [`make_multirange`], and required everywhere else:
//! - an empty range is `bounds: None`; an unbounded side has no value and is never inclusive;
//! - a discrete range is stored in canonical `[)` form;
//! - the ranges of a multirange are sorted, non-empty, and neither overlap nor touch.
use crate::text::collate::with_collation;
use crate::compare;
use crate::context::TypeEnv;
use crate::datum::{type_mismatch, Datum, TypeId};
use crate::{oids, registry};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use std::cmp::Ordering;

pub(crate) mod agg;
pub(crate) mod funcs;
pub(crate) mod io;
pub mod period;

/// Lease ID of range behavior PGArbor does not implement.
const LEASE: &str = "TYP-RANGE";

/// One end of a range.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct RangeBound {
    /// `None` = unbounded on this side.
    pub value: Option<Datum>,
    pub inclusive: bool,
}

impl RangeBound {
    /// A bound at `value`, or the unbounded side for SQL NULL.
    pub fn new(value: Datum, inclusive: bool) -> RangeBound {
        if value.is_null() {
            RangeBound::INFINITE
        } else {
            RangeBound { value: Some(value), inclusive }
        }
    }
    pub const INFINITE: RangeBound = RangeBound { value: None, inclusive: false };

    fn flipped(&self) -> RangeBound {
        RangeBound { value: self.value.clone(), inclusive: !self.inclusive }
    }
}

/// A range value.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct Range {
    /// The range type (never a domain over it).
    pub type_oid: Oid,
    /// Lower and upper bound; `None` = the empty range.
    pub bounds: Option<(RangeBound, RangeBound)>,
}

impl Range {
    pub fn empty(type_oid: Oid) -> Range {
        Range { type_oid, bounds: None }
    }
    pub fn is_empty(&self) -> bool {
        self.bounds.is_none()
    }
    pub(crate) fn lower(&self) -> Option<&RangeBound> {
        self.bounds.as_ref().map(|b| &b.0)
    }
    pub(crate) fn upper(&self) -> Option<&RangeBound> {
        self.bounds.as_ref().map(|b| &b.1)
    }
    /// The bound values present in this range.
    pub fn values(&self) -> impl Iterator<Item = &Datum> {
        self.bounds.iter().flat_map(|(l, u)| [&l.value, &u.value]).filter_map(|v| v.as_ref())
    }
}

/// Bits of the flag byte PostgreSQL stores, sends and hashes for a range.
const FLAG_EMPTY: u8 = 0x01;
const FLAG_LOWER_INC: u8 = 0x02;
const FLAG_UPPER_INC: u8 = 0x04;
const FLAG_LOWER_INF: u8 = 0x08;
const FLAG_UPPER_INF: u8 = 0x10;

impl Range {
    pub(crate) fn flags(&self) -> u8 {
        let Some((lower, upper)) = &self.bounds else { return FLAG_EMPTY };
        let bit = |set: bool, flag: u8| if set { flag } else { 0 };
        bit(lower.inclusive, FLAG_LOWER_INC)
            | bit(upper.inclusive, FLAG_UPPER_INC)
            | bit(lower.value.is_none(), FLAG_LOWER_INF)
            | bit(upper.value.is_none(), FLAG_UPPER_INF)
    }

    /// Could [`Range::flags`] have produced this byte?
    pub(crate) fn valid_flags(flags: u8) -> bool {
        let both = |a: u8, b: u8| flags & a != 0 && flags & b != 0;
        flags == FLAG_EMPTY
            || (flags & !(FLAG_LOWER_INC | FLAG_UPPER_INC | FLAG_LOWER_INF | FLAG_UPPER_INF) == 0
                && !both(FLAG_LOWER_INC, FLAG_LOWER_INF)
                && !both(FLAG_UPPER_INC, FLAG_UPPER_INF))
    }

    /// How many bound values follow a flag byte.
    pub(crate) fn stored_bounds(flags: u8) -> usize {
        if flags & FLAG_EMPTY != 0 {
            return 0;
        }
        usize::from(flags & FLAG_LOWER_INF == 0) + usize::from(flags & FLAG_UPPER_INF == 0)
    }

    /// Rebuild a range from its flag byte, reading each stored bound in order. Bounds are taken as
    /// they are: untrusted input must still go through [`make_range`].
    pub(crate) fn from_flags(type_oid: Oid, flags: u8, mut next: impl FnMut() -> Result<Datum>) -> Result<Range> {
        if flags & FLAG_EMPTY != 0 {
            return Ok(Range::empty(type_oid));
        }
        let mut bound = |infinite: u8, inclusive: u8| -> Result<RangeBound> {
            if flags & infinite != 0 {
                return Ok(RangeBound::INFINITE);
            }
            Ok(RangeBound { value: Some(next()?), inclusive: flags & inclusive != 0 })
        };
        let lower = bound(FLAG_LOWER_INF, FLAG_LOWER_INC)?;
        let upper = bound(FLAG_UPPER_INF, FLAG_UPPER_INC)?;
        Ok(Range { type_oid, bounds: Some((lower, upper)) })
    }
}

/// A multirange value.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct Multirange {
    /// The multirange type (never a domain over it).
    pub type_oid: Oid,
    pub ranges: Vec<Range>,
}

/// How a discrete range type normalizes its bounds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Canonical {
    /// `int4range_canonical`
    Int4,
    /// `int8range_canonical`
    Int8,
    /// `daterange_canonical`
    Date,
}

impl Canonical {
    /// The rule implemented by a canonicalization function, by its C symbol.
    pub fn of_symbol(symbol: &str) -> Option<Canonical> {
        match symbol {
            "int4range_canonical" => Some(Canonical::Int4),
            "int8range_canonical" => Some(Canonical::Int8),
            "daterange_canonical" => Some(Canonical::Date),
            _ => None,
        }
    }
    /// The subtype whose values the rule steps through.
    pub fn subtype(self) -> Oid {
        match self {
            Canonical::Int4 => oids::INT4,
            Canonical::Int8 => oids::INT8,
            Canonical::Date => oids::DATE,
        }
    }
}

/// One `pg_range` row.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RangeInfo {
    pub range: Oid,
    pub subtype: Oid,
    pub multirange: Oid,
    pub collation: Oid,
    pub subopc: Oid,
    /// What the `rngcanonical` procedure does; `None` for a continuous range type.
    pub canonical: Option<Canonical>,
    /// `rngsubdiff` procedure, 0 = none.
    pub subdiff: Oid,
}

const fn builtin(range: Oid, subtype: Oid, multirange: Oid, subopc: Oid, canonical: Option<Canonical>, subdiff: Oid) -> RangeInfo {
    RangeInfo { range, subtype, multirange, collation: 0, subopc, canonical, subdiff }
}

/// The builtin `pg_range` rows, in OID order.
pub const BUILTIN_RANGES: [RangeInfo; 6] = [
    builtin(oids::INT4RANGE, oids::INT4, oids::INT4MULTIRANGE, 1978, Some(Canonical::Int4), 3922),
    builtin(oids::NUMRANGE, oids::NUMERIC, oids::NUMMULTIRANGE, 3125, None, 3924),
    builtin(oids::TSRANGE, oids::TIMESTAMP, oids::TSMULTIRANGE, 3128, None, 3929),
    builtin(oids::TSTZRANGE, oids::TIMESTAMPTZ, oids::TSTZMULTIRANGE, 3127, None, 3930),
    builtin(oids::DATERANGE, oids::DATE, oids::DATEMULTIRANGE, 3122, Some(Canonical::Date), 3925),
    builtin(oids::INT8RANGE, oids::INT8, oids::INT8MULTIRANGE, 3124, Some(Canonical::Int8), 3923),
];

/// Builtin row for a range type.
pub fn builtin_range_info(range: Oid) -> Option<RangeInfo> {
    BUILTIN_RANGES.iter().find(|r| r.range == range).copied()
}

/// Range type of a builtin multirange type.
pub fn builtin_range_of_multirange(multirange: Oid) -> Option<Oid> {
    BUILTIN_RANGES.iter().find(|r| r.multirange == multirange).map(|r| r.range)
}

/// `pg_range` row of `range`, or PG's internal cache error.
pub fn range_info(env: &dyn TypeEnv, range: Oid) -> Result<RangeInfo> {
    env.range_info(range).ok_or_else(|| PgError::internal(format!("cache lookup failed for range type {range}")))
}

/// Range type of a multirange type, or PG's internal cache error.
pub fn range_of_multirange(env: &dyn TypeEnv, multirange: Oid) -> Result<Oid> {
    env.range_of_multirange(multirange)
        .ok_or_else(|| PgError::internal(format!("cache lookup failed for multirange type {multirange}")))
}

/// Subtype of a range type or a domain over one; `None` for other types.
pub fn range_subtype_of(env: &dyn TypeEnv, oid: Oid) -> Option<Oid> {
    let range = range_of_multirange(env, oid).unwrap_or(oid);
    env.range_info(range).map(|r| r.subtype)
}

/// The subtype of a range type or of a domain over one; None for every other type.
pub fn range_subtype(env: &dyn TypeEnv, oid: Oid) -> Option<Oid> {
    env.range_info(registry::base_type(env, oid)).map(|r| r.subtype)
}

pub(crate) fn range_arg(d: &Datum) -> Result<&Range> {
    match d {
        Datum::Range(r) => Ok(r),
        other => Err(type_mismatch("range", other)),
    }
}

pub(crate) fn multirange_arg(d: &Datum) -> Result<&Multirange> {
    match d {
        Datum::Multirange(m) => Ok(m),
        other => Err(type_mismatch("multirange", other)),
    }
}

/// Compares bound values of one range type.
#[derive(Clone, Copy)]
pub(crate) struct Subtype<'a> {
    env: &'a dyn TypeEnv,
    subtype: Oid,
    /// `rngcollation`.
    collation: Oid,
    pub(crate) canonical: Option<Canonical>,
}

/// Which side of a range a bound limits.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Side {
    Lower,
    Upper,
}

impl Side {
    /// Where an unbounded side sorts relative to every finite bound.
    fn infinite_order(self) -> Ordering {
        match self {
            Side::Lower => Ordering::Less,
            Side::Upper => Ordering::Greater,
        }
    }
}

impl<'a> Subtype<'a> {
    pub(crate) fn of_range(env: &'a dyn TypeEnv, range: Oid) -> Result<Subtype<'a>> {
        let info = range_info(env, range)?;
        Ok(Subtype { env, subtype: info.subtype, collation: info.collation, canonical: info.canonical })
    }

    pub(crate) fn cmp_values(&self, a: &Datum, b: &Datum) -> Result<Ordering> {
        // The bounds are ordered by the collation of the range type, whatever that of the statement.
        with_collation(self.env, self.collation, |env| compare::cmp_datums(env, TypeId::of(self.subtype), a, b))
    }

    /// Order of two bounds by position on the number line, ignoring inclusivity.
    pub(crate) fn cmp_positions(&self, a: (&RangeBound, Side), b: (&RangeBound, Side)) -> Result<Ordering> {
        match (&a.0.value, &b.0.value) {
            (None, None) if a.1 == b.1 => Ok(Ordering::Equal),
            (None, _) => Ok(a.1.infinite_order()),
            (_, None) => Ok(b.1.infinite_order().reverse()),
            (Some(x), Some(y)) => self.cmp_values(x, y),
        }
    }

    /// Order of two bounds by the points they admit: `(5` starts after `[5`, and `5)` ends before `5]`.
    pub(crate) fn cmp_bounds(&self, a: (&RangeBound, Side), b: (&RangeBound, Side)) -> Result<Ordering> {
        let position = self.cmp_positions(a, b)?;
        if position != Ordering::Equal || a.0.value.is_none() {
            return Ok(position);
        }
        // Offset from the shared value: an exclusive lower bound sits just above it, an exclusive
        // upper bound just below it, and an inclusive bound exactly on it.
        let offset = |(bound, side): (&RangeBound, Side)| match (bound.inclusive, side) {
            (true, _) => 0,
            (false, Side::Lower) => 1,
            (false, Side::Upper) => -1,
        };
        Ok(offset(a).cmp(&offset(b)))
    }

    fn cmp_lower(&self, a: &RangeBound, b: &RangeBound) -> Result<Ordering> {
        self.cmp_bounds((a, Side::Lower), (b, Side::Lower))
    }

    fn cmp_upper(&self, a: &RangeBound, b: &RangeBound) -> Result<Ordering> {
        self.cmp_bounds((a, Side::Upper), (b, Side::Upper))
    }

    /// Default btree order: empty ranges first, then lower bound, then upper bound.
    pub(crate) fn cmp_ranges(&self, a: &Range, b: &Range) -> Result<Ordering> {
        match (&a.bounds, &b.bounds) {
            (None, None) => Ok(Ordering::Equal),
            (None, _) => Ok(Ordering::Less),
            (_, None) => Ok(Ordering::Greater),
            (Some((l1, u1)), Some((l2, u2))) => match self.cmp_lower(l1, l2)? {
                Ordering::Equal => self.cmp_upper(u1, u2),
                o => Ok(o),
            },
        }
    }

    /// Does `upper` end exactly where `lower` starts, with no gap and no shared point?
    fn bounds_adjacent(&self, type_oid: Oid, upper: &RangeBound, lower: &RangeBound) -> Result<bool> {
        match self.cmp_positions((upper, Side::Upper), (lower, Side::Lower))? {
            Ordering::Equal => Ok(upper.inclusive != lower.inclusive),
            Ordering::Greater => Ok(false),
            // A gap can only be closed when the subtype is discrete: adjacent means no value fits.
            Ordering::Less if self.canonical.is_none() => Ok(false),
            Ordering::Less => Ok(make_range(self.env, type_oid, upper.flipped(), lower.flipped())?.is_empty()),
        }
    }

    pub(crate) fn adjacent(&self, a: &Range, b: &Range) -> Result<bool> {
        let (Some((l1, u1)), Some((l2, u2))) = (&a.bounds, &b.bounds) else { return Ok(false) };
        Ok(self.bounds_adjacent(a.type_oid, u1, l2)? || self.bounds_adjacent(a.type_oid, u2, l1)?)
    }

    /// `a << b`
    pub(crate) fn before(&self, a: &Range, b: &Range) -> Result<bool> {
        let (Some(u1), Some(l2)) = (a.upper(), b.lower()) else { return Ok(false) };
        Ok(self.cmp_bounds((u1, Side::Upper), (l2, Side::Lower))?.is_lt())
    }

    /// `a &< b`: `a` does not extend right of `b`.
    pub(crate) fn overleft(&self, a: &Range, b: &Range) -> Result<bool> {
        let (Some(u1), Some(u2)) = (a.upper(), b.upper()) else { return Ok(false) };
        Ok(self.cmp_upper(u1, u2)?.is_le())
    }

    /// `a &> b`: `a` does not extend left of `b`.
    pub(crate) fn overright(&self, a: &Range, b: &Range) -> Result<bool> {
        let (Some(l1), Some(l2)) = (a.lower(), b.lower()) else { return Ok(false) };
        Ok(self.cmp_lower(l1, l2)?.is_ge())
    }

    pub(crate) fn overlaps(&self, a: &Range, b: &Range) -> Result<bool> {
        Ok(!a.is_empty() && !b.is_empty() && !self.before(a, b)? && !self.before(b, a)?)
    }

    /// `a @> b`
    pub(crate) fn contains(&self, a: &Range, b: &Range) -> Result<bool> {
        let Some((l2, u2)) = &b.bounds else { return Ok(true) };
        let Some((l1, u1)) = &a.bounds else { return Ok(false) };
        Ok(self.cmp_lower(l1, l2)?.is_le() && self.cmp_upper(u1, u2)?.is_ge())
    }

    pub(crate) fn contains_value(&self, a: &Range, value: &Datum) -> Result<bool> {
        let Some((lower, upper)) = &a.bounds else { return Ok(false) };
        if let Some(l) = &lower.value {
            match self.cmp_values(l, value)? {
                Ordering::Greater => return Ok(false),
                Ordering::Equal if !lower.inclusive => return Ok(false),
                _ => {}
            }
        }
        if let Some(u) = &upper.value {
            match self.cmp_values(u, value)? {
                Ordering::Less => return Ok(false),
                Ordering::Equal if !upper.inclusive => return Ok(false),
                _ => {}
            }
        }
        Ok(true)
    }

    pub(crate) fn intersect(&self, a: &Range, b: &Range) -> Result<Range> {
        let (Some((l1, u1)), Some((l2, u2))) = (&a.bounds, &b.bounds) else { return Ok(Range::empty(a.type_oid)) };
        if !self.overlaps(a, b)? {
            return Ok(Range::empty(a.type_oid));
        }
        let lower = if self.cmp_lower(l1, l2)?.is_ge() { l1 } else { l2 };
        let upper = if self.cmp_upper(u1, u2)?.is_le() { u1 } else { u2 };
        make_range(self.env, a.type_oid, lower.clone(), upper.clone())
    }

    /// Smallest range containing both inputs; `strict` rejects inputs with a gap between them.
    pub(crate) fn union(&self, a: &Range, b: &Range, strict: bool) -> Result<Range> {
        let Some((l1, u1)) = &a.bounds else { return Ok(b.clone()) };
        let Some((l2, u2)) = &b.bounds else { return Ok(a.clone()) };
        if strict && !self.overlaps(a, b)? && !self.adjacent(a, b)? {
            return Err(PgError::new(SqlState::DATA_EXCEPTION, "result of range union would not be contiguous"));
        }
        let lower = if self.cmp_lower(l1, l2)?.is_lt() { l1 } else { l2 };
        let upper = if self.cmp_upper(u1, u2)?.is_gt() { u1 } else { u2 };
        make_range(self.env, a.type_oid, lower.clone(), upper.clone())
    }

    /// The parts of `a` left of and right of `b` (each `None` when nothing remains there).
    pub(crate) fn subtract(&self, a: &Range, b: &Range) -> Result<(Option<Range>, Option<Range>)> {
        let Some((l1, u1)) = &a.bounds else { return Ok((None, None)) };
        let Some((l2, u2)) = &b.bounds else { return Ok((Some(a.clone()), None)) };
        if self.before(a, b)? {
            return Ok((Some(a.clone()), None));
        }
        if self.before(b, a)? {
            return Ok((None, Some(a.clone())));
        }
        let nonempty = |r: Range| if r.is_empty() { None } else { Some(r) };
        let left = if self.cmp_lower(l1, l2)?.is_lt() {
            nonempty(make_range(self.env, a.type_oid, l1.clone(), l2.flipped())?)
        } else {
            None
        };
        let right = if self.cmp_upper(u1, u2)?.is_gt() {
            nonempty(make_range(self.env, a.type_oid, u2.flipped(), u1.clone())?)
        } else {
            None
        };
        Ok((left, right))
    }
}

fn out_of_range(what: &str) -> PgError {
    PgError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, format!("{what} out of range"))
}

/// The value after `d` in a discrete subtype.
fn successor(rule: Canonical, d: &Datum) -> Result<Datum> {
    match (rule, d) {
        (Canonical::Int4, Datum::Int4(v)) => v.checked_add(1).map(Datum::Int4).ok_or_else(|| out_of_range("integer")),
        (Canonical::Int8, Datum::Int8(v)) => v.checked_add(1).map(Datum::Int8).ok_or_else(|| out_of_range("bigint")),
        (Canonical::Date, Datum::Date(v)) => crate::datetime::date::next_day(*v)
            .map(Datum::Date)
            .ok_or_else(|| PgError::new(SqlState::DATETIME_VALUE_OUT_OF_RANGE, "date out of range")),
        (_, other) => Err(type_mismatch("discrete range bound", other)),
    }
}

/// Is `d` one of the special dates `infinity` / `-infinity`, which have no successor?
fn is_special_date(d: &Datum) -> bool {
    matches!(d, Datum::Date(crate::datum::DATE_INFINITY | crate::datum::DATE_NEG_INFINITY))
}

/// Rewrite a bound of a discrete range to its `[)` form.
fn canonical_bound(rule: Canonical, bound: RangeBound, want_inclusive: bool) -> Result<RangeBound> {
    match &bound.value {
        Some(v) if bound.inclusive != want_inclusive && !is_special_date(v) => {
            Ok(RangeBound { value: Some(successor(rule, v)?), inclusive: want_inclusive })
        }
        _ => Ok(bound),
    }
}

/// Do these bounds admit no value? Inverted bounds are PG's 22000 error.
fn bounds_empty(sub: &Subtype, lower: &RangeBound, upper: &RangeBound) -> Result<bool> {
    let (Some(l), Some(u)) = (&lower.value, &upper.value) else { return Ok(false) };
    match sub.cmp_values(l, u)? {
        Ordering::Greater => Err(PgError::new(
            SqlState::DATA_EXCEPTION,
            "range lower bound must be less than or equal to range upper bound",
        )),
        Ordering::Equal => Ok(!(lower.inclusive && upper.inclusive)),
        Ordering::Less => Ok(false),
    }
}

/// Build a range from its bounds: checks their order, detects emptiness and canonicalizes.
pub fn make_range(env: &dyn TypeEnv, type_oid: Oid, lower: RangeBound, upper: RangeBound) -> Result<Range> {
    let sub = Subtype::of_range(env, type_oid)?;
    if bounds_empty(&sub, &lower, &upper)? {
        return Ok(Range::empty(type_oid));
    }
    let Some(rule) = sub.canonical else {
        return Ok(Range { type_oid, bounds: Some((lower, upper)) });
    };
    let lower = canonical_bound(rule, lower, true)?;
    let upper = canonical_bound(rule, upper, false)?;
    let bounds = if bounds_empty(&sub, &lower, &upper)? { None } else { Some((lower, upper)) };
    Ok(Range { type_oid, bounds })
}

/// Build a multirange: sorts, drops empty ranges, and joins ranges that overlap or touch.
pub fn make_multirange(env: &dyn TypeEnv, type_oid: Oid, ranges: Vec<Range>) -> Result<Multirange> {
    let mut ranges: Vec<Range> = ranges.into_iter().filter(|r| !r.is_empty()).collect();
    let Some(first) = ranges.first() else { return Ok(Multirange { type_oid, ranges }) };
    let sub = Subtype::of_range(env, first.type_oid)?;
    let mut failed = None;
    ranges.sort_by(|a, b| {
        sub.cmp_ranges(a, b).unwrap_or_else(|e| {
            failed.get_or_insert(e);
            Ordering::Equal
        })
    });
    if let Some(e) = failed {
        return Err(e);
    }
    let mut out: Vec<Range> = Vec::with_capacity(ranges.len());
    for r in ranges {
        if let Some(last) = out.last_mut() {
            if sub.overlaps(last, &r)? || sub.adjacent(last, &r)? {
                *last = sub.union(last, &r, false)?;
                continue;
            }
        }
        out.push(r);
    }
    Ok(Multirange { type_oid, ranges: out })
}

/// Default btree order of two ranges of one type.
pub(crate) fn cmp_range(env: &dyn TypeEnv, a: &Range, b: &Range) -> Result<Ordering> {
    Subtype::of_range(env, a.type_oid)?.cmp_ranges(a, b)
}

/// Default btree order of two multiranges of one type: range by range, then by count.
pub(crate) fn cmp_multirange(env: &dyn TypeEnv, a: &Multirange, b: &Multirange) -> Result<Ordering> {
    if let Some(first) = a.ranges.first() {
        let sub = Subtype::of_range(env, first.type_oid)?;
        for (x, y) in a.ranges.iter().zip(&b.ranges) {
            let o = sub.cmp_ranges(x, y)?;
            if o != Ordering::Equal {
                return Ok(o);
            }
        }
    }
    Ok(a.ranges.len().cmp(&b.ranges.len()))
}

#[cfg(test)]
mod tests;
