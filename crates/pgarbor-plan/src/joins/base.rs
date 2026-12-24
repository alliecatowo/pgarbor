//! From a logical plan to the join problem, and the ways to read each range entry (PG `allpaths.c`, `indxpath.c`).
use std::rc::Rc;

use pgarbor_catalog::model::IndexMethod;
use pgarbor_common::Result;
use pgarbor_sql::ir::{BoolExpr, BoolOp, BoundExpr, ColumnRef, ExprKind};
use pgarbor_sql::predicate::strip_relabel;
use pgarbor_types::TypeId;

use super::classes::{Classes, Operators};
use super::paths::{Key, Path, Rel, Scanned, What};
use super::problem::{above, forced_null, is_column, kind_of, Entry, Kind, Problem, Tree, Visible};
use super::relids::{NullSets, Relids, LIMIT};
use super::search::Search;
use crate::context::PlannerState;
use crate::index::{self, Choice, Pick};
use crate::join::MARK_LEVEL;
use crate::join_cost::{keeps_rows, Input};
use crate::logical::{LogicalFilter, LogicalNode, LogicalPlan, ScanSource};
use crate::paths::Goal;
use crate::planner::CTID_ATTNUM;
use crate::plan::{NodeKind, PlanNode, ScanDirection, SortKeySpec, TableRef};
use crate::pushdown::{is_strict_for_rels, is_volatile};
use crate::relstats::{clamp_rows, RelEstimate};
use crate::subplan;
use crate::wanted::Wanted;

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
            let mut table = false;
            if let LogicalNode::Scan(scan) = &mut plan.node {
                table = match &scan.source {
                    ScanSource::Table { is_virtual: false, .. } => !st.is_inherit_scan(plan.level, id),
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
                    let (policies, all) = crate::planner::scan_conditions(st, plan.level, scan)?;
                    (scan.policies, scan.quals) = (policies, all);
                }
            }
            let rows;
            let mut node = None;
            let mut others = Vec::new();
            if table {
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
                others = rel.paths.into_iter().filter(|p| !Rc::ptr_eq(p, &best) && !p.order.is_empty()).collect();
            }
            let mut reads = Vec::new();
            if let Some(node) = &node {
                outer_columns(st, node, self.level, &|rt| rt != id && (self.base.has(rt) || self.computed.iter().any(|c| c.entry == rt)), &mut reads);
            }
            if let Some(entry) = self.entry_mut(id) {
                (entry.plan, entry.rows, entry.node, entry.reads) = (plan, clamp_rows(rows), node, reads);
                entry.others = others;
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
/// The scan of the plan of a range entry, below what is put on it.
fn scan_within(plan: &mut LogicalPlan) -> Option<&mut crate::logical::LogicalScan> {
    match &mut plan.node {
        LogicalNode::Scan(scan) => Some(scan),
        LogicalNode::Filter(f) => scan_within(&mut f.input),
        LogicalNode::Project(p) => scan_within(&mut p.input),
        _ => None,
    }
}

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

    fn table(&self) -> Option<&TableRef> {
        match self.scan().map(|s| &s.source) {
            Some(ScanSource::Table { table, .. }) if self.node.is_none() => Some(table),
            _ => None,
        }
    }
}

impl Search {
    /// The ways to read each range entry.
    pub fn read_entries(&mut self, st: &mut PlannerState) -> Result<()> {
        for id in self.p.base.iter() {
            let relids = Relids::one(id);
            let Some(entry) = self.p.entry(id) else { continue };
            let mut width = self.p.width(st, relids);
            if let Some(rel) = entry.table().map(|t| RelEstimate::of(st, t.oid)).transpose()?.flatten() {
                let read: Vec<i16> = self.p.columns_of(relids).filter(|c| !self.p.needed.get(c).copied().unwrap_or_default().minus(relids).is_empty()).map(|c| c.1).collect();
                width = rel.width(Some(&read)) + self.p.computed_width(st, relids);
            }
            let mut rel = Rel::new(relids, entry.rows, width);
            rel.computes = self.p.computed_cost(st, relids, &[]);
            rel.joins = entry.joins.clone();
            rel.reads = entry.reads_all;
            rel.reads_directly = entry.reads_directly;
            rel.class_joins = self.p.classes_leave(relids);
            rel.first_rows = self.first_rows;
            rel.first_rows_by_needs = self.p.specials.iter().any(|s| matches!(s.kind, Kind::Semi | Kind::Anti) && s.right == relids);
            self.rels.push(rel);
            let at = self.rels.len() - 1;
            self.at.insert(relids, at);
            if self.p.entry(id).is_some_and(|e| e.table().is_some()) {
                self.table_paths(st, id, at)?;
            } else {
                self.plan_paths(st, id, at)?;
                self.other_paths(st, id, at)?;
            }
            self.rels[at].settle();
        }
        Ok(())
    }

    /// A range entry that is not a table is read in one way, for each set of outer rows it depends on.
    fn plan_paths(&mut self, st: &mut PlannerState, id: u32, at: usize) -> Result<()> {
        let relids = Relids::one(id);
        let needs = self.p.entry(id).map(|e| e.reads_all).unwrap_or_default();
        let node = if needs.is_empty() {
            self.p.entry(id).and_then(|e| e.node.clone())
        } else {
            let (plan, checks) = self.with_checks(st, id, needs)?;
            if checks.is_empty() { self.p.entry(id).and_then(|e| e.node.clone()) } else { Some(crate::planner::plan_logical(st, &plan)?) }
        };
        let Some(node) = node else { return Ok(()) };
        let checks = if needs.is_empty() { Vec::new() } else { self.checks(st, id, needs) };
        if returns_nothing(&node) {
            self.nothing(at, node);
            return Ok(());
        }
        let keys = self.p.known_keys(st, &node.ordering)?;
        let rel = &self.rels[at];
        let keys = self.useful(rel, &keys);
        let Input { cost, again, .. } = Input::of(&node);
        let path = Path {
            relids,
            rows: node.est.rows.max(1.0).min(rel.rows),
            cost,
            again,
            disabled: crate::join::disabled(st, &node),
            width: rel.width,
            keys,
            needs,
            checks,
            searches: false,
            keeps_rows: keeps_rows(&node),
            goes_back: crate::join::goes_back(&node),
            what: What::Plan(Box::new(node)),
        };
        self.rels[at].add(path);
        Ok(())
    }

    /// The ways to read a sub-select, or the tables of a tree, in an order that is of use, and for given outer rows.
    fn other_paths(&mut self, st: &mut PlannerState, id: u32, at: usize) -> Result<()> {
        let Some(entry) = self.p.entry(id) else { return Ok(()) };
        if !entry.reads_all.is_empty() || matches!(self.rels[at].paths.as_slice(), [only] if matches!(only.what, What::Nothing)) {
            return Ok(());
        }
        let plan = entry.plan.clone();
        for path in entry.others.clone() {
            self.offer_upper(st, at, path)?;
        }
        if !crate::append::is_append_rel(st, &plan) {
            return Ok(());
        }
        for order in self.orders_of(st, id, at) {
            let goal = Goal { order, fraction: if self.first_rows { 1.0 } else { 0.0 }, ..Goal::default() };
            for path in crate::upper::paths(st, &plan, goal)?.paths {
                if !path.order.is_empty() {
                    self.offer_upper(st, at, path)?;
                }
            }
        }
        let banned = self.p.entry(id).map(|e| e.read_by).unwrap_or_default();
        let any = |_: &BoundExpr, _: pgarbor_common::Oid, _: &super::classes::Class| true;
        let equal = self.p.column_equalities(st, id, banned, &any);
        for needs in self.outer_sets(id, &equal) {
            let (plan, checks) = self.with_checks(st, id, needs)?;
            let goal = Goal { loops: Some(self.repeated(st, id, needs)?), ..Goal::default() };
            let best = Rc::clone(crate::upper::paths(st, &plan, goal)?.cheapest()?);
            let node = best.build(st)?;
            if !crate::join::searches_by_outer(&node) {
                continue;
            }
            let rel = &self.rels[at];
            let path = Path {
                relids: rel.relids,
                rows: best.rows.max(1.0).min(rel.rows),
                cost: best.cost,
                again: best.cost,
                disabled: best.disabled,
                width: rel.width,
                keys: Vec::new(),
                needs,
                checks,
                searches: false,
                keeps_rows: false,
                goes_back: false,
                what: What::Plan(Box::new(node)),
            };
            self.rels[at].add(path);
        }
        Ok(())
    }

    fn offer_upper(&mut self, st: &PlannerState, at: usize, upper: Rc<crate::paths::Path>) -> Result<()> {
        let keys = self.p.known_keys(st, &upper.order)?;
        let rel = &self.rels[at];
        let keys = self.useful(rel, &keys);
        if keys.is_empty() {
            return Ok(());
        }
        let path = Path {
            relids: rel.relids,
            rows: rel.rows,
            cost: upper.cost,
            again: upper.cost,
            disabled: upper.disabled,
            width: rel.width,
            keys,
            needs: Relids::EMPTY,
            checks: Vec::new(),
            searches: false,
            keeps_rows: false,
            goes_back: false,
            what: What::Upper(upper),
        };
        self.rels[at].add(path);
        Ok(())
    }

    /// The orders of entry `id` that something above it could use: that of the result, and those of join keys.
    fn orders_of(&mut self, st: &PlannerState, id: u32, at: usize) -> Vec<Vec<SortKeySpec>> {
        let own = Relids::one(id);
        let mut out: Vec<Vec<SortKeySpec>> = Vec::new();
        let wanted: Vec<Key> = self.keys.clone();
        let whole: Vec<SortKeySpec> = wanted.iter().map_while(|k| self.p.sort_key(st, k, own).ok()).collect();
        if !whole.is_empty() {
            out.push(whole);
        }
        let mut keys: Vec<Key> = Vec::new();
        for (class, c) in self.p.classes.each() {
            if c.members.iter().any(|m| m.relids == own) {
                keys.push(Key { class, family: c.families.first().copied().unwrap_or_default(), descending: false, nulls_first: false });
            }
        }
        for key in keys {
            if self.useful(&self.rels[at], std::slice::from_ref(&key)).is_empty() {
                continue;
            }
            if let Ok(spec) = self.p.sort_key(st, &key, own) {
                if !out.iter().any(|o| o[0] == spec) {
                    out.push(vec![spec]);
                }
            }
        }
        out
    }

    fn nothing(&mut self, at: usize, node: PlanNode) {
        let Input { cost, again, .. } = Input::of(&node);
        let rel = &mut self.rels[at];
        rel.rows = 0.0;
        let (relids, width, needs) = (rel.relids, rel.width, rel.reads);
        rel.paths = vec![Rc::new(Path {
            what: What::Nothing,
            relids,
            rows: 0.0,
            cost,
            again,
            disabled: 0,
            width,
            keys: Vec::new(),
            // What is computed over the rows that are not there may still read others.
            needs,
            checks: Vec::new(),
            searches: false,
            keeps_rows: true,
            goes_back: false,
        })];
    }

    /// The conditions with the outer rows of `needs` that entry `id` can check (PG `get_baserel_parampathinfo`).
    fn checks(&mut self, st: &PlannerState, id: u32, needs: Relids) -> Vec<usize> {
        let own = Relids::one(id);
        let known = own.or(needs);
        let joins = self.p.entry(id).map(|e| e.joins.clone()).unwrap_or_default();
        let mut out: Vec<usize> = joins.into_iter().filter(|c| self.movable_into(*c, own, known)).collect();
        out.extend(self.p.join_equalities(st, known, needs, own, false));
        out.retain(|c| !self.p.has_plan(*c));
        out
    }

    /// Entry `id` with these conditions. Columns of outer rows are marked in them.
    fn with_checks(&mut self, st: &PlannerState, id: u32, needs: Relids) -> Result<(LogicalPlan, Vec<usize>)> {
        let checks = self.checks(st, id, needs);
        let mut plan = match self.p.entry(id) {
            Some(e) => e.plan.clone(),
            None => return Err(pgarbor_common::PgError::internal("an unknown range entry")),
        };
        // A join leaves out what an entry checks, so every one of these has to be in the scan.
        if let Some(scan) = scan_within(&mut plan) {
            for c in &checks {
                scan.quals.push(self.marked(*c, id, needs)?);
            }
        } else if !checks.is_empty() {
            return Err(pgarbor_common::PgError::internal("a range entry without a scan to check a condition in"));
        }
        Ok((plan, checks))
    }

    fn marked(&self, clause: usize, id: u32, needs: Relids) -> Result<BoundExpr> {
        self.p.spread(&self.p.clauses[clause].expr, &|c| c.at.within(needs))?.transform(&mut |mut e: BoundExpr| {
            if let ExprKind::Column(c) = &mut e.kind {
                if c.levels_up == 0 && c.rt_index != id {
                    c.levels_up = MARK_LEVEL;
                }
            }
            Ok(e)
        })
    }

    fn table_paths(&mut self, st: &mut PlannerState, id: u32, at: usize) -> Result<()> {
        let relids = Relids::one(id);
        let Some(entry) = self.p.entry(id) else { return Ok(()) };
        let (Some(scan), Some(table)) = (entry.scan().cloned(), entry.table().cloned()) else { return Ok(()) };
        st.note_relation(table.oid)?;
        if crate::planner::is_const_false(&scan.quals) && !scan.with_rowid {
            let node = crate::planner::plan_logical(st, &entry.plan.clone())?;
            self.nothing(at, node);
            return Ok(());
        }
        let names = self.names(id);
        let lateral = self.p.entry(id).map(|e| e.reads_all).unwrap_or_default();
        let catalog = crate::system_index::scans_by_index(&scan, &table);
        let mut current = false;
        if lateral.is_empty() {
            let choices = match catalog {
                true => index::catalog_choices(st, &scan, &table, &names, None)?,
                false => index::choices(st, &scan, &table, &names, None)?,
            };
            current = matches!(choices.as_slice(), [only] if matches!(only.pick, Pick::Tid(_)));
            let rows = self.rels[at].rows;
            for choice in choices {
                self.offer_scan(st, at, id, &scan.quals, &names, None, choice, rows, Relids::EMPTY, &[], true)?;
            }
        } else {
            // What is computed over its rows reads others, so these come first in any case.
            self.searches(st, id, at, &names, lateral)?;
        }
        // A catalog whose row ids or system columns are read has only its sequential scan.
        if current || (!catalog && crate::system_index::is_indexed_catalog(table.oid)) {
            return Ok(());
        }
        // Searches for the values of outer rows.
        let banned = self.p.entry(id).map(|e| e.read_by).unwrap_or_default();
        let equal = self.column_searches(st, id, &table, banned);
        for needs in self.outer_sets(id, &equal) {
            if lateral.is_empty() || !needs.within(lateral) {
                self.searches(st, id, at, &names, needs.or(lateral))?;
            }
        }
        Ok(())
    }

    /// The sets of outer rows whose values could find rows of entry `id` (PG `consider_index_join_clauses`): by its join
    /// conditions, and by the equalities `equal` that follow from others.
    fn outer_sets(&self, id: u32, equal: &[usize]) -> Vec<Relids> {
        let relids = Relids::one(id);
        let read_by = self.p.entry(id).map(|e| e.read_by).unwrap_or_default();
        let nulled_by = self.p.entry(id).map(|e| e.nulled_by).unwrap_or_default();
        let joins = self.p.entry(id).map(|e| e.joins.clone()).unwrap_or_default();
        let mut searched: Vec<usize> = Vec::new();
        for c in joins {
            let clause = &self.p.clauses[c];
            let movable = clause.relids.has(id) && !clause.outer.has(id) && !clause.relids.meets(nulled_by) && !clause.relids.meets(read_by) && !clause.is_clone;
            if movable {
                searched.push(c);
            }
        }
        let mut sets: Vec<Relids> = Vec::new();
        for c in searched.iter().chain(equal) {
            let clause = &self.p.clauses[*c];
            let set = clause.relids.minus(relids);
            if set.is_empty() || sets.contains(&set) {
                continue;
            }
            let from = sets.len();
            let class = clause.made_for;
            for i in 0..from {
                let old = sets[i];
                if set.within(old) || old.within(set) || sets.len() >= 10 * (searched.len() + equal.len()) {
                    continue;
                }
                // One condition of a class is enough.
                let used = |e: &usize| self.p.clauses[*e].made_for == class && self.p.clauses[*e].relids.minus(relids).within(old);
                if class.is_some() && equal.iter().any(used) {
                    continue;
                }
                let both = old.or(set);
                if !sets.contains(&both) {
                    sets.push(both);
                }
            }
            sets.push(set);
        }
        sets
    }

    /// The equalities of the classes with an index key of the table, or with its `ctid`.
    fn column_searches(&mut self, st: &PlannerState, id: u32, table: &TableRef, banned: Relids) -> Vec<usize> {
        let env = st.ctx.env;
        let ctid = |e: &BoundExpr, _: pgarbor_common::Oid, _: &super::classes::Class| {
            matches!(&strip_relabel(e).kind, ExprKind::Column(c) if c.attnum == CTID_ATTNUM)
        };
        let mut out = self.p.column_equalities(st, id, banned, &ctid);
        for index in crate::system_index::indexes_of(env, table.oid) {
            let columns = index.referenced_columns();
            for key in index.key_columns() {
                let family = pgarbor_catalog::index_am::opclass_family(env, key.opclass);
                let matches = |e: &BoundExpr, _: pgarbor_common::Oid, class: &super::classes::Class| {
                    // Only a btree index has to agree with the order of the class (PG `ec_member_matches_indexcol`).
                    if index.method == IndexMethod::Btree && !family.is_some_and(|f| class.families.contains(&f)) {
                        return false;
                    }
                    let e = strip_relabel(e);
                    match (&e.kind, key.column) {
                        (ExprKind::Column(c), Some(attnum)) => c.attnum == attnum,
                        (ExprKind::Column(_), None) | (_, Some(_)) => false,
                        _ => {
                            let mut read = Vec::new();
                            e.collect_columns(0, &mut read);
                            read.iter().all(|c| columns.contains(&c.attnum))
                        }
                    }
                };
                for c in self.p.column_equalities(st, id, banned, &matches) {
                    if !out.contains(&c) {
                        out.push(c);
                    }
                }
            }
        }
        out
    }

    /// The indexes that find the rows of entry `id` by the values of outer rows (PG `get_join_index_paths`).
    fn searches(&mut self, st: &mut PlannerState, id: u32, at: usize, names: &[SortKeySpec], needs: Relids) -> Result<()> {
        let own = Relids::one(id);
        let lateral = self.p.entry(id).map(|e| e.reads_all).unwrap_or_default();
        let (plan, checks) = self.with_checks(st, id, needs)?;
        let LogicalNode::Scan(scan) = &plan.node else { return Ok(()) };
        let ScanSource::Table { table, .. } = &scan.source else { return Ok(()) };
        let loops = self.repeated(st, id, needs)?;
        let marked = |q: &BoundExpr| q.any(&mut |e| matches!(&e.kind, ExprKind::Column(c) if c.levels_up == MARK_LEVEL));
        let catalog = crate::system_index::scans_by_index(scan, table);
        let estimate = match catalog {
            true => crate::system_index::estimate(st, table.oid),
            false => RelEstimate::of(st, table.oid)?,
        };
        let rows = match estimate {
            Some(rel) => clamp_rows(rel.rows(&scan.quals)).min(self.rels[at].rows),
            None => self.rels[at].rows,
        };
        let choices = match catalog {
            true => index::catalog_choices(st, scan, table, names, Some(loops))?,
            false => index::choices(st, scan, table, names, Some(loops))?,
        };
        for choice in choices {
            let mut used = Vec::with_capacity(checks.len());
            for c in &checks {
                used.push(choice.by.contains(&self.marked(*c, id, needs)?));
            }
            let by_outer = checks.iter().zip(&used).filter(|(_, used)| **used).fold(Relids::EMPTY, |all, (c, _)| all.or(self.p.clauses[*c].relids));
            if needs != lateral && (!choice.by.iter().any(marked) || by_outer.minus(own).or(lateral) != needs) {
                continue;
            }
            let one = match &choice.pick {
                Pick::Bitmap => choice.by.iter().all(|q| scan.quals.contains(q)),
                pick => matches!(pick, Pick::Index(..) | Pick::Direct(_)),
            };
            let searches = one && used.iter().all(|u| *u);
            self.offer_scan(st, at, id, &scan.quals, names, Some(loops), choice, rows, needs, &checks, searches)?;
        }
        Ok(())
    }

    /// How often a scan is repeated for the rows of `needs` (PG `get_loop_count`).
    fn repeated(&self, st: &PlannerState, id: u32, needs: Relids) -> Result<f64> {
        let mut least: Option<f64> = None;
        for outer in needs.and(self.p.base).iter() {
            let Some(entry) = self.p.entry(outer) else { continue };
            let mut rows = entry.rows;
            for s in self.p.specials.iter().filter(|s| s.kind == Kind::Semi && s.left.has(id) && s.right.has(outer)) {
                if let Some(by) = &s.unique {
                    let raw = s.right.iter().filter_map(|e| self.p.entry(e)).map(|e| e.rows).product::<f64>();
                    let exprs: Vec<BoundExpr> = by.exprs.iter().map(|e| self.p.plain(e)).collect::<Result<_>>()?;
                    rows = rows.min(crate::join_size::groups(st, &self.from, &exprs, raw)?.0);
                }
            }
            least = Some(least.map_or(rows, |l| l.min(rows)));
        }
        Ok(least.unwrap_or(1.0).max(1.0))
    }

    fn offer_scan(
        &mut self,
        st: &PlannerState,
        at: usize,
        id: u32,
        quals: &[BoundExpr],
        names: &[SortKeySpec],
        loops: Option<f64>,
        choice: Choice,
        rows: f64,
        needs: Relids,
        checks: &[usize],
        searches: bool,
    ) -> Result<()> {
        let keys = self.p.known_keys(st, &choice.order)?;
        let rel = &self.rels[at];
        let keys = self.useful(rel, &keys);
        if let Pick::Index(_, dir) = &choice.pick {
            let backward = *dir == ScanDirection::Backward;
            if keys.is_empty() && (backward || !choice.narrows) {
                return Ok(());
            }
        }
        let path = Path {
            relids: rel.relids,
            rows,
            cost: choice.cost,
            again: choice.cost,
            disabled: choice.disabled,
            width: rel.width,
            keys,
            needs,
            checks: checks.to_vec(),
            searches: searches && !needs.is_empty(),
            keeps_rows: false,
            goes_back: matches!(choice.pick, Pick::Index(..)),
            what: What::Table(Scanned { entry: id, quals: quals.to_vec(), names: names.to_vec(), loops, pick: choice.pick }),
        };
        self.rels[at].add(path);
        Ok(())
    }

    /// Expressions of entry `id` that an order could be made of.
    fn names(&self, id: u32) -> Vec<SortKeySpec> {
        let own = Relids::one(id);
        let mut out: Vec<SortKeySpec> = Vec::new();
        for (_, class) in self.p.classes.each() {
            for m in class.members.iter().filter(|m| m.relids == own && (!is_column(&m.expr) || m.expr.ty == TypeId::BOOL) && !is_volatile(&m.expr)) {
                if let Ok(expr) = self.p.plain(&m.expr).map(|e| crate::join::sort_key(&e, class.collation)) {
                    out.push(SortKeySpec { expr, descending: false, nulls_first: false, collation: class.collation, using_op: None });
                }
            }
        }
        out
    }
}

fn conjuncts(e: &BoundExpr) -> Vec<&BoundExpr> {
    match &e.kind {
        ExprKind::Bool(b) if b.op == BoolOp::And => b.args.iter().flat_map(conjuncts).collect(),
        _ => vec![e],
    }
}

fn bool_of(op: BoolOp, args: Vec<BoundExpr>) -> BoundExpr {
    BoundExpr::new(ExprKind::Bool(Box::new(BoolExpr { op, args })), TypeId::BOOL)
}

/// What the scan `s` returns, read as [`index::choices`] says.
pub(crate) fn read(st: &mut PlannerState, plan: &LogicalPlan, s: &Scanned) -> Result<PlanNode> {
    let mut plan = plan.clone();
    if let LogicalNode::Scan(scan) = &mut plan.node {
        scan.quals.clone_from(&s.quals);
    }
    st.wanted = Some(Wanted { keys: s.names.clone(), loops: s.loops, pick: Some(s.pick.clone()), ..Wanted::default() });
    crate::planner::plan_logical(st, &plan)
}

/// PG `is_dummy_rel`: a `Result` that never runs, also with set-returning functions computed over it.
fn returns_nothing(node: &PlanNode) -> bool {
    match &node.kind {
        NodeKind::Result(r) => r.one_time_filter.as_ref().is_some_and(BoundExpr::is_false_const),
        NodeKind::ProjectSet(p) => returns_nothing(&p.input),
        NodeKind::Project(p) => returns_nothing(&p.input),
        _ => false,
    }
}

