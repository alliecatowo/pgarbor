//! Unique and join plan creation (nested loop, hash join, merge join) and limit plan construction.

use pgarbor_catalog::index_am::default_opclass;
use pgarbor_catalog::model::IndexMethod;
use pgarbor_common::{Oid, PgError, Result};
use pgarbor_sql::ir::{BoundExpr, CastExpr, CoercionForm, ExprKind, OpRef};
use pgarbor_sql::predicate::strip_relabel;
use pgarbor_types::cast::lookup::plan_cast;
use pgarbor_types::cast::CastContext;
use pgarbor_types::join_key::join_key_type;
use pgarbor_types::TypeId;

use super::super::initsplan::UniqueBy;
use super::super::pathnodes::{HashPath, JoinPath, JoinType, MergePath, Path, PlannerInfo, UniqueMethod};
use super::super::relids::Relids;
use super::{common_key_type, estimate};
use crate::context::PlannerState;
use crate::plan::{
    AggStrategy, AggregateNode, DistinctNode, DistinctStrategy, Estimate, FilterNode, HashJoinNode, LimitNode, MaterializeNode, MergeJoinNode, MergeKey,
    NestedLoopNode, NodeKind, OutCol, PlanNode, ProjectNode, SortKeySpec, SortNode,
};
use crate::pushdown::is_volatile;

impl PlannerInfo {
    /// PG `create_unique_plan`.
    pub(super) fn create_unique_plan(&mut self, st: &mut PlannerState, mut input: PlanNode, by: &UniqueBy, how: UniqueMethod, best_path: &Path) -> Result<PlanNode> {
        let mut exprs = Vec::with_capacity(by.exprs.len());
        for e in &by.exprs {
            exprs.push(self.p.in_view(e)?);
        }
        match how {
            UniqueMethod::Noop => Ok(input),
            // The columns a key only renames the type of are returned as they are (PG's plan does), as what is above
            // can read them. Columns inside another expression are kept by the other way of doing this.
            UniqueMethod::Hash if exprs.iter().all(|e| matches!(renamed_column(st, e.clone()).kind, ExprKind::Column(_))) => {
                let mut group_keys: Vec<BoundExpr> = Vec::new();
                let mut key_raws: Vec<BoundExpr> = Vec::new();
                for (raw, e) in by.exprs.iter().zip(exprs) {
                    let key = renamed_column(st, e);
                    if !group_keys.contains(&key) {
                        group_keys.push(key);
                        key_raws.push(raw.clone());
                    }
                }
                // `by.same` expressions are equivalent to an existing `group_key` (or constant) in the same
                // equivalence class: project them from a hidden `Project` above `HashAggregate` instead of adding
                // redundant (or compound) entries to `Group Key`. Fall back to `group_keys` if no provably equal
                // same-type deterministic representative exists.
                let mut extra_same: Vec<(BoundExpr, BoundExpr, OutCol)> = Vec::new();
                for raw in &by.same {
                    let same_view = self.p.in_view(raw)?;
                    let same_var = renamed_column(st, same_view);
                    if group_keys.contains(&same_var) || extra_same.iter().any(|(_, v, _)| v == &same_var) {
                        continue;
                    }
                    let same_out = name_of(&input, &same_var);
                    let deterministic = |coll: Oid| {
                        coll == 0 || st.ctx.env.collation_info(coll).is_none_or(|c| c.deterministic)
                    };
                    let mut rep: Option<BoundExpr> = None;
                    let same_bare = strip_relabel(raw);
                    for (_, class) in self.p.classes.each() {
                        if !deterministic(class.collation) {
                            continue;
                        }
                        if !class.members.iter().any(|m| strip_relabel(&m.expr) == same_bare) {
                            continue;
                        }
                        if let Some((idx, _)) = key_raws.iter().enumerate().find(|(i, kr)| {
                            group_keys[*i].ty == same_var.ty
                                && class.members.iter().any(|m| strip_relabel(&m.expr) == strip_relabel(kr))
                        }) {
                            rep = Some(group_keys[idx].clone());
                            break;
                        }
                        if let Some(m) = class.members.iter().find(|m| {
                            m.constant
                                && m.domain == 0
                                && matches!(m.expr.kind, ExprKind::Const(_))
                                && !m.expr.is_null_const()
                                && m.expr.ty == same_var.ty
                        }) {
                            rep = Some(m.expr.clone());
                            break;
                        }
                    }
                    match rep {
                        Some(proj_expr) => extra_same.push((proj_expr, same_var, same_out)),
                        None => {
                            group_keys.push(same_var);
                            key_raws.push(raw.clone());
                        }
                    }
                }
                let out: Vec<OutCol> = group_keys.iter().map(|e| name_of(&input, e)).collect();
                let vars = group_keys.clone();
                let kind = AggregateNode {
                    split: Default::default(),
                    strategy: AggStrategy::Hashed,
                    input,
                    group_keys,
                    aggs: Vec::new(),
                    grouping_sets: None,
                    rollups: Vec::new(),
                    dependent: Vec::new(),
                    key_order: Vec::new(),
                    expected_groups: vec![best_path.rows],
                    having: None,
                };
                let mut node = st.new_node(NodeKind::Aggregate(Box::new(kind)), out);
                (node.vars, node.est) = (vars, estimate(best_path));
                if extra_same.is_empty() {
                    Ok(node)
                } else {
                    let mut proj_exprs = node.vars.clone();
                    let mut proj_vars = node.vars.clone();
                    let mut proj_out = node.out.clone();
                    for (pe, ve, oc) in extra_same {
                        proj_exprs.push(pe);
                        proj_vars.push(ve);
                        proj_out.push(oc);
                    }
                    let est = node.est;
                    let mut proj = st.new_node(NodeKind::Project(Box::new(ProjectNode::new(node, proj_exprs))), proj_out);
                    (proj.vars, proj.est) = (proj_vars, est);
                    Ok(proj)
                }
            }
            // The columns below an expression are those of some row with that value, as conditions above may read them.
            UniqueMethod::Hash | UniqueMethod::Sort => {
                let missing: Vec<BoundExpr> = exprs.iter().filter(|e| !input.vars.contains(e)).cloned().collect();
                if !missing.is_empty() {
                    let (mut vars, mut out) = (input.vars.clone(), input.out.clone());
                    out.extend(missing.iter().map(|e| name_of(&input, e)));
                    vars.extend(missing);
                    let est = input.est;
                    input = st.new_node(NodeKind::Project(Box::new(ProjectNode::new(input, vars.clone()))), out);
                    (input.vars, input.est) = (vars, est);
                }
                let mut key_slots = Vec::with_capacity(exprs.len());
                for e in &exprs {
                    let slot = input.vars.iter().position(|v| v == e).ok_or_else(|| PgError::internal("a column to make unique is missing"))?;
                    key_slots.push(slot as u32);
                }
                let spec = |e: &BoundExpr| SortKeySpec { expr: e.clone(), descending: false, nulls_first: false, collation: e.collation, using_op: None };
                let collations = exprs.iter().map(|e| e.collation).collect();
                let strategy = if how == UniqueMethod::Hash { DistinctStrategy::Hashed } else { DistinctStrategy::Sorted };
                if strategy == DistinctStrategy::Sorted {
                    let est = input.est;
                    let (_, cost) = self.cost_sort(st, 0, est.total_cost, est.rows, f64::from(est.width), -1.0);
                    input = sorted(st, input, exprs.iter().map(spec).collect(), 0, Estimate { startup_cost: cost.startup, total_cost: cost.total, ..est });
                }
                Ok(over(st, input, estimate(best_path), |input| NodeKind::Distinct(Box::new(DistinctNode { strategy, input, key_slots, collations }))))
            }
        }
    }

    /// Record PG `joinrel->reltarget->exprs` column order for `EXPLAIN (VERBOSE)` output ordering.
    fn note_join_target_order(&self, st: &mut PlannerState, best_path: &Path) {
        if st.ctx.options.for_explain && st.ctx.options.verbose {
            let order = &self.rels[best_path.parent].target_order;
            if !order.is_empty() {
                let rts: Vec<u32> = best_path.relids.and(self.p.base).iter().collect();
                st.join_target_orders.entry((self.p.level, rts)).or_insert_with(|| order.clone());
            }
        }
    }

    /// `extract_actual_join_clauses`: the conditions that decide about partners, and those on the joined rows, but for the
    /// `keys` of the join.
    fn split(&self, join: &JoinPath, joinrel: Relids, keys: &[usize]) -> Result<(Vec<BoundExpr>, Vec<BoundExpr>)> {
        self.split_with_vars(join, joinrel, keys, &[], None)
    }

    /// Find an earlier plain-Var EC member in `ec_id` of the same type that is actually present in
    /// `side_vars` (matching PG `generate_join_implied_equalities_normal` when an earlier member
    /// from a uniqueified semijoin RHS survives into the join input, e.g. `join:9273`).
    fn earlier_ec_member(&self, ec_id: usize, arg: &BoundExpr, side_relids: Relids, side_vars: &[BoundExpr]) -> Option<BoundExpr> {
        let bare = strip_relabel(arg);
        let ExprKind::Column(c) = &bare.kind else { return None };
        let rt = super::super::relids::NullSets::entry(c.rt_index);
        if self.p.computed(rt, c.attnum).is_some() {
            return None;
        }
        let class = self.p.classes.get(ec_id);
        let cur_idx = class.members.iter().position(|m| {
            !m.constant && m.ty == arg.ty.oid && strip_relabel(&m.expr) == bare
        })?;
        for m in &class.members[..cur_idx] {
            if m.constant
                || m.ty != arg.ty.oid
                || !m.relids.within(side_relids)
                || !m.relids.and(self.p.outer).is_empty()
            {
                continue;
            }
            let Ok(plain) = self.p.plain(&m.expr) else { continue };
            let bare_m = strip_relabel(&plain);
            let ExprKind::Column(mc) = &bare_m.kind else { continue };
            if self.p.computed(mc.rt_index, mc.attnum).is_some() {
                continue;
            }
            if side_vars.iter().any(|v| strip_relabel(v) == bare_m) {
                return Some(plain);
            }
        }
        None
    }

    fn split_with_vars(
        &self,
        join: &JoinPath,
        joinrel: Relids,
        keys: &[usize],
        outer_vars: &[BoundExpr],
        side_vars: Option<(&[BoundExpr], &[BoundExpr])>,
    ) -> Result<(Vec<BoundExpr>, Vec<BoundExpr>)> {
        let (mut joinclauses, mut otherclauses) = (Vec::new(), Vec::new());
        // One with only a part of its members here has the others as outer rows.
        // A PHV already placed into `outer_vars` (e.g. as a NestLoopParam) can be referenced directly.
        let there = |c: &super::super::placeholder::Computed| {
            !c.at.meets(joinrel)
                || c.at.within(join.outer.relids)
                || c.at.within(join.inner.relids)
                || outer_vars.iter().any(|v| matches!(&v.kind, ExprKind::Column(col) if col.levels_up == 0 && col.rt_index == c.entry && col.attnum == c.attnum))
        };
        for id in join.joinrestrictinfo.iter().filter(|id| !keys.contains(id)) {
            let c = &self.p.clauses[*id];
            let mut e = self.p.spread(&c.expr, &there)?;
            e = if self.p.view.is_some() { self.p.in_view(&e)? } else { e };
            if let (Some(ec_id), Some((ovars, ivars))) = (c.made_for, side_vars)
                && c.hashes
                && let ExprKind::Op(ref mut op_expr) = e.kind
                && op_expr.args.len() == 2
            {
                for arg in &mut op_expr.args {
                    let arg_relids = self.p.relids(arg);
                    if arg_relids.within(join.outer.relids) {
                        if let Some(better) = self.earlier_ec_member(ec_id, arg, join.outer.relids, ovars) {
                            *arg = better;
                        }
                    } else if arg_relids.within(join.inner.relids)
                        && let Some(better) = self.earlier_ec_member(ec_id, arg, join.inner.relids, ivars) {
                            *arg = better;
                        }
                }
            }
            if matches!(&e.kind, ExprKind::Const(pgarbor_types::Datum::Bool(true))) {
                continue;
            }
            let to = if join.jointype.is_outer_join() && c.filters_in(joinrel) { &mut otherclauses } else { &mut joinclauses };
            // PG keeps `has_clone` / `is_clone` copies of postponed OJ quals (`join:6369`).
            if is_volatile(&e) || c.has_clone || c.is_clone || !to.contains(&e) {
                to.push(e);
            }
        }
        Ok((joinclauses, otherclauses))
    }

    /// The columns an antijoin made of a left join gives as NULL above it: those of the side that has no partner. An
    /// antijoin written as `NOT EXISTS` has none that are read.
    fn padding(&self, join: &JoinPath, joinrel: Relids, outer: &PlanNode, inner: &PlanNode) -> Option<(Vec<BoundExpr>, Vec<OutCol>)> {
        let (kept, gone, node) = match join.jointype {
            JoinType::Anti => (&join.outer, &join.inner, inner),
            JoinType::RightAnti => (&join.inner, &join.outer, outer),
            _ => return None,
        };
        self.p.is_left_join_anti(joinrel, kept.relids, gone.relids).then(|| (node.vars.clone(), node.out.clone()))
    }

    #[allow(clippy::type_complexity)]
    fn finish(&self, st: &PlannerState, kind: NodeKind, layout: (Vec<BoundExpr>, Vec<OutCol>), padding: Option<(Vec<BoundExpr>, Vec<OutCol>)>, above: Vec<BoundExpr>, best_path: &Path) -> PlanNode {
        let mut node = st.new_node(kind, layout.1);
        (node.vars, node.est) = (layout.0, estimate(best_path));
        self.finish_node(st, node, padding, above)
    }

    #[allow(clippy::type_complexity)]
    fn finish_node(&self, st: &PlannerState, mut node: PlanNode, padding: Option<(Vec<BoundExpr>, Vec<OutCol>)>, above: Vec<BoundExpr>) -> PlanNode {
        if let Some((vars, out)) = padding {
            let mut exprs: Vec<BoundExpr> = node.out.iter().enumerate().map(|(i, c)| BoundExpr::input_ref(i as u32, c.ty)).collect();
            exprs.extend(out.iter().map(|c| BoundExpr::null(c.ty)));
            let (mut all_vars, mut all_out, est) = (node.vars.clone(), node.out.clone(), node.est);
            all_vars.extend(vars);
            all_out.extend(out);
            node = st.new_node(NodeKind::Project(Box::new(ProjectNode::new(node, exprs))), all_out);
            (node.vars, node.est) = (all_vars, est);
        }
        let Some(predicate) = crate::qual_order::filter(st, above) else { return node };
        let est = node.est;
        over(st, node, est, |input| NodeKind::Filter(Box::new(FilterNode { input, predicate, gate: false })))
    }

    /// The plans of both sides. What a `Gather` has to know of a join is what it has to know of the outer side, and of the
    /// inner side too if that is shared.
    fn sides(&mut self, st: &mut PlannerState, join: &JoinPath, shared: bool) -> Result<(PlanNode, PlanNode)> {
        let outer = self.create_plan_recurse(st, &join.outer)?;
        let mut below = std::mem::take(&mut st.below);
        let inner = self.create_plan_recurse(st, &join.inner)?;
        if shared {
            let mut scans = Vec::new();
            outer.driving_scans(&mut scans);
            below.serial.extend(st.below.serial.iter().map(|at| at + scans.len()));
            below.append_aware |= st.below.append_aware;
        }
        st.below = below;
        Ok((outer, inner))
    }

    /// PG `create_nestloop_plan`.
    pub(super) fn create_nestloop_plan(&mut self, st: &mut PlannerState, join: &JoinPath, best_path: &Path) -> Result<PlanNode> {
        self.note_join_target_order(st, best_path);
        let (mut outer, mut inner) = self.sides(st, join, false)?;
        super::super::allpaths::simplify_never_null_gates(&self.p, &mut inner);
        // PG `replace_nestloop_params`, `identify_current_nestloop_params`.
        let (mut params, mut parts) = (Vec::new(), Vec::new());
        if join.inner.required_outer.meets(join.outer.relids) {
            let mut rels = self.p.rts_of(join.outer.relids);
            // The rest of what a value is computed from can be the outer rows of a loop around this one.
            parts = self.p.computed_between(join.outer.relids, best_path.required_outer);
            rels.extend(parts.iter().map(|c| c.entry));
            // Compound outer expressions whose base columns are not individually projected by `outer`
            // (e.g. an EC expression projected from `HashAggregate`) must be passed as whole parameters.
            let outer_exprs: Vec<BoundExpr> = outer
                .vars
                .iter()
                .filter(|v| !matches!(v.kind, ExprKind::Column(_) | ExprKind::Const(_)))
                .filter(|v| {
                    let mut cols = Vec::new();
                    v.collect_columns(0, &mut cols);
                    !cols.is_empty()
                        && cols.iter().any(|c| {
                            !outer.vars.iter().any(|ov| {
                                matches!(&ov.kind, ExprKind::Column(oc) if oc.levels_up == 0 && oc.rt_index == c.rt_index && oc.attnum == c.attnum)
                            })
                        })
                })
                .cloned()
                .collect();
            crate::join::rewrite_nestloop_params(st, &mut inner, 0, self.p.level, &rels, &outer_exprs, &mut params)?;
        }
        // PG `createplan.c:4489-4543`: nestloop parameter PHVs that are not already in `outer`'s
        // targetlist must be added to `outer` (inserting a visible `Result` over non-projecting
        // nodes like `Append`).
        let there = |c: &super::super::placeholder::Computed| !parts.iter().any(|p| (p.entry, p.attnum) == (c.entry, c.attnum));
        let mut missing_phvs: Vec<(BoundExpr, BoundExpr, pgarbor_types::TypeId)> = Vec::new();
        let mut inner_params = Vec::with_capacity(params.len());
        for (expr, ty) in params {
            let e = match &expr.kind {
                ExprKind::Column(c) => {
                    let mapped = match parts.iter().find(|p| (p.entry, p.attnum) == (c.rt_index, c.attnum)) {
                        Some(p) => {
                            let col = BoundExpr::new(ExprKind::Column(*c), ty).collated(p.expr.collation);
                            if !outer.vars.contains(&col) && !missing_phvs.iter().any(|(mc, _, _)| *mc == col) {
                                let rhs = self.p.spread(&p.expr, &there)?;
                                let rhs = if self.p.view.is_some() { self.p.in_view(&rhs)? } else { rhs };
                                missing_phvs.push((col.clone(), rhs, p.expr.ty));
                            }
                            col
                        }
                        None => BoundExpr::new(ExprKind::Column(*c), ty),
                    };
                    match &self.p.view {
                        Some((_, child)) => child.adjust(mapped)?,
                        None => mapped,
                    }
                }
                _ => expr,
            };
            inner_params.push(e);
        }
        let mut missing_phv_cols: Vec<BoundExpr> = Vec::new();
        if !missing_phvs.is_empty() {
            let (mut vars, mut out, mut exprs) = (outer.vars.clone(), outer.out.clone(), outer.vars.clone());
            for (col, rhs, ty) in missing_phvs {
                missing_phv_cols.push(col.clone());
                vars.push(col);
                exprs.push(rhs);
                out.push(OutCol { name: "?column?".into(), ty });
            }
            let est = outer.est;
            let ordering = outer.ordering.clone();
            let mut pnode = ProjectNode::new(outer, exprs);
            pnode.keep_input = true;
            if matches!(&pnode.input.kind, NodeKind::Append(_)) {
                pnode.shown = Some(crate::plan::ShownProject::Result);
            }
            let mut wrapped = st.new_node(NodeKind::Project(Box::new(pnode)), out);
            (wrapped.vars, wrapped.est, wrapped.ordering) = (vars, est, ordering);
            outer = wrapped;
        }
        self.note_join_target_order(st, best_path);
        let (own, above) = self.split_with_vars(join, best_path.relids, &[], &outer.vars, Some((&outer.vars, &inner.vars)))?;
        let join_type = join.jointype.executed();
        let layout = crate::join::join_layout(&outer, &inner, join_type);
        let (gates, own): (Vec<BoundExpr>, Vec<BoundExpr>) = if join.jointype == JoinType::Inner {
            own.into_iter().partition(|q| crate::gating::is_gate(q) || crate::gating::is_initplan_gate(&st.subplans, q))
        } else {
            (Vec::new(), own)
        };
        let qual = crate::qual_order::filter(st, own);
        let padding = self.padding(join, best_path.relids, &outer, &inner);
        let kind = NestedLoopNode { join_type, inner_unique: join.inner_unique, outer, inner, qual, inner_params };
        let mut node = self.finish(st, NodeKind::NestedLoop(Box::new(kind)), layout, padding, above, best_path);
        // Strip NestLoopParam-only PHVs from the NestedLoop's output; they were added to `outer`
        // solely for `inner`'s params and are not computed at `joinrel` yet (PG `createplan.c:4489`).
        if !missing_phv_cols.is_empty() {
            let keep: Vec<usize> = node
                .vars
                .iter()
                .enumerate()
                .filter(|(_, v)| !missing_phv_cols.contains(v))
                .map(|(i, _)| i)
                .collect();
            if keep.len() < node.vars.len() {
                let vars: Vec<BoundExpr> = keep.iter().map(|&i| node.vars[i].clone()).collect();
                let out: Vec<OutCol> = keep.iter().map(|&i| node.out[i].clone()).collect();
                let exprs: Vec<BoundExpr> = keep.iter().map(|&i| BoundExpr::input_ref(i as u32, node.out[i].ty)).collect();
                let est = node.est;
                let ordering = node.ordering.clone();
                let mut proj = st.new_node(NodeKind::Project(Box::new(ProjectNode::new(node, exprs))), out);
                (proj.vars, proj.est, proj.ordering) = (vars, est, ordering);
                node = proj;
            }
        }
        if let Some(predicate) = crate::qual_order::filter(st, gates) {
            let (out, vars, est) = (node.out.clone(), node.vars.clone(), node.est);
            let mut gated = st.new_node(NodeKind::Filter(Box::new(FilterNode { input: node, predicate, gate: true })), out);
            (gated.vars, gated.est) = (vars, est);
            node = gated;
        }
        Ok(node)
    }

    /// PG `get_switched_clauses`: the operands of the keys, those of the outer side first, with the operator for this order.
    #[allow(clippy::type_complexity)]
    fn get_switched_clauses(&mut self, st: &PlannerState, join: &JoinPath, keys: &[usize], wrap_collate: bool) -> Result<(Vec<BoundExpr>, Vec<BoundExpr>, Vec<OpRef>)> {
        let (mut outer, mut inner, mut ops) = (Vec::new(), Vec::new(), Vec::new());
        for c in keys {
            let clause = self.p.clauses[*c].clone();
            let ExprKind::Op(o) = &clause.expr.kind else { continue };
            let Some((a, b)) = clause.operands() else { continue };
            let swapped = clause.sides(join.outer.relids, join.inner.relids) == Some(false);
            let (a, b) = if swapped { (b, a) } else { (a, b) };
            // The operator's collation wraps the operand: an operand that has a collation of its own keeps it.
            // HashJoin carries the comparison collation on `eq_ops` (`node_hashjoin.rs`), so outer joins
            // leave bare operands unwrapped to avoid spurious `::text` relabels in EXPLAIN `Hash Cond`.
            let (mut a, mut b) = (self.p.in_view(a)?, self.p.in_view(b)?);
            // If `a` and `b` only share a key type via a binary-coercible user alias cast, wrap the alias
            // operand in an implicit cast so the executor sees matching key types while EXPLAIN strips it.
            if join_key_type(a.ty, b.ty).is_none()
                && let Some(target) = common_key_type(st, a.ty, b.ty)
            {
                let relabel = |e: BoundExpr| -> Result<BoundExpr> {
                    if e.ty.oid == target.oid {
                        return Ok(e);
                    }
                    let plan = plan_cast(st.ctx.env, e.ty, target, CastContext::Explicit)?;
                    Ok(BoundExpr { collation: e.collation, ..BoundExpr::new(ExprKind::Cast(Box::new(CastExpr { arg: e, plan, form: CoercionForm::Implicit })), target) })
                };
                a = relabel(a)?;
                b = relabel(b)?;
            }
            let wrap = |e: BoundExpr| if wrap_collate { crate::join::sort_key(&e, o.op.collation) } else { e };
            outer.push(wrap(a));
            inner.push(wrap(b));
            let commuted = if swapped { self.p.ops.facts(st, o.op.op).map(|f| f.commutator).filter(|c| *c != o.op.op) } else { None };
            ops.push(commuted.and_then(|c| crate::index::op_ref(st.ctx.env, c, o.op.collation)).unwrap_or_else(|| o.op.clone()));
        }
        Ok((outer, inner, ops))
    }

    /// PG `create_hashjoin_plan`.
    pub(super) fn create_hashjoin_plan(&mut self, st: &mut PlannerState, hash: &HashPath, best_path: &Path) -> Result<PlanNode> {
        let join = &hash.join;
        self.note_join_target_order(st, best_path);
        let (outer, inner) = self.sides(st, join, best_path.parallel_aware)?;
        let (own, above) = self.split(join, best_path.relids, &hash.hashclauses)?;
        let wrap_collate = !join.jointype.plain().is_outer_join();
        let (outer_keys, inner_keys, eq_ops) = self.get_switched_clauses(st, join, &hash.hashclauses, wrap_collate)?;
        let join_type = join.jointype.executed();
        let layout = crate::join::join_layout(&outer, &inner, join_type);
        let qual = crate::qual_order::filter(st, own);
        let padding = self.padding(join, best_path.relids, &outer, &inner);
        let kind = HashJoinNode { join_type, inner_unique: join.inner_unique, outer, inner, outer_keys, inner_keys, eq_ops, qual, parallel: best_path.parallel_aware };
        Ok(self.finish(st, NodeKind::HashJoin(Box::new(kind)), layout, padding, above, best_path))
    }

    /// PG `create_mergejoin_plan`.
    pub(super) fn create_mergejoin_plan(&mut self, st: &mut PlannerState, merge: &MergePath, best_path: &Path) -> Result<PlanNode> {
        let join = &merge.join;
        self.note_join_target_order(st, best_path);
        let (mut outer, mut inner) = self.sides(st, join, false)?;
        let (own, above) = self.split(join, best_path.relids, &merge.mergeclauses)?;
        let (outer_keys, inner_keys, _) = self.get_switched_clauses(st, join, &merge.mergeclauses, true)?;
        let (orig_outer_len, orig_inner_len) = (outer.vars.len(), inner.vars.len());
        let mut added_resjunk = false;
        if !merge.outersortkeys.is_empty() {
            outer = if st.ctx.options.enable_incremental_sort && merge.outer_presorted_keys > 0 {
                let sort = self.create_incremental_sort_path(st, &join.outer, merge.outersortkeys.clone(), merge.outer_presorted_keys, -1.0)?;
                let keys = self.sort_specs(st, &merge.outersortkeys, join.outer.relids)?;
                let (src, added) = self.ensure_sort_keys_in_input(st, outer, &keys);
                added_resjunk |= added;
                sorted(st, src, keys, merge.outer_presorted_keys, estimate(&sort))
            } else {
                let (node, added) = self.make_sort_from_pathkeys_opt(st, outer, &join.outer, &merge.outersortkeys, -1.0, true)?;
                added_resjunk |= added;
                node
            };
        }
        if !merge.innersortkeys.is_empty() {
            let (node, added) = self.make_sort_from_pathkeys_opt(st, inner, &join.inner, &merge.innersortkeys, -1.0, true)?;
            added_resjunk |= added;
            inner = node;
        }
        if merge.materialize_inner {
            let est = Estimate { total_cost: inner.est.total_cost + crate::cost::cpu_operator_cost() * inner.est.rows, ..inner.est };
            let ordering = inner.ordering.clone();
            inner = over(st, inner, est, |input| NodeKind::Materialize(Box::new(MaterializeNode { input })));
            inner.ordering = ordering;
        }
        let outerpathkeys = if merge.outersortkeys.is_empty() { &join.outer.pathkeys } else { &merge.outersortkeys };
        let (mut left_keys, mut right_keys) = (Vec::new(), Vec::new());
        for ((left, right), c) in outer_keys.into_iter().zip(inner_keys).zip(&merge.mergeclauses) {
            let (oeclass, _) = self.mergeclause_classes(*c, join.outer.relids, join.inner.relids);
            let key = outerpathkeys.iter().find(|k| self.p.classes.known(k.class) == oeclass);
            let (descending, nulls_first) = key.map_or((false, false), |k| (k.descending, k.nulls_first));
            left_keys.push(MergeKey { expr: left, descending, nulls_first });
            right_keys.push(MergeKey { expr: right, descending, nulls_first });
        }
        let join_type = join.jointype.executed();
        let layout = crate::join::join_layout(&outer, &inner, join_type);
        let qual = crate::qual_order::filter(st, own);
        let outer_len = outer.vars.len();
        let padding = self.padding(join, best_path.relids, &outer, &inner).map(|(mut vars, mut out)| {
            let keep = match join.jointype {
                JoinType::Anti => orig_inner_len,
                JoinType::RightAnti => orig_outer_len,
                _ => vars.len(),
            };
            vars.truncate(keep);
            out.truncate(keep);
            (vars, out)
        });
        let kind = MergeJoinNode { join_type, inner_unique: join.inner_unique, left: outer, right: inner, left_keys, right_keys, qual };
        let mut node = st.new_node(NodeKind::MergeJoin(Box::new(kind)), layout.1);
        (node.vars, node.est) = (layout.0, estimate(best_path));
        // Strip resjunk sort keys before `above` filters run so outer-join post-filters still re-evaluate
        // expressions (e.g. `COALESCE(b.q1, 1) > 0`) on null-extended rows instead of reusing pre-join values.
        if added_resjunk {
            let kept: Vec<usize> = match join_type {
                crate::plan::JoinType::Semi | crate::plan::JoinType::Anti => (0..orig_outer_len).collect(),
                crate::plan::JoinType::RightSemi | crate::plan::JoinType::RightAnti => (0..orig_inner_len).collect(),
                crate::plan::JoinType::Inner | crate::plan::JoinType::Left | crate::plan::JoinType::Right | crate::plan::JoinType::Full => {
                    (0..orig_outer_len).chain(outer_len..outer_len + orig_inner_len).collect()
                }
            };
            if kept.len() != node.vars.len() {
                let exprs: Vec<BoundExpr> = kept.iter().map(|&i| BoundExpr::input_ref(i as u32, node.out[i].ty)).collect();
                let proj_vars: Vec<BoundExpr> = kept.iter().map(|&i| node.vars[i].clone()).collect();
                let proj_out: Vec<OutCol> = kept.iter().map(|&i| node.out[i].clone()).collect();
                let est = node.est;
                node = st.new_node(NodeKind::Project(Box::new(ProjectNode::new(node, exprs))), proj_out);
                (node.vars, node.est) = (proj_vars, est);
            }
        }
        Ok(self.finish_node(st, node, padding, above))
    }
}

/// A partitioned table without partitions has no scan, but is still read.
pub(super) fn entry_is_partitioned(st: &PlannerState, r: &crate::plan::UnscannedRelation) -> bool {
    st.ctx.env.snapshot().is_partitioned(r.table.oid)
}

/// A node over `input` that gives its rows as they are.
pub(super) fn over(st: &PlannerState, input: PlanNode, est: Estimate, kind: impl FnOnce(PlanNode) -> NodeKind) -> PlanNode {
    let (out, vars) = (input.out.clone(), input.vars.clone());
    let mut node = st.new_node(kind(input), out);
    (node.vars, node.est) = (vars, est);
    node
}

/// `input`, sorted by `presorted` of the `keys` already, with a sort on top.
pub(super) fn sorted(st: &PlannerState, input: PlanNode, keys: Vec<SortKeySpec>, presorted: usize, est: Estimate) -> PlanNode {
    let mut node = over(st, input, est, |input| NodeKind::Sort(Box::new(SortNode { input, keys: keys.clone(), limit: None, presorted })));
    node.ordering = keys;
    node
}

/// The column that `e` only gives another type, where rows are grouped alike by either: `regclass` as `oid`.
fn renamed_column(st: &PlannerState, e: BoundExpr) -> BoundExpr {
    let column = strip_relabel(&e);
    let class = |ty: TypeId| default_opclass(st.ctx.env, ty.oid, IndexMethod::Hash);
    if matches!(column.kind, ExprKind::Column(_)) && column.ty != e.ty && class(column.ty).is_some() && class(column.ty) == class(e.ty) {
        return column.clone();
    }
    e
}

fn name_of(input: &PlanNode, e: &BoundExpr) -> OutCol {
    let known = input.vars.iter().position(|v| v == e).and_then(|i| input.out.get(i));
    known.cloned().unwrap_or_else(|| OutCol { name: "?column?".to_string(), ty: e.ty })
}

/// PG `create_limit_plan` (src/backend/optimizer/plan/createplan.c).
pub(crate) fn create_limit_plan(
    st: &mut PlannerState,
    input: PlanNode,
    count: Option<BoundExpr>,
    offset: Option<BoundExpr>,
    with_ties: bool,
    ties_keys: Vec<SortKeySpec>,
    est: Estimate,
) -> PlanNode {
    let (out, vars, ordering) = (input.out.clone(), input.vars.clone(), input.ordering.clone());
    let kind = NodeKind::Limit(Box::new(LimitNode { input, count, offset, with_ties, ties_keys }));
    let mut node = st.new_node(kind, out);
    node.vars = vars;
    node.est = est;
    node.ordering = ordering;
    node
}
