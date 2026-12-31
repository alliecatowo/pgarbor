//! Hash bucket, merge-span, and group-count estimation helpers (split from `join_size.rs`).
use pgarbor_common::Result;
use pgarbor_sql::ir::{BoundExpr, ColumnRef};
use pgarbor_types::TypeId;

use crate::context::PlannerState;
use crate::join_cost::Span;
use crate::logical::{LogicalPlan, LogicalScan};
use crate::narrow::scan_of;
use crate::plan::JoinType;
use crate::pushdown::is_volatile;
use crate::relstats::clamp_rows;

use super::{from_part, stored_of, values, values_of_scan, Values, DEFAULT_DISTINCT};

/// Share of the inner rows in the hash bucket of a value of `key`, with `buckets` buckets.
pub(crate) fn bucket_share(st: &PlannerState<'_>, side: &LogicalPlan, key: &BoundExpr, side_rows: f64, buckets: f64) -> Result<f64> {
    Ok(share_of_bucket(&values(st, side, key, side_rows)?, buckets))
}

/// The same for the values `key`.
pub(crate) fn share_of_bucket(key: &Values<'_>, buckets: f64) -> f64 {
    let (mut distinct, guess) = key.distinct();
    let most = key.common().and_then(|(_, f)| f.first()).map_or(0.0, |f| f64::from(*f));
    if guess {
        return most.max(0.1);
    }
    let average = (1.0 - key.nulls()) / distinct;
    if key.tuples > 0.0 {
        distinct = clamp_rows(distinct * key.rows / key.tuples);
    }
    let mut share = 1.0 / distinct.min(buckets);
    if average > 0.0 && most > average {
        share *= most / average;
    }
    share.clamp(1e-6, 1.0)
}

/// The parts of the two sorted inputs that a merge join on `keys` reads.
pub(crate) fn merge_spans(st: &PlannerState<'_>, join: JoinType, keys: (&BoundExpr, &BoundExpr), sides: (&LogicalPlan, &LogicalPlan), rows: (f64, f64)) -> Result<[Span; 2]> {
    let of = (values(st, sides.0, keys.0, rows.0)?, values(st, sides.1, keys.1, rows.1)?);
    spans_of(join, (&of.0, &of.1), (keys.0.ty, keys.1.ty))
}

/// The same for the values of the first keys.
pub(crate) fn spans_of(join: JoinType, (left, right): (&Values<'_>, &Values<'_>), types: (TypeId, TypeId)) -> Result<[Span; 2]> {
    let whole = Span { start: 0.0, end: 1.0 };
    let found = left.range().zip(right.range()).and_then(|((low1, high1), (low2, high2))| {
        let mut l = Span { start: left.share("<", low2, types.1)?, end: left.share("<=", high2, types.1)? };
        let mut r = Span { start: right.share("<", low1, types.0)?, end: right.share("<=", high1, types.0)? };
        // Only one of the inputs has rows the other one is through with, at either end.
        let (starts, ends) = ((l.start, r.start), (l.end, r.end));
        if starts.0 <= starts.1 {
            l.start = 0.0;
        }
        if starts.1 <= starts.0 {
            r.start = 0.0;
        }
        if ends.0 >= ends.1 {
            l.end = 1.0;
        }
        if ends.1 >= ends.0 {
            r.end = 1.0;
        }
        (l.start < l.end && r.start < r.end).then_some([l, r])
    });
    let [mut l, mut r] = found.unwrap_or([whole, whole]);
    if matches!(join, JoinType::Left | JoinType::Anti | JoinType::Full) {
        l = whole;
    }
    if matches!(join, JoinType::Right | JoinType::Full) {
        r = whole;
    }
    Ok([l, r])
}

/// Groups that `rows` rows of `input` form on `exprs` (`estimate_num_groups`), and whether that is a guess.
pub(crate) fn groups(st: &PlannerState<'_>, input: &LogicalPlan, exprs: &[BoundExpr], rows: f64) -> Result<(f64, bool)> {
    let input = from_part(input);
    let single_rel_rows = (input.rels.len() == 1).then_some(rows);
    groups_among_with_rows(st, input.level, &|rt| scan_of(input, rt), exprs, rows, single_rel_rows)
}

/// The scan of range entry `rt` in the FROM clause of `input`.
pub(crate) fn scan_in(input: &LogicalPlan, rt: u32) -> Option<&LogicalScan> {
    scan_of(from_part(input), rt)
}

/// The share of the most common value.
pub(crate) fn most_common(key: &Values<'_>) -> f64 {
    key.common().and_then(|(_, f)| f.first()).map_or(0.0, |f| f64::from(*f))
}

/// [`groups`] of the rows of the scans at query level `level` that `find` gives by their range entries.
pub(crate) fn groups_among<'p>(st: &PlannerState<'_>, level: u32, find: &dyn Fn(u32) -> Option<&'p LogicalScan>, exprs: &[BoundExpr], rows: f64) -> Result<(f64, bool)> {
    groups_among_with_rows(st, level, find, exprs, rows, None)
}

fn groups_among_with_rows<'p>(
    st: &PlannerState<'_>,
    level: u32,
    find: &dyn Fn(u32) -> Option<&'p LogicalScan>,
    exprs: &[BoundExpr],
    rows: f64,
    single_rel_rows: Option<f64>,
) -> Result<(f64, bool)> {
    let rows = clamp_rows(rows);
    if exprs.is_empty() {
        return Ok((1.0, false));
    }
    let mut total = 1.0;
    let mut guess = false;
    let mut columns: Vec<ColumnRef> = Vec::new();
    let add = |columns: &mut Vec<ColumnRef>, c: ColumnRef| {
        if !columns.iter().any(|o| (o.rt_index, o.attnum) == (c.rt_index, c.attnum)) {
            columns.push(c);
        }
    };
    for e in exprs {
        if e.ty == TypeId::BOOL {
            total *= 2.0;
            continue;
        }
        let mut found = Vec::new();
        e.collect_columns(0, &mut found);
        if found.is_empty() && is_volatile(e) {
            return Ok((rows, guess));
        }
        // An expression that statistics were made over is one value of its own.
        if let Some(rt) = found.first().map(|c| c.rt_index).filter(|rt| found.iter().all(|c| c.rt_index == *rt))
            && let Some(id) = stored_of(st, level, find(rt))?.and_then(|rel| rel.expression_id(e)) {
                add(&mut columns, ColumnRef { levels_up: 0, rt_index: rt, attnum: id, pos: 0 });
                continue;
            }
        found.into_iter().for_each(|c| add(&mut columns, c));
    }
    let mut rels: Vec<u32> = columns.iter().map(|c| c.rt_index).collect();
    rels.sort_unstable();
    rels.dedup();
    for rt in rels {
        let of_rel: Vec<i16> = columns.iter().filter(|c| c.rt_index == rt).map(|c| c.attnum).collect();
        let (mut tuples, mut left) = (rows, rows);
        let factors = match (find(rt), stored_of(st, level, find(rt))?) {
            (Some(scan), Some(rel)) => {
                for attnum in &of_rel {
                    let v = values_of_scan(st, level, scan, *attnum)?;
                    (tuples, left) = (v.tuples, single_rel_rows.map_or(v.rows, |r| r.min(v.tuples)));
                    guess |= v.distinct().1;
                }
                rel.distinct_factors(&of_rel)
            }
            (Some(scan), None) => {
                let mut factors = Vec::new();
                for attnum in &of_rel {
                    let v = values_of_scan(st, level, scan, *attnum)?;
                    (tuples, left) = (v.tuples, single_rel_rows.map_or(v.rows, |r| r.min(v.tuples)));
                    let (n, guessed) = v.distinct();
                    guess |= guessed;
                    factors.push(n);
                }
                factors
            }
            (None, _) => {
                guess = true;
                vec![DEFAULT_DISTINCT.min(rows); of_rel.len()]
            }
        };
        let mut distinct: f64 = factors.iter().product();
        let largest = factors.iter().copied().fold(1.0, f64::max);
        if tuples > 0.0 {
            let most = if factors.len() > 1 { (tuples * 0.1).max(largest).min(tuples) } else { tuples };
            distinct = distinct.min(most);
            if distinct > 0.0 && left < tuples {
                distinct *= 1.0 - ((tuples - left) / tuples).powf(tuples / distinct);
            }
            total *= clamp_rows(distinct);
        }
    }
    Ok((total.ceil().min(rows).max(1.0), guess))
}
