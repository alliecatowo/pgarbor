//! Subquery/planned pathlists, gather path generation, join order search, and path helpers.

use std::rc::Rc;

use pgarbor_common::{PgError, Result};
use pgarbor_sql::ir::{BoolOp, BoundExpr, ExprKind};

use super::super::costsize::{compute_gather_rows, compute_parallel_worker, get_parallel_divisor};
use super::super::initsplan::Group;
use super::super::pathkeys::pathkeys_count_contained_in;
use super::super::pathnode::{add_partial_path, add_path, compare_fractional_path_costs, set_cheapest};
use super::super::pathnodes::{Path, PathKey, PathNode, PlannerInfo, RelId, RelOptInfo};
use super::super::relids::Relids;
use crate::context::PlannerState;
use crate::logical::{LogicalNode, LogicalPlan, ScanSource};
use crate::paths::Goal;
use crate::plan::{PlanNode, SortKeySpec};
use crate::relstats::clamp_rows;
use crate::scan_cost::Cost;

impl PlannerInfo {
    // -----------------------------------------------------------------------------------------
    // Sub-queries and what is read in one way only
    // -----------------------------------------------------------------------------------------

    /// A range entry that is not a table is read in one way, for each set of outer rows it depends on.
    pub(super) fn set_planned_pathlist(&mut self, st: &mut PlannerState, rel: RelId, id: u32) -> Result<()> {
        let required_outer = self.rels[rel].lateral_relids;
        let mut ppi_clauses = Vec::new();
        let mut node = self.p.entry(id).and_then(|e| e.node.clone());
        if !required_outer.is_empty() {
            // PG `allpaths.c:4006` (`qual_is_pushdown_safe`): do not push parameterized join quals
            // referencing outer rels into a `SetOp` (`UNION ALL`) subquery that reads tables (`join:10090`),
            // while keeping pushdown into FROM-less `Result` branches (`join:9993, 10027`).
            fn logical_reads_table(plan: &LogicalPlan) -> bool {
                match &plan.node {
                    LogicalNode::Scan(s) => !matches!(s.source, ScanSource::OneRow),
                    LogicalNode::Join(j) => logical_reads_table(&j.left) || logical_reads_table(&j.right),
                    LogicalNode::Filter(f) => logical_reads_table(&f.input),
                    LogicalNode::Project(p) => logical_reads_table(&p.input),
                    LogicalNode::SetOp(s) => logical_reads_table(&s.left) || logical_reads_table(&s.right),
                    _ => true,
                }
            }
            let is_setop = self
                .p
                .entry(id)
                .and_then(|e| e.scan())
                .is_some_and(|s| match &s.source {
                    ScanSource::Subquery(q) => {
                        let is_union = matches!(q.node, LogicalNode::SetOp(_)) || crate::append::is_append_rel(st, q);
                        is_union && logical_reads_table(q)
                    }
                    _ => false,
                });
            if !is_setop {
                let (plan, checks) = self.with_checks(st, id, required_outer)?;
                if !checks.is_empty() {
                    if let Some(prev) = node.take()
                        && let Some(filtered) = self.attach_checks_without_replan(st, id, required_outer, &checks, prev)?
                    {
                        node = Some(filtered);
                    } else {
                        let mut built = crate::planner::plan_logical(st, &plan)?;
                        simplify_never_null_gates(&self.p, &mut built);
                        node = Some(built);
                    }
                }
                ppi_clauses = checks;
            }
        }
        let Some(node) = node else { return Ok(()) };
        let r = &self.rels[rel];
        let crate::join_cost::Input { cost, again, .. } = crate::join_cost::Input::of(&node);
        if returns_nothing(&node) {
            // What is computed over the rows that are not there may still read others.
            let path = Path { cost, rescan: again, ..self.create_dummy_path(rel, required_outer) };
            let r = &mut self.rels[rel];
            r.rows = 0.0;
            r.partial_pathlist.clear();
            r.pathlist = vec![Rc::new(path)];
            return Ok(());
        }
        let ordering = self.p.known_keys(st, &node.ordering)?;
        let rows = node.est.rows.max(1.0).min(r.rows);
        let above = r.target_cost * rows;
        // PG `set_subquery_pathlist` keeps the subquery's converted pathkeys without truncating
        // by `right_merge_direction`, so an already-DESC-sorted subquery can feed a Merge Full
        // Join without an extra re-sort.
        let path = Path {
            rows,
            cost: Cost { total: cost.total + above, ..cost },
            rescan: Cost { total: again.total + above, ..again },
            disabled_nodes: crate::join::disabled(st, &node),
            pathkeys: ordering,
            parallel_safe: required_outer.is_empty() && r.consider_parallel && crate::parallel::is_node_safe(st, &node),
            required_outer,
            ppi_clauses,
            ..self.blank_path(rel, PathNode::Planned(Box::new(node)))
        };
        add_path(&mut self.rels[rel], path);
        Ok(())
    }

    /// Attach parameterized `checks` directly to an already-planned `ValuesScan` or unpushable
    /// `SubqueryScan` (e.g. a `minmax` `Result` InitPlan) so candidate replanning does not burn
    /// extra `SubPlan`/`InitPlan` numbers in `st.next_plan_num` (`subselect:3112, 3355`).
    fn attach_checks_without_replan(
        &mut self,
        st: &mut PlannerState,
        id: u32,
        required_outer: Relids,
        checks: &[usize],
        mut prev: crate::plan::PlanNode,
    ) -> Result<Option<crate::plan::PlanNode>> {
        let node_has_subplan = |n: &crate::plan::PlanNode| -> bool {
            fn walk(node: &crate::plan::PlanNode) -> bool {
                let mut exprs = Vec::new();
                crate::setrefs::collect_exprs(&node.kind, &mut exprs);
                exprs.iter().any(|e| e.any(&mut |x| matches!(x.kind, ExprKind::SubPlan(_))))
                    || node.children().into_iter().any(walk)
            }
            walk(n)
        };
        let can_attach = matches!(&prev.kind, crate::plan::NodeKind::ValuesScan(_))
            || match &prev.kind {
                crate::plan::NodeKind::Project(p) if p.scan.is_some() => {
                    let mut cur = &p.input;
                    while let crate::plan::NodeKind::Project(inner) = &cur.kind && inner.shown.is_none() {
                        cur = &inner.input;
                    }
                    let is_result = matches!(&cur.kind, crate::plan::NodeKind::Result(_));
                    let sub_barrier = node_has_subplan(&p.input)
                        && (crate::join::reads_volatile(&p.input)
                            || st.subplans.iter().any(|sp| {
                                sp.volatility == pgarbor_types::catalog_data::Volatility::Volatile
                                    && {
                                        let mut found = false;
                                        fn uses(n: &crate::plan::PlanNode, id: u32, found: &mut bool) {
                                            let mut exprs = Vec::new();
                                            crate::setrefs::collect_exprs(&n.kind, &mut exprs);
                                            if exprs.iter().any(|e| e.any(&mut |x| matches!(&x.kind, ExprKind::SubPlan(s) if s.plan_id == id))) {
                                                *found = true;
                                                return;
                                            }
                                            for c in n.children() {
                                                uses(c, id, found);
                                            }
                                        }
                                        uses(&p.input, sp.id, &mut found);
                                        found
                                    }
                            }));
                    is_result || sub_barrier
                }
                _ => false,
            };
        if !can_attach {
            return Ok(None);
        }
        let mut raw_quals = Vec::with_capacity(checks.len());
        for c in checks {
            raw_quals.push(self.marked(*c, id, id, required_outer)?);
        }
        let quals = crate::subplan::process_sublinks_in(st, raw_quals)?;
        let Some(predicate) = crate::qual_order::filter(st, quals.clone()) else {
            return Ok(Some(prev));
        };
        let sel = crate::cost::selectivity(&predicate)?;
        match &mut prev.kind {
            crate::plan::NodeKind::ValuesScan(v) => {
                let combined = match v.filter.take() {
                    Some(existing) => BoundExpr::and_all(vec![existing, predicate]),
                    None => predicate,
                };
                v.filter = Some(combined);
                prev.est.rows = (prev.est.rows * sel).max(1.0);
                Ok(Some(prev))
            }
            _ => {
                let (out, vars, mut est, ordering, level) = (
                    prev.out.clone(),
                    prev.vars.clone(),
                    prev.est,
                    prev.ordering.clone(),
                    prev.level,
                );
                est.rows = (est.rows * sel).max(1.0);
                let mut filtered = st.new_node(
                    crate::plan::NodeKind::Filter(Box::new(crate::plan::FilterNode {
                        input: prev,
                        predicate,
                        gate: false,
                    })),
                    out,
                );
                filtered.vars = vars;
                filtered.est = est;
                filtered.ordering = ordering;
                filtered.level = level;
                Ok(Some(filtered))
            }
        }
    }

    /// PG `set_subquery_pathlist`: the ways to read a sub-select, or the inputs of `UNION ALL`, in an order that is of use,
    /// for given outer rows, or by workers.
    pub(super) fn set_subquery_pathlist(&mut self, st: &mut PlannerState, rel: RelId, id: u32) -> Result<()> {
        let Some(entry) = self.p.entry(id) else { return Ok(()) };
        if !entry.reads_all.is_empty() || self.rels[rel].is_dummy() {
            return Ok(());
        }
        let (plan, others, partial) = (entry.plan.clone(), entry.others.clone(), entry.partial.clone());
        for path in others {
            self.add_subquery_path(st, rel, path, false)?;
        }
        for path in partial {
            self.add_subquery_path(st, rel, path, true)?;
        }
        if !crate::append::is_append_rel(st, &plan) {
            return Ok(());
        }
        for order in self.useful_orders(st, rel, id) {
            let goal = Goal { order, fraction: self.tuple_fraction, ..Goal::default() };
            let found = crate::upper::paths(st, &plan, goal)?;
            for path in found.paths.into_iter().filter(|p| !p.order.is_empty()) {
                self.add_subquery_path(st, rel, path, false)?;
            }
            for path in found.partial.into_iter().filter(|p| !p.order.is_empty()) {
                self.add_subquery_path(st, rel, path, true)?;
            }
        }
        let banned = self.p.entry(id).map(|e| e.read_by).unwrap_or_default();
        let any = |_: &BoundExpr, _: pgarbor_common::Oid, _: &super::super::equivclass::Class| true;
        let equal = self.p.column_equalities(st, id, banned, &any);
        for required_outer in self.consider_index_join_clauses(id, &equal) {
            let (plan, ppi_clauses) = self.with_checks(st, id, required_outer)?;
            let goal = Goal { loops: Some(self.get_loop_count(st, id, required_outer)?), ..Goal::default() };
            let best = Rc::clone(crate::upper::paths(st, &plan, goal)?.cheapest()?);
            let mut node = best.build(st)?;
            simplify_never_null_gates(&self.p, &mut node);
            self.outer_first_result_gates(st, &mut node);
            if !crate::join::searches_by_outer(&node) {
                continue;
            }
            let rows = best.rows.max(1.0).min(self.rels[rel].rows);
            let cost = Cost { total: best.cost.total + self.rels[rel].target_cost * rows, ..best.cost };
            let parallel_safe = self.rels[rel].consider_parallel && crate::parallel::is_node_safe(st, &node);
            let path = Path { rows, cost, rescan: cost, disabled_nodes: best.disabled, required_outer, ppi_clauses, parallel_safe, ..self.blank_path(rel, PathNode::Planned(Box::new(node))) };
            add_path(&mut self.rels[rel], path);
        }
        Ok(())
    }

    /// PG `create_subqueryscan_path`.
    fn add_subquery_path(&mut self, st: &PlannerState, rel: RelId, upper: Rc<crate::paths::Path>, partial: bool) -> Result<()> {
        let ordering = self.p.known_keys(st, &upper.order)?;
        let r = &self.rels[rel];
        let pathkeys = self.truncate_useless_pathkeys(r, &ordering);
        if pathkeys.is_empty() && !partial {
            return Ok(());
        }
        let rows = if partial { upper.rows } else { r.rows };
        let cost = Cost { total: upper.cost.total + r.target_cost * rows, ..upper.cost };
        let (parallel_workers, parallel_safe) = (if partial { upper.workers } else { 0 }, r.consider_parallel && upper.safe);
        let disabled_nodes = upper.disabled;
        let path = Path { rows, cost, rescan: cost, disabled_nodes, pathkeys, parallel_workers, parallel_safe, ..self.blank_path(rel, PathNode::Subquery(upper)) };
        if partial {
            add_partial_path(&mut self.rels[rel], path);
        } else {
            add_path(&mut self.rels[rel], path);
        }
        Ok(())
    }

    /// The orders of entry `id` that something above it could use: that of the result, and those of join keys.
    fn useful_orders(&mut self, st: &PlannerState, rel: RelId, id: u32) -> Vec<Vec<SortKeySpec>> {
        let own = Relids::one(id);
        let mut out: Vec<Vec<SortKeySpec>> = Vec::new();
        let wanted: Vec<PathKey> = self.query_pathkeys.clone();
        let whole: Vec<SortKeySpec> = wanted.iter().map_while(|k| self.p.sort_key(st, k, own).ok()).collect();
        if !whole.is_empty() {
            out.push(whole);
        }
        let mut keys: Vec<PathKey> = Vec::new();
        for (class, c) in self.p.classes.each() {
            if c.members.iter().any(|m| m.relids == own) {
                keys.push(PathKey { class, family: c.families.first().copied().unwrap_or_default(), descending: false, nulls_first: false });
            }
        }
        for key in keys {
            if self.truncate_useless_pathkeys(&self.rels[rel], std::slice::from_ref(&key)).is_empty() {
                continue;
            }
            if let Ok(spec) = self.p.sort_key(st, &key, own)
                && !out.iter().any(|o| o.first() == Some(&spec)) {
                    out.push(vec![spec]);
                }
        }
        out
    }

    // -----------------------------------------------------------------------------------------
    // Gather
    // -----------------------------------------------------------------------------------------

    /// PG `generate_gather_paths`.
    pub(crate) fn generate_gather_paths(&mut self, st: &PlannerState, rel: RelId, override_rows: bool) {
        let partial_pathlist = self.rels[rel].partial_pathlist.clone();
        let Some(cheapest_partial_path) = partial_pathlist.first() else { return };
        let rows = |p: &Path| override_rows.then(|| compute_gather_rows(st, p.rows, p.parallel_workers));
        let path = self.create_gather_path(st, rel, cheapest_partial_path, rows(cheapest_partial_path));
        add_path(&mut self.rels[rel], path);
        for subpath in partial_pathlist.iter().filter(|p| !p.pathkeys.is_empty()) {
            let path = self.create_gather_merge_path(st, rel, subpath, rows(subpath));
            add_path(&mut self.rels[rel], path);
        }
    }

    /// PG `get_useful_pathkeys_for_relation`: the first keys of the order that is wanted that the rows of `rel` can be sorted
    /// by already, in a worker.
    fn get_useful_pathkeys_for_relation(&mut self, st: &PlannerState, rel: RelId) -> Vec<PathKey> {
        let relids = self.rels[rel].relids;
        let mut out = Vec::new();
        for pathkey in self.query_pathkeys.clone() {
            // `relation_can_be_sorted_early`.
            match self.p.sort_key(st, &pathkey, relids) {
                Ok(spec) if crate::parallel::is_parallel_safe(st, &spec.expr) && !crate::pushdown::is_volatile(&spec.expr) => out.push(pathkey),
                _ => break,
            }
        }
        out
    }

    /// PG `generate_useful_gather_paths`.
    pub(crate) fn generate_useful_gather_paths(&mut self, st: &PlannerState, rel: RelId, override_rows: bool) -> Result<()> {
        if self.rels[rel].partial_pathlist.is_empty() {
            return Ok(());
        }
        self.generate_gather_paths(st, rel, override_rows);
        let useful_pathkeys = self.get_useful_pathkeys_for_relation(st, rel);
        if useful_pathkeys.is_empty() {
            return Ok(());
        }
        let enable_incremental_sort = st.ctx.options.enable_incremental_sort;
        for (i, subpath) in self.rels[rel].partial_pathlist.clone().iter().enumerate() {
            let (is_sorted, presorted_keys) = pathkeys_count_contained_in(&useful_pathkeys, &subpath.pathkeys);
            if is_sorted || (i > 0 && (presorted_keys == 0 || !enable_incremental_sort)) {
                continue;
            }
            let subpath = Rc::new(if presorted_keys == 0 || !enable_incremental_sort {
                self.create_sort_path(st, subpath, useful_pathkeys.clone(), -1.0)
            } else {
                self.create_incremental_sort_path(st, subpath, useful_pathkeys.clone(), presorted_keys, -1.0)?
            });
            let rows = override_rows.then(|| compute_gather_rows(st, subpath.rows, subpath.parallel_workers));
            let path = self.create_gather_merge_path(st, rel, &subpath, rows);
            add_path(&mut self.rels[rel], path);
        }
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // The order of joins
    // -----------------------------------------------------------------------------------------

    /// PG `make_rel_from_joinlist`.
    pub(crate) fn make_rel_from_joinlist(&mut self, st: &mut PlannerState, joinlist: &[Group]) -> Result<RelId> {
        pgarbor_common::stack::check()?;
        let mut initial_rels = Vec::with_capacity(joinlist.len());
        for jlnode in joinlist {
            initial_rels.push(match jlnode {
                Group::Entry(id) => self.find_join_rel(Relids::one(*id)).ok_or_else(|| PgError::internal("a range entry has no paths"))?,
                Group::Of(sublist) => self.make_rel_from_joinlist(st, sublist)?,
            });
        }
        self.initial_rels.clone_from(&initial_rels);
        match initial_rels.as_slice() {
            [] => Err(PgError::internal("nothing to join")),
            [one] => Ok(*one),
            _ if initial_rels.len() >= st.ctx.options.geqo_threshold.max(2) => {
                let top = self.all_base_rels();
                self.join_greedily(st, initial_rels, top)
            }
            _ => self.standard_join_search(st, initial_rels),
        }
    }

    fn all_base_rels(&self) -> Relids {
        self.p.base
    }

    /// What is done with a rel once all joins that make it are looked at.
    pub(crate) fn finish_join_rel(&mut self, st: &mut PlannerState, rel: RelId, top: Relids) -> Result<()> {
        self.generate_partitionwise_join_paths(st, rel)?;
        if self.rels[rel].relids.and(self.p.base) != top {
            self.generate_useful_gather_paths(st, rel, false)?;
        }
        set_cheapest(&mut self.rels[rel]);
        Ok(())
    }

    /// PG `standard_join_search`.
    fn standard_join_search(&mut self, st: &mut PlannerState, initial_rels: Vec<RelId>) -> Result<RelId> {
        let levels_needed = initial_rels.len();
        let outer_levels = std::mem::take(&mut self.join_rel_level);
        self.join_rel_level = vec![Vec::new(); levels_needed + 1];
        self.join_rel_level[1] = initial_rels;
        let top = self.all_base_rels();
        for lev in 2..=levels_needed {
            self.join_search_one_level(st, lev)?;
            for rel in self.join_rel_level[lev].clone() {
                self.finish_join_rel(st, rel, top)?;
            }
        }
        let found = self.join_rel_level[levels_needed].first().copied();
        self.join_rel_level = outer_levels;
        found.ok_or_else(|| PgError::internal(format!("failed to build any {levels_needed}-way joins")))
    }

    /// PG `generate_partitionwise_join_paths`.
    pub(crate) fn generate_partitionwise_join_paths(&mut self, st: &mut PlannerState, rel: RelId) -> Result<()> {
        if !self.rels[rel].is_join() || !self.rels[rel].is_partitioned() {
            return Ok(());
        }
        pgarbor_common::stack::check()?;
        let mut live_children = Vec::new();
        for child_rel in self.rels[rel].part_rels.clone().into_iter().flatten() {
            let before = self.enter(child_rel);
            let done = self.generate_partitionwise_join_paths(st, child_rel);
            self.leave(before);
            done?;
            if self.rels[child_rel].pathlist.is_empty() {
                self.rels[rel].nparts = Some(0);
                return Ok(());
            }
            set_cheapest(&mut self.rels[child_rel]);
            if !self.rels[child_rel].is_dummy() {
                live_children.push(child_rel);
            }
        }
        if live_children.is_empty() {
            self.mark_dummy_rel(rel);
            return Ok(());
        }
        self.add_paths_to_append_rel(st, rel, &live_children)
    }

    /// The cost and the rows of a path that `workers` share, of which `cpu` is what each has a share of.
    pub(crate) fn share_among(&self, st: &PlannerState, rel: RelId, cost: Cost, cpu: f64, workers: u32) -> (Cost, f64) {
        let r = &self.rels[rel];
        let divisor = get_parallel_divisor(st, workers);
        let total = cost.total - cpu + (cpu + r.target_cost * r.rows) / divisor;
        (Cost { startup: cost.startup, total }, clamp_rows(r.rows / divisor))
    }

    /// How many workers a scan of `rel` that reads so many pages is worth.
    pub(crate) fn workers_for(&self, st: &PlannerState, rel: RelId, heap_pages: Option<f64>, index_pages: Option<f64>) -> u32 {
        compute_parallel_worker(st, &self.rels[rel], heap_pages, index_pages, st.ctx.options.parallel.workers_per_gather)
    }
    /// Order `const = outer_param` as `outer_param = const` on `Result::one_time_filter` nodes inside
    /// parameterized append subqueries (matching PG `equivclass.c:generate_join_implied_equalities`
    /// placing the outer member on the left when no index scan commutes it; `join:4728`).
    fn outer_first_result_gates(&mut self, st: &PlannerState, node: &mut crate::plan::PlanNode) {
        match &mut node.kind {
            crate::plan::NodeKind::Result(r) => {
                if let Some(filter) = &mut r.one_time_filter
                    && let ExprKind::Op(op) = &mut filter.kind
                    && op.args.len() == 2
                    && matches!(op.args[0].kind, ExprKind::Const(_))
                    && matches!(&op.args[1].kind, ExprKind::Column(c) if c.levels_up > 0)
                    && self.p.ops.facts(st, op.op.op).is_some_and(|f| f.commutator == op.op.op)
                {
                    op.args.swap(0, 1);
                }
            }
            _ => {
                for child in node.children_mut() {
                    self.outer_first_result_gates(st, child);
                }
            }
        }
    }
}

/// PG `get_cheapest_fractional_path`.
pub(crate) fn get_cheapest_fractional_path(rel: &RelOptInfo, tuple_fraction: f64) -> Option<Rc<Path>> {
    let mut best_path = rel.cheapest_total_path.as_ref()?;
    if tuple_fraction <= 0.0 {
        return Some(Rc::clone(best_path));
    }
    let tuple_fraction = if tuple_fraction >= 1.0 && best_path.rows > 0.0 { tuple_fraction / best_path.rows } else { tuple_fraction };
    for path in rel.pathlist.iter().filter(|p| p.required_outer.is_empty()) {
        if !Rc::ptr_eq(path, best_path) && compare_fractional_path_costs(best_path, path, tuple_fraction).is_gt() {
            best_path = path;
        }
    }
    Some(Rc::clone(best_path))
}

/// PG `accumulate_append_subpath`.
pub(super) fn accumulate_append_subpath(path: &Rc<Path>, subpaths: &mut Vec<Rc<Path>>, special_subpaths: Option<&mut Vec<Rc<Path>>>) {
    match &path.node {
        PathNode::Append(apath) if !path.parallel_aware || apath.first_partial_path == 0 => {
            subpaths.extend(apath.subpaths.iter().cloned());
            return;
        }
        PathNode::Append(apath) => {
            if let Some(special) = special_subpaths {
                subpaths.extend(apath.subpaths[apath.first_partial_path..].iter().cloned());
                special.extend(apath.subpaths[..apath.first_partial_path].iter().cloned());
                return;
            }
        }
        PathNode::MergeAppend(mpath) => {
            subpaths.extend(mpath.subpaths.iter().cloned());
            return;
        }
        _ => {}
    }
    subpaths.push(Rc::clone(path));
}

/// PG `get_singleton_append_subpath`.
pub(super) fn get_singleton_append_subpath(path: &Rc<Path>) -> Rc<Path> {
    match &path.node {
        PathNode::Append(super::super::pathnodes::AppendPath { subpaths, .. }) | PathNode::MergeAppend(super::super::pathnodes::MergeAppendPath { subpaths, .. }) => match subpaths.as_slice() {
            [only] => Rc::clone(only),
            _ => Rc::clone(path),
        },
        _ => Rc::clone(path),
    }
}

/// Whether the executor can give the whole of `path` to one of several workers ([`crate::plan::GatherNode::serial`]).
pub(super) fn splits(path: &Path) -> bool {
    use super::super::pathnodes::JoinType;
    use crate::index::Pick;
    match &path.node {
        PathNode::Scan(s) => matches!(s.pick, Pick::Seq | Pick::Index(..)),
        PathNode::Sort(s) | PathNode::IncrementalSort(s) => splits(&s.subpath),
        PathNode::Append(a) => a.subpaths.iter().all(|p| splits(p)),
        PathNode::NestLoop(_) | PathNode::MergeJoin(_) | PathNode::HashJoin(_) => {
            path.join().is_some_and(|j| matches!(j.jointype, JoinType::Inner | JoinType::Left | JoinType::Semi | JoinType::Anti) && splits(&j.outer))
        }
        _ => false,
    }
}

/// PG `limit_needed`, for the query of a range entry.
pub(super) fn needs_limit(lp: &LogicalPlan) -> bool {
    match &lp.node {
        LogicalNode::Limit(_) => true,
        LogicalNode::Project(p) => needs_limit(&p.input),
        LogicalNode::Filter(f) => needs_limit(&f.input),
        _ => false,
    }
}

/// Strip redundant `col IS NOT NULL` conjuncts from `Result::one_time_filter` inside
/// pushed-down `UNION ALL` branches when the referenced outer column is provably non-null
/// and not nulled by an enclosing outer join (matching PG `join:5076`).
pub(in crate::optimizer) fn simplify_never_null_gates(p: &super::super::initsplan::Problem, node: &mut crate::plan::PlanNode) {
    let strip = |filter: BoundExpr| -> Option<BoundExpr> {
        let mut kept = Vec::new();
        for conj in crate::simplify::split_conjuncts(filter) {
            let redundant = matches!(
                &conj.kind,
                ExprKind::NullTest(nt)
                    if !nt.is_null
                        && !nt.row_semantics
                        && matches!(&nt.arg.kind, ExprKind::Column(c) if (c.levels_up == crate::join::MARK_LEVEL || c.levels_up == 0 || c.levels_up == 1 || c.levels_up == 2)
                            && p.entry(super::super::relids::NullSets::entry(c.rt_index)).is_some_and(|e| e.nulled_by.is_empty())
                            && p.never_null(&BoundExpr::new(
                                ExprKind::Column(pgarbor_sql::ir::ColumnRef { levels_up: 0, ..*c }),
                                nt.arg.ty,
                            )))
            );
            if !redundant {
                kept.push(conj);
            }
        }
        match kept.len() {
            0 => None,
            1 => kept.pop(),
            _ => Some(BoundExpr::and_all(kept)),
        }
    };
    match &mut node.kind {
        crate::plan::NodeKind::Result(r) => {
            if let Some(filter) = r.one_time_filter.take() {
                r.one_time_filter = strip(filter);
            }
        }
        crate::plan::NodeKind::Filter(f) if f.gate => {
            let pred = std::mem::replace(&mut f.predicate, BoundExpr::bool_const(true));
            simplify_never_null_gates(p, &mut f.input);
            match strip(pred) {
                Some(remaining) => f.predicate = remaining,
                None => {
                    let placeholder = crate::plan::PlanNode::new(crate::plan::NodeKind::BitmapOr(Vec::new()), Vec::new());
                    let inner = std::mem::replace(&mut f.input, placeholder);
                    *node = inner;
                }
            }
        }
        crate::plan::NodeKind::Append(a) => {
            for child in &mut a.children {
                simplify_never_null_gates(p, child);
            }
        }
        crate::plan::NodeKind::Project(pr) => simplify_never_null_gates(p, &mut pr.input),
        _ => {}
    }
}

/// PG `is_dummy_rel`: a `Result` that never runs, also with set-returning functions computed over it.
pub(crate) fn returns_nothing(node: &PlanNode) -> bool {
    use crate::plan::NodeKind;
    match &node.kind {
        NodeKind::Result(r) => r.one_time_filter.as_ref().is_some_and(BoundExpr::is_false_const),
        NodeKind::ProjectSet(p) => returns_nothing(&p.input),
        NodeKind::Project(p) => returns_nothing(&p.input),
        _ => false,
    }
}

/// The conditions that `e` consists of.
pub(crate) fn conjuncts(e: &BoundExpr) -> Vec<&BoundExpr> {
    match &e.kind {
        ExprKind::Bool(b) if b.op == BoolOp::And => b.args.iter().flat_map(conjuncts).collect(),
        _ => vec![e],
    }
}
