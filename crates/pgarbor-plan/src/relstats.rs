//! Size of a base table and selectivity of its conditions, from what ANALYZE and VACUUM recorded (PG
//! `optimizer/util/plancat.c` `estimate_rel_size`, `utils/adt/selfuncs.c`, `statistics/dependencies.c`).
//!
//! What was written since the last count ([`RowsWritten`]) makes a table grow by the pages it needs, with as many
//! rows on each page as were counted. A table nobody has counted yet has at least ten pages filled with rows of
//! its typical width. Where a column has no statistics the defaults of [`crate::cost`] hold.
use std::cmp::Ordering;

use pgarbor_common::page::ROWS_PER_BLOCK;
use pgarbor_catalog::model::stats::{
    ColumnStats, RelationStats, index_pages, RowsWritten, KIND_CORRELATION, KIND_HISTOGRAM, KIND_MCELEM, KIND_MCV,
};
use pgarbor_catalog::{CatalogEnv, Index};
use pgarbor_catalog::Relation;
use pgarbor_common::{Oid, Result};
use pgarbor_sql::ir::{BoolTestKind, BoolOp, BoundExpr, ExprKind, OpExpr, ScalarArrayOp};
use pgarbor_types::context::{FuncCtx, IoConfig, TestSession};
use pgarbor_types::func;
use pgarbor_types::physical::{rows_of_width, rows_per_page_with_fillfactor, typical_width};
use pgarbor_types::text::collate::with_collation;
use pgarbor_types::{tid, Datum, TypeId};

use crate::context::PlannerState;
use crate::cost;
use crate::planner::CTID_ATTNUM;
use crate::scan_cost::SMALL_INDEX_PAGES;
use pgarbor_sql::predicate::strip_relabel;

mod access;
mod extended;

pub use access::StatReader;

/// Pages assumed for a table without statistics.
const DEFAULT_PAGES: f64 = 10.0;
/// `DEFAULT_NUM_DISTINCT`.
const DEFAULT_DISTINCT: f64 = 200.0;
const DEFAULT_INEQ_SEL: f64 = 1.0 / 3.0;
pub(crate) const DEFAULT_RANGE_INEQ_SEL: f64 = 0.005;
const DEFAULT_CONTAIN_SEL: f64 = 0.005;
const DEFAULT_EQ_SEL: f64 = 0.005;

pub(crate) struct RelEstimate<'a> {
    /// How often the scan is repeated, each time for other values of an outer row.
    pub loops: f64,
    env: &'a CatalogEnv,
    params: Option<&'a [Datum]>,
    /// The statistics are those over a whole tree of partitions.
    inherited: bool,
    table: Oid,
    pub pages: f64,
    pub tuples: f64,
    /// Share of the pages that VACUUM found to hold only visible rows (PG `allvisfrac`).
    pub visible: f64,
    /// Rows a full index has entries of, if that is known better than from its last count.
    entries: Option<f64>,
    stats: Option<&'a RelationStats>,
    extended: extended::Extended<'a>,
    /// The scans of the plan's tables, for who may see their statistics.
    readers: Vec<StatReader>,
}

/// `column OP value`, or the same condition written the other way round.
struct ColumnTest<'e> {
    /// The operator orders as the histogram of the column does.
    sorted: bool,
    attnum: i16,
    /// The function of the operator.
    proc: Oid,
    op: &'e str,
    value: &'e BoundExpr,
}

/// Pages and rows of a relation, last counted as `stats` say, now that `now` has been written, and the rows
/// its indexes have entries of if there are more. PostgreSQL takes its current number of pages and the
/// density it had when counted.
fn grown(stats: &RelationStats, now: RowsWritten, per_page: f64) -> (f64, f64, Option<f64>) {
    let (pages, tuples) = (f64::from(stats.pages.max(0)), f64::from(stats.tuples));
    let Some(then) = stats.counted_at else { return (pages, tuples, None) };
    let now_pages = match now.versions.checked_sub(then.versions) {
        Some(_) => pages + pages_of(now.versions).saturating_sub(pages_of(then.versions)) as f64,
        // The table was rewritten.
        None => pages_of(now.versions) as f64,
    };
    let inserted = now.rows.saturating_sub(then.rows);
    let entries = (inserted > 0).then(|| tuples + rows_of(inserted, per_page));
    if now_pages == pages {
        return (pages, tuples, entries);
    }
    let density = if pages > 0.0 { tuples / pages } else { per_page };
    (now_pages, (density * now_pages).round_ties_even(), entries)
}

/// Pages up to slot `slot`, which the counters of rows and versions give.
fn pages_of(slot: u64) -> u64 {
    slot.div_ceil(ROWS_PER_BLOCK)
}

/// The counters number slots, of which a page fills only the first ones.
fn rows_of(slots: u64, per_page: f64) -> f64 {
    (slots as f64 * (per_page / ROWS_PER_BLOCK as f64).min(1.0)).round_ties_even()
}

impl<'a> RelEstimate<'a> {
    /// `None` for a relation without stored rows (or, in tests, without a catalog entry).
    pub fn of(st: &PlannerState<'a>, table: Oid) -> Result<Option<RelEstimate<'a>>> {
        let env = st.ctx.env;
        if let Some(catalog) = crate::system_index::estimate(st, table) {
            return Ok(Some(catalog));
        }
        let Some(rel) = env.snapshot().relation(table).filter(|r| r.kind.has_storage()) else { return Ok(None) };
        let stats = env.snapshot().relation_stats(table).map(|s| &**s);
        let written = st.ctx.rows_written.as_ref().map_or(Ok(None), |of| of(table))?;
        let fillfactor = rel.options.iter().find_map(|o| o.strip_prefix("fillfactor=")?.parse::<u32>().ok()).unwrap_or(100);
        let per_page = f64::from(rows_per_page_with_fillfactor(
            env,
            rel.columns.iter().filter(|c| c.is_visible()).map(|c| c.type_id),
            fillfactor,
        ));
        let counted = stats.filter(|s| s.tuples >= 0.0);
        let (pages, tuples, entries) = match (counted, written) {
            (Some(s), Some(now)) => grown(s, now, per_page),
            (Some(s), None) => (f64::from(s.pages.max(0)), f64::from(s.tuples), None),
            (None, Some(now)) => {
                let pages = (pages_of(now.versions) as f64).max(DEFAULT_PAGES);
                (pages, pages * per_page, Some(rows_of(now.rows.min(now.versions), per_page)))
            }
            (None, None) => (DEFAULT_PAGES, DEFAULT_PAGES * per_page, None),
        };
        let visible = stats.map_or(0.0, |s| f64::from(s.all_visible.max(0)));
        let visible = if pages > 0.0 { (visible / pages).min(1.0) } else { 0.0 };
        let extended = extended::Extended::load(st.ctx, table, stats, false);
        Ok(Some(RelEstimate { extended, inherited: false, loops: 1.0, env, params: st.ctx.param_values.as_deref(), readers: st.stat_readers.clone(), table, pages, tuples, visible, entries, stats }))
    }

    /// A system catalog, as large as `stats` says and grown by `added` rows since.
    pub(crate) fn of_catalog(st: &PlannerState<'a>, table: Oid, stats: &'a pgarbor_catalog::model::stats::RelationStats, added: f64) -> RelEstimate<'a> {
        let env = st.ctx.env;
        let (counted_pages, counted) = (f64::from(stats.pages.max(1)), f64::from(stats.tuples.max(1.0)));
        let tuples = counted + added;
        let pages = (counted_pages * tuples / counted).ceil();
        let visible = (f64::from(stats.all_visible.max(0)) / pages).min(1.0);
        let params = st.ctx.param_values.as_deref();
        let extended = extended::Extended::load(st.ctx, table, Some(stats), false);
        RelEstimate { extended, inherited: false, loops: 1.0, env, params, readers: st.stat_readers.clone(), table, pages, tuples, visible, entries: (added > 0.0).then_some(tuples), stats: Some(stats) }
    }

    /// A partitioned table, which has no rows of its own but `tuples` in its partitions, with the statistics taken
    /// over all of them.
    pub fn of_partitioned(st: &PlannerState<'a>, table: Oid, tuples: f64) -> Option<RelEstimate<'a>> {
        let env = st.ctx.env;
        if !env.snapshot().is_partitioned(table) {
            return None;
        }
        let stats = env.snapshot().relation_stats(table).map(|s| &**s)?;
        let params = st.ctx.param_values.as_deref();
        let extended = extended::Extended::load(st.ctx, table, Some(stats), true);
        Some(RelEstimate { extended, inherited: true, loops: 1.0, env, params, readers: st.stat_readers.clone(), table, pages: 0.0, tuples, visible: 0.0, entries: None, stats: Some(stats) })
    }

    /// The parent of a scan of an inheritance or partition tree, with the statistics taken over the whole
    /// tree (`examine_variable` reads `stainherit` for an appendrel parent). `None` if none were collected.
    pub fn of_tree(st: &PlannerState<'a>, table: Oid) -> Result<Option<RelEstimate<'a>>> {
        let env = st.ctx.env;
        let snap = env.snapshot();
        let analyzed = |s: &&RelationStats| s.columns.iter().any(|c| c.inherited) || s.extended.iter().any(|e| e.inherited);
        let Some(stats) = snap.relation_stats(table).map(|s| &**s).filter(analyzed) else { return Ok(None) };
        let mut tuples = 0.0;
        for member in env.without_other_temp(snap.inheritance_tree(table)) {
            tuples += RelEstimate::of(st, member)?.map_or(0.0, |r| r.tuples);
        }
        let params = st.ctx.param_values.as_deref();
        let extended = extended::Extended::load(st.ctx, table, Some(stats), true);
        Ok(Some(RelEstimate { extended, inherited: true, loops: 1.0, env, params, readers: st.stat_readers.clone(), table, pages: 0.0, tuples, visible: 0.0, entries: None, stats: Some(stats) }))
    }

    /// Pages and entries of a btree index whose predicate selects the share `selected` of the rows.
    pub fn index_size(&self, idx: &Index, selected: f64) -> (f64, f64) {
        let counted = self.stats.and_then(|s| s.index(idx.oid)).filter(|s| s.tuples >= 0.0);
        let recorded = counted.map(|s| (f64::from(s.pages.max(1)), f64::from(s.tuples)));
        let live = self.entries.map(|e| e * selected);
        let needed = |entries: f64| {
            let key: usize = idx.keys.iter().map(|k| typical_width(self.env, k.type_id)).sum();
            index_pages(idx.method, entries as u64, key) as f64
        };
        let pages = match (recorded, live) {
            (Some((pages, counted)), Some(live)) if live > counted => pages.max(needed(live)),
            (Some((pages, _)), _) => pages,
            (None, Some(live)) => needed(live),
            (None, None) => SMALL_INDEX_PAGES,
        };
        // A full index has an entry for every row, a partial one as many on a page as were counted.
        let entries = match recorded.filter(|_| idx.predicate.is_some()) {
            Some((counted_pages, counted)) => (counted * pages / counted_pages).round_ties_even(),
            None => clamp_rows(self.tuples * selected),
        };
        (pages, entries)
    }

    /// Rows passing every condition, at least one.
    pub fn rows(&self, quals: &[BoundExpr]) -> f64 {
        clamp_rows(self.tuples * self.conjunction(quals))
    }

    /// Groups that `rows` of the table's rows form on the columns `attnums` (`estimate_num_groups`).
    pub fn groups(&self, attnums: &[i16], rows: f64) -> f64 {
        let tuples = self.tuples.max(1.0);
        let factors = self.distinct_factors(attnums);
        let mut distinct: f64 = factors.iter().product();
        if factors.len() > 1 {
            let largest = factors.iter().copied().fold(1.0, f64::max);
            distinct = distinct.min((tuples * 0.1).max(largest));
        }
        let distinct = distinct.min(tuples).max(1.0);
        let missed = ((tuples - rows).max(0.0) / tuples).powf(tuples / distinct);
        clamp_rows((distinct * (1.0 - missed)).ceil()).min(rows.max(1.0))
    }

    /// Cost of evaluating `e` for a row, in operators.
    pub fn per_row(&self, e: &BoundExpr) -> f64 {
        crate::qual_order::per_row(self.env, &[], e)
    }

    /// Bytes of a row of the columns `attnums`, `None` for all of them.
    pub fn width(&self, attnums: Option<&[i16]>) -> f64 {
        let Some(rel) = self.env.snapshot().relation(self.table) else { return 0.0 };
        let read = |attnum: i16| attnums.is_none_or(|a| a.contains(&attnum) || a.contains(&0));
        let columns = rel.columns.iter().filter(|c| c.is_visible() && read(c.attnum));
        columns
            .map(|c| match self.column(c.attnum) {
                Some(s) if s.width > 0 => f64::from(s.width),
                _ => typical_width(self.env, c.type_id) as f64,
            })
            .sum()
    }

    /// Correlation of a column's order with the row order; 0 when unknown.
    pub fn correlation(&self, attnum: i16) -> f64 {
        self.column(attnum).and_then(|c| c.slot(KIND_CORRELATION)).and_then(|s| s.numbers.first()).map_or(0.0, |c| f64::from(*c))
    }

    pub(crate) fn column(&self, attnum: i16) -> Option<&'a ColumnStats> {
        match self.extended.expression_stats(attnum) {
            Some(stats) => stats,
            None => self.stats?.column(attnum, self.inherited),
        }
    }

    /// `clauselist_selectivity`: functional dependencies first, then the two ends of a range together, then
    /// every other condition as if independent.
    pub fn conjunction(&self, quals: &[BoundExpr]) -> f64 {
        let rewritten: Vec<BoundExpr> = quals.iter().map(|q| self.with_expressions(q)).collect();
        let mut flat = Vec::new();
        flatten(&rewritten, &mut flat);
        let mut used = vec![false; flat.len()];
        let mut sel = 1.0;
        // A single condition is estimated alone (`clauselist_selectivity`).
        if flat.len() > 1 && self.uses_objects() {
            sel *= self.mcv_and(&flat, &mut used);
            sel *= self.dependencies(&flat, &mut used);
        }
        (sel * self.independent(&flat, &mut used)).clamp(0.0, 1.0)
    }

    /// The conditions not `used` yet, without extended statistics over them together.
    fn independent(&self, flat: &[&BoundExpr], used: &mut [bool]) -> f64 {
        let mut sel = 1.0;
        let ends: Vec<Option<(i16, bool, f64, bool)>> = flat.iter().map(|q| self.range_end(q)).collect();
        for i in 0..flat.len() {
            let Some((attnum, ..)) = ends[i].filter(|_| !used[i]) else { continue };
            // Of several bounds on one side only the most selective counts.
            let mut sides: [Option<(f64, bool)>; 2] = [None, None];
            for j in i..flat.len() {
                let Some((_, lower, share, known)) = ends[j].filter(|(a, ..)| !used[j] && *a == attnum) else { continue };
                used[j] = true;
                let side = &mut sides[usize::from(lower)];
                if side.is_none_or(|(best, _)| share < best) {
                    *side = Some((share, known));
                }
            }
            sel *= match sides {
                [Some((high, known)), Some((low, also_known))] if known && also_known => {
                    let nulls = self.column(attnum).map_or(0.0, |c| f64::from(c.null_frac));
                    match low + high - 1.0 + nulls {
                        s if s > 0.0 => s,
                        // Contradictory ends select next to nothing; a clearly negative sum is a bad estimate.
                        s if s < -0.01 => DEFAULT_RANGE_INEQ_SEL,
                        _ => 1.0e-10,
                    }
                }
                [Some(_), Some(_)] => DEFAULT_RANGE_INEQ_SEL,
                [Some((one, _)), None] | [None, Some((one, _))] => one,
                [None, None] => 1.0,
            };
        }
        for (q, used) in flat.iter().zip(used.iter()) {
            if !used {
                sel *= self.clause(q);
            }
        }
        sel.clamp(0.0, 1.0)
    }

    fn clause(&self, e: &BoundExpr) -> f64 {
        if let Some(operator) = crate::planner_support::as_operator(self.env, e) {
            return self.clause(&operator);
        }
        let sel = match &e.kind {
            ExprKind::Bool(b) => match (b.op, b.args.as_slice()) {
                (BoolOp::And, args) => self.conjunction(args),
                (BoolOp::Or, args) => self.disjunction(args),
                (BoolOp::Not, [a]) => 1.0 - self.clause(a),
                (BoolOp::Not, _) => cost::sel_of(e),
            },
            ExprKind::NullTest(t) => match &strip_relabel(&t.arg).kind {
                ExprKind::Column(c) => match self.column(c.attnum) {
                    Some(s) if t.is_null => f64::from(s.null_frac),
                    Some(s) => 1.0 - f64::from(s.null_frac),
                    None => cost::sel_of(e),
                },
                _ => cost::sel_of(e),
            },
            ExprKind::ScalarArrayOp(s) => self.element_of_column(s).or_else(|| self.array_selectivity(s)).unwrap_or_else(|| cost::sel_of(e)),
            // `V` is `V = true` (`boolvarsel`).
            ExprKind::Column(c) => match self.column(c.attnum) {
                Some(_) => self.equal(c.attnum, Some(&Datum::Bool(true))),
                None => cost::sel_of(e),
            },
            ExprKind::BooleanTest(t) => match &strip_relabel(&t.arg).kind {
                ExprKind::Column(c) => match self.column(c.attnum) {
                    Some(s) => self.boolean_test(t.test, s),
                    None => cost::sel_of(e),
                },
                _ => cost::boolean_test(t.test, self.clause(&t.arg)),
            },
            // By the first column alone (`rowcomparesel`).
            ExprKind::RowCompare(r) => match (r.ops.first(), r.left.first(), r.right.first()) {
                (Some(op), Some(l), Some(r)) => {
                    let first = OpExpr { op: op.clone(), args: vec![l.clone(), r.clone()] };
                    self.clause(&BoundExpr::new(ExprKind::Op(Box::new(first)), e.ty))
                }
                _ => cost::sel_of(e),
            },
            _ => match self.contained(e) {
                Some(sel) => sel,
                None => self.comparison(e),
            },
        };
        sel.clamp(0.0, 1.0)
    }

    /// `scalararraysel` of a column compared with the elements of an array.
    fn array_selectivity(&self, s: &ScalarArrayOp) -> Option<f64> {
        let column = match &strip_relabel(&s.left).kind {
            ExprKind::Column(c) => Some(c.attnum),
            _ => None,
        };
        let (op, fixed) = match access::estimator(self.env, &s.op) {
            access::Estimator::Comparison(name) => (comparison_name(name), None),
            access::Estimator::Fixed(share) => ("", Some(share)),
        };
        if fixed.is_none() && !matches!(op, "=" | "<>" | "<" | "<=" | ">" | ">=") {
            return None;
        }
        let sorted = access::follows_histogram(self.env, s.op.op);
        let elements: Vec<Option<&Datum>> = match &s.right.kind {
            ExprKind::Array(a) => a.elements.iter().map(|v| self.value(v)).collect(),
            _ => match self.value(&s.right) {
                Some(Datum::Array(a)) => a.items.iter().map(Some).collect(),
                _ => Vec::new(),
            },
        };
        let each = |value: Option<&Datum>| {
            // The operators are strict: no row passes a comparison with a null element.
            if value.is_some_and(Datum::is_null) {
                return 0.0;
            }
            if let Some(share) = fixed {
                return share;
            }
            let Some(attnum) = column else {
                return match op {
                    "=" => DEFAULT_EQ_SEL,
                    "<>" => 1.0 - DEFAULT_EQ_SEL,
                    _ => DEFAULT_INEQ_SEL,
                };
            };
            let open = self.may_call(attnum, s.op.proc);
            let equal = || if open { self.equal(attnum, value) } else { 1.0 / self.distinct(attnum) };
            match op {
                "=" => equal(),
                "<>" => 1.0 - equal() - self.column(attnum).map_or(0.0, |x| f64::from(x.null_frac)),
                _ => match value {
                    Some(v) if v.is_null() => 0.0,
                    Some(v) => {
                        let v = BoundExpr::constant(v.clone(), pgarbor_types::TypeId::UNKNOWN);
                        let test = ColumnTest { sorted, attnum, proc: s.op.proc, op, value: &v };
                        self.ordered(&test).unwrap_or(DEFAULT_INEQ_SEL)
                    }
                    None => DEFAULT_INEQ_SEL,
                },
            }
        };
        let shares: Vec<f64> = if elements.is_empty() {
            if matches!(self.value(&s.right), Some(Datum::Array(_) | Datum::Null)) {
                Vec::new()
            } else {
                vec![each(None); UNKNOWN_ARRAY_LENGTH as usize]
            }
        } else {
            elements.into_iter().map(each).collect()
        };
        let (mut sel, mut disjoint) = if s.use_or { (0.0, 0.0) } else { (1.0, 1.0) };
        for share in shares {
            if s.use_or {
                sel = sel + share - sel * share;
                disjoint += share;
            } else {
                sel *= share;
                disjoint += share - 1.0;
            }
        }
        // Equalities with distinct constants cannot both hold, so their shares add up.
        let exclusive = if s.use_or { op == "=" } else { op == "<>" };
        Some(if exclusive && (0.0..=1.0).contains(&disjoint) { disjoint } else { sel })
    }

    /// Selectivity of a test of a boolean column (`booltestsel`).
    fn boolean_test(&self, test: BoolTestKind, stats: &ColumnStats) -> f64 {
        let unknown = f64::from(stats.null_frac);
        let most = stats.slot(KIND_MCV).and_then(|s| s.values.first().zip(s.numbers.first()));
        let is_true = match most {
            Some((Datum::Bool(true), share)) => f64::from(*share),
            Some((_, share)) => 1.0 - f64::from(*share) - unknown,
            None => (1.0 - unknown) / 2.0,
        };
        match test {
            BoolTestKind::IsUnknown => unknown,
            BoolTestKind::IsNotUnknown => 1.0 - unknown,
            BoolTestKind::IsTrue => is_true,
            BoolTestKind::IsNotTrue => 1.0 - is_true,
            BoolTestKind::IsFalse => 1.0 - is_true - unknown,
            BoolTestKind::IsNotFalse => is_true + unknown,
        }
    }

    /// Selectivity of `column @> array` and `column && array` by the frequency of the elements (`arraycontsel`).
    fn contained(&self, e: &BoundExpr) -> Option<f64> {
        let ExprKind::Op(o) = &e.kind else { return None };
        let [l, r] = o.args.as_slice() else { return None };
        let (l, r) = (strip_relabel(l), strip_relabel(r));
        let (column, value, all) = match (&l.kind, &r.kind, o.op.name.as_str()) {
            (ExprKind::Column(c), _, "@>") => (c, r, true),
            (_, ExprKind::Column(c), "<@") => (c, l, true),
            (ExprKind::Column(c), _, "&&") => (c, r, false),
            (_, ExprKind::Column(c), "&&") => (c, l, false),
            _ => return None,
        };
        let elements: Vec<&Datum> = match (&value.kind, self.value(value)) {
            (_, Some(Datum::Array(a))) => a.items.iter().collect(),
            (ExprKind::Array(a), _) => a.elements.iter().map(|v| self.value(v)).collect::<Option<_>>()?,
            _ => return None,
        };
        if all && elements.iter().any(|v| v.is_null()) {
            return Some(0.0);
        }
        let stats = self.column(column.attnum);
        let frequency = |v: &Datum| self.element_frequency(column.attnum, v);
        let mut distinct: Vec<&Datum> = Vec::new();
        for v in elements.into_iter().filter(|v| !v.is_null()) {
            if !distinct.contains(&v) {
                distinct.push(v);
            }
        }
        let sel = if all {
            distinct.into_iter().map(frequency).product::<f64>()
        } else {
            1.0 - distinct.into_iter().map(|v| 1.0 - frequency(v)).product::<f64>()
        };
        Some(sel * (1.0 - stats.map_or(0.0, |s| f64::from(s.null_frac))))
    }

    /// The share of the arrays of a column that hold `v`, by the frequencies of their elements.
    fn element_frequency(&self, attnum: i16, v: &Datum) -> f64 {
        let known = self.column(attnum).and_then(|s| s.slot(KIND_MCELEM));
        // The list of frequencies ends with the least and the greatest of them.
        let least = known.and_then(|s| s.numbers.get(s.values.len())).map(|f| f64::from(*f));
        let at = known.and_then(|s| s.values.iter().position(|k| order(k, v) == Some(Ordering::Equal)).and_then(|i| s.numbers.get(i)));
        at.map_or(least.map_or(DEFAULT_CONTAIN_SEL, |f| (f / 2.0).min(DEFAULT_CONTAIN_SEL)), |f| f64::from(*f))
    }

    /// `scalararraysel_containment`: `value = ANY (column)` passes the arrays that hold the value, and
    /// `value <> ALL (column)` the others.
    fn element_of_column(&self, s: &ScalarArrayOp) -> Option<f64> {
        let ExprKind::Column(c) = &strip_relabel(&s.right).kind else { return None };
        let value = self.value(&s.left)?;
        if !matches!((s.use_or, s.op.name.as_str()), (true, "=") | (false, "<>")) {
            return None;
        }
        if value.is_null() {
            return Some(0.0);
        }
        let not_null = 1.0 - self.column(c.attnum).map_or(0.0, |x| f64::from(x.null_frac));
        let held = self.element_frequency(c.attnum, value) * not_null;
        Some(if s.use_or { held } else { 1.0 - held })
    }

    fn comparison(&self, e: &BoundExpr) -> f64 {
        let Some(t) = column_test(self.env, e) else {
            if let Some(sel) = self.pattern_selectivity(e) {
                return sel;
            }
            // Not a column against a value: a user's estimator then has its default to give.
            return match &e.kind {
                ExprKind::Op(o) if o.op.op >= pgarbor_common::FIRST_NORMAL_OID && o.args.len() == 2 => {
                    match access::estimator(self.env, &o.op) {
                        access::Estimator::Fixed(share) => share,
                        access::Estimator::Comparison("=") => DEFAULT_EQ_SEL,
                        access::Estimator::Comparison("<>") => 1.0 - DEFAULT_EQ_SEL,
                        access::Estimator::Comparison("<" | "<=" | ">" | ">=") => DEFAULT_INEQ_SEL,
                        access::Estimator::Comparison(_) => cost::sel_of(e),
                    }
                }
                _ => cost::sel_of(e),
            };
        };
        let open = self.may_call(t.attnum, t.proc);
        match t.op {
            "=" if open => self.equal(t.attnum, self.value(t.value)),
            "=" => 1.0 / self.distinct(t.attnum),
            "<>" => {
                let nulls = self.column(t.attnum).map_or(0.0, |c| f64::from(c.null_frac));
                let equal = if open { self.equal(t.attnum, self.value(t.value)) } else { 1.0 / self.distinct(t.attnum) };
                1.0 - equal - nulls
            }
            _ => self.ordered(&t).unwrap_or(DEFAULT_INEQ_SEL),
        }
    }

    /// Selectivity of built-in regex (`~`, `!~`, `~*`, `!~*`) and LIKE (`~~`, `!~~`, `~~*`, `!~~*`)
    /// operators against a constant pattern (PG `like_support.c` `patternsel` / `regex_selectivity` /
    /// `like_selectivity`). Uses column MCV/histogram only when `may_call` grants stats access.
    fn pattern_selectivity(&self, e: &BoundExpr) -> Option<f64> {
        let ExprKind::Op(o) = &e.kind else { return None };
        if o.op.op >= pgarbor_common::FIRST_NORMAL_OID || o.op.collation == pgarbor_types::oids::INDETERMINATE_COLLATION {
            return None;
        }
        let [l, r] = o.args.as_slice() else { return None };
        let ExprKind::Column(c) = &strip_relabel(l).kind else { return None };
        let (is_regex, negated) = match o.op.name.as_str() {
            "~" | "~*" => (true, false),
            "!~" | "!~*" => (true, true),
            "~~" | "~~*" => (false, false),
            "!~~" | "!~~*" => (false, true),
            _ => return None,
        };
        let patt_datum = self.value(r)?;
        if patt_datum.is_null() {
            return Some(0.0);
        }
        let patt = patt_datum.as_str()?;
        let fallback = || {
            let base = if is_regex {
                regex_selectivity(patt.as_bytes(), 0)
            } else {
                like_selectivity(patt.as_bytes())
            };
            if negated { (1.0 - base).clamp(0.0, 1.0) } else { base }
        };
        if !self.may_call(c.attnum, o.op.proc) {
            return Some(fallback());
        }
        let Some(stats) = self.column(c.attnum) else {
            return Some(fallback());
        };
        let Ok(handle) = func::implementation(o.op.proc) else {
            return Some(fallback());
        };
        let io = IoConfig::default();
        let session = TestSession::default();
        let arg_types = [strip_relabel(l).ty, strip_relabel(r).ty];
        let fc = FuncCtx { env: self.env, io: &io, session: &session, arg_types: &arg_types, result_type: TypeId::BOOL, collation: o.op.collation };
        let eval_match = |val: &Datum| -> Option<bool> {
            let res = with_collation(fc.env, o.op.collation, |env| {
                handle.call(&[val.clone(), patt_datum.clone()], &FuncCtx { env, ..fc })
            }).ok()?;
            match res {
                Datum::Bool(b) => Some(b),
                _ => None,
            }
        };
        let null_frac = f64::from(stats.null_frac);
        let (mut common, mut matching) = (0.0, 0.0);
        if let Some(mcv) = stats.slot(KIND_MCV) {
            for (v, f) in mcv.values.iter().zip(&mcv.numbers) {
                let f = f64::from(*f);
                common += f;
                if eval_match(v)? {
                    matching += f;
                }
            }
        }
        let rest = (1.0 - null_frac - common).max(0.0);
        let rest_sel = match stats.slot(KIND_HISTOGRAM) {
            Some(h) if h.values.len() > 1 => {
                let mut hits = 0usize;
                let mut evaluated = true;
                for v in &h.values {
                    match eval_match(v) {
                        Some(true) => hits += 1,
                        Some(false) => {}
                        None => {
                            evaluated = false;
                            break;
                        }
                    }
                }
                if evaluated {
                    hits as f64 / h.values.len() as f64
                } else {
                    let base = if is_regex {
                        regex_selectivity(patt.as_bytes(), 0)
                    } else {
                        like_selectivity(patt.as_bytes())
                    };
                    if negated { (1.0 - base).clamp(0.0, 1.0) } else { base }
                }
            }
            _ => {
                let base = if is_regex {
                    regex_selectivity(patt.as_bytes(), 0)
                } else {
                    like_selectivity(patt.as_bytes())
                };
                if negated { (1.0 - base).clamp(0.0, 1.0) } else { base }
            }
        };
        Some((matching + rest * rest_sel).clamp(0.0, 1.0))
    }

    /// Whether `proc` may be shown values from the statistics of `attnum`.
    fn may_call(&self, attnum: i16, proc: Oid) -> bool {
        crate::qual_order::function_leakproof(self.env, proc) || access::readable(self.env, &self.readers, self.table, attnum)
    }

    /// The value of a constant or of a parameter known at planning time.
    fn value<'v>(&'v self, e: &'v BoundExpr) -> Option<&'v Datum> {
        match &strip_relabel(e).kind {
            ExprKind::Const(d) => Some(d),
            ExprKind::Param(n) => self.params?.get(usize::try_from(*n).ok()?.checked_sub(1)?),
            _ => None,
        }
    }

    /// `get_variable_numdistinct`.
    pub(crate) fn distinct(&self, attnum: i16) -> f64 {
        let whole = self.tuples.max(1.0);
        if self.is_unique(attnum) {
            return whole;
        }
        match self.column(attnum).map(|c| f64::from(c.distinct)) {
            Some(n) if n > 0.0 => n.min(whole),
            Some(n) if n < 0.0 => (-n * whole).round().max(1.0),
            _ if self.is_bool(attnum) => whole.min(2.0),
            _ => whole.min(DEFAULT_DISTINCT),
        }
    }

    fn is_bool(&self, attnum: i16) -> bool {
        let rel = self.env.snapshot().relation(self.table);
        rel.is_some_and(|r| r.columns.iter().any(|c| c.attnum == attnum && c.type_id == pgarbor_types::TypeId::BOOL))
    }

    /// Number of distinct values, unless it would only be the default for a column nobody counted.
    pub fn known_distinct(&self, attnum: i16) -> Option<f64> {
        let known = self.is_unique(attnum) || self.column(attnum).is_some_and(|c| c.distinct != 0.0);
        known.then(|| self.distinct(attnum))
    }

    pub(crate) fn is_unique(&self, attnum: i16) -> bool {
        attnum == CTID_ATTNUM || crate::system_index::indexes_of(self.env, self.table).iter().any(|i| {
            i.unique && i.predicate.is_none() && matches!(i.key_columns(), [k] if k.column == Some(attnum))
        })
    }

    /// `get_variable_numdistinct` for a join key, and whether the number is only the default.
    fn key_distinct(&self, attnum: i16) -> (f64, bool) {
        let counted = self.known_distinct(attnum).is_some() || self.tuples < DEFAULT_DISTINCT;
        (self.distinct(attnum), !counted)
    }

    /// Whether a unique index leaves at most one row for given values of `columns`
    /// (`relation_has_unique_index_for`).
    pub fn allows_one_row(&self, columns: &[i16]) -> bool {
        crate::system_index::indexes_of(self.env, self.table).iter().any(|i| {
            let covered = |k: &pgarbor_catalog::model::IndexKey| k.column.is_some_and(|c| columns.contains(&c));
            i.unique && i.valid && i.immediate && i.predicate.is_none() && i.key_columns().iter().all(covered)
        })
    }

    /// The share of the rows in the bucket of a value of `attnum`, for a table hashed into `buckets` buckets by it
    /// (`estimate_hash_bucket_stats`). `rows` of the table's rows are left by its own conditions.
    pub fn bucket_share(&self, attnum: i16, rows: f64, buckets: f64) -> f64 {
        let stats = self.column(attnum);
        let most = stats.and_then(|s| s.slot(KIND_MCV)).and_then(|s| s.numbers.first()).map_or(0.0, |f| f64::from(*f));
        let (distinct, default) = self.key_distinct(attnum);
        if default {
            return most.max(0.1);
        }
        let present = 1.0 - stats.map_or(0.0, |s| f64::from(s.null_frac));
        let average = present / distinct;
        let left = clamp_rows(distinct * rows / self.tuples.max(1.0));
        let share = 1.0 / left.min(buckets);
        let share = if average > 0.0 && most > average { share * most / average } else { share };
        share.clamp(1.0e-6, 1.0)
    }

    /// Selectivity of `self.a = other.b` (`eqjoinsel_inner`).
    pub fn join_selectivity(&self, a: i16, other: &RelEstimate, b: i16) -> f64 {
        let ((da, _), (db, _)) = (self.key_distinct(a), other.key_distinct(b));
        let (sa, sb) = (self.column(a), other.column(b));
        let nulls = |s: Option<&ColumnStats>| s.map_or(0.0, |s| f64::from(s.null_frac));
        let (na, nb) = (nulls(sa), nulls(sb));
        let (Some(ma), Some(mb)) = (sa.and_then(|s| s.slot(KIND_MCV)), sb.and_then(|s| s.slot(KIND_MCV))) else {
            return ((1.0 - na) * (1.0 - nb) / da.max(db)).clamp(0.0, 1.0);
        };
        // Match the most common values with each other, and spread the rest.
        let mut taken = vec![false; mb.numbers.len().min(mb.values.len())];
        let (mut both, mut matched_a, mut matched_b, mut unmatched_a, mut matches) = (0.0, 0.0, 0.0, 0.0, 0.0);
        for (value, share) in ma.values.iter().zip(&ma.numbers) {
            let share = f64::from(*share);
            let at = (0..taken.len()).find(|i| !taken[*i] && order(value, &mb.values[*i]) == Some(Ordering::Equal));
            let Some(i) = at else {
                unmatched_a += share;
                continue;
            };
            taken[i] = true;
            matches += 1.0;
            matched_a += share;
            matched_b += f64::from(mb.numbers[i]);
            both += share * f64::from(mb.numbers[i]);
        }
        let unmatched_b: f64 = (0..taken.len()).filter(|i| !taken[*i]).map(|i| f64::from(mb.numbers[i])).sum();
        let other_a = (1.0 - na - matched_a - unmatched_a).clamp(0.0, 1.0);
        let other_b = (1.0 - nb - matched_b - unmatched_b).clamp(0.0, 1.0);
        let one_way = |unmatched: f64, rest: f64, d: f64, common: usize, their_unmatched: f64, their_rest: f64| {
            let common = common as f64;
            let first = if d > common { unmatched * their_rest / (d - common) } else { 0.0 };
            let second = if d > matches { rest * (their_rest + their_unmatched) / (d - matches) } else { 0.0 };
            both + first + second
        };
        let from_a = one_way(unmatched_a, other_a, db, taken.len(), unmatched_b, other_b);
        let from_b = one_way(unmatched_b, other_b, da, ma.numbers.len(), unmatched_a, other_a);
        from_a.min(from_b).clamp(0.0, 1.0)
    }

    /// Selectivity of `column = value` (`var_eq_const`, `var_eq_non_const` when the value is not known).
    fn equal(&self, attnum: i16, value: Option<&Datum>) -> f64 {
        if value.is_some_and(Datum::is_null) {
            return 0.0;
        }
        let distinct = self.distinct(attnum);
        let Some(stats) = self.column(attnum).filter(|_| !self.is_unique(attnum)) else { return 1.0 / distinct };
        let present = 1.0 - f64::from(stats.null_frac);
        let mcv = stats.slot(KIND_MCV);
        let most = mcv.and_then(|s| s.numbers.first()).map(|f| f64::from(*f));
        let Some(value) = value else {
            return (present / distinct).min(most.unwrap_or(1.0));
        };
        let Some(mcv) = mcv else { return present / distinct };
        if let Some(i) = mcv.values.iter().position(|v| order(v, value) == Some(Ordering::Equal)) {
            return mcv.numbers.get(i).map_or(0.0, |f| f64::from(*f));
        }
        let common: f64 = mcv.numbers.iter().map(|f| f64::from(*f)).sum();
        let others = (distinct - mcv.numbers.len() as f64).max(1.0);
        let least = mcv.numbers.last().map_or(1.0, |f| f64::from(*f));
        let non_mcv = (present - common).max(0.0) / others;
        // Avoid f32 MCV-frequency rounding pushing a uniform non-MCV estimate just below
        // `present / distinct` (e.g., 100 entries of 10/1700 rounded up in f32 on prtx2_2).
        let avg = present / distinct;
        let eps = 0.5 * f64::from(f32::EPSILON) * common / others;
        let non_mcv = if non_mcv < avg && avg - non_mcv <= eps { avg } else { non_mcv };
        non_mcv.min(least)
    }

    /// Share of the rows whose column compares as `op` (`<`, `<=`, `>`, `>=`) with the constant `value`.
    pub fn compared(&self, attnum: i16, op: &str, value: &BoundExpr) -> Option<f64> {
        self.inequality(&ColumnTest { sorted: true, attnum, proc: 0, op, value })
    }

    /// `scalarineqsel` as the reader of the table sees it: an operator that may not be shown the values takes
    /// half of the rows that are not NULL, if the column has statistics at all.
    fn ordered(&self, t: &ColumnTest) -> Option<f64> {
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
    fn range_end(&self, e: &BoundExpr) -> Option<(i16, bool, f64, bool)> {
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

fn flatten<'e>(quals: &'e [BoundExpr], out: &mut Vec<&'e BoundExpr>) {
    for q in quals {
        match &q.kind {
            ExprKind::Bool(b) if b.op == BoolOp::And => flatten(&b.args, out),
            _ => out.push(q),
        }
    }
}

fn column_test<'e>(env: &CatalogEnv, e: &'e BoundExpr) -> Option<ColumnTest<'e>> {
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

fn like_selectivity(patt: &[u8]) -> f64 {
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

fn regex_selectivity(patt: &[u8], fixed_prefix_len: usize) -> f64 {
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
