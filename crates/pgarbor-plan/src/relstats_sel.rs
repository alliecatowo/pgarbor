//! Inequality, ordering, and pattern selectivity helpers for [`RelEstimate`].
use pgarbor_types::tid;

use super::*;

impl<'a> RelEstimate<'a> {
    /// Share of the rows whose column compares as `op` (`<`, `<=`, `>`, `>=`) with the constant `value`.
    pub fn compared(&self, attnum: i16, op: &str, value: &BoundExpr) -> Option<f64> {
        self.inequality(&ColumnTest { sorted: true, attnum, proc: 0, op, value })
    }

    /// `scalarineqsel` as the reader of the table sees it: an operator that may not be shown the values takes
    /// half of the rows that are not NULL, if the column has statistics at all.
    pub(super) fn ordered(&self, t: &ColumnTest) -> Option<f64> {
        if self.may_call(t.attnum, t.proc) {
            return self.inequality(t);
        }
        self.column(t.attnum).map(|c| (1.0 - f64::from(c.null_frac)) * 0.5)
    }

    /// Selectivity of `column < value` and the like (`scalarineqsel`); `None` without usable statistics.
    fn inequality(&self, t: &ColumnTest) -> Option<f64> {
        if t.attnum == CTID_ATTNUM {
            return self.beyond_row(t);
        }
        let stats = self.column(t.attnum)?;
        let value = self.value(t.value)?;
        if value.is_null() {
            return Some(0.0);
        }
        let (greater, or_equal) = (t.op.starts_with('>'), t.op.ends_with('='));
        let passes = |o: Ordering| match o {
            Ordering::Equal => or_equal,
            Ordering::Greater => greater,
            Ordering::Less => !greater,
        };
        let (mut common, mut matching) = (0.0, 0.0);
        if let Some(mcv) = stats.slot(KIND_MCV) {
            for (v, f) in mcv.values.iter().zip(&mcv.numbers) {
                common += f64::from(*f);
                if passes(order(v, value)?) {
                    matching += f64::from(*f);
                }
            }
        }
        let rest = (1.0 - f64::from(stats.null_frac) - common).max(0.0);
        let known = stats.slot(KIND_MCV).map_or(0, |m| m.values.len()) as f64;
        let other = self.distinct(t.attnum) - known;
        let one = if other > 1.0 { 1.0 / other } else { 0.0 };
        let share = match stats.slot(KIND_HISTOGRAM) {
            // In another order than the operator's, the values of the histogram that pass are counted.
            Some(h) if h.values.len() > 1 && !t.sorted => {
                let mut passing = 0;
                for v in &h.values {
                    passing += usize::from(passes(order(v, value)?));
                }
                let cutoff = 0.01 / (h.values.len() - 1) as f64;
                (passing as f64 / h.values.len() as f64).clamp(cutoff, 1.0 - cutoff)
            }
            Some(h) if h.values.len() > 1 => {
                let (below, inside) = share_up_to(&h.values, value, one)?;
                // `below` counts the rows equal to the value, which `<` and `>=` treat the other way.
                // Values strictly outside the histogram bounds do not adjust by `one` (PG `selfuncs.c`).
                let below = if inside && greater == or_equal { (below - one).max(0.0) } else { below };
                let share = if greater { 1.0 - below } else { below };
                let cutoff = 0.01 / (h.values.len() - 1) as f64;
                share.clamp(cutoff, 1.0 - cutoff)
            }
            // Every value is a common one, or there are too few rows to tell.
            _ => 0.5,
        };
        Some(matching + rest * share)
    }

    /// Selectivity of `ctid < value` and the like: rows are spread evenly, over half of the last page.
    fn beyond_row(&self, t: &ColumnTest) -> Option<f64> {
        let (block, offset) = tid::block_and_offset(self.value(t.value).filter(|v| !v.is_null())?).ok()?;
        if self.pages <= 1.0 {
            return Some(1.0);
        }
        let (greater, or_equal) = (t.op.starts_with('>'), t.op.ends_with('='));
        let block = f64::from(block);
        let density = self.tuples / (self.pages - 0.5) * if block >= self.pages - 1.0 { 0.5 } else { 1.0 };
        let within = if density > 0.0 { (f64::from(offset) / density).min(1.0) } else { 0.0 };
        let before = (block + within) / (self.pages - 0.5);
        let one = 1.0 / self.tuples.max(1.0);
        let before = if or_equal == greater && before >= one { before - one } else { before };
        Some((if greater { 1.0 - before } else { before }).clamp(0.0, 1.0))
    }

    /// One end of a range on a column: `(column, is lower end, selectivity, from statistics)`.
    pub(super) fn range_end(&self, e: &BoundExpr) -> Option<(i16, bool, f64, bool)> {
        let t = column_test(self.env, e).filter(|t| matches!(t.op, "<" | "<=" | ">" | ">="))?;
        let sel = self.ordered(&t);
        Some((t.attnum, t.op.starts_with('>'), sel.unwrap_or(DEFAULT_INEQ_SEL), sel.is_some()))
    }
}

/// `estimate_array_length` of an array whose length is not known.
pub(crate) const UNKNOWN_ARRAY_LENGTH: f64 = 10.0;

/// `clamp_row_est`.
pub(crate) fn clamp_rows(rows: f64) -> f64 {
    rows.round_ties_even().max(1.0)
}

pub(super) fn flatten<'e>(quals: &'e [BoundExpr], out: &mut Vec<&'e BoundExpr>) {
    for q in quals {
        match &q.kind {
            ExprKind::Bool(b) if b.op == BoolOp::And => flatten(&b.args, out),
            _ => out.push(q),
        }
    }
}

pub(super) fn column_test<'e>(env: &CatalogEnv, e: &'e BoundExpr) -> Option<ColumnTest<'e>> {
    let ExprKind::Op(o) = &e.kind else { return None };
    let [l, r] = o.args.as_slice() else { return None };
    let access::Estimator::Comparison(name) = access::estimator(env, &o.op) else { return None };
    let op = comparison_name(name);
    let sorted = access::follows_histogram(env, o.op.op);
    let proc = o.op.proc;
    let flipped = match op {
        "=" | "<>" => op,
        "<" => ">",
        "<=" => ">=",
        ">" => "<",
        ">=" => "<=",
        _ => return None,
    };
    let column = |e: &BoundExpr| match &strip_relabel(e).kind {
        ExprKind::Column(c) if c.levels_up == 0 => Some(c.attnum),
        _ => None,
    };
    match (column(l), column(r)) {
        (Some(attnum), None) => Some(ColumnTest { sorted, attnum, proc, op, value: r }),
        (None, Some(attnum)) => Some(ColumnTest { sorted, attnum, proc, op: flipped, value: l }),
        _ => None,
    }
}

/// The comparison an operator estimates as. The pattern operators (`text_pattern_ops`, `bpchar_pattern_ops`) compare
/// byte by byte and have the estimators of `<` and the like.
pub(crate) fn comparison_name(op: &str) -> &str {
    match op {
        "~<~" => "<",
        "~<=~" => "<=",
        "~>~" => ">",
        "~>=~" => ">=",
        other => other,
    }
}

/// Position of a value on a number line (`convert_to_scalar`).
fn scalar(d: &Datum) -> Option<f64> {
    Some(match d {
        Datum::Bool(v) => f64::from(u8::from(*v)),
        Datum::Int2(v) => f64::from(*v),
        Datum::Int4(v) => f64::from(*v),
        Datum::Int8(v) => *v as f64,
        Datum::Oid(v) => f64::from(*v),
        Datum::Float4(v) => f64::from(*v),
        Datum::Float8(v) => *v,
        Datum::Numeric(v) => pgarbor_types::numeric::funcs::to_f64(v).ok()?,
        Datum::Date(v) => f64::from(*v),
        Datum::Timestamp(v) | Datum::TimestampTz(v) => *v as f64,
        _ => return None,
    })
}

pub(crate) fn order(a: &Datum, b: &Datum) -> Option<Ordering> {
    match (scalar(a), scalar(b)) {
        (Some(a), Some(b)) => a.partial_cmp(&b),
        _ => match (a.as_str(), b.as_str()) {
            (Some(a), Some(b)) => Some(a.cmp(b)),
            _ => (a == b).then_some(Ordering::Equal),
        },
    }
}

/// Constants from PG `src/backend/utils/adt/like_support.c`.
const FIXED_CHAR_SEL: f64 = 0.20;
const CHAR_RANGE_SEL: f64 = 0.25;
const ANY_CHAR_SEL: f64 = 0.9;
const FULL_WILDCARD_SEL: f64 = 5.0;
const PARTIAL_WILDCARD_SEL: f64 = 2.0;

pub(super) fn like_selectivity(patt: &[u8]) -> f64 {
    let mut sel = 1.0_f64;
    let mut pos = 0usize;
    while pos < patt.len() && matches!(patt[pos], b'%' | b'_') {
        pos += 1;
    }
    while pos < patt.len() {
        match patt[pos] {
            b'%' => sel *= FULL_WILDCARD_SEL,
            b'_' => sel *= ANY_CHAR_SEL,
            b'\\' => {
                pos += 1;
                if pos >= patt.len() {
                    break;
                }
                sel *= FIXED_CHAR_SEL;
            }
            _ => sel *= FIXED_CHAR_SEL,
        }
        pos += 1;
    }
    sel.clamp(0.0, 1.0)
}

fn regex_selectivity_sub(patt: &[u8], depth: usize) -> f64 {
    if depth > 64 {
        return 1.0;
    }
    let mut sel = 1.0_f64;
    let mut paren_depth = 0usize;
    let mut paren_pos = 0usize;
    let mut pos = 0usize;
    while pos < patt.len() {
        match patt[pos] {
            b'(' => {
                if paren_depth == 0 {
                    paren_pos = pos;
                }
                paren_depth += 1;
            }
            b')' if paren_depth > 0 => {
                paren_depth -= 1;
                if paren_depth == 0 {
                    sel *= regex_selectivity_sub(&patt[paren_pos + 1..pos], depth + 1);
                }
            }
            b'|' if paren_depth == 0 => {
                sel += regex_selectivity_sub(&patt[pos + 1..], depth + 1);
                break;
            }
            b'[' => {
                let mut negclass = false;
                pos += 1;
                if pos < patt.len() && patt[pos] == b'^' {
                    negclass = true;
                    pos += 1;
                }
                if pos < patt.len() && patt[pos] == b']' {
                    pos += 1;
                }
                while pos < patt.len() && patt[pos] != b']' {
                    pos += 1;
                }
                if paren_depth == 0 {
                    sel *= if negclass { 1.0 - CHAR_RANGE_SEL } else { CHAR_RANGE_SEL };
                }
            }
            b'.' => {
                if paren_depth == 0 {
                    sel *= ANY_CHAR_SEL;
                }
            }
            b'*' | b'?' | b'+' => {
                if paren_depth == 0 {
                    sel *= PARTIAL_WILDCARD_SEL;
                }
            }
            b'{' => {
                while pos < patt.len() && patt[pos] != b'}' {
                    pos += 1;
                }
                if paren_depth == 0 {
                    sel *= PARTIAL_WILDCARD_SEL;
                }
            }
            b'\\' => {
                pos += 1;
                if pos >= patt.len() {
                    break;
                }
                if paren_depth == 0 {
                    sel *= FIXED_CHAR_SEL;
                }
            }
            _ => {
                if paren_depth == 0 {
                    sel *= FIXED_CHAR_SEL;
                }
            }
        }
        pos += 1;
    }
    sel.min(1.0)
}

pub(super) fn regex_selectivity(patt: &[u8], fixed_prefix_len: usize) -> f64 {
    let has_end_anchor = !patt.is_empty() && patt[patt.len() - 1] == b'$' && (patt.len() == 1 || patt[patt.len() - 2] != b'\\');
    let mut sel = if has_end_anchor {
        regex_selectivity_sub(&patt[..patt.len() - 1], 0)
    } else {
        regex_selectivity_sub(patt, 0) * FULL_WILDCARD_SEL
    };
    if fixed_prefix_len > 0 {
        let prefix_sel = FIXED_CHAR_SEL.powi(fixed_prefix_len.min(i32::MAX as usize) as i32);
        if prefix_sel > 0.0 {
            sel /= prefix_sel;
        }
    }
    sel.clamp(0.0, 1.0)
}

/// Share of the histogram's rows with a value up to and including `value`, and whether `value`
/// lies within `[bounds[0], bounds[last]]`; `one` is the share of one value.
fn share_up_to(bounds: &[Datum], value: &Datum, one: f64) -> Option<(f64, bool)> {
    let bins = (bounds.len() - 1) as f64;
    let mut below = 0;
    for b in bounds {
        if order(b, value)? == Ordering::Greater {
            break;
        }
        below += 1;
    }
    if below == 0 {
        return Some((0.0, false));
    }
    if below == bounds.len() {
        let at_upper = order(&bounds[bounds.len() - 1], value)? == Ordering::Equal;
        return Some((1.0, at_upper));
    }
    let within = if order(&bounds[below - 1], value)? == Ordering::Equal {
        0.0
    } else {
        match (scalar(&bounds[below - 1]), scalar(&bounds[below]), scalar(value)) {
            (Some(lo), Some(hi), Some(v)) if hi > lo => ((v - lo) / (hi - lo)).clamp(0.0, 1.0),
            _ => 0.5,
        }
    };
    let share = ((below - 1) as f64 + within) / bins;
    // The lowest bound itself is a row of the first bin.
    Some((if below == 1 { share + one * (1.0 - within) } else { share }, true))
}

#[cfg(test)]
mod tests {
    use super::*;
    use pgarbor_catalog::model::stats::{ColumnStats, RelationStats, StatSlot};
    use pgarbor_types::TypeId;

    fn hist_estimate<'a>(
        env: &'a CatalogEnv,
        table: Oid,
        stats: &'a RelationStats,
    ) -> RelEstimate<'a> {
        RelEstimate {
            loops: 1.0,
            env,
            params: None,
            inherited: false,
            table,
            pages: 1.0,
            tuples: 100.0,
            visible: 0.0,
            entries: None,
            stats: Some(stats),
            extended: extended::Extended::load(&crate::context::PlanContext {
                env,
                param_types: Vec::new(),
                param_values: None,
                options: crate::context::PlanOptions::default(),
                rows_written: None,
                notices: Default::default(),
                functions: Default::default(),
            }, table, Some(stats), false),
            readers: Vec::new(),
        }
    }

    #[test]
    fn inequality_histogram_out_of_range_and_single_distinct_match_pg() -> Result<()> {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let oid = 50001;
        let mut stats = RelationStats::new(oid);
        stats.pages = 1;
        stats.tuples = 100.0;
        stats.columns = vec![ColumnStats {
            attnum: 1,
            inherited: false,
            null_frac: 0.0,
            width: 4,
            distinct: 2.0,
            slots: vec![StatSlot {
                kind: KIND_HISTOGRAM,
                op: 0,
                collation: 0,
                numbers: Vec::new(),
                value_type: 0,
                values: vec![Datum::Int4(10), Datum::Int4(20)],
            }],
        }];
        let est = hist_estimate(&env, oid, &stats);
        let v100 = BoundExpr::constant(Datum::Int4(100), TypeId::INT4);
        let v20 = BoundExpr::constant(Datum::Int4(20), TypeId::INT4);
        let v10 = BoundExpr::constant(Datum::Int4(10), TypeId::INT4);
        let v1 = BoundExpr::constant(Datum::Int4(1), TypeId::INT4);
        // Strictly above upper bound: must clamp to cutoff (0.01) / 1-cutoff (0.99), never subtract `one` (0.5).
        assert!((est.compared(1, ">=", &v100).unwrap() - 0.01).abs() < 1e-12);
        assert!((est.compared(1, ">", &v100).unwrap() - 0.01).abs() < 1e-12);
        assert!((est.compared(1, "<", &v100).unwrap() - 0.99).abs() < 1e-12);
        assert!((est.compared(1, "<=", &v100).unwrap() - 0.99).abs() < 1e-12);
        // Strictly below lower bound.
        assert!((est.compared(1, "<", &v1).unwrap() - 0.01).abs() < 1e-12);
        assert!((est.compared(1, "<=", &v1).unwrap() - 0.01).abs() < 1e-12);
        assert!((est.compared(1, ">", &v1).unwrap() - 0.99).abs() < 1e-12);
        assert!((est.compared(1, ">=", &v1).unwrap() - 0.99).abs() < 1e-12);
        // Exactly at bounds adjusts by `one = 0.5`.
        assert!((est.compared(1, ">=", &v20).unwrap() - 0.5).abs() < 1e-12);
        assert!((est.compared(1, "<", &v20).unwrap() - 0.5).abs() < 1e-12);
        assert!((est.compared(1, "<=", &v10).unwrap() - 0.5).abs() < 1e-12);
        assert!((est.compared(1, ">", &v10).unwrap() - 0.5).abs() < 1e-12);
        Ok(())
    }

    #[test]
    fn share_up_to_non_scalar_exact_lower_bound() {
        let bounds = [Datum::text("alpha"), Datum::text("zeta")];
        assert_eq!(share_up_to(&bounds, &Datum::text("alpha"), 0.25), Some((0.25, true)));
        assert_eq!(share_up_to(&bounds, &Datum::text("zeta"), 0.25), Some((1.0, true)));
        assert_eq!(share_up_to(&bounds, &Datum::text("zzz"), 0.25), Some((1.0, false)));
        assert_eq!(share_up_to(&bounds, &Datum::text("aaa"), 0.25), Some((0.0, false)));
    }

    #[test]
    fn regex_and_like_default_selectivity_match_pg() {
        // 'a1$' has 2 fixed chars and trailing $, giving 0.20 * 0.20 = 0.04 (inherit.out:3687).
        assert!((regex_selectivity(b"a1$", 0) - 0.04).abs() < 1e-12);
        // Without trailing $, PG multiplies by FULL_WILDCARD_SEL (5.0).
        assert!((regex_selectivity(b"a1", 0) - 0.20).abs() < 1e-12);
        // Alternation sums branch selectivities, clamped to 1.0.
        assert!((regex_selectivity(b"ab|cd$", 0) - 0.08).abs() < 1e-12);
        // Character class and negation.
        assert!((regex_selectivity(b"[0-9]$", 0) - 0.25).abs() < 1e-12);
        assert!((regex_selectivity(b"[^0-9]$", 0) - 0.75).abs() < 1e-12);
        // Escaped dollar is a literal fixed char, no end anchor.
        assert!((regex_selectivity(b"a\\$", 0) - 0.20).abs() < 1e-12);
        // LIKE selectivity skips leading wildcards.
        assert!((like_selectivity(b"%a1") - 0.04).abs() < 1e-12);
        assert!((like_selectivity(b"%") - 1.0).abs() < 1e-12);
    }

    #[test]
    fn equal_uniform_mcv_f32_rounding_ties_with_non_const() -> Result<()> {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let oid = 50002;
        let mut stats = RelationStats::new(oid);
        stats.pages = 10;
        stats.tuples = 1700.0;
        let f0 = 10.0_f32 / 1700.0_f32;
        stats.columns = vec![ColumnStats {
            attnum: 1,
            inherited: false,
            null_frac: 0.0,
            width: 4,
            distinct: 170.0,
            slots: vec![StatSlot {
                kind: KIND_MCV,
                op: 0,
                collation: 0,
                numbers: vec![f0; 100],
                value_type: 0,
                values: (1..=100).map(Datum::Int4).collect(),
            }],
        }];
        let mut est = hist_estimate(&env, oid, &stats);
        est.tuples = 1700.0;
        est.pages = 10.0;
        let non_const = est.equal(1, None);
        let non_mcv_const = est.equal(1, Some(&Datum::Int4(999)));
        assert_eq!(non_const, 1.0 / 170.0);
        assert_eq!(non_mcv_const, non_const, "non_mcv_const={non_mcv_const} non_const={non_const}");
        Ok(())
    }

    #[test]
    fn equal_skewed_mcv_is_not_snapped_to_avg() -> Result<()> {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let oid = 50003;
        let mut stats = RelationStats::new(oid);
        stats.pages = 10;
        stats.tuples = 1700.0;
        let f0 = 11.0_f32 / 1700.0_f32;
        stats.columns = vec![ColumnStats {
            attnum: 1,
            inherited: false,
            null_frac: 0.0,
            width: 4,
            distinct: 170.0,
            slots: vec![StatSlot {
                kind: KIND_MCV,
                op: 0,
                collation: 0,
                numbers: vec![f0; 100],
                value_type: 0,
                values: (1..=100).map(Datum::Int4).collect(),
            }],
        }];
        let mut est = hist_estimate(&env, oid, &stats);
        est.tuples = 1700.0;
        est.pages = 10.0;
        let non_const = est.equal(1, None);
        let non_mcv_const = est.equal(1, Some(&Datum::Int4(999)));
        assert_eq!(non_const, 1.0 / 170.0);
        assert!(non_mcv_const < non_const, "expected skewed non-MCV {non_mcv_const} < avg {non_const}");
        Ok(())
    }
}
