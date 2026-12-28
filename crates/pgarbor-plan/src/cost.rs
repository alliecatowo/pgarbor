//! Cost model and cardinality estimates (PLN-12). Scans of base tables are estimated from the recorded
//! statistics ([`crate::relstats`]) and costed as PostgreSQL does ([`crate::scan_cost`]). Everything above
//! them is rule based and only steers join order, hash build side and strategy choices; those EXPLAIN
//! costs are NOT expected to equal PostgreSQL's (differential tests run with `COSTS OFF`).
//! PG references for the formulas: `optimizer/path/costsize.c` (`cost_seqscan`, `cost_index`,
//! `cost_sort`, `cost_agg`, `final_cost_hashjoin`, ...), `utils/adt/selfuncs.c` default selectivities
//! (`DEFAULT_EQ_SEL` 0.005, `DEFAULT_INEQ_SEL` 0.3333333333333333, `DEFAULT_RANGE_INEQ_SEL` 0.005,
//! `DEFAULT_MATCH_SEL` 0.005, `DEFAULT_NUM_DISTINCT` 200, `DEFAULT_UNK_SEL` 0.005).
//!
//! * [`table_rows`]: the recorded or assumed size; virtual catalog relations 100;
//!   `VALUES` the row count; function scans `1000` for SRFs (`BuiltinProc`/`prorows` if known), 1 for
//!   scalar functions; sub-queries their plan's estimate; CTE scans the CTE estimate.
//! * [`selectivity`]: `=` against a constant 0.005 (full-key match of a unique index: `1/rows`), `<>`
//!   0.995, `<`,`<=`,`>`,`>=` 1/3, a pair of opposing inequalities on one column 0.005, `LIKE`/`~~`/regex
//!   match operators 0.005, `IS NULL` 0.005, `IS NOT NULL` 0.995, `x = ANY(array of n)` `min(1, 0.005 n)`,
//!   `AND` multiplies, `OR` is `s1 + s2 - s1*s2`, `NOT` is `1 - s`, constant `true` 1 and `false`/NULL 0,
//!   anything else 0.005. Clamp to [0, 1].
//! * Costs (arbitrary but monotone): `cpu_tuple_cost 0.01`, `cpu_operator_cost 0.0025`, `seq_page_cost 1.0`
//!   (pages = rows * width / 8192), `random_page_cost 4.0`, `cpu_index_tuple_cost 0.005`; sort
//!   `2 * cpu_operator_cost * n * log2(n)`; hash join build/probe linear; nested loop `outer_rows *
//!   inner_cost`.
//! All functions are pure over their arguments.
use pgarbor_common::{PgError, Result};
use pgarbor_sql::ir::{BoolTestKind, BoolOp, BoundExpr, ColumnRef, ExprKind, OpExpr};
use pgarbor_types::{oids, Datum};

use crate::context::PlannerState;
use crate::relstats::{comparison_name, RelEstimate};
use crate::logical::{LogicalNode, LogicalPlan, LogicalScan, LogicalSetKind, ScanSource};
use crate::plan::{Estimate, JoinType, SetOpCmd};

// PG `utils/adt/selfuncs.c` default selectivities and `optimizer/path/costsize.c` constants.
const DEFAULT_EQ_SEL: f64 = 0.005;
const DEFAULT_INEQ_SEL: f64 = 1.0 / 3.0;
const DEFAULT_RANGE_INEQ_SEL: f64 = 0.005;
const DEFAULT_MATCH_SEL: f64 = 0.005;
const DEFAULT_UNK_SEL: f64 = 0.005;
const NOT_EQ_SEL: f64 = 0.995;
const DEFAULT_NUM_DISTINCT: f64 = 200.0;
/// Row estimate of a virtual catalog relation without a row-count hint.
pub(crate) const VIRTUAL_REL_ROWS: f64 = 100.0;
pub(crate) const CPU_TUPLE_COST: f64 = 0.01;
pub(crate) const CPU_OPERATOR_COST: f64 = 0.0025;
pub(crate) const SEQ_PAGE_COST: f64 = 1.0;
pub(crate) const RANDOM_PAGE_COST: f64 = 4.0;
pub(crate) const CPU_INDEX_TUPLE_COST: f64 = 0.005;
const BLCKSZ: f64 = 8192.0;

/// Replace a non-finite or non-positive row estimate by 1 (PG clamps row estimates to at least one).
fn sane_rows(x: f64) -> f64 {
    if x.is_finite() && x > 0.0 {
        x
    } else {
        1.0
    }
}

/// Estimated row count of a scan before its quals.
pub fn table_rows(st: &PlannerState, scan: &LogicalScan) -> Result<f64> {
    let opts = &st.ctx.options;
    match &scan.source {
        ScanSource::Sample { .. } => Ok(opts.default_table_rows),
        ScanSource::Table { table, is_virtual } => {
            if *is_virtual {
                Ok(VIRTUAL_REL_ROWS)
            } else {
                Ok(RelEstimate::of(st, table.oid)?.map_or(opts.default_table_rows, |r| r.tuples))
            }
        }
        ScanSource::Subquery(plan) => logical_rows(st, plan),
        ScanSource::Function { funcs, .. } => {
            // Zipped functions: the longest one decides the row count.
            let mut rows = 1.0_f64;
            for item in funcs {
                let r = match &item.expr.kind {
                    ExprKind::FuncCall(fc) if fc.retset => crate::func_rows::estimate(st.ctx.env, fc).max(1.0),
                    _ => 1.0,
                };
                if r > rows {
                    rows = r;
                }
            }
            Ok(rows)
        }
        ScanSource::Values { rows } => Ok(rows.len() as f64),
        ScanSource::Cte { cte_id } => match st.ctes.get(*cte_id as usize) {
            Some(cte) => Ok(crate::initplans::cte_estimate(&cte.body).rows),
            None => Ok(opts.default_table_rows),
        },
        ScanSource::WorkTable { cte_id } => {
            Ok(st.recursion_seeds.get(cte_id).map_or(opts.default_table_rows, |seed| crate::initplans::worktable_rows(*seed)))
        }
        ScanSource::Transition { table, .. } => Ok(table.rows.len() as f64),
        ScanSource::OneRow => Ok(1.0),
    }
}

/// Bytes of one output row, by the typical width of each type.
pub(crate) fn output_width(columns: &[crate::plan::OutCol]) -> u32 {
    columns.iter().fold(0u32, |bytes, column| {
        let size = pgarbor_types::physical::typical_width(pgarbor_types::registry::builtin_env(), column.ty);
        bytes.saturating_add(u32::try_from(size).unwrap_or(u32::MAX))
    })
}

/// Estimated rows of a scan after its own quals (`table_rows * selectivity(quals)`, at least 1).
pub fn estimate_scan_rows(st: &PlannerState, scan: &LogicalScan) -> Result<f64> {
    if let ScanSource::Table { table, is_virtual: false } = &scan.source {
        if let Some(rel) = RelEstimate::of(st, table.oid)? {
            // `planner::plan_scan` has put the policies among the conditions already.
            let policies = scan.policies.iter().filter(|p| !p.merged).map(|p| &p.qual);
            let quals: Vec<BoundExpr> = policies.chain(&scan.quals).cloned().collect();
            return Ok(rel.rows(&quals));
        }
    }
    let base = table_rows(st, scan)?;
    let sel = conjunction_selectivity(&scan.quals);
    Ok((base * sel).max(1.0))
}

/// Selectivity of one boolean expression in [0, 1] (module docs).
pub fn selectivity(e: &BoundExpr) -> Result<f64> {
    Ok(sel_of(e).clamp(0.0, 1.0))
}

/// Infallible selectivity used by the recursive walk (module docs).
pub(crate) fn sel_of(e: &BoundExpr) -> f64 {
    match &e.kind {
        ExprKind::Const(Datum::Bool(true)) => 1.0,
        ExprKind::Const(Datum::Bool(false)) | ExprKind::Const(Datum::Null) => 0.0,
        ExprKind::Bool(b) => match b.op {
            BoolOp::And => conjunction_selectivity(&b.args),
            BoolOp::Or => {
                let mut s = 0.0_f64;
                for a in &b.args {
                    let sa = sel_of(a);
                    s = s + sa - s * sa;
                }
                s
            }
            BoolOp::Not => match b.args.as_slice() {
                [a] => 1.0 - sel_of(a),
                _ => DEFAULT_UNK_SEL,
            },
        },
        ExprKind::Op(o) => op_selectivity(o),
        ExprKind::NullTest(nt) => {
            if nt.is_null {
                DEFAULT_EQ_SEL
            } else {
                NOT_EQ_SEL
            }
        }
        ExprKind::ScalarArrayOp(s) => {
            if s.use_or && s.op.name == "=" {
                match &s.right.kind {
                    ExprKind::Array(arr) => (DEFAULT_EQ_SEL * arr.elements.len() as f64).min(1.0),
                    _ => DEFAULT_EQ_SEL,
                }
            } else {
                DEFAULT_UNK_SEL
            }
        }
        ExprKind::BooleanTest(t) => boolean_test(t.test, sel_of(&t.arg)),
        // `boolvarsel` without statistics, `function_selectivity`.
        ExprKind::Column(_) | ExprKind::Param(_) | ExprKind::Case(_) => 0.5,
        ExprKind::FuncCall(_) => 0.333_333_3,
        // Unpulled sub-links and sub-plans fall through to PG's `clause_selectivity_ext` default (0.5).
        ExprKind::SubLink(_) | ExprKind::SubPlan(_) => 0.5,
        _ => DEFAULT_UNK_SEL,
    }
}

/// `booltestsel` without statistics, if the tested expression is true in the share `is_true` of the rows.
pub(crate) fn boolean_test(test: BoolTestKind, is_true: f64) -> f64 {
    match test {
        BoolTestKind::IsUnknown => DEFAULT_UNK_SEL,
        BoolTestKind::IsNotUnknown => NOT_EQ_SEL,
        BoolTestKind::IsTrue | BoolTestKind::IsNotFalse => is_true,
        BoolTestKind::IsFalse | BoolTestKind::IsNotTrue => 1.0 - is_true,
    }
}

/// Selectivity of a binary operator application by its operator name.
fn op_selectivity(o: &OpExpr) -> f64 {
    if o.args.len() != 2 {
        return DEFAULT_UNK_SEL;
    }
    if let Some(sel) = geometric_selectivity(o) {
        return sel;
    }
    match comparison_name(&o.op.name) {
        "=" => DEFAULT_EQ_SEL,
        "<>" => NOT_EQ_SEL,
        "<" | "<=" | ">" | ">=" => DEFAULT_INEQ_SEL,
        "~~" | "~~*" | "~" | "~*" => DEFAULT_MATCH_SEL,
        "!~~" | "!~~*" | "!~" | "!~*" => 1.0 - DEFAULT_MATCH_SEL,
        _ => DEFAULT_UNK_SEL,
    }
}

/// PG's stubs for the operators of the geometric types: `contsel` and `positionsel` 0.001, `areasel` 0.005.
fn geometric_selectivity(o: &OpExpr) -> Option<f64> {
    let geometric = |e: &BoundExpr| matches!(e.ty.oid, oids::POINT | oids::LSEG | oids::PATH | oids::BOX | oids::POLYGON | oids::LINE | oids::CIRCLE);
    if !o.args.iter().all(geometric) {
        return None;
    }
    match o.op.name.as_str() {
        "<@" | "@>" | "<<" | ">>" | "&<" | "&>" | "<<|" | "|>>" | "&<|" | "|&>" => Some(0.001),
        "&&" => Some(0.005),
        _ => None,
    }
}

/// Which side of a column a range comparison bounds.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Bound {
    Lower,
    Upper,
}

fn flip(b: Bound) -> Bound {
    match b {
        Bound::Lower => Bound::Upper,
        Bound::Upper => Bound::Lower,
    }
}

/// True for operands that are constants or parameters (the "other side" of a `var op const` qual).
fn is_pseudo_const(e: &BoundExpr) -> bool {
    matches!(e.kind, ExprKind::Const(_) | ExprKind::Param(_))
}

/// `col < const`, `const < col` and the other inequality forms: the column and the bound it sets.
fn range_bound(e: &BoundExpr) -> Option<(ColumnRef, Bound)> {
    let o = match &e.kind {
        ExprKind::Op(o) => o,
        _ => return None,
    };
    let dir = match comparison_name(&o.op.name) {
        ">" | ">=" => Bound::Lower,
        "<" | "<=" => Bound::Upper,
        _ => return None,
    };
    match o.args.as_slice() {
        [l, r] => {
            if let ExprKind::Column(c) = &l.kind {
                if is_pseudo_const(r) {
                    return Some((*c, dir));
                }
            }
            if let ExprKind::Column(c) = &r.kind {
                if is_pseudo_const(l) {
                    return Some((*c, flip(dir)));
                }
            }
            None
        }
        _ => None,
    }
}

/// Selectivity of an AND-ed list. A lower and an upper bound on the same column together count as one
/// range (`DEFAULT_RANGE_INEQ_SEL`) instead of two inequalities (PG `clauselist_selectivity`).
fn conjunction_selectivity(args: &[BoundExpr]) -> f64 {
    let n = args.len();
    let ranges: Vec<Option<(ColumnRef, Bound)>> = args.iter().map(range_bound).collect();
    let mut used = vec![false; n];
    let mut sel = 1.0_f64;
    for i in 0..n {
        if used.get(i).copied().unwrap_or(true) {
            continue;
        }
        let (ci, di) = match ranges.get(i).copied().flatten() {
            Some(r) => r,
            None => continue,
        };
        let partner = (i + 1..n).find(|&j| {
            !used.get(j).copied().unwrap_or(true)
                && matches!(ranges.get(j).copied().flatten(), Some((cj, dj)) if cj == ci && dj != di)
        });
        if let Some(j) = partner {
            if let Some(slot) = used.get_mut(i) {
                *slot = true;
            }
            if let Some(slot) = used.get_mut(j) {
                *slot = true;
            }
            sel *= DEFAULT_RANGE_INEQ_SEL;
        }
    }
    for (k, a) in args.iter().enumerate() {
        if used.get(k).copied().unwrap_or(false) {
            continue;
        }
        sel *= sel_of(a);
    }
    sel.clamp(0.0, 1.0)
}

/// Estimated number of groups for `n_keys` grouping keys over `input_rows` rows.
pub fn estimate_groups(input_rows: f64, n_keys: usize) -> Result<f64> {
    if n_keys == 0 {
        // Aggregate without GROUP BY: exactly one output row.
        return Ok(1.0);
    }
    let input = sane_rows(input_rows);
    let mut groups = 1.0_f64;
    for _ in 0..n_keys {
        groups *= DEFAULT_NUM_DISTINCT;
        if groups >= input {
            break;
        }
    }
    Ok(groups.min(input).max(1.0))
}

/// [`estimate_groups`] for keys of one table without statistics, which PostgreSQL holds to a tenth of the rows when
/// there are several (`estimate_num_groups`).
pub fn estimate_distinct(input_rows: f64, n_keys: usize) -> Result<f64> {
    let groups = estimate_groups(input_rows, n_keys)?;
    if n_keys < 2 {
        return Ok(groups);
    }
    Ok(groups.min((sane_rows(input_rows) * 0.1).max(DEFAULT_NUM_DISTINCT)))
}

/// Estimated join output rows (`inner join: l*r*sel`, outer joins at least the preserved side).
pub fn join_rows(left_rows: f64, right_rows: f64, join_type: JoinType, equi_keys: usize, other_quals: usize) -> Result<f64> {
    let l = sane_rows(left_rows);
    let r = sane_rows(right_rows);
    // Every join clause contributes its default selectivity: `=` 0.005, other quals 0.005.
    let sel = DEFAULT_EQ_SEL.powf(equi_keys as f64) * DEFAULT_UNK_SEL.powf(other_quals as f64);
    let inner = (l * r * sel).max(1.0);
    let rows = match join_type {
        JoinType::Inner => inner,
        JoinType::Left => inner.max(l),
        JoinType::Right => inner.max(r),
        JoinType::Full => inner.max(l).max(r),
        JoinType::Semi | JoinType::Anti => {
            // Probability that an outer row finds at least one inner match.
            let p = (r * sel).min(1.0);
            let kept = match join_type {
                JoinType::Semi => l * p,
                _ => l * (1.0 - p),
            };
            kept.max(1.0)
        }
        JoinType::RightSemi | JoinType::RightAnti => {
            // Probability that an inner row finds at least one outer match.
            let p = (l * sel).min(1.0);
            let kept = match join_type {
                JoinType::RightSemi => r * p,
                _ => r * (1.0 - p),
            };
            kept.max(1.0)
        }
    };
    Ok(rows)
}

/// Count `(equi, other)` join clauses: `=` between two operands is an equi key.
fn count_equi(quals: &[BoundExpr]) -> (usize, usize) {
    let mut eq: usize = 0;
    let mut other: usize = 0;
    for q in quals {
        match &q.kind {
            ExprKind::Op(o) if o.op.name == "=" && o.args.len() == 2 => eq += 1,
            _ => other += 1,
        }
    }
    (eq, other)
}

/// Estimated output rows of a logical plan (used for sub-queries and CTE-free inputs).
fn logical_rows(st: &PlannerState, plan: &LogicalPlan) -> Result<f64> {
    match &plan.node {
        LogicalNode::Scan(s) => estimate_scan_rows(st, s),
        LogicalNode::Join(j) => {
            let l = logical_rows(st, &j.left)?;
            let r = logical_rows(st, &j.right)?;
            let (eq, other) = count_equi(&j.quals);
            join_rows(l, r, j.join_type, eq, other)
        }
        LogicalNode::Filter(f) => {
            let r = logical_rows(st, &f.input)?;
            Ok((r * conjunction_selectivity(&f.quals)).max(1.0))
        }
        LogicalNode::Aggregate(a) => {
            let input = logical_rows(st, &a.input)?;
            let mut groups = if let Some(sets) = &a.grouping_sets {
                let mut total = 0.0;
                for set in sets {
                    let exprs: Vec<BoundExpr> = set.iter().filter_map(|&i| a.group_exprs.get(i).cloned()).collect();
                    total += if exprs.is_empty() {
                        1.0
                    } else {
                        crate::join_size::groups(st, &a.input, &exprs, input)?.0
                    };
                }
                total.max(1.0)
            } else if !a.group_exprs.is_empty() {
                crate::join_size::groups(st, &a.input, &a.group_exprs, input)?.0
            } else {
                1.0
            };
            if !a.having.is_empty() {
                groups = (groups * conjunction_selectivity(&a.having)).max(1.0);
            }
            Ok(groups)
        }
        LogicalNode::Window(w) => logical_rows(st, &w.input),
        LogicalNode::Project(p) => {
            let input = logical_rows(st, &p.input)?;
            if p.has_srf {
                let srfs: Vec<BoundExpr> = p
                    .exprs
                    .iter()
                    .filter(|e| crate::srf_cost::makes_set(e, &p.input.vars))
                    .cloned()
                    .collect();
                if !srfs.is_empty() {
                    return Ok(crate::srf_cost::set_projection(st, &srfs, input).0.max(1.0));
                }
            }
            Ok(input)
        }
        LogicalNode::Sort(s) => logical_rows(st, &s.input),
        LogicalNode::LockRows(lr) => logical_rows(st, &lr.input),
        LogicalNode::BindCtes(b) => logical_rows(st, &b.input),
        LogicalNode::Limit(lim) => {
            let input = logical_rows(st, &lim.input)?;
            if let Some(count) = &lim.count {
                if let ExprKind::Const(Datum::Int8(n)) = &count.kind {
                    if *n >= 0 {
                        return Ok(input.min(*n as f64).max(1.0));
                    }
                }
            }
            Ok(input)
        }
        LogicalNode::Distinct(d) => {
            let input = logical_rows(st, &d.input)?;
            let keys: Vec<BoundExpr> = d.key_slots.iter().filter_map(|&s| d.input.vars.get(s as usize).cloned()).collect();
            if !keys.is_empty() {
                Ok(crate::join_size::groups(st, &d.input, &keys, input)?.0)
            } else {
                estimate_groups(input, d.key_slots.len())
            }
        }
        LogicalNode::SetOp(s) => {
            let l = logical_rows(st, &s.left)?;
            let r = logical_rows(st, &s.right)?;
            match s.kind {
                LogicalSetKind::UnionAll => Ok(l + r),
                LogicalSetKind::Setop(SetOpCmd::Intersect) | LogicalSetKind::Setop(SetOpCmd::IntersectAll) => {
                    Ok(l.min(r))
                }
                LogicalSetKind::Setop(_) => Ok(l),
            }
        }
    }
}

/// Cost of evaluating a target list over `rows` input rows (`cost_qual_eval` of the targets).
pub(crate) fn projection_cost(st: &PlannerState, exprs: &[BoundExpr], rows: f64) -> f64 {
    rows * exprs.iter().map(|e| crate::qual_order::per_row(st.ctx.env, &st.subplans, e)).sum::<f64>() * CPU_OPERATOR_COST
}

/// Cost estimate of common node shapes: returns `Estimate` with startup/total cost filled from the
/// child estimates. `shape` names the node: "seqscan", "indexscan", "filter", "project", "sort",
/// "hashagg", "groupagg", "hashjoin", "mergejoin", "nestloop", "limit", "append", "unique", "setop",
/// "window", "materialize", "values", "function", "result".
///
/// Child order: joins take `[outer, inner]` (the hash build side is the inner child); missing children
/// count as zero-cost, zero-startup inputs with one row.
pub fn cost_node(shape: &str, rows: f64, width: u32, children: &[Estimate]) -> Result<Estimate> {
    let rows = sane_rows(rows);
    let c0 = children.first().copied().unwrap_or_default();
    let c1 = children.get(1).copied().unwrap_or_default();
    let (startup, total) = match shape {
        "seqscan" => {
            // Pages from the output width; one page-read per page plus one tuple cost per row.
            let pages = rows * width as f64 / BLCKSZ;
            (0.0, pages * SEQ_PAGE_COST + rows * CPU_TUPLE_COST)
        }
        "indexscan" => {
            // Descend the tree once (startup), then per row an index tuple, a heap tuple and a heap page.
            let s = RANDOM_PAGE_COST;
            (s, s + rows * (CPU_INDEX_TUPLE_COST + CPU_TUPLE_COST + RANDOM_PAGE_COST))
        }
        "filter" => (c0.startup_cost, c0.total_cost + c0.rows * CPU_OPERATOR_COST),
        // Passing columns through is free; [`projection_cost`] adds what the target list evaluates.
        "project" => (c0.startup_cost, c0.total_cost),
        "sort" => {
            // Blocking: all input is consumed before the first row; cost 2 * cpu_operator * n * log2(n).
            let n = rows.max(1.0);
            let sort_cost = 2.0 * CPU_OPERATOR_COST * n * n.log2();
            let startup = c0.total_cost + sort_cost;
            (startup, startup + rows * CPU_TUPLE_COST)
        }
        "hashagg" => {
            let startup = c0.total_cost + c0.rows * CPU_OPERATOR_COST;
            (startup, startup + rows * CPU_TUPLE_COST)
        }
        "groupagg" => (c0.startup_cost, c0.total_cost + c0.rows * CPU_OPERATOR_COST + rows * CPU_TUPLE_COST),
        "hashjoin" => {
            // Build the hash table from the inner (build) child, then probe with the outer child.
            let startup = c1.total_cost + c1.rows * CPU_OPERATOR_COST;
            (startup, startup + c0.total_cost + c0.rows * CPU_OPERATOR_COST + rows * CPU_TUPLE_COST)
        }
        "mergejoin" => (
            c0.startup_cost + c1.startup_cost,
            c0.total_cost + c1.total_cost + (c0.rows + c1.rows) * CPU_OPERATOR_COST + rows * CPU_TUPLE_COST,
        ),
        "nestloop" => {
            // The inner child is re-scanned once per outer row.
            (c0.startup_cost + c1.startup_cost, c0.total_cost + c0.rows * c1.total_cost + rows * CPU_TUPLE_COST)
        }
        "limit" => {
            // Only the fraction of the input actually consumed is paid for after startup.
            let frac = if c0.rows > 0.0 { (rows / c0.rows).min(1.0) } else { 1.0 };
            let span = (c0.total_cost - c0.startup_cost).max(0.0);
            (c0.startup_cost, c0.startup_cost + span * frac)
        }
        "append" => {
            let startup = children.first().map(|c| c.startup_cost).unwrap_or(0.0);
            let total: f64 = children.iter().map(|c| c.total_cost).sum();
            (startup, total + rows * CPU_TUPLE_COST)
        }
        "unique" => (c0.startup_cost, c0.total_cost + c0.rows * CPU_OPERATOR_COST),
        "setop" => {
            let input_rows: f64 = children.iter().map(|c| c.rows).sum();
            let input_cost: f64 = children.iter().map(|c| c.total_cost).sum();
            let startup = input_cost + input_rows * CPU_OPERATOR_COST;
            (startup, startup + rows * CPU_TUPLE_COST)
        }
        "window" => {
            let startup = c0.total_cost + c0.rows * CPU_OPERATOR_COST;
            (startup, startup + rows * CPU_TUPLE_COST)
        }
        "materialize" => (c0.startup_cost, c0.total_cost + c0.rows * CPU_OPERATOR_COST),
        // PG cost_valuesscan: one operator eval and one tuple cost per row (3 VALUES rows cost 0.04).
        "values" => (0.0, rows * (CPU_OPERATOR_COST + CPU_TUPLE_COST)),
        "function" => (0.0, rows * CPU_TUPLE_COST),
        // PG create_result_path: a one-row Result costs one cpu_tuple_cost (EXPLAIN SELECT 1 shows 0.01).
        "result" => (0.0, CPU_TUPLE_COST),
        _ => return Err(PgError::internal(format!("cost_node: unknown node shape '{}'", shape))),
    };
    Ok(Estimate { startup_cost: startup, total_cost: total, rows, width })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::PlanContext;
    use crate::context::PlanOptions;
    use crate::plan::TableRef;
    use pgarbor_catalog::testing;
    use pgarbor_sql::ir::{ArrayExpr, BoolExpr, NullTest, OpRef, ScalarArrayOp};
    use pgarbor_types::catalog_data::Volatility;
    use pgarbor_types::TypeId;

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    fn col(attnum: i16) -> BoundExpr {
        BoundExpr::new(ExprKind::Column(ColumnRef { levels_up: 0, rt_index: 1, attnum, pos: 0 }), TypeId::INT4)
    }

    fn int(v: i32) -> BoundExpr {
        BoundExpr::constant(Datum::Int4(v), TypeId::INT4)
    }

    fn opx(name: &str, l: BoundExpr, r: BoundExpr) -> BoundExpr {
        let op = OpRef { op: 0, proc: 0, name: name.to_string(), volatility: Volatility::Immutable, strict: true, collation: 0 };
        BoundExpr::new(ExprKind::Op(Box::new(OpExpr { op, args: vec![l, r] })), TypeId::BOOL)
    }

    fn and(args: Vec<BoundExpr>) -> BoundExpr {
        BoundExpr::new(ExprKind::Bool(Box::new(BoolExpr { op: BoolOp::And, args })), TypeId::BOOL)
    }

    fn or(args: Vec<BoundExpr>) -> BoundExpr {
        BoundExpr::new(ExprKind::Bool(Box::new(BoolExpr { op: BoolOp::Or, args })), TypeId::BOOL)
    }

    fn scan_of(oid: u32, is_virtual: bool, quals: Vec<BoundExpr>) -> LogicalScan {
        let table = TableRef {
            check_as: None,
            select_cols: Vec::new(),
            select_acl: None,
            oid,
            schema: "public".to_string(),
            name: "t".to_string(),
            alias: "t".to_string(),
            ncols: 1,
            col_types: vec![TypeId::INT4],
        };
        LogicalScan { rt_index: 1, source: ScanSource::Table { table, is_virtual }, quals, with_rowid: false, system: Vec::new(), policies: Vec::new(), reads: None }
    }

    #[test]
    fn selectivity_documented_values() -> Result<()> {
        assert!(close(selectivity(&opx("=", col(1), int(5)))?, 0.005));
        assert!(close(selectivity(&opx(">", col(1), int(1)))?, 1.0 / 3.0));
        assert!(close(selectivity(&opx("<>", col(1), int(1)))?, 0.995));
        assert!(close(selectivity(&opx("~~", col(1), int(1)))?, 0.005));
        assert!(close(selectivity(&opx("~~*", col(1), int(1)))?, 0.005));
        assert!(close(selectivity(&opx("~", col(1), int(1)))?, 0.005));
        assert!(close(selectivity(&opx("~*", col(1), int(1)))?, 0.005));
        assert!(close(selectivity(&opx("!~~", col(1), int(1)))?, 0.995));
        assert!(close(selectivity(&opx("!~~*", col(1), int(1)))?, 0.995));
        assert!(close(selectivity(&opx("!~", col(1), int(1)))?, 0.995));
        assert!(close(selectivity(&opx("!~*", col(1), int(1)))?, 0.995));
        assert!(close(selectivity(&opx("+", col(1), int(1)))?, 0.005));
        assert!(close(selectivity(&and(vec![opx(">", col(1), int(1)), opx("<", col(1), int(9))]))?, 0.005));
        // Reversed operands: 1 < a is a lower bound on a, so it pairs with a < 9.
        assert!(close(selectivity(&and(vec![opx("<", int(1), col(1)), opx("<", col(1), int(9))]))?, 0.005));
        // Different columns do not pair.
        assert!(close(selectivity(&and(vec![opx(">", col(1), int(1)), opx("<", col(2), int(9))]))?, 1.0 / 9.0));
        assert!(close(selectivity(&BoundExpr::bool_const(true))?, 1.0));
        assert!(close(selectivity(&BoundExpr::bool_const(false))?, 0.0));
        assert!(close(selectivity(&BoundExpr::null(TypeId::BOOL))?, 0.0));
        Ok(())
    }

    #[test]
    fn selectivity_boolean_connectives_and_null_tests() -> Result<()> {
        let eq = || opx("=", col(1), int(5));
        assert!(close(selectivity(&and(vec![eq(), opx(">", col(2), int(1))]))?, 0.005 / 3.0));
        assert!(close(selectivity(&or(vec![eq(), eq()]))?, 0.005 + 0.005 - 0.005 * 0.005));
        let not = BoundExpr::new(ExprKind::Bool(Box::new(BoolExpr { op: BoolOp::Not, args: vec![eq()] })), TypeId::BOOL);
        assert!(close(selectivity(&not)?, 0.995));
        let is_null = BoundExpr::new(
            ExprKind::NullTest(Box::new(NullTest { arg: col(1), is_null: true, row_semantics: false })),
            TypeId::BOOL,
        );
        assert!(close(selectivity(&is_null)?, 0.005));
        let is_not_null = BoundExpr::new(
            ExprKind::NullTest(Box::new(NullTest { arg: col(1), is_null: false, row_semantics: false })),
            TypeId::BOOL,
        );
        assert!(close(selectivity(&is_not_null)?, 0.995));
        Ok(())
    }

    #[test]
    fn selectivity_scalar_array_op() -> Result<()> {
        let elems = vec![int(1), int(2), int(3)];
        let arr = BoundExpr::new(
            ExprKind::Array(Box::new(ArrayExpr { elements: elems, elem_type: 23, multidims: false })),
            TypeId::INT4_ARRAY,
        );
        let op = OpRef { op: 0, proc: 0, name: "=".to_string(), volatility: Volatility::Immutable, strict: true, collation: 0 };
        let any = BoundExpr::new(
            ExprKind::ScalarArrayOp(Box::new(ScalarArrayOp { op, use_or: true, left: col(1), right: arr })),
            TypeId::BOOL,
        );
        assert!(close(selectivity(&any)?, 0.015));
        Ok(())
    }

    #[test]
    fn table_rows_virtual_and_default() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let ctx = PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: PlanOptions::default(),
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let user = scan_of(16384, false, Vec::new());
        let virt = scan_of(100, true, Vec::new());
        {
            let st = PlannerState::new(&ctx);
            assert!(close(table_rows(&st, &user)?, 1000.0));
            assert!(close(table_rows(&st, &virt)?, 100.0));
        }
        Ok(())
    }

    #[test]
    fn scan_rows_apply_quals_with_minimum_one() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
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
        let range = scan_of(16384, false, vec![opx(">", col(1), int(1)), opx("<", col(1), int(9))]);
        assert!(close(estimate_scan_rows(&st, &range)?, 5.0));
        let eq = scan_of(16384, false, vec![opx("=", col(1), int(5))]);
        assert!(close(estimate_scan_rows(&st, &eq)?, 5.0));
        let virt_eq = scan_of(100, true, vec![opx("=", col(1), int(5))]);
        assert!(close(estimate_scan_rows(&st, &virt_eq)?, 1.0));
        Ok(())
    }

    #[test]
    fn join_rows_documented_values() -> Result<()> {
        assert!(close(join_rows(1000.0, 1000.0, JoinType::Inner, 1, 0)?, 5000.0));
        assert!(close(join_rows(1.0, 1.0, JoinType::Inner, 1, 0)?, 1.0));
        // Outer join keeps the preserved side.
        assert!(close(join_rows(10.0, 10.0, JoinType::Left, 1, 0)?, 10.0));
        assert!(close(join_rows(10.0, 1000.0, JoinType::Right, 1, 0)?, 1000.0));
        assert!(close(join_rows(10.0, 1000.0, JoinType::Full, 1, 0)?, 1000.0));
        // Semi join never exceeds the outer side.
        assert!(join_rows(1000.0, 1000.0, JoinType::Semi, 1, 0)? <= 1000.0);
        Ok(())
    }

    #[test]
    fn groups_default_distinct() -> Result<()> {
        assert!(close(estimate_groups(1000.0, 0)?, 1.0));
        assert!(close(estimate_groups(1000.0, 1)?, 200.0));
        assert!(close(estimate_groups(1000.0, 2)?, 1000.0));
        assert!(close(estimate_groups(0.0, 1)?, 1.0));
        Ok(())
    }

    #[test]
    fn sort_cost_grows_n_log_n() -> Result<()> {
        let s1000 = cost_node("sort", 1000.0, 8, &[])?;
        let s100 = cost_node("sort", 100.0, 8, &[])?;
        assert!(s1000.startup_cost > s100.startup_cost);
        assert!(close(s1000.startup_cost, 2.0 * 0.0025 * 1000.0 * 1000f64.log2()));
        assert!(s1000.total_cost > s100.total_cost);
        assert_eq!(s1000.width, 8);
        Ok(())
    }

    #[test]
    fn seqscan_and_unknown_shape() -> Result<()> {
        let e = cost_node("seqscan", 1000.0, 100, &[])?;
        assert!(close(e.total_cost, 1000.0 * 100.0 / 8192.0 + 1000.0 * 0.01));
        assert!(close(e.rows, 1000.0));
        assert!(cost_node("no-such-shape", 1.0, 0, &[]).is_err());
        Ok(())
    }

    #[test]
    fn values_scan_costs_operator_and_tuple_per_row() -> Result<()> {
        // PG: EXPLAIN of a 3-row VALUES list is 0.00..0.04, of a 2-row one 0.00..0.03 (cost_valuesscan).
        let three = cost_node("values", 3.0, 4, &[])?;
        let two = cost_node("values", 2.0, 16, &[])?;
        assert!(close(three.total_cost, 0.0375));
        assert!(close(two.total_cost, 0.025));
        Ok(())
    }

    #[test]
    fn selectivity_subplans_use_pg_default_half() -> Result<()> {
        use pgarbor_sql::ir::{SubLinkKind, SubPlanRef};
        for kind in [SubLinkKind::Exists, SubLinkKind::Any, SubLinkKind::All, SubLinkKind::Row, SubLinkKind::Scalar] {
            let sub = BoundExpr::new(
                ExprKind::SubPlan(Box::new(SubPlanRef {
                    plan_id: 0,
                    kind,
                    test: None,
                    ops: Vec::new(),
                    eq_ops: Vec::new(),
                    args: Vec::new(),
                    use_hash: false,
                    unknown_eq_false: false,
                })),
                TypeId::BOOL,
            );
            assert!(close(selectivity(&sub)?, 0.5), "kind={kind:?}");
            let negated = BoundExpr::not(sub);
            assert!(close(selectivity(&negated)?, 0.5), "NOT kind={kind:?}");
        }
        Ok(())
    }

    #[test]
    fn logical_rows_respects_distinct_pk_and_postponed_srf() -> Result<()> {
        use crate::logical::{LogicalDistinct, LogicalProject};
        use pgarbor_catalog::ddl::spec::{ColumnSpec, ConstraintSpec, ConstraintSpecKind, CreateTableSpec};
        use pgarbor_catalog::model::relation::{Persistence, RelKind};
        use pgarbor_sql::ir::FuncCallExpr;

        let (mut kv, env) = testing::bootstrapped()?;
        let mut oid = 0;
        let spec = CreateTableSpec {
            namespace: 2200,
            name: "b_cost".to_string(),
            owner: 10,
            kind: RelKind::Table,
            persistence: Persistence::Permanent,
            columns: vec![ColumnSpec::new("id", TypeId::INT4), ColumnSpec::new("c_id", TypeId::INT4)],
            constraints: vec![ConstraintSpec {
                name: Some("b_cost_pkey".to_string()),
                kind: ConstraintSpecKind::PrimaryKey {
                    columns: vec!["id".to_string()],
                    include: Vec::new(),
                },
                deferrable: false,
                initially_deferred: false,
                period: false,
                not_valid: false,
                enforced: true,
                index_options: Vec::new(),
                index_tablespace: None,
                child_checks: Vec::new(),
                position: None,
                check_system_vars: false,
            }],
            options: Vec::new(),
            if_not_exists: false,
            inherits: Vec::new(),
            extra: Default::default(),
        };
        let (_, env) = testing::run(&mut kv, &env, |t| {
            if let Some(created) = t.create_table(&spec)? {
                oid = created.table;
            }
            Ok(())
        })?;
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
        let id = col(1);
        let scan = LogicalPlan {
            node: LogicalNode::Scan(Box::new(scan_of(oid, false, Vec::new()))),
            vars: vec![id.clone()],
            out: Vec::new(),
            rels: vec![1],
            level: 0,
        };
        let distinct = LogicalPlan {
            node: LogicalNode::Distinct(Box::new(LogicalDistinct { input: scan, key_slots: vec![0], on: true })),
            vars: vec![id.clone()],
            out: Vec::new(),
            rels: vec![1],
            level: 0,
        };
        // PK column preserves base row estimate (2260) instead of collapsing to DEFAULT_NUM_DISTINCT (200).
        let distinct_rows = logical_rows(&st, &distinct)?;
        assert!(distinct_rows > 200.0, "expected PK distinct rows > 200, got {distinct_rows}");
        let gs = BoundExpr::new(
            ExprKind::FuncCall(Box::new(FuncCallExpr {
                func: 1067,
                name: "generate_series".to_string(),
                args: vec![int(1), int(2)],
                variadic: false,
                retset: true,
                volatility: Volatility::Immutable,
                strict: true,
                is_cast_call: false,
                sql_extract: false,
                sql_normalize: false,
                sql_at_time_zone: false,
                sql_at_local: false,
                input_collation: 0,
                packed_arg: false,
                identity_next: false,
                written_args: None,
            })),
            TypeId::INT4,
        );
        let proj = LogicalPlan {
            node: LogicalNode::Project(Box::new(LogicalProject {
                input: distinct,
                exprs: vec![id, gs],
                n_visible: 2,
                has_srf: true,
            })),
            vars: Vec::new(),
            out: Vec::new(),
            rels: vec![1],
            level: 0,
        };
        let proj_rows = logical_rows(&st, &proj)?;
        assert!(close(proj_rows, distinct_rows * 2.0), "expected {distinct_rows} * 2, got {proj_rows}");
        Ok(())
    }
}
