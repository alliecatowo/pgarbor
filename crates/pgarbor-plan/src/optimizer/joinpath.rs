//! Ported from PostgreSQL's `src/backend/optimizer/path/joinpath.c` under the PostgreSQL License (THIRD_PARTY_NOTICES.md).
//!
//! The ways to join two rels.
use std::rc::Rc;

use pgarbor_common::Result;
use pgarbor_sql::ir::{BoundExpr, ExprKind};
use pgarbor_types::TypeEnv;

use super::initsplan::{Kind, Special};
use super::pathkeys::{get_cheapest_parallel_safe_total_inner, get_cheapest_path_for_pathkeys, pathkeys_contained_in, pathkeys_count_contained_in};
use super::pathnode::{
    add_partial_path, add_partial_path_precheck, add_path, add_path_precheck, calc_nestloop_required_outer, calc_non_nestloop_required_outer, compare_path_costs, CostSelector,
};
use super::pathnodes::{JoinPathExtraData, JoinType, Path, PathKey, PlannerInfo, RelId};
use super::relids::Relids;
use crate::context::PlannerState;
use crate::logical::{LogicalNode, LogicalPlan};
use crate::scan_cost::Cost;

/// Whether `e` is volatile for Memoize purposes: unlike [`crate::pushdown::is_volatile`], an
/// InitPlan or SubPlan is only volatile if its own subplan (or its args/test) is volatile (PG
/// `contain_volatile_functions`).
fn memoize_is_volatile(st: &PlannerState, e: &BoundExpr) -> bool {
    if e.is_volatile_around_sublinks() {
        return true;
    }
    let mut bad = false;
    let mut pending = vec![e];
    while let Some(cur) = pending.pop() {
        cur.walk(&mut |x| {
            if bad {
                return false;
            }
            match &x.kind {
                ExprKind::SubLink(_) => {
                    bad = true;
                    false
                }
                ExprKind::SubPlan(sp) => {
                    if st
                        .subplans
                        .get(sp.plan_id as usize)
                        .is_none_or(|d| d.volatility == pgarbor_types::catalog_data::Volatility::Volatile)
                    {
                        bad = true;
                    } else {
                        pending.extend(sp.args.iter());
                        if let Some(t) = sp.test.as_deref() {
                            pending.push(t);
                        }
                    }
                    false
                }
                _ => true,
            }
        });
        if bad {
            return true;
        }
    }
    bad
}

/// Whether `node` evaluates any volatile expression for Memoize purposes, allowing uncorrelated
/// non-volatile InitPlans (PG `contain_volatile_functions`).
fn node_is_volatile_for_memoize(st: &PlannerState, node: &crate::plan::PlanNode) -> bool {
    let mut exprs = Vec::new();
    crate::setrefs::collect_exprs(&node.kind, &mut exprs);
    exprs.into_iter().any(|e| memoize_is_volatile(st, e))
        || node.children().into_iter().any(|c| node_is_volatile_for_memoize(st, c))
}

/// Whether `e` unwraps through casts/relabels to a SQL NULL constant.
fn is_null_const(e: &BoundExpr) -> bool {
    let mut cur = e;
    loop {
        match &cur.kind {
            ExprKind::Const(pgarbor_types::Datum::Null) => return true,
            ExprKind::Cast(c) => cur = &c.arg,
            _ => return false,
        }
    }
}

/// Resolve a user-defined base type (e.g. `int8alias1` with `input = int8in`) to its underlying
/// builtin type when checking hash-join eligibility for user-defined hash operators.
fn user_alias_builtin_type(env: &pgarbor_catalog::CatalogEnv, ty: pgarbor_types::TypeId) -> Option<pgarbor_types::TypeId> {
    if ty.oid < pgarbor_common::FIRST_NORMAL_OID {
        return None;
    }
    let info = env.type_info(ty.oid)?;
    if info.typtype != b'b' {
        return None;
    }
    pgarbor_types::io::builtin_with_input(&info.input).map(|b| pgarbor_types::TypeId::of(b.oid))
}

fn user_alias_hashable(st: &PlannerState, c: &super::initsplan::Clause) -> bool {
    if c.expr.is_volatile_around_sublinks() {
        return false;
    }
    let ExprKind::Op(o) = &c.expr.kind else { return false };
    if o.op.name != "=" {
        return false;
    }
    let Some((a, b)) = c.operands() else { return false };
    let env = st.ctx.env;
    if !env.operator_info(o.op.op).is_some_and(|info| info.can_hash) || env.families_of(o.op.op, 405, 1).is_empty() {
        return false;
    }
    let oa = user_alias_builtin_type(env, a.ty).unwrap_or(a.ty);
    let ob = user_alias_builtin_type(env, b.ty).unwrap_or(b.ty);
    if oa == a.ty && ob == b.ty {
        return false;
    }
    pgarbor_types::join_key::join_key_type(oa, ob)
        .is_some_and(|ty| ty.oid != pgarbor_types::oids::RECORD && pgarbor_types::compare::has_equality_key(env, ty).unwrap_or(false))
}

/// Which executor nodes can share the rows of the inner side in one hash table: the others keep a table of their own in each
/// participant.
fn shares_hash_table(jointype: JoinType) -> bool {
    matches!(jointype, JoinType::Inner | JoinType::Left | JoinType::Full | JoinType::Semi | JoinType::Anti)
}

impl PlannerInfo {
    /// PG `add_paths_to_joinrel`.
    pub(crate) fn add_paths_to_joinrel(
        &mut self,
        st: &PlannerState,
        joinrel: RelId,
        outerrel: RelId,
        innerrel: RelId,
        jointype: JoinType,
        (sjinfo, special): (&Special, Option<usize>),
        restrictlist: &[usize],
    ) -> Result<()> {
        let joinrelids = self.rels[joinrel].relids;
        let (outer, inner) = (self.rels[outerrel].relids, self.rels[innerrel].relids);
        let inner_unique = match jointype {
            JoinType::Semi | JoinType::Anti => false,
            JoinType::UniqueInner => sjinfo.min_left.within(outer),
            _ => self.innerrel_is_unique(st, joinrelids, outer, innerrel, jointype.plain().is_outer_join(), restrictlist)?,
        };
        let (mut mergeclause_list, mut mergejoin_allowed) = (Vec::new(), true);
        if st.ctx.options.enable_mergejoin || jointype == JoinType::Full {
            (mergeclause_list, mergejoin_allowed) = self.select_mergejoin_clauses(st, joinrelids, (outer, inner), restrictlist, jointype);
        }
        let semifactors = if matches!(jointype, JoinType::Semi | JoinType::Anti) || inner_unique {
            Some(self.compute_semi_anti_join_factors(st, joinrel, innerrel, jointype, sjinfo, restrictlist)?)
        } else {
            None
        };
        let mut param_source_rels = Relids::EMPTY;
        for sjinfo2 in &self.p.specials {
            if joinrelids.meets(sjinfo2.min_right) && !joinrelids.meets(sjinfo2.min_left) {
                param_source_rels = param_source_rels.or(self.p.base.minus(sjinfo2.min_right));
            }
            if sjinfo2.kind == Kind::Full && joinrelids.meets(sjinfo2.min_left) && !joinrelids.meets(sjinfo2.min_right) {
                param_source_rels = param_source_rels.or(self.p.base.minus(sjinfo2.min_left));
            }
        }
        param_source_rels = param_source_rels.or(self.rels[joinrel].lateral_relids);
        let extra = JoinPathExtraData { restrictlist, mergeclause_list, inner_unique, sjinfo, special, semifactors, param_source_rels };
        if mergejoin_allowed {
            self.sort_inner_and_outer(st, joinrel, outerrel, innerrel, jointype, &extra)?;
            self.match_unsorted_outer(st, joinrel, outerrel, innerrel, jointype, &extra)?;
        }
        if st.ctx.options.enable_hashjoin || jointype == JoinType::Full {
            self.hash_inner_and_outer(st, joinrel, outerrel, innerrel, jointype, &extra)?;
        }
        Ok(())
    }

    fn is_const_lateral(&self, expr: &BoundExpr) -> bool {
        fn resolve(p: &super::initsplan::Problem, e: &BoundExpr, depth: usize) -> Option<BoundExpr> {
            if depth > 8 {
                return None;
            }
            let mut ok = true;
            let out = e
                .clone()
                .transform(&mut |node: BoundExpr| -> Result<BoundExpr> {
                    if let ExprKind::Column(c) = &node.kind {
                        if c.levels_up == 0 {
                            let entry = super::relids::NullSets::entry(c.rt_index);
                            let nullable = p.nulls.joins(c.rt_index);
                            let has_live_oj = p.specials.iter().any(|s| s.id != 0 && nullable.has(s.id));
                            if !has_live_oj {
                                if let Some(comp) = p.computed(entry, c.attnum) {
                                    if let Some(inner) = resolve(p, &comp.expr, depth + 1) {
                                        return Ok(inner);
                                    }
                                }
                            }
                            ok = false;
                        }
                    }
                    Ok(node)
                })
                .ok()?;
            ok.then_some(out)
        }
        let Some(resolved) = resolve(&self.p, expr, 0) else {
            return false;
        };
        // PG keeps Memoize on outer-join/removed-Var NULL placeholder keys (`join.out` 6990, 7020,
        // 7239), only skipping non-NULL constant placeholders (`join.out` 4768).
        !is_null_const(&resolved)
            && self.p.relids(&resolved).is_empty()
            && !resolved.any(&mut |e| matches!(e.kind, ExprKind::Param(_) | ExprKind::SubPlan(_)))
    }

    /// PG `paraminfo_get_equal_hashops`: the values of outer rows that `inner_path` depends on, and whether they are compared
    /// byte by byte.
    fn paraminfo_get_equal_hashops(&self, st: &PlannerState, inner_path: &Path, outer: Relids, inner: Relids, lateral_vars: Vec<BoundExpr>) -> Option<(Vec<BoundExpr>, bool)> {
        let (mut param_exprs, mut binary_mode): (Vec<BoundExpr>, bool) = (Vec::new(), false);
        for c in inner_path.ppi_clauses.iter().map(|c| &self.p.clauses[*c]) {
            let (outer_is_left, (a, b)) = (c.sides(outer, inner)?, c.operands()?);
            let mut expr = (if outer_is_left { a } else { b }).clone();
            if !super::createplan::can_hash(st, &expr) {
                return None;
            }
            // Cached values are told apart as the condition tells them apart (PG `paraminfo_get_equal_hashops`).
            if let ExprKind::Op(o) = &c.expr.kind {
                if st.ctx.env.collation_info(o.op.collation).is_some() && !crate::join::collations_agree(st, expr.collation, o.op.collation) {
                    expr.collation = o.op.collation;
                }
            }
            if !param_exprs.contains(&expr) {
                param_exprs.push(expr);
            }
            binary_mode |= !c.hashes;
        }
        for expr in lateral_vars {
            // Do not turn constant lateral placeholders (e.g. `generate_series((1), 1)`) into
            // Memoize cache keys (PG `join.out` 4768).
            if self.is_const_lateral(&expr) {
                continue;
            }
            if memoize_is_volatile(st, &expr) || !super::createplan::can_hash(st, &expr) {
                return None;
            }
            if !param_exprs.contains(&expr) {
                param_exprs.push(expr);
            }
            binary_mode = true;
        }
        // PG `paraminfo_get_equal_hashops`: extract outer-query Params buried inside
        // cache key expressions so the cache survives rescans when the outer Param is
        // constant across inner iterations. Only outer-level Columns (`levels_up > 0`)
        // are safe to evaluate as cache keys (SubPlan/InitPlan outputs may not have a
        // value yet); this is only an optimization, so unhashable outer Columns are
        // skipped rather than disabling Memoize.
        let mut outer_params: Vec<BoundExpr> = Vec::new();
        for key in &param_exprs {
            key.walk(&mut |e| {
                if let ExprKind::Column(c) = &e.kind {
                    if c.levels_up > 0 && !outer_params.contains(e) {
                        outer_params.push(e.clone());
                    }
                }
                true
            });
        }
        for expr in outer_params {
            if param_exprs.contains(&expr) {
                binary_mode = true;
            } else if pgarbor_types::compare::is_hashable(st.ctx.env, expr.ty).unwrap_or(false)
                && pgarbor_types::compare::has_equality(st.ctx.env, expr.ty.oid)
            {
                param_exprs.push(expr);
                binary_mode = true;
            }
        }
        Some((param_exprs, binary_mode))
    }

    /// PG `get_memoize_path`.
    fn get_memoize_path(&self, st: &PlannerState, innerrel: RelId, outerrel: RelId, inner_path: &Rc<Path>, outer_path: &Path, jointype: JoinType, extra: &JoinPathExtraData) -> Result<Option<Rc<Path>>> {
        if !st.ctx.options.enable_memoize || self.rels[outer_path.parent].rows < 2.0 {
            return Ok(None);
        }
        let (outer, inner) = (self.rels[outerrel].relids, self.rels[innerrel].relids);
        // `lateral_vars` of the inner rel, and `extract_lateral_vars_from_PHVs`.
        let entry = inner.single().and_then(|id| self.p.entry(id));
        let mut lateral_vars: Vec<BoundExpr> = entry.map(|e| e.reads.clone()).unwrap_or_default();
        lateral_vars.extend(self.p.computed_reads(inner));
        if inner_path.ppi_clauses.is_empty() && lateral_vars.is_empty() {
            return Ok(None);
        }
        if !extra.inner_unique && matches!(jointype, JoinType::Semi | JoinType::Anti) {
            return Ok(None);
        }
        if extra.inner_unique {
            if inner_path.required_outer.is_empty() {
                return Ok(None);
            }
            let known = |c: &usize| inner_path.ppi_clauses.iter().any(|k| self.p.clauses[*k].serial == self.p.clauses[*c].serial);
            if !extra.restrictlist.iter().all(known) {
                return Ok(None);
            }
        }
        if inner
            .iter()
            .filter_map(|id| self.p.entry(id))
            .any(|e| e.node.as_ref().is_some_and(|n| node_is_volatile_for_memoize(st, n)))
        {
            return Ok(None);
        }
        let own = entry.map(|e| e.quals.as_slice()).unwrap_or_default();
        if own.iter().chain(&inner_path.ppi_clauses).any(|c| memoize_is_volatile(st, &self.p.clauses[*c].expr)) {
            return Ok(None);
        }
        let Some((param_exprs, binary_mode)) = self.paraminfo_get_equal_hashops(st, inner_path, outer, inner, lateral_vars) else { return Ok(None) };
        if param_exprs.is_empty() {
            return Ok(None);
        }
        let mut path = self.create_memoize_path(st, inner_path, param_exprs.clone(), binary_mode, outer_path.rows)?;
        // PG `estimate_num_groups` caps each key's distinct count by its owning relation's filtered
        // or limited row estimate (e.g. `LIMIT 1` subquery in `join.out` 6163 or filtered `tt4` in
        // `join.out` 6217), and uses `pg_statistic.stadistinct` even on UNIQUE columns with NULLs
        // (e.g. `sj.a, sj.b` in `join.out` 8173). Recompute `rescan` with that tighter bound when available.
        let calls = outer_path.rows.max(1.0);
        let mut bound = 1.0f64;
        let mut tightened = false;
        let mut same_rel: Option<(u32, f64, f64, f64)> = None; // (entry_id, tuples, rows, largest_distinct)
        let mut all_same_rel = !param_exprs.is_empty();
        for expr in &param_exprs {
            // For a `Computed` PHV whose expression is a non-volatile `SubPlan` (e.g. `join.out` 7055
            // where `ss1` sits under `One-Time Filter: false`), `join_size::groups` conservatively
            // treats any `SubPlan` as volatile and returns `calls`. Bound by the PHV's `at` rel rows.
            if let ExprKind::Column(c) = &pgarbor_sql::predicate::strip_relabel(expr).kind
                && c.levels_up == 0
                && let Some(comp) = self.p.computed(super::relids::NullSets::entry(c.rt_index), c.attnum)
                && matches!(comp.expr.kind, ExprKind::SubPlan(_))
                && !memoize_is_volatile(st, &comp.expr)
            {
                let at_cap = self
                    .find_join_rel(comp.at)
                    .map(|r| if self.rels[r].is_dummy() { 1.0 } else { self.rels[r].rows.max(1.0) })
                    .or_else(|| comp.at.single().and_then(|id| self.p.entry(id)).map(|e| e.rows.max(1.0)));
                if let Some(cap) = at_cap.filter(|cap| *cap < calls) {
                    bound *= cap;
                    tightened = true;
                    all_same_rel = false;
                    continue;
                }
            }
            let Ok(plain) = self.p.plain(expr) else {
                tightened = false;
                break;
            };
            // Collect base relids from `plain` so outer-join nulling relids in `self.p.relids`
            // (e.g. `tt4.f1` under `tt3 LEFT JOIN tt4` in `join.out` 6217) do not mask the owning
            // base relation's filtered row estimate.
            let mut cols = Vec::new();
            plain.collect_columns(0, &mut cols);
            let base_relids = cols
                .iter()
                .filter(|c| c.levels_up == 0)
                .fold(Relids::EMPTY, |all, c| all.with(super::relids::NullSets::entry(c.rt_index)));
            let all_local = cols.iter().all(|c| c.levels_up == 0);
            let rel_info = if all_local {
                base_relids.single().and_then(|id| self.find_join_rel(Relids::one(id))).map(|r| (self.rels[r].rows.max(1.0), self.rels[r].tuples))
            } else {
                None
            };
            let rel_cap = rel_info.map(|(rows, _)| rows);
            // Per PG 18.7 `selfuncs.c:6314` (`get_variable_numdistinct`), recorded `stadistinct`
            // takes precedence over `UNIQUE` (which would ignore NULLs and return `tuples`).
            let recorded_distinct = if all_local
                && let ExprKind::Column(c) = &pgarbor_sql::predicate::strip_relabel(&plain).kind
                && let Some(entry_id) = base_relids.single()
                && let Some(scan) = self.p.scan_of(entry_id)
                && let crate::logical::ScanSource::Table { table, is_virtual: false } = &scan.source
                && let Ok(Some(rel_est)) = crate::relstats::RelEstimate::of(st, table.oid)
                && let Some(stats) = st.ctx.env.snapshot().relation_stats(table.oid)
                && let Some(col_stat) = stats.column(c.attnum, false)
                && col_stat.distinct != 0.0
                && rel_est.tuples > 0.0
            {
                // Match PG `selfuncs.c:get_variable_numdistinct` (`rint(-stadistinct * ntuples)`).
                let d = if col_stat.distinct < 0.0 {
                    (-f64::from(col_stat.distinct) * rel_est.tuples).round_ties_even().max(1.0)
                } else {
                    f64::from(col_stat.distinct).min(rel_est.tuples)
                };
                Some((entry_id, rel_est.tuples, rel_info.map_or(rel_est.tuples, |(r, _)| r), d))
            } else {
                None
            };
            if let Some((entry_id, tuples, rows, d)) = recorded_distinct {
                let d = if param_exprs.len() == 1 {
                    let scaled = if rows < tuples && d > 0.0 && tuples > 0.0 {
                        d * (1.0 - ((tuples - rows) / tuples).powf(tuples / d))
                    } else {
                        d
                    };
                    scaled.min(rows)
                } else {
                    d
                };
                bound *= d;
                tightened = true;
                match &mut same_rel {
                    None => same_rel = Some((entry_id, tuples, rows, d)),
                    Some((prev_id, _, _, largest)) if *prev_id == entry_id => {
                        *largest = largest.max(d);
                    }
                    Some(_) => all_same_rel = false,
                }
                continue;
            }
            all_same_rel = false;
            // Per PG 18.7 `selfuncs.c:6415` (`get_variable_numdistinct`) + `costsize.c:2592`,
            // `SELFLAG_USED_DEFAULT` forces `ndistinct = calls` when the owning rel has >= 200 tuples.
            let small_rel = rel_info.is_some_and(|(rows, tuples)| {
                let n = if tuples > 0.0 { tuples } else { rows };
                n < 200.0
            });
            let (groups, guess) = self.estimate_num_groups(st, &[plain], calls)?;
            let est = match (guess, rel_cap) {
                (false, Some(cap)) => groups.min(cap),
                (false, None) => groups,
                (true, Some(cap)) if small_rel => cap,
                (true, _) => {
                    tightened = false;
                    break;
                }
            };
            bound *= est;
            if rel_cap.is_some_and(|cap| cap < calls) {
                tightened = true;
            }
        }
        if tightened {
            // Apply PG `estimate_num_groups` multi-column cap when all keys come from one rel.
            if all_same_rel && param_exprs.len() > 1 && let Some((_, tuples, rows, largest)) = same_rel {
                let most = (tuples * 0.1).max(largest).min(tuples);
                bound = bound.min(most);
                if rows < tuples && bound > 0.0 {
                    bound *= 1.0 - ((tuples - rows) / tuples).powf(tuples / bound);
                }
            }
            let ndistinct = bound.ceil().min(calls).max(1.0);
            let input = crate::join_cost::Input { cost: inner_path.cost, again: inner_path.rescan, rows: inner_path.rows, width: inner_path.width };
            let again = crate::join_cost::remembered(input, calls, ndistinct, st.ctx.options.hash_mem).input.again;
            if again.total < path.rescan.total {
                path.rescan = again;
            }
        }
        Ok(Some(Rc::new(path)))
    }

    /// PG `try_nestloop_path`.
    fn try_nestloop_path(&mut self, st: &PlannerState, joinrel: RelId, outer_path: &Rc<Path>, inner_path: &Rc<Path>, pathkeys: &[PathKey], jointype: JoinType, extra: &JoinPathExtraData) -> Result<()> {
        let (inner_paramrels, outer_paramrels) = (inner_path.required_outer, outer_path.required_outer);
        let ojrelid = extra.sjinfo.id;
        if ojrelid != 0 && (inner_paramrels.has(ojrelid) || outer_paramrels.has(ojrelid)) {
            return Ok(());
        }
        let outerrelids = outer_path.relids;
        let required_outer = calc_nestloop_required_outer(outerrelids, outer_paramrels, inner_paramrels);
        // `allow_star_schema_join`.
        let star = inner_paramrels.meets(outerrelids) && !inner_paramrels.minus(outerrelids).is_empty();
        if !required_outer.is_empty() && !required_outer.meets(extra.param_source_rels) && !star {
            return Ok(());
        }
        // The outer rows have nothing of the right side of a semijoin done in them to look up by.
        if inner_paramrels.meets(self.p.not_passed_on(outerrelids)) {
            return Ok(());
        }
        let workspace = self.initial_cost_nestloop(st, jointype, outer_path, inner_path, extra);
        let cost = Cost { startup: workspace.startup_cost, total: workspace.total_cost };
        if add_path_precheck(&self.rels[joinrel], workspace.disabled_nodes, cost, pathkeys, required_outer) {
            let path = self.create_nestloop_path(st, joinrel, jointype, &workspace, extra, outer_path, inner_path, pathkeys.to_vec(), required_outer)?;
            add_path(&mut self.rels[joinrel], path);
        }
        Ok(())
    }

    /// PG `try_partial_nestloop_path`.
    fn try_partial_nestloop_path(&mut self, st: &PlannerState, joinrel: RelId, outer_path: &Rc<Path>, inner_path: &Rc<Path>, pathkeys: &[PathKey], jointype: JoinType, extra: &JoinPathExtraData) -> Result<()> {
        if !inner_path.required_outer.within(outer_path.relids) || inner_path.required_outer.meets(self.p.not_passed_on(outer_path.relids)) {
            return Ok(());
        }
        let workspace = self.initial_cost_nestloop(st, jointype, outer_path, inner_path, extra);
        if !add_partial_path_precheck(&self.rels[joinrel], workspace.disabled_nodes, workspace.total_cost, pathkeys) {
            return Ok(());
        }
        let path = self.create_nestloop_path(st, joinrel, jointype, &workspace, extra, outer_path, inner_path, pathkeys.to_vec(), Relids::EMPTY)?;
        add_partial_path(&mut self.rels[joinrel], path);
        Ok(())
    }

    /// PG `try_mergejoin_path`.
    fn try_mergejoin_path(
        &mut self,
        st: &PlannerState,
        joinrel: RelId,
        (outer_path, outersortkeys): (&Rc<Path>, &[PathKey]),
        (inner_path, innersortkeys): (&Rc<Path>, &[PathKey]),
        pathkeys: &[PathKey],
        mergeclauses: &[usize],
        jointype: JoinType,
        extra: &JoinPathExtraData,
        is_partial: bool,
    ) -> Result<()> {
        let mut required_outer = Relids::EMPTY;
        if is_partial {
            // `try_partial_mergejoin_path`.
            if !inner_path.required_outer.is_empty() {
                return Ok(());
            }
        } else {
            let ojrelid = extra.sjinfo.id;
            if ojrelid != 0 && (inner_path.required_outer.has(ojrelid) || outer_path.required_outer.has(ojrelid)) {
                return Ok(());
            }
            required_outer = calc_non_nestloop_required_outer(outer_path, inner_path);
            if !required_outer.is_empty() && !required_outer.meets(extra.param_source_rels) {
                return Ok(());
            }
        }
        let (sorted, outer_presorted_keys) = pathkeys_count_contained_in(outersortkeys, &outer_path.pathkeys);
        let outersortkeys = if sorted { &[] } else { outersortkeys };
        let innersortkeys = if pathkeys_contained_in(innersortkeys, &inner_path.pathkeys) { &[] } else { innersortkeys };
        let workspace = self.initial_cost_mergejoin(st, jointype, mergeclauses, (outer_path, outersortkeys, outer_presorted_keys), (inner_path, innersortkeys))?;
        let useful = if is_partial {
            add_partial_path_precheck(&self.rels[joinrel], workspace.disabled_nodes, workspace.total_cost, pathkeys)
        } else {
            let cost = Cost { startup: workspace.startup_cost, total: workspace.total_cost };
            add_path_precheck(&self.rels[joinrel], workspace.disabled_nodes, cost, pathkeys, required_outer)
        };
        if !useful {
            return Ok(());
        }
        let path = self.create_mergejoin_path(
            st,
            joinrel,
            jointype,
            &workspace,
            extra,
            (outer_path, outersortkeys.to_vec(), outer_presorted_keys),
            (inner_path, innersortkeys.to_vec()),
            pathkeys.to_vec(),
            required_outer,
            mergeclauses.to_vec(),
        )?;
        if is_partial {
            add_partial_path(&mut self.rels[joinrel], path);
        } else {
            add_path(&mut self.rels[joinrel], path);
        }
        Ok(())
    }

    /// PG `try_hashjoin_path`.
    fn try_hashjoin_path(&mut self, st: &PlannerState, joinrel: RelId, outer_path: &Rc<Path>, inner_path: &Rc<Path>, hashclauses: &[usize], jointype: JoinType, extra: &JoinPathExtraData) -> Result<()> {
        let ojrelid = extra.sjinfo.id;
        if ojrelid != 0 && (inner_path.required_outer.has(ojrelid) || outer_path.required_outer.has(ojrelid)) {
            return Ok(());
        }
        let required_outer = calc_non_nestloop_required_outer(outer_path, inner_path);
        if !required_outer.is_empty() && !required_outer.meets(extra.param_source_rels) {
            return Ok(());
        }
        let workspace = self.initial_cost_hashjoin(st, hashclauses, outer_path, inner_path, false);
        let cost = Cost { startup: workspace.startup_cost, total: workspace.total_cost };
        if add_path_precheck(&self.rels[joinrel], workspace.disabled_nodes, cost, &[], required_outer) {
            let path = self.create_hashjoin_path(st, joinrel, jointype, &workspace, extra, outer_path, inner_path, false, required_outer, hashclauses.to_vec())?;
            add_path(&mut self.rels[joinrel], path);
        }
        Ok(())
    }

    /// PG `try_partial_hashjoin_path`.
    fn try_partial_hashjoin_path(
        &mut self,
        st: &PlannerState,
        joinrel: RelId,
        outer_path: &Rc<Path>,
        inner_path: &Rc<Path>,
        hashclauses: &[usize],
        jointype: JoinType,
        extra: &JoinPathExtraData,
        parallel_hash: bool,
    ) -> Result<()> {
        if !inner_path.required_outer.is_empty() {
            return Ok(());
        }
        let workspace = self.initial_cost_hashjoin(st, hashclauses, outer_path, inner_path, parallel_hash);
        if !add_partial_path_precheck(&self.rels[joinrel], workspace.disabled_nodes, workspace.total_cost, &[]) {
            return Ok(());
        }
        let path = self.create_hashjoin_path(st, joinrel, jointype, &workspace, extra, outer_path, inner_path, parallel_hash, Relids::EMPTY, hashclauses.to_vec())?;
        add_partial_path(&mut self.rels[joinrel], path);
        Ok(())
    }

    /// The path of a side that has to be made unique, for `JOIN_UNIQUE_OUTER` and `JOIN_UNIQUE_INNER`.
    fn unique_side(&mut self, st: &PlannerState, rel: RelId, path: Rc<Path>, wanted: bool, extra: &JoinPathExtraData) -> Result<Option<Rc<Path>>> {
        match (wanted, extra.special) {
            (true, Some(special)) => self.create_unique_path(st, rel, special),
            (true, None) => Ok(None),
            (false, _) => Ok(Some(path)),
        }
    }

    /// Whether partial paths of the outer rel can make partial paths of the join.
    fn considers_partial(&self, joinrel: RelId, outerrel: RelId) -> bool {
        self.rels[joinrel].consider_parallel && !self.rels[outerrel].partial_pathlist.is_empty() && self.rels[joinrel].lateral_relids.is_empty()
    }

    /// PG `sort_inner_and_outer`.
    fn sort_inner_and_outer(&mut self, st: &PlannerState, joinrel: RelId, outerrel: RelId, innerrel: RelId, save_jointype: JoinType, extra: &JoinPathExtraData) -> Result<()> {
        if extra.mergeclause_list.is_empty() {
            return Ok(());
        }
        let (outer, inner) = (self.rels[outerrel].relids, self.rels[innerrel].relids);
        let (Some(outer_path), Some(inner_path)) = (self.rels[outerrel].cheapest_total_path.clone(), self.rels[innerrel].cheapest_total_path.clone()) else { return Ok(()) };
        if outer_path.required_outer.meets(inner) || inner_path.required_outer.meets(outer) {
            return Ok(());
        }
        let Some(outer_path) = self.unique_side(st, outerrel, outer_path, save_jointype == JoinType::UniqueOuter, extra)? else { return Ok(()) };
        let Some(inner_path) = self.unique_side(st, innerrel, inner_path, save_jointype == JoinType::UniqueInner, extra)? else { return Ok(()) };
        let jointype = save_jointype.plain();
        let mut partial: Option<(Rc<Path>, Rc<Path>)> = None;
        if self.considers_partial(joinrel, outerrel) && !matches!(save_jointype, JoinType::UniqueOuter | JoinType::Full | JoinType::Right | JoinType::RightAnti) {
            let cheapest_safe_inner = if inner_path.parallel_safe {
                Some(Rc::clone(&inner_path))
            } else if save_jointype != JoinType::UniqueInner {
                get_cheapest_parallel_safe_total_inner(&self.rels[innerrel].pathlist)
            } else {
                None
            };
            partial = self.rels[outerrel].partial_pathlist.first().cloned().zip(cheapest_safe_inner);
        }
        let all_pathkeys = self.select_outer_pathkeys_for_merge(&extra.mergeclause_list, self.rels[joinrel].relids, outer, inner);
        for front in 0..all_pathkeys.len() {
            let mut outerkeys = all_pathkeys.clone();
            let front_pathkey = outerkeys.remove(front);
            outerkeys.insert(0, front_pathkey);
            let cur_mergeclauses = self.find_mergeclauses_for_outer_pathkeys(&outerkeys, &extra.mergeclause_list, outer, inner);
            let innerkeys = self.make_inner_pathkeys_for_merge(&cur_mergeclauses, &outerkeys, outer, inner);
            let merge_pathkeys = self.build_join_pathkeys(joinrel, jointype, &outerkeys);
            self.try_mergejoin_path(st, joinrel, (&outer_path, &outerkeys), (&inner_path, &innerkeys), &merge_pathkeys, &cur_mergeclauses, jointype, extra, false)?;
            if let Some((partial_outer, safe_inner)) = &partial {
                self.try_mergejoin_path(st, joinrel, (partial_outer, &outerkeys), (safe_inner, &innerkeys), &merge_pathkeys, &cur_mergeclauses, jointype, extra, true)?;
            }
        }
        Ok(())
    }

    /// PG `generate_mergejoin_paths`.
    fn generate_mergejoin_paths(
        &mut self,
        st: &PlannerState,
        joinrel: RelId,
        innerrel: RelId,
        outerpath: &Rc<Path>,
        save_jointype: JoinType,
        extra: &JoinPathExtraData,
        useallclauses: bool,
        inner_cheapest_total: &Rc<Path>,
        merge_pathkeys: &[PathKey],
        is_partial: bool,
    ) -> Result<()> {
        let jointype = save_jointype.plain();
        let (outer, inner) = (outerpath.relids, self.rels[innerrel].relids);
        let mergeclauses = self.find_mergeclauses_for_outer_pathkeys(&outerpath.pathkeys, &extra.mergeclause_list, outer, inner);
        if mergeclauses.is_empty() && jointype != JoinType::Full {
            return Ok(());
        }
        if useallclauses && mergeclauses.len() != extra.mergeclause_list.len() {
            return Ok(());
        }
        let innersortkeys = self.make_inner_pathkeys_for_merge(&mergeclauses, &outerpath.pathkeys, outer, inner);
        self.try_mergejoin_path(st, joinrel, (outerpath, &[]), (inner_cheapest_total, &innersortkeys), merge_pathkeys, &mergeclauses, jointype, extra, is_partial)?;
        if save_jointype == JoinType::UniqueInner {
            return Ok(());
        }
        let sorted = pathkeys_contained_in(&innersortkeys, &inner_cheapest_total.pathkeys);
        let mut cheapest_startup_inner = sorted.then(|| Rc::clone(inner_cheapest_total));
        let mut cheapest_total_inner = cheapest_startup_inner.clone();
        let num_sortkeys = innersortkeys.len();
        for sortkeycnt in (1..=num_sortkeys).rev() {
            let trialsortkeys = &innersortkeys[..sortkeycnt];
            let mut newclauses: Option<Vec<usize>> = None;
            let clauses_now = |s: &PlannerInfo| {
                if sortkeycnt < num_sortkeys { s.trim_mergeclauses_for_inner_pathkeys(&mergeclauses, trialsortkeys, outer, inner) } else { mergeclauses.clone() }
            };
            let innerpath = get_cheapest_path_for_pathkeys(&self.rels[innerrel].pathlist, trialsortkeys, Relids::EMPTY, CostSelector::Total, is_partial);
            if let Some(innerpath) = innerpath {
                if cheapest_total_inner.as_ref().is_none_or(|c| compare_path_costs(&innerpath, c, CostSelector::Total).is_lt()) {
                    let clauses = clauses_now(self);
                    self.try_mergejoin_path(st, joinrel, (outerpath, &[]), (&innerpath, &[]), merge_pathkeys, &clauses, jointype, extra, is_partial)?;
                    newclauses = Some(clauses);
                    cheapest_total_inner = Some(innerpath);
                }
            }
            let innerpath = get_cheapest_path_for_pathkeys(&self.rels[innerrel].pathlist, trialsortkeys, Relids::EMPTY, CostSelector::Startup, is_partial);
            if let Some(innerpath) = innerpath {
                if cheapest_startup_inner.as_ref().is_none_or(|c| compare_path_costs(&innerpath, c, CostSelector::Startup).is_lt()) {
                    if !cheapest_total_inner.as_ref().is_some_and(|c| Rc::ptr_eq(c, &innerpath)) {
                        let clauses = newclauses.unwrap_or_else(|| clauses_now(self));
                        self.try_mergejoin_path(st, joinrel, (outerpath, &[]), (&innerpath, &[]), merge_pathkeys, &clauses, jointype, extra, is_partial)?;
                    }
                    cheapest_startup_inner = Some(innerpath);
                }
            }
            if useallclauses {
                break;
            }
        }
        Ok(())
    }

    /// PG `match_unsorted_outer`.
    fn match_unsorted_outer(&mut self, st: &PlannerState, joinrel: RelId, outerrel: RelId, innerrel: RelId, save_jointype: JoinType, extra: &JoinPathExtraData) -> Result<()> {
        if save_jointype == JoinType::RightSemi {
            return Ok(());
        }
        let nestjoin_ok = !matches!(save_jointype, JoinType::Right | JoinType::RightAnti | JoinType::Full);
        let useallclauses = !nestjoin_ok;
        let jointype = save_jointype.plain();
        let (outer, inner) = (self.rels[outerrel].relids, self.rels[innerrel].relids);
        let mut inner_cheapest_total = self.rels[innerrel].cheapest_total_path.clone().filter(|p| !p.required_outer.meets(outer));
        let mut matpath: Option<Rc<Path>> = None;
        if save_jointype == JoinType::UniqueInner {
            let Some(path) = inner_cheapest_total.take() else { return Ok(()) };
            inner_cheapest_total = self.unique_side(st, innerrel, path, true, extra)?;
            if inner_cheapest_total.is_none() {
                return Ok(());
            }
        } else if nestjoin_ok && st.ctx.options.enable_material {
            matpath = inner_cheapest_total.as_ref().filter(|p| !p.materializes_output()).map(|p| Rc::new(self.create_material_path(st, p)));
        }
        for mut outerpath in self.rels[outerrel].pathlist.clone() {
            if outerpath.required_outer.meets(inner) {
                continue;
            }
            if save_jointype == JoinType::UniqueOuter {
                if !self.rels[outerrel].cheapest_total_path.as_ref().is_some_and(|c| Rc::ptr_eq(c, &outerpath)) {
                    continue;
                }
                let Some(unique) = self.unique_side(st, outerrel, outerpath, true, extra)? else { continue };
                outerpath = unique;
            }
            let merge_pathkeys = self.build_join_pathkeys(joinrel, jointype, &outerpath.pathkeys);
            if save_jointype == JoinType::UniqueInner {
                if let Some(innerpath) = &inner_cheapest_total {
                    self.try_nestloop_path(st, joinrel, &outerpath, innerpath, &merge_pathkeys, jointype, extra)?;
                }
            } else if nestjoin_ok {
                for innerpath in self.rels[innerrel].cheapest_parameterized_paths.clone() {
                    self.try_nestloop_path(st, joinrel, &outerpath, &innerpath, &merge_pathkeys, jointype, extra)?;
                    if let Some(mpath) = self.get_memoize_path(st, innerrel, outerrel, &innerpath, &outerpath, jointype, extra)? {
                        self.try_nestloop_path(st, joinrel, &outerpath, &mpath, &merge_pathkeys, jointype, extra)?;
                    }
                }
                if let Some(matpath) = &matpath {
                    self.try_nestloop_path(st, joinrel, &outerpath, matpath, &merge_pathkeys, jointype, extra)?;
                }
            }
            if save_jointype == JoinType::UniqueOuter {
                continue;
            }
            if let Some(innerpath) = &inner_cheapest_total {
                self.generate_mergejoin_paths(st, joinrel, innerrel, &outerpath, save_jointype, extra, useallclauses, innerpath, &merge_pathkeys, false)?;
            }
        }
        if self.considers_partial(joinrel, outerrel) && !matches!(save_jointype, JoinType::UniqueOuter | JoinType::Full | JoinType::Right | JoinType::RightAnti) {
            if nestjoin_ok {
                self.consider_parallel_nestloop(st, joinrel, outerrel, innerrel, save_jointype, extra)?;
            }
            if !inner_cheapest_total.as_ref().is_some_and(|p| p.parallel_safe) {
                if save_jointype == JoinType::UniqueInner {
                    return Ok(());
                }
                inner_cheapest_total = get_cheapest_parallel_safe_total_inner(&self.rels[innerrel].pathlist);
            }
            if let Some(innerpath) = inner_cheapest_total {
                self.consider_parallel_mergejoin(st, joinrel, outerrel, innerrel, save_jointype, extra, &innerpath)?;
            }
        }
        Ok(())
    }

    /// PG `consider_parallel_mergejoin`.
    fn consider_parallel_mergejoin(&mut self, st: &PlannerState, joinrel: RelId, outerrel: RelId, innerrel: RelId, jointype: JoinType, extra: &JoinPathExtraData, inner_cheapest_total: &Rc<Path>) -> Result<()> {
        for outerpath in self.rels[outerrel].partial_pathlist.clone() {
            let merge_pathkeys = self.build_join_pathkeys(joinrel, jointype, &outerpath.pathkeys);
            self.generate_mergejoin_paths(st, joinrel, innerrel, &outerpath, jointype, extra, false, inner_cheapest_total, &merge_pathkeys, true)?;
        }
        Ok(())
    }

    /// PG `consider_parallel_nestloop`.
    fn consider_parallel_nestloop(&mut self, st: &PlannerState, joinrel: RelId, outerrel: RelId, innerrel: RelId, save_jointype: JoinType, extra: &JoinPathExtraData) -> Result<()> {
        let jointype = save_jointype.plain();
        let outer = self.rels[outerrel].relids;
        let Some(inner_cheapest_total) = self.rels[innerrel].cheapest_total_path.clone() else { return Ok(()) };
        let keeps = save_jointype != JoinType::UniqueInner
            && st.ctx.options.enable_material
            && inner_cheapest_total.parallel_safe
            && !inner_cheapest_total.required_outer.meets(outer)
            && !inner_cheapest_total.materializes_output();
        let matpath = keeps.then(|| Rc::new(self.create_material_path(st, &inner_cheapest_total)));
        for outerpath in self.rels[outerrel].partial_pathlist.clone() {
            let pathkeys = self.build_join_pathkeys(joinrel, jointype, &outerpath.pathkeys);
            for mut innerpath in self.rels[innerrel].cheapest_parameterized_paths.clone() {
                if !innerpath.parallel_safe {
                    continue;
                }
                if save_jointype == JoinType::UniqueInner {
                    if !Rc::ptr_eq(&innerpath, &inner_cheapest_total) {
                        continue;
                    }
                    let Some(unique) = self.unique_side(st, innerrel, innerpath, true, extra)? else { continue };
                    innerpath = unique;
                }
                self.try_partial_nestloop_path(st, joinrel, &outerpath, &innerpath, &pathkeys, jointype, extra)?;
                if let Some(mpath) = self.get_memoize_path(st, innerrel, outerrel, &innerpath, &outerpath, jointype, extra)? {
                    self.try_partial_nestloop_path(st, joinrel, &outerpath, &mpath, &pathkeys, jointype, extra)?;
                }
            }
            if let Some(matpath) = &matpath {
                self.try_partial_nestloop_path(st, joinrel, &outerpath, matpath, &pathkeys, jointype, extra)?;
            }
        }
        Ok(())
    }

    /// PG `hash_inner_and_outer`.
    fn hash_inner_and_outer(&mut self, st: &PlannerState, joinrel: RelId, outerrel: RelId, innerrel: RelId, save_jointype: JoinType, extra: &JoinPathExtraData) -> Result<()> {
        let relids = self.rels[joinrel].relids;
        let (outer, inner) = (self.rels[outerrel].relids, self.rels[innerrel].relids);
        let usable = |p: &mut PlannerInfo, c: &usize| {
            let c = &p.p.clauses[*c];
            if (save_jointype.is_outer_join() && c.filters_in(relids))
                || !c.hashes
                || !(super::createplan::can_compare(st, c) || user_alias_hashable(st, c))
            {
                return false;
            }
            let Some(outer_is_left) = c.sides(outer, inner) else { return false };
            // PG joinpath.c:2371-2373: a clause whose outer side is on the right needs a commutator.
            if !outer_is_left {
                let op = match &c.expr.kind {
                    ExprKind::Op(o) => o.op.op,
                    _ => return false,
                };
                if !p.p.ops.facts(st, op).is_some_and(|f| f.commutator != 0) {
                    return false;
                }
            }
            true
        };
        let hashclauses: Vec<usize> = extra.restrictlist.iter().copied().filter(|c| usable(self, c)).collect();
        if hashclauses.is_empty() {
            return Ok(());
        }
        let cheapest_startup_outer = self.rels[outerrel].cheapest_startup_path.clone();
        let (Some(cheapest_total_outer), Some(mut cheapest_total_inner)) = (self.rels[outerrel].cheapest_total_path.clone(), self.rels[innerrel].cheapest_total_path.clone()) else {
            return Ok(());
        };
        if cheapest_total_outer.required_outer.meets(inner) || cheapest_total_inner.required_outer.meets(outer) {
            return Ok(());
        }
        let jointype = save_jointype.plain();
        match save_jointype {
            JoinType::UniqueOuter => {
                let Some(unique) = self.unique_side(st, outerrel, cheapest_total_outer, true, extra)? else { return Ok(()) };
                self.try_hashjoin_path(st, joinrel, &unique, &cheapest_total_inner, &hashclauses, jointype, extra)?;
            }
            JoinType::UniqueInner => {
                let Some(unique) = self.unique_side(st, innerrel, cheapest_total_inner, true, extra)? else { return Ok(()) };
                cheapest_total_inner = unique;
                self.try_hashjoin_path(st, joinrel, &cheapest_total_outer, &cheapest_total_inner, &hashclauses, jointype, extra)?;
                if let Some(startup) = cheapest_startup_outer.filter(|s| !Rc::ptr_eq(s, &cheapest_total_outer)) {
                    self.try_hashjoin_path(st, joinrel, &startup, &cheapest_total_inner, &hashclauses, jointype, extra)?;
                }
            }
            _ => {
                if let Some(startup) = &cheapest_startup_outer {
                    self.try_hashjoin_path(st, joinrel, startup, &cheapest_total_inner, &hashclauses, jointype, extra)?;
                }
                for outerpath in self.rels[outerrel].cheapest_parameterized_paths.clone() {
                    if outerpath.required_outer.meets(inner) {
                        continue;
                    }
                    for innerpath in self.rels[innerrel].cheapest_parameterized_paths.clone() {
                        let done = cheapest_startup_outer.as_ref().is_some_and(|s| Rc::ptr_eq(s, &outerpath)) && Rc::ptr_eq(&innerpath, &cheapest_total_inner);
                        if !innerpath.required_outer.meets(outer) && !done {
                            self.try_hashjoin_path(st, joinrel, &outerpath, &innerpath, &hashclauses, jointype, extra)?;
                        }
                    }
                }
            }
        }
        if !self.considers_partial(joinrel, outerrel) || matches!(save_jointype, JoinType::UniqueOuter | JoinType::RightSemi) {
            return Ok(());
        }
        let Some(cheapest_partial_outer) = self.rels[outerrel].partial_pathlist.first().cloned() else { return Ok(()) };
        let cheapest_partial_inner = self.rels[innerrel].partial_pathlist.first().cloned();
        if save_jointype != JoinType::UniqueInner && st.ctx.options.parallel.hash && shares_hash_table(jointype) {
            if let Some(partial_inner) = cheapest_partial_inner {
                self.try_partial_hashjoin_path(st, joinrel, &cheapest_partial_outer, &partial_inner, &hashclauses, jointype, extra, true)?;
            }
        }
        let cheapest_safe_inner = if matches!(save_jointype, JoinType::Full | JoinType::Right | JoinType::RightAnti) {
            None
        } else if cheapest_total_inner.parallel_safe {
            Some(cheapest_total_inner)
        } else if save_jointype != JoinType::UniqueInner {
            get_cheapest_parallel_safe_total_inner(&self.rels[innerrel].pathlist)
        } else {
            None
        };
        if let Some(safe_inner) = cheapest_safe_inner {
            self.try_partial_hashjoin_path(st, joinrel, &cheapest_partial_outer, &safe_inner, &hashclauses, jointype, extra, false)?;
        }
        Ok(())
    }

    /// PG `select_mergejoin_clauses`: the conditions a merge join can go by, and whether there can be one.
    fn select_mergejoin_clauses(&mut self, st: &PlannerState, joinrel: Relids, (outer, inner): (Relids, Relids), restrictlist: &[usize], jointype: JoinType) -> (Vec<usize>, bool) {
        let mut result_list = Vec::new();
        // An equality of two types is no key here, and still lets a RIGHT or FULL join run (`join::two_types`).
        let (mut have_nonmergeable_joinclause, mut hashed) = (false, false);
        for id in restrictlist {
            let c = &self.p.clauses[*id];
            if jointype.is_outer_join() && c.filters_in(joinrel) {
                continue;
            }
            if !c.joins || c.families.is_empty() || !super::createplan::can_compare(st, c) {
                match c.sides(outer, inner) {
                    Some(outer_is_left) => {
                        if let Some(op) = crate::join::equality_of_two_types(&c.expr) {
                            (have_nonmergeable_joinclause, hashed) = (have_nonmergeable_joinclause || !op.can_merge, hashed || op.can_hash);
                        } else if c.joins && !c.expr.is_volatile_around_sublinks() && let ExprKind::Op(o) = &c.expr.kind {
                            let info = st.ctx.env.operator_info(o.op.op);
                            let commutable = info.as_ref().is_some_and(|i| i.name == "=" && (outer_is_left || i.commutator != 0));
                            have_nonmergeable_joinclause |= !(commutable && info.as_ref().is_some_and(|i| i.can_merge));
                            hashed |= commutable && info.as_ref().is_some_and(|i| i.can_hash);
                        } else {
                            have_nonmergeable_joinclause |= !matches!(c.expr.kind, ExprKind::Const(_));
                        }
                    }
                    None => have_nonmergeable_joinclause |= !matches!(c.expr.kind, ExprKind::Const(_)),
                }
                continue;
            }
            // `EC_MUST_BE_REDUNDANT`.
            let must_be_redundant = |class: Option<usize>| class.is_none_or(|id| self.p.classes.get(id).has_const);
            let Some(outer_is_left) = c.sides(outer, inner) else {
                have_nonmergeable_joinclause = true;
                continue;
            };
            // PG joinpath.c:2671-2676: if clause has form "inner op outer", require valid commutator.
            if !outer_is_left {
                let commutable = matches!(&c.expr.kind, ExprKind::Op(o) if self.p.ops.facts(st, o.op.op).is_some_and(|f| f.commutator != 0));
                if !commutable {
                    have_nonmergeable_joinclause = true;
                    continue;
                }
            }
            if must_be_redundant(c.left_class) || must_be_redundant(c.right_class) {
                have_nonmergeable_joinclause = true;
                continue;
            }
            result_list.push(*id);
        }
        // A clause that only hashes leaves no hash keys here: a merge join without them stands in for PG's hash join.
        let stands_in = hashed && !result_list.iter().any(|c| self.p.clauses[*c].hashes);
        let mergejoin_allowed = match jointype {
            JoinType::RightSemi => false,
            JoinType::Right | JoinType::RightAnti | JoinType::Full => !have_nonmergeable_joinclause || stands_in,
            _ => true,
        };
        (result_list, mergejoin_allowed)
    }

    /// PG `innerrel_is_unique`: the conditions leave at most one row of `innerrel` for each outer row.
    fn innerrel_is_unique(&mut self, st: &PlannerState, joinrelids: Relids, outerrelids: Relids, innerrel: RelId, outer_join: bool, restrictlist: &[usize]) -> Result<bool> {
        if restrictlist.is_empty() && self.rels[innerrel].is_join() {
            return Ok(false);
        }
        let innerrelids = self.rels[innerrel].relids;
        let Some(entry) = innerrelids.single().and_then(|id| self.p.entry(id)) else { return Ok(false) };
        let member = self.rels[innerrel].child.clone();
        let known = (member.is_some().then_some(innerrel), innerrelids, outerrelids);
        if let Some(known) = self.unique_for_rels.get(&known) {
            return Ok(*known);
        }
        let mut keys = Vec::new();
        for c in restrictlist.iter().map(|c| &self.p.clauses[*c]) {
            if (outer_join && c.filters_in(joinrelids)) || !c.joins || c.families.is_empty() {
                continue;
            }
            let (Some(outer_is_left), Some((a, b))) = (c.sides(outerrelids, innerrelids), c.operands()) else { continue };
            keys.push((self.p.plain(&c.compared(if outer_is_left { b } else { a }))?, c.families.to_vec()));
        }
        let unique = match &member {
            _ if keys.is_empty() => false,
            // A member goes by its own indexes.
            Some(child) => match innerrelids.single().and_then(|id| child.members.get(&id)) {
                Some((scan, _)) => {
                    for (key, _) in &mut keys {
                        *key = child.adjust(key.clone())?;
                    }
                    let plan = LogicalPlan { node: LogicalNode::Scan(Box::new(scan.as_ref().clone())), ..entry.plan.clone() };
                    crate::join::is_unique_by(st, &plan, &keys)
                }
                None => false,
            },
            None => crate::join::is_unique_by(st, &entry.plan, &keys),
        };
        self.unique_for_rels.insert(known, unique);
        Ok(unique)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{PlanContext, PlanOptions};
    use crate::logical::{LogicalNode, LogicalPlan};
    use crate::optimizer::initsplan::{Clause, Problem};
    use pgarbor_sql::ir::{OpExpr, OpRef};
    use pgarbor_types::TypeId;

    #[test]
    fn paraminfo_extracts_outer_column_as_extra_binary_cache_key() -> Result<()> {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let ctx = PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: PlanOptions::default(),
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let st = PlannerState::new(&ctx);
        let lp = Rc::new(LogicalPlan {
            node: LogicalNode::Scan(Box::new(crate::logical::LogicalScan {
                rt_index: 0,
                source: crate::logical::ScanSource::OneRow,
                quals: Vec::new(),
                policies: Vec::new(),
                with_rowid: false,
                system: Vec::new(),
                reads: None,
            })),
            vars: Vec::new(),
            out: Vec::new(),
            rels: Vec::new(),
            level: 1,
        });
        let t2_hundred = BoundExpr::column(0, 2, 1, TypeId::INT4);
        let t0_ten = BoundExpr::column(1, 1, 2, TypeId::INT4);
        let t1_unique1 = BoundExpr::column(0, 1, 1, TypeId::INT4);
        let plus = OpRef { op: 551, name: "+".into(), proc: 177, strict: true, collation: 0, volatility: pgarbor_types::catalog_data::Volatility::Immutable };
        let sum_expr = BoundExpr::new(ExprKind::Op(Box::new(OpExpr { op: plus, args: vec![t2_hundred, t0_ten.clone()] })), TypeId::INT4);
        let eq = OpRef { op: 96, name: "=".into(), proc: 65, strict: true, collation: 0, volatility: pgarbor_types::catalog_data::Volatility::Immutable };
        let join_expr = BoundExpr::new(ExprKind::Op(Box::new(OpExpr { op: eq, args: vec![sum_expr.clone(), t1_unique1] })), TypeId::BOOL);
        let clause = Clause {
            expr: join_expr,
            required: Relids::one(1).with(2),
            relids: Relids::one(1).with(2),
            left: Relids::one(2),
            right: Relids::one(1),
            outer: Relids::EMPTY,
            joins: true,
            filters: false,
            constant: false,
            families: Rc::new(vec![1976]),
            hashes: true,
            security: 0,
            left_class: None,
            right_class: None,
            serial: 1,
            made_for: None,
            selectivity: None,
            has_clone: false,
            is_clone: false,
            incompatible: Relids::EMPTY,
        };
        let p = Problem {
            level: 1,
            entries: Vec::new(),
            nulls: super::super::relids::NullSets::new(),
            base: Relids::one(1).with(2),
            outer: Relids::EMPTY,
            specials: Vec::new(),
            fixed: Relids::EMPTY,
            clauses: vec![clause],
            domains: Vec::new(),
            classes: Default::default(),
            ops: Default::default(),
            computed: Vec::new(),
            join_scopes: Vec::new(),
            seen: Default::default(),
            needed: Default::default(),
            needed_order: Vec::new(),
            security: 0,
            last_serial: 1,
            waiting: [Vec::new(), Vec::new(), Vec::new()],
            limits: (0, 0),
            shares: None,
            view: None,
        };
        let mut root = PlannerInfo::new(p, lp, &crate::paths::Goal::default());
        let inner_rel = root.add_rel(super::super::pathnodes::RelOptInfo::new(
            super::super::pathnodes::RelOptKind::BaseRel,
            Relids::one(1),
            10.0,
            8.0,
        ));
        let mut inner_path = root.blank_path(inner_rel, super::super::pathnodes::PathNode::Dummy);
        inner_path.ppi_clauses = vec![0];
        let (keys, binary) = root.paraminfo_get_equal_hashops(&st, &inner_path, Relids::one(2), Relids::one(1), Vec::new()).unwrap();
        assert_eq!(keys, vec![sum_expr, t0_ten]);
        assert!(binary);
        // Constant lateral placeholder expressions must not become Memoize cache keys.
        let const_phv = BoundExpr::constant(pgarbor_types::Datum::Int4(1), TypeId::INT4);
        let mut empty_path = root.blank_path(inner_rel, super::super::pathnodes::PathNode::Dummy);
        empty_path.ppi_clauses = Vec::new();
        let (const_keys, _) = root
            .paraminfo_get_equal_hashops(&st, &empty_path, Relids::one(2), Relids::one(1), vec![const_phv])
            .unwrap();
        assert!(const_keys.is_empty());
        // NULL placeholder keys (e.g. outer-join removed Var `NULL::integer`) remain cache keys.
        let null_phv = BoundExpr::null(TypeId::INT4);
        let (null_keys, null_binary) = root
            .paraminfo_get_equal_hashops(&st, &empty_path, Relids::one(2), Relids::one(1), vec![null_phv.clone()])
            .unwrap();
        assert_eq!(null_keys, vec![null_phv]);
        assert!(null_binary);
        Ok(())
    }

    #[test]
    fn memoize_volatility_allows_immutable_initplan_and_rejects_volatile_or_correlated() -> Result<()> {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let ctx = PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: PlanOptions::default(),
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let mut st = PlannerState::new(&ctx);
        let dummy = crate::plan::PlanNode::new(
            crate::plan::NodeKind::Result(crate::plan::ResultNode {
                exprs: Vec::new(),
                one_time_filter: None,
                unscanned: Vec::new(),
            }),
            Vec::new(),
        );
        st.subplans.push(crate::plan::SubPlanDef {
            id: 0,
            plan_num: 0,
            kind: pgarbor_sql::ir::SubLinkKind::Scalar,
            plan: dummy.clone(),
            n_params: 0,
            is_initplan: true,
            volatility: pgarbor_types::catalog_data::Volatility::Immutable,
        });
        st.subplans.push(crate::plan::SubPlanDef {
            id: 1,
            plan_num: 1,
            kind: pgarbor_sql::ir::SubLinkKind::Scalar,
            plan: dummy,
            n_params: 0,
            is_initplan: true,
            volatility: pgarbor_types::catalog_data::Volatility::Volatile,
        });
        let mk = |plan_id: u32, args: Vec<BoundExpr>| {
            BoundExpr::new(
                ExprKind::SubPlan(Box::new(pgarbor_sql::ir::SubPlanRef {
                    plan_id,
                    kind: pgarbor_sql::ir::SubLinkKind::Scalar,
                    test: None,
                    ops: Vec::new(),
                    eq_ops: Vec::new(),
                    args,
                    use_hash: false,
                    unknown_eq_false: false,
                })),
                TypeId::INT4,
            )
        };
        assert!(!memoize_is_volatile(&st, &mk(0, Vec::new())));
        assert!(memoize_is_volatile(&st, &mk(1, Vec::new())));
        assert!(!memoize_is_volatile(&st, &mk(0, vec![BoundExpr::constant(pgarbor_types::Datum::Int4(1), TypeId::INT4)])));
        assert!(memoize_is_volatile(&st, &mk(0, vec![mk(1, Vec::new())])));
        Ok(())
    }

    #[test]
    fn select_mergejoin_clauses_checks_commutator_for_user_operator() -> Result<()> {
        use pgarbor_catalog::ddl::ext_spec::{DefItem, DefVal, QName};
        use pgarbor_types::names::TypeName;

        let (mut kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let tn = |name: &str| TypeName {
            schema: if name == "int8" { None } else { Some("public".to_string()) },
            name: name.to_string(),
            quoted: false,
            typmods: Vec::new(),
            deferred_typmod: None,
            array_dims: 0,
            interval_range: None,
        };
        let def = |name: &str, value: Option<DefVal>| DefItem { name: name.to_string(), value, pos: None, arg_pos: None };
        let qn = |name: &str| QName { schema: Some("public".to_string()), name: name.to_string() };
        let mut a1 = 0;
        let mut op_oid = 0;
        let mk_io = |name: &str, arg: pgarbor_common::Oid, ret: pgarbor_common::Oid, body: &str| pgarbor_catalog::model::Function {
            oid: 0,
            name: name.to_string(),
            namespace: 2200,
            owner: 10,
            kind: pgarbor_catalog::model::FuncKind::Function,
            language: 12,
            args: vec![pgarbor_catalog::model::FuncArg {
                name: String::new(),
                type_oid: arg,
                mode: pgarbor_catalog::model::ArgMode::In,
                default: None,
            }],
            ret,
            retset: false,
            volatility: pgarbor_catalog::model::FuncVolatility::Immutable,
            strict: true,
            security_definer: false,
            leakproof: false,
            parallel: b's',
            cost: 1.0,
            rows: 0.0,
            support: 0,
            body: body.to_string(),
            probin: None,
            sql_body: None,
            extensions: Vec::new(),
            config: Vec::new(),
            acl: None,
            depends_on: Vec::new(),
        };
        let (_, env) = pgarbor_catalog::testing::run(&mut kv, &env, |t| {
            let s1 = t.create_shell_type(&qn("int8alias1"))?;
            t.create_function(&mk_io("int8alias1in", 2275, s1, "int8in"), false)?;
            t.create_function(&mk_io("int8alias1out", s1, 2275, "int8out"), false)?;
            a1 = t.create_base_type(&qn("int8alias1"), &[
                def("input", Some(DefVal::Oper(qn("int8alias1in")))),
                def("output", Some(DefVal::Oper(qn("int8alias1out")))),
                def("like", Some(DefVal::Type { tn: tn("int8"), setof: false, qname: None })),
            ])?;
            let mut eq_fn = mk_io("int8alias1eq", 20, 16, "int8eq");
            eq_fn.args.push(pgarbor_catalog::model::FuncArg {
                name: String::new(),
                type_oid: a1,
                mode: pgarbor_catalog::model::ArgMode::In,
                default: None,
            });
            t.create_function(&eq_fn, false)?;
            let defs = vec![
                def("procedure", Some(DefVal::Oper(qn("int8alias1eq")))),
                def("leftarg", Some(DefVal::Type { tn: tn("int8"), setof: false, qname: None })),
                def("rightarg", Some(DefVal::Type { tn: tn("int8alias1"), setof: false, qname: None })),
                def("merges", None),
            ];
            op_oid = t.create_operator(&qn("="), &defs)?;
            Ok(())
        })?;
        let ctx = PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: PlanOptions { enable_hashjoin: false, enable_mergejoin: true, ..PlanOptions::default() },
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let st = PlannerState::new(&ctx);
        let lp = crate::logical::LogicalPlan {
            node: LogicalNode::Scan(Box::new(crate::logical::LogicalScan {
                rt_index: 0,
                source: crate::logical::ScanSource::OneRow,
                quals: Vec::new(),
                policies: Vec::new(),
                with_rowid: false,
                system: Vec::new(),
                reads: None,
            })),
            vars: Vec::new(),
            out: Vec::new(),
            rels: vec![1, 2],
            level: 0,
        };
        let mut p = super::super::initsplan::Problem {
            level: 0,
            entries: Vec::new(),
            nulls: super::super::relids::NullSets::new(),
            base: Relids::one(1).or(Relids::one(2)),
            outer: Relids::EMPTY,
            specials: Vec::new(),
            fixed: Relids::EMPTY,
            clauses: Vec::new(),
            domains: vec![Relids::one(1).or(Relids::one(2))],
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
            limits: (8, 8),
            shares: None,
            view: None,
        };
        // t2.a = t1.b where `=` has merges=true, hashes=false, commutator=0.
        let expr = super::super::equivclass::operation(
            &env,
            op_oid,
            0,
            BoundExpr::column(0, 2, 1, TypeId::INT8),
            BoundExpr::column(0, 1, 2, TypeId::of(a1)),
        ).ok_or_else(|| pgarbor_common::PgError::internal("missing op"))?;
        let mut clause = p.condition(&st, expr, Relids::one(1).or(Relids::one(2)));
        clause.filters = false;
        p.clauses.push(clause);
        let mut info = PlannerInfo::new(p, Rc::new(lp), &crate::paths::Goal::default());
        let both = Relids::one(1).or(Relids::one(2));
        let (r_t2_t1, allowed_t2_t1) = info.select_mergejoin_clauses(&st, both, (Relids::one(2), Relids::one(1)), &[0], JoinType::Full);
        assert!(r_t2_t1.is_empty());
        assert!(allowed_t2_t1, "expected outer_is_left=true to allow FULL MERGE JOIN");
        let (r_t1_t2, allowed_t1_t2) = info.select_mergejoin_clauses(&st, both, (Relids::one(1), Relids::one(2)), &[0], JoinType::Full);
        assert!(r_t1_t2.is_empty());
        assert!(!allowed_t1_t2, "expected outer_is_left=false without commutator to disallow FULL MERGE JOIN");
        Ok(())
    }

    #[test]
    fn user_alias_hashable_requires_hashes_and_hash_opfamily() -> Result<()> {
        use pgarbor_catalog::ddl::ext_spec::{DefItem, DefVal, QName};
        use pgarbor_types::names::TypeName;

        let (mut kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let tn = |name: &str| TypeName {
            schema: if name == "int8" { None } else { Some("public".to_string()) },
            name: name.to_string(),
            quoted: false,
            typmods: Vec::new(),
            deferred_typmod: None,
            array_dims: 0,
            interval_range: None,
        };
        let def = |name: &str, value: Option<DefVal>| DefItem { name: name.to_string(), value, pos: None, arg_pos: None };
        let qn = |name: &str| QName { schema: Some("public".to_string()), name: name.to_string() };
        let mk_fn = |name: &str, args: Vec<pgarbor_common::Oid>, ret: pgarbor_common::Oid, body: &str| pgarbor_catalog::model::Function {
            oid: 0,
            name: name.to_string(),
            namespace: 2200,
            owner: 10,
            kind: pgarbor_catalog::model::FuncKind::Function,
            language: 12,
            args: args
                .into_iter()
                .map(|type_oid| pgarbor_catalog::model::FuncArg {
                    name: String::new(),
                    type_oid,
                    mode: pgarbor_catalog::model::ArgMode::In,
                    default: None,
                })
                .collect(),
            ret,
            retset: false,
            volatility: pgarbor_catalog::model::FuncVolatility::Immutable,
            strict: true,
            security_definer: false,
            leakproof: false,
            parallel: b's',
            cost: 1.0,
            rows: 0.0,
            support: 0,
            body: body.to_string(),
            probin: None,
            sql_body: None,
            extensions: Vec::new(),
            config: Vec::new(),
            acl: None,
            depends_on: Vec::new(),
        };
        let mut a1 = 0;
        let mut op_oid = 0;
        let (_, env_no_hash) = pgarbor_catalog::testing::run(&mut kv, &env, |t| {
            let s1 = t.create_shell_type(&qn("int8alias1"))?;
            t.create_function(&mk_fn("int8alias1in", vec![2275], s1, "int8in"), false)?;
            t.create_function(&mk_fn("int8alias1out", vec![s1], 2275, "int8out"), false)?;
            a1 = t.create_base_type(
                &qn("int8alias1"),
                &[
                    def("input", Some(DefVal::Oper(qn("int8alias1in")))),
                    def("output", Some(DefVal::Oper(qn("int8alias1out")))),
                    def("like", Some(DefVal::Type { tn: tn("int8"), setof: false, qname: None })),
                ],
            )?;
            t.create_function(&mk_fn("int8alias1eq", vec![20, a1], 16, "int8eq"), false)?;
            op_oid = t.create_operator(
                &qn("="),
                &[
                    def("procedure", Some(DefVal::Oper(qn("int8alias1eq")))),
                    def("leftarg", Some(DefVal::Type { tn: tn("int8"), setof: false, qname: None })),
                    def("rightarg", Some(DefVal::Type { tn: tn("int8alias1"), setof: false, qname: None })),
                    def("merges", None),
                ],
            )?;
            Ok(())
        })?;
        let make_clause = |env: &pgarbor_catalog::CatalogEnv, st: &PlannerState| -> Result<super::super::initsplan::Clause> {
            let mut p = super::super::initsplan::Problem {
                level: 0,
                entries: Vec::new(),
                nulls: super::super::relids::NullSets::new(),
                base: Relids::one(1).with(2),
                outer: Relids::EMPTY,
                specials: Vec::new(),
                fixed: Relids::EMPTY,
                clauses: Vec::new(),
                domains: vec![Relids::one(1).with(2)],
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
                limits: (8, 8),
                shares: None,
                view: None,
            };
            let expr = super::super::equivclass::operation(
                env,
                op_oid,
                0,
                BoundExpr::column(0, 1, 1, TypeId::INT8),
                BoundExpr::column(0, 2, 1, TypeId::of(a1)),
            )
            .ok_or_else(|| pgarbor_common::PgError::internal("missing op"))?;
            let mut c = p.condition(st, expr, Relids::one(1).with(2));
            c.filters = false;
            Ok(c)
        };
        let ctx1 = PlanContext {
            env: &env_no_hash,
            param_types: Vec::new(),
            param_values: None,
            options: PlanOptions::default(),
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let st1 = PlannerState::new(&ctx1);
        assert!(!user_alias_hashable(&st1, &make_clause(&env_no_hash, &st1)?));

        let (_, env_with_hash) = pgarbor_catalog::testing::run(&mut kv, &env_no_hash, |t| {
            t.alter_operator_set(
                &pgarbor_catalog::ddl::ext_spec::OperRef {
                    name: qn("="),
                    left: Some(tn("int8")),
                    right: Some(tn("int8alias1")),
                },
                &[def("hashes", None)],
            )?;
            t.alter_opfamily_add(
                &QName { schema: Some("pg_catalog".to_string()), name: "integer_ops".to_string() },
                "hash",
                &[pgarbor_catalog::ddl::ext_spec::OpClassItemSpec::Operator {
                    number: 1,
                    op: qn("="),
                    types: Some((Some(tn("int8")), Some(tn("int8alias1")))),
                    order_family: None,
                }],
            )?;
            Ok(())
        })?;
        let ctx2 = PlanContext {
            env: &env_with_hash,
            param_types: Vec::new(),
            param_values: None,
            options: PlanOptions::default(),
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let st2 = PlannerState::new(&ctx2);
        assert!(user_alias_hashable(&st2, &make_clause(&env_with_hash, &st2)?));
        Ok(())
    }

    #[test]
    fn get_memoize_path_tightens_rescan_using_nullable_base_rel_rows() -> Result<()> {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let ctx = PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: PlanOptions { enable_memoize: true, ..PlanOptions::default() },
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let st = PlannerState::new(&ctx);
        let lp = Rc::new(LogicalPlan {
            node: LogicalNode::Scan(Box::new(crate::logical::LogicalScan {
                rt_index: 0,
                source: crate::logical::ScanSource::OneRow,
                quals: Vec::new(),
                policies: Vec::new(),
                with_rowid: false,
                system: Vec::new(),
                reads: None,
            })),
            vars: Vec::new(),
            out: Vec::new(),
            rels: vec![1, 2],
            level: 0,
        });
        let mut p = super::super::initsplan::Problem {
            level: 0,
            entries: vec![
                None,
                Some(super::super::initsplan::Entry {
                    plan: lp.as_ref().clone(),
                    rows: 2.0,
                    inherits: false,
                    node: None,
                    others: Vec::new(),
                    partial: Vec::new(),
                    quals: Vec::new(),
                    joins: Vec::new(),
                    reads_directly: Relids::EMPTY,
                    reads_all: Relids::EMPTY,
                    reads: Vec::new(),
                    read_by: Relids::EMPTY,
                    nulled_by: Relids::one(3),
                }),
                Some(super::super::initsplan::Entry {
                    plan: lp.as_ref().clone(),
                    rows: 1.0,
                    inherits: false,
                    node: None,
                    others: Vec::new(),
                    partial: Vec::new(),
                    quals: Vec::new(),
                    joins: Vec::new(),
                    reads_directly: Relids::one(1),
                    reads_all: Relids::one(1),
                    reads: Vec::new(),
                    read_by: Relids::EMPTY,
                    nulled_by: Relids::EMPTY,
                }),
            ],
            nulls: super::super::relids::NullSets::new(),
            base: Relids::one(1).with(2),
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
        // Simulate `tt4.f1` nulled by outer join relid 3, so `self.p.relids(expr)` is {1, 3}.
        let nulled_rt = p.nulls.index(1, Relids::one(3));
        let nulled_col = BoundExpr::column(0, nulled_rt, 1, TypeId::TEXT);
        if let Some(Some(entry2)) = p.entries.get_mut(2) {
            entry2.reads.push(nulled_col.clone());
        }
        assert_eq!(p.relids(&nulled_col), Relids::one(1).with(3));
        let mut info = PlannerInfo::new(p, lp, &crate::paths::Goal::default());
        let r1 = info.add_rel(super::super::pathnodes::RelOptInfo::new(
            super::super::pathnodes::RelOptKind::BaseRel,
            Relids::one(1),
            1.0,
            11.0,
        ));
        info.join_rel_hash.insert(Relids::one(1), r1);
        let r2 = info.add_rel(super::super::pathnodes::RelOptInfo::new(
            super::super::pathnodes::RelOptKind::BaseRel,
            Relids::one(2),
            1.0,
            32.0,
        ));
        info.join_rel_hash.insert(Relids::one(2), r2);
        let outer_rel = info.add_rel(super::super::pathnodes::RelOptInfo::new(
            super::super::pathnodes::RelOptKind::JoinRel,
            Relids::one(1).with(3),
            2.0,
            11.0,
        ));
        let outer_path = info.blank_path(outer_rel, super::super::pathnodes::PathNode::Dummy);
        let mut inner_path = info.blank_path(r2, super::super::pathnodes::PathNode::Dummy);
        inner_path.cost = Cost { startup: 0.0, total: 0.52 };
        inner_path.rescan = Cost { startup: 0.0, total: 0.52 };
        let inner_path = Rc::new(inner_path);
        let sj = super::super::joinrels::init_dummy_sjinfo(Relids::one(1), Relids::one(2));
        let extra = JoinPathExtraData {
            restrictlist: &[],
            mergeclause_list: Vec::new(),
            inner_unique: false,
            sjinfo: &sj,
            special: None,
            semifactors: None,
            param_source_rels: Relids::EMPTY,
        };
        let mpath = info
            .get_memoize_path(&st, r2, outer_rel, &inner_path, &outer_path, JoinType::Inner, &extra)?
            .expect("expected Memoize path");
        assert!(mpath.rescan.total < inner_path.cost.total, "expected rel_cap to lower rescan cost: {:?}", mpath.rescan);
        Ok(())
    }

    #[test]
    fn get_memoize_path_does_not_tighten_large_unanalyzed_rel_when_guess_true() -> Result<()> {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let ctx = PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: PlanOptions { enable_memoize: true, ..PlanOptions::default() },
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let st = PlannerState::new(&ctx);
        let lp = Rc::new(LogicalPlan {
            node: LogicalNode::Scan(Box::new(crate::logical::LogicalScan {
                rt_index: 0,
                source: crate::logical::ScanSource::OneRow,
                quals: Vec::new(),
                policies: Vec::new(),
                with_rowid: false,
                system: Vec::new(),
                reads: None,
            })),
            vars: Vec::new(),
            out: Vec::new(),
            rels: vec![1, 2],
            level: 0,
        });
        let col = BoundExpr::column(0, 1, 1, TypeId::INT4);
        let p = super::super::initsplan::Problem {
            level: 0,
            entries: vec![
                None,
                Some(super::super::initsplan::Entry {
                    plan: lp.as_ref().clone(),
                    rows: 2550.0,
                    inherits: false,
                    node: None,
                    others: Vec::new(),
                    partial: Vec::new(),
                    quals: Vec::new(),
                    joins: Vec::new(),
                    reads_directly: Relids::EMPTY,
                    reads_all: Relids::EMPTY,
                    reads: Vec::new(),
                    read_by: Relids::EMPTY,
                    nulled_by: Relids::EMPTY,
                }),
                Some(super::super::initsplan::Entry {
                    plan: lp.as_ref().clone(),
                    rows: 1.0,
                    inherits: false,
                    node: None,
                    others: Vec::new(),
                    partial: Vec::new(),
                    quals: Vec::new(),
                    joins: Vec::new(),
                    reads_directly: Relids::one(1),
                    reads_all: Relids::one(1),
                    reads: vec![col],
                    read_by: Relids::EMPTY,
                    nulled_by: Relids::EMPTY,
                }),
            ],
            nulls: super::super::relids::NullSets::new(),
            base: Relids::one(1).with(2),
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
        let mut info = PlannerInfo::new(p, lp, &crate::paths::Goal::default());
        let mut rel1 = super::super::pathnodes::RelOptInfo::new(
            super::super::pathnodes::RelOptKind::BaseRel,
            Relids::one(1),
            2550.0,
            4.0,
        );
        rel1.tuples = 2550.0;
        let r1 = info.add_rel(rel1);
        info.join_rel_hash.insert(Relids::one(1), r1);
        let r2 = info.add_rel(super::super::pathnodes::RelOptInfo::new(
            super::super::pathnodes::RelOptKind::BaseRel,
            Relids::one(2),
            1.0,
            4.0,
        ));
        info.join_rel_hash.insert(Relids::one(2), r2);
        let outer_rel = info.add_rel(super::super::pathnodes::RelOptInfo::new(
            super::super::pathnodes::RelOptKind::JoinRel,
            Relids::one(1),
            10000.0,
            4.0,
        ));
        let outer_path = info.blank_path(outer_rel, super::super::pathnodes::PathNode::Dummy);
        let mut inner_path = info.blank_path(r2, super::super::pathnodes::PathNode::Dummy);
        inner_path.cost = Cost { startup: 0.0, total: 0.52 };
        inner_path.rescan = Cost { startup: 0.0, total: 0.52 };
        let inner_path = Rc::new(inner_path);
        let sj = super::super::joinrels::init_dummy_sjinfo(Relids::one(1), Relids::one(2));
        let extra = JoinPathExtraData {
            restrictlist: &[],
            mergeclause_list: Vec::new(),
            inner_unique: false,
            sjinfo: &sj,
            special: None,
            semifactors: None,
            param_source_rels: Relids::EMPTY,
        };
        let mpath = info
            .get_memoize_path(&st, r2, outer_rel, &inner_path, &outer_path, JoinType::Inner, &extra)?
            .expect("expected Memoize path");
        assert!(
            mpath.rescan.total >= inner_path.cost.total,
            "large unanalyzed rel with guess=true must not lower rescan cost: {:?}",
            mpath.rescan
        );
        Ok(())
    }

    #[test]
    fn recorded_distinct_rounds_negative_stadistinct_and_caps_computed_subplan() -> Result<()> {
        use pgarbor_catalog::ddl::spec::{ColumnSpec, CreateTableSpec, IndexKeySpec, IndexSpec};
        use pgarbor_catalog::model::relation::Persistence;
        use pgarbor_catalog::model::stats::{ColumnStats, RelationStats};
        use pgarbor_catalog::model::IndexMethod;
        use pgarbor_catalog::RelKind;
        use pgarbor_common::PgError;

        let (mut kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let spec = CreateTableSpec {
            namespace: 2200,
            name: "sj_test".to_string(),
            owner: 10,
            kind: RelKind::Table,
            persistence: Persistence::Permanent,
            columns: vec![ColumnSpec::new("a", TypeId::INT4), ColumnSpec::new("b", TypeId::INT4)],
            constraints: Vec::new(),
            options: Vec::new(),
            if_not_exists: false,
            inherits: Vec::new(),
            extra: Default::default(),
        };
        let mut tbl = None;
        let (_r, env) = pgarbor_catalog::testing::run(&mut kv, &env, |t| {
            tbl = t.create_table(&spec)?.map(|c| c.table);
            Ok(())
        })?;
        let tbl = tbl.ok_or_else(|| PgError::internal("sj_test not created"))?;
        let ispec = IndexSpec {
            user_am: 0,
            table: tbl,
            name: Some("sj_test_a_key".to_string()),
            unique: true,
            nulls_not_distinct: false,
            method: IndexMethod::Btree,
            keys: vec![IndexKeySpec {
                column: Some("a".to_string()),
                expr: None,
                expr_func_name: None,
                expr_type: None,
                opclass: None,
                opclass_options: Vec::new(),
                collation: None,
                expr_collation: 0,
                descending: false,
                sort_written: false,
                nulls_first: None,
            }],
            include: Vec::new(),
            predicate: None,
            options: Vec::new(),
            tablespace: None,
            if_not_exists: false,
            concurrently: false,
            only: false,
        };
        let (_r, env) = pgarbor_catalog::testing::run(&mut kv, &env, |t| t.create_index(&ispec).map(|_| ()))?;
        let mut stats = RelationStats::new(tbl);
        stats.pages = 1;
        stats.tuples = 3.0;
        stats.put_column(ColumnStats {
            attnum: 1,
            inherited: false,
            null_frac: 1.0 / 3.0,
            width: 4,
            distinct: -0.666_666_7_f32,
            slots: Vec::new(),
        });
        stats.put_column(ColumnStats {
            attnum: 2,
            inherited: false,
            null_frac: 1.0 / 3.0,
            width: 4,
            distinct: -0.666_666_7_f32,
            slots: Vec::new(),
        });
        let (_r, env) = pgarbor_catalog::testing::run(&mut kv, &env, |t| t.update_stats(tbl, |s| *s = stats))?;

        let ctx = PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: PlanOptions { enable_memoize: true, ..PlanOptions::default() },
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let st = PlannerState::new(&ctx);
        let make_plan = |rt: u32| LogicalPlan {
            node: LogicalNode::Scan(Box::new(crate::logical::LogicalScan {
                rt_index: rt,
                source: crate::logical::ScanSource::Table {
                    table: crate::plan::TableRef {
                        check_as: None,
                        select_cols: Vec::new(),
                        select_acl: None,
                        oid: tbl,
                        schema: "public".into(),
                        name: "sj_test".into(),
                        alias: "sj_test".into(),
                        ncols: 2,
                        col_types: vec![TypeId::INT4, TypeId::INT4],
                    },
                    is_virtual: false,
                },
                quals: Vec::new(),
                with_rowid: false,
                system: Vec::new(),
                policies: Vec::new(),
                reads: None,
            })),
            rels: vec![rt],
            out: Vec::new(),
            vars: Vec::new(),
            level: 0,
        };
        let lp = Rc::new(make_plan(1));
        let e1 = super::super::initsplan::Entry {
            plan: make_plan(1),
            rows: 3.0,
            inherits: false,
            node: None,
            others: Vec::new(),
            partial: Vec::new(),
            quals: Vec::new(),
            joins: Vec::new(),
            reads_directly: Relids::EMPTY,
            reads_all: Relids::EMPTY,
            reads: Vec::new(),
            read_by: Relids::EMPTY,
            nulled_by: Relids::EMPTY,
        };
        let e2 = super::super::initsplan::Entry {
            plan: make_plan(2),
            rows: 1.0,
            inherits: false,
            node: None,
            others: Vec::new(),
            partial: Vec::new(),
            quals: Vec::new(),
            joins: Vec::new(),
            reads_directly: Relids::one(1),
            reads_all: Relids::one(1),
            reads: vec![BoundExpr::column(0, 1, 2, TypeId::INT4)],
            read_by: Relids::EMPTY,
            nulled_by: Relids::EMPTY,
        };
        let eq_a = BoundExpr::new(
            ExprKind::Op(Box::new(OpExpr {
                op: OpRef { op: 96, proc: 65, name: "=".into(), volatility: pgarbor_types::catalog_data::Volatility::Immutable, strict: true, collation: 0 },
                args: vec![BoundExpr::column(0, 1, 1, TypeId::INT4), BoundExpr::column(0, 2, 1, TypeId::INT4)],
            })),
            TypeId::BOOL,
        );
        let c0 = Clause {
            expr: eq_a,
            relids: Relids::one(1).with(2),
            required: Relids::one(1).with(2),
            incompatible: Relids::EMPTY,
            outer: Relids::EMPTY,
            filters: false,
            has_clone: false,
            is_clone: false,
            constant: false,
            security: 0,
            left: Relids::one(1),
            right: Relids::one(2),
            joins: true,
            families: Rc::new(Vec::new()),
            hashes: true,
            left_class: None,
            right_class: None,
            made_for: None,
            serial: 1,
            selectivity: None,
        };
        let p = Problem {
            level: 0,
            entries: vec![None, Some(e1), Some(e2)],
            nulls: super::super::relids::NullSets::new(),
            base: Relids::one(1).with(2),
            outer: Relids::EMPTY,
            specials: Vec::new(),
            fixed: Relids::EMPTY,
            clauses: vec![c0],
            domains: Vec::new(),
            classes: Default::default(),
            ops: Default::default(),
            computed: Vec::new(),
            join_scopes: Vec::new(),
            seen: Default::default(),
            needed: Default::default(),
            needed_order: Vec::new(),
            security: 0,
            last_serial: 1,
            waiting: [Vec::new(), Vec::new(), Vec::new()],
            limits: (0, 0),
            shares: None,
            view: None,
        };
        let mut info = PlannerInfo::new(p, lp, &crate::paths::Goal::default());
        let r1 = info.add_rel(super::super::pathnodes::RelOptInfo::new(
            super::super::pathnodes::RelOptKind::BaseRel,
            Relids::one(1),
            3.0,
            8.0,
        ));
        info.join_rel_hash.insert(Relids::one(1), r1);
        let r2 = info.add_rel(super::super::pathnodes::RelOptInfo::new(
            super::super::pathnodes::RelOptKind::BaseRel,
            Relids::one(2),
            1.0,
            8.0,
        ));
        info.join_rel_hash.insert(Relids::one(2), r2);
        let outer_path = info.blank_path(r1, super::super::pathnodes::PathNode::Dummy);
        let mut inner_path = info.blank_path(r2, super::super::pathnodes::PathNode::Dummy);
        inner_path.ppi_clauses = vec![0];
        inner_path.required_outer = Relids::one(1);
        inner_path.cost = Cost { startup: 0.0, total: 4.01 };
        inner_path.rescan = Cost { startup: 0.0, total: 4.01 };
        let inner_path = Rc::new(inner_path);
        let sj = super::super::joinrels::init_dummy_sjinfo(Relids::one(1), Relids::one(2));
        let extra = JoinPathExtraData {
            restrictlist: &[0],
            mergeclause_list: Vec::new(),
            inner_unique: false,
            sjinfo: &sj,
            special: None,
            semifactors: None,
            param_source_rels: Relids::EMPTY,
        };
        let mpath = info
            .get_memoize_path(&st, r2, r1, &inner_path, &outer_path, JoinType::Inner, &extra)?
            .expect("expected Memoize path");
        // `-(-0.6666667_f32 as f64) * 3.0 = 2.0000000596...` must round to `2.0`, yielding a cache hit
        // and lowering `rescan` strictly below `4.01` (matching PG 18.7 `join.out` 8173).
        assert!(
            mpath.rescan.total < inner_path.cost.total,
            "expected rounded ndistinct=2 to beat uncached 4.01, got {:?}",
            mpath.rescan
        );
        Ok(())
    }
}
