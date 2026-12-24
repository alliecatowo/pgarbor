//! Extended statistics in row estimates (PG `extended_stats.c`, `mcv.c`, `dependencies.c` and the
//! multivariate part of `estimate_num_groups`).
//!
//! An expression that a statistics object was made over counts as a column of its own: conditions are
//! rewritten so that it appears as a column numbered from [`EXPRESSION`] downwards.
use std::cell::Cell;
use std::cmp::Ordering;
use std::collections::HashMap;

use pgarbor_catalog::model::stats::{ColumnStats, ExtendedStats, McvItem, RelationStats};
use pgarbor_catalog::model::StoredExpr;
use pgarbor_catalog::CatalogEnv;
use pgarbor_common::Oid;
use pgarbor_sql::binder::context::{BindContext, BindSession, Binder, ExprCtx};
use pgarbor_sql::binder::stored::bind_stored_expr;
use pgarbor_sql::ir::{BoolOp, BoundExpr, CoercionForm, ColumnRef, ExprKind};
use pgarbor_sql::predicate::strip_relabel;
use pgarbor_sql::source::SourceMap;
use pgarbor_types::catalog_data::CastContext;
use pgarbor_types::compare::cmp_datums;
use pgarbor_types::context::IoConfig;
use pgarbor_types::{Datum, TypeId};

use super::{column_test, order, RelEstimate};
use crate::context::{PlanContext, PlannerState};
use crate::index::strip_collate;
use crate::simplify::simplify_expr;

/// Number of the first expression; the next ones count down from it, past every system column.
const EXPRESSION: i16 = -1000;

#[derive(Default)]
pub(super) struct Extended<'a> {
    /// Expressions of the statistics objects, over range-table entry 0, and what ANALYZE found of each.
    exprs: Vec<(BoundExpr, Option<&'a ColumnStats>)>,
    objects: Vec<Object<'a>>,
    /// Set while the estimate that assumes independence is taken, which no statistics object may change.
    suppressed: Cell<bool>,
}

struct Object<'a> {
    /// The columns and expressions in the order of the values of an MCV item.
    dims: Vec<i16>,
    /// Number of key columns: attribute `-i` in the collected data is `dims[columns + i - 1]`.
    columns: usize,
    data: &'a ExtendedStats,
}

impl Object<'_> {
    fn id(&self, attr: i16) -> i16 {
        match usize::try_from(-i32::from(attr)) {
            Ok(i) if i > 0 => self.dims.get(self.columns + i - 1).copied().unwrap_or(attr),
            _ => attr,
        }
    }
}

fn at_rel_zero(e: &BoundExpr) -> Option<BoundExpr> {
    e.clone()
        .transform(&mut |mut e: BoundExpr| {
            match &mut e.kind {
                ExprKind::Column(c) => c.rt_index = 0,
                // Expressions that differ only in how a cast was written are equal.
                ExprKind::Cast(c) => (c.form, c.plan.context) = (CoercionForm::Implicit, CastContext::Implicit),
                _ => {}
            }
            Ok(e)
        })
        .ok()
}

/// The stored expression bound over `table`; `None` if it no longer binds.
fn bind(plan: &PlanContext<'_>, stored: &StoredExpr, table: Oid) -> Option<BoundExpr> {
    let env = plan.env;
    let ctx = BindContext {
        env,
        session: BindSession { database: String::new() },
        io_config: IoConfig::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    let src = SourceMap::new(&stored.sql);
    let mut binder = Binder::new(&ctx, &src);
    let bound = bind_stored_expr(&mut binder, stored, table, ExprCtx::index_expr()).ok()?;
    // Folded and inlined as the conditions it is compared with are.
    at_rel_zero(&simplify_expr(&mut PlannerState::new(plan), bound).ok()?)
}

impl<'a> Extended<'a> {
    pub fn load(plan: &PlanContext<'_>, table: Oid, stats: Option<&'a RelationStats>, inherited: bool) -> Extended<'a> {
        let mut out = Extended::default();
        let Some(stats) = stats else { return out };
        // The statistics of an index expression (PG `examine_variable` looks at the indexes first).
        for idx in plan.env.snapshot().indexes_of(table).into_iter().filter(|i| !inherited && i.predicate.is_none()) {
            let Some(counted) = stats.index(idx.oid) else { continue };
            for (at, key) in idx.keys.iter().enumerate() {
                let Some(bound) = key.expr.as_ref().and_then(|stored| bind(plan, stored, table)) else { continue };
                let found = counted.columns.iter().find(|c| usize::try_from(c.attnum).is_ok_and(|n| n == at + 1));
                if found.is_some() && !out.exprs.iter().any(|(e, _)| *e == bound) {
                    out.exprs.push((bound, found));
                }
            }
        }
        for data in stats.extended.iter().filter(|e| e.inherited == inherited) {
            let Some(object) = plan.env.snapshot().statistic_ext(data.statistic) else { continue };
            let mut dims = object.keys.clone();
            for (i, stored) in object.exprs.iter().enumerate() {
                let found = data.exprs.as_ref().and_then(|all| all.get(i)).and_then(Option::as_ref);
                let Some(bound) = bind(plan, stored, table) else {
                    dims.push(0);
                    continue;
                };
                let known = out.exprs.iter().position(|(e, _)| *e == bound);
                let at = known.unwrap_or_else(|| {
                    out.exprs.push((bound, found));
                    out.exprs.len() - 1
                });
                dims.push(EXPRESSION.saturating_sub(i16::try_from(at).unwrap_or(i16::MAX)));
            }
            out.objects.push(Object { dims, columns: object.keys.len(), data });
        }
        out
    }

    pub fn expression_stats(&self, attnum: i16) -> Option<Option<&'a ColumnStats>> {
        let at = usize::try_from(i32::from(EXPRESSION) - i32::from(attnum)).ok()?;
        self.exprs.get(at).map(|(_, stats)| *stats)
    }
}

/// The column `e` names, itself an expression's number or a user column.
fn column_of(e: &BoundExpr) -> Option<i16> {
    match &strip_relabel(e).kind {
        ExprKind::Column(c) if c.levels_up == 0 && (c.attnum > 0 || c.attnum <= EXPRESSION) => Some(c.attnum),
        _ => None,
    }
}

fn add(to: &mut Vec<i16>, attr: i16) {
    if !to.contains(&attr) {
        to.push(attr);
    }
}

fn combine(simple: f64, mcv: f64, base: f64, total: f64) -> f64 {
    let other = (simple - base).clamp(0.0, 1.0).min((1.0 - total).max(0.0));
    (mcv + other).clamp(0.0, 1.0)
}

/// Frequencies and base frequencies summed over the items `picked` chooses.
fn sums(items: &[McvItem], picked: impl Fn(usize) -> bool) -> (f64, f64) {
    items.iter().enumerate().filter(|(i, _)| picked(*i)).fold((0.0, 0.0), |(f, b), (_, item)| (f + item.frequency, b + item.base_frequency))
}

impl RelEstimate<'_> {
    /// The number of `e` if a statistics object was made over exactly this expression.
    pub(crate) fn expression_id(&self, e: &BoundExpr) -> Option<i16> {
        if self.extended.exprs.is_empty() || matches!(e.kind, ExprKind::Column(_) | ExprKind::Const(_)) {
            return None;
        }
        let e = at_rel_zero(strip_collate(e))?;
        let at = self.extended.exprs.iter().position(|(x, _)| *strip_collate(x) == e)?;
        Some(EXPRESSION.saturating_sub(i16::try_from(at).ok()?))
    }

    /// `e` with every expression that has statistics replaced by its column number.
    pub(super) fn with_expressions(&self, e: &BoundExpr) -> BoundExpr {
        if self.extended.exprs.is_empty() {
            return e.clone();
        }
        e.clone()
            .transform(&mut |mut x: BoundExpr| {
                if let Some(attnum) = self.expression_id(&x) {
                    x.kind = ExprKind::Column(ColumnRef { levels_up: 0, rt_index: 0, attnum, pos: 0 });
                }
                Ok(x)
            })
            .unwrap_or_else(|_| e.clone())
    }

    pub(super) fn uses_objects(&self) -> bool {
        !self.extended.suppressed.get()
    }

    /// The estimate `estimate` makes without statistics over several columns (`use_extended_stats` off).
    fn without_objects(&self, estimate: impl FnOnce() -> f64) -> f64 {
        let before = self.extended.suppressed.replace(true);
        let sel = estimate();
        self.extended.suppressed.set(before);
        sel
    }

    /// The columns a condition reads, if it is of a form an MCV list can tell the outcome of.
    fn mcv_columns(&self, e: &BoundExpr, out: &mut Vec<i16>) -> bool {
        match &e.kind {
            ExprKind::Bool(b) => b.args.iter().all(|a| self.mcv_columns(a, out)),
            ExprKind::NullTest(t) => column_of(&t.arg).map(|a| add(out, a)).is_some(),
            ExprKind::ScalarArrayOp(s) => match column_of(&s.left) {
                Some(a) if self.array(&s.right).is_some() && matches!(s.op.name.as_str(), "=" | "<>" | "<" | "<=" | ">" | ">=") => {
                    add(out, a);
                    true
                }
                _ => false,
            },
            ExprKind::Column(_) => e.ty == TypeId::BOOL && column_of(e).map(|a| add(out, a)).is_some(),
            _ => match column_test(self.env, e) {
                Some(t) if self.value(t.value).is_some() => {
                    add(out, t.attnum);
                    true
                }
                _ => false,
            },
        }
    }

    fn array<'v>(&'v self, e: &'v BoundExpr) -> Option<Vec<&'v Datum>> {
        match &strip_relabel(e).kind {
            ExprKind::Array(a) => a.elements.iter().map(|v| self.value(v)).collect(),
            _ => match self.value(e)? {
                Datum::Array(a) => Some(a.items.iter().collect()),
                Datum::Null => Some(Vec::new()),
                _ => None,
            },
        }
    }

    fn holds(&self, ty: TypeId, item: &Datum, op: &str, value: &Datum) -> bool {
        if item.is_null() || value.is_null() {
            return false;
        }
        let Some(o) = order(item, value).or_else(|| cmp_datums(self.env, ty, item, value).ok()) else { return false };
        match op {
            "=" => o == Ordering::Equal,
            "<>" => o != Ordering::Equal,
            "<" => o == Ordering::Less,
            "<=" => o != Ordering::Greater,
            ">" => o == Ordering::Greater,
            ">=" => o != Ordering::Less,
            _ => false,
        }
    }

    /// Whether the values of one MCV item pass the condition (`mcv_get_match_bitmap`).
    fn item_passes(&self, dims: &[i16], item: &McvItem, e: &BoundExpr) -> bool {
        let at = |attr: i16| dims.iter().position(|d| *d == attr).and_then(|i| item.values.get(i));
        match &e.kind {
            ExprKind::Bool(b) => match b.op {
                BoolOp::And => b.args.iter().all(|a| self.item_passes(dims, item, a)),
                BoolOp::Or => b.args.iter().any(|a| self.item_passes(dims, item, a)),
                BoolOp::Not => !b.args.iter().any(|a| self.item_passes(dims, item, a)),
            },
            ExprKind::NullTest(t) => column_of(&t.arg).and_then(at).is_some_and(|v| v.is_null() == t.is_null),
            ExprKind::ScalarArrayOp(s) => {
                let (Some(v), Some(array)) = (column_of(&s.left).and_then(at), self.array(&s.right)) else { return false };
                let ty = strip_relabel(&s.left).ty;
                let one = |x: &&Datum| self.holds(ty, v, &s.op.name, x);
                if s.use_or {
                    array.iter().any(one)
                } else {
                    !v.is_null() && array.iter().all(one)
                }
            }
            ExprKind::Column(_) => column_of(e).and_then(at).is_some_and(|v| *v == Datum::Bool(true)),
            _ => match column_test(self.env, e) {
                Some(t) => match (at(t.attnum), self.value(t.value)) {
                    (Some(v), Some(value)) => self.holds(strip_relabel(t.value).ty, v, t.op, value),
                    _ => false,
                },
                None => false,
            },
        }
    }

    /// The statistics object with an MCV list that covers most columns of the conditions still to be
    /// estimated, and which of them it covers (`choose_best_statistics`).
    fn best_mcv(&self, columns: &[Option<Vec<i16>>]) -> Option<(usize, Vec<usize>)> {
        let mut best: Option<(usize, usize, usize, Vec<usize>)> = None;
        for (i, object) in self.extended.objects.iter().enumerate() {
            if object.data.mcv.is_none() {
                continue;
            }
            let mut matched = Vec::new();
            let mut clauses = Vec::new();
            for (at, c) in columns.iter().enumerate() {
                let Some(c) = c.as_ref().filter(|c| c.iter().all(|a| object.dims.contains(a))) else { continue };
                c.iter().for_each(|a| add(&mut matched, *a));
                clauses.push(at);
            }
            let (n, keys) = (matched.len(), object.dims.len());
            let better = best.as_ref().map_or(n >= 2, |(m, k, ..)| n > *m || (n == *m && keys < *k));
            if better {
                best = Some((n, keys, i, clauses));
            }
        }
        best.map(|(_, _, i, clauses)| (i, clauses))
    }

    fn clause_columns(&self, quals: &[&BoundExpr], used: &[bool]) -> Vec<Option<Vec<i16>>> {
        quals
            .iter()
            .zip(used)
            .map(|(q, used)| {
                let mut columns = Vec::new();
                (!used && self.mcv_columns(q, &mut columns) && !columns.is_empty()).then_some(columns)
            })
            .collect()
    }

    /// AND-ed conditions estimated by MCV lists (`statext_mcv_clauselist_selectivity`), marking them used.
    pub(super) fn mcv_and(&self, quals: &[&BoundExpr], used: &mut [bool]) -> f64 {
        let mut sel = 1.0;
        loop {
            let columns = self.clause_columns(quals, used);
            let Some((object, clauses)) = self.best_mcv(&columns) else { return sel };
            let Some(object) = self.extended.objects.get(object) else { return sel };
            let Some(items) = object.data.mcv.as_deref() else { return sel };
            let chosen: Vec<&BoundExpr> = clauses.iter().map(|i| quals[*i]).collect();
            let simple = self.without_objects(|| self.independent(&chosen, &mut vec![false; chosen.len()]));
            let (mcv, base) = sums(items, |i| chosen.iter().all(|c| self.item_passes(&object.dims, &items[i], c)));
            let (total, _) = sums(items, |_| true);
            sel *= combine(simple, mcv, base, total);
            clauses.iter().for_each(|i| used[*i] = true);
        }
    }

    /// OR-ed conditions, with what MCV lists know of them and of their overlap.
    pub(super) fn disjunction(&self, args: &[BoundExpr]) -> f64 {
        let quals: Vec<&BoundExpr> = args.iter().collect();
        let mut used = vec![false; quals.len()];
        let mut sel = 0.0;
        while self.uses_objects() {
            let columns = self.clause_columns(&quals, &used);
            let Some((object, clauses)) = self.best_mcv(&columns) else { break };
            let Some(object) = self.extended.objects.get(object) else { break };
            let Some(items) = object.data.mcv.as_deref() else { break };
            let (total, _) = sums(items, |_| true);
            let (mut any, mut simple_any, mut own) = (vec![false; items.len()], 0.0, 0.0);
            for at in clauses {
                used[at] = true;
                let simple = self.without_objects(|| self.clause(quals[at]));
                let simple_overlap = simple_any * simple;
                simple_any = (simple_any + simple - simple_overlap).clamp(0.0, 1.0);
                let passes: Vec<bool> = items.iter().map(|item| self.item_passes(&object.dims, item, quals[at])).collect();
                let (mcv, base) = sums(items, |i| passes[i]);
                let (both, both_base) = sums(items, |i| passes[i] && any[i]);
                any.iter_mut().zip(&passes).for_each(|(a, p)| *a |= p);
                let one_column = columns[at].as_ref().is_some_and(|c| c.len() == 1);
                let clause = if one_column { simple } else { combine(simple, mcv, base, total) };
                own = (own + clause - combine(simple_overlap, both, both_base, total)).clamp(0.0, 1.0);
            }
            sel = sel + own - sel * own;
        }
        for (q, _) in quals.iter().zip(&used).filter(|(_, used)| !**used) {
            let one = self.clause(q);
            sel = sel + one - sel * one;
        }
        sel
    }

    /// The column a condition pins to some values, as functional dependencies need it.
    fn determined(&self, e: &BoundExpr) -> Option<i16> {
        let known = |v: &BoundExpr| matches!(strip_relabel(v).kind, ExprKind::Const(_) | ExprKind::Param(_));
        match &e.kind {
            ExprKind::Bool(b) => match (b.op, b.args.as_slice()) {
                (BoolOp::Or, args) => {
                    let first = self.determined(args.first()?)?;
                    args.iter().all(|a| self.determined(a) == Some(first)).then_some(first)
                }
                (BoolOp::Not, [a]) => column_of(a).filter(|_| a.ty == TypeId::BOOL),
                _ => None,
            },
            ExprKind::Column(_) => column_of(e).filter(|_| e.ty == TypeId::BOOL),
            ExprKind::ScalarArrayOp(s) => column_of(&s.left).filter(|_| s.use_or && s.op.name == "=" && self.array(&s.right).is_some()),
            _ => column_test(self.env, e).filter(|t| t.op == "=" && known(t.value)).map(|t| t.attnum),
        }
    }

    /// `dependencies_clauselist_selectivity`: the selectivity of the equality conditions on columns that a
    /// statistics object of kind `dependencies` relates, marking them used.
    pub(super) fn dependencies(&self, quals: &[&BoundExpr], used: &mut [bool]) -> f64 {
        if self.extended.objects.iter().all(|o| o.data.dependencies.is_none()) {
            return 1.0;
        }
        let pinned: Vec<Option<i16>> = quals.iter().zip(used.iter()).map(|(q, used)| if *used { None } else { self.determined(q) }).collect();
        let mut columns: HashMap<i16, f64> = HashMap::new();
        for (q, attr) in quals.iter().zip(&pinned) {
            if let Some(attr) = attr {
                *columns.entry(*attr).or_insert(1.0) *= self.clause(q);
            }
        }
        let all: Vec<(Vec<i16>, f64)> = self
            .extended
            .objects
            .iter()
            .filter(|o| o.dims.iter().filter(|a| columns.contains_key(a)).count() > 1)
            .flat_map(|o| o.data.dependencies.iter().flatten().map(move |d| (d.attrs.iter().map(|a| o.id(*a)).collect(), d.degree)))
            .collect();
        // Widest first, then strongest; a column already implied is not explained again.
        let mut left: Vec<i16> = columns.keys().copied().collect();
        let mut chosen: Vec<(&[i16], i16, f64)> = Vec::new();
        while left.len() > 1 {
            let best = all
                .iter()
                .filter(|(attrs, _)| attrs.len() > 1 && attrs.iter().all(|a| left.contains(a)))
                .max_by(|a, b| a.0.len().cmp(&b.0.len()).then(a.1.total_cmp(&b.1)));
            let Some((attrs, degree)) = best else { break };
            let Some((implied, from)) = attrs.split_last() else { break };
            chosen.push((from, *implied, *degree));
            left.retain(|a| a != implied);
        }
        if chosen.is_empty() {
            return 1.0;
        }
        let mut related: Vec<i16> = chosen.iter().flat_map(|(from, to, _)| from.iter().copied().chain([*to])).collect();
        related.sort_unstable();
        related.dedup();
        for (from, implied, degree) in chosen.iter().rev() {
            let s1: f64 = from.iter().filter_map(|a| columns.get(a)).product();
            let s2 = columns.get(implied).copied().unwrap_or(1.0);
            let s2 = if s1 <= s2 { degree + (1.0 - degree) * s2 } else { degree * s2 / s1 + (1.0 - degree) * s2 };
            columns.insert(*implied, s2);
        }
        for (attr, used) in pinned.iter().zip(used) {
            *used |= attr.is_some_and(|a| related.contains(&a));
        }
        related.iter().filter_map(|a| columns.get(a)).product::<f64>().clamp(0.0, 1.0)
    }

    /// The columns among `vars` that one statistics object counted together, and their distinct count.
    /// An object with most expressions among them wins, then one with most columns.
    pub(crate) fn counted_together(&self, vars: &[i16]) -> Option<(Vec<i16>, f64)> {
        let mut best: Option<(Vec<i16>, f64)> = None;
        let mut matched = (0, 0);
        for object in &self.extended.objects {
            let Some(items) = object.data.ndistinct.as_deref() else { continue };
            let shared: Vec<i16> = vars.iter().copied().filter(|a| object.dims.contains(a)).collect();
            let exprs = shared.iter().filter(|a| **a <= EXPRESSION).count();
            let of_kind = (exprs, shared.len() - exprs);
            if shared.len() < 2 || of_kind <= matched {
                continue;
            }
            let exact = items.iter().find(|i| i.attrs.len() == shared.len() && i.attrs.iter().all(|a| shared.contains(&object.id(*a))));
            if let Some(item) = exact {
                matched = of_kind;
                best = Some((shared, item.ndistinct));
            }
        }
        best
    }

    /// The distinct counts to multiply for grouping by `vars`: one for each set of them that a statistics
    /// object counted together, one for each other (`estimate_multivariate_ndistinct`).
    pub(crate) fn distinct_factors(&self, vars: &[i16]) -> Vec<f64> {
        let mut left = vars.to_vec();
        let mut out = Vec::new();
        while left.len() > 1 {
            let Some((counted, n)) = self.counted_together(&left) else { break };
            out.push(n);
            left.retain(|a| !counted.contains(a));
        }
        out.extend(left.iter().map(|a| self.distinct(*a)));
        out
    }
}
