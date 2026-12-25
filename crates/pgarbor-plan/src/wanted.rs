//! How one table is read ([`Wanted`]), how many rows a `LIMIT` leaves ([`Share`]), and what is equal in the rows of a part
//! of a query, which says when an order needs no sort ([`Equal`]).

use pgarbor_common::{Oid, FIRST_NORMAL_OID};
use pgarbor_sql::ir::{BoundExpr, ExprKind};
use pgarbor_sql::predicate::strip_relabel;
use pgarbor_types::catalog_data::Volatility;
use pgarbor_types::{oids, Datum};

use crate::logical::{LogicalNode, LogicalPlan};
use crate::paths::Goal;
use crate::plan::{JoinType, SortKeySpec};
use crate::relstats::clamp_rows;
use crate::scan_cost::Cost;
use crate::simplify::split_conjuncts;

/// A number of rows in `LIMIT` or `OFFSET`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RowCount {
    Known(f64),
    /// Known only when the query runs: a tenth of the rows.
    Unknown,
}

impl RowCount {
    /// `None` without the clause, or with one that is NULL.
    fn of(e: Option<&BoundExpr>, params: Option<&[Datum]>, least: f64) -> Option<RowCount> {
        let value = match &e?.kind {
            ExprKind::Const(d) => Some(d),
            ExprKind::Param(n) => usize::try_from(*n).ok().and_then(|n| params?.get(n.checked_sub(1)?)),
            _ => None,
        };
        match value {
            Some(Datum::Null) => None,
            Some(Datum::Int8(n)) => Some(RowCount::Known((*n as f64).max(least))),
            _ => Some(RowCount::Unknown),
        }
    }

    fn rows(self, input: f64) -> f64 {
        match self {
            RowCount::Known(n) => n,
            RowCount::Unknown => clamp_rows(input * 0.1),
        }
    }
}

/// How many of the rows are read.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Share {
    pub limit: Option<RowCount>,
    pub offset: Option<RowCount>,
}

impl Share {
    pub fn of_limit(count: Option<&BoundExpr>, offset: Option<&BoundExpr>, params: Option<&[Datum]>) -> Share {
        let offset = RowCount::of(offset, params, 0.0).filter(|o| *o != RowCount::Known(0.0));
        Share { limit: RowCount::of(count, params, 1.0), offset }
    }

    /// Rows a sort below the limit has to keep.
    pub fn kept(&self) -> Option<f64> {
        match (self.limit?, self.offset) {
            (RowCount::Known(n), None) => Some(n),
            (RowCount::Known(n), Some(RowCount::Known(skipped))) => Some(n + skipped),
            _ => None,
        }
    }

    /// Cost and number of the rows that `LIMIT` and `OFFSET` leave of `rows` (`adjust_limit_rows_costs`).
    pub(crate) fn limited(&self, input: Cost, rows: f64) -> (Cost, f64) {
        let (mut cost, mut left) = (input, rows);
        let per_row = if rows > 0.0 { (input.total - input.startup) / rows } else { 0.0 };
        if let Some(offset) = self.offset {
            let skipped = offset.rows(rows).min(rows);
            cost.startup += per_row * skipped;
            left = (rows - skipped).max(1.0);
        }
        if let Some(limit) = self.limit {
            left = limit.rows(rows).min(left);
            cost.total = cost.startup + per_row * left;
            left = left.max(1.0);
        }
        (cost, left)
    }
}

/// How one table is read.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Wanted {
    /// The order that an index may give.
    pub keys: Vec<SortKeySpec>,
    /// The scan is a look-up that is repeated so often, with the values of an outer row in its conditions.
    pub loops: Option<f64>,
    /// Only the first row in the order `keys` is read, and nothing but an index can put it first.
    pub first: bool,
    /// When set (and `first` is false), rank scans by startup + fraction * run (e.g. `LIMIT 1`
    /// over a constant `MIN`/`MAX` in `minmax.rs`).
    pub fraction: Option<f64>,
    /// The way to read the table is chosen already.
    pub(crate) pick: Option<crate::index::Pick>,
}

impl Wanted {
    /// Whether rows in the order `have` have the order that is wanted.
    pub fn given_by(&self, have: &[SortKeySpec]) -> bool {
        !self.keys.is_empty() && have.len() >= self.keys.len() && self.keys.iter().zip(have).all(|(w, h)| gives(h, w))
    }
}

/// Whether rows in the order `have` are in the order `want`, as far as one key goes.
pub(crate) fn gives(have: &SortKeySpec, want: &SortKeySpec) -> bool {
    // `varchar` compares as `text`.
    let text = |e: &BoundExpr| matches!(e.ty.oid, oids::TEXT | oids::VARCHAR);
    let named = strip_relabel(&want.expr);
    let same_values = text(&want.expr) && text(named) && have.orders(&named.clone().collated(want.expr.collation));
    (have.orders(&want.expr) || same_values)
        && have.descending == want.descending
        && have.nulls_first == want.nulls_first
        && have.using_op == want.using_op
}

/// Which expressions have the same value in every row of a plan, and which of them the same one in all rows (PG's
/// equivalence classes).
#[derive(Debug, Default)]
pub(crate) struct Equal {
    classes: Vec<Class>,
    /// An expression without columns has one value. In the rows of a set operation `1` stands for a column whose value is 1
    /// only in the rows of its first input, and a grouping set leaves NULL in it.
    constants: bool,
}

/// Values that are equal under one collation. Another collation may tell them apart.
#[derive(Debug)]
struct Class {
    members: Vec<BoundExpr>,
    /// A constant is among them.
    constant: bool,
    /// The input collation of the equalities (PG `ec_collation`).
    collation: Oid,
}

/// Whether an expression of the level of `plan` can have other values than it says.
fn is_mixed(plan: &LogicalPlan) -> bool {
    match &plan.node {
        LogicalNode::SetOp(_) => true,
        LogicalNode::Aggregate(a) => a.grouping_sets.is_some(),
        LogicalNode::Scan(_) | LogicalNode::Join(_) | LogicalNode::Filter(_) => false,
        LogicalNode::Window(w) => is_mixed(&w.input),
        LogicalNode::Project(p) => is_mixed(&p.input),
        LogicalNode::Sort(s) => is_mixed(&s.input),
        LogicalNode::Limit(l) => is_mixed(&l.input),
        LogicalNode::Distinct(d) => is_mixed(&d.input),
        LogicalNode::LockRows(l) => is_mixed(&l.input),
        LogicalNode::BindCtes(b) => is_mixed(&b.input),
    }
}

/// No column of the rows is part of `e`.
fn same_in_all_rows(e: &BoundExpr) -> bool {
    !e.any(&mut |n| match &n.kind {
        ExprKind::Column(c) => c.levels_up == 0,
        ExprKind::SubLink(_) | ExprKind::Aggref(_) | ExprKind::WindowFunc(_) | ExprKind::Grouping(_) | ExprKind::InputRef(_) | ExprKind::OuterRef(_) => true,
        _ => false,
    })
}

impl Class {
    /// Whether `e` is a member, with the collation that the class compares by.
    fn holds(&self, e: &BoundExpr) -> bool {
        e.collation == self.collation && self.members.contains(strip_relabel(e))
    }
}

impl Equal {
    pub fn in_rows_of(plan: &LogicalPlan) -> Equal {
        let mut quals = Vec::new();
        conditions(plan, plan.level, &mut quals);
        Equal { constants: !is_mixed(plan), ..Equal::of(&quals) }
    }

    /// What `quals` say of the rows of one table.
    pub fn of(quals: &[BoundExpr]) -> Equal {
        let mut found = Equal { constants: true, ..Equal::default() };
        for q in quals {
            found.add(q);
        }
        found
    }

    fn add(&mut self, q: &BoundExpr) {
        let ExprKind::Op(o) = &q.kind else { return };
        let [l, r] = o.args.as_slice() else { return };
        if o.op.name != "=" || o.op.op >= FIRST_NORMAL_OID || q.volatility() == Volatility::Volatile {
            return;
        }
        let mut class = Class { members: Vec::new(), constant: false, collation: o.op.collation };
        for e in [l, r] {
            if same_in_all_rows(e) {
                class.constant = true;
            } else {
                class.members.push(e.clone());
            }
        }
        // A column is the same only under a relabel that preserves ordering (e.g. varchar/text),
        // not signed/unsigned bit-reinterpreting relabels like int4 <-> oid.
        class.members.iter_mut().for_each(|e| {
            let stripped = strip_relabel(e);
            let same_domain = stripped.ty.oid == e.ty.oid
                || matches!(
                    (stripped.ty.oid, e.ty.oid),
                    (oids::TEXT, oids::VARCHAR) | (oids::VARCHAR, oids::TEXT)
                );
            if same_domain {
                *e = stripped.clone();
            }
        });
        if class.members.is_empty() {
            return;
        }
        // Classes of one collation with a member in common are one.
        let (joined, apart): (Vec<_>, Vec<_>) = std::mem::take(&mut self.classes)
            .into_iter()
            .partition(|c| c.collation == class.collation && c.members.iter().any(|m| class.members.contains(m)));
        for c in joined {
            class.members.extend(c.members);
            class.constant |= c.constant;
        }
        self.classes = apart;
        self.classes.push(class);
    }

    fn class_of(&self, e: &BoundExpr) -> Option<&Class> {
        self.classes.iter().find(|c| c.holds(e))
    }

    /// Whether `e` says nothing about the order of rows that `before` already decide.
    fn adds_nothing<'e>(&self, e: &BoundExpr, before: impl IntoIterator<Item = &'e BoundExpr>) -> bool {
        let class = self.class_of(e);
        self.constants && same_in_all_rows(e) && e.volatility() != Volatility::Volatile && !e.contains_srf()
            || class.is_some_and(|c| c.constant)
            || before.into_iter().any(|b| (b == e && b.collation == e.collation) || class.is_some_and(|c| c.holds(b)))
    }

    /// Whether rows sorted by `before` are sorted by `e` as well (PG `pathkey_is_redundant`).
    pub fn redundant(&self, e: &BoundExpr, before: &[SortKeySpec]) -> bool {
        self.adds_nothing(e, before.iter().filter(|k| k.using_op.is_none()).map(|k| &k.expr))
    }

    /// The sort keys that matter (PG `make_pathkeys_for_sortclauses`).
    pub fn needed(&self, keys: &[SortKeySpec]) -> Vec<SortKeySpec> {
        let mut out: Vec<SortKeySpec> = Vec::with_capacity(keys.len());
        for k in keys {
            // Another order of operators may tell values apart that `=` does not.
            if k.using_op.is_some() || !self.adds_nothing(&k.expr, out.iter().filter(|o| o.using_op.is_none()).map(|o| &o.expr)) {
                out.push(k.clone());
            }
        }
        out
    }

    /// How many of `keys`, which are [`Equal::needed`], rows in the order `have` are sorted by.
    pub fn presorted(&self, have: &[SortKeySpec], keys: &[SortKeySpec]) -> usize {
        let mut found = 0;
        for (i, h) in have.iter().enumerate() {
            let Some(want) = keys.get(found) else { break };
            if gives(h, want) || self.same_key(h, want) {
                found += 1;
            } else if h.using_op.is_some() || !self.adds_nothing(&h.expr, have[..i].iter().filter(|o| o.using_op.is_none()).map(|o| &o.expr)) {
                break;
            }
        }
        found
    }

    /// How many of `keys`, whatever they are, rows in the order `have` are sorted by. None if only because keys say nothing.
    pub fn leading(&self, have: &[SortKeySpec], keys: &[SortKeySpec]) -> usize {
        fn plain(keys: &[SortKeySpec]) -> impl Iterator<Item = &BoundExpr> {
            keys.iter().filter(|k| k.using_op.is_none()).map(|k| &k.expr)
        }
        let (mut found, mut used, mut next) = (0, false, 0);
        for (at, k) in keys.iter().enumerate() {
            let mut given = k.using_op.is_none() && self.adds_nothing(&k.expr, plain(&keys[..at]));
            while !given {
                let Some(h) = have.get(next) else { return if used { found } else { 0 } };
                next += 1;
                given = gives(h, k) || self.same_key(h, k);
                used |= given;
                if !given && (h.using_op.is_some() || !self.adds_nothing(&h.expr, plain(&have[..next - 1]))) {
                    return if used { found } else { 0 };
                }
            }
            found += 1;
        }
        if used { found } else { 0 }
    }

    /// The positions of those of `keys` that rows in the order `have` are sorted by first, in their sequence.
    pub fn leading_in_any_sequence(&self, have: &[SortKeySpec], keys: &[SortKeySpec]) -> Vec<usize> {
        let mut out: Vec<usize> = Vec::new();
        for h in have {
            match keys.iter().position(|k| gives(h, k) || self.same_key(h, k)) {
                Some(i) if !out.contains(&i) => out.push(i),
                Some(_) => {}
                None => break,
            }
        }
        out
    }

    /// Whether two sort keys order rows in the same way because their expressions are equal in all of them.
    fn same_key(&self, a: &SortKeySpec, b: &SortKeySpec) -> bool {
        let plain = a.using_op.is_none() && b.using_op.is_none();
        plain
            && (a.descending, a.nulls_first) == (b.descending, b.nulls_first)
            && a.expr.collation == b.expr.collation
            && self.class_of(&a.expr).is_some_and(|c| c.holds(&b.expr))
    }

    /// The part of the order `have` that the steps above can use, in terms of the keys they want (PG
    /// `truncate_useless_pathkeys`).
    pub fn useful(&self, have: &[SortKeySpec], goal: &Goal) -> Vec<SortKeySpec> {
        let keys = self.needed(&goal.order);
        let mut out = keys[..self.presorted(have, &keys)].to_vec();
        if goal.any_sequence {
            let given = crate::upper::resequenced(self, have, &keys).map(|(mut sequence, matched)| {
                sequence.truncate(matched);
                sequence
            });
            if let Some(given) = given.filter(|g| g.len() > out.len()) {
                out = given;
            }
        }
        out
    }

    /// Those of `exprs` on which rows can differ although the ones before them are equal.
    pub fn distinct<'e>(&self, exprs: &'e [BoundExpr]) -> Vec<&'e BoundExpr> {
        let mut out: Vec<&BoundExpr> = Vec::with_capacity(exprs.len());
        for e in exprs {
            if !self.adds_nothing(e, out.iter().copied()) {
                out.push(e);
            }
        }
        out
    }
}

/// The conditions that hold for every row of `plan`, as far as they are about columns of query level `level`.
fn conditions(plan: &LogicalPlan, level: u32, out: &mut Vec<BoundExpr>) {
    if plan.level != level {
        return;
    }
    let mut add = |quals: &[BoundExpr]| out.extend(quals.iter().flat_map(|q| split_conjuncts(q.clone())));
    match &plan.node {
        LogicalNode::Scan(s) => {
            let policies: Vec<BoundExpr> = s.policies.iter().map(|p| p.qual.clone()).collect();
            add(&policies);
            add(&s.quals);
        }
        LogicalNode::Filter(f) => {
            add(&f.quals);
            conditions(&f.input, level, out);
        }
        LogicalNode::Join(j) => {
            if j.join_type == JoinType::Inner {
                add(&j.quals);
            }
            if matches!(j.join_type, JoinType::Inner | JoinType::Left | JoinType::Semi | JoinType::Anti) {
                conditions(&j.left, level, out);
            }
            if matches!(j.join_type, JoinType::Inner | JoinType::Right) {
                conditions(&j.right, level, out);
            }
        }
        // A grouping set leaves NULL in columns that are the same in all rows.
        LogicalNode::Aggregate(a) if a.grouping_sets.is_none() => conditions(&a.input, level, out),
        LogicalNode::Aggregate(_) | LogicalNode::SetOp(_) => {}
        LogicalNode::Window(w) => conditions(&w.input, level, out),
        LogicalNode::Project(p) => conditions(&p.input, level, out),
        LogicalNode::Sort(s) => conditions(&s.input, level, out),
        LogicalNode::Limit(l) => conditions(&l.input, level, out),
        LogicalNode::Distinct(d) => conditions(&d.input, level, out),
        LogicalNode::LockRows(l) => conditions(&l.input, level, out),
        LogicalNode::BindCtes(b) => conditions(&b.input, level, out),
    }
}
