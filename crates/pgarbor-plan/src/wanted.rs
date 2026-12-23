//! What becomes of the rows of a table scan, and which way to read the table is the best one for it (PG `add_path`,
//! `create_ordered_paths`, `create_grouping_paths`, `create_limit_path`, `get_cheapest_fractional_path`).
use std::cmp::Ordering;

use pgarbor_common::{Oid, FIRST_NORMAL_OID};
use pgarbor_sql::ir::{BoundExpr, ExprKind};
use pgarbor_sql::predicate::strip_relabel;
use pgarbor_types::catalog_data::Volatility;
use pgarbor_types::{oids, Datum};

use crate::logical::{LogicalNode, LogicalPlan};
use crate::plan::{JoinType, SortKeySpec};
use crate::relstats::clamp_rows;
use crate::scan_cost::{Cost, SortSize, FUZZ};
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
    /// PostgreSQL's `tuple_fraction`: a share of what `LIMIT` leaves when below 1, a number of rows from 1 on, 0 for all.
    pub fraction: f64,
}

impl Share {
    pub fn of_limit(count: Option<&BoundExpr>, offset: Option<&BoundExpr>, params: Option<&[Datum]>, fraction: f64) -> Share {
        let offset = RowCount::of(offset, params, 0.0).filter(|o| *o != RowCount::Known(0.0));
        Share { limit: RowCount::of(count, params, 1.0), offset, fraction }
    }

    /// A way that is quick with the first rows may win.
    pub fn wants_first_rows(&self) -> bool {
        self.limit.is_some() || self.fraction > 0.0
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

/// What the nodes above a scan want of its rows.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Wanted {
    /// The order they are put in if the scan does not give it.
    pub keys: Vec<SortKeySpec>,
    pub then: Then,
    /// The scan is a look-up that is repeated so often, with the values of an outer row in its conditions.
    pub loops: Option<f64>,
    /// The way to read the table is chosen already.
    pub(crate) pick: Option<crate::index::Pick>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Then {
    /// They are read in the order of the keys.
    Read(Share),
    /// They are grouped on the keys, in any order of these.
    Group(Grouping),
    /// Only the first one is read, and nothing but an index can put it first.
    First,
}

impl Default for Then {
    fn default() -> Then {
        Then::Read(Share::default())
    }
}

/// Grouping, or removing duplicates, on the keys of a [`Wanted`].
#[derive(Clone, Debug, PartialEq)]
pub struct Grouping {
    /// Columns the keys are made of.
    pub attnums: Vec<i16>,
    /// Operators the aggregates evaluate per row.
    pub transitions: f64,
    /// There are aggregates. A mere list of the groups costs nothing more per group when sorted.
    pub aggregates: bool,
    /// Hashing is possible, and not switched off.
    pub hashes: bool,
    pub hash_disabled: bool,
    /// The order the groups are put in, and how many are read.
    pub order: Vec<SortKeySpec>,
    pub share: Share,
}

impl Wanted {
    /// Rows are wanted in no order, `share` of them.
    pub fn some(share: Share) -> Wanted {
        Wanted { keys: Vec::new(), then: Then::Read(share), loops: None, pick: None }
    }

    pub fn share(&self) -> Share {
        match &self.then {
            Then::Read(share) => *share,
            Then::Group(g) => g.share,
            Then::First => Share { limit: Some(RowCount::Known(1.0)), offset: None, fraction: 0.0 },
        }
    }

    /// Whether rows in the order `have` need no sort.
    pub fn given_by(&self, have: &[SortKeySpec]) -> bool {
        if self.keys.is_empty() || have.len() < self.keys.len() {
            return false;
        }
        match self.then {
            Then::Group(_) => {
                let first = &have[..self.keys.len()];
                self.keys.iter().all(|w| first.iter().any(|h| gives(h, w)))
            }
            _ => self.keys.iter().zip(have).all(|(w, h)| gives(h, w)),
        }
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

/// One way to get rows.
#[derive(Clone, Debug)]
pub(crate) struct Way<W> {
    /// Nodes in it that are switched off.
    pub disabled: u32,
    pub cost: Cost,
    /// The order its rows have; empty when it is of no use.
    pub order: Vec<SortKeySpec>,
    pub way: W,
}

#[derive(Clone, Copy, PartialEq)]
enum Verdict {
    First,
    Second,
    Equal,
    Different,
}

/// `compare_path_costs_fuzzily`.
fn compare<A, B>(a: &Way<A>, b: &Way<B>, by: f64, first_rows: bool) -> Verdict {
    match a.disabled.cmp(&b.disabled) {
        Ordering::Less => return Verdict::First,
        Ordering::Greater => return Verdict::Second,
        Ordering::Equal => {}
    }
    let (a, b) = (a.cost, b.cost);
    let clearly_more = |x: f64, y: f64| x > y * by;
    if clearly_more(a.total, b.total) {
        let sooner = first_rows && clearly_more(b.startup, a.startup);
        return if sooner { Verdict::Different } else { Verdict::Second };
    }
    if clearly_more(b.total, a.total) {
        let sooner = first_rows && clearly_more(a.startup, b.startup);
        return if sooner { Verdict::Different } else { Verdict::First };
    }
    if clearly_more(a.startup, b.startup) {
        return Verdict::Second;
    }
    if clearly_more(b.startup, a.startup) { Verdict::First } else { Verdict::Equal }
}

/// The ways worth keeping, the cheapest first (PG `pathlist`).
#[derive(Debug)]
pub(crate) struct Ways<W> {
    list: Vec<Way<W>>,
    /// A dearer way is kept if it is quicker with its first row.
    first_rows: bool,
}

impl<W> Ways<W> {
    pub fn new(first_rows: bool) -> Ways<W> {
        Ways { list: Vec::new(), first_rows }
    }

    /// `add_path`.
    pub fn add(&mut self, new: Way<W>) {
        const EXACT: f64 = 1.000_000_000_1;
        let (mut at, mut i) = (0, 0);
        while let Some(old) = self.list.get(i) {
            // Longer is better when one order starts with the other.
            let shorter = new.order.len().min(old.order.len());
            let comparable = new.order[..shorter] == old.order[..shorter];
            let order = new.order.len().cmp(&old.order.len());
            let (mut drop_old, mut drop_new) = (false, false);
            if comparable {
                match compare(&new, old, FUZZ, self.first_rows) {
                    Verdict::Equal => match order {
                        Ordering::Greater => drop_old = true,
                        Ordering::Less => drop_new = true,
                        Ordering::Equal => {
                            drop_old = compare(&new, old, EXACT, self.first_rows) == Verdict::First;
                            drop_new = !drop_old;
                        }
                    },
                    Verdict::First => drop_old = order != Ordering::Less,
                    Verdict::Second => drop_new = order != Ordering::Greater,
                    Verdict::Different => {}
                }
            }
            if drop_new {
                return;
            }
            if drop_old {
                self.list.remove(i);
                continue;
            }
            if (new.disabled, new.cost.total) >= (old.disabled, old.cost.total) {
                at = i + 1;
            }
            i += 1;
        }
        self.list.insert(at, new);
    }

    /// Position of the way with the least total cost (PG `cheapest_total_path`).
    fn cheapest(&self) -> Option<usize> {
        let key = |w: &Way<W>| (w.disabled, w.cost.total, w.cost.startup, w.order.len());
        (0..self.list.len()).min_by(|&a, &b| {
            let (a, b) = (key(&self.list[a]), key(&self.list[b]));
            a.0.cmp(&b.0).then(a.1.total_cmp(&b.1)).then(a.2.total_cmp(&b.2)).then(b.3.cmp(&a.3))
        })
    }

    /// The best way to read the share `fraction` of `rows` rows (`get_cheapest_fractional_path`), of those that `usable`
    /// allows.
    fn cheapest_share(&self, fraction: f64, rows: f64, usable: impl Fn(&Way<W>) -> bool) -> Option<usize> {
        let fraction = if fraction >= 1.0 && rows > 0.0 { fraction / rows } else { fraction };
        let cost = |i: usize| {
            let Way { disabled, cost, .. } = &self.list[i];
            let part = if fraction <= 0.0 || fraction >= 1.0 { cost.total } else { cost.startup + fraction * (cost.total - cost.startup) };
            (*disabled, part)
        };
        let mut best = self.cheapest().filter(|&i| usable(&self.list[i]));
        for i in (0..self.list.len()).filter(|&i| usable(&self.list[i])) {
            if best.is_none_or(|b| cost(i) < cost(b)) {
                best = Some(i);
            }
        }
        best
    }

    /// The best of the ways to read a table for what is `wanted` of the `size.rows` rows it gives, which form `groups`
    /// groups on the keys. `sort_disabled` as `enable_sort` says.
    pub fn best(mut self, wanted: &Wanted, size: SortSize, groups: f64, sort_disabled: bool) -> Option<W> {
        let picked = match &wanted.then {
            Then::First => self.cheapest_share(1.0, size.rows, |w| wanted.given_by(&w.order)),
            Then::Read(share) => self.read(wanted, *share, size, sort_disabled),
            Then::Group(g) => {
                let grouped = self.grouped(wanted, g, size, groups, sort_disabled);
                let above = Wanted { keys: g.order.clone(), then: Then::Read(g.share), loops: None, pick: None };
                let of_groups = SortSize { rows: groups, ..size };
                grouped.read(&above, g.share, of_groups, sort_disabled).and_then(|i| grouped.list.get(i)).map(|w| w.way)
            }
        };
        picked.filter(|&i| i < self.list.len()).map(|i| self.list.swap_remove(i).way)
    }

    /// Position of the best way to read `share` of the rows in the wanted order.
    fn read(&self, wanted: &Wanted, share: Share, size: SortSize, sort_disabled: bool) -> Option<usize> {
        let sorted = self.sorted(wanted, size.keeping(share.kept()), sort_disabled);
        let limited = sorted.limited(&share, size.rows);
        let (_, left) = share.limited(Cost::default(), size.rows);
        let best = limited.cheapest_share(share.fraction, left, |_| true)?;
        Some(sorted.list.get(limited.list.get(best)?.way)?.way)
    }

    /// `create_ordered_paths`: the ways that have the wanted order, and the cheapest one with a sort. Each names its
    /// position here.
    fn sorted(&self, wanted: &Wanted, size: SortSize, sort_disabled: bool) -> Ways<usize> {
        let mut out = Ways::new(self.first_rows);
        let cheapest = self.cheapest();
        for (i, w) in self.list.iter().enumerate() {
            let have = Way { disabled: w.disabled, cost: w.cost, order: wanted.keys.clone(), way: i };
            if wanted.keys.is_empty() || wanted.given_by(&w.order) {
                out.add(have);
            } else if Some(i) == cheapest {
                out.add(Way { disabled: w.disabled + u32::from(sort_disabled), cost: w.cost.sorted(size), ..have });
            }
        }
        out
    }

    /// `create_limit_path` on each.
    fn limited(&self, share: &Share, rows: f64) -> Ways<usize> {
        let mut out = Ways::new(self.first_rows);
        for (i, w) in self.list.iter().enumerate() {
            out.add(Way { disabled: w.disabled, cost: share.limited(w.cost, rows).0, order: w.order.clone(), way: i });
        }
        out
    }

    /// `add_paths_to_grouping_rel`: sorted groups from each way that has the order or from the cheapest one with a sort,
    /// hashed groups from the cheapest.
    fn grouped(&self, wanted: &Wanted, g: &Grouping, size: SortSize, groups: f64, sort_disabled: bool) -> Ways<usize> {
        let mut out = Ways::new(self.first_rows);
        let cheapest = self.cheapest();
        for (i, w) in self.list.iter().enumerate() {
            let has_order = wanted.given_by(&w.order);
            if !has_order && Some(i) != cheapest {
                continue;
            }
            let (input, off, order) = if has_order {
                (w.cost, 0, w.order.clone())
            } else {
                (w.cost.sorted(size), u32::from(sort_disabled), wanted.keys.clone())
            };
            let cost = input.grouped(size.rows, groups, wanted.keys.len(), g.transitions, g.aggregates);
            out.add(Way { disabled: w.disabled + off, cost, order, way: i });
        }
        if let Some(i) = cheapest.filter(|_| g.hashes) {
            let w = &self.list[i];
            let cost = w.cost.hashed(size.rows, groups, wanted.keys.len(), g.transitions);
            out.add(Way { disabled: w.disabled + u32::from(g.hash_disabled), cost, order: Vec::new(), way: i });
        }
        out
    }
}

/// Which expressions have the same value in every row of a plan, and which of them the same one in all rows (PG's
/// equivalence classes).
#[derive(Debug, Default)]
pub(crate) struct Equal {
    classes: Vec<Class>,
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

impl Class {
    /// Whether `e` is a member, with the collation that the class compares by.
    fn holds(&self, e: &BoundExpr) -> bool {
        e.collation == self.collation && self.members.contains(e)
    }
}

impl Equal {
    pub fn in_rows_of(plan: &LogicalPlan) -> Equal {
        let mut quals = Vec::new();
        conditions(plan, plan.level, &mut quals);
        Equal::by(&quals)
    }

    pub fn by(quals: &[BoundExpr]) -> Equal {
        let mut found = Equal::default();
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
        let same_in_all_rows = |e: &BoundExpr| {
            !e.any(&mut |n| match &n.kind {
                ExprKind::Column(c) => c.levels_up == 0,
                ExprKind::Const(_) | ExprKind::Param(_) => false,
                ExprKind::SubLink(_) | ExprKind::Aggref(_) | ExprKind::WindowFunc(_) | ExprKind::InputRef(_) | ExprKind::OuterRef(_) => true,
                _ => false,
            })
        };
        let mut class = Class { members: Vec::new(), constant: false, collation: o.op.collation };
        for e in [l, r] {
            if same_in_all_rows(e) {
                class.constant = true;
            } else {
                class.members.push(e.clone());
            }
        }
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
        class.is_some_and(|c| c.constant)
            || before.into_iter().any(|b| (b == e && b.collation == e.collation) || class.is_some_and(|c| c.holds(b)))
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
