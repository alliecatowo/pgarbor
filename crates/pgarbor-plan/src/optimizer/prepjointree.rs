//! Ported from PostgreSQL's `src/backend/optimizer/prep/prepjointree.c` under the PostgreSQL License (THIRD_PARTY_NOTICES.md).
//!
//! From a logical plan to the join problem.
use std::rc::Rc;

use pgarbor_catalog::index_am::opclass_family;
use pgarbor_catalog::model::{acl_mode, IndexKey, RelKind};
use pgarbor_common::{Oid, Result, FIRST_NORMAL_OID};
use pgarbor_sql::ir::{
    BoolOp, BoundExpr, ExprKind, NullTest, RulePrivilege, SubLinkKind,
};
use pgarbor_sql::predicate::strip_relabel;
use pgarbor_types::TypeId;

use super::allpaths::conjuncts;
use super::equivclass::{Classes, Operators};
use super::initsplan::{above, kind_of, Entry, Kind, Problem, Tree, Visible};
use super::relids::{NullSets, Relids, LIMIT};
use crate::context::PlannerState;
use crate::join::{collations_agree, equality_families};
use crate::logical::{LogicalFilter, LogicalNode, LogicalPlan, ScanSource};
use crate::paths::Goal;
use crate::plan::{PlanNode, TableRef};
use crate::pushdown::is_volatile;
use crate::relstats::clamp_rows;
use crate::subplan;

#[path = "prepjointree_lj.rs"]
mod prepjointree_lj;
#[path = "prepjointree_helpers.rs"]
mod prepjointree_helpers;
use prepjointree_helpers::{
    bool_of, builtin_eq, collect_anti_ids, entry_expr_mentions, gather_sj_groups,
    is_simple_tableless_logical, null_unread_in_tableless, outer_columns,
    outer_columns_in_expr, plain_expr_eq, remove_entry_from_tree, top_above_cols,
    tree_same_side, SjGroup,
};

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
    let (mut tree, mut visible) = p.convert(st, lp, &mut next, &Visible::default())?;
    let seen = std::mem::take(&mut p.seen);
    p.settle_computed(&seen)?;
    let (inner_reduced, partial_reduced) = p.reduce_outer_joins(&mut tree)?;
    if !inner_reduced.is_empty() || !partial_reduced.is_empty() {
        p.strip_reduced_nulls(&mut tree, &mut visible, inner_reduced, &partial_reduced)?;
    }
    let anti = collect_anti_ids(&tree);
    if !anti.is_empty() {
        p.drop_redundant_nullability_quals(&mut tree, anti);
    }
    p.remove_useless_left_joins(st, &mut tree, lp)?;
    p.remove_self_joins_no_above(st, &mut tree, lp)?;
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
                let LogicalFilter { input, quals, .. } = f.as_ref();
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
                        self.security = self.security.max(p.level + 1);
                        if p.merged {
                            if let Some(pos) = quals.iter().position(|q| *q == p.qual) {
                                quals.remove(pos);
                            }
                            p.merged = false;
                        }
                    }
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

    /// Eliminate self-joined plain table pairs inside inner-join groups when the removed entry
    /// is unreferenced in `j.above` (e.g. `SELECT count(*) ...` over expression unique indexes in
    /// PG `join.out` 8860, 8875, 8890). Cases where `target_list` or `LockRows` must be rewritten
    /// are handled before `build_from_clause` in `self_join.rs`.
    fn remove_self_joins_no_above(&mut self, st: &mut PlannerState, tree: &mut Tree, lp: &LogicalPlan) -> Result<()> {
        if !st.ctx.options.enable_self_join_elimination {
            return Ok(());
        }
        let Some(above_cols) = top_above_cols(lp) else { return Ok(()) };
        loop {
            let mut groups: Vec<SjGroup> = vec![SjGroup::default()];
            gather_sj_groups(tree, 0, &mut groups);
            let mut chosen = None;
            for group in groups {
                let mut ids = group.members;
                ids.sort_unstable();
                for i in 0..ids.len() {
                    let a = ids[i];
                    if above_cols.iter().any(|(rt, _)| *rt == a) || self.other_entry_references(a) {
                        continue;
                    }
                    if self.computed.iter().any(|c| c.reads.has(a) || c.within.has(a) || self.relids(&c.expr).has(a)) {
                        continue;
                    }
                    for &b in &ids[i + 1..] {
                        if !tree_same_side(tree, a, b) {
                            continue;
                        }
                        if self.self_join_pair_matches(st, a, b, &group.quals)? {
                            chosen = Some((a, b));
                            break;
                        }
                    }
                    if chosen.is_some() {
                        break;
                    }
                }
                if chosen.is_some() {
                    break;
                }
            }
            let Some((a, b)) = chosen else { break };
            let Some(scan_a) = self.entry(a).and_then(Entry::scan).cloned() else { break };
            if let ScanSource::Table { table, is_virtual: false } = &scan_a.source {
                if let Some(oid) = table.select_acl {
                    st.unscanned.push(RulePrivilege {
                        table: oid,
                        mode: acl_mode::SELECT,
                        columns: table.select_cols.clone(),
                        check_as: table.check_as,
                    });
                }
                st.note_relation(table.oid)?;
            }
            for p in &scan_a.policies {
                crate::join_removal::preserve_uncorrelated_sublinks(st, &p.qual)?;
            }
            let mut hoisted = Vec::new();
            if remove_entry_from_tree(tree, a, &mut hoisted) {
                if !hoisted.is_empty() {
                    let inner = std::mem::replace(tree, Tree::Entry(0));
                    *tree = Tree::Where { input: Box::new(inner), quals: hoisted };
                }
                self.rename_entry_in_tree(st, tree, a, b)?;
                self.dedup_tree_quals(st, tree, &mut Vec::new());
                self.base = self.base.without(a);
                if let Some(slot) = self.entries.get_mut(a as usize) {
                    *slot = None;
                }
                for (scope, _) in &mut self.join_scopes {
                    *scope = scope.without(a);
                }
            } else {
                break;
            }
        }
        Ok(())
    }

    fn self_join_pair_matches(&self, st: &mut PlannerState, a: u32, b: u32, quals: &[BoundExpr]) -> Result<bool> {
        let (Some(scan_a), Some(scan_b)) = (self.entry(a).and_then(Entry::scan), self.entry(b).and_then(Entry::scan)) else {
            return Ok(false);
        };
        let (ScanSource::Table { table: ta, is_virtual: false }, ScanSource::Table { table: tb, is_virtual: false }) =
            (&scan_a.source, &scan_b.source)
        else {
            return Ok(false);
        };
        if ta.oid != tb.oid
            || ta.oid < FIRST_NORMAL_OID
            || scan_a.with_rowid
            || scan_b.with_rowid
            || ta.check_as != tb.check_as
            || scan_a.policies != scan_b.policies
            || st.is_inherit_scan(self.level, a)
            || st.is_inherit_scan(self.level, b)
        {
            return Ok(false);
        }
        let snap = st.ctx.env.snapshot().clone();
        let Some(rel) = snap.relation(ta.oid) else { return Ok(false) };
        if rel.kind != RelKind::Table || !snap.inheritance_children(ta.oid).is_empty() {
            return Ok(false);
        }
        let indexes = snap.indexes_of(ta.oid);
        for idx in &indexes {
            if !idx.unique || !idx.valid || !idx.immediate || idx.predicate.is_some() {
                continue;
            }
            let keys = idx.key_columns();
            if keys.is_empty() {
                continue;
            }
            let mut key_pairs: Vec<(&IndexKey, BoundExpr, BoundExpr)> = Vec::with_capacity(keys.len());
            let mut ok = true;
            for k in keys {
                let (ea, eb) = match (k.column, &k.expr) {
                    (Some(attnum), _) => (
                        BoundExpr::column(0, a, attnum, k.type_id),
                        BoundExpr::column(0, b, attnum, k.type_id),
                    ),
                    (None, Some(stored)) => {
                        let (Some(ea), Some(eb)) = (
                            crate::bitmap::key_expr(st, stored, ta.oid, a)?,
                            crate::bitmap::key_expr(st, stored, ta.oid, b)?,
                        ) else {
                            ok = false;
                            break;
                        };
                        (ea, eb)
                    }
                    (None, None) => {
                        ok = false;
                        break;
                    }
                };
                key_pairs.push((k, ea, eb));
            }
            if !ok {
                continue;
            }
            let agrees = |k: &IndexKey, coll: Oid, op: Oid| {
                collations_agree(st, k.collation, coll)
                    && opclass_family(st.ctx.env, k.opclass)
                        .is_some_and(|f| equality_families(st, op).contains(&f))
            };
            let matches_all = key_pairs.iter().all(|(k, ea, eb)| {
                let joined = quals.iter().any(|q| {
                    let Some((o, l, r)) = builtin_eq(q) else { return false };
                    if is_volatile(q) || !agrees(k, o.op.collation, o.op.op) {
                        return false;
                    }
                    (plain_expr_eq(l, ea) && plain_expr_eq(r, eb))
                        || (plain_expr_eq(l, eb) && plain_expr_eq(r, ea))
                });
                if joined {
                    return true;
                }
                let const_val = |target: &BoundExpr| -> Vec<(Oid, Oid, ExprKind)> {
                    quals
                        .iter()
                        .filter_map(|q| {
                            let (o, l, r) = builtin_eq(q)?;
                            if is_volatile(q) || q.contains_sublink() || !agrees(k, o.op.collation, o.op.op) {
                                return None;
                            }
                            let is_const = |e: &BoundExpr| !entry_expr_mentions(e, a) && !entry_expr_mentions(e, b) && !is_volatile(e) && !e.contains_sublink();
                            if plain_expr_eq(l, target) && is_const(r) {
                                Some((o.op.op, o.op.collation, strip_relabel(r).kind.clone()))
                            } else if plain_expr_eq(r, target) && is_const(l) {
                                Some((o.op.op, o.op.collation, strip_relabel(l).kind.clone()))
                            } else {
                                None
                            }
                        })
                        .collect()
                };
                let (ca, cb) = (const_val(ea), const_val(eb));
                !ca.is_empty() && ca.iter().any(|x| cb.contains(x))
            });
            if matches_all {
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
                quals.push(q);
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
                    ScanSource::Sample { .. } if st.is_inherit_scan(plan.level, id) => true,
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
                    inherits = matches!(scan.source, ScanSource::Table { is_virtual: false, .. } | ScanSource::Sample { .. })
                        && st.is_inherit_scan(plan.level, id);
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
            let of_outer = |rt: u32| rt != id && (self.base.has(rt) || self.computed.iter().any(|c| c.entry == rt));
            if let Some(node) = &node {
                outer_columns(st, node, self.level, &of_outer, &mut reads);
            } else if inherits
                && let LogicalNode::Scan(scan) = &plan.node
                    && let ScanSource::Sample { sample, .. } = &scan.source {
                        for e in sample.exprs() {
                            outer_columns_in_expr(st, e, plan.level, self.level, &of_outer, &mut reads);
                        }
                    }
            if let Some(extra) = st.lateral_reads.get(&(self.level, id)) {
                for e in extra {
                    if let ExprKind::Column(c) = &e.kind
                        && of_outer(c.rt_index)
                        && !reads.contains(e)
                    {
                        reads.push(e.clone());
                    }
                }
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
        // Replace unread outer-column outputs deferred by `build::without_unread_outputs`
        // now that `reads` and `needed` reflect all lateral references (PG `remove_unused_subquery_outputs`).
        for id in self.base.iter() {
            let is_simple_tableless = self
                .entry(id)
                .and_then(Entry::scan)
                .is_some_and(|s| matches!(&s.source, ScanSource::Subquery(sub) if is_simple_tableless_logical(sub)));
            if !is_simple_tableless || self.needed.contains_key(&(id, 0)) {
                continue;
            }
            let needed = &self.needed;
            if let Some(node) = self.entries.get_mut(id as usize).and_then(Option::as_mut).and_then(|e| e.node.as_mut()) {
                null_unread_in_tableless(node, id, needed);
            }
        }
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

impl Entry {
    fn column_width(&self, attnum: i16) -> f64 {
        let Ok(slot) = usize::try_from(i32::from(attnum) - 1) else { return 8.0 };
        let Some(column) = self.plan.out.get(slot) else { return 8.0 };
        f64::from(crate::cost::output_width(std::slice::from_ref(column)))
    }

    pub fn table(&self) -> Option<&TableRef> {
        match self.scan().map(|s| &s.source) {
            Some(ScanSource::Table { table, .. } | ScanSource::Sample { table, .. }) if self.node.is_none() => Some(table),
            _ => None,
        }
    }
}

#[cfg(test)]
#[path = "prepjointree_tests.rs"]
mod tests;
