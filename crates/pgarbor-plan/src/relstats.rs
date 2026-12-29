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
use pgarbor_common::{Oid, Result};
use pgarbor_sql::ir::{BoolTestKind, BoolOp, BoundExpr, ExprKind, OpExpr, ScalarArrayOp};
use pgarbor_types::context::{FuncCtx, IoConfig, TestSession};
use pgarbor_types::func;
use pgarbor_types::physical::{rows_per_page_with_fillfactor, typical_width};
use pgarbor_types::text::collate::with_collation;
use pgarbor_types::{Datum, TypeId};

use crate::context::PlannerState;
use crate::cost;
use crate::planner::CTID_ATTNUM;
use crate::scan_cost::SMALL_INDEX_PAGES;
use pgarbor_sql::predicate::strip_relabel;

mod access;
mod extended;
#[path = "relstats_sel.rs"]
mod relstats_sel;

pub use access::StatReader;
pub(crate) use relstats_sel::{clamp_rows, comparison_name, order, UNKNOWN_ARRAY_LENGTH};
use relstats_sel::{column_test, flatten, like_selectivity, regex_selectivity};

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
}
