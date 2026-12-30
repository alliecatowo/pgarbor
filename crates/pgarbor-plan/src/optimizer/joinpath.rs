//! Ported from PostgreSQL's `src/backend/optimizer/path/joinpath.c` under the PostgreSQL License (THIRD_PARTY_NOTICES.md).
//!
//! The ways to join two rels.
use std::rc::Rc;

use pgarbor_common::Result;
use pgarbor_sql::ir::{BoundExpr, ExprKind};
use pgarbor_types::TypeEnv;

use super::initsplan::{Kind, Special};
use super::pathkeys::{pathkeys_contained_in, pathkeys_count_contained_in};
use super::pathnode::{
    add_partial_path, add_partial_path_precheck, add_path, add_path_precheck, calc_nestloop_required_outer, calc_non_nestloop_required_outer,
    JoinBuildCtx, MergeJoinKeys,
};
use super::pathnodes::{JoinPathExtraData, JoinType, Path, PathKey, PlannerInfo, RelId};
use super::relids::Relids;
use crate::context::PlannerState;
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
    pgarbor_types::io::builtin_with_input(info.input).map(|b| pgarbor_types::TypeId::of(b.oid))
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

/// Relation pair and join type passed into join path generation.
#[derive(Clone, Copy)]
pub(crate) struct JoinRelPair {
    pub joinrel: RelId,
    pub outerrel: RelId,
    pub innerrel: RelId,
    pub jointype: JoinType,
}

/// Relation pair and join type for [`PlannerInfo::get_memoize_path`].
#[derive(Clone, Copy)]
struct MemoizeJoinPair {
    outerrel: RelId,
    innerrel: RelId,
    jointype: JoinType,
}

/// Shared join target, type, and extra metadata for path-trial helpers.
#[derive(Clone, Copy)]
struct JoinStep<'a, 'b> {
    joinrel: RelId,
    jointype: JoinType,
    extra: &'a JoinPathExtraData<'b>,
}

/// Options for [`PlannerInfo::try_mergejoin_path`].
struct MergeJoinOpts<'a> {
    pathkeys: &'a [PathKey],
    mergeclauses: &'a [usize],
    is_partial: bool,
}

impl PlannerInfo {
    /// PG `add_paths_to_joinrel`.
    pub(crate) fn add_paths_to_joinrel(
        &mut self,
        st: &PlannerState,
        rels: JoinRelPair,
        (sjinfo, special): (&Special, Option<usize>),
        restrictlist: &[usize],
    ) -> Result<()> {
        let JoinRelPair { joinrel, outerrel, innerrel, jointype } = rels;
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
                    if let ExprKind::Column(c) = &node.kind
                        && c.levels_up == 0 {
                            let entry = super::relids::NullSets::entry(c.rt_index);
                            let nullable = p.nulls.joins(c.rt_index);
                            let has_live_oj = p.specials.iter().any(|s| s.id != 0 && nullable.has(s.id));
                            if !has_live_oj
                                && let Some(comp) = p.computed(entry, c.attnum)
                                    && let Some(inner) = resolve(p, &comp.expr, depth + 1) {
                                        return Ok(inner);
                                    }
                            ok = false;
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
            if let ExprKind::Op(o) = &c.expr.kind
                && st.ctx.env.collation_info(o.op.collation).is_some() && !crate::join::collations_agree(st, expr.collation, o.op.collation) {
                    expr.collation = o.op.collation;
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
                if let ExprKind::Column(c) = &e.kind
                    && c.levels_up > 0 && !outer_params.contains(e) {
                        outer_params.push(e.clone());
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
    fn get_memoize_path(&self, st: &PlannerState, rels: MemoizeJoinPair, inner_path: &Rc<Path>, outer_path: &Path, extra: &JoinPathExtraData) -> Result<Option<Rc<Path>>> {
        let MemoizeJoinPair { outerrel, innerrel, jointype } = rels;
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
    fn try_nestloop_path(&mut self, st: &PlannerState, step: JoinStep<'_, '_>, outer_path: &Rc<Path>, inner_path: &Rc<Path>, pathkeys: &[PathKey]) -> Result<()> {
        let JoinStep { joinrel, jointype, extra } = step;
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
            let ctx = JoinBuildCtx { joinrel, jointype, workspace: &workspace, extra, outer: outer_path, inner: inner_path, required_outer };
            let path = self.create_nestloop_path(st, ctx, pathkeys.to_vec())?;
            add_path(&mut self.rels[joinrel], path);
        }
        Ok(())
    }

    /// PG `try_partial_nestloop_path`.
    fn try_partial_nestloop_path(&mut self, st: &PlannerState, step: JoinStep<'_, '_>, outer_path: &Rc<Path>, inner_path: &Rc<Path>, pathkeys: &[PathKey]) -> Result<()> {
        let JoinStep { joinrel, jointype, extra } = step;
        if !inner_path.required_outer.within(outer_path.relids) || inner_path.required_outer.meets(self.p.not_passed_on(outer_path.relids)) {
            return Ok(());
        }
        let workspace = self.initial_cost_nestloop(st, jointype, outer_path, inner_path, extra);
        if !add_partial_path_precheck(&self.rels[joinrel], workspace.disabled_nodes, workspace.total_cost, pathkeys) {
            return Ok(());
        }
        let ctx = JoinBuildCtx { joinrel, jointype, workspace: &workspace, extra, outer: outer_path, inner: inner_path, required_outer: Relids::EMPTY };
        let path = self.create_nestloop_path(st, ctx, pathkeys.to_vec())?;
        add_partial_path(&mut self.rels[joinrel], path);
        Ok(())
    }

    /// PG `try_mergejoin_path`.
    fn try_mergejoin_path(
        &mut self,
        st: &PlannerState,
        step: JoinStep<'_, '_>,
        (outer_path, outersortkeys): (&Rc<Path>, &[PathKey]),
        (inner_path, innersortkeys): (&Rc<Path>, &[PathKey]),
        opts: MergeJoinOpts<'_>,
    ) -> Result<()> {
        let JoinStep { joinrel, jointype, extra } = step;
        let MergeJoinOpts { pathkeys, mergeclauses, is_partial } = opts;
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
        let ctx = JoinBuildCtx { joinrel, jointype, workspace: &workspace, extra, outer: outer_path, inner: inner_path, required_outer };
        let keys = MergeJoinKeys {
            outersortkeys: outersortkeys.to_vec(),
            outer_presorted_keys,
            innersortkeys: innersortkeys.to_vec(),
            pathkeys: pathkeys.to_vec(),
            mergeclauses: mergeclauses.to_vec(),
        };
        let path = self.create_mergejoin_path(st, ctx, keys)?;
        if is_partial {
            add_partial_path(&mut self.rels[joinrel], path);
        } else {
            add_path(&mut self.rels[joinrel], path);
        }
        Ok(())
    }

    /// PG `try_hashjoin_path`.
    fn try_hashjoin_path(&mut self, st: &PlannerState, step: JoinStep<'_, '_>, outer_path: &Rc<Path>, inner_path: &Rc<Path>, hashclauses: &[usize]) -> Result<()> {
        let JoinStep { joinrel, jointype, extra } = step;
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
            let ctx = JoinBuildCtx { joinrel, jointype, workspace: &workspace, extra, outer: outer_path, inner: inner_path, required_outer };
            let path = self.create_hashjoin_path(st, ctx, false, hashclauses.to_vec())?;
            add_path(&mut self.rels[joinrel], path);
        }
        Ok(())
    }

    /// PG `try_partial_hashjoin_path`.
    fn try_partial_hashjoin_path(
        &mut self,
        st: &PlannerState,
        step: JoinStep<'_, '_>,
        outer_path: &Rc<Path>,
        inner_path: &Rc<Path>,
        hashclauses: &[usize],
        parallel_hash: bool,
    ) -> Result<()> {
        let JoinStep { joinrel, jointype, extra } = step;
        if !inner_path.required_outer.is_empty() {
            return Ok(());
        }
        let workspace = self.initial_cost_hashjoin(st, hashclauses, outer_path, inner_path, parallel_hash);
        if !add_partial_path_precheck(&self.rels[joinrel], workspace.disabled_nodes, workspace.total_cost, &[]) {
            return Ok(());
        }
        let ctx = JoinBuildCtx { joinrel, jointype, workspace: &workspace, extra, outer: outer_path, inner: inner_path, required_outer: Relids::EMPTY };
        let path = self.create_hashjoin_path(st, ctx, parallel_hash, hashclauses.to_vec())?;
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
}

#[path = "joinpath_hash.rs"]
mod joinpath_hash;

#[cfg(test)]
#[path = "joinpath_tests.rs"]
mod tests;
#[cfg(test)]
#[path = "joinpath_tests_memo.rs"]
mod tests_memo;
