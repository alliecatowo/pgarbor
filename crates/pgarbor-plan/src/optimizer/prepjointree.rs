//! Ported from PostgreSQL's `src/backend/optimizer/prep/prepjointree.c` under the PostgreSQL License (THIRD_PARTY_NOTICES.md).
//!
//! From a logical plan to the join problem.
use std::rc::Rc;

use pgarbor_catalog::index_am::opclass_family;
use pgarbor_catalog::model::{acl_mode, IndexKey, RelKind};
use pgarbor_common::{Oid, Result, FIRST_NORMAL_OID};
use pgarbor_sql::ir::{
    BoolExpr, BoolOp, BoolTestKind, BoundExpr, BoundMerge, BoundValues, ColumnRef, ExprKind, FromItem, MergeActionKind,
    MergeMatchKind, NullTest, RangeEntry, RulePrivilege, SubLinkKind,
};
use pgarbor_sql::predicate::strip_relabel;
use pgarbor_types::TypeId;

use super::allpaths::conjuncts;
use super::equivclass::{may_test_null, Classes, Operators};
use super::initsplan::{above, forced_null, kind_of, Entry, Kind, Problem, Tree, Visible};
use super::relids::{NullSets, Relids, LIMIT};
use crate::context::PlannerState;
use crate::join::{collations_agree, equality_families};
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
                        self.security = self.security.max(p.level as u32 + 1);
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

    /// PG 18.7 `reduce_outer_joins_pass2`: reduce outer joins to inner joins (or full joins to
    /// left/right joins) when upper/enclosing quals reject null-extended rows, and reduce left
    /// joins to antijoins when upper quals force a RHS column NULL that the join's own quals (or
    /// pushed-down RHS filter quals) force non-null.
    ///
    /// Returns `(inner_reduced, partial_reduced)` so callers can strip removed outer-join relids
    /// from `NullSets` indices across the tree, computed PHVs, `visible`, and `join_scopes`.
    fn reduce_outer_joins(&self, tree: &mut Tree) -> Result<(Relids, Vec<(u32, Relids)>)> {
        let mut inner_reduced = Relids::EMPTY;
        let mut partial_reduced = Vec::new();
        self.reduce_outer_joins_pass2(
            tree,
            Relids::EMPTY,
            &[],
            &mut inner_reduced,
            &mut partial_reduced,
        )?;
        Ok((inner_reduced, partial_reduced))
    }

    fn reduce_outer_joins_pass2(
        &self,
        tree: &mut Tree,
        nonnullable_rels: Relids,
        forced_null_vars: &[(u32, i16)],
        inner_reduced: &mut Relids,
        partial_reduced: &mut Vec<(u32, Relids)>,
    ) -> Result<()> {
        pgarbor_common::stack::check()?;
        let collect_forced_nulls = |quals: &[BoundExpr], out: &mut Vec<(u32, i16)>| {
            for q in quals {
                if let (Some(rt), Some(c)) = (forced_null(q), null_column(q)) {
                    out.push((NullSets::entry(rt), c.attnum));
                }
            }
        };
        let collect_nonnullable = |quals: &[BoundExpr]| {
            quals.iter().fold(Relids::EMPTY, |acc, q| acc.or(self.find_nonnullable_rels(q, true)))
        };
        match tree {
            Tree::Entry(_) => Ok(()),
            Tree::Where { input, quals } => {
                let pass_nonnull = nonnullable_rels.or(collect_nonnullable(quals));
                let mut pass_forced = forced_null_vars.to_vec();
                collect_forced_nulls(quals, &mut pass_forced);
                self.reduce_outer_joins_pass2(
                    input,
                    pass_nonnull,
                    &pass_forced,
                    inner_reduced,
                    partial_reduced,
                )
            }
            Tree::Join { kind, left, right, quals, id, list } => {
                let orig_kind = *kind;
                let left_rels = members(left);
                let right_rels = members(right);
                match *kind {
                    Kind::Inner | Kind::Semi | Kind::Anti => {}
                    Kind::Left => {
                        if nonnullable_rels.meets(right_rels) {
                            *kind = Kind::Inner;
                        }
                    }
                    Kind::Full => {
                        let kill_left = nonnullable_rels.meets(left_rels);
                        let kill_right = nonnullable_rels.meets(right_rels);
                        match (kill_left, kill_right) {
                            (true, true) => {
                                *kind = Kind::Inner;
                            }
                            (true, false) => {
                                *kind = Kind::Left;
                                if *id != 0 {
                                    partial_reduced.push((*id, left_rels));
                                }
                            }
                            (false, true) => {
                                std::mem::swap(left, right);
                                *list = None;
                                *kind = Kind::Left;
                                if *id != 0 {
                                    partial_reduced.push((*id, right_rels));
                                }
                            }
                            (false, false) => {}
                        }
                    }
                }
                let right_rels = if orig_kind == Kind::Full && *kind == Kind::Left && !partial_reduced.is_empty() {
                    members(right)
                } else {
                    right_rels
                };
                if *kind == Kind::Left && !forced_null_vars.is_empty() {
                    for (entry, attnum) in forced_null_vars.iter().filter(|(e, _)| right_rels.has(*e)) {
                        if self.never_null_in(quals, *entry, *attnum)?
                            || self.right_never_null(right, *entry, *attnum)?
                        {
                            *kind = Kind::Anti;
                            break;
                        }
                    }
                }
                if *kind == Kind::Inner && orig_kind != Kind::Inner && *id != 0 {
                    *inner_reduced = inner_reduced.with(*id);
                    *id = 0;
                }
                match *kind {
                    Kind::Full => {
                        self.reduce_outer_joins_pass2(left, Relids::EMPTY, &[], inner_reduced, partial_reduced)?;
                        self.reduce_outer_joins_pass2(right, Relids::EMPTY, &[], inner_reduced, partial_reduced)
                    }
                    Kind::Inner | Kind::Semi => {
                        let pass_nonnull = nonnullable_rels.or(collect_nonnullable(quals));
                        let mut pass_forced = forced_null_vars.to_vec();
                        collect_forced_nulls(quals, &mut pass_forced);
                        self.reduce_outer_joins_pass2(
                            left,
                            pass_nonnull,
                            &pass_forced,
                            inner_reduced,
                            partial_reduced,
                        )?;
                        self.reduce_outer_joins_pass2(
                            right,
                            pass_nonnull,
                            &pass_forced,
                            inner_reduced,
                            partial_reduced,
                        )
                    }
                    Kind::Left | Kind::Anti => {
                        let local_nonnull = collect_nonnullable(quals);
                        let mut local_forced = Vec::new();
                        collect_forced_nulls(quals, &mut local_forced);
                        self.reduce_outer_joins_pass2(
                            left,
                            nonnullable_rels,
                            forced_null_vars,
                            inner_reduced,
                            partial_reduced,
                        )?;
                        self.reduce_outer_joins_pass2(
                            right,
                            local_nonnull,
                            &local_forced,
                            inner_reduced,
                            partial_reduced,
                        )
                    }
                }
            }
        }
    }

    /// PG 18.7 `find_nonnullable_rels_walker` (`src/backend/optimizer/util/clauses.c`).
    fn find_nonnullable_rels(&self, e: &BoundExpr, top_level: bool) -> Relids {
        match &e.kind {
            ExprKind::Column(c) if c.levels_up == 0 && c.attnum > 0 => {
                let entry = NullSets::entry(c.rt_index);
                if let Some(comp) = self.computed(entry, c.attnum) {
                    let mut out = self.find_nonnullable_rels(&comp.expr, top_level);
                    if !comp.multi_member && comp.within.single().is_some() {
                        out = out.or(comp.within);
                    }
                    out
                } else {
                    Relids::one(entry)
                }
            }
            ExprKind::Op(o) if o.op.strict => o
                .args
                .iter()
                .fold(Relids::EMPTY, |acc, a| acc.or(self.find_nonnullable_rels(a, false))),
            ExprKind::FuncCall(f) if f.strict && !f.retset => f
                .args
                .iter()
                .fold(Relids::EMPTY, |acc, a| acc.or(self.find_nonnullable_rels(a, false))),
            ExprKind::ScalarArrayOp(s)
                if s.op.strict && ((s.use_or && top_level) || array_provably_nonempty(&s.right)) =>
            {
                self.find_nonnullable_rels(&s.left, false)
                    .or(self.find_nonnullable_rels(&s.right, false))
            }
            ExprKind::Bool(b) => match b.op {
                BoolOp::And if top_level => b
                    .args
                    .iter()
                    .fold(Relids::EMPTY, |acc, a| acc.or(self.find_nonnullable_rels(a, true))),
                BoolOp::And | BoolOp::Or => {
                    let mut iter = b.args.iter().map(|a| self.find_nonnullable_rels(a, top_level));
                    let Some(mut acc) = iter.next() else { return Relids::EMPTY };
                    for r in iter {
                        acc = acc.and(r);
                        if acc.is_empty() {
                            break;
                        }
                    }
                    acc
                }
                BoolOp::Not => b
                    .args
                    .first()
                    .map_or(Relids::EMPTY, |a| self.find_nonnullable_rels(a, false)),
            },
            ExprKind::Cast(c) if crate::pushdown::strict_cast(&c.plan, |_| false) => {
                self.find_nonnullable_rels(&c.arg, top_level)
            }
            ExprKind::Collate(c) => self.find_nonnullable_rels(&c.arg, top_level),
            ExprKind::NullTest(t) if top_level && !t.is_null && !t.row_semantics => {
                self.find_nonnullable_rels(&t.arg, false)
            }
            ExprKind::BooleanTest(t)
                if top_level
                    && matches!(
                        t.test,
                        BoolTestKind::IsTrue | BoolTestKind::IsFalse | BoolTestKind::IsNotUnknown
                    ) =>
            {
                self.find_nonnullable_rels(&t.arg, false)
            }
            ExprKind::SubPlan(sp)
                if (top_level && sp.kind == SubLinkKind::Any)
                    || sp.kind == SubLinkKind::Row =>
            {
                let Some(test) = sp.test.as_deref() else { return Relids::EMPTY };
                match &test.kind {
                    ExprKind::Row(r) if !sp.ops.is_empty() => r
                        .args
                        .iter()
                        .zip(&sp.ops)
                        .fold(Relids::EMPTY, |acc, (a, op)| {
                            if op.strict {
                                acc.or(self.find_nonnullable_rels(a, false))
                            } else {
                                acc
                            }
                        }),
                    ExprKind::Row(_) => Relids::EMPTY,
                    _ if sp.ops.len() == 1 => {
                        if sp.ops[0].strict {
                            self.find_nonnullable_rels(test, false)
                        } else {
                            Relids::EMPTY
                        }
                    }
                    _ => self.find_nonnullable_rels(test, top_level),
                }
            }
            _ => Relids::EMPTY,
        }
    }

    /// Strip outer-join nulling relids removed by `reduce_outer_joins_pass2` from `tree`,
    /// `self.computed`, `visible`, and `self.join_scopes`.
    fn strip_reduced_nulls(
        &mut self,
        tree: &mut Tree,
        visible: &mut Visible,
        inner_reduced: Relids,
        partial_reduced: &[(u32, Relids)],
    ) -> Result<()> {
        let computed_within: Vec<(u32, i16, Relids)> = self
            .computed
            .iter()
            .map(|c| (c.entry, c.attnum, c.within))
            .collect();
        let strip_expr = |nulls: &mut NullSets, e: BoundExpr| -> Result<BoundExpr> {
            e.transform(&mut |mut e: BoundExpr| {
                if let ExprKind::Column(c) = &mut e.kind {
                    if c.levels_up == 0 {
                        let entry = NullSets::entry(c.rt_index);
                        let mut joins = nulls.joins(c.rt_index).minus(inner_reduced);
                        for &(oj_id, side) in partial_reduced {
                            let on_side = side.has(entry)
                                || computed_within
                                    .iter()
                                    .find(|x| x.0 == entry && x.1 == c.attnum)
                                    .is_some_and(|x| x.2.within(side));
                            if on_side {
                                joins = joins.without(oj_id);
                            }
                        }
                        c.rt_index = nulls.index(entry, joins);
                    }
                }
                Ok(e)
            })
        };
        fn strip_tree(
            nulls: &mut NullSets,
            tree: &mut Tree,
            f: &dyn Fn(&mut NullSets, BoundExpr) -> Result<BoundExpr>,
        ) -> Result<()> {
            match tree {
                Tree::Entry(_) => Ok(()),
                Tree::Where { input, quals } => {
                    for q in quals.iter_mut() {
                        let old = std::mem::replace(q, BoundExpr::bool_const(true));
                        *q = f(nulls, old)?;
                    }
                    strip_tree(nulls, input, f)
                }
                Tree::Join { left, right, quals, .. } => {
                    for q in quals.iter_mut() {
                        let old = std::mem::replace(q, BoundExpr::bool_const(true));
                        *q = f(nulls, old)?;
                    }
                    strip_tree(nulls, left, f)?;
                    strip_tree(nulls, right, f)
                }
            }
        }
        strip_tree(&mut self.nulls, tree, &strip_expr)?;
        for c in &mut self.computed {
            let old = std::mem::replace(&mut c.expr, BoundExpr::bool_const(true));
            c.expr = strip_expr(&mut self.nulls, old)?;
            c.within = c.within.minus(inner_reduced);
            c.at = c.at.minus(inner_reduced);
        }
        for (rt, joins) in visible.iter_mut() {
            *joins = joins.minus(inner_reduced);
            for &(oj_id, side) in partial_reduced {
                let on_side = side.has(*rt)
                    || computed_within
                        .iter()
                        .any(|x| x.0 == *rt && x.2.within(side));
                if on_side {
                    *joins = joins.without(oj_id);
                }
            }
        }
        if !inner_reduced.is_empty() {
            self.join_scopes.retain(|(_, jid)| !inner_reduced.has(*jid));
        }
        Ok(())
    }

    /// Whether any non-nullable filter qual inside a LEFT JOIN's right subtree guarantees
    /// `(entry, attnum)` is non-null on every matched row (e.g. `t2.a = 1` pushed down into `t2`).
    fn right_never_null(&self, tree: &Tree, entry: u32, attnum: i16) -> Result<bool> {
        match tree {
            Tree::Entry(_) => Ok(false),
            Tree::Where { input, quals } => {
                if self.never_null_in(quals, entry, attnum)? {
                    return Ok(true);
                }
                self.right_never_null(input, entry, attnum)
            }
            Tree::Join { kind, left, right, quals, .. } => match kind {
                Kind::Inner | Kind::Semi => {
                    if self.never_null_in(quals, entry, attnum)? {
                        return Ok(true);
                    }
                    Ok(self.right_never_null(left, entry, attnum)?
                        || self.right_never_null(right, entry, attnum)?)
                }
                Kind::Left | Kind::Anti => self.right_never_null(left, entry, attnum),
                Kind::Full => Ok(false),
            },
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

    /// Drop `x IS NULL` / `x IS UNKNOWN` quals made redundant by an antijoin strictly below them
    /// (PG `check_redundant_nullability_qual`, fallout from bug #19560).
    fn drop_redundant_nullability_quals(&self, tree: &mut Tree, anti: Relids) {
        let keep = |q: &BoundExpr| {
            !forced_null(q).is_some_and(|rt| self.nulls.joins(rt).meets(anti))
        };
        match tree {
            Tree::Entry(_) => {}
            Tree::Where { input, quals } => {
                quals.retain(keep);
                self.drop_redundant_nullability_quals(input, anti);
                if quals.is_empty() {
                    let inner = std::mem::replace(input.as_mut(), Tree::Entry(0));
                    *tree = inner;
                }
            }
            Tree::Join { left, right, quals, .. } => {
                quals.retain(keep);
                self.drop_redundant_nullability_quals(left, anti);
                self.drop_redundant_nullability_quals(right, anti);
            }
        }
    }

    /// Remove left joins whose right side is a single plain table proved unique by the join
    /// quals and unreferenced outside the join (PG `remove_useless_joins`). Running this after
    /// `reduce_to_anti` and `drop_redundant_nullability_quals` handles joins exposed by bug #19560
    /// (`join.out` 3279, 3294).
    fn remove_useless_left_joins(&mut self, st: &mut PlannerState, tree: &mut Tree, lp: &LogicalPlan) -> Result<()> {
        let Some(above_cols) = top_above_cols(lp) else { return Ok(()) };
        while self.remove_one_left_join(st, tree, above_cols)? {}
        Ok(())
    }

    fn remove_one_left_join(&mut self, st: &mut PlannerState, tree: &mut Tree, above_cols: &[(u32, i16)]) -> Result<bool> {
        let snapshot_tree = tree_quals_refs(tree);
        self.remove_one_left_join_at(st, tree, above_cols, &snapshot_tree)
    }

    fn remove_one_left_join_at(
        &mut self,
        st: &mut PlannerState,
        tree: &mut Tree,
        above_cols: &[(u32, i16)],
        all_refs: &[(usize, Relids)],
    ) -> Result<bool> {
        // Track node preorder index to exclude the candidate join's own quals and right subtree.
        let mut cursor = 0usize;
        self.remove_one_left_join_walk(st, tree, above_cols, all_refs, &mut cursor)
    }

    fn remove_one_left_join_walk(
        &mut self,
        st: &mut PlannerState,
        tree: &mut Tree,
        above_cols: &[(u32, i16)],
        all_refs: &[(usize, Relids)],
        cursor: &mut usize,
    ) -> Result<bool> {
        pgarbor_common::stack::check()?;
        let here = *cursor;
        *cursor += 1;
        let remove = match tree {
            Tree::Entry(_) => return Ok(false),
            Tree::Where { input, .. } => {
                return self.remove_one_left_join_walk(st, input, above_cols, all_refs, cursor);
            }
            Tree::Join { kind, left, right, quals, id, .. } => {
                let left_start = *cursor;
                if self.remove_one_left_join_walk(st, left, above_cols, all_refs, cursor)? {
                    return Ok(true);
                }
                let right_start = *cursor;
                if self.remove_one_left_join_walk(st, right, above_cols, all_refs, cursor)? {
                    return Ok(true);
                }
                let right_end = *cursor;
                let _ = left_start;
                if *kind != Kind::Left {
                    return Ok(false);
                }
                let Some((r, right_quals)) = single_entry_rhs(right) else { return Ok(false) };
                if above_cols.iter().any(|(rt, _)| *rt == r) {
                    return Ok(false);
                }
                // Any qual outside this join's own ON clause and RHS subtree referencing `r` blocks removal.
                if all_refs.iter().any(|(idx, rels)| *idx != here && !(*idx >= right_start && *idx < right_end) && rels.has(r)) {
                    return Ok(false);
                }
                if self.other_entry_references(r) {
                    return Ok(false);
                }
                let left_rels = members(left);
                if self.computed.iter().any(|c| {
                    if c.reads.has(r) || self.relids(&c.expr).has(r) {
                        return true;
                    }
                    c.within.has(r) && (!c.within.has(*id) || !left_rels.meets(c.within))
                }) {
                    return Ok(false);
                }
                if quals.iter().chain(right_quals).any(|q| is_volatile(q) || q.contains_sublink()) {
                    return Ok(false);
                }
                let Some(scan) = self.entry(r).and_then(Entry::scan).cloned() else { return Ok(false) };
                let ScanSource::Table { table, is_virtual: false } = &scan.source else { return Ok(false) };
                if scan.with_rowid
                    || st.is_inherit_scan(self.level, r)
                    || table.oid < FIRST_NORMAL_OID
                    || !st.ctx.env.snapshot().relation(table.oid).is_some_and(|rel| rel.kind == RelKind::Table)
                {
                    return Ok(false);
                }
                if scan.policies.iter().any(|p| {
                    is_volatile(&p.qual)
                        || p.qual.any(&mut |e| matches!(e.kind, ExprKind::SubPlan(_)))
                }) {
                    return Ok(false);
                }
                if !quals_prove_unique_entry(st, table.oid, r, quals, right_quals) {
                    return Ok(false);
                }
                Some((r, *id, table.clone(), scan.policies.clone()))
            }
        };
        let Some((r, oj_id, table, policies)) = remove else { return Ok(false) };
        if let Some(oid) = table.select_acl {
            st.unscanned.push(RulePrivilege {
                table: oid,
                mode: acl_mode::SELECT,
                columns: table.select_cols.clone(),
                check_as: table.check_as,
            });
        }
        st.note_relation(table.oid)?;
        for p in &policies {
            crate::join_removal::preserve_uncorrelated_sublinks(st, &p.qual)?;
        }
        self.base = self.base.without(r);
        if let Some(slot) = self.entries.get_mut(r as usize) {
            *slot = None;
        }
        self.join_scopes.retain(|(_, jid)| *jid != oj_id);
        for (scope, _) in &mut self.join_scopes {
            *scope = scope.without(r);
        }
        for c in &mut self.computed {
            if c.within.has(r) && c.within.has(oj_id) {
                c.within = c.within.without(r).without(oj_id);
                c.at = c.at.without(r).without(oj_id);
            }
        }
        if let Tree::Join { left, .. } = tree {
            let kept = std::mem::replace(left.as_mut(), Tree::Entry(0));
            *tree = kept;
        }
        Ok(true)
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

    fn other_entry_references(&self, target: u32) -> bool {
        for (idx, entry) in self.entries.iter().enumerate() {
            let Some(entry) = entry else { continue };
            if idx as u32 == target {
                continue;
            }
            if let Some(scan) = entry.scan() {
                if let ScanSource::Sample { sample, .. } = &scan.source {
                    if sample.exprs().any(|e| entry_expr_mentions(e, target)) {
                        return true;
                    }
                }
                if scan.quals.iter().any(|q| entry_expr_mentions(q, target)) {
                    return true;
                }
            }
            if let Some(node) = &entry.node {
                let mut found = false;
                let mut exprs = Vec::new();
                crate::setrefs::collect_exprs(&node.kind, &mut exprs);
                for e in exprs {
                    found |= entry_expr_mentions(e, target);
                }
                if found {
                    return true;
                }
            }
        }
        false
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

    fn rename_entry_in_tree(&mut self, st: &PlannerState, tree: &mut Tree, a: u32, b: u32) -> Result<()> {
        let rename_qual = |nulls: &mut NullSets, q: BoundExpr| -> Result<BoundExpr> {
            let mut q = q.transform(&mut |mut e: BoundExpr| {
                if let ExprKind::Column(c) = &mut e.kind {
                    if c.levels_up == 0 && NullSets::entry(c.rt_index) == a {
                        let joins = nulls.joins(c.rt_index);
                        c.rt_index = nulls.index(b, joins);
                    }
                }
                Ok(e)
            })?;
            if let Some((o, l, r)) = builtin_eq(&q) {
                if plain_expr_eq(l, r) && !is_volatile(l) && may_test_null(st.ctx.env, o) {
                    let test = NullTest { arg: l.clone(), is_null: false, row_semantics: false };
                    q = BoundExpr::new(ExprKind::NullTest(Box::new(test)), TypeId::BOOL);
                }
            }
            Ok(q)
        };
        match tree {
            Tree::Entry(_) => Ok(()),
            Tree::Where { input, quals } => {
                for q in quals.iter_mut() {
                    let old = std::mem::replace(q, BoundExpr::bool_const(true));
                    *q = rename_qual(&mut self.nulls, old)?;
                }
                self.rename_entry_in_tree(st, input, a, b)
            }
            Tree::Join { left, right, quals, .. } => {
                for q in quals.iter_mut() {
                    let old = std::mem::replace(q, BoundExpr::bool_const(true));
                    *q = rename_qual(&mut self.nulls, old)?;
                }
                self.rename_entry_in_tree(st, left, a, b)?;
                self.rename_entry_in_tree(st, right, a, b)
            }
        }
    }

    fn dedup_tree_quals(&self, st: &PlannerState, tree: &mut Tree, seen: &mut Vec<ExprKind>) {
        match tree {
            Tree::Entry(_) => {}
            Tree::Where { input, quals } => {
                quals.retain(|q| {
                    if is_volatile(q) {
                        return true;
                    }
                    let key = q.kind.clone();
                    let keep = !seen.contains(&key);
                    if keep {
                        seen.push(key);
                    }
                    keep
                });
                self.dedup_tree_quals(st, input, seen);
            }
            Tree::Join { kind, left, right, quals, .. } => {
                if *kind == Kind::Inner {
                    self.dedup_tree_quals(st, left, seen);
                    self.dedup_tree_quals(st, right, seen);
                    quals.retain(|q| {
                        if is_volatile(q) {
                            return true;
                        }
                        let key = q.kind.clone();
                        let keep = !seen.contains(&key);
                        if keep {
                            seen.push(key);
                        }
                        keep
                    });
                } else {
                    self.dedup_tree_quals(st, left, &mut Vec::new());
                    self.dedup_tree_quals(st, right, &mut Vec::new());
                }
            }
        }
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
            } else if inherits {
                if let LogicalNode::Scan(scan) = &plan.node {
                    if let ScanSource::Sample { sample, .. } = &scan.source {
                        for e in sample.exprs() {
                            outer_columns_in_expr(st, e, plan.level, self.level, &of_outer, &mut reads);
                        }
                    }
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

fn is_simple_tableless_logical(mut lp: &LogicalPlan) -> bool {
    if let LogicalNode::Limit(l) = &lp.node {
        lp = &l.input;
    }
    if let LogicalNode::Project(p) = &lp.node {
        lp = &p.input;
    }
    matches!(&lp.node, LogicalNode::Scan(s) if matches!(s.source, ScanSource::OneRow) && s.quals.is_empty())
}

fn reads_outer_col(e: &BoundExpr) -> bool {
    e.any(&mut |x| matches!(&x.kind, ExprKind::Column(c) if c.levels_up > 0))
}

fn null_unread_exprs(
    exprs: &mut [BoundExpr],
    vars: &mut [BoundExpr],
    id: u32,
    needed: &std::collections::HashMap<(u32, i16), Relids>,
) -> Vec<(usize, BoundExpr)> {
    let mut nulled = Vec::new();
    for (i, e) in exprs.iter_mut().enumerate() {
        let attnum = (i + 1) as i16;
        if !needed.contains_key(&(id, attnum))
            && !matches!(&e.kind, ExprKind::Const(pgarbor_types::Datum::Null))
            && !e.contains_srf()
            && !crate::cte::calls_volatile(e)
            && reads_outer_col(e)
        {
            let null_expr = BoundExpr::null(e.ty);
            *e = null_expr.clone();
            if let Some(v) = vars.get_mut(i) {
                *v = null_expr.clone();
            }
            nulled.push((i, null_expr));
        }
    }
    nulled
}

fn null_unread_in_tableless(
    node: &mut PlanNode,
    id: u32,
    needed: &std::collections::HashMap<(u32, i16), Relids>,
) -> Vec<(usize, BoundExpr)> {
    match &mut node.kind {
        crate::plan::NodeKind::Project(p) if p.scan.is_some() => {
            let nulled = null_unread_in_tableless(&mut p.input, id, needed);
            for (i, null_expr) in &nulled {
                if let Some(e) = p.exprs.get_mut(*i) && !matches!(e.kind, ExprKind::InputRef(_)) {
                    *e = null_expr.clone();
                }
            }
            nulled
        }
        crate::plan::NodeKind::Limit(l) => {
            let nulled = null_unread_in_tableless(&mut l.input, id, needed);
            for (i, null_expr) in &nulled {
                if let Some(v) = node.vars.get_mut(*i) {
                    *v = null_expr.clone();
                }
            }
            nulled
        }
        crate::plan::NodeKind::Project(p) => {
            let is_one_row = matches!(&p.input.kind, crate::plan::NodeKind::Result(r) if r.one_time_filter.is_none() && r.exprs.is_empty());
            if !is_one_row {
                return Vec::new();
            }
            null_unread_exprs(&mut p.exprs, &mut node.vars, id, needed)
        }
        crate::plan::NodeKind::Result(r) if r.one_time_filter.is_none() && !r.exprs.is_empty() => {
            null_unread_exprs(&mut r.exprs, &mut node.vars, id, needed)
        }
        _ => Vec::new(),
    }
}

fn array_provably_nonempty(e: &BoundExpr) -> bool {
    match &strip_relabel(e).kind {
        ExprKind::Const(pgarbor_types::Datum::Array(a)) => !a.items.is_empty(),
        ExprKind::Array(a) => !a.elements.is_empty(),
        _ => false,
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
        outer_columns_in_expr(st, e, node.level, owner, of, out);
    }
    for child in node.children() {
        outer_columns(st, child, owner, of, out);
    }
}

fn outer_columns_in_expr(st: &PlannerState, e: &BoundExpr, level: u32, owner: u32, of: &dyn Fn(u32) -> bool, out: &mut Vec<BoundExpr>) {
    e.any(&mut |x| {
        if let ExprKind::Column(c) = &x.kind {
            if st.level_above(level, c.levels_up) == Some(owner) && c.rt_index < LIMIT && of(c.rt_index) {
                let column = BoundExpr { kind: ExprKind::Column(ColumnRef { levels_up: 0, ..*c }), ..x.clone() };
                if !out.contains(&column) {
                    out.push(column);
                }
            }
        }
        false
    });
}

fn collect_anti_ids(tree: &Tree) -> Relids {
    match tree {
        Tree::Entry(_) => Relids::EMPTY,
        Tree::Where { input, .. } => collect_anti_ids(input),
        Tree::Join { kind, left, right, id, .. } => {
            let mut out = collect_anti_ids(left).or(collect_anti_ids(right));
            if *kind == Kind::Anti && *id != 0 {
                out = out.with(*id);
            }
            out
        }
    }
}

fn top_above_cols(mut lp: &LogicalPlan) -> Option<&[(u32, i16)]> {
    while let LogicalNode::Filter(f) = &lp.node {
        if f.above.is_some() {
            return f.above.as_deref();
        }
        lp = &f.input;
    }
    match &lp.node {
        LogicalNode::Join(j) => j.above.as_deref(),
        _ => None,
    }
}

fn single_entry_rhs(tree: &Tree) -> Option<(u32, &[BoundExpr])> {
    match tree {
        Tree::Entry(rt) => Some((*rt, &[])),
        Tree::Where { input, quals } => match input.as_ref() {
            Tree::Entry(rt) => Some((*rt, quals.as_slice())),
            _ => None,
        },
        _ => None,
    }
}

fn qual_relids(quals: &[BoundExpr]) -> Relids {
    let mut out = Relids::EMPTY;
    for q in quals {
        let mut cols = Vec::new();
        q.collect_columns(0, &mut cols);
        for c in cols {
            out = out.with(NullSets::entry(c.rt_index));
        }
    }
    out
}

fn tree_quals_refs(tree: &Tree) -> Vec<(usize, Relids)> {
    fn visit(tree: &Tree, cursor: &mut usize, out: &mut Vec<(usize, Relids)>) {
        let idx = *cursor;
        *cursor += 1;
        match tree {
            Tree::Entry(_) => {}
            Tree::Where { input, quals } => {
                out.push((idx, qual_relids(quals)));
                visit(input, cursor, out);
            }
            Tree::Join { left, right, quals, .. } => {
                out.push((idx, qual_relids(quals)));
                visit(left, cursor, out);
                visit(right, cursor, out);
            }
        }
    }
    let mut out = Vec::new();
    let mut cursor = 0usize;
    visit(tree, &mut cursor, &mut out);
    out
}

fn builtin_eq(q: &BoundExpr) -> Option<(&pgarbor_sql::ir::OpExpr, &BoundExpr, &BoundExpr)> {
    let ExprKind::Op(o) = &q.kind else { return None };
    if o.op.name != "=" || o.op.op >= FIRST_NORMAL_OID {
        return None;
    }
    match o.args.as_slice() {
        [a, b] => Some((o, a, b)),
        _ => None,
    }
}

fn plain_expr_eq(a: &BoundExpr, b: &BoundExpr) -> bool {
    let (a, b) = (strip_relabel(a), strip_relabel(b));
    match (&a.kind, &b.kind) {
        (ExprKind::Column(ca), ExprKind::Column(cb)) => {
            ca.levels_up == cb.levels_up
                && NullSets::entry(ca.rt_index) == NullSets::entry(cb.rt_index)
                && ca.attnum == cb.attnum
        }
        (ExprKind::Op(oa), ExprKind::Op(ob)) => {
            oa.op.op == ob.op.op
                && oa.op.collation == ob.op.collation
                && oa.args.len() == ob.args.len()
                && oa.args.iter().zip(&ob.args).all(|(x, y)| plain_expr_eq(x, y))
        }
        (ExprKind::FuncCall(fa), ExprKind::FuncCall(fb)) => {
            fa.func == fb.func
                && fa.input_collation == fb.input_collation
                && fa.args.len() == fb.args.len()
                && fa.args.iter().zip(&fb.args).all(|(x, y)| plain_expr_eq(x, y))
        }
        _ => a.kind == b.kind,
    }
}

fn entry_expr_mentions(e: &BoundExpr, target: u32) -> bool {
    let mut cols = Vec::new();
    e.collect_columns(0, &mut cols);
    cols.iter().any(|c| NullSets::entry(c.rt_index) == target)
}

fn quals_prove_unique_entry(
    st: &PlannerState,
    table_oid: Oid,
    rt: u32,
    join_quals: &[BoundExpr],
    rhs_quals: &[BoundExpr],
) -> bool {
    let is_col = |e: &BoundExpr, attnum: i16| {
        let e = match &strip_relabel(e).kind {
            ExprKind::Collate(c) => strip_relabel(&c.arg),
            _ => strip_relabel(e),
        };
        matches!(&e.kind, ExprKind::Column(c) if c.levels_up == 0 && NullSets::entry(c.rt_index) == rt && c.attnum == attnum)
    };
    let snap = st.ctx.env.snapshot();
    snap.indexes_of(table_oid).iter().any(|idx| {
        let keys = idx.key_columns();
        idx.unique
            && idx.valid
            && idx.immediate
            && idx.predicate.is_none()
            && !keys.is_empty()
            && keys.iter().all(|k| {
                let Some(attnum) = k.column else { return false };
                let Some(family) = opclass_family(st.ctx.env, k.opclass) else { return false };
                join_quals.iter().chain(rhs_quals).any(|q| {
                    let Some((o, a, b)) = builtin_eq(q) else { return false };
                    if is_volatile(q)
                        || !collations_agree(st, k.collation, o.op.collation)
                        || !equality_families(st, o.op.op).contains(&family)
                    {
                        return false;
                    }
                    (is_col(a, attnum) && !entry_expr_mentions(b, rt))
                        || (is_col(b, attnum) && !entry_expr_mentions(a, rt))
                })
            })
    })
}

#[derive(Default)]
struct SjGroup {
    members: Vec<u32>,
    quals: Vec<BoundExpr>,
}

fn gather_sj_groups(tree: &Tree, group: usize, groups: &mut Vec<SjGroup>) {
    match tree {
        Tree::Entry(rt) => {
            if let Some(here) = groups.get_mut(group) {
                here.members.push(*rt);
            }
        }
        Tree::Where { input, quals } => {
            if let Some(here) = groups.get_mut(group) {
                here.quals.extend(quals.iter().cloned());
            }
            gather_sj_groups(input, group, groups);
        }
        Tree::Join { kind, left, right, quals, .. } => match kind {
            Kind::Inner => {
                if let Some(here) = groups.get_mut(group) {
                    here.quals.extend(quals.iter().cloned());
                }
                gather_sj_groups(left, group, groups);
                gather_sj_groups(right, group, groups);
            }
            Kind::Left | Kind::Semi | Kind::Anti => {
                gather_sj_groups(left, group, groups);
                let next = groups.len();
                groups.push(SjGroup::default());
                gather_sj_groups(right, next, groups);
            }
            Kind::Full => {}
        },
    }
}

fn tree_same_side(tree: &Tree, a: u32, b: u32) -> bool {
    match tree {
        Tree::Entry(_) => true,
        Tree::Where { input, .. } => tree_same_side(input, a, b),
        Tree::Join { kind, left, right, .. } => {
            let (lm, rm) = (members(left), members(right));
            let ok = *kind == Kind::Inner || (lm.has(a) == lm.has(b) && rm.has(a) == rm.has(b));
            ok && tree_same_side(left, a, b) && tree_same_side(right, a, b)
        }
    }
}

fn peel_single_entry(node: &Tree, target: u32, hoisted: &mut Vec<BoundExpr>) -> bool {
    match node {
        Tree::Entry(rt) => *rt == target,
        Tree::Where { input, quals } => {
            if peel_single_entry(input, target, hoisted) {
                hoisted.extend(quals.iter().cloned());
                true
            } else {
                false
            }
        }
        _ => false,
    }
}

fn remove_entry_from_tree(tree: &mut Tree, target: u32, hoisted: &mut Vec<BoundExpr>) -> bool {
    match tree {
        Tree::Entry(_) => false,
        Tree::Where { input, .. } => remove_entry_from_tree(input, target, hoisted),
        Tree::Join { kind, left, right, quals, .. } if *kind == Kind::Inner => {
            let mut peeled = Vec::new();
            let left_hit = peel_single_entry(left, target, &mut peeled);
            let right_hit = !left_hit && peel_single_entry(right, target, &mut peeled);
            if left_hit || right_hit {
                hoisted.extend(peeled);
                hoisted.extend(std::mem::take(quals));
                let kept = if left_hit {
                    std::mem::replace(right.as_mut(), Tree::Entry(0))
                } else {
                    std::mem::replace(left.as_mut(), Tree::Entry(0))
                };
                *tree = kept;
                return true;
            }
            remove_entry_from_tree(left, target, hoisted)
                || remove_entry_from_tree(right, target, hoisted)
        }
        Tree::Join { left, right, .. } => {
            remove_entry_from_tree(left, target, hoisted)
                || remove_entry_from_tree(right, target, hoisted)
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

fn bool_of(op: BoolOp, args: Vec<BoundExpr>) -> BoundExpr {
    BoundExpr::new(ExprKind::Bool(Box::new(BoolExpr { op, args })), TypeId::BOOL)
}

/// Result of PG `transform_MERGE_to_join` describing the join shape and recheck condition.
#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct MergeJoinPlan {
    pub join_type: crate::plan::JoinType,
    pub source_nullable: bool,
    pub target_nullable: bool,
    pub needs_recheck: bool,
    /// Recheck condition above the join (ANDed with `src IS NOT NULL` when `NOT MATCHED BY SOURCE` is present).
    pub recheck_condition: Option<BoundExpr>,
}

/// PG `transform_MERGE_to_join` (`src/backend/optimizer/prep/prepjointree.c`).
///
/// Determines the join type required for a `MERGE` statement (ignoring `DO NOTHING` actions) and
/// constructs the post-join recheck condition with the `src IS NOT NULL` guard needed for non-strict
/// join conditions when `WHEN NOT MATCHED BY SOURCE` actions exist.
#[allow(dead_code)]
pub(crate) fn transform_merge_to_join(m: &BoundMerge) -> MergeJoinPlan {
    let mut have_by_source = false;
    let mut have_by_target = false;
    for w in &m.whens {
        if matches!(w.action, MergeActionKind::DoNothing) {
            continue;
        }
        match w.match_kind {
            MergeMatchKind::Matched => {}
            MergeMatchKind::NotMatchedBySource => have_by_source = true,
            MergeMatchKind::NotMatchedByTarget => have_by_target = true,
        }
    }
    let join_type = match (have_by_source, have_by_target) {
        (true, true) => crate::plan::JoinType::Full,
        (true, false) => crate::plan::JoinType::Left,
        (false, true) => crate::plan::JoinType::Right,
        (false, false) => crate::plan::JoinType::Inner,
    };
    let recheck_condition = if have_by_source {
        let source_rt = match &m.source {
            FromItem::Range(rt) => Some(*rt),
            FromItem::Join(_) => None,
        };
        if let Some(rt) = source_rt {
            let whole = BoundExpr::column(0, rt, 0, TypeId::of(pgarbor_types::oids::RECORD));
            let not_null = BoundExpr::new(
                ExprKind::NullTest(Box::new(NullTest { arg: whole, is_null: false, row_semantics: false })),
                TypeId::BOOL,
            );
            Some(bool_of(BoolOp::And, vec![not_null, m.join_condition.clone()]))
        } else {
            Some(m.join_condition.clone())
        }
    } else {
        None
    };
    MergeJoinPlan {
        join_type,
        source_nullable: have_by_source,
        target_nullable: have_by_target,
        needs_recheck: have_by_source,
        recheck_condition,
    }
}

/// PG `is_simple_values` (`src/backend/optimizer/prep/prepjointree.c`).
///
/// A `VALUES` RTE is simple enough for PG's `pull_up_simple_values` when it has exactly one row,
/// contains no set-returning or volatile functions, and is the sole RTE in its query.
#[allow(dead_code)]
pub(crate) fn is_simple_values(rtable: &[RangeEntry], values: &BoundValues) -> bool {
    rtable.len() == 1 && is_simple_values_row(values)
}

/// Single-row `VALUES` eligibility check used for multi-table and `MERGE` pull-up.
#[allow(dead_code)]
pub(crate) fn is_simple_values_row(values: &BoundValues) -> bool {
    let [row] = values.rows.as_slice() else { return false };
    row.iter().all(|e| !e.contains_srf() && !crate::cte::calls_volatile(e))
}

/// PG `jointree_contains_lateral_outer_refs` (`src/backend/optimizer/prep/prepjointree.c`).
///
/// Returns `true` if any qual under an outer join (or inside an already-restricted subtree)
/// references a relation at `levels_up > 0` outside `safe_upper_varnos`.
#[allow(dead_code)]
pub(crate) fn jointree_contains_lateral_outer_refs(
    item: &FromItem,
    restricted: bool,
    safe_upper_varnos: Relids,
) -> bool {
    match item {
        FromItem::Range(_) => false,
        FromItem::Join(j) => {
            let (restricted, safe) = if j.kind != pgarbor_sql::ir::JoinKind::Inner {
                (true, Relids::EMPTY)
            } else {
                (restricted, safe_upper_varnos)
            };
            if jointree_contains_lateral_outer_refs(&j.left, restricted, safe)
                || jointree_contains_lateral_outer_refs(&j.right, restricted, safe)
            {
                return true;
            }
            if restricted {
                if let Some(quals) = &j.quals {
                    let mut bad = false;
                    quals.any(&mut |e| {
                        if let ExprKind::Column(c) = &e.kind {
                            if c.levels_up == 1 && !safe.has(c.rt_index) {
                                bad = true;
                            }
                        }
                        bad
                    });
                    return bad;
                }
            }
            false
        }
    }
}

/// PG `get_relids_in_jointree` (`src/backend/optimizer/prep/prepjointree.c`).
#[allow(dead_code)]
pub(crate) fn get_relids_in_jointree(tree: &Tree, include_outer_joins: bool, include_inner_joins: bool) -> Relids {
    match tree {
        Tree::Entry(id) => Relids::one(*id),
        Tree::Where { input, .. } => get_relids_in_jointree(input, include_outer_joins, include_inner_joins),
        Tree::Join { kind, left, right, id, .. } => {
            let mut out = get_relids_in_jointree(left, include_outer_joins, include_inner_joins)
                .or(get_relids_in_jointree(right, include_outer_joins, include_inner_joins));
            if *id != 0 {
                if *kind == Kind::Inner {
                    if include_inner_joins {
                        out = out.with(*id);
                    }
                } else if include_outer_joins {
                    out = out.with(*id);
                }
            }
            out
        }
    }
}

/// PG `get_nullingrels` (`src/backend/optimizer/prep/prepjointree.c`).
///
/// For each leaf range-table index in `from`, collects the synthetic outer-join IDs (assigned sequentially
/// from 1 in preorder) that potentially null that RTE.
#[allow(dead_code)]
pub(crate) fn get_nullingrels(from: &[FromItem]) -> std::collections::HashMap<u32, Relids> {
    let mut out = std::collections::HashMap::new();
    let mut next_oj = 1u32;
    for item in from {
        get_nullingrels_recurse(item, Relids::EMPTY, &mut next_oj, &mut out);
    }
    out
}

/// PG `get_nullingrels_recurse`.
fn get_nullingrels_recurse(
    item: &FromItem,
    upper_nullingrels: Relids,
    next_oj: &mut u32,
    out: &mut std::collections::HashMap<u32, Relids>,
) {
    match item {
        FromItem::Range(rt) => {
            out.insert(*rt, upper_nullingrels);
        }
        FromItem::Join(j) => {
            let oj_id = *next_oj;
            *next_oj += 1;
            let local = upper_nullingrels.with(oj_id);
            match j.kind {
                pgarbor_sql::ir::JoinKind::Inner => {
                    get_nullingrels_recurse(&j.left, upper_nullingrels, next_oj, out);
                    get_nullingrels_recurse(&j.right, upper_nullingrels, next_oj, out);
                }
                pgarbor_sql::ir::JoinKind::Left
                | pgarbor_sql::ir::JoinKind::Semi
                | pgarbor_sql::ir::JoinKind::Anti => {
                    get_nullingrels_recurse(&j.left, upper_nullingrels, next_oj, out);
                    get_nullingrels_recurse(&j.right, local, next_oj, out);
                }
                pgarbor_sql::ir::JoinKind::Full => {
                    get_nullingrels_recurse(&j.left, local, next_oj, out);
                    get_nullingrels_recurse(&j.right, local, next_oj, out);
                }
                pgarbor_sql::ir::JoinKind::Right => {
                    get_nullingrels_recurse(&j.left, local, next_oj, out);
                    get_nullingrels_recurse(&j.right, upper_nullingrels, next_oj, out);
                }
            }
        }
    }
}

/// PG `find_dependent_phvs` (`src/backend/optimizer/prep/prepjointree.c`).
///
/// Returns `true` if any `PlaceHolderVar` (`Computed`) in `p` evaluates solely at base relid `varno`.
#[allow(dead_code)]
pub(crate) fn find_dependent_phvs(p: &Problem, varno: u32, baserels: Relids) -> bool {
    let target = Relids::one(varno);
    p.computed.iter().any(|c| c.within.and(baserels) == target)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pgarbor_catalog::model::RelKind;
    use pgarbor_sql::ir::{AccessNeeded, BoundMergeWhen, JoinItem, JoinKind, RangeEntry, RangeKind, TargetTable};
    use pgarbor_types::Datum;

    fn dummy_table() -> TargetTable {
        TargetTable {
            oid: 16384,
            namespace: 2200,
            schema: "public".into(),
            name: "t".into(),
            kind: RelKind::Table,
            columns: Vec::new(),
            checks: Vec::new(),
            wco: Vec::new(),
            check_as: None,
            requires: Vec::new(),
        }
    }

    fn base_merge(whens: Vec<BoundMergeWhen>) -> BoundMerge {
        BoundMerge {
            target: dummy_table(),
            target_rt: 1,
            range_table: vec![
                RangeEntry {
                    alias: "t".into(),
                    written_alias: false,
                    visible: true,
                    kind: RangeKind::Relation {
                        oid: 16384,
                        schema: "public".into(),
                        name: "t".into(),
                        rel_kind: RelKind::Table,
                        only: false,
                        pseudo: None,
                        sample: None,
                    },
                    columns: Vec::new(),
                    lateral: false,
                    access: AccessNeeded::default(),
                },
                RangeEntry {
                    alias: "s".into(),
                    written_alias: false,
                    visible: true,
                    kind: RangeKind::Values {
                        values: BoundValues {
                            rows: vec![vec![BoundExpr::constant(Datum::Int4(1), TypeId::INT4)]],
                            types: vec![TypeId::INT4],
                        },
                    },
                    columns: Vec::new(),
                    lateral: false,
                    access: AccessNeeded::default(),
                },
            ],
            ctes: Vec::new(),
            source: FromItem::Range(2),
            join_condition: BoundExpr::bool_const(true),
            target_quals: Vec::new(),
            whens,
            returning: Vec::new(),
            action_rt: 3,
            old_rt: 4,
            new_rt: 5,
        }
    }

    #[test]
    fn transform_merge_to_join_ignores_do_nothing_and_adds_recheck_guard() {
        let do_nothing = BoundMergeWhen {
            match_kind: MergeMatchKind::NotMatchedBySource,
            condition: None,
            action: MergeActionKind::DoNothing,
        };
        let plan = transform_merge_to_join(&base_merge(vec![do_nothing]));
        assert_eq!(plan.join_type, crate::plan::JoinType::Inner);
        assert!(!plan.needs_recheck);
        assert!(plan.recheck_condition.is_none());

        let del = BoundMergeWhen {
            match_kind: MergeMatchKind::NotMatchedBySource,
            condition: None,
            action: MergeActionKind::Delete,
        };
        let plan = transform_merge_to_join(&base_merge(vec![del]));
        assert_eq!(plan.join_type, crate::plan::JoinType::Left);
        assert!(plan.source_nullable);
        assert!(!plan.target_nullable);
        assert!(plan.needs_recheck);
        assert!(matches!(plan.recheck_condition.as_ref().map(|e| &e.kind), Some(ExprKind::Bool(b)) if b.op == BoolOp::And));
    }

    #[test]
    fn get_nullingrels_and_lateral_outer_refs() {
        let join = FromItem::Join(Box::new(JoinItem {
            kind: JoinKind::Left,
            left: FromItem::Range(1),
            right: FromItem::Range(2),
            quals: Some(BoundExpr::column(1, 9, 1, TypeId::BOOL)),
            using: Vec::new(),
            using_alias: None,
            alias: None,
        }));
        let nulls = get_nullingrels(&[join.clone()]);
        assert_eq!(nulls.get(&1).copied(), Some(Relids::EMPTY));
        assert_eq!(nulls.get(&2).copied(), Some(Relids::one(1)));
        assert!(jointree_contains_lateral_outer_refs(&join, false, Relids::one(9)));
    }

    #[test]
    fn is_simple_values_requires_single_row_and_sole_rte() {
        let one = BoundValues {
            rows: vec![vec![BoundExpr::constant(Datum::Int4(1), TypeId::INT4)]],
            types: vec![TypeId::INT4],
        };
        let two = BoundValues {
            rows: vec![
                vec![BoundExpr::constant(Datum::Int4(1), TypeId::INT4)],
                vec![BoundExpr::constant(Datum::Int4(2), TypeId::INT4)],
            ],
            types: vec![TypeId::INT4],
        };
        let entry = RangeEntry {
            alias: "*VALUES*".into(),
            written_alias: false,
            visible: true,
            kind: RangeKind::Values { values: one.clone() },
            columns: Vec::new(),
            lateral: false,
            access: AccessNeeded::default(),
        };
        assert!(is_simple_values(&[entry.clone()], &one));
        assert!(!is_simple_values(&[entry.clone(), entry], &one));
        assert!(!is_simple_values_row(&two));
    }

    #[test]
    fn entry_table_accepts_sample_scan_when_not_preplanned() {
        let table = TableRef {
            oid: 16385,
            schema: "public".into(),
            name: "prt1".into(),
            alias: "t2".into(),
            ncols: 1,
            col_types: vec![TypeId::INT4],
            check_as: None,
            select_cols: Vec::new(),
            select_acl: None,
        };
        let sample = pgarbor_sql::ir::TableSample {
            method: pgarbor_sql::ir::SampleMethod::System,
            percent: BoundExpr::constant(Datum::Float4(10.0), TypeId::FLOAT4),
            repeatable: None,
        };
        let entry = Entry {
            plan: LogicalPlan {
                node: LogicalNode::Scan(Box::new(crate::logical::LogicalScan {
                    rt_index: 2,
                    source: ScanSource::Sample { table: table.clone(), sample: Box::new(sample) },
                    quals: Vec::new(),
                    policies: Vec::new(),
                    with_rowid: false,
                    system: Vec::new(),
                    reads: None,
                })),
                vars: Vec::new(),
                out: Vec::new(),
                rels: vec![2],
                level: 0,
            },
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
            inherits: true,
        };
        assert_eq!(entry.table().map(|t| t.oid), Some(16385));
    }

    #[test]
    fn drop_redundant_nullability_quals_strips_forced_null_above_antijoin() -> Result<()> {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let mut nulls = NullSets::new();
        let t2_nulled_by_1 = nulls.index(2, Relids::one(1));
        let t3_nulled_by_1_2 = nulls.index(3, Relids::one(1).with(2));
        let p = Problem {
            level: 0,
            entries: Vec::new(),
            nulls,
            base: Relids::one(1).with(2).with(3),
            outer: Relids::EMPTY,
            specials: Vec::new(),
            fixed: Relids::EMPTY,
            clauses: Vec::new(),
            domains: Vec::new(),
            classes: Default::default(),
            ops: Default::default(),
            computed: Vec::new(),
            join_scopes: Vec::new(),
            seen: Default::default(),
            needed: Default::default(),
            needed_order: Vec::new(),
            security: 0,
            last_serial: 0,
            waiting: [Vec::new(), Vec::new(), Vec::new()],
            limits: (0, 0),
            shares: None,
            view: None,
        };
        let is_null = |rt: u32| {
            BoundExpr::new(
                ExprKind::NullTest(Box::new(NullTest {
                    arg: BoundExpr::column(0, rt, 1, TypeId::INT4),
                    is_null: true,
                    row_semantics: false,
                })),
                TypeId::BOOL,
            )
        };
        let mut tree = Tree::Where {
            input: Box::new(Tree::Join {
                kind: Kind::Anti,
                left: Box::new(Tree::Entry(1)),
                right: Box::new(Tree::Join {
                    kind: Kind::Left,
                    left: Box::new(Tree::Entry(2)),
                    right: Box::new(Tree::Entry(3)),
                    quals: Vec::new(),
                    id: 2,
                    list: None,
                }),
                quals: Vec::new(),
                id: 1,
                list: None,
            }),
            quals: vec![is_null(t2_nulled_by_1), is_null(t3_nulled_by_1_2)],
        };
        let _ = env;
        let anti = collect_anti_ids(&tree);
        assert_eq!(anti, Relids::one(1));
        p.drop_redundant_nullability_quals(&mut tree, anti);
        assert!(matches!(tree, Tree::Join { kind: Kind::Anti, id: 1, .. }));
        Ok(())
    }

    fn make_eq(env: &pgarbor_catalog::CatalogEnv, l: BoundExpr, r: BoundExpr) -> BoundExpr {
        let op = crate::index::op_ref(env, 96, 0).expect("int4eq");
        BoundExpr::new(
            ExprKind::Op(Box::new(pgarbor_sql::ir::OpExpr { op, args: vec![l, r] })),
            TypeId::BOOL,
        )
    }

    #[test]
    fn reduce_outer_joins_reduces_nested_left_joins_and_strips_nulls() -> Result<()> {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let mut nulls = NullSets::new();
        let t3_n1 = nulls.index(3, Relids::one(1));
        let t5_n2 = nulls.index(5, Relids::one(2));
        let mut p = Problem {
            level: 0,
            entries: Vec::new(),
            nulls,
            base: Relids::one(2).with(3).with(4).with(5),
            outer: Relids::EMPTY,
            specials: Vec::new(),
            fixed: Relids::EMPTY,
            clauses: Vec::new(),
            domains: Vec::new(),
            classes: Default::default(),
            ops: Default::default(),
            computed: Vec::new(),
            join_scopes: vec![
                (Relids::one(2).with(3), 1),
                (Relids::one(4).with(5), 2),
                (Relids::one(2).with(3).with(4).with(5), 3),
            ],
            seen: Default::default(),
            needed: Default::default(),
            needed_order: Vec::new(),
            security: 0,
            last_serial: 0,
            waiting: [Vec::new(), Vec::new(), Vec::new()],
            limits: (0, 0),
            shares: None,
            view: None,
        };
        // (t2 LJ_1 t3) LJ_3 (t4 LJ_2 t5 ON t4.c2 = t5.c1) ON t3.c2 = t5.c1
        // mirrors join.out:3342; the outer LEFT JOIN's ON qual is strict on t5, reducing LJ_2 to INNER.
        let inner_rhs = Tree::Join {
            kind: Kind::Left,
            left: Box::new(Tree::Entry(4)),
            right: Box::new(Tree::Entry(5)),
            quals: vec![make_eq(
                &env,
                BoundExpr::column(0, 4, 2, TypeId::INT4),
                BoundExpr::column(0, 5, 1, TypeId::INT4),
            )],
            id: 2,
            list: None,
        };
        let lhs = Tree::Join {
            kind: Kind::Left,
            left: Box::new(Tree::Entry(2)),
            right: Box::new(Tree::Entry(3)),
            quals: vec![make_eq(
                &env,
                BoundExpr::column(0, 2, 3, TypeId::INT4),
                BoundExpr::column(0, 3, 1, TypeId::INT4),
            )],
            id: 1,
            list: None,
        };
        let mut tree = Tree::Join {
            kind: Kind::Left,
            left: Box::new(lhs),
            right: Box::new(inner_rhs),
            quals: vec![make_eq(
                &env,
                BoundExpr::column(0, t3_n1, 2, TypeId::INT4),
                BoundExpr::column(0, t5_n2, 1, TypeId::INT4),
            )],
            id: 3,
            list: None,
        };
        let mut visible = Visible::from([(2, Relids::EMPTY), (3, Relids::one(1).with(3)), (4, Relids::one(3)), (5, Relids::one(2).with(3))]);
        let (inner_reduced, partial_reduced) = p.reduce_outer_joins(&mut tree)?;
        assert_eq!(inner_reduced, Relids::one(2));
        assert!(partial_reduced.is_empty());
        p.strip_reduced_nulls(&mut tree, &mut visible, inner_reduced, &partial_reduced)?;
        assert_eq!(visible.get(&5).copied(), Some(Relids::one(3)));
        assert!(!p.join_scopes.iter().any(|(_, jid)| *jid == 2));
        match &tree {
            Tree::Join { kind: Kind::Left, left, right, quals, id: 3, .. } => {
                assert!(matches!(left.as_ref(), Tree::Join { kind: Kind::Left, id: 1, .. }));
                assert!(matches!(right.as_ref(), Tree::Join { kind: Kind::Inner, id: 0, .. }));
                let mut cols = Vec::new();
                quals[0].collect_columns(0, &mut cols);
                assert_eq!(p.nulls.joins(cols[1].rt_index), Relids::EMPTY);
            }
            other => panic!("unexpected tree after reduction: {other:?}"),
        }
        Ok(())
    }

    #[test]
    fn reduce_outer_joins_reduces_left_to_anti_via_pushed_down_rhs_qual() -> Result<()> {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let mut nulls = NullSets::new();
        let t2_n1 = nulls.index(2, Relids::one(1));
        let p = Problem {
            level: 0,
            entries: Vec::new(),
            nulls,
            base: Relids::one(1).with(2),
            outer: Relids::EMPTY,
            specials: Vec::new(),
            fixed: Relids::EMPTY,
            clauses: Vec::new(),
            domains: Vec::new(),
            classes: Default::default(),
            ops: Default::default(),
            computed: Vec::new(),
            join_scopes: vec![(Relids::one(1).with(2), 1)],
            seen: Default::default(),
            needed: Default::default(),
            needed_order: Vec::new(),
            security: 0,
            last_serial: 0,
            waiting: [Vec::new(), Vec::new(), Vec::new()],
            limits: (0, 0),
            shares: None,
            view: None,
        };
        // Mirrors join.out:11457: `t1 LEFT JOIN t2 ON t2.a = 1 WHERE t2.a IS NULL`
        // after `t2.a = 1` has been pushed down into `t2`.
        let mut tree = Tree::Where {
            input: Box::new(Tree::Join {
                kind: Kind::Left,
                left: Box::new(Tree::Entry(1)),
                right: Box::new(Tree::Where {
                    input: Box::new(Tree::Entry(2)),
                    quals: vec![make_eq(
                        &env,
                        BoundExpr::column(0, 2, 1, TypeId::INT4),
                        BoundExpr::constant(Datum::Int4(1), TypeId::INT4),
                    )],
                }),
                quals: Vec::new(),
                id: 1,
                list: None,
            }),
            quals: vec![BoundExpr::new(
                ExprKind::NullTest(Box::new(NullTest {
                    arg: BoundExpr::column(0, t2_n1, 1, TypeId::INT4),
                    is_null: true,
                    row_semantics: false,
                })),
                TypeId::BOOL,
            )],
        };
        let (inner_reduced, partial_reduced) = p.reduce_outer_joins(&mut tree)?;
        assert!(inner_reduced.is_empty());
        assert!(partial_reduced.is_empty());
        let anti = collect_anti_ids(&tree);
        assert_eq!(anti, Relids::one(1));
        p.drop_redundant_nullability_quals(&mut tree, anti);
        assert!(matches!(tree, Tree::Join { kind: Kind::Anti, id: 1, .. }));
        Ok(())
    }

    #[test]
    fn reduce_outer_joins_reduces_left_via_any_subplan_testexpr() -> Result<()> {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let mut nulls = NullSets::new();
        let b_n1 = nulls.index(2, Relids::one(1));
        let p = Problem {
            level: 0,
            entries: Vec::new(),
            nulls,
            base: Relids::one(1).with(2),
            outer: Relids::EMPTY,
            specials: Vec::new(),
            fixed: Relids::EMPTY,
            clauses: Vec::new(),
            domains: Vec::new(),
            classes: Default::default(),
            ops: Default::default(),
            computed: Vec::new(),
            join_scopes: vec![(Relids::one(1).with(2), 1)],
            seen: Default::default(),
            needed: Default::default(),
            needed_order: Vec::new(),
            security: 0,
            last_serial: 0,
            waiting: [Vec::new(), Vec::new(), Vec::new()],
            limits: (0, 0),
            shares: None,
            view: None,
        };
        // Mirrors join.out:6631: strict column in ANY SubPlan Row testexpr (even alongside volatile random())
        // reduces LEFT JOIN to INNER.
        let eq_op = crate::index::op_ref(&env, 96, 0).expect("int4eq");
        let test = BoundExpr::new(
            ExprKind::Row(Box::new(pgarbor_sql::ir::RowExpr {
                args: vec![
                    BoundExpr::column(0, b_n1, 2, TypeId::INT4),
                    BoundExpr::bool_const(true),
                ],
                names: Vec::new(),
                explicit_cast: false,
                join_alias: None,
                version: None,
            })),
            TypeId::of(0),
        );
        let sp = BoundExpr::new(
            ExprKind::SubPlan(Box::new(pgarbor_sql::ir::SubPlanRef {
                plan_id: 0,
                kind: SubLinkKind::Any,
                test: Some(Box::new(test)),
                ops: vec![eq_op.clone(), eq_op],
                eq_ops: Vec::new(),
                use_hash: false,
                unknown_eq_false: false,
                args: Vec::new(),
            })),
            TypeId::BOOL,
        );
        let mut tree = Tree::Where {
            input: Box::new(Tree::Join {
                kind: Kind::Left,
                left: Box::new(Tree::Entry(1)),
                right: Box::new(Tree::Entry(2)),
                quals: Vec::new(),
                id: 1,
                list: None,
            }),
            quals: vec![sp],
        };
        let (inner_reduced, partial_reduced) = p.reduce_outer_joins(&mut tree)?;
        assert_eq!(inner_reduced, Relids::one(1));
        assert!(partial_reduced.is_empty());
        assert!(matches!(tree, Tree::Where { input, .. } if matches!(input.as_ref(), Tree::Join { kind: Kind::Inner, id: 0, .. })));
        Ok(())
    }

    #[test]
    fn reduce_outer_joins_reduces_full_join_to_left_and_swaps_for_right() -> Result<()> {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let mut nulls = NullSets::new();
        let b_n1 = nulls.index(2, Relids::one(1));
        let mut p = Problem {
            level: 0,
            entries: Vec::new(),
            nulls,
            base: Relids::one(1).with(2),
            outer: Relids::EMPTY,
            specials: Vec::new(),
            fixed: Relids::EMPTY,
            clauses: Vec::new(),
            domains: Vec::new(),
            classes: Default::default(),
            ops: Default::default(),
            computed: Vec::new(),
            join_scopes: vec![(Relids::one(1).with(2), 1)],
            seen: Default::default(),
            needed: Default::default(),
            needed_order: Vec::new(),
            security: 0,
            last_serial: 0,
            waiting: [Vec::new(), Vec::new(), Vec::new()],
            limits: (0, 0),
            shares: None,
            view: None,
        };
        let mut tree = Tree::Where {
            input: Box::new(Tree::Join {
                kind: Kind::Full,
                left: Box::new(Tree::Entry(1)),
                right: Box::new(Tree::Entry(2)),
                quals: Vec::new(),
                id: 1,
                list: None,
            }),
            quals: vec![make_eq(
                &env,
                BoundExpr::column(0, b_n1, 1, TypeId::INT4),
                BoundExpr::constant(Datum::Int4(5), TypeId::INT4),
            )],
        };
        let mut visible = Visible::from([(1, Relids::one(1)), (2, Relids::one(1))]);
        let (inner_reduced, partial_reduced) = p.reduce_outer_joins(&mut tree)?;
        assert!(inner_reduced.is_empty());
        assert_eq!(partial_reduced, vec![(1, Relids::one(2))]);
        p.strip_reduced_nulls(&mut tree, &mut visible, inner_reduced, &partial_reduced)?;
        assert_eq!(visible.get(&1).copied(), Some(Relids::one(1)));
        assert_eq!(visible.get(&2).copied(), Some(Relids::EMPTY));
        match &tree {
            Tree::Where { input, .. } => match input.as_ref() {
                Tree::Join { kind: Kind::Left, left, right, id: 1, .. } => {
                    assert!(matches!(left.as_ref(), Tree::Entry(2)));
                    assert!(matches!(right.as_ref(), Tree::Entry(1)));
                }
                other => panic!("expected swapped left join, got {other:?}"),
            },
            other => panic!("unexpected tree: {other:?}"),
        }
        Ok(())
    }

    #[test]
    fn null_unread_in_tableless_replaces_deferred_outer_col_and_keeps_needed() {
        use crate::plan::{LimitNode, NodeKind, OutCol, ProjectNode, ResultNode};
        let outer1 = BoundExpr::column(1, 1, 1, TypeId::INT4);
        let outer2 = BoundExpr::column(1, 1, 2, TypeId::INT8);
        let one_row = PlanNode::new(
            NodeKind::Result(ResultNode { exprs: Vec::new(), one_time_filter: None, unscanned: Vec::new() }),
            Vec::new(),
        );
        let out = vec![
            OutCol { name: "a".into(), ty: TypeId::INT4 },
            OutCol { name: "b".into(), ty: TypeId::INT8 },
        ];
        let mut proj = PlanNode::new(
            NodeKind::Project(Box::new(ProjectNode::new(one_row, vec![outer1.clone(), outer2.clone()]))),
            out.clone(),
        );
        proj.vars = vec![outer1.clone(), outer2.clone()];
        let mut limit = PlanNode::new(
            NodeKind::Limit(Box::new(LimitNode {
                input: proj,
                count: Some(BoundExpr::constant(Datum::Int8(1), TypeId::INT8)),
                offset: None,
                with_ties: false,
                ties_keys: Vec::new(),
            })),
            out,
        );
        limit.vars = vec![outer1.clone(), outer2.clone()];
        let mut needed = std::collections::HashMap::new();
        needed.insert((2u32, 2i16), Relids::one(3));
        let nulled = null_unread_in_tableless(&mut limit, 2, &needed);
        assert_eq!(nulled, vec![(0, BoundExpr::null(TypeId::INT4))]);
        assert_eq!(limit.vars, vec![BoundExpr::null(TypeId::INT4), outer2.clone()]);
        let NodeKind::Limit(l) = &limit.kind else { unreachable!() };
        let NodeKind::Project(p) = &l.input.kind else { unreachable!() };
        assert_eq!(p.exprs, vec![BoundExpr::null(TypeId::INT4), outer2]);
    }
}
