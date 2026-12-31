//! Statistics of one column or expression, from the sampled values (PG `analyze.c`
//! `compute_scalar_stats`, `compute_distinct_stats`, `compute_trivial_stats`, and
//! `array_typanalyze.c`).
use std::cmp::Ordering;
use pgarbor_types::keycodec::{encode_key_vec, KeyColumn};

use pgarbor_catalog::ddl::statistics::{default_operators, SortOperators};
use pgarbor_catalog::model::stats::*;
use pgarbor_catalog::CatalogEnv;
use pgarbor_common::{Oid, PgError, Result};
use pgarbor_types::compare::{cmp_datums, sql_eq, try_sort_by};
use pgarbor_types::physical::{stored_size, value_size};
use pgarbor_types::{Datum, TypeEnv, TypeId};

/// Values wider than this are only counted, never stored (`WIDTH_THRESHOLD`).
pub const WIDTH_THRESHOLD: usize = 1024;

/// What to collect.
#[derive(Clone, Copy, Debug)]
pub struct ColumnSpec {
    pub attnum: i16,
    pub inherited: bool,
    pub ty: TypeId,
    pub collation: Oid,
    /// `attstattarget`: at most this many common values and histogram bins.
    pub target: usize,
    /// The values are table columns, not computed: short varlenas have a 1-byte header.
    pub stored: bool,
}

/// A distinct value and how often the sample has it.
struct Counted {
    /// Position in the list of (sorted) values.
    first: usize,
    count: usize,
}

/// The statistics of `values` (one per sampled row) of a table of `total_rows` rows.
pub fn column_stats(env: &CatalogEnv, spec: &ColumnSpec, values: &[Datum], total_rows: f64) -> Result<ColumnStats> {
    let info = env
        .type_info(spec.ty.oid)
        .ok_or_else(|| PgError::internal(format!("cache lookup failed for type {}", spec.ty.oid)))?;
    let rows = values.len();
    let mut present: Vec<&Datum> = Vec::with_capacity(rows);
    let (mut nonnull, mut too_wide, mut width_sum) = (0usize, 0usize, 0f64);
    for v in values.iter().filter(|v| !v.is_null()) {
        nonnull += 1;
        if info.len < 0 {
            let size = if spec.stored { stored_size(env, spec.ty.oid, v)? } else { value_size(env, spec.ty.oid, v)? };
            width_sum += size as f64;
            if size > WIDTH_THRESHOLD {
                too_wide += 1;
                continue;
            }
        }
        present.push(v);
    }
    let null_frac = (rows - nonnull) as f64 / rows.max(1) as f64;
    let width = match info.len {
        n if n > 0 => i32::from(n),
        _ if nonnull == 0 => 0,
        _ => (width_sum / nonnull as f64) as i32,
    };
    let mut out = ColumnStats {
        attnum: spec.attnum,
        inherited: spec.inherited,
        null_frac: null_frac as f32,
        width,
        distinct: 0.0,
        slots: Vec::new(),
    };
    let ops = default_operators(env, spec.ty.oid);
    if nonnull == 0 {
        return Ok(out);
    }
    let sample = Sample { rows, nonnull, too_wide, total_rows, null_frac };
    match ops {
        Some(ops @ SortOperators { lt: Some(_), .. }) => scalar(env, spec, present, &sample, ops, &mut out)?,
        Some(ops) => distinct_only(env, spec, &present, &sample, ops, &mut out)?,
        // No equality: nothing more to learn (`compute_trivial_stats`).
        None => return Ok(out),
    }
    if info.elem != 0 && info.len < 0 {
        array_elements(env, spec, values, info.elem, &mut out)?;
    }
    Ok(out)
}

struct Sample {
    rows: usize,
    nonnull: usize,
    too_wide: usize,
    total_rows: f64,
    null_frac: f64,
}

impl Sample {
    /// `stadistinct` from the counts seen: `distinct` values, `multiple` of them more than once, `once`
    /// exactly once. `complete` = the sample seems to show every value there is.
    fn distinct(&self, multiple: usize, once: usize, complete: bool, distinct: usize) -> f64 {
        let estimate = if multiple == 0 {
            // No repeats: assume a unique column.
            -(1.0 - self.null_frac)
        } else if complete {
            distinct as f64
        } else {
            // The Duj1 estimator of Haas and Stokes: n*d / (n - f1 + f1*n/N).
            let n = self.nonnull as f64;
            let f1 = once as f64;
            let d = f1 + multiple as f64;
            let population = self.total_rows * (1.0 - self.null_frac);
            let raw = if population > 0.0 { (n * d) / ((n - f1) + f1 * n / population) } else { 0.0 };
            (raw.max(d).min(population) + 0.5).floor()
        };
        // Above 10 % of the rows, assume that the count grows with the table.
        if estimate > 0.1 * self.total_rows {
            -(estimate / self.total_rows)
        } else {
            estimate
        }
    }
}

fn scalar(
    env: &CatalogEnv,
    spec: &ColumnSpec,
    present: Vec<&Datum>,
    sample: &Sample,
    ops: SortOperators,
    out: &mut ColumnStats,
) -> Result<()> {
    let mut sorted: Vec<(&Datum, usize)> = present.into_iter().enumerate().map(|(i, v)| (v, i)).collect();
    if sorted.is_empty() {
        // Only values too wide to look at: assume that they are all distinct.
        out.distinct = -(1.0 - sample.null_frac) as f32;
        return Ok(());
    }
    // Stable, so equal values keep their table order. A nondeterministic collation calls different strings equal
    // (PG compares under `attcollation`): their sort keys tell, one for each value in table order.
    let merges = env.collation_info(spec.collation).is_some_and(|c| !c.builtin && !c.deterministic);
    let keys = if merges {
        let key = [KeyColumn { collation: spec.collation, ..KeyColumn::asc(spec.ty) }];
        sorted.iter().map(|v| encode_key_vec(env, &key, std::slice::from_ref(v.0))).collect::<Result<Vec<_>>>()?
    } else {
        Vec::new()
    };
    let order = |a: (&Datum, usize), b: (&Datum, usize)| match (keys.get(a.1), keys.get(b.1)) {
        (Some(a), Some(b)) => Ok(a.cmp(b)),
        _ => cmp_datums(env, spec.ty, a.0, b.0),
    };
    try_sort_by(&mut sorted, |a, b| order(*a, *b))?;
    let mut groups: Vec<Counted> = Vec::new();
    for i in 0..sorted.len() {
        match groups.last_mut() {
            Some(g) if order(sorted[i - 1], sorted[i])? == Ordering::Equal => g.count += 1,
            _ => groups.push(Counted { first: i, count: 1 }),
        }
    }
    let distinct = groups.len();
    let multiple = groups.iter().filter(|g| g.count > 1).count();
    let complete = sample.too_wide == 0 && multiple == distinct;
    let estimate = sample.distinct(multiple, distinct - multiple + sample.too_wide, complete, distinct);
    out.distinct = estimate as f32;

    // Candidates for the common values: seen more than once, most frequent first, ties by value.
    let mut common: Vec<&Counted> = groups.iter().filter(|g| g.count > 1).collect();
    common.sort_by_key(|a| std::cmp::Reverse(a.count));
    common.truncate(spec.target);
    let all_listed = common.len() == distinct && sample.too_wide == 0 && estimate > 0.0;
    if !all_listed {
        let counts: Vec<usize> = common.iter().map(|g| g.count).collect();
        common.truncate(significant_values(&counts, estimate, sample));
    }
    if !common.is_empty() {
        out.slots.push(StatSlot {
            kind: KIND_MCV,
            op: ops.eq,
            collation: spec.collation,
            numbers: common.iter().map(|g| (g.count as f64 / sample.rows as f64) as f32).collect(),
            value_type: spec.ty.oid,
            values: common.iter().map(|g| sorted[g.first].0.clone()).collect(),
        });
    }

    let lt = ops.lt.unwrap_or(0);
    // Histogram of the values that are not in the list of common values.
    let bounds = (distinct - common.len()).min(spec.target + 1);
    if bounds >= 2 {
        let mut listed: Vec<(usize, usize)> = common.iter().map(|g| (g.first, g.count)).collect();
        listed.sort_unstable();
        let mut listed = listed.into_iter().peekable();
        let mut rest: Vec<&Datum> = Vec::with_capacity(sorted.len());
        let mut i = 0;
        while i < sorted.len() {
            if let Some((_, count)) = listed.next_if(|(first, _)| *first == i) {
                i += count;
            } else {
                rest.push(sorted[i].0);
                i += 1;
            }
        }
        out.slots.push(StatSlot {
            kind: KIND_HISTOGRAM,
            op: lt,
            collation: spec.collation,
            numbers: Vec::new(),
            value_type: spec.ty.oid,
            values: (0..bounds).map(|b| rest[b * (rest.len() - 1) / (bounds - 1)].clone()).collect(),
        });
    }

    // Correlation between the sort order and the table order.
    if sorted.len() > 1 {
        let n = sorted.len() as f64;
        let products: f64 = sorted.iter().enumerate().map(|(i, (_, at))| i as f64 * *at as f64).sum();
        let sum = (n - 1.0) * n / 2.0;
        let squares = (n - 1.0) * n * (2.0 * n - 1.0) / 6.0;
        let sum_sq = sum * sum;
        let r = (n * products - sum_sq) / (n * squares - sum_sq);
        out.slots.push(StatSlot {
            kind: KIND_CORRELATION,
            op: lt,
            collation: spec.collation,
            numbers: vec![r as f32],
            value_type: 0,
            values: Vec::new(),
        });
    }
    Ok(())
}

/// How many of the candidate common values are clearly more frequent than the average of the values left
/// out (PG `analyze_mcv_list`). `counts` is in descending order.
fn significant_values(counts: &[usize], distinct: f64, sample: &Sample) -> usize {
    let n = sample.rows as f64;
    let total = sample.total_rows;
    // The whole table was read: every candidate is exact.
    if n == total || total <= 1.0 {
        return counts.len();
    }
    let distinct = if distinct < 0.0 { -distinct * total } else { distinct };
    let mut keep = counts.len();
    let mut listed: usize = counts.iter().take(keep.saturating_sub(1)).sum();
    while keep > 0 {
        let last = counts[keep - 1] as f64;
        let mut selectivity = (1.0 - listed as f64 / n - sample.null_frac).clamp(0.0, 1.0);
        let others = distinct - (keep as f64 - 1.0);
        if others > 1.0 {
            selectivity /= others;
        }
        // Two standard deviations (hypergeometric) above what an unlisted value would show.
        let expected = total * last / n;
        let pop_sq = total * total;
        let variance = (n * expected * (total - expected) * (total - n)) / (pop_sq * (total - 1.0));
        if last > selectivity * n + 2.0 * variance.sqrt() + 0.5 {
            break;
        }
        keep -= 1;
        if keep > 0 {
            listed -= counts[keep - 1];
        }
    }
    keep
}

/// Types with equality but no order: only the common values, tracked in a bounded list.
fn distinct_only(
    env: &CatalogEnv,
    spec: &ColumnSpec,
    present: &[&Datum],
    sample: &Sample,
    ops: SortOperators,
    out: &mut ColumnStats,
) -> Result<()> {
    let limit = (2 * spec.target).max(10);
    let mut track: Vec<(&Datum, usize)> = Vec::new();
    for v in present {
        let mut hit = None;
        for (i, (seen, _)) in track.iter().enumerate() {
            if sql_eq(env, spec.ty, v, seen)? == Some(true) {
                hit = Some(i);
                break;
            }
        }
        match hit {
            Some(mut i) => {
                track[i].1 += 1;
                while i > 0 && track[i].1 > track[i - 1].1 {
                    track.swap(i, i - 1);
                    i -= 1;
                }
            }
            None => {
                // New values go in front of the others seen once; the oldest of those falls out.
                let at = track.iter().position(|t| t.1 == 1).unwrap_or(track.len());
                if at < limit {
                    track.insert(at, (v, 1));
                    track.truncate(limit);
                }
            }
        }
    }
    let multiple = track.iter().filter(|t| t.1 > 1).count();
    let repeated: usize = track.iter().filter(|t| t.1 > 1).map(|t| t.1).sum();
    let complete = track.len() < limit && sample.too_wide == 0 && multiple == track.len();
    let estimate = sample.distinct(multiple, sample.nonnull - repeated, complete, track.len());
    out.distinct = estimate as f32;

    let all_listed = track.len() < limit && sample.too_wide == 0 && estimate > 0.0 && track.len() <= spec.target;
    let tracked = track.len().min(spec.target);
    let keep = if all_listed {
        track.len()
    } else {
        let counts: Vec<usize> = track[..tracked].iter().map(|t| t.1).collect();
        significant_values(&counts, estimate, sample)
    };
    if keep > 0 {
        out.slots.push(StatSlot {
            kind: KIND_MCV,
            op: ops.eq,
            collation: spec.collation,
            numbers: track[..keep].iter().map(|t| (t.1 as f64 / sample.rows as f64) as f32).collect(),
            value_type: spec.ty.oid,
            values: track[..keep].iter().map(|t| t.0.clone()).collect(),
        });
    }
    Ok(())
}

/// Most common elements and the histogram of distinct element counts of an array column.
fn array_elements(env: &CatalogEnv, spec: &ColumnSpec, values: &[Datum], elem: Oid, out: &mut ColumnStats) -> Result<()> {
    let Some(ops @ SortOperators { lt: Some(_), .. }) = default_operators(env, elem) else { return Ok(()) };
    let ty = TypeId::of(elem);
    let wanted = spec.target * 10;
    // Lossy counting (Manku and Motwani): elements are counted in rounds of `round` elements, and after
    // each round those that cannot be frequent are dropped.
    let round = (wanted * 1000 / 7).max(1);
    let mut arrays = 0usize;
    let mut with_nulls = 0usize;
    let mut element_count = 0usize;
    let mut sizes: Vec<usize> = Vec::new();
    let mut tracker = ElementTracker { env, ty, counts: Vec::new(), pending: Vec::new(), finished_rounds: 0 };
    for a in values.iter().filter_map(Datum::as_array) {
        arrays += 1;
        if a.items.iter().any(Datum::is_null) {
            with_nulls += 1;
        }
        let mut items: Vec<&Datum> = a.items.iter().filter(|i| !i.is_null()).collect();
        try_sort_by(&mut items, |a, b| cmp_datums(env, ty, a, b))?;
        let mut size = 0;
        for i in 0..items.len() {
            if i > 0 && cmp_datums(env, ty, items[i - 1], items[i])? == Ordering::Equal {
                continue;
            }
            size += 1;
            element_count += 1;
            tracker.pending.push(items[i]);
            if element_count.is_multiple_of(round) {
                tracker.finish_round(true)?;
            }
        }
        sizes.push(size);
    }
    if arrays == 0 {
        return Ok(());
    }
    tracker.finish_round(false)?;
    let cutoff = 9 * element_count / round;
    let mut common: Vec<(&Datum, usize)> =
        tracker.counts.iter().filter(|e| e.count > cutoff).map(|e| (e.value, e.count)).collect();
    if !common.is_empty() {
        let highest = common.iter().map(|c| c.1).max().unwrap_or(0);
        if common.len() > wanted {
            common.sort_by_key(|a| std::cmp::Reverse(a.1));
            common.truncate(wanted);
        }
        let lowest = common.iter().map(|c| c.1).min().unwrap_or(0);
        try_sort_by(&mut common, |a, b| cmp_datums(env, ty, a.0, b.0))?;
        let share = |n: usize| (n as f64 / arrays as f64) as f32;
        let mut numbers: Vec<f32> = common.iter().map(|c| share(c.1)).collect();
        numbers.extend([share(lowest), share(highest), share(with_nulls)]);
        out.slots.push(StatSlot {
            kind: KIND_MCELEM,
            op: ops.eq,
            collation: spec.collation,
            numbers,
            value_type: elem,
            values: common.iter().map(|c| c.0.clone()).collect(),
        });
    }
    sizes.sort_unstable();
    let bounds = spec.target.max(2);
    let mut numbers: Vec<f32> = (0..bounds).map(|b| sizes[b * (sizes.len() - 1) / (bounds - 1)] as f32).collect();
    numbers.push((element_count as f64 / arrays as f64) as f32);
    out.slots.push(StatSlot {
        kind: KIND_DECHIST,
        op: ops.eq,
        collation: spec.collation,
        numbers,
        value_type: 0,
        values: Vec::new(),
    });
    Ok(())
}

struct TrackedElement<'v> {
    value: &'v Datum,
    count: usize,
    /// Most occurrences that were dropped before this entry was made.
    missed: usize,
}

struct ElementTracker<'e, 'v> {
    env: &'e CatalogEnv,
    ty: TypeId,
    /// Sorted by value.
    counts: Vec<TrackedElement<'v>>,
    pending: Vec<&'v Datum>,
    finished_rounds: usize,
}

impl<'v> ElementTracker<'_, 'v> {
    /// Add the pending elements; `full` = a round is complete, so drop the infrequent ones.
    fn finish_round(&mut self, full: bool) -> Result<()> {
        let (env, ty) = (self.env, self.ty);
        let mut pending = std::mem::take(&mut self.pending);
        try_sort_by(&mut pending, |a, b| cmp_datums(env, ty, a, b))?;
        let old = std::mem::take(&mut self.counts);
        let mut merged: Vec<TrackedElement<'v>> = Vec::with_capacity(old.len() + pending.len());
        let mut old = old.into_iter().peekable();
        for value in pending {
            while let Some(e) = old.peek() {
                if cmp_datums(env, ty, e.value, value)? == Ordering::Greater {
                    break;
                }
                merged.extend(old.next());
            }
            match merged.last_mut() {
                Some(last) if cmp_datums(env, ty, last.value, value)? == Ordering::Equal => last.count += 1,
                _ => merged.push(TrackedElement { value, count: 1, missed: self.finished_rounds }),
            }
        }
        merged.extend(old);
        if full {
            self.finished_rounds += 1;
            let rounds = self.finished_rounds;
            merged.retain(|e| e.count + e.missed > rounds);
        }
        self.counts = merged;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env() -> CatalogEnv {
        pgarbor_catalog::testing::bootstrapped().expect("bootstrap").1
    }

    fn spec(ty: TypeId, target: usize) -> ColumnSpec {
        ColumnSpec { attnum: 1, inherited: false, ty, collation: 0, target, stored: true }
    }

    #[test]
    fn whole_table_statistics_match_postgres() {
        // 100 rows of `i % 5`, every third row NULL, as in PostgreSQL's
        // `select nullif(i % 3, 0) * 0 + i % 5 from generate_series(1, 100) i`.
        let values: Vec<Datum> =
            (1..=100).map(|i| if i % 3 == 0 { Datum::Null } else { Datum::Int4(i % 5) }).collect();
        let s = column_stats(&env(), &spec(TypeId::INT4, 100), &values, 100.0).expect("stats");
        assert_eq!((s.null_frac, s.width, s.distinct), (0.33, 4, 5.0));
        let mcv = s.slot(KIND_MCV).expect("common values");
        assert_eq!(mcv.op, 96);
        assert_eq!(mcv.numbers, vec![0.14, 0.14, 0.13, 0.13, 0.13]);
        assert!(s.slot(KIND_HISTOGRAM).is_none());

        // A unique column: histogram only, in table order.
        let values: Vec<Datum> = (1..=1000).map(Datum::Int4).collect();
        let s = column_stats(&env(), &spec(TypeId::INT4, 10), &values, 1000.0).expect("stats");
        assert_eq!(s.distinct, -1.0);
        assert!(s.slot(KIND_MCV).is_none());
        let hist = s.slot(KIND_HISTOGRAM).expect("histogram");
        assert_eq!((hist.op, hist.values.len()), (97, 11));
        assert_eq!((&hist.values[0], &hist.values[10]), (&Datum::Int4(1), &Datum::Int4(1000)));
        assert_eq!(s.slot(KIND_CORRELATION).expect("correlation").numbers, vec![1.0]);
    }

    #[test]
    fn nulls_wide_values_and_unordered_types() {
        let all_null = column_stats(&env(), &spec(TypeId::TEXT, 100), &[Datum::Null, Datum::Null], 2.0).expect("stats");
        assert_eq!((all_null.null_frac, all_null.width, all_null.distinct), (1.0, 0, 0.0));
        assert!(all_null.slots.is_empty());
        // Too wide to keep: counted as distinct values.
        let wide: Vec<Datum> = (0..4).map(|_| Datum::Text("x".repeat(2000))).collect();
        let s = column_stats(&env(), &spec(TypeId::TEXT, 100), &wide, 4.0).expect("stats");
        assert_eq!((s.distinct, s.width, s.slots.len()), (-1.0, 2004, 0));
        // json has no equality; xid has no order.
        let json = column_stats(&env(), &spec(TypeId::JSON, 100), &[Datum::Json("1".into())], 1.0).expect("stats");
        assert_eq!((json.distinct, json.slots.len()), (0.0, 0));
        let xids = [Datum::Oid(7), Datum::Oid(8), Datum::Oid(7)];
        let s = column_stats(&env(), &spec(TypeId::of(28), 100), &xids, 3.0).expect("stats");
        assert_eq!(s.slots.len(), 1);
        assert_eq!(s.slots[0].values[0], Datum::Oid(7));
    }

    #[test]
    fn rare_values_of_a_partial_sample_are_not_listed() {
        // 1001 of 1000000 rows: 900 times 0, fifty values twice each and one once.
        let mut values = vec![Datum::Int4(0); 900];
        values.extend((0..100).map(|i| Datum::Int4(1 + i / 2)));
        values.push(Datum::Int4(999));
        let s = column_stats(&env(), &spec(TypeId::INT4, 100), &values, 1_000_000.0).expect("stats");
        assert_eq!(s.slot(KIND_MCV).expect("common values").values, vec![Datum::Int4(0)]);
    }

    #[test]
    fn wide_arrays_still_contribute_to_element_statistics() {
        // PostgreSQL 18.6 skips the whole-array scalar MCV but records both elements.
        let wide = Datum::text("x".repeat(2000));
        let short = Datum::text("short");
        let arr = |v: Datum| Datum::array(pgarbor_types::array::Array::from_vec(25, vec![v]));
        let values = [arr(wide.clone()), arr(short.clone())];
        let s = column_stats(&env(), &spec(TypeId::of(1009), 100), &values, 2.0).expect("stats");
        assert!(s.slot(KIND_MCV).is_none());
        let elems = s.slot(KIND_MCELEM).expect("elements");
        assert_eq!(elems.values, vec![short, wide]);
        assert_eq!(elems.numbers, vec![0.5, 0.5, 0.5, 0.5, 0.0]);
    }

    #[test]
    fn array_elements_are_counted_once_per_array() {
        let arr = |v: &[Option<i32>]| {
            Datum::array(pgarbor_types::array::Array::from_vec(
                23,
                v.iter().map(|i| i.map_or(Datum::Null, Datum::Int4)).collect(),
            ))
        };
        let values = [arr(&[Some(1), Some(1), Some(2)]), arr(&[Some(2), None]), arr(&[])];
        let s = column_stats(&env(), &spec(TypeId::INT4_ARRAY, 100), &values, 3.0).expect("stats");
        let elems = s.slot(KIND_MCELEM).expect("elements");
        assert_eq!(elems.values, vec![Datum::Int4(1), Datum::Int4(2)]);
        let third = 1.0f32 / 3.0;
        assert_eq!(elems.numbers, vec![third, 2.0 / 3.0, third, 2.0 / 3.0, third]);
        let sizes = s.slot(KIND_DECHIST).expect("sizes");
        assert_eq!((sizes.numbers.len(), sizes.numbers[0], sizes.numbers[99], sizes.numbers[100]), (101, 0.0, 2.0, 1.0));
    }
}
