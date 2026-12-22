//! Periods of temporal keys. A period is a range or a multirange.
use super::funcs::{contains, intersect_multiranges, overlaps, span};
use super::{make_multirange, range_info, range_of_multirange, Multirange, Subtype};
use crate::context::TypeEnv;
use crate::datum::{type_mismatch, Datum};
use pgarbor_common::{Oid, Result};

fn range_type(env: &dyn TypeEnv, period: &Datum) -> Result<Oid> {
    match period {
        Datum::Range(r) => Ok(r.type_oid),
        Datum::Multirange(m) => range_of_multirange(env, m.type_oid),
        other => Err(type_mismatch("range", other)),
    }
}

/// `a && b`.
pub fn overlap(env: &dyn TypeEnv, a: &Datum, b: &Datum) -> Result<bool> {
    overlaps(&Subtype::of_range(env, range_type(env, a)?)?, span(a)?, span(b)?)
}

/// `inner <@ outer`.
pub fn contained_by(env: &dyn TypeEnv, inner: &Datum, outer: &Datum) -> Result<bool> {
    contains(&Subtype::of_range(env, range_type(env, inner)?)?, span(outer)?, span(inner)?)
}

/// `period <@ range_agg(cover)`, or `period * within <@ range_agg(cover)`. Without any `cover` nothing is
/// covered, not even the empty period: the aggregate is NULL.
pub fn is_covered(env: &dyn TypeEnv, period: &Datum, within: Option<&Datum>, cover: &[Datum]) -> Result<bool> {
    if cover.is_empty() {
        return Ok(false);
    }
    let range = range_type(env, period)?;
    let multirange = range_info(env, range)?.multirange;
    let whole = |d: &Datum| -> Result<Multirange> { Ok(Multirange { type_oid: multirange, ranges: span(d)?.to_vec() }) };
    let mut part = whole(period)?;
    if let Some(within) = within {
        part = intersect_multiranges(env, &part, &whole(within)?)?;
    }
    let mut ranges = Vec::new();
    for period in cover {
        ranges.extend_from_slice(span(period)?);
    }
    let cover = make_multirange(env, multirange, ranges)?;
    contains(&Subtype::of_range(env, range)?, &cover.ranges, &part.ranges)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::oids::INT4RANGE;
    use crate::range::{make_range, RangeBound};
    use crate::registry::builtin_env;

    fn range(lower: i32, upper: i32) -> Datum {
        let bound = |v, inclusive| RangeBound { value: Some(Datum::Int4(v)), inclusive };
        Datum::Range(Box::new(make_range(builtin_env(), INT4RANGE, bound(lower, true), bound(upper, false)).expect("range")))
    }

    #[test]
    fn a_period_is_covered_by_the_union() {
        let env = builtin_env();
        let covered = |period: Datum, within: Option<&Datum>, cover: &[Datum]| is_covered(env, &period, within, cover).expect("covered");
        let cover = [range(5, 9), range(1, 5)];
        assert!(covered(range(2, 9), None, &cover));
        assert!(!covered(range(2, 10), None, &cover));
        assert!(!covered(range(2, 7), None, &[range(1, 4), range(5, 9)]));
        assert!(covered(range(0, 20), Some(&range(3, 6)), &cover));
        assert!(covered(range(1, 1), None, &cover));
        assert!(!covered(range(1, 1), None, &[]));
        assert!(overlap(env, &range(1, 3), &range(2, 4)).expect("overlap"));
        assert!(!overlap(env, &range(1, 3), &range(3, 4)).expect("overlap"));
        assert!(contained_by(env, &range(2, 3), &range(1, 3)).expect("contained"));
    }
}
