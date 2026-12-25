//! Ported from PostgreSQL's `src/backend/optimizer/path/costsize.c` under the PostgreSQL License (THIRD_PARTY_NOTICES.md),
//! with `ExecChooseHashTableSize` of `src/backend/executor/nodeHash.c`.
//!
//! What paths cost. The costs of the ways to read one table are in [`crate::scan_cost`], how many rows conditions leave is in
//! [`super::clausesel`].
use std::rc::Rc;

use pgarbor_common::Result;
use pgarbor_sql::ir::{BoundExpr, ExprKind, FrameBound, FrameUnits};
use pgarbor_types::Datum;

use super::clausesel::Partners;
use super::initsplan::{Kind, Special};
use super::pathnodes::{AppendPath, JoinCostWorkspace, JoinPathExtraData, JoinType, Path, PathKey, PathNode, PlannerInfo, RelId, RelOptInfo, SemiAntiJoinFactors, UniqueMethod};
use super::relids::Relids;
use crate::context::PlannerState;
use crate::cost::{CPU_OPERATOR_COST, CPU_TUPLE_COST, RANDOM_PAGE_COST, SEQ_PAGE_COST};
use crate::join_cost::Span;
use crate::join_size;
use crate::plan::{AggStrategy, SortKeySpec};
use crate::relstats::clamp_rows;
use crate::scan_cost::{Cost, SortSize};

/// PG `DEFAULT_INEQ_SEL` (selfuncs.c).
const DEFAULT_INEQ_SEL: f64 = 1.0 / 3.0;

/// PG `QualCost`.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct QualCost {
    pub startup: f64,
    pub per_tuple: f64,
}

/// PG `AggClauseCosts`.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct AggClauseCosts {
    pub trans_cost: QualCost,
    pub final_cost: QualCost,
    pub transition_space: f64,
}

const BLCKSZ: f64 = 8192.0;
/// `APPEND_CPU_COST_MULTIPLIER`.
const APPEND_CPU_COST_MULTIPLIER: f64 = 0.5;
/// `disable_cost`.
const DISABLE_COST: f64 = 1.0e10;

/// PG `rint`.
fn rint(x: f64) -> f64 {
    x.round_ties_even()
}

fn maxalign(bytes: f64) -> f64 {
    (bytes / 8.0).ceil() * 8.0
}

/// PG `relation_byte_size`.
pub(crate) fn relation_byte_size(tuples: f64, width: f64) -> f64 {
    tuples * (maxalign(width) + 24.0)
}

/// PG `page_size`.
fn page_size(tuples: f64, width: f64) -> f64 {
    (relation_byte_size(tuples, width) / BLCKSZ).ceil()
}

/// PG `get_parallel_divisor`: how many times faster `parallel_workers` workers with their leader are.
pub(crate) fn get_parallel_divisor(st: &PlannerState, parallel_workers: u32) -> f64 {
    let mut parallel_divisor = f64::from(parallel_workers);
    if st.ctx.options.parallel.leader_participation {
        let leader_contribution = 1.0 - 0.3 * f64::from(parallel_workers);
        if leader_contribution > 0.0 {
            parallel_divisor += leader_contribution;
        }
    }
    parallel_divisor
}

/// PG `compute_gather_rows`.
pub(crate) fn compute_gather_rows(st: &PlannerState, rows: f64, parallel_workers: u32) -> f64 {
    clamp_rows(rows * get_parallel_divisor(st, parallel_workers))
}

/// PG `append_nonpartial_cost`: the costs of paths of which each is run by one of the workers, the dearest first.
pub(crate) fn append_nonpartial_cost(costs: &[f64], parallel_workers: u32) -> f64 {
    let arrlen = costs.len().min(parallel_workers as usize);
    let (first, others) = costs.split_at(arrlen);
    let mut costarr = first.to_vec();
    let mut min_index = arrlen.saturating_sub(1);
    for cost in others {
        if let Some(slot) = costarr.get_mut(min_index) {
            *slot += cost;
        }
        min_index = 0;
        for i in 0..arrlen {
            if costarr[i] < costarr[min_index] {
                min_index = i;
            }
        }
    }
    costarr.into_iter().fold(0.0, f64::max)
}

/// The number of buckets and batches of a hash table.
#[derive(Clone, Copy, Debug)]
pub(crate) struct HashTableSize {
    pub numbuckets: f64,
    pub numbatches: f64,
}

/// PG `ExecChooseHashTableSize`, with a skew table. `hash_mem` is `get_hash_memory_limit()`.
pub(crate) fn exec_choose_hash_table_size(ntuples: f64, tupwidth: f64, try_combined_hash_mem: bool, parallel_workers: u32, hash_mem: f64) -> HashTableSize {
    const POINTER: f64 = 8.0;
    const MAX_ALLOC: f64 = 1_073_741_823.0;
    const INT_MAX: f64 = 2_147_483_647.0;
    // HJTUPLE_OVERHEAD, MAXALIGN(SizeofMinimalTupleHeader).
    let ntuples = if ntuples <= 0.0 { 1000.0 } else { ntuples };
    let tupsize = 16.0 + 16.0 + maxalign(tupwidth.floor());
    let inner_rel_bytes = ntuples * tupsize;
    let mut hash_table_bytes = hash_mem.floor();
    if try_combined_hash_mem {
        hash_table_bytes *= f64::from(parallel_workers + 1);
    }
    let mut space_allowed = hash_table_bytes;
    // The part of the memory for the most common values: SKEW_HASH_MEM_PERCENT, and SKEW_BUCKET_OVERHEAD in each.
    let bytes_per_mcv = tupsize + 8.0 * POINTER + 4.0 + 16.0;
    let skew_mcvs = ((hash_table_bytes / bytes_per_mcv).floor() * 2.0 / 100.0).floor().min(INT_MAX);
    if skew_mcvs > 0.0 {
        hash_table_bytes -= skew_mcvs * bytes_per_mcv;
    }
    let prevpower2 = |n: f64| 2f64.powf(n.max(1.0).log2().floor());
    let nextpower2 = |n: f64| 2f64.powf(n.max(1.0).log2().ceil());
    let mut max_pointers = (hash_table_bytes / POINTER).floor().min((MAX_ALLOC / POINTER).floor());
    max_pointers = prevpower2(max_pointers).min(1_073_741_824.0);
    // NTUP_PER_BUCKET is 1.
    let mut nbuckets = nextpower2(ntuples.ceil().min(max_pointers).max(1024.0));
    let mut nbatch = 1.0;
    let bucket_bytes = POINTER * nbuckets;
    if inner_rel_bytes + bucket_bytes > hash_table_bytes {
        if try_combined_hash_mem {
            return exec_choose_hash_table_size(ntuples, tupwidth, false, parallel_workers, hash_mem);
        }
        let bucket_size = tupsize + POINTER;
        let sbuckets = if hash_table_bytes <= bucket_size { 1.0 } else { nextpower2((hash_table_bytes / bucket_size).floor()) };
        nbuckets = nextpower2(sbuckets.min(max_pointers));
        let bucket_bytes = nbuckets * POINTER;
        let dbatch = (inner_rel_bytes / (hash_table_bytes - bucket_bytes).max(1.0)).ceil().min(max_pointers);
        nbatch = nextpower2(dbatch.max(2.0));
    }
    // Many batches would need more memory for their buffers than a larger table.
    while nbatch > 1.0 {
        if nbuckets > (MAX_ALLOC / POINTER / 2.0).floor() || nbatch < (space_allowed / BLCKSZ).floor() {
            break;
        }
        nbuckets *= 2.0;
        space_allowed *= 2.0;
        nbatch /= 2.0;
    }
    HashTableSize { numbuckets: nbuckets, numbatches: nbatch }
}

impl PlannerInfo {
    // -----------------------------------------------------------------------------------------
    // Paths over other paths
    // -----------------------------------------------------------------------------------------

    /// PG `cost_gather`.
    pub(crate) fn cost_gather(&self, st: &PlannerState, rows: f64, subpath: &Path) -> Cost {
        let p = &st.ctx.options.parallel;
        let startup_cost = subpath.cost.startup + p.setup_cost;
        let run_cost = subpath.cost.total - subpath.cost.startup + p.tuple_cost * rows;
        Cost { startup: startup_cost, total: startup_cost + run_cost }
    }

    /// PG `cost_gather_merge`, with the disabled nodes.
    pub(crate) fn cost_gather_merge(&self, st: &PlannerState, num_workers: u32, rows: f64, subpath: &Path) -> (u32, Cost) {
        gather_merge_cost(st, num_workers, rows, subpath.disabled_nodes, subpath.cost)
    }

    /// PG `cost_sort`, with the disabled nodes.
    pub(crate) fn cost_sort(&self, st: &PlannerState, input_disabled_nodes: u32, input_cost: f64, tuples: f64, width: f64, limit_tuples: f64) -> (u32, Cost) {
        let size = SortSize { rows: tuples, width, kept: (limit_tuples > 0.0).then_some(limit_tuples), memory: st.ctx.options.work_mem };
        let cost = Cost { startup: input_cost, total: input_cost }.sorted(size);
        (input_disabled_nodes + u32::from(!st.ctx.options.enable_sort), cost)
    }

    /// PG `cost_incremental_sort`.
    pub(crate) fn cost_incremental_sort(&self, st: &PlannerState, pathkeys: &[PathKey], presorted_keys: usize, subpath: &Path, limit_tuples: f64) -> Result<Cost> {
        let size = SortSize { rows: subpath.rows, width: subpath.width, kept: (limit_tuples > 0.0).then_some(limit_tuples), memory: st.ctx.options.work_mem };
        let mut presorted_exprs = Vec::with_capacity(presorted_keys);
        for key in &pathkeys[..presorted_keys.min(pathkeys.len())] {
            if let Some(member) = self.p.classes.get(key.class).members.first() {
                presorted_exprs.push(self.p.plain(&member.expr)?);
            }
        }
        let input_tuples = subpath.rows.max(2.0);
        let (groups, _) = self.estimate_num_groups(st, &presorted_exprs, input_tuples)?;
        Ok(subpath.cost.sorted_by_groups(size, groups))
    }

    /// PG `strip_all_phvs_mutator` / `PVC_RECURSE_PLACEHOLDERS` for statistics lookup:
    /// replace `Computed` (PlaceHolderVar) column references with their underlying expressions.
    fn unwrap_computed(&self, expr: &BoundExpr) -> Result<BoundExpr> {
        if self.p.computed.is_empty() {
            return Ok(expr.clone());
        }
        self.unwrap_computed_depth(expr, 0)
    }

    fn unwrap_computed_depth(&self, expr: &BoundExpr, depth: usize) -> Result<BoundExpr> {
        if depth >= 16 {
            return Ok(expr.clone());
        }
        let computed = &self.p.computed;
        let mut changed = false;
        let out = expr.clone().transform(&mut |e: BoundExpr| {
            if let ExprKind::Column(c) = &e.kind {
                if c.levels_up == 0 {
                    let entry = super::relids::NullSets::entry(c.rt_index);
                    if let Some(comp) = computed.iter().find(|comp| comp.entry == entry && comp.attnum == c.attnum) {
                        changed = true;
                        return self.p.plain(&comp.expr);
                    }
                }
            }
            Ok(e)
        })?;
        if changed { self.unwrap_computed_depth(&out, depth + 1) } else { Ok(out) }
    }

    /// PG `estimate_num_groups`, and whether that is a guess. The expressions are in the terms of the tables the query
    /// names.
    pub(crate) fn estimate_num_groups(&self, st: &PlannerState, exprs: &[BoundExpr], rows: f64) -> Result<(f64, bool)> {
        let mut unwrapped = Vec::with_capacity(exprs.len());
        for e in exprs {
            unwrapped.push(self.unwrap_computed(e)?);
        }
        match &self.p.view {
            None => join_size::groups(st, &self.from, &unwrapped, rows),
            Some((_, child)) => {
                let exprs: Vec<BoundExpr> = unwrapped.iter().map(|e| child.adjust(e.clone())).collect::<Result<_>>()?;
                let own = |rt: u32| child.members.values().map(|(scan, _)| scan.as_ref()).find(|s| s.rt_index == rt);
                join_size::groups_among(st, self.p.level, &|rt| own(rt).or_else(|| join_size::scan_in(&self.from, rt)), &exprs, rows)
            }
        }
    }

    /// PG `cost_append`.
    pub(crate) fn cost_append(&self, st: &PlannerState, path: &mut Path) {
        (path.disabled_nodes, path.cost, path.rows) = (0, Cost::default(), 0.0);
        let PathNode::Append(AppendPath { subpaths, first_partial_path, limit_tuples }) = &path.node else { return };
        if subpaths.is_empty() {
            return;
        }
        let (mut disabled_nodes, mut cost, mut rows) = (0, Cost::default(), 0.0);
        if !path.parallel_aware {
            if path.pathkeys.is_empty() {
                cost.startup = subpaths.first().map_or(0.0, |p| p.cost.startup);
                for subpath in subpaths {
                    rows += subpath.rows;
                    disabled_nodes += subpath.disabled_nodes;
                    cost.total += subpath.cost.total;
                }
            } else {
                for subpath in subpaths {
                    let (disabled, own) = if subpath.pathkeys.starts_with(&path.pathkeys) {
                        (subpath.disabled_nodes, subpath.cost)
                    } else {
                        self.cost_sort(st, subpath.disabled_nodes, subpath.cost.total, subpath.rows, subpath.width, *limit_tuples)
                    };
                    rows += subpath.rows;
                    disabled_nodes += disabled;
                    cost.startup += own.startup;
                    cost.total += own.total;
                }
            }
        } else {
            let parallel_divisor = get_parallel_divisor(st, path.parallel_workers);
            for (i, subpath) in subpaths.iter().enumerate() {
                if i == 0 {
                    cost.startup = subpath.cost.startup;
                } else if i < path.parallel_workers as usize {
                    cost.startup = cost.startup.min(subpath.cost.startup);
                }
                if i < *first_partial_path {
                    rows += subpath.rows / parallel_divisor;
                } else {
                    rows += subpath.rows * (get_parallel_divisor(st, subpath.parallel_workers) / parallel_divisor);
                    cost.total += subpath.cost.total;
                }
                disabled_nodes += subpath.disabled_nodes;
                rows = clamp_rows(rows);
            }
            let nonpartial: Vec<f64> = subpaths[..*first_partial_path].iter().map(|p| p.cost.total).collect();
            cost.total += append_nonpartial_cost(&nonpartial, path.parallel_workers);
        }
        cost.total += CPU_TUPLE_COST * APPEND_CPU_COST_MULTIPLIER * rows;
        (path.disabled_nodes, path.cost, path.rows) = (disabled_nodes, cost, rows);
    }

    /// PG `cost_merge_append`.
    pub(crate) fn cost_merge_append(&self, n_streams: usize, input: Cost, tuples: f64) -> Cost {
        let n = (n_streams as f64).max(2.0);
        let log_n = n.log2();
        let comparison_cost = 2.0 * CPU_OPERATOR_COST;
        let startup_cost = comparison_cost * n * log_n;
        let mut run_cost = tuples * comparison_cost * log_n;
        run_cost += CPU_TUPLE_COST * APPEND_CPU_COST_MULTIPLIER * tuples;
        Cost { startup: startup_cost + input.startup, total: startup_cost + run_cost + input.total }
    }

    /// PG `cost_material`, and what reading the rows again costs.
    pub(crate) fn cost_material(&self, st: &PlannerState, subpath: &Path) -> (Cost, Cost) {
        let tuples = subpath.rows;
        let nbytes = relation_byte_size(tuples, subpath.width);
        let spilled = if nbytes > st.ctx.options.work_mem { SEQ_PAGE_COST * (nbytes / BLCKSZ).ceil() } else { 0.0 };
        let run_cost = subpath.cost.total - subpath.cost.startup + 2.0 * CPU_OPERATOR_COST * tuples + spilled;
        let cost = Cost { startup: subpath.cost.startup, total: subpath.cost.startup + run_cost };
        (cost, Cost { startup: 0.0, total: CPU_OPERATOR_COST * tuples + spilled })
    }

    /// PG `cost_memoize_rescan`.
    pub(crate) fn cost_memoize_rescan(&self, st: &PlannerState, subpath: &Path, param_exprs: &[BoundExpr], calls: f64) -> Result<Cost> {
        let mut plain = Vec::with_capacity(param_exprs.len());
        for e in param_exprs {
            plain.push(self.p.plain(e)?);
        }
        let (groups, guess) = self.estimate_num_groups(st, &plain, calls)?;
        let ndistinct = if guess { calls } else { groups };
        let input = crate::join_cost::Input { cost: subpath.cost, again: subpath.rescan, rows: subpath.rows, width: subpath.width };
        Ok(crate::join_cost::remembered(input, calls, ndistinct, st.ctx.options.hash_mem).input.again)
    }

    // -----------------------------------------------------------------------------------------
    // Joins
    // -----------------------------------------------------------------------------------------

    /// PG `cost_qual_eval` of conditions: the operators evaluated for one row.
    pub(crate) fn cost_qual_eval(&self, st: &PlannerState, quals: &[usize]) -> f64 {
        quals.iter().map(|c| crate::qual_order::per_row(st.ctx.env, &st.subplans, &self.p.clauses[*c].expr)).sum::<f64>() * CPU_OPERATOR_COST
    }

    /// PG `initial_cost_nestloop`.
    pub(crate) fn initial_cost_nestloop(&self, st: &PlannerState, jointype: JoinType, outer_path: &Path, inner_path: &Path, extra: &JoinPathExtraData) -> JoinCostWorkspace {
        let outer_path_rows = outer_path.rows;
        let disabled_nodes = u32::from(!st.ctx.options.enable_nestloop) + inner_path.disabled_nodes + outer_path.disabled_nodes;
        let rescan = inner_path.rescan;
        let startup_cost = outer_path.cost.startup + inner_path.cost.startup;
        let mut run_cost = outer_path.cost.total - outer_path.cost.startup;
        if outer_path_rows > 1.0 {
            run_cost += (outer_path_rows - 1.0) * rescan.startup;
        }
        let inner_run_cost = inner_path.cost.total - inner_path.cost.startup;
        let inner_rescan_run_cost = rescan.total - rescan.startup;
        let mut workspace = JoinCostWorkspace::default();
        if matches!(jointype, JoinType::Semi | JoinType::Anti) || extra.inner_unique {
            (workspace.inner_run_cost, workspace.inner_rescan_run_cost) = (inner_run_cost, inner_rescan_run_cost);
        } else {
            run_cost += inner_run_cost;
            if outer_path_rows > 1.0 {
                run_cost += (outer_path_rows - 1.0) * inner_rescan_run_cost;
            }
        }
        JoinCostWorkspace { disabled_nodes, startup_cost, total_cost: startup_cost + run_cost, run_cost, ..workspace }
    }

    /// The rows of a join path that all participants have, as those of one of them.
    fn rows_of_participant(&self, st: &PlannerState, path: &mut Path) {
        if path.parallel_workers > 0 {
            path.rows = clamp_rows(path.rows / get_parallel_divisor(st, path.parallel_workers));
        }
    }

    /// PG `final_cost_nestloop`. The path has the rows of all participants.
    pub(crate) fn final_cost_nestloop(&self, st: &PlannerState, path: &mut Path, workspace: &JoinCostWorkspace, extra: &JoinPathExtraData) {
        self.rows_of_participant(st, path);
        path.disabled_nodes = workspace.disabled_nodes;
        let Some(join) = path.join() else { return };
        let one = |rows: f64| if rows <= 0.0 { 1.0 } else { rows };
        let (outer_path_rows, inner_path_rows) = (one(join.outer.rows), one(join.inner.rows));
        let (startup_cost, mut run_cost) = (workspace.startup_cost, workspace.run_cost);
        let half = matches!(join.jointype, JoinType::Semi | JoinType::Anti) || extra.inner_unique;
        let ntuples = match extra.semifactors.filter(|_| half) {
            Some(SemiAntiJoinFactors { outer_match_frac, match_count }) => {
                let (inner_run_cost, inner_rescan_run_cost) = (workspace.inner_run_cost, workspace.inner_rescan_run_cost);
                let mut outer_matched_rows = rint(outer_path_rows * outer_match_frac);
                let mut outer_unmatched_rows = outer_path_rows - outer_matched_rows;
                let inner_scan_frac = 2.0 / (match_count + 1.0);
                let mut ntuples = outer_matched_rows * inner_path_rows * inner_scan_frac;
                if join.joinrestrictinfo.is_empty() && has_indexed_join_quals(&join.inner) {
                    run_cost += inner_run_cost * inner_scan_frac;
                    if outer_matched_rows > 1.0 {
                        run_cost += (outer_matched_rows - 1.0) * inner_rescan_run_cost * inner_scan_frac;
                    }
                    run_cost += outer_unmatched_rows * inner_rescan_run_cost / inner_path_rows;
                } else {
                    ntuples += outer_unmatched_rows * inner_path_rows;
                    run_cost += inner_run_cost;
                    if outer_unmatched_rows >= 1.0 {
                        outer_unmatched_rows -= 1.0;
                    } else {
                        outer_matched_rows -= 1.0;
                    }
                    if outer_matched_rows > 0.0 {
                        run_cost += outer_matched_rows * inner_rescan_run_cost * inner_scan_frac;
                    }
                    if outer_unmatched_rows > 0.0 {
                        run_cost += outer_unmatched_rows * inner_rescan_run_cost;
                    }
                }
                ntuples
            }
            None => outer_path_rows * inner_path_rows,
        };
        run_cost += (CPU_TUPLE_COST + self.cost_qual_eval(st, &join.joinrestrictinfo)) * ntuples;
        run_cost += self.rels[path.parent].target_cost * path.rows;
        path.cost = Cost { startup: startup_cost, total: startup_cost + run_cost };
    }

    /// PG `initial_cost_mergejoin`. The sort keys are empty for an input that is sorted already.
    pub(crate) fn initial_cost_mergejoin(
        &mut self,
        st: &PlannerState,
        jointype: JoinType,
        mergeclauses: &[usize],
        (outer_path, outersortkeys, outer_presorted_keys): (&Path, &[PathKey], usize),
        (inner_path, innersortkeys): (&Path, &[PathKey]),
    ) -> Result<JoinCostWorkspace> {
        let one = |rows: f64| if rows <= 0.0 { 1.0 } else { rows };
        let (outer_path_rows, inner_path_rows) = (one(outer_path.rows), one(inner_path.rows));
        let [outer_span, inner_span] = match mergeclauses.first() {
            Some(first) if jointype != JoinType::Full => self.cached_scansel(st, *first, jointype, outer_path, inner_path)?,
            _ => [Span { start: 0.0, end: 1.0 }; 2],
        };
        let outer_skip_rows = rint(outer_path_rows * outer_span.start);
        let inner_skip_rows = rint(inner_path_rows * inner_span.start);
        let outer_rows = clamp_rows(outer_path_rows * outer_span.end);
        let inner_rows = clamp_rows(inner_path_rows * inner_span.end);
        let (outerstartsel, innerstartsel) = (outer_skip_rows / outer_path_rows, inner_skip_rows / inner_path_rows);
        let (outerendsel, innerendsel) = (outer_rows / outer_path_rows, inner_rows / inner_path_rows);
        let mut disabled_nodes = u32::from(!st.ctx.options.enable_mergejoin);
        let outer = if outersortkeys.is_empty() {
            (outer_path.disabled_nodes, outer_path.cost)
        } else if st.ctx.options.enable_incremental_sort && outer_presorted_keys > 0 {
            (outer_path.disabled_nodes, self.cost_incremental_sort(st, outersortkeys, outer_presorted_keys, outer_path, -1.0)?)
        } else {
            self.cost_sort(st, outer_path.disabled_nodes, outer_path.cost.total, outer_path_rows, outer_path.width, -1.0)
        };
        let inner = if innersortkeys.is_empty() {
            (inner_path.disabled_nodes, inner_path.cost)
        } else {
            self.cost_sort(st, inner_path.disabled_nodes, inner_path.cost.total, inner_path_rows, inner_path.width, -1.0)
        };
        disabled_nodes += outer.0 + inner.0;
        let (outer, inner) = (outer.1, inner.1);
        let mut startup_cost = outer.startup + (outer.total - outer.startup) * outerstartsel;
        let run_cost = (outer.total - outer.startup) * (outerendsel - outerstartsel);
        startup_cost += inner.startup + (inner.total - inner.startup) * innerstartsel;
        let inner_run_cost = (inner.total - inner.startup) * (innerendsel - innerstartsel);
        Ok(JoinCostWorkspace {
            disabled_nodes,
            startup_cost,
            total_cost: startup_cost + run_cost + inner_run_cost,
            run_cost,
            inner_run_cost,
            outer_rows,
            inner_rows,
            outer_skip_rows,
            inner_skip_rows,
            ..JoinCostWorkspace::default()
        })
    }

    /// PG `cached_scansel`: the parts of the outer and the inner input that a merge by condition `clause` reads.
    fn cached_scansel(&mut self, st: &PlannerState, clause: usize, jointype: JoinType, outer: &Path, inner: &Path) -> Result<[Span; 2]> {
        let c = &self.p.clauses[clause];
        let whole = [Span { start: 0.0, end: 1.0 }; 2];
        let Some((a, b)) = c.operands() else { return Ok(whole) };
        let reversed = c.sides(outer.relids, inner.relids) == Some(false);
        let (a, b) = if reversed { (b, a) } else { (a, b) };
        // Members of an append relation have values of their own.
        let key = (clause, reversed, jointype, self.p.view.is_some().then_some((outer.parent, inner.parent)));
        if let Some(known) = self.scansel_cache.get(&key) {
            return Ok(*known);
        }
        let join = match jointype {
            // Both read to the end what they keep without a partner.
            JoinType::RightAnti => crate::plan::JoinType::Right,
            other => other.executed(),
        };
        let (left, right) = (self.p.values(st, a, outer.rows)?, self.p.values(st, b, inner.rows)?);
        // PG `mergejoinscansel` (`selfuncs.c`): when histogram/MCV ranges are strictly disjoint, `scalarineqsel`
        // yields `start == end` (0/0 or 1/1), which PG resets to `[0.0, 1.0]` rather than clamping to `1e-4`.
        let spans = if Self::ranges_disjoint(&left, &right) {
            whole
        } else {
            join_size::spans_of(join, (&left, &right), (a.ty, b.ty))?
        };
        self.scansel_cache.insert(key, spans);
    Ok(spans)
}

/// Whether the histogram/MCV value ranges of `left` and `right` are strictly disjoint (`high2 < low1` or `high1 < low2`).
fn ranges_disjoint(left: &join_size::Values<'_>, right: &join_size::Values<'_>) -> bool {
    use pgarbor_catalog::model::stats::{KIND_HISTOGRAM, KIND_MCV};
    use std::cmp::Ordering;

    fn bounds<'a>(v: &'a join_size::Values<'a>) -> Option<(&'a Datum, &'a Datum)> {
        let (rel, attnum) = v.column.as_ref()?;
        let stats = rel.column(*attnum)?;
        let hist = stats.slot(KIND_HISTOGRAM).and_then(|h| Some((h.values.first()?, h.values.last()?)));
        let mcv = stats.slot(KIND_MCV).map(|m| m.values.as_slice()).unwrap_or_default();
        if hist.is_none() && mcv.is_empty() {
            return None;
        }
        let mut all = mcv.iter().chain(hist.map(|b| b.0)).chain(hist.map(|b| b.1));
        let first = all.next()?;
        all.try_fold((first, first), |(low, high), x| {
            let low = if crate::relstats::order(x, low)? == Ordering::Less { x } else { low };
            let high = if crate::relstats::order(x, high)? == Ordering::Greater { x } else { high };
            Some((low, high))
        })
    }

    let Some(((low1, high1), (low2, high2))) = bounds(left).zip(bounds(right)) else {
        return false;
    };
    matches!(
        (crate::relstats::order(high2, low1), crate::relstats::order(high1, low2)),
        (Some(Ordering::Less), _) | (_, Some(Ordering::Less))
    )
}

    /// PG `approx_tuple_count`.
    fn approx_tuple_count(&self, st: &PlannerState, outer_rows: f64, inner_rows: f64, quals: &[usize]) -> Result<f64> {
        // The share first, as PostgreSQL multiplies: it decides how a half is rounded.
        Ok(clamp_rows(self.p.share(st, quals, None)? * outer_rows * inner_rows))
    }

    /// PG `final_cost_mergejoin`.
    pub(crate) fn final_cost_mergejoin(&self, st: &PlannerState, path: &mut Path, workspace: &JoinCostWorkspace, extra: &JoinPathExtraData) -> Result<()> {
        self.rows_of_participant(st, path);
        path.disabled_nodes = workspace.disabled_nodes;
        let (target_cost, rows) = (self.rels[path.parent].target_cost, path.rows);
        let PathNode::MergeJoin(merge) = &mut path.node else { return Ok(()) };
        let inner_path = &merge.join.inner;
        let inner_path_rows = if inner_path.rows <= 0.0 { 1.0 } else { inner_path.rows };
        let (mut startup_cost, mut run_cost) = (workspace.startup_cost, workspace.run_cost);
        let merge_qual_cost = self.cost_qual_eval(st, &merge.mergeclauses);
        let qp_qual_cost = self.cost_qual_eval(st, &merge.join.joinrestrictinfo) - merge_qual_cost;
        let half = matches!(merge.join.jointype, JoinType::Semi | JoinType::Anti) || extra.inner_unique;
        merge.skip_mark_restore = half && merge.join.joinrestrictinfo.len() == merge.mergeclauses.len();
        let mergejointuples = self.approx_tuple_count(st, merge.join.outer.rows, merge.join.inner.rows, &merge.mergeclauses)?;
        let rescannedtuples = if matches!(merge.join.outer.node, PathNode::Unique(_)) || merge.skip_mark_restore { 0.0 } else { (mergejointuples - inner_path_rows).max(0.0) };
        let rescanratio = 1.0 + rescannedtuples / workspace.inner_rows;
        let bare_inner_cost = workspace.inner_run_cost * rescanratio;
        let mat_inner_cost = workspace.inner_run_cost + CPU_OPERATOR_COST * workspace.inner_rows * rescanratio;
        let enable_material = st.ctx.options.enable_material;
        merge.materialize_inner = if merge.skip_mark_restore {
            false
        } else if enable_material && mat_inner_cost < bare_inner_cost {
            true
        } else if merge.innersortkeys.is_empty() && (!inner_path.supports_mark_restore() || is_subquery_scan(inner_path)) {
            true
        } else {
            enable_material && !merge.innersortkeys.is_empty() && relation_byte_size(inner_path_rows, inner_path.width) > st.ctx.options.work_mem
        };
        run_cost += if merge.materialize_inner { mat_inner_cost } else { bare_inner_cost };
        startup_cost += merge_qual_cost * (workspace.outer_skip_rows + workspace.inner_skip_rows * rescanratio);
        run_cost += merge_qual_cost * ((workspace.outer_rows - workspace.outer_skip_rows) + (workspace.inner_rows - workspace.inner_skip_rows) * rescanratio);
        run_cost += (CPU_TUPLE_COST + qp_qual_cost) * mergejointuples;
        run_cost += target_cost * rows;
        path.cost = Cost { startup: startup_cost, total: startup_cost + run_cost };
        Ok(())
    }

    /// PG `initial_cost_hashjoin`.
    pub(crate) fn initial_cost_hashjoin(&self, st: &PlannerState, hashclauses: &[usize], outer_path: &Path, inner_path: &Path, parallel_hash: bool) -> JoinCostWorkspace {
        let (outer_path_rows, inner_path_rows) = (outer_path.rows, inner_path.rows);
        let num_hashclauses = hashclauses.len() as f64;
        let disabled_nodes = u32::from(!st.ctx.options.enable_hashjoin) + inner_path.disabled_nodes + outer_path.disabled_nodes;
        let mut startup_cost = outer_path.cost.startup;
        let mut run_cost = outer_path.cost.total - outer_path.cost.startup;
        startup_cost += inner_path.cost.total;
        startup_cost += (CPU_OPERATOR_COST * num_hashclauses + CPU_TUPLE_COST) * inner_path_rows;
        run_cost += CPU_OPERATOR_COST * num_hashclauses * outer_path_rows;
        let mut inner_rows_total = inner_path_rows;
        if parallel_hash {
            inner_rows_total *= get_parallel_divisor(st, inner_path.parallel_workers);
        }
        let size = exec_choose_hash_table_size(inner_rows_total, inner_path.width, parallel_hash, outer_path.parallel_workers, st.ctx.options.hash_mem);
        if size.numbatches > 1.0 {
            let outerpages = page_size(outer_path_rows, outer_path.width);
            let innerpages = page_size(inner_path_rows, inner_path.width);
            startup_cost += SEQ_PAGE_COST * innerpages;
            run_cost += SEQ_PAGE_COST * (innerpages + 2.0 * outerpages);
        }
        JoinCostWorkspace {
            disabled_nodes,
            startup_cost,
            total_cost: startup_cost + run_cost,
            run_cost,
            numbuckets: size.numbuckets,
            numbatches: size.numbatches,
            inner_rows_total,
            ..JoinCostWorkspace::default()
        }
    }

    /// PG `estimate_hash_bucket_stats` for all hash keys: the share of the inner rows in the bucket of an outer row, and that
    /// of the most common value.
    fn hash_bucket_stats(&mut self, st: &PlannerState, hashclauses: &[usize], outer: &Path, inner: &Path, virtualbuckets: f64) -> Result<(f64, f64)> {
        if matches!(&inner.node, PathNode::Unique(u) if u.umethod != UniqueMethod::Noop) || matches!(inner.node, PathNode::Unique(_)) {
            return Ok((1.0 / virtualbuckets, 0.0));
        }
        let mut keys: Vec<(BoundExpr, bool)> = Vec::with_capacity(hashclauses.len());
        for c in hashclauses {
            let clause = &self.p.clauses[*c];
            let reversed = clause.sides(outer.relids, inner.relids) == Some(false);
            if let Some((a, b)) = clause.operands() {
                keys.push((if reversed { a.clone() } else { b.clone() }, reversed));
            }
        }
        let named: Vec<Option<&BoundExpr>> = keys.iter().map(|(e, _)| Some(e)).collect();
        let (mut bucketsize, joint) = {
            let of_entry = |rt| self.p.scan_of(super::relids::NullSets::entry(rt));
            join_size::joint_bucket(st, self.p.level, &named, of_entry)?
        };
        let mut mcvfreq = 1.0f64;
        for (((key, reversed), joint), clause) in keys.iter().zip(joint).zip(hashclauses) {
            let mut values = self.p.values(st, key, inner.rows)?;
            // For partitioned parents (or filtered member appends), `values_of_scan` calls
            // `estimate_scan_rows` which falls back to `DEFAULT_TABLE_ROWS * heuristic_sel`
            // because the parent itself has no relpages/reltuples row. Use the rel's actual
            // filtered row estimate (PG `estimate_hash_bucket_stats` uses `baserel->rows`).
            // For a subquery with `LIMIT` (e.g. `select_parallel:1152`), PG's `examine_variable`
            // inspects the inner base rel's `rows` rather than the `LIMIT` wrapper's row count.
            let target_entry = if self.rels[inner.parent].is_simple() {
                self.rels[inner.parent].relids.single()
            } else if self.p.view.is_none() {
                match &pgarbor_sql::predicate::strip_relabel(key).kind {
                    ExprKind::Column(c) if c.levels_up == 0 => Some(super::relids::NullSets::entry(c.rt_index)),
                    _ => None,
                }
            } else {
                None
            };
            let rel_rows = if let Some(entry_id) = target_entry
                && let Some(entry) = self.p.entry(entry_id)
                && matches!(entry.scan().map(|s| &s.source), Some(crate::logical::ScanSource::Subquery(_)))
                && let Some(node) = &entry.node
                && let Some(inner_rows) = rows_below_limit(node)
            {
                Some(inner_rows)
            } else if self.rels[inner.parent].is_simple() {
                Some(self.rels[inner.parent].rows)
            } else if self.p.view.is_none() {
                target_entry.and_then(|e| self.find_join_rel(Relids::one(e))).map(|r| self.rels[r].rows)
            } else {
                None
            };
            if let Some(r) = rel_rows.filter(|r| *r > 0.0) {
                values.rows = if values.tuples > 0.0 { r.min(values.tuples) } else { r };
            }
            if joint {
                continue;
            }
            let known = (*clause, *reversed, virtualbuckets.to_bits(), values.rows.to_bits(), self.p.view.as_ref().map(|_| inner.parent));
            let share = match self.bucketsize.get(&known) {
                Some(share) => *share,
                None => {
                    let share = join_size::share_of_bucket(&values, virtualbuckets);
                    self.bucketsize.insert(known, share);
                    share
                }
            };
            bucketsize = bucketsize.min(share);
            mcvfreq = mcvfreq.min(join_size::most_common(&values));
        }
        Ok((bucketsize, mcvfreq))
    }

    /// PG `final_cost_hashjoin`.
    pub(crate) fn final_cost_hashjoin(&mut self, st: &PlannerState, path: &mut Path, workspace: &JoinCostWorkspace, extra: &JoinPathExtraData) -> Result<()> {
        self.rows_of_participant(st, path);
        path.disabled_nodes = workspace.disabled_nodes;
        let (target_cost, rows) = (self.rels[path.parent].target_cost, path.rows);
        let PathNode::HashJoin(hash) = &path.node else { return Ok(()) };
        let (outer_path, inner_path) = (Rc::clone(&hash.join.outer), Rc::clone(&hash.join.inner));
        let (outer_path_rows, inner_path_rows) = (outer_path.rows, inner_path.rows);
        let (mut startup_cost, mut run_cost) = (workspace.startup_cost, workspace.run_cost);
        let virtualbuckets = workspace.numbuckets * workspace.numbatches;
        let (innerbucketsize, innermcvfreq) = self.hash_bucket_stats(st, &hash.hashclauses, &outer_path, &inner_path, virtualbuckets)?;
        if relation_byte_size(clamp_rows(inner_path_rows * innermcvfreq), inner_path.width) > st.ctx.options.hash_mem {
            startup_cost += DISABLE_COST;
        }
        let hash_qual_cost = self.cost_qual_eval(st, &hash.hashclauses);
        let qp_qual_cost = self.cost_qual_eval(st, &hash.join.joinrestrictinfo) - hash_qual_cost;
        let half = matches!(hash.join.jointype, JoinType::Semi | JoinType::Anti) || extra.inner_unique;
        let hashjointuples = match extra.semifactors.filter(|_| half) {
            Some(SemiAntiJoinFactors { outer_match_frac, match_count }) => {
                let outer_matched_rows = rint(outer_path_rows * outer_match_frac);
                let inner_scan_frac = 2.0 / (match_count + 1.0);
                run_cost += hash_qual_cost * outer_matched_rows * clamp_rows(inner_path_rows * innerbucketsize * inner_scan_frac) * 0.5;
                run_cost += hash_qual_cost * (outer_path_rows - outer_matched_rows) * clamp_rows(inner_path_rows / virtualbuckets) * 0.05;
                if hash.join.jointype == JoinType::Anti { outer_path_rows - outer_matched_rows } else { outer_matched_rows }
            }
            None => {
                run_cost += hash_qual_cost * outer_path_rows * clamp_rows(inner_path_rows * innerbucketsize) * 0.5;
                self.approx_tuple_count(st, outer_path_rows, inner_path_rows, &hash.hashclauses)?
            }
        };
        run_cost += (CPU_TUPLE_COST + qp_qual_cost) * hashjointuples;
        run_cost += target_cost * rows;
        path.cost = Cost { startup: startup_cost, total: startup_cost + run_cost };
        Ok(())
    }

    /// PG `compute_semi_anti_join_factors`.
    pub(crate) fn compute_semi_anti_join_factors(&self, st: &PlannerState, joinrel: RelId, innerrel: RelId, jointype: JoinType, sjinfo: &Special, restrictlist: &[usize]) -> Result<SemiAntiJoinFactors> {
        let relids = self.rels[joinrel].relids;
        let innerrows = self.rels[innerrel].rows;
        let joinquals: Vec<usize> = restrictlist.iter().copied().filter(|c| !jointype.is_outer_join() || !self.p.clauses[*c].filters_in(relids)).collect();
        // For an inner join, the share of the pairs stands for that of the rows with a partner.
        let half = matches!(sjinfo.kind, Kind::Semi | Kind::Anti);
        let jselec = self.p.share(st, &joinquals, half.then_some(Partners { right: sjinfo.right, right_rows: innerrows }))?;
        let nselec = self.p.share(st, &joinquals, None)?;
        let avgmatch = if jselec > 0.0 { (nselec * innerrows / jselec).max(1.0) } else { 1.0 };
        Ok(SemiAntiJoinFactors { outer_match_frac: jselec, match_count: avgmatch })
    }

    /// PG `set_joinrel_size_estimates`.
    pub(crate) fn set_joinrel_size_estimates(&self, st: &PlannerState, relids: Relids, (outer, inner): (RelId, RelId), sjinfo: &Special, restrictlist: &[usize]) -> Result<f64> {
        self.p.join_rows(st, sjinfo, relids, restrictlist, (self.rels[outer].rows, self.rels[inner].rows))
    }
}

/// PG `cost_gather_merge`, with the disabled nodes.
pub(crate) fn gather_merge_cost(st: &PlannerState, num_workers: u32, rows: f64, input_disabled_nodes: u32, input: Cost) -> (u32, Cost) {
    let p = &st.ctx.options.parallel;
    let n = f64::from(num_workers) + 1.0;
    let log_n = n.log2();
    let comparison_cost = 2.0 * CPU_OPERATOR_COST;
    let startup_cost = comparison_cost * n * log_n + p.setup_cost;
    let mut run_cost = rows * comparison_cost * log_n;
    run_cost += CPU_OPERATOR_COST * rows;
    run_cost += p.tuple_cost * rows * 1.05;
    let cost = Cost { startup: startup_cost + input.startup, total: startup_cost + run_cost + input.total };
    (input_disabled_nodes + u32::from(!p.gathermerge), cost)
}

/// If `node` (peeling off wrapper projections/sorts/filters/ctes) is capped by a `Limit`,
/// return the estimated row count immediately below the outermost `Limit` (matching PG
/// `examine_variable` using the inner relation's `rows` for `estimate_hash_bucket_stats`).
fn rows_below_limit(node: &crate::plan::PlanNode) -> Option<f64> {
    use crate::plan::NodeKind;
    let mut cur = node;
    loop {
        match &cur.kind {
            NodeKind::Limit(l) => return Some(l.input.est.rows),
            NodeKind::Project(p) => cur = &p.input,
            NodeKind::BindCtes(b) => cur = &b.input,
            NodeKind::Filter(f) => cur = &f.input,
            NodeKind::Sort(s) => cur = &s.input,
            NodeKind::Gather(g) => cur = &g.input,
            _ => return None,
        }
    }
}

/// Whether `path` produces a `SubqueryScan` plan node. PG `ExecSupportsMarkRestore` always
/// returns `false` for `T_SubqueryScan` even when the scan is later elided as trivial.
fn is_subquery_scan(path: &Path) -> bool {
    let PathNode::Planned(node) = &path.node else { return false };
    let mut cur = node.as_ref();
    loop {
        match &cur.kind {
            crate::plan::NodeKind::Project(p) if p.scan.is_some() => return true,
            crate::plan::NodeKind::Project(p) => cur = &p.input,
            _ => return false,
        }
    }
}

/// PG `has_indexed_join_quals`: the inner side finds the partners of an outer row by an index and all conditions.
fn has_indexed_join_quals(inner: &Path) -> bool {
    matches!(&inner.node, PathNode::Scan(s) if s.searches && !inner.required_outer.is_empty())
}

/// PG `compute_parallel_worker`.
pub(crate) fn compute_parallel_worker(st: &PlannerState, rel: &RelOptInfo, heap_pages: Option<f64>, index_pages: Option<f64>, max_workers: u32) -> u32 {
    let p = &st.ctx.options.parallel;
    if let Some(workers) = rel.rel_parallel_workers {
        return workers.min(max_workers);
    }
    // A member of an append relation is worth a worker however small it is.
    if rel.reloptkind == super::pathnodes::RelOptKind::BaseRel
        && (heap_pages.is_some_and(|pages| pages < p.min_table_scan_pages) || index_pages.is_some_and(|pages| pages < p.min_index_scan_pages))
    {
        return 0;
    }
    let by_size = |pages: f64, least: f64| {
        let (mut workers, mut threshold) = (1u32, least.max(1.0));
        while pages >= threshold * 3.0 {
            workers += 1;
            threshold *= 3.0;
            if threshold > 2_147_483_647.0 / 3.0 {
                break;
            }
        }
        workers
    };
    let mut parallel_workers = heap_pages.map_or(0, |pages| by_size(pages, p.min_table_scan_pages));
    if let Some(pages) = index_pages {
        let index_parallel_workers = by_size(pages, p.min_index_scan_pages);
        parallel_workers = if parallel_workers > 0 { parallel_workers.min(index_parallel_workers) } else { index_parallel_workers };
    }
    parallel_workers.min(max_workers)
}

/// Output of `cost_agg`, `cost_windowagg`, and `cost_group`.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct UpperCost {
    pub cost: Cost,
    pub rows: f64,
    pub disabled_nodes: u32,
}

/// PG `cost_qual_eval` for a list of expressions.
pub(crate) fn cost_qual_eval_exprs(st: &PlannerState, quals: &[BoundExpr]) -> QualCost {
    let per_tuple = quals
        .iter()
        .map(|q| crate::qual_order::per_row(st.ctx.env, &st.subplans, q) * CPU_OPERATOR_COST)
        .sum();
    QualCost { startup: 0.0, per_tuple }
}

/// PG `cost_agg` (src/backend/optimizer/path/costsize.c).
///
/// Determines the cost of performing an Agg plan node, including the cost of its input.
/// When `mixed` is true, behaves as `AGG_MIXED` (grouped sets mixing sorted and hashed).
#[allow(clippy::too_many_arguments)]
pub(crate) fn cost_agg(
    st: &PlannerState,
    aggstrategy: AggStrategy,
    mixed: bool,
    aggcosts: Option<&AggClauseCosts>,
    num_group_cols: usize,
    num_groups: f64,
    num_trans: usize,
    quals: &[BoundExpr],
    mut disabled_nodes: u32,
    input_cost: Cost,
    input_tuples: f64,
    input_width: f64,
) -> Result<UpperCost> {
    let dummy = AggClauseCosts::default();
    let aggcosts = aggcosts.unwrap_or(&dummy);
    let enable_hashagg = st.ctx.options.enable_hashagg;
    let num_group_cols_f = num_group_cols as f64;
    let (mut startup_cost, mut total_cost, mut output_tuples);
    if aggstrategy == AggStrategy::Plain && !mixed {
        startup_cost = input_cost.total;
        startup_cost += aggcosts.trans_cost.startup;
        startup_cost += aggcosts.trans_cost.per_tuple * input_tuples;
        startup_cost += aggcosts.final_cost.startup;
        startup_cost += aggcosts.final_cost.per_tuple;
        total_cost = startup_cost + CPU_TUPLE_COST;
        output_tuples = 1.0;
    } else if aggstrategy == AggStrategy::Sorted || mixed {
        startup_cost = input_cost.startup;
        total_cost = input_cost.total;
        if mixed && !enable_hashagg {
            disabled_nodes += 1;
        }
        // Keep the same intermediate order as the hashed case to avoid roundoff drift.
        total_cost += aggcosts.trans_cost.startup;
        total_cost += aggcosts.trans_cost.per_tuple * input_tuples;
        total_cost += (CPU_OPERATOR_COST * num_group_cols_f) * input_tuples;
        total_cost += aggcosts.final_cost.startup;
        total_cost += aggcosts.final_cost.per_tuple * num_groups;
        total_cost += CPU_TUPLE_COST * num_groups;
        output_tuples = num_groups;
    } else {
        // AGG_HASHED
        startup_cost = input_cost.total;
        if !enable_hashagg {
            disabled_nodes += 1;
        }
        startup_cost += aggcosts.trans_cost.startup;
        startup_cost += aggcosts.trans_cost.per_tuple * input_tuples;
        startup_cost += (CPU_OPERATOR_COST * num_group_cols_f) * input_tuples;
        startup_cost += aggcosts.final_cost.startup;
        total_cost = startup_cost;
        total_cost += aggcosts.final_cost.per_tuple * num_groups;
        total_cost += CPU_TUPLE_COST * num_groups;
        output_tuples = num_groups;
    }

    // Spill costs for hashed/mixed aggregation (`hash_agg_entry_size` / `hash_agg_set_limits`).
    if aggstrategy == AggStrategy::Hashed || mixed {
        let memory = st.ctx.options.hash_mem;
        let hashentrysize = 16.0 + maxalign(16.0 + input_width) + 8.0 * num_trans as f64 + aggcosts.transition_space;
        if memory > 0.0 && num_groups * hashentrysize > memory {
            let max_partitions = ((memory * 0.25) / BLCKSZ - 1.0).clamp(4.0, 1024.0);
            let raw_parts = (1.0 + 1.5 * num_groups * hashentrysize / memory).min(max_partitions);
            let num_partitions = 2f64.powf(raw_parts.floor().max(1.0).log2().ceil()).max(2.0);
            let buffers = (num_partitions + 1.0) * BLCKSZ;
            let mem_limit = if memory > 4.0 * buffers { memory - buffers } else { memory * 0.75 }.max(1.0);
            let ngroups_limit = (mem_limit / hashentrysize.max(1.0)).max(1.0);
            let nbatches = ((num_groups * hashentrysize) / mem_limit).max(num_groups / ngroups_limit).ceil().max(1.0);
            let depth = (nbatches.ln() / num_partitions.ln()).ceil().max(0.0);
            let pages = relation_byte_size(input_tuples, input_width) / BLCKSZ;
            let pages_written = pages * depth * 2.0;
            let pages_read = pages * depth * 2.0;
            startup_cost += pages_written * RANDOM_PAGE_COST;
            total_cost += pages_written * RANDOM_PAGE_COST;
            total_cost += pages_read * SEQ_PAGE_COST;
            let spill_cost = depth * input_tuples * 2.0 * CPU_TUPLE_COST;
            startup_cost += spill_cost;
            total_cost += spill_cost;
        }
    }

    if !quals.is_empty() {
        let qual_cost = cost_qual_eval_exprs(st, quals);
        startup_cost += qual_cost.startup;
        total_cost += qual_cost.startup + output_tuples * qual_cost.per_tuple;
        let mut sel = 1.0;
        for q in quals {
            sel *= crate::cost::selectivity(q)?;
        }
        output_tuples = clamp_rows(output_tuples * sel);
    }

    Ok(UpperCost { cost: Cost { startup: startup_cost, total: total_cost }, rows: output_tuples, disabled_nodes })
}

/// PG `get_windowclause_startup_tuples` (src/backend/optimizer/path/costsize.c).
#[allow(clippy::too_many_arguments)]
pub(crate) fn get_windowclause_startup_tuples(
    st: &PlannerState,
    lp: &crate::logical::LogicalPlan,
    partition_by: &[BoundExpr],
    order_by: &[SortKeySpec],
    units: FrameUnits,
    end: &FrameBound,
    input_tuples: f64,
) -> Result<f64> {
    let partition_tuples = if !partition_by.is_empty() {
        let (num_partitions, _) = join_size::groups(st, lp, partition_by, input_tuples)?;
        input_tuples / num_partitions.max(1.0)
    } else {
        input_tuples
    };
    let peer_tuples = if !order_by.is_empty() {
        let order_exprs: Vec<BoundExpr> = order_by.iter().map(|k| k.expr.clone()).collect();
        let (num_groups, _) = join_size::groups(st, lp, &order_exprs, partition_tuples)?;
        partition_tuples / num_groups.max(1.0)
    } else {
        1.0
    };
    let mut return_tuples = match end {
        FrameBound::UnboundedFollowing => partition_tuples,
        FrameBound::CurrentRow => match units {
            FrameUnits::Rows => 1.0,
            FrameUnits::Range | FrameUnits::Groups => {
                if order_by.is_empty() { partition_tuples } else { peer_tuples }
            }
        },
        FrameBound::Preceding(_) => 1.0,
        FrameBound::Following(offset_expr) => {
            let end_offset_value = match offset_expr.as_const() {
                Some(Datum::Null) => 1.0,
                Some(Datum::Int2(n)) => f64::from(*n),
                Some(Datum::Int4(n)) => f64::from(*n),
                Some(Datum::Int8(n)) => *n as f64,
                _ => partition_tuples / peer_tuples.max(1.0) * DEFAULT_INEQ_SEL,
            };
            match units {
                FrameUnits::Rows => end_offset_value + 1.0,
                FrameUnits::Range | FrameUnits::Groups => peer_tuples * (end_offset_value + 1.0),
            }
        }
        FrameBound::UnboundedPreceding => 1.0,
    };
    if !partition_by.is_empty() || !order_by.is_empty() {
        return_tuples = (return_tuples + 1.0).min(partition_tuples);
    } else {
        return_tuples = return_tuples.min(partition_tuples);
    }
    Ok(clamp_rows(return_tuples))
}

/// PG `cost_windowagg` (src/backend/optimizer/path/costsize.c).
#[allow(clippy::too_many_arguments)]
pub(crate) fn cost_windowagg(
    st: &PlannerState,
    lp: &crate::logical::LogicalPlan,
    window_funcs: &[BoundExpr],
    partition_by: &[BoundExpr],
    order_by: &[SortKeySpec],
    units: FrameUnits,
    end: &FrameBound,
    input_disabled_nodes: u32,
    input_cost: Cost,
    input_tuples: f64,
) -> Result<UpperCost> {
    let mut startup_cost = input_cost.startup;
    let mut total_cost = input_cost.total;
    for f in window_funcs {
        let mut wfunccost = CPU_OPERATOR_COST;
        if let pgarbor_sql::ir::ExprKind::WindowFunc(wf) = &f.kind {
            let args = cost_qual_eval_exprs(st, &wf.args);
            startup_cost += args.startup;
            wfunccost += args.per_tuple;
            if let Some(filter) = &wf.filter {
                let fc = cost_qual_eval_exprs(st, std::slice::from_ref(filter.as_ref()));
                startup_cost += fc.startup;
                wfunccost += fc.per_tuple;
            }
        }
        total_cost += wfunccost * input_tuples;
    }
    let num_part_cols = partition_by.len() as f64;
    let num_order_cols = order_by.len() as f64;
    total_cost += CPU_OPERATOR_COST * (num_part_cols + num_order_cols) * input_tuples;
    total_cost += CPU_TUPLE_COST * input_tuples;
    let startup_tuples = get_windowclause_startup_tuples(st, lp, partition_by, order_by, units, end, input_tuples)?;
    if startup_tuples > 1.0 && input_tuples > 0.0 {
        startup_cost += (total_cost - startup_cost) / input_tuples * (startup_tuples - 1.0);
    }
    Ok(UpperCost { cost: Cost { startup: startup_cost, total: total_cost }, rows: input_tuples, disabled_nodes: input_disabled_nodes })
}

/// PG `cost_group` (src/backend/optimizer/path/costsize.c).
pub(crate) fn cost_group(
    st: &PlannerState,
    num_group_cols: usize,
    num_groups: f64,
    quals: &[BoundExpr],
    input_disabled_nodes: u32,
    input_cost: Cost,
    input_tuples: f64,
) -> Result<UpperCost> {
    let mut output_tuples = num_groups;
    let mut startup_cost = input_cost.startup;
    let mut total_cost = input_cost.total + CPU_OPERATOR_COST * input_tuples * num_group_cols as f64;
    if !quals.is_empty() {
        let qual_cost = cost_qual_eval_exprs(st, quals);
        startup_cost += qual_cost.startup;
        total_cost += qual_cost.startup + output_tuples * qual_cost.per_tuple;
        let mut sel = 1.0;
        for q in quals {
            sel *= crate::cost::selectivity(q)?;
        }
        output_tuples = clamp_rows(output_tuples * sel);
    }
    Ok(UpperCost { cost: Cost { startup: startup_cost, total: total_cost }, rows: output_tuples, disabled_nodes: input_disabled_nodes })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nonpartial_paths_go_to_the_worker_with_the_least_work() {
        assert_eq!(append_nonpartial_cost(&[10.0, 7.0, 5.0, 3.0], 2), 13.0);
        assert_eq!(append_nonpartial_cost(&[10.0], 4), 10.0);
        assert_eq!(append_nonpartial_cost(&[], 4), 0.0);
    }

    #[test]
    fn a_small_hash_table_has_one_batch() {
        let size = exec_choose_hash_table_size(1000.0, 8.0, false, 0, 8_388_608.0);
        assert_eq!((size.numbuckets, size.numbatches), (1024.0, 1.0));
        let size = exec_choose_hash_table_size(1_000_000.0, 100.0, false, 0, 8_388_608.0);
        assert!(size.numbatches > 1.0);
    }

    #[test]
    fn cost_agg_matches_sorted_vs_hashed_startup_and_total() -> Result<()> {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let ctx = crate::context::PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: crate::context::PlanOptions::default(),
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let st = PlannerState::new(&ctx);
        let input = Cost { startup: 1.0, total: 10.0 };
        let agg = AggClauseCosts { trans_cost: QualCost { startup: 0.0, per_tuple: CPU_OPERATOR_COST }, ..Default::default() };
        let sorted = cost_agg(&st, AggStrategy::Sorted, false, Some(&agg), 2, 10.0, 1, &[], 0, input, 100.0, 8.0)?;
        let hashed = cost_agg(&st, AggStrategy::Hashed, false, Some(&agg), 2, 10.0, 1, &[], 0, input, 100.0, 8.0)?;
        assert!((sorted.cost.total - hashed.cost.total).abs() < 1e-12);
        assert!(sorted.cost.startup < hashed.cost.startup);
        assert_eq!(sorted.rows, 10.0);
        let plain = cost_agg(&st, AggStrategy::Plain, false, Some(&agg), 0, 1.0, 1, &[], 0, input, 100.0, 8.0)?;
        assert_eq!(plain.rows, 1.0);
        assert_eq!(plain.cost.total, plain.cost.startup + CPU_TUPLE_COST);
        Ok(())
    }

    #[test]
    fn estimate_num_groups_unwraps_computed_constant_phv() -> Result<()> {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let ctx = crate::context::PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: crate::context::PlanOptions::default(),
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let mut st = PlannerState::new(&ctx);
        st.computed.insert(
            (0, 2),
            Rc::new(crate::placeholder::Computed {
                exprs: vec![(1, BoundExpr::constant(Datum::Int4(1), pgarbor_types::TypeId::INT4))],
                members: vec![1],
            }),
        );
        let lp = Rc::new(crate::logical::LogicalPlan {
            node: crate::logical::LogicalNode::Scan(Box::new(crate::logical::LogicalScan {
                rt_index: 1,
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
            entries: Vec::new(),
            nulls: super::super::relids::NullSets::new(),
            base: Relids::one(1),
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
        let mut visible = super::super::initsplan::Visible::default();
        visible.insert(1, Relids::EMPTY);
        p.meet_computed(&st, &lp, &super::super::initsplan::Visible::default(), &mut visible);
        p.settle_computed(&visible)?;
        let root = PlannerInfo::new(p, lp, &crate::paths::Goal::default());
        let phv_col = BoundExpr::column(0, 2, 1, pgarbor_types::TypeId::INT4);
        let (groups, guess) = root.estimate_num_groups(&st, &[phv_col], 2550.0)?;
        assert_eq!((groups, guess), (1.0, false));
        Ok(())
    }

    #[test]
    fn ranges_disjoint_without_column_stats_is_false() {
        let empty = join_size::Values { column: None, tuples: 10.0, rows: 10.0, unique: false };
        assert!(!PlannerInfo::ranges_disjoint(&empty, &empty));
    }

    #[test]
    fn hash_bucket_stats_uses_simple_rel_filtered_rows() -> Result<()> {
        use pgarbor_catalog::ddl::spec::{ColumnSpec, CreateTableExtra, CreateTableSpec, PartitionKeyItemSpec, PartitionKeySpec, PartitionOfSpec};
        use pgarbor_catalog::model::stats::{ColumnStats, RelationStats};
        use pgarbor_catalog::model::{Persistence, RelKind};
        use pgarbor_catalog::partition::{BoundPositions, PartitionBound};
        use pgarbor_catalog::testing;
        use pgarbor_sql::ir::{OpExpr, OpRef};
        use pgarbor_types::catalog_data::Volatility;

        let (mut kv, env) = testing::bootstrapped()?;
        let (_, env) = testing::run(&mut kv, &env, |t| {
            t.create_table(&CreateTableSpec {
                namespace: 2200,
                name: "p_parent".into(),
                owner: 10,
                kind: RelKind::PartitionedTable,
                persistence: Persistence::Permanent,
                columns: vec![ColumnSpec::new("b", pgarbor_types::TypeId::INT4)],
                constraints: Vec::new(),
                options: Vec::new(),
                if_not_exists: false,
                inherits: Vec::new(),
                extra: CreateTableExtra {
                    partition_key: Some(PartitionKeySpec { strategy: b'l', items: vec![PartitionKeyItemSpec::column("b".into())] }),
                    ..CreateTableExtra::default()
                },
            })
            .map(|_| ())
        })?;
        let parent_oid = env.snapshot().user_relations().find(|r| r.name == "p_parent").expect("parent").oid;
        let (_, env) = testing::run(&mut kv, &env, |t| {
            t.create_table(&CreateTableSpec {
                namespace: 2200,
                name: "p_child".into(),
                owner: 10,
                kind: RelKind::Table,
                persistence: Persistence::Permanent,
                columns: vec![ColumnSpec::new("b", pgarbor_types::TypeId::INT4)],
                constraints: Vec::new(),
                options: Vec::new(),
                if_not_exists: false,
                inherits: Vec::new(),
                extra: CreateTableExtra {
                    partition_of: Some(PartitionOfSpec {
                        parent: parent_oid,
                        bound: PartitionBound::List(vec![Some("1".into())]),
                        positions: BoundPositions::default(),
                    }),
                    ..CreateTableExtra::default()
                },
            })
            .map(|_| ())
        })?;
        let child_oid = env.snapshot().user_relations().find(|r| r.name == "p_child").expect("child").oid;
        let (_, env) = testing::run(&mut kv, &env, |t| {
            t.update_stats(parent_oid, |s| {
                s.tuples = 0.0;
                s.put_column(ColumnStats { attnum: 1, inherited: true, null_frac: 0.0, width: 4, distinct: -1.0, slots: Vec::new() });
            })?;
            t.update_stats(child_oid, |s: &mut RelationStats| {
                s.pages = 1;
                s.tuples = 180.0;
                s.put_column(ColumnStats { attnum: 1, inherited: false, null_frac: 0.0, width: 4, distinct: -1.0, slots: Vec::new() });
            })
        })?;

        let ctx = crate::context::PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: crate::context::PlanOptions::default(),
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let mut st = PlannerState::new(&ctx);
        st.note_inherit_scan(0, 1);

        let table = crate::plan::TableRef {
            oid: parent_oid,
            schema: "public".into(),
            name: "p_parent".into(),
            alias: "t1".into(),
            ncols: 1,
            col_types: vec![pgarbor_types::TypeId::INT4],
            check_as: None,
            select_cols: Vec::new(),
            select_acl: None,
        };
        let eq = OpRef { op: 96, proc: 65, name: "=".into(), volatility: Volatility::Immutable, strict: true, collation: 0 };
        let b1 = BoundExpr::column(0, 1, 1, pgarbor_types::TypeId::INT4);
        let b2 = BoundExpr::column(0, 2, 1, pgarbor_types::TypeId::INT4);
        let scan1 = crate::logical::LogicalScan {
            rt_index: 1,
            source: crate::logical::ScanSource::Table { table, is_virtual: false },
            quals: vec![BoundExpr::new(
                ExprKind::Op(Box::new(OpExpr { op: OpRef { op: 525, proc: 150, name: ">=".into(), volatility: Volatility::Immutable, strict: true, collation: 0 }, args: vec![b1.clone(), BoundExpr::constant(Datum::Int4(125), pgarbor_types::TypeId::INT4)] })),
                pgarbor_types::TypeId::BOOL,
            )],
            policies: Vec::new(),
            with_rowid: false,
            system: Vec::new(),
            reads: None,
        };
        let lp = Rc::new(crate::logical::LogicalPlan {
            node: crate::logical::LogicalNode::Scan(Box::new(scan1)),
            vars: Vec::new(),
            out: Vec::new(),
            rels: vec![1, 2],
            level: 0,
        });
        let clause = super::super::initsplan::Clause {
            expr: BoundExpr::new(ExprKind::Op(Box::new(OpExpr { op: eq, args: vec![b1, b2] })), pgarbor_types::TypeId::BOOL),
            required: Relids::one(1).with(2),
            relids: Relids::one(1).with(2),
            left: Relids::one(1),
            right: Relids::one(2),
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
        let entry1 = super::super::initsplan::Entry {
            plan: (*lp).clone(),
            quals: Vec::new(),
            joins: vec![0],
            nulled_by: Relids::EMPTY,
            reads: Vec::new(),
            reads_directly: Relids::EMPTY,
            reads_all: Relids::EMPTY,
            read_by: Relids::EMPTY,
            rows: 60.0,
            node: None,
            others: Vec::new(),
            partial: Vec::new(),
            inherits: true,
        };
        let p = super::super::initsplan::Problem {
            level: 0,
            entries: vec![None, Some(entry1)],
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
        let inner_rel = root.add_rel(RelOptInfo::new(super::super::pathnodes::RelOptKind::BaseRel, Relids::one(1), 60.0, 4.0));
        let outer_rel = root.add_rel(RelOptInfo::new(super::super::pathnodes::RelOptKind::BaseRel, Relids::one(2), 180.0, 4.0));
        let inner_path = Path { rows: 60.0, ..root.blank_path(inner_rel, PathNode::Dummy) };
        let outer_path = Path { rows: 180.0, ..root.blank_path(outer_rel, PathNode::Dummy) };
        let (bucketsize, _) = root.hash_bucket_stats(&st, &[0], &outer_path, &inner_path, 1024.0)?;
        assert!((bucketsize - 1.0 / 60.0).abs() < 1e-6, "expected 1/60, got {bucketsize}");
        Ok(())
    }

    #[test]
    fn rows_below_limit_unwraps_project_gather_and_sort() {
        use crate::plan::{Estimate, GatherNode, LimitNode, NodeKind, PlanNode, ProjectNode};
        let mut scan = PlanNode::new(crate::plan::NodeKind::Append(Default::default()), Vec::new());
        scan.est = Estimate { startup_cost: 0.0, total_cost: 376.25, rows: 10000.0, width: 4 };
        let mut gather = PlanNode::new(
            NodeKind::Gather(Box::new(GatherNode {
                input: scan,
                workers: 4,
                single_copy: false,
                merge: Vec::new(),
                hidden: false,
                serial: Vec::new(),
                append_aware: false,
            })),
            Vec::new(),
        );
        gather.est = Estimate { startup_cost: 0.0, total_cost: 376.25, rows: 9999.0, width: 4 };
        let mut limit = PlanNode::new(
            NodeKind::Limit(Box::new(LimitNode {
                input: gather,
                count: Some(BoundExpr::constant(Datum::Int8(3), pgarbor_types::TypeId::INT8)),
                offset: None,
                with_ties: false,
                ties_keys: Vec::new(),
            })),
            Vec::new(),
        );
        limit.est = Estimate { startup_cost: 0.0, total_cost: 0.11, rows: 3.0, width: 4 };
        let proj = PlanNode::new(NodeKind::Project(Box::new(ProjectNode::new(limit, Vec::new()))), Vec::new());
        assert_eq!(rows_below_limit(&proj), Some(9999.0));
    }

    #[test]
    fn is_subquery_scan_detects_planned_subquery_boundary() {
        use crate::plan::{AppendNode, NodeKind, PlanNode, ProjectNode, SubqueryScan};
        let leaf = PlanNode::new(NodeKind::Append(AppendNode::default()), Vec::new());
        let mut sub_proj = ProjectNode::new(leaf.clone(), Vec::new());
        sub_proj.scan = Some(Box::new(SubqueryScan { level: 0, rt_index: 1, width: 1, merged: false, whole: true, copied: false }));
        let sub_node = PlanNode::new(NodeKind::Project(Box::new(sub_proj)), Vec::new());
        let outer = PlanNode::new(NodeKind::Project(Box::new(ProjectNode::new(sub_node, Vec::new()))), Vec::new());
        let plain_path = Path {
            parent: 0,
            node: PathNode::Planned(Box::new(leaf)),
            relids: Relids::EMPTY,
            required_outer: Relids::EMPTY,
            ppi_clauses: Vec::new(),
            pathkeys: Vec::new(),
            rows: 1.0,
            width: 4.0,
            cost: Cost::default(),
            rescan: Cost::default(),
            disabled_nodes: 0,
            parallel_aware: false,
            parallel_safe: false,
            parallel_workers: 0,
        };
        let sub_path = Path { node: PathNode::Planned(Box::new(outer)), ..plain_path.clone() };
        assert!(!is_subquery_scan(&plain_path));
        assert!(is_subquery_scan(&sub_path));
    }
}
