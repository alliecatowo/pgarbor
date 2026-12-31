//! Hash join costing, join relation size estimates, parallel worker sizing, and upper-node cost functions.

use std::rc::Rc;

use pgarbor_common::Result;
use pgarbor_sql::ir::{BoundExpr, ExprKind, FrameBound, FrameUnits};
use pgarbor_types::Datum;

use super::super::clausesel::Partners;
use super::super::initsplan::{Kind, Special};
use super::super::pathnodes::{JoinCostWorkspace, JoinPathExtraData, JoinType, Path, PathNode, PlannerInfo, RelId, RelOptInfo, SemiAntiJoinFactors, UniqueMethod};
use super::super::relids::Relids;
use super::{exec_choose_hash_table_size, get_parallel_divisor, maxalign, page_size, relation_byte_size, rint, AggClauseCosts, QualCost, BLCKSZ, DEFAULT_INEQ_SEL, DISABLE_COST};
use crate::context::PlannerState;
use crate::cost::{cpu_operator_cost, cpu_tuple_cost, random_page_cost, seq_page_cost};
use crate::join_size;
use crate::plan::{AggStrategy, SortKeySpec};
use crate::relstats::clamp_rows;
use crate::scan_cost::Cost;

impl PlannerInfo {
    /// PG `initial_cost_hashjoin`.
    pub(crate) fn initial_cost_hashjoin(&self, st: &PlannerState, hashclauses: &[usize], outer_path: &Path, inner_path: &Path, parallel_hash: bool) -> JoinCostWorkspace {
        let (outer_path_rows, inner_path_rows) = (outer_path.rows, inner_path.rows);
        let num_hashclauses = hashclauses.len() as f64;
        let disabled_nodes = u32::from(!st.ctx.options.enable_hashjoin) + inner_path.disabled_nodes + outer_path.disabled_nodes;
        let mut startup_cost = outer_path.cost.startup;
        let mut run_cost = outer_path.cost.total - outer_path.cost.startup;
        startup_cost += inner_path.cost.total;
        startup_cost += (cpu_operator_cost() * num_hashclauses + cpu_tuple_cost()) * inner_path_rows;
        run_cost += cpu_operator_cost() * num_hashclauses * outer_path_rows;
        let mut inner_rows_total = inner_path_rows;
        if parallel_hash {
            inner_rows_total *= get_parallel_divisor(st, inner_path.parallel_workers);
        }
        let size = exec_choose_hash_table_size(inner_rows_total, inner_path.width, parallel_hash, outer_path.parallel_workers, st.ctx.options.hash_mem);
        if size.numbatches > 1.0 {
            let outerpages = page_size(outer_path_rows, outer_path.width);
            let innerpages = page_size(inner_path_rows, inner_path.width);
            startup_cost += seq_page_cost() * innerpages;
            run_cost += seq_page_cost() * (innerpages + 2.0 * outerpages);
        }
        JoinCostWorkspace {
            disabled_nodes,
            startup_cost,
            total_cost: startup_cost + run_cost,
            run_cost,
            numbuckets: size.numbuckets,
            numbatches: size.numbatches,
            ..JoinCostWorkspace::default()
        }
    }

    /// PG `estimate_hash_bucket_stats` for all hash keys: the share of the inner rows in the bucket of an outer row, and that
    /// of the most common value.
    pub(super) fn hash_bucket_stats(&mut self, st: &PlannerState, hashclauses: &[usize], outer: &Path, inner: &Path, virtualbuckets: f64) -> Result<(f64, f64)> {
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
            let of_entry = |rt| self.p.scan_of(super::super::relids::NullSets::entry(rt));
            join_size::joint_bucket(st, self.p.level, &named, of_entry)?
        };
        let mut mcvfreq = 1.0f64;
        for (((key, reversed), joint), clause) in keys.iter().zip(joint).zip(hashclauses) {
            let mut values = self.p.values(st, key, inner.rows)?;
            // For partitioned parents (or filtered member appends), `values_of_scan` calls
            // `estimate_scan_rows` which falls back to `DEFAULT_TABLE_ROWS * heuristic_sel`
            // because the parent itself has no relpages/reltuples row. Use the rel's actual
            // filtered row estimate (PG `estimate_hash_bucket_stats` uses `baserel->rows`).
            // For a subquery with `LIMIT` (e.g. `select_parallel:1152`), PG `set_subquery_size_estimates`
            // sets `rel->tuples` to the subquery's output row count (post-`LIMIT`), so
            // `rel->rows / rel->tuples` reflects only outer quals on the subquery.
            let target_entry = if self.rels[inner.parent].is_simple() {
                self.rels[inner.parent].relids.single()
            } else if self.p.view.is_none() {
                match &pgarbor_sql::predicate::strip_relabel(key).kind {
                    ExprKind::Column(c) if c.levels_up == 0 => Some(super::super::relids::NullSets::entry(c.rt_index)),
                    _ => None,
                }
            } else {
                None
            };
            if let Some(entry_id) = target_entry
                && let Some(entry) = self.p.entry(entry_id)
                && matches!(entry.scan().map(|s| &s.source), Some(crate::logical::ScanSource::Subquery(_)))
                && let Some(node) = &entry.node
                && node.est.rows > 0.0
            {
                values.tuples = node.est.rows;
            }
            let rel_rows = if self.rels[inner.parent].is_simple() {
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
        run_cost += (cpu_tuple_cost() + qp_qual_cost) * hashjointuples;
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
    let comparison_cost = 2.0 * cpu_operator_cost();
    let startup_cost = comparison_cost * n * log_n + p.setup_cost;
    let mut run_cost = rows * comparison_cost * log_n;
    run_cost += cpu_operator_cost() * rows;
    run_cost += p.tuple_cost * rows * 1.05;
    let cost = Cost { startup: startup_cost + input.startup, total: startup_cost + run_cost + input.total };
    (input_disabled_nodes + u32::from(!p.gathermerge), cost)
}

/// Whether `path` produces a `SubqueryScan` plan node. PG `ExecSupportsMarkRestore` always
/// returns `false` for `T_SubqueryScan` even when the scan is later elided as trivial.
pub(super) fn is_subquery_scan(path: &Path) -> bool {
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
pub(super) fn has_indexed_join_quals(inner: &Path) -> bool {
    matches!(&inner.node, PathNode::Scan(s) if s.searches && !inner.required_outer.is_empty())
}

/// PG `compute_parallel_worker`.
pub(crate) fn compute_parallel_worker(st: &PlannerState, rel: &RelOptInfo, heap_pages: Option<f64>, index_pages: Option<f64>, max_workers: u32) -> u32 {
    let p = &st.ctx.options.parallel;
    if let Some(workers) = rel.rel_parallel_workers {
        return workers.min(max_workers);
    }
    // A member of an append relation is worth a worker however small it is.
    if rel.reloptkind == super::super::pathnodes::RelOptKind::Base
        && (heap_pages.is_some_and(|pages| pages < p.min_table_scan_pages) || index_pages.is_some_and(|pages| pages < p.min_index_scan_pages))
    {
        return 0;
    }
    let by_size = |pages: f64, least: f64| {
        let (mut workers, mut threshold) = (1u32, least.max(1.0));
        loop {
            if pages.is_nan() || pages < threshold * 3.0 {
                break;
            }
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
        .map(|q| crate::qual_order::per_row(st.ctx.env, &st.subplans, q) * cpu_operator_cost())
        .sum();
    QualCost { startup: 0.0, per_tuple }
}

/// Parameters describing the aggregation node for [`cost_agg`].
pub(crate) struct AggCostParams<'a> {
    pub strategy: AggStrategy,
    pub mixed: bool,
    pub aggcosts: Option<&'a AggClauseCosts>,
    pub num_group_cols: usize,
    pub num_groups: f64,
    pub num_trans: usize,
    pub quals: &'a [BoundExpr],
}

/// Input stream cost metrics shared by [`cost_agg`] and `cost_serial_grouping`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct AggInputCost {
    pub disabled_nodes: u32,
    pub cost: Cost,
    pub tuples: f64,
    pub width: f64,
}

/// PG `cost_agg` (src/backend/optimizer/path/costsize.c).
///
/// Determines the cost of performing an Agg plan node, including the cost of its input.
/// When `params.mixed` is true, behaves as `AGG_MIXED` (grouped sets mixing sorted and hashed).
pub(crate) fn cost_agg(
    st: &PlannerState,
    params: &AggCostParams<'_>,
    input: AggInputCost,
) -> Result<UpperCost> {
    let AggCostParams {
        strategy: aggstrategy,
        mixed,
        aggcosts,
        num_group_cols,
        num_groups,
        num_trans,
        quals,
    } = *params;
    let AggInputCost {
        mut disabled_nodes,
        cost: input_cost,
        tuples: input_tuples,
        width: input_width,
    } = input;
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
        total_cost = startup_cost + cpu_tuple_cost();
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
        total_cost += (cpu_operator_cost() * num_group_cols_f) * input_tuples;
        total_cost += aggcosts.final_cost.startup;
        total_cost += aggcosts.final_cost.per_tuple * num_groups;
        total_cost += cpu_tuple_cost() * num_groups;
        output_tuples = num_groups;
    } else {
        // AGG_HASHED
        startup_cost = input_cost.total;
        if !enable_hashagg {
            disabled_nodes += 1;
        }
        startup_cost += aggcosts.trans_cost.startup;
        startup_cost += aggcosts.trans_cost.per_tuple * input_tuples;
        startup_cost += (cpu_operator_cost() * num_group_cols_f) * input_tuples;
        startup_cost += aggcosts.final_cost.startup;
        total_cost = startup_cost;
        total_cost += aggcosts.final_cost.per_tuple * num_groups;
        total_cost += cpu_tuple_cost() * num_groups;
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
            startup_cost += pages_written * random_page_cost();
            total_cost += pages_written * random_page_cost();
            total_cost += pages_read * seq_page_cost();
            let spill_cost = depth * input_tuples * 2.0 * cpu_tuple_cost();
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

/// Window clause specification for [`cost_windowagg`].
pub(crate) struct WindowCostSpec<'a> {
    pub lp: &'a crate::logical::LogicalPlan,
    pub funcs: &'a [BoundExpr],
    pub partition_by: &'a [BoundExpr],
    pub order_by: &'a [SortKeySpec],
    pub units: FrameUnits,
    pub end: &'a FrameBound,
}

/// PG `cost_windowagg` (src/backend/optimizer/path/costsize.c).
pub(crate) fn cost_windowagg(
    st: &PlannerState,
    spec: &WindowCostSpec<'_>,
    input_disabled_nodes: u32,
    input_cost: Cost,
    input_tuples: f64,
) -> Result<UpperCost> {
    let WindowCostSpec { lp, funcs: window_funcs, partition_by, order_by, units, end } = *spec;
    let mut startup_cost = input_cost.startup;
    let mut total_cost = input_cost.total;
    for f in window_funcs {
        let mut wfunccost = cpu_operator_cost();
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
    total_cost += cpu_operator_cost() * (num_part_cols + num_order_cols) * input_tuples;
    total_cost += cpu_tuple_cost() * input_tuples;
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
    let mut total_cost = input_cost.total + cpu_operator_cost() * input_tuples * num_group_cols as f64;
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
