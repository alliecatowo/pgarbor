//! Ported from PostgreSQL's `src/backend/optimizer/prep/prepjointree.c` under the PostgreSQL License (THIRD_PARTY_NOTICES.md).
//!
//! From a logical plan to the join problem.
use std::rc::Rc;

use pgarbor_common::Result;
use pgarbor_sql::ir::{BoolExpr, BoolOp, BoundExpr, ColumnRef, ExprKind};
use pgarbor_types::TypeId;

use super::allpaths::conjuncts;
use super::equivclass::{Classes, Operators};
use super::initsplan::{above, forced_null, kind_of, Entry, Kind, Problem, Tree, Visible};
use super::relids::{NullSets, Relids, LIMIT};
use crate::context::PlannerState;
use crate::logical::{LogicalFilter, LogicalNode, LogicalPlan, ScanSource};
use crate::paths::Goal;
use crate::plan::{PlanNode, TableRef};
use crate::pushdown::{is_strict_for_rels, is_volatile};
use crate::relstats::clamp_rows;
use crate::subplan;

/// Most members of a FROM clause that are planned here.
pub(crate) const MOST: usize = 100;

/// The join problem of `lp`, its tree, and what may have made the columns NULL above it. `None` if there are too many
/// members.
pub(crate) fn problem(st: &mut PlannerState, lp: &LogicalPlan) -> Result<Option<(Problem, Tree, Visible)>> {
    let mut p = Problem {
        level: lp.level,
        entries: Vec::new(),
        nulls: NullSets::new(),
        base: Relids::EMPTY,
        outer: Relids::EMPTY,
        specials: Vec::new(),
        fixed: Relids::EMPTY,
        clauses: Vec::new(),
        domains: Vec::new(),
        classes: Classes::default(),
        ops: Operators::default(),
        computed: Vec::new(),
        join_scopes: Vec::new(),
        seen: Visible::default(),
        needed: Default::default(),
        needed_order: Vec::new(),
        security: 0,
        last_serial: 0,
        waiting: Default::default(),
        shares: None,
        view: None,
        limits: (st.ctx.options.from_collapse_limit, st.ctx.options.join_collapse_limit),
    };
    let mut ids = Vec::new();
    entries_of(lp, &mut ids);
    // The entries of merged sub-queries have no rows, but the numbers of joins are none of theirs.
    let most = ids.iter().chain(&lp.rels).copied().max().unwrap_or(0);
    if most + ids.len() as u32 + 1 >= LIMIT {
        return Ok(None);
    }
    p.entries.resize_with(most as usize + 1, || None);
    p.base = ids.iter().copied().collect();
    let mut next = most + 1;
    let (mut tree, visible) = p.convert(st, lp, &mut next, &Visible::default())?;
    let seen = std::mem::take(&mut p.seen);
    p.settle_computed(&seen)?;
    p.reduce_to_anti(&mut tree, &mut Vec::new())?;
    Ok(Some((p, tree, visible)))
}

fn entries_of(lp: &LogicalPlan, out: &mut Vec<u32>) {
    match &lp.node {
        LogicalNode::Join(j) => {
            entries_of(&j.left, out);
            entries_of(&j.right, out);
        }
        LogicalNode::Filter(f) => entries_of(&f.input, out),
        LogicalNode::Scan(s) => out.push(s.rt_index),
        LogicalNode::Project(_) => out.extend(crate::build::marked_scan(lp).map(|s| s.rt_index)),
        _ => {}
    }
}

impl Problem {
    /// `outer` is how the entries to the left of this part read, which a LATERAL item inside it may name.
    fn convert(&mut self, st: &mut PlannerState, lp: &LogicalPlan, next: &mut u32, outer: &Visible) -> Result<(Tree, Visible)> {
        let (tree, mut visible) = self.convert_node(st, lp, next, outer)?;
        self.meet_computed(st, lp, outer, &mut visible);
        self.seen.extend(visible.iter().map(|(k, v)| (*k, *v)));
        Ok((tree, visible))
    }

    fn convert_node(&mut self, st: &mut PlannerState, lp: &LogicalPlan, next: &mut u32, outer: &Visible) -> Result<(Tree, Visible)> {
        pgarbor_common::stack::check()?;
        match &lp.node {
            LogicalNode::Join(j) => {
                let (kind, reversed) = kind_of(j.join_type);
                let (left, right) = if reversed { (&j.right, &j.left) } else { (&j.left, &j.right) };
                let (left, mut visible) = self.convert(st, left, next, outer)?;
                let mut beside = outer.clone();
                beside.extend(visible.iter().map(|(k, v)| (*k, *v)));
                let (right, others) = self.convert(st, right, next, &beside)?;
                let mut both = beside;
                both.extend(others.iter().map(|(k, v)| (*k, *v)));
                let quals = subplan::process_sublinks_in(st, j.quals.clone())?;
                let quals = self.place_all(quals, &both)?;
                let mut id = 0;
                if matches!(kind, Kind::Left | Kind::Full) {
                    id = *next;
                    *next += 1;
                    self.join_scopes.push((lp.rels.iter().copied().collect::<Relids>().and(self.base), id));
                    visible.extend(others.iter().map(|(k, v)| (*k, v.with(id))));
                    if kind == Kind::Full {
                        visible.values_mut().for_each(|v| *v = v.with(id));
                    }
                } else if kind == Kind::Inner {
                    visible.extend(others);
                }
                Ok((Tree::Join { kind, left: Box::new(left), right: Box::new(right), quals, id, list: j.from_list }, visible))
            }
            LogicalNode::Filter(f) => {
                let LogicalFilter { input, quals } = f.as_ref();
                let (input, visible) = self.convert(st, input, next, outer)?;
                let quals = subplan::process_sublinks_in(st, quals.clone())?;
                let mut named = outer.clone();
                named.extend(visible.iter().map(|(k, v)| (*k, *v)));
                let quals = self.place_all(quals, &named)?;
                Ok((Tree::Where { input: Box::new(input), quals }, visible))
            }
            LogicalNode::Scan(scan) => {
                let id = scan.rt_index;
                let mut plan = lp.clone();
                let mut quals = subplan::process_sublinks_in(st, scan.quals.clone())?;
                if let LogicalNode::Scan(own) = &mut plan.node {
                    own.quals.clear();
                    for p in &mut own.policies {
                        p.qual = subplan::process_sublinks(st, p.qual.clone())?;
                        self.security = self.security.max(p.level as u32 + 1);
                    }
                    quals.retain(|q| !own.policies.iter().any(|p| p.qual == *q));
                    if let ScanSource::Table { table, .. } = &own.source {
                        let snap = st.ctx.env.snapshot();
                        // The members of an inheritance tree need not have the constraints of their parent; partitions
                        // have them.
                        let rel = snap.relation(table.oid);
                        if let Some(rel) = rel.filter(|r| r.partition_key.is_some() || !st.is_inherit_scan(lp.level, scan.rt_index)) {
                            self.classes.not_null.extend(crate::planner::not_null_columns(snap, rel).map(|attnum| (id, attnum)));
                        }
                    }
                }
                let entry = Entry {
                    plan,
                    quals: Vec::new(),
                    joins: Vec::new(),
                    nulled_by: Relids::EMPTY,
                    reads: Vec::new(),
                    reads_directly: Relids::EMPTY,
                    reads_all: Relids::EMPTY,
                    read_by: Relids::EMPTY,
                    rows: 1.0,
                    node: None,
                    others: Vec::new(),
                    partial: Vec::new(),
                    inherits: false,
                };
                if let Some(place) = self.entries.get_mut(id as usize) {
                    *place = Some(entry);
                }
                let mut tree = Tree::Entry(id);
                if !quals.is_empty() {
                    let mut named = outer.clone();
                    named.insert(id, Relids::EMPTY);
                    let quals = self.place_all(quals, &named)?;
                    tree = Tree::Where { input: Box::new(tree), quals };
                }
                Ok((tree, Visible::from([(id, Relids::EMPTY)])))
            }
            LogicalNode::Project(project) if let Some(scan) = crate::build::marked_scan(lp) => {
                let (tree, visible) = self.convert_node(st, &project.input, next, outer)?;
                if let Some(entry) = self.entry_mut(scan.rt_index) {
                    let mut plan = lp.clone();
                    if let LogicalNode::Project(p) = &mut plan.node {
                        p.input = entry.plan.clone();
                    }
                    entry.plan = plan;
                }
                Ok((tree, visible))
            }
            _ => Err(pgarbor_common::PgError::internal("a FROM clause with an unknown part")),
        }
    }

    fn place_all(&mut self, quals: Vec<BoundExpr>, visible: &Visible) -> Result<Vec<BoundExpr>> {
        quals.into_iter().map(|q| self.place(q, visible)).collect()
    }

    /// A left join of which only the rows without a partner pass the conditions above is an antijoin (the last part of PG
    /// `reduce_outer_joins`). `null` holds the columns that are NULL in all rows that pass.
    fn reduce_to_anti(&self, tree: &mut Tree, null: &mut Vec<(u32, i16)>) -> Result<()> {
        let nulls_in = |quals: &[BoundExpr], null: &mut Vec<(u32, i16)>| {
            for q in quals {
                if let (Some(rt), Some(c)) = (forced_null(q), null_column(q)) {
                    null.push((NullSets::entry(rt), c.attnum));
                }
            }
        };
        match tree {
            Tree::Entry(_) => Ok(()),
            Tree::Where { input, quals } => {
                nulls_in(quals, null);
                self.reduce_to_anti(input, null)
            }
            Tree::Join { kind, left, right, quals, .. } => {
                if *kind == Kind::Left && !null.is_empty() {
                    let inside = members(right);
                    for (entry, attnum) in null.iter().filter(|(e, _)| inside.has(*e)) {
                        if self.never_null_in(quals, *entry, *attnum)? {
                            *kind = Kind::Anti;
                            break;
                        }
                    }
                }
                match kind {
                    Kind::Inner | Kind::Semi => {
                        nulls_in(quals, null);
                        self.reduce_to_anti(left, &mut null.clone())?;
                        self.reduce_to_anti(right, null)
                    }
                    Kind::Left | Kind::Anti => {
                        self.reduce_to_anti(left, null)?;
                        let mut own = Vec::new();
                        nulls_in(quals, &mut own);
                        self.reduce_to_anti(right, &mut own)
                    }
                    Kind::Full => {
                        self.reduce_to_anti(left, &mut Vec::new())?;
                        self.reduce_to_anti(right, &mut Vec::new())
                    }
                }
            }
        }
    }

    /// Whether one of `quals` fails when the column is NULL, whatever the others are.
    fn never_null_in(&self, quals: &[BoundExpr], entry: u32, attnum: i16) -> Result<bool> {
        const ONLY: u32 = u32::MAX;
        for q in quals {
            let q = q.clone().transform(&mut |mut e: BoundExpr| {
                if let ExprKind::Column(c) = &mut e.kind {
                    if c.levels_up == 0 && NullSets::entry(c.rt_index) == entry && c.attnum == attnum {
                        c.rt_index = ONLY;
                    }
                }
                Ok(e)
            })?;
            if is_strict_for_rels(&q, &[ONLY])? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Bytes of a joined row, of the columns that are read above.
    pub fn width(&self, st: &PlannerState, relids: Relids) -> f64 {
        let read = self.needed_order.iter().filter(|(e, a)| {
            let at = self.needed.get(&(*e, *a)).copied().unwrap_or_default();
            relids.has(*e) && !at.minus(relids).is_empty()
        });
        let columns: f64 = read.map(|(e, a)| self.entry(*e).map_or(0.0, |entry| entry.column_width(*a))).sum();
        columns + self.computed_width(st, relids)
    }

    /// The columns of `relids` that are read above, the first one named first.
    pub fn columns_of(&self, relids: Relids) -> impl Iterator<Item = (u32, i16)> + '_ {
        self.needed_order.iter().copied().filter(move |(e, _)| relids.has(*e))
    }

    /// Whether the rows of the members have a volatile column.
    pub fn returns_volatile(&self, relids: Relids) -> bool {
        relids.iter().filter_map(|id| self.entry(id)).any(|e| e.node.as_ref().is_some_and(crate::join::reads_volatile))
    }

    /// The conditions go to the scans, and what is not a table is planned.
    /// Conditions on entry `id` alone that follow from an `OR` condition joining it with others, when every arm of the
    /// `OR` has some (PG `extract_restriction_or_clauses`). With each, the condition it came from.
    fn restrictions_from_ors(&self, st: &PlannerState, id: u32) -> Result<Vec<(usize, BoundExpr)>> {
        let own = Relids::one(id);
        let Some(entry) = self.entry(id) else { return Ok(Vec::new()) };
        let mut out = Vec::new();
        for c in &entry.joins {
            let clause = &self.clauses[*c];
            if clause.outer.has(id) || clause.has_clone || clause.is_clone || clause.relids.meets(entry.nulled_by) {
                continue;
            }
            let ExprKind::Bool(or) = &clause.expr.kind else { continue };
            if or.op != BoolOp::Or {
                continue;
            }
            let mut arms = Vec::with_capacity(or.args.len());
            for arm in &or.args {
                let mut parts = Vec::new();
                for part in conjuncts(arm) {
                    let plain = self.plain(part)?;
                    let mut read = Vec::new();
                    plain.collect_columns(0, &mut read);
                    let only_own = !read.is_empty() && read.iter().all(|r| own.has(r.rt_index));
                    if only_own && !is_volatile(&plain) && !plain.any(&mut |e| matches!(e.kind, ExprKind::SubLink(_) | ExprKind::SubPlan(_))) {
                        parts.push(plain);
                    }
                }
                match parts.len() {
                    0 => break,
                    1 => arms.extend(parts),
                    _ => arms.push(bool_of(BoolOp::And, parts)),
                }
            }
            if arms.len() < or.args.len() {
                continue;
            }
            let restriction = bool_of(BoolOp::Or, arms);
            // One that keeps nearly every row is not worth its evaluation.
            if self.share_of_entry(st, id, std::slice::from_ref(&restriction))? <= 0.9 {
                out.push((*c, restriction));
            }
        }
        Ok(out)
    }

    pub fn settle_entries(&mut self, st: &mut PlannerState) -> Result<()> {
        for id in self.base.iter() {
            let Some(entry) = self.entry(id) else { continue };
            let mut quals = Vec::with_capacity(entry.quals.len());
            for c in &entry.quals {
                let q = self.spread(&self.clauses[*c].expr, &|_| false)?;
                if is_volatile(&q) || !quals.contains(&q) {
                    quals.push(q);
                }
            }
            let derived = self.restrictions_from_ors(st, id)?;
            let Some(entry) = self.entry(id) else { continue };
            let mut plan = entry.plan.clone();
            // Its values are computed over the paths made here.
            plan.rels.retain(|rt| *rt == id);
            let (mut table, mut inherits) = (false, false);
            if let LogicalNode::Scan(scan) = &mut plan.node {
                table = match &scan.source {
                    ScanSource::Table { is_virtual: false, .. } => true,
                    // A catalog with indexes is searched as a table is, by the values of outer rows too.
                    ScanSource::Table { table, .. } => crate::system_index::scans_by_index(scan, table),
                    _ => false,
                };
                if table {
                    scan.quals = quals.clone();
                    for (clause, restriction) in derived {
                        if !scan.quals.contains(&restriction) {
                            // The join condition now filters less than it would alone (PG `consider_new_or_clause`).
                            let whole = self.share(st, &[clause], None)?;
                            let part = self.share_of_entry(st, id, std::slice::from_ref(&restriction))?;
                            if part > 0.0 {
                                self.clauses[clause].selectivity = Some((whole / part).min(1.0));
                            }
                            scan.quals.push(restriction);
                        }
                    }
                    // Those of a table with members are looked at with the members.
                    inherits = matches!(scan.source, ScanSource::Table { is_virtual: false, .. }) && st.is_inherit_scan(plan.level, id);
                    if !inherits {
                        let (policies, all) = crate::planner::scan_conditions(st, plan.level, scan)?;
                        (scan.policies, scan.quals) = (policies, all);
                    }
                }
            }
            let rows;
            let mut node = None;
            let mut others = Vec::new();
            let mut partial = Vec::new();
            if inherits {
                rows = 1.0;
            } else if table {
                rows = match &plan.node {
                    LogicalNode::Scan(scan) => match scan.source {
                        ScanSource::Table { ref table, is_virtual: true } => {
                            crate::system_index::estimate(st, table.oid).map_or(1.0, |rel| rel.rows(&scan.quals))
                        }
                        _ => crate::cost::estimate_scan_rows(st, scan)?,
                    },
                    _ => 1.0,
                };
            } else {
                // The members of an inheritance tree test what a value read from other rows is compared with, too.
                let members = matches!(plan.node, LogicalNode::Scan(_)) && st.is_inherit_scan(plan.level, id);
                let (of_others, quals): (Vec<_>, Vec<_>) = quals.into_iter().partition(|q| members && crate::pushdown::expr_relids(q).iter().any(|r| *r != id));
                plan = crate::pushdown::push_down_quals(st, plan, quals)?;
                match &mut plan.node {
                    LogicalNode::Scan(scan) => scan.quals.extend(of_others),
                    _ => plan = crate::pushdown::push_down_quals(st, plan, of_others)?,
                }
                let goal = Goal { every_order: true, ..Goal::default() };
                let rel = crate::planner::at_level(st, plan.level, |st| crate::upper::paths(st, &plan, goal))?;
                let best = Rc::clone(rel.cheapest()?);
                let planned = best.build(st)?;
                rows = planned.est.rows;
                node = Some(planned);
                partial = rel.partial.clone();
                others = rel.paths.into_iter().filter(|p| !Rc::ptr_eq(p, &best) && !p.order.is_empty()).collect();
            }
            let mut reads = Vec::new();
            if let Some(node) = &node {
                outer_columns(st, node, self.level, &|rt| rt != id && (self.base.has(rt) || self.computed.iter().any(|c| c.entry == rt)), &mut reads);
            }
            if let Some(entry) = self.entry_mut(id) {
                (entry.plan, entry.rows, entry.node, entry.reads) = (plan, clamp_rows(rows), node, reads);
                (entry.others, entry.partial, entry.inherits) = (others, partial, inherits);
            }
        }
        for id in self.base.iter() {
            for read in self.entry(id).map(|e| e.reads.clone()).unwrap_or_default() {
                self.note_needed(&read, Relids::one(id));
            }
        }
        self.note_sources();
        self.note_lateral();
        Ok(())
    }

    /// The columns of the target list and what else is above the joins.
    pub fn note_above(&mut self, lp: &LogicalPlan) {
        let mut node = lp;
        while let LogicalNode::Filter(f) = &node.node {
            node = &f.input;
        }
        let listed = match &node.node {
            LogicalNode::Join(j) => j.above.clone(),
            _ => None,
        };
        let columns = listed.unwrap_or_else(|| {
            let of = |e: &Entry| e.scan().map(|s| (s.rt_index, s.reads.as_ref().map(|r| r.columns.clone())));
            let all = self.entries.iter().flatten().filter_map(of);
            let named = self.computed.iter().map(|c| (c.entry, c.attnum));
            all.flat_map(|(id, columns)| columns.unwrap_or_default().into_iter().map(move |a| (id, a))).chain(named).collect()
        });
        for (id, attnum) in columns {
            if self.base.has(id) || self.computed(id, attnum).is_some() {
                self.note_needed(&BoundExpr::column(0, id, attnum, TypeId::of(0)), above());
            }
        }
    }
}

fn null_column(e: &BoundExpr) -> Option<ColumnRef> {
    let mut columns = Vec::new();
    e.collect_columns(0, &mut columns);
    columns.first().copied()
}

fn members(tree: &Tree) -> Relids {
    match tree {
        Tree::Entry(id) => Relids::one(*id),
        Tree::Where { input, .. } => members(input),
        Tree::Join { left, right, .. } => members(left).or(members(right)),
    }
}

/// The columns of `of` at query level `owner` that the nodes of the plan of another range entry read.
fn outer_columns(st: &PlannerState, node: &PlanNode, owner: u32, of: &dyn Fn(u32) -> bool, out: &mut Vec<BoundExpr>) {
    let mut exprs = Vec::new();
    crate::setrefs::collect_exprs(&node.kind, &mut exprs);
    for e in exprs {
        e.any(&mut |x| {
            if let ExprKind::Column(c) = &x.kind {
                if st.level_above(node.level, c.levels_up) == Some(owner) && c.rt_index < LIMIT && of(c.rt_index) {
                    let column = BoundExpr { kind: ExprKind::Column(ColumnRef { levels_up: 0, ..*c }), ..x.clone() };
                    if !out.contains(&column) {
                        out.push(column);
                    }
                }
            }
            false
        });
    }
    for child in node.children() {
        outer_columns(st, child, owner, of, out);
    }
}

impl Entry {
    fn column_width(&self, attnum: i16) -> f64 {
        let Ok(slot) = usize::try_from(i32::from(attnum) - 1) else { return 8.0 };
        let Some(column) = self.plan.out.get(slot) else { return 8.0 };
        f64::from(crate::cost::output_width(std::slice::from_ref(column)))
    }

    pub fn table(&self) -> Option<&TableRef> {
        match self.scan().map(|s| &s.source) {
            Some(ScanSource::Table { table, .. }) if self.node.is_none() => Some(table),
            _ => None,
        }
    }
}

fn bool_of(op: BoolOp, args: Vec<BoundExpr>) -> BoundExpr {
    BoundExpr::new(ExprKind::Bool(Box::new(BoolExpr { op, args })), TypeId::BOOL)
}
