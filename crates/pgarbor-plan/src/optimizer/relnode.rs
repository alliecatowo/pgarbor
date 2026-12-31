//! Ported from PostgreSQL's `src/backend/optimizer/util/relnode.c` under the PostgreSQL License (THIRD_PARTY_NOTICES.md).
//!
//! The rels of joined members, and what outer rows do to a path.
use std::rc::Rc;

use pgarbor_catalog::index_am;
use pgarbor_catalog::model::Relation;
use pgarbor_catalog::partition::{key_items, key_orders};
use pgarbor_common::{Oid, Result};
use pgarbor_sql::ir::{BoundExpr, ExprKind};

use super::initsplan::{Kind, Special};
use super::pathnodes::{ChildRel, PartitionKey, PartitionScheme, Path, PlannerInfo, RelId, RelOptInfo, RelOptKind};
use super::relids::{NullSets, Relids};
use crate::context::PlannerState;
use crate::logical::ScanSource;

/// The equality of a hash operator family, and its btree one.
const HASH_EQUALITY: i16 = 1;
const BTREE_EQUALITY: i16 = 3;

impl RelOptInfo {
    /// PG `build_simple_rel`, `makeNode(RelOptInfo)`.
    pub(crate) fn new(reloptkind: RelOptKind, relids: Relids, rows: f64, width: f64) -> RelOptInfo {
        RelOptInfo {
            reloptkind,
            relids,
            rows,
            consider_startup: false,
            consider_param_startup: false,
            consider_parallel: false,
            width,
            target_cost: 0.0,
            pathlist: Vec::new(),
            partial_pathlist: Vec::new(),
            cheapest_startup_path: None,
            cheapest_total_path: None,
            cheapest_unique_path: None,
            cheapest_parameterized_paths: Vec::new(),
            direct_lateral_relids: Relids::EMPTY,
            lateral_relids: Relids::EMPTY,
            relid: 0,
            pages: 0.0,
            tuples: 0.0,
            rel_parallel_workers: None,
            joininfo: Vec::new(),
            has_eclass_joins: false,
            child: None,
            append: None,
            live_children: Vec::new(),
            member: None,
            consider_partitionwise_join: false,
            part_scheme: None,
            nparts: None,
            boundinfo: None,
            partbounds_merged: false,
            part_rels: Vec::new(),
            part_side: None,
            partexprs: Vec::new(),
            nullable_partexprs: Vec::new(),
            target_order: Vec::new(),
        }
    }
}

/// PG `find_partition_scheme`: how the partitioned table `rel` divides its rows. `None` if it does so by an order that no
/// other table has: one of an older build keeps text in byte order.
pub(crate) fn find_partition_scheme(st: &PlannerState, rel: &Relation) -> Option<PartitionScheme> {
    let env = st.ctx.env;
    let strategy = rel.partition_key.as_ref()?.strategy;
    let mut keys = Vec::new();
    for (item, placed) in key_items(env, rel).into_iter().zip(key_orders(env, rel)) {
        if item.collation != placed.collation {
            return None;
        }
        let family = index_am::opclass_family(env, item.opclass)?;
        let input_type = env.opclass_info(item.opclass)?.input_type;
        keys.push(PartitionKey { item, family, input_type });
    }
    (!keys.is_empty()).then_some(PartitionScheme { strategy, keys })
}

/// `e` without casts that leave the value as it is, and without the collation it is compared by, which is looked at apart.
pub(crate) fn bare(mut e: &BoundExpr) -> &BoundExpr {
    loop {
        e = match &e.kind {
            ExprKind::Cast(cast) if cast.plan.is_noop() => &cast.arg,
            ExprKind::Collate(c) => &c.arg,
            _ => return e,
        };
    }
}

/// Whether two expressions are the same value of a row (PG `equal`).
pub(crate) fn equal(a: &BoundExpr, b: &BoundExpr) -> bool {
    let (a, b) = (bare(a), bare(b));
    match (&a.kind, &b.kind) {
        (ExprKind::Column(x), ExprKind::Column(y)) => (x.levels_up, x.rt_index, x.attnum) == (y.levels_up, y.rt_index, y.attnum),
        (ExprKind::Coalesce(x), ExprKind::Coalesce(y)) => x.len() == y.len() && x.iter().zip(y).all(|(x, y)| equal(x, y)),
        _ => a == b,
    }
}

/// Inputs to [`PlannerInfo::get_joinrel_parampathinfo`].
pub(crate) struct JoinParamInfo<'a> {
    pub joinrel: RelId,
    pub outer_path: &'a Path,
    pub inner_path: &'a Path,
    pub sjinfo: &'a Special,
    pub required_outer: Relids,
    pub restrict_clauses: Vec<usize>,
}

impl PlannerInfo {
    /// Look at member rel `rel` from now on. Gives what was looked at before, for [`PlannerInfo::leave`].
    pub(crate) fn enter(&mut self, rel: RelId) -> Option<(RelId, Rc<ChildRel>)> {
        let view = self.rels[rel].child.clone().map(|child| (rel, child));
        std::mem::replace(&mut self.p.view, view)
    }

    pub(crate) fn leave(&mut self, before: Option<(RelId, Rc<ChildRel>)>) {
        self.p.view = before;
    }

    /// PG `find_join_rel`, for every rel that is not a member.
    pub(crate) fn find_join_rel(&self, relids: Relids) -> Option<RelId> {
        self.join_rel_hash.get(&relids).copied()
    }

    pub(crate) fn add_rel(&mut self, rel: RelOptInfo) -> RelId {
        self.rels.push(rel);
        self.rels.len() - 1
    }

    /// PG `build_join_rel`.
    pub(crate) fn build_join_rel(&mut self, st: &PlannerState, joinrelids: Relids, outer_rel: RelId, inner_rel: RelId, sjinfo: &Special, restrictlist: &[usize]) -> Result<RelId> {
        let rows = self.set_joinrel_size_estimates(st, joinrelids, (outer_rel, inner_rel), sjinfo, restrictlist)?;
        let mut joinrel = RelOptInfo::new(RelOptKind::Join, joinrelids, rows, self.p.width(st, joinrelids));
        let (outer, inner) = (&self.rels[outer_rel], &self.rels[inner_rel]);
        joinrel.target_cost = self.p.computed_cost(st, joinrelids, &[outer.relids, inner.relids]);
        joinrel.consider_startup = self.tuple_fraction > 0.0;
        // `min_join_parameterization`.
        joinrel.lateral_relids = outer.lateral_relids.or(inner.lateral_relids).minus(joinrelids);
        joinrel.direct_lateral_relids = outer.direct_lateral_relids.or(inner.direct_lateral_relids).minus(joinrelids);
        // `build_joinrel_joinlist`.
        for c in outer.joininfo.iter().chain(&inner.joininfo) {
            if !self.p.clauses[*c].required.within(joinrelids) && !joinrel.joininfo.contains(c) {
                joinrel.joininfo.push(*c);
            }
        }
        // Else no order would be found in which the rows that a value computed here reads come first
        // (`add_placeholders_to_joinrel`).
        let mut computed_safe = true;
        for c in self.p.computed.iter().filter(|c| c.at.within(joinrelids) && !c.at.within(outer.relids) && !c.at.within(inner.relids)) {
            joinrel.direct_lateral_relids = joinrel.direct_lateral_relids.or(c.reads.minus(joinrelids));
            computed_safe &= crate::parallel::is_parallel_safe(st, &c.expr);
        }
        joinrel.has_eclass_joins = self.p.classes_leave(joinrelids);
        let mut target_order = Vec::with_capacity(outer.target_order.len() + inner.target_order.len());
        for &col in outer.target_order.iter().chain(&inner.target_order) {
            if !target_order.contains(&col) {
                target_order.push(col);
            }
        }
        joinrel.target_order = target_order;
        joinrel.consider_parallel = inner.consider_parallel
            && outer.consider_parallel
            && computed_safe
            && restrictlist.iter().all(|c| crate::parallel::is_parallel_safe(st, &self.p.clauses[*c].expr));
        self.build_joinrel_partition_info(st, &mut joinrel, outer_rel, inner_rel, sjinfo, restrictlist);
        let id = self.add_rel(joinrel);
        self.join_rel_hash.insert(joinrelids, id);
        Ok(id)
    }

    /// PG `build_child_join_rel`.
    pub(crate) fn build_child_join_rel(&mut self, st: &PlannerState, outer_rel: RelId, inner_rel: RelId, parent_joinrel: RelId, restrictlist: &[usize], sjinfo: &Special) -> Result<RelId> {
        let parent = &self.rels[parent_joinrel];
        let mut joinrel = RelOptInfo::new(RelOptKind::OtherJoin, parent.relids, 0.0, 0.0);
        joinrel.consider_startup = self.tuple_fraction > 0.0;
        joinrel.target_cost = parent.target_cost;
        joinrel.joininfo.clone_from(&parent.joininfo);
        joinrel.direct_lateral_relids = parent.direct_lateral_relids;
        joinrel.lateral_relids = parent.lateral_relids;
        joinrel.has_eclass_joins = parent.has_eclass_joins;
        joinrel.consider_parallel = parent.consider_parallel;
        let (outer, inner) = (&self.rels[outer_rel], &self.rels[inner_rel]);
        joinrel.child = match (&outer.child, &inner.child) {
            (Some(o), Some(i)) => Some(Rc::new(o.with(i))),
            (o, i) => o.clone().or_else(|| i.clone()),
        };
        // `build_child_join_reltarget`.
        joinrel.width = parent.width;
        self.build_joinrel_partition_info(st, &mut joinrel, outer_rel, inner_rel, sjinfo, restrictlist);
        let relids = joinrel.relids;
        let id = self.add_rel(joinrel);
        let before = self.enter(id);
        let rows = self.set_joinrel_size_estimates(st, relids, (outer_rel, inner_rel), sjinfo, restrictlist);
        self.leave(before);
        self.rels[id].rows = rows?;
        Ok(id)
    }

    /// PG `build_joinrel_partition_info`.
    fn build_joinrel_partition_info(&self, st: &PlannerState, joinrel: &mut RelOptInfo, outer_rel: RelId, inner_rel: RelId, sjinfo: &Special, restrictlist: &[usize]) {
        if !st.ctx.options.enable_partitionwise_join {
            return;
        }
        let (outer, inner) = (&self.rels[outer_rel], &self.rels[inner_rel]);
        let (Some(part_scheme), Some(other)) = (&outer.part_scheme, &inner.part_scheme) else { return };
        if !outer.consider_partitionwise_join
            || !inner.consider_partitionwise_join
            || part_scheme != other
            || !self.have_partkey_equi_join(st, joinrel.relids, outer, inner, sjinfo.kind, restrictlist)
        {
            return;
        }
        joinrel.part_scheme = Some(Rc::clone(part_scheme));
        set_joinrel_partition_key_exprs(joinrel, outer, inner, sjinfo.kind);
        joinrel.consider_partitionwise_join = true;
    }

    /// The collation that the comparison of `args` goes by, `own` being that of its operator: else that of a `COLLATE` in
    /// them, or else that of their columns. 0 is the default one.
    fn clause_collation(&self, st: &PlannerState, own: Oid, args: &[BoundExpr]) -> Oid {
        if own != 0 {
            return own;
        }
        if let Some(written) = args.iter().find_map(|a| a.explicit_result_collation()) {
            return written;
        }
        let mut found = 0;
        for arg in args {
            arg.walk(&mut |e| {
                if let ExprKind::Column(c) = &e.kind {
                    let scan = self.p.entry(NullSets::entry(c.rt_index)).filter(|_| c.levels_up == 0 && found == 0).and_then(|e| e.scan());
                    if let Some(ScanSource::Table { table, .. }) = scan.map(|s| &s.source) {
                        found = st.ctx.env.snapshot().relation(table.oid).and_then(|r| r.column(c.attnum)).map_or(0, |c| c.collation);
                    }
                }
                true
            });
        }
        found
    }

    /// PG `have_partkey_equi_join`: rows that join have equal keys.
    fn have_partkey_equi_join(&self, st: &PlannerState, joinrel: Relids, rel1: &RelOptInfo, rel2: &RelOptInfo, jointype: Kind, restrictlist: &[usize]) -> bool {
        let Some(part_scheme) = &rel1.part_scheme else { return false };
        let partnatts = part_scheme.keys.len();
        let mut pk_known_equal = vec![false; partnatts];
        let env = st.ctx.env;
        for rinfo in restrictlist.iter().map(|c| &self.p.clauses[*c]) {
            if jointype.is_outer() && rinfo.filters_in(joinrel) {
                continue;
            }
            if !rinfo.joins || (rinfo.families.is_empty() && !rinfo.hashes) {
                continue;
            }
            let ExprKind::Op(opexpr) = &rinfo.expr.kind else { continue };
            let (Some(outer_is_left), Some((a, b))) = (rinfo.sides(rel1.relids, rel2.relids), rinfo.operands()) else { continue };
            let (expr1, expr2) = if outer_is_left { (a, b) } else { (b, a) };
            // The operators of btree and hash families are strict, so that it does not matter which joins can make the
            // values NULL.
            let (Ok(expr1), Ok(expr2)) = (self.p.plain(expr1), self.p.plain(expr2)) else { continue };
            let Some(ipk1) = match_expr_to_partition_keys(&expr1, rel1) else { continue };
            if match_expr_to_partition_keys(&expr2, rel2) != Some(ipk1) || pk_known_equal[ipk1] {
                continue;
            }
            let key = &part_scheme.keys[ipk1];
            if !crate::prune::same_collation(&key.item, self.clause_collation(st, opexpr.op.collation, &opexpr.args)) {
                return false;
            }
            let in_family = if part_scheme.strategy == b'h' {
                rinfo.hashes && env.families_of(opexpr.op.op, 405, HASH_EQUALITY).contains(&key.family)
            } else {
                rinfo.families.contains(&key.family) || env.families_of(opexpr.op.op, 403, BTREE_EQUALITY).contains(&key.family)
            };
            if !in_family {
                continue;
            }
            pk_known_equal[ipk1] = true;
            if pk_known_equal.iter().all(|k| *k) {
                return true;
            }
        }
        // The keys can also be known to be equal by the equivalence classes.
        for (ipk, known_eq) in pk_known_equal.iter_mut().enumerate().take(partnatts) {
            if *known_eq {
                continue;
            }
            let key = &part_scheme.keys[ipk];
            let btree_opfamily = if part_scheme.strategy == b'h' {
                let Some(op) = self.p.ops.hash_equality(env, key.family, key.input_type) else { return false };
                match env.families_of(op, 403, BTREE_EQUALITY).first() {
                    Some(family) => *family,
                    None => return false,
                }
            } else {
                key.family
            };
            let known = rel1.partexprs[ipk].iter().any(|expr1| {
                key.item.collation == key.item.type_collation && rel2.partexprs[ipk].iter().any(|expr2| self.p.exprs_known_equal(expr1, expr2, btree_opfamily))
            });
            if !known {
                return false;
            }
            *known_eq = true;
        }
        true
    }

    /// PG `build_joinrel_restrictlist`: the conditions to check at this join.
    pub(crate) fn build_joinrel_restrictlist(&mut self, st: &PlannerState, joinrelids: Relids, outer_rel: RelId, inner_rel: RelId, sjinfo: &Special) -> Vec<usize> {
        let (outer, inner) = (self.rels[outer_rel].relids, self.rels[inner_rel].relids);
        let both_input_relids = outer.or(inner);
        let mut result: Vec<usize> = Vec::new();
        for id in self.rels[outer_rel].joininfo.iter().chain(&self.rels[inner_rel].joininfo) {
            // `subbuild_joinrel_restrictlist`.
            let rinfo = &self.p.clauses[*id];
            if !rinfo.required.within(joinrelids) || result.contains(id) {
                continue;
            }
            let has_missing_required = !rinfo.required.within(both_input_relids);
            let is_incompatible = rinfo.incompatible.meets(both_input_relids);
            if (rinfo.has_clone || rinfo.is_clone) && (has_missing_required || is_incompatible) {
                continue;
            }
            result.push(*id);
        }
        result.extend(self.p.join_equalities(st, joinrelids, outer, inner, sjinfo.id != 0));
        result
    }

    /// PG `join_clause_is_movable_into`.
    pub(crate) fn join_clause_is_movable_into(&self, rinfo: usize, currentrelids: Relids, current_and_outer: Relids) -> bool {
        let c = &self.p.clauses[rinfo];
        c.relids.within(current_and_outer) && c.relids.meets(currentrelids) && !c.outer.meets(currentrelids)
    }

    /// PG `get_joinrel_parampathinfo`: the conditions of a join path, in front of its own those with the outer rows of
    /// `required_outer` that it has to check, and its rows.
    pub(crate) fn get_joinrel_parampathinfo(&mut self, st: &PlannerState, info: JoinParamInfo<'_>) -> Result<(Vec<usize>, f64)> {
        let JoinParamInfo { joinrel, outer_path, inner_path, sjinfo, required_outer, restrict_clauses } = info;
        if required_outer.is_empty() {
            return Ok((restrict_clauses, self.rels[joinrel].rows));
        }
        let joinrelids = self.rels[joinrel].relids;
        let join_and_req = joinrelids.or(required_outer);
        let and_req = |p: &Path| if p.required_outer.is_empty() { Relids::EMPTY } else { p.relids.or(p.required_outer) };
        let (outer_and_req, inner_and_req) = (and_req(outer_path), and_req(inner_path));
        let mut pclauses: Vec<usize> = Vec::new();
        for c in &self.rels[joinrel].joininfo {
            if self.join_clause_is_movable_into(*c, joinrelids, join_and_req)
                && !self.join_clause_is_movable_into(*c, outer_path.relids, outer_and_req)
                && !self.join_clause_is_movable_into(*c, inner_path.relids, inner_and_req)
            {
                pclauses.push(*c);
            }
        }
        let is_child_join = self.rels[joinrel].reloptkind == RelOptKind::OtherJoin
            || inner_path.relids.iter().any(|id| crate::partitionwise::parent_outer_rows(self.p.level, id).is_some());
        let inner_enforced = if is_child_join { self.param_path_clause_serials(inner_path) } else { Vec::new() };
        let mut dropped_ecs = Vec::new();
        for c in self.p.join_equalities(st, join_and_req, required_outer, joinrelids, false) {
            if self.join_clause_is_movable_into(c, outer_path.relids, outer_and_req) {
                continue;
            }
            if self.join_clause_is_movable_into(c, inner_path.relids, inner_and_req)
                && !(is_child_join
                    && self.p.clauses[c].made_for.is_none()
                    && !inner_enforced.contains(&self.p.clauses[c].serial))
            {
                dropped_ecs.extend(self.p.clauses[c].left_class);
                continue;
            }
            pclauses.push(c);
        }
        let mut eclauses = Vec::new();
        for class in dropped_ecs {
            self.p.class_equalities(st, class, outer_path.relids.or(required_outer), required_outer, outer_path.relids, &mut eclauses);
        }
        pclauses.extend(eclauses.into_iter().filter(|c| !self.join_clause_is_movable_into(*c, outer_path.relids, outer_and_req)));
        pclauses.extend(restrict_clauses);
        let rows = match self.param_rows.get(&(joinrel, required_outer)) {
            Some(rows) => *rows,
            None => {
                let rows = self.p.join_rows(st, sjinfo, joinrelids, &pclauses, (outer_path.rows, inner_path.rows))?.min(self.rels[joinrel].rows);
                self.param_rows.insert((joinrel, required_outer), rows);
                rows
            }
        };
        Ok((pclauses, rows))
    }
}

/// PG `match_expr_to_partition_keys`, for a strict operator: the number of the key that `expr` is.
fn match_expr_to_partition_keys(expr: &BoundExpr, rel: &RelOptInfo) -> Option<usize> {
    (0..rel.partexprs.len()).find(|cnt| rel.partexprs[*cnt].iter().chain(&rel.nullable_partexprs[*cnt]).any(|e| equal(e, expr)))
}

/// PG `set_joinrel_partition_key_exprs`.
fn set_joinrel_partition_key_exprs(joinrel: &mut RelOptInfo, outer_rel: &RelOptInfo, inner_rel: &RelOptInfo, jointype: Kind) {
    for cnt in 0..outer_rel.partexprs.len().min(inner_rel.partexprs.len()) {
        let (outer_expr, outer_null_expr) = (&outer_rel.partexprs[cnt], &outer_rel.nullable_partexprs[cnt]);
        let (inner_expr, inner_null_expr) = (&inner_rel.partexprs[cnt], &inner_rel.nullable_partexprs[cnt]);
        let concat = |lists: &[&Vec<BoundExpr>]| lists.iter().flat_map(|l| l.iter().cloned()).collect::<Vec<BoundExpr>>();
        let (partexpr, nullable_partexpr) = match jointype {
            Kind::Inner => (concat(&[outer_expr, inner_expr]), concat(&[outer_null_expr, inner_null_expr])),
            Kind::Semi | Kind::Anti => (outer_expr.clone(), outer_null_expr.clone()),
            Kind::Left => (outer_expr.clone(), concat(&[inner_expr, outer_null_expr, inner_null_expr])),
            Kind::Full => {
                let mut nullable = concat(&[outer_expr, inner_expr, outer_null_expr, inner_null_expr]);
                // The columns that FULL JOIN USING merges.
                for larg in outer_expr.iter().chain(outer_null_expr) {
                    for rarg in inner_expr.iter().chain(inner_null_expr) {
                        nullable.push(BoundExpr::new(ExprKind::Coalesce(vec![larg.clone(), rarg.clone()]), larg.ty).collated(larg.collation));
                    }
                }
                (Vec::new(), nullable)
            }
        };
        joinrel.partexprs.push(partexpr);
        joinrel.nullable_partexprs.push(nullable_partexpr);
    }
}
