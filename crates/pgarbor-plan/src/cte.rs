//! CTE planning: inlining, materialization, recursion (PLN-11). PG references:
//! `optimizer/plan/subselect.c` (`SS_process_ctes`), `prepjointree.c` (`inline_cte`,
//! `contain_dml`, `contain_outer_selfref`), `createplan.c` (`create_ctescan_plan`,
//! `create_recursiveunion_plan`, `create_worktablescan_plan`), `nodeCtescan.c`,
//! `nodeRecursiveunion.c`.
//!
//! * [`register_ctes`] runs once per query level before FROM is built: pushes the level's `BoundCte`s on
//!   `st.cte_scopes` (so `RangeKind::Cte { cte_index, levels_up }` can be resolved), decides for each CTE
//!   whether to INLINE or MATERIALIZE, and for materialized ones plans the body into `st.ctes`.
//! * **Inline** (PG 12+): non-recursive, `ref_count == 1`, no data-modifying body, not volatile, and
//!   `materialized != Some(true)`; `materialized == Some(false)` also forces inlining of multi-ref CTEs
//!   (each reference re-plans the body). An inlined reference becomes `ScanSource::Subquery(build_query(body))`.
//! * **Materialize** otherwise: `CteDef { id, name, body: Query(plan), columns, materialize: true }`;
//!   each reference is `ScanSource::Cte { cte_id }`. CTEs with `ref_count == 0` and a query body are dropped.
//! * **Recursive** (`BoundCte::recursive`): body is `SetOp(Union)`; plan the non-recursive term, then the
//!   recursive term with `RangeKind::Cte { recursive_self: true }` entries planned as
//!   `ScanSource::WorkTable { cte_id }`; `CteBodyPlan::Recursive { non_recursive, recursive, union_all }`.
//! * **Data-modifying** (`CteBody::Modify`): planned through `build_dml::plan_dml_statement` into
//!   `CteBodyPlan::Modify`, `materialize = true`, executed eagerly exactly once.
//! * [`plan_cte_reference`] returns the scan source for a `RangeKind::Cte` entry (inline subquery or
//!   `Cte`/`WorkTable` scan) plus the output columns (`OutCol`s).
//!
//! ## Id bookkeeping
//! `CteDef` ids are indexes into `st.ctes`. For a WITH list, the ids of its materialized CTEs are reserved
//! as one consecutive block (placeholders are pushed first, so CTEs planned while a body is being built
//! cannot interleave). The block base of each WITH nesting depth is kept in `st.scratch` under a fixed key
//! for that depth; a CTE's id is `base + (number of materialized CTEs before it in the list)`.
//! Decisions depend only on the bound CTE itself, so a reference recomputes them deterministically.
//!
//! ## Bodies that read outer columns
//! A materialized body lives outside the tree of the level that owns the WITH list, so the columns it reads from the
//! levels around that one become parameters of its own (`st.cte_binds`). `build_query` puts a `BindCtes` on top of the
//! level, which evaluates them each time the level is started.
//!
//! ## Inlined bodies
//! PG plans an inlined body in the scope of its defining query level. The planner therefore truncates
//! `st.cte_scopes` to the defining level while building the body and restores it afterwards.
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_sql::binder::rule_walk;
use pgarbor_sql::ir::{
    BoundCte, BoundExpr, BoundQuery, BoundSelect, CteBody, ExprKind, FrameBound, FromItem, OutputColumn, QueryBody,
    RangeKind, SetOpKind,
};
use pgarbor_types::catalog_data::Volatility;
use pgarbor_types::datum::TypeId;
use pgarbor_types::oids;

use crate::build;
use crate::build_dml;
use crate::context::{CteScope, PlannerState};
use crate::logical::{LogicalBindCtes, ScanSource};
use crate::plan::{AppendNode, BindCtesNode, CteBind, CteBodyPlan, CteDef, NodeKind, OutCol, PlanNode};
use crate::planner;
use crate::subplan::{correlate_body, Correlation};

/// What [`register_ctes`] does with one CTE of a WITH list (PG `SS_process_ctes`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Decision {
    /// Unreferenced SELECT: dropped (PG: `cterefcount == 0 && CMD_SELECT`).
    Skip,
    /// Every reference plans the body as a sub-select (PG `inline_cte`).
    Inline,
    /// Planned once into `st.ctes` and scanned by reference.
    Materialize,
}

/// Plan/register the CTEs of one query level (module docs).
pub fn register_ctes(st: &mut PlannerState, ctes: &[BoundCte]) -> Result<()> {
    let decs = decisions(ctes);

    // Reserve a consecutive id block for the materialized CTEs of this list.
    let base = next_cte_id(st)?;
    st.cte_scopes.push(std::sync::Arc::new(CteScope {
        ctes: ctes.to_vec(),
        base,
        parent_level: st.level_stack.last().copied(),
    }));
    for (cte, dec) in ctes.iter().zip(decs.iter()) {
        if *dec == Decision::Materialize {
            let id = next_cte_id(st)?;
            st.ctes.push(placeholder(id, &cte.name));
        }
    }

    // Plan the materialized bodies in list order (PG plans CTEs in `cteList` order).
    for (i, (cte, dec)) in ctes.iter().zip(decs.iter()).enumerate() {
        if *dec != Decision::Materialize {
            continue;
        }
        let id = base
            .checked_add(rank_before(&decs, i)?)
            .ok_or_else(|| PgError::internal("too many CTEs in one WITH list"))?;
        let def = plan_cte_body(st, cte, id)?;
        // PG `SS_process_ctes`: materialized CTEs share `glob->subplans` numbering with SubPlans/InitPlans.
        st.next_plan_num += 1;
        // A WITH item inside a recursive term that reads the rows of the last step has other rows at each step.
        let each_step = matches!(&def.body, CteBodyPlan::Query(n) if reads_worktable(n)?);
        if each_step && !st.cte_binds.iter().any(|b| b.cte_id == id) {
            st.cte_binds.push(CteBind { cte_id: id, params: Vec::new() });
        }
        let slot = st.ctes.get_mut(id as usize).ok_or_else(|| PgError::internal("CTE slot was not reserved"))?;
        *slot = def;
    }
    Ok(())
}

fn reads_worktable(node: &PlanNode) -> Result<bool> {
    pgarbor_common::stack::check()?;
    if matches!(node.kind, NodeKind::WorkTableScan(_)) {
        return Ok(true);
    }
    for child in node.children() {
        if reads_worktable(child)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Leave the query level: pop the scope pushed by `register_ctes`. Returns its CTEs that read outer columns.
pub fn unregister_ctes(st: &mut PlannerState) -> Vec<CteBind> {
    let Some(scope) = st.cte_scopes.pop() else { return Vec::new() };
    let own = st.cte_binds.partition_point(|b| b.cte_id < scope.base);
    st.cte_binds.split_off(own)
}

/// Physical form of [`LogicalBindCtes`].
pub(crate) fn plan_bind_ctes(st: &mut PlannerState, b: &LogicalBindCtes, goal: crate::paths::Goal) -> Result<PlanNode> {
    let input = planner::plan_goal(st, &b.input, goal)?;
    let (ctes, subplans) = dependents(st, &b.binds)?;
    let (vars, out, est, ordering) = (input.vars.clone(), input.out.clone(), input.est, input.ordering.clone());
    let bind = BindCtesNode { input, binds: b.binds.clone(), ctes, subplans };
    let mut node = st.new_node(NodeKind::BindCtes(Box::new(bind)), out);
    (node.vars, node.est, node.ordering) = (vars, est, ordering);
    Ok(node)
}

/// The CTEs and sub-plans whose results change with the outer columns of `binds`: the CTEs themselves and, step by
/// step, what reads one that does.
fn dependents(st: &PlannerState, binds: &[CteBind]) -> Result<(Vec<u32>, Vec<u32>)> {
    /// The CTEs and sub-plans `node` and its descendants read.
    fn reads(node: &PlanNode, ctes: &mut Vec<u32>, subplans: &mut Vec<u32>) -> Result<()> {
        pgarbor_common::stack::check()?;
        if let NodeKind::CteScan(scan) = &node.kind {
            ctes.push(scan.cte_id);
        }
        let mut exprs = Vec::new();
        crate::setrefs::collect_exprs(&node.kind, &mut exprs);
        for e in exprs {
            e.any(&mut |x| {
                if let ExprKind::SubPlan(sp) = &x.kind {
                    subplans.push(sp.plan_id);
                }
                false
            });
        }
        node.children().into_iter().try_for_each(|child| reads(child, ctes, subplans))
    }
    let trees = |body: &CteBodyPlan| -> Result<(Vec<u32>, Vec<u32>)> {
        let (mut ctes, mut subplans) = (Vec::new(), Vec::new());
        match body {
            CteBodyPlan::Query(n) | CteBodyPlan::Modify(n) => reads(n, &mut ctes, &mut subplans)?,
            CteBodyPlan::Recursive { non_recursive, recursive, .. } => {
                reads(non_recursive, &mut ctes, &mut subplans)?;
                reads(recursive, &mut ctes, &mut subplans)?;
            }
        }
        Ok((ctes, subplans))
    };
    // Whatever reads a CTE of this level belongs to the level, and so was planned after the first of them.
    let first = binds.iter().map(|b| b.cte_id).min().unwrap_or(0) as usize;
    let cte_reads = st.ctes.iter().skip(first).map(|c| Ok((c.id, trees(&c.body)?))).collect::<Result<Vec<_>>>()?;
    let mut subplan_reads = Vec::with_capacity(st.subplans.len());
    for def in &st.subplans {
        let (mut ctes, mut subplans) = (Vec::new(), Vec::new());
        reads(&def.plan, &mut ctes, &mut subplans)?;
        subplan_reads.push((def.id, (ctes, subplans)));
    }
    let mut ctes: Vec<u32> = binds.iter().map(|b| b.cte_id).collect();
    let mut subplans: Vec<u32> = Vec::new();
    loop {
        let known = ctes.len() + subplans.len();
        let affected = |(c, s): &(Vec<u32>, Vec<u32>), ctes: &[u32], subplans: &[u32]| {
            c.iter().any(|id| ctes.contains(id)) || s.iter().any(|id| subplans.contains(id))
        };
        for (id, read) in &cte_reads {
            if !ctes.contains(id) && affected(read, &ctes, &subplans) {
                ctes.push(*id);
            }
        }
        for (id, read) in &subplan_reads {
            if !subplans.contains(id) && affected(read, &ctes, &subplans) {
                subplans.push(*id);
            }
        }
        if ctes.len() + subplans.len() == known {
            return Ok((ctes, subplans));
        }
    }
}

/// Resolve a `RangeKind::Cte` range entry to its scan source and output columns.
pub fn plan_cte_reference(st: &mut PlannerState, kind: &RangeKind) -> Result<(ScanSource, Vec<OutCol>)> {
    let (cte_index, levels_up, recursive_self) = match kind {
        RangeKind::Cte { cte_index, levels_up, recursive_self, .. } => {
            (*cte_index as usize, *levels_up as usize, *recursive_self)
        }
        _ => return Err(PgError::internal("plan_cte_reference called for a range entry that is not a CTE")),
    };
    let n = st.cte_scopes.len();
    if levels_up >= n {
        return Err(PgError::internal("CTE reference points above the outermost WITH scope"));
    }
    let depth = n - 1 - levels_up;

    let (decision, rank, columns, inline_body) = {
        let scope: &[BoundCte] = &st.cte_scopes[depth].ctes;
        let cte = scope.get(cte_index).ok_or_else(|| PgError::internal("CTE reference index out of range"))?;
        let decs = decisions(scope);
        let decision = if recursive_self {
            Decision::Materialize
        } else {
            decs.get(cte_index).copied().ok_or_else(|| PgError::internal("CTE decision missing"))?
        };
        let rank = rank_before(&decs, cte_index)?;
        let columns: Vec<OutCol> = cte.columns.iter().map(out_col).collect();
        let inline_body: Option<BoundQuery> = match (&cte.body, decision) {
            (CteBody::Query(q), Decision::Inline) => Some((**q).clone()),
            _ => None,
        };
        (decision, rank, columns, inline_body)
    };

    match decision {
        Decision::Skip => Err(PgError::internal("reference to a CTE that was not planned")),
        Decision::Inline => {
            let body = inline_body.ok_or_else(|| PgError::internal("inline CTE without a query body"))?;
            // Hide the scopes of the levels in between. A body that reads columns of the queries around its WITH
            // belongs below that level. Any other belongs below the query that reads it, whose conditions may be
            // pushed into it with references of their own to the levels around that one.
            let around: Vec<u32> = if reads_outer(&body) {
                st.cte_scopes[depth].parent_level.into_iter().collect()
            } else {
                st.level_stack.clone()
            };
            let saved = st.cte_scopes.split_off(depth + 1);
            let saved_levels = std::mem::replace(&mut st.level_stack, around);
            let planned = build::build_query(st, &body);
            st.level_stack = saved_levels;
            st.cte_scopes.extend(saved);
            Ok((ScanSource::Subquery(planned?), columns))
        }
        Decision::Materialize => {
            let base = st.cte_scopes[depth].base;
            let cte_id = base.checked_add(rank).ok_or_else(|| PgError::internal("CTE id overflow"))?;
            if recursive_self {
                Ok((ScanSource::WorkTable { cte_id }, columns))
            } else {
                Ok((ScanSource::Cte { cte_id }, columns))
            }
        }
    }
}

/// Replace `RangeKind::Cte` entries whose CTE decision is `Decision::Inline` and whose body is a
/// self-contained `SELECT` (no outer column references, no nested CTE references) with
/// `RangeKind::Subquery`, matching PG 18.7 `inline_cte` running before `pull_up_subqueries`.
pub(crate) fn inline_simple_ctes(st: &PlannerState, sel: &BoundSelect) -> Option<BoundSelect> {
    inline_simple_ctes_inner(st, sel, false)
}

/// Like [`inline_simple_ctes`], also allowing simple `SELECT` CTEs with a `FROM` clause
/// (used by DML `FROM`/`USING` pull-up so `UPDATE ... FROM t1` sees base indexes; `join:9017`).
pub(crate) fn inline_simple_ctes_for_dml(st: &PlannerState, sel: &BoundSelect) -> Option<BoundSelect> {
    inline_simple_ctes_inner(st, sel, true)
}

fn inline_simple_ctes_inner(st: &PlannerState, sel: &BoundSelect, allow_from: bool) -> Option<BoundSelect> {
    if st.cte_scopes.is_empty() {
        return None;
    }
    let n = st.cte_scopes.len();
    let mut out: Option<BoundSelect> = None;
    for (idx, entry) in sel.range_table.iter().enumerate() {
        if let RangeKind::Subquery { query } = &entry.kind
            && query.ctes.is_empty()
            && let QueryBody::Select(sub) = &query.body
            && let Some(new_sub) = inline_simple_ctes_inner(st, sub, allow_from)
        {
            let target = out.get_or_insert_with(|| sel.clone());
            if let RangeKind::Subquery { query: q } = &mut target.range_table[idx].kind {
                *q = Box::new(pgarbor_sql::ir::BoundQuery {
                    body: QueryBody::Select(Box::new(new_sub)),
                    ..(**q).clone()
                });
            }
            continue;
        }
        let RangeKind::Cte { cte_index, levels_up, recursive_self: false, .. } = &entry.kind else {
            continue;
        };
        let lu = *levels_up as usize;
        if lu >= n {
            continue;
        }
        let depth = n - 1 - lu;
        let scope = &st.cte_scopes[depth].ctes;
        let Some(cte) = scope.get(*cte_index as usize) else {
            continue;
        };
        if decide(cte) != Decision::Inline {
            continue;
        }
        let CteBody::Query(body) = &cte.body else {
            continue;
        };
        let simple_select = matches!(&body.body, QueryBody::Select(s) if
            s.from.is_empty()
            || (allow_from
                && !s.has_aggs
                && !s.has_windows
                && !s.has_target_srfs
                && s.having.is_none()
                && s.group_by.exprs.is_empty()
                && s.group_by.sets.is_none()
                && matches!(s.distinct, pgarbor_sql::ir::DistinctSpec::None)
                && body.order_by.is_empty()
                && body.limit.is_none()
                && body.offset.is_none()
                && body.locking.is_empty()));
        if !simple_select || !body.ctes.is_empty() || reads_outer(body) || has_cte_ref(body) {
            continue;
        }
        let target = out.get_or_insert_with(|| sel.clone());
        target.range_table[idx].kind = RangeKind::Subquery { query: Box::new(body.as_ref().clone()) };
    }
    out
}

fn has_cte_ref(q: &BoundQuery) -> bool {
    if let QueryBody::Select(sel) = &q.body {
        if sel.range_table.iter().any(|rte| matches!(rte.kind, RangeKind::Cte { .. })) {
            return true;
        }
    }
    child_queries(q).into_iter().any(has_cte_ref)
}

// ---------------------------------------------------------------------------------------------
// Bodies
// ---------------------------------------------------------------------------------------------

/// Plan the body of a materialized CTE into its reserved slot `id`.
fn plan_cte_body(st: &mut PlannerState, cte: &BoundCte, id: u32) -> Result<CteDef> {
    st.unscanned.extend(cte.requires.iter().cloned());
    let mut body = match &cte.body {
        CteBody::Modify(stmt) => {
            let (node, _kind) = build_dml::plan_dml_statement(st, stmt)?;
            CteBodyPlan::Modify(node)
        }
        CteBody::Query(q) if cte.recursive => plan_recursive_body(st, q, id)?,
        CteBody::Query(q) => CteBodyPlan::Query(planner::plan_query_node(st, q)?),
    };
    let mut corr = Correlation::default();
    match &mut body {
        CteBodyPlan::Query(node) | CteBodyPlan::Modify(node) => correlate_body(st, node, &mut corr)?,
        CteBodyPlan::Recursive { non_recursive, recursive, .. } => {
            correlate_body(st, non_recursive, &mut corr)?;
            correlate_body(st, recursive, &mut corr)?;
        }
    }
    if !corr.args.is_empty() {
        // `args` are in terms of the level around the one that owns the WITH list.
        for arg in &mut corr.args {
            if let ExprKind::Column(c) = &mut arg.kind {
                c.levels_up += 1;
            }
        }
        st.cte_binds.push(CteBind { cte_id: id, params: corr.args });
    }
    // The queries of a WITH list run as initplans of its level.
    st.initplan_cost += crate::initplans::cte_estimate(&body).total_cost;
    Ok(CteDef {
        id,
        name: cte.name.clone(),
        body,
        columns: cte.columns.iter().map(out_col).collect(),
        materialize: true,
    })
}

/// `WITH RECURSIVE` body: `non_recursive UNION [ALL] recursive`.
fn plan_recursive_body(st: &mut PlannerState, q: &BoundQuery, id: u32) -> Result<CteBodyPlan> {
    if !q.order_by.is_empty() {
        return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "ORDER BY in a recursive query is not implemented"));
    }
    if q.offset.is_some() {
        return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "OFFSET in a recursive query is not implemented"));
    }
    if q.limit.is_some() {
        return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "LIMIT in a recursive query is not implemented"));
    }
    if !q.locking.is_empty() {
        return Err(PgError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            "FOR UPDATE/SHARE in a recursive query is not implemented",
        ));
    }
    let so = match &q.body {
        QueryBody::SetOp(so) if so.op == SetOpKind::Union => so,
        _ => return Err(PgError::internal("recursive CTE body must be a UNION")),
    };
    let non_recursive = planner::plan_query_node(st, &so.left)?;
    st.recursion_seeds.insert(id, non_recursive.est.rows);
    let recursive = planner::plan_query_node(st, &so.right)?;
    validate_recursive_union(st, id, so.all, &so.types, &so.collations, &non_recursive, &recursive)?;
    Ok(CteBodyPlan::Recursive { non_recursive, recursive, union_all: so.all, collations: so.collations.clone() })
}

/// Validate a recursive UNION and compute PG's recursive-union plan shape via `optimizer::prepunion`
/// (`generate_recursion_path`).
fn validate_recursive_union(
    st: &PlannerState,
    id: u32,
    all: bool,
    types: &[TypeId],
    collations: &[pgarbor_common::Oid],
    non_recursive: &PlanNode,
    recursive: &PlanNode,
) -> Result<()> {
    let col_collations: Vec<pgarbor_common::Oid> = collations.iter().copied().chain(std::iter::repeat(0)).take(types.len()).collect();
    let hashable = all || crate::optimizer::prepunion::check_types_hashable(st, types)?;
    let group_clauses = if all {
        Vec::new()
    } else {
        types
            .iter()
            .map(|ty| {
                let col_hashable = if matches!(ty.oid, oids::RECORD | oids::RECORD_ARRAY) {
                    true
                } else {
                    hashable
                };
                crate::optimizer::prepunion::SortGroupClause {
                    tle_sort_group_ref: 0,
                    eqop: 0,
                    sortop: 0,
                    nulls_first: false,
                    hashable: col_hashable,
                }
            })
            .collect()
    };
    let mk_subquery = |rtindex: u32, node: &PlanNode| {
        let tlist: Vec<crate::optimizer::prepunion::SetOpTargetEntry> = types
            .iter()
            .zip(&col_collations)
            .enumerate()
            .map(|(i, (&ty, &coll))| {
                let name = node.out.get(i).map(|c| c.name.clone()).unwrap_or_default();
                crate::optimizer::prepunion::SetOpTargetEntry {
                    expr: BoundExpr::column(0, rtindex, (i + 1) as i16, ty).collated(coll),
                    resno: (i + 1) as i16,
                    resname: name,
                    ressortgroupref: 0,
                    resjunk: false,
                }
            })
            .collect();
        let path = crate::optimizer::prepunion::SetOpPath {
            kind: crate::optimizer::prepunion::SetOpPathKind::LeafPlaceholder { rtindex },
            cost: crate::scan_cost::Cost { startup: node.est.startup_cost, total: node.est.total_cost },
            rows: node.est.rows,
            width: f64::from(node.est.width),
            disabled_nodes: 0,
            pathkeys: Vec::new(),
            parallel_safe: false,
            parallel_workers: 0,
        };
        crate::optimizer::prepunion::SetOpSubquery {
            processed_tlist: tlist.clone(),
            parse_target_list: tlist,
            has_grouping_or_distinct: false,
            consider_parallel: false,
            has_lateral_refs: false,
            limit_tuples: -1.0,
            setop_pathkeys: Vec::new(),
            paths: vec![path.clone()],
            partial_paths: Vec::new(),
            cheapest_total_path: Some(path),
            estimated_groups: Some(node.est.rows),
        }
    };
    let subqueries = vec![None, Some(mk_subquery(1, non_recursive)), Some(mk_subquery(2, recursive))];
    let op = crate::optimizer::prepunion::SetOperationStmt {
        op: crate::optimizer::prepunion::SetOpKind::Union,
        all,
        larg: crate::optimizer::prepunion::SetOpTree::Leaf(1),
        rarg: crate::optimizer::prepunion::SetOpTree::Leaf(2),
        col_types: types.to_vec(),
        col_collations,
        group_clauses,
    };
    let mut root = crate::optimizer::prepunion::SetOpRoot {
        st,
        topop: &op,
        has_recursion: true,
        wt_param_id: id as i32,
        tuple_fraction: 0.0,
        has_outer_plan_params: false,
        query_pathkeys: Vec::new(),
        non_recursive_path: None,
        processed_tlist: Vec::new(),
        subqueries,
        plan_leaf: None,
        coerce_expr: None,
        estimate_groups: None,
    };
    let _ = crate::optimizer::prepunion::plan_set_operations(&mut root)?;
    Ok(())
}

/// Placeholder for a reserved slot until its body is planned.
fn placeholder(id: u32, name: &str) -> CteDef {
    CteDef {
        id,
        name: name.to_string(),
        body: CteBodyPlan::Query(PlanNode::new(NodeKind::Append(AppendNode::default()), Vec::new())),
        columns: Vec::new(),
        materialize: true,
    }
}

// ---------------------------------------------------------------------------------------------
// Decisions (PG `SS_process_ctes`)
// ---------------------------------------------------------------------------------------------

fn decisions(ctes: &[BoundCte]) -> Vec<Decision> {
    ctes.iter().map(decide).collect()
}

fn decide(cte: &BoundCte) -> Decision {
    match &cte.body {
        CteBody::Modify(_) => Decision::Materialize,
        CteBody::Query(q) => {
            if cte.ref_count == 0 {
                return Decision::Skip;
            }
            if cte.recursive {
                return Decision::Materialize;
            }
            let wanted = match cte.materialized {
                Some(true) => false,
                Some(false) => true,
                None => cte.ref_count == 1,
            };
            let inlinable = wanted
                && !contain_dml(q)
                && (cte.ref_count <= 1 || !outer_selfref(q, 1))
                && !contain_volatile(q);
            if inlinable {
                Decision::Inline
            } else {
                Decision::Materialize
            }
        }
    }
}

/// Number of materialized CTEs before `index` (their rank gives the offset from the block base).
fn rank_before(decs: &[Decision], index: usize) -> Result<u32> {
    let n = decs.iter().take(index).filter(|d| **d == Decision::Materialize).count();
    u32::try_from(n).map_err(|_| PgError::internal("too many CTEs in one WITH list"))
}

fn next_cte_id(st: &PlannerState) -> Result<u32> {
    u32::try_from(st.ctes.len()).map_err(|_| PgError::internal("too many CTEs"))
}

fn out_col(c: &OutputColumn) -> OutCol {
    OutCol { name: c.name.clone(), ty: c.ty }
}

// ---------------------------------------------------------------------------------------------
// Tree analysis (PG `contain_dml`, `contain_outer_selfref`, `contain_volatile_functions`)
// ---------------------------------------------------------------------------------------------

/// Expression roots owned by one query block: target list, quals, window clauses, VALUES rows,
/// function arguments, join conditions and LIMIT/OFFSET. Sub-queries are reached via [`child_queries`].
fn block_exprs(q: &BoundQuery) -> Vec<&BoundExpr> {
    let mut out: Vec<&BoundExpr> = Vec::new();
    match &q.body {
        QueryBody::Values(v) => {
            for row in &v.rows {
                out.extend(row.iter());
            }
        }
        QueryBody::Select(sel) => {
            for rte in &sel.range_table {
                match &rte.kind {
                    RangeKind::Function { funcs, .. } => out.extend(funcs.iter().map(|f| &f.expr)),
                    RangeKind::Relation { sample, .. } => out.extend(sample.iter().flat_map(|s| s.exprs())),
                    RangeKind::Values { values } => {
                        for row in &values.rows {
                            out.extend(row.iter());
                        }
                    }
                    _ => {}
                }
            }
            for item in &sel.from {
                push_from_quals(item, &mut out);
            }
            out.extend(sel.target_list.iter().map(|t| &t.expr));
            out.extend(sel.where_.iter());
            out.extend(sel.having.iter());
            for w in &sel.windows {
                out.extend(w.partition_by.iter());
                out.extend(w.order_by.iter().map(|s| &s.expr));
                push_frame_bound(&w.start, &mut out);
                push_frame_bound(&w.end, &mut out);
            }
        }
        QueryBody::SetOp(_) => {}
    }
    out.extend(q.limit.iter());
    out.extend(q.offset.iter());
    out
}

fn push_from_quals<'a>(item: &'a FromItem, out: &mut Vec<&'a BoundExpr>) {
    if let FromItem::Join(j) = item {
        out.extend(j.quals.iter());
        push_from_quals(&j.left, out);
        push_from_quals(&j.right, out);
    }
}

fn push_frame_bound<'a>(b: &'a FrameBound, out: &mut Vec<&'a BoundExpr>) {
    match b {
        FrameBound::Preceding(e) | FrameBound::Following(e) => out.push(e),
        FrameBound::UnboundedPreceding | FrameBound::CurrentRow | FrameBound::UnboundedFollowing => {}
    }
}

/// Does `q`, or a query inside it, have a WITH clause?
pub(crate) fn declares_ctes(q: &BoundQuery) -> bool {
    !q.ctes.is_empty() || child_queries(q).into_iter().any(declares_ctes)
}

/// Sub-queries directly nested in one query block: CTE bodies, FROM sub-queries, set-operation
/// children and sub-links in its expressions.
fn child_queries(q: &BoundQuery) -> Vec<&BoundQuery> {
    let mut out: Vec<&BoundQuery> = Vec::new();
    for c in &q.ctes {
        if let CteBody::Query(b) = &c.body {
            out.push(&**b);
        }
    }
    match &q.body {
        QueryBody::Select(sel) => {
            for rte in &sel.range_table {
                if let RangeKind::Subquery { query } = &rte.kind {
                    out.push(&**query);
                }
            }
        }
        QueryBody::SetOp(so) => {
            out.push(&*so.left);
            out.push(&*so.right);
        }
        QueryBody::Values(_) => {}
    }
    for e in block_exprs(q) {
        collect_sublinks(e, &mut out);
    }
    out
}

fn collect_sublinks<'a>(e: &'a BoundExpr, out: &mut Vec<&'a BoundQuery>) {
    e.walk(&mut |x| {
        if let ExprKind::SubLink(s) = &x.kind {
            out.push(&*s.subquery);
        }
        true
    });
}

/// Is there a data-modifying statement (or a locking clause) anywhere in the query tree?
fn contain_dml(q: &BoundQuery) -> bool {
    read_only_violation(q).is_some()
}

/// SQL command name that prevents a SELECT query from running in a read-only SPI cursor.
pub fn read_only_violation(q: &BoundQuery) -> Option<&'static str> {
    use pgarbor_sql::ir::LockStrength;
    if let Some(lock) = q.locking.first() {
        return Some(match lock.strength {
            LockStrength::Update => "SELECT FOR UPDATE",
            LockStrength::NoKeyUpdate => "SELECT FOR NO KEY UPDATE",
            LockStrength::Share => "SELECT FOR SHARE",
            LockStrength::KeyShare => "SELECT FOR KEY SHARE",
        });
    }
    if q.ctes.iter().any(|c| matches!(c.body, CteBody::Modify(_))) {
        return Some("SELECT");
    }
    child_queries(q).into_iter().find_map(read_only_violation)
}

/// Does a single expression call a volatile function or operator? Sub-links are not volatile by
/// themselves; their sub-queries are checked through [`child_queries`].
pub(crate) fn expr_volatile(e: &BoundExpr) -> bool {
    e.any(&mut |x| match &x.kind {
        ExprKind::FuncCall(f) => f.volatility == Volatility::Volatile,
        ExprKind::Op(o) => o.op.volatility == Volatility::Volatile,
        ExprKind::DistinctFrom(d) => d.eq.volatility == Volatility::Volatile,
        ExprKind::NullIf(n) => n.eq.volatility == Volatility::Volatile,
        ExprKind::ScalarArrayOp(s) => s.op.volatility == Volatility::Volatile,
        _ => false,
    })
}

/// PG `contain_volatile_functions` of an expression with the sub-queries in it.
pub(crate) fn calls_volatile(e: &BoundExpr) -> bool {
    let mut queries = Vec::new();
    collect_sublinks(e, &mut queries);
    expr_volatile(e) || queries.into_iter().any(contain_volatile)
}

/// PG `contain_volatile_functions` over the whole query tree.
fn contain_volatile(q: &BoundQuery) -> bool {
    block_exprs(q).into_iter().any(|e| expr_volatile(e)) || child_queries(q).into_iter().any(contain_volatile)
}

/// Whether `q` reads a column of a query around it.
fn reads_outer(q: &BoundQuery) -> bool {
    let mut outer = false;
    // At depth 1 the queries of its own WITH list count as deep as `q`, which is how they are bound.
    let walked = rule_walk::walk_query(&mut q.clone(), 1, &mut |e, depth| {
        if let ExprKind::Column(c) = &e.kind {
            outer |= c.levels_up >= depth;
        }
        Ok(false)
    });
    walked.is_err() || outer
}

/// PG `contain_outer_selfref`: does the query reference a recursive CTE from outside itself?
/// `depth` is the nesting of `q` (1 for the body being tested); a self-reference whose `levels_up`
/// reaches outside the body is an outer self-reference.
fn outer_selfref(q: &BoundQuery, depth: u32) -> bool {
    if let QueryBody::Select(sel) = &q.body {
        let direct = sel.range_table.iter().any(|rte| {
            matches!(rte.kind, RangeKind::Cte { levels_up, recursive_self: true, .. } if levels_up >= depth)
        });
        if direct {
            return true;
        }
    }
    child_queries(q).into_iter().any(|c| outer_selfref(c, depth + 1))
}

// ---------------------------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{PlanContext, PlanOptions};
    use pgarbor_catalog::testing;
    use pgarbor_sql::ir::{BoundSelect, OutputColumn};

    fn empty_query() -> BoundQuery {
        BoundQuery {
            ctes: Vec::new(),
            body: QueryBody::Select(Box::new(BoundSelect::empty())),
            output: Vec::new(),
            order_by: Vec::new(),
            limit: None,
            offset: None,
            limit_with_ties: false,
            limit_all: false,
            locking: Vec::new(),
        }
    }

    fn query_cte(ref_count: u32, materialized: Option<bool>) -> BoundCte {
        BoundCte {
            search_cycle: None,
            aliases: 0,
            requires: Vec::new(),
            name: "c".to_string(),
            columns: Vec::<OutputColumn>::new(),
            body: CteBody::Query(std::sync::Arc::new(empty_query())),
            recursive: false,
            materialized,
            ref_count,
        }
    }

    #[test]
    fn single_reference_is_inlined() {
        assert_eq!(decide(&query_cte(1, None)), Decision::Inline);
    }

    #[test]
    fn two_references_are_materialized() {
        assert_eq!(decide(&query_cte(2, None)), Decision::Materialize);
    }

    #[test]
    fn unreferenced_select_is_dropped() {
        assert_eq!(decide(&query_cte(0, None)), Decision::Skip);
        assert_eq!(decide(&query_cte(0, Some(true))), Decision::Skip);
    }

    #[test]
    fn materialized_hint_forces_cte_def() {
        assert_eq!(decide(&query_cte(1, Some(true))), Decision::Materialize);
    }

    #[test]
    fn not_materialized_inlines_every_reference() {
        assert_eq!(decide(&query_cte(2, Some(false))), Decision::Inline);
        assert_eq!(decide(&query_cte(5, Some(false))), Decision::Inline);
    }

    #[test]
    fn recursive_cte_is_materialized() {
        let mut c = query_cte(2, None);
        c.recursive = true;
        assert_eq!(decide(&c), Decision::Materialize);
    }

    #[test]
    fn plain_query_has_no_dml_volatility_or_selfref() {
        let q = empty_query();
        assert!(!contain_dml(&q));
        assert!(!contain_volatile(&q));
        assert!(!outer_selfref(&q, 1));
    }

    #[test]
    fn locking_clause_counts_as_dml() {
        let mut q = empty_query();
        q.locking.push(pgarbor_sql::ir::LockingClause {
            strength: pgarbor_sql::ir::LockStrength::Update,
            wait: pgarbor_sql::ir::LockWait::Block,
            of: Vec::new(),
        });
        assert!(contain_dml(&q));
        assert_eq!(decide(&BoundCte { body: CteBody::Query(std::sync::Arc::new(q)), ..query_cte(1, None) }), Decision::Materialize);
    }

    #[test]
    fn rank_handles_more_than_thirty_two_scopes() {
        // CTE scope snapshots replaced the old fixed 32-key scratch map.
        let decisions = vec![Decision::Materialize; 64];
        assert_eq!(rank_before(&decisions, 64).expect("rank"), 64);
    }

    #[test]
    fn rank_counts_only_materialized_predecessors() {
        let decs = vec![Decision::Inline, Decision::Materialize, Decision::Skip, Decision::Materialize];
        assert_eq!(rank_before(&decs, 0).ok(), Some(0));
        assert_eq!(rank_before(&decs, 1).ok(), Some(0));
        assert_eq!(rank_before(&decs, 3).ok(), Some(1));
    }

    /// Needs PLN-13 (`planner::plan_query_node`) for the materialized body.
    #[test]
    fn two_references_register_one_cte_def() -> Result<()> {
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
        let mut st = PlannerState::new(&ctx);
        register_ctes(&mut st, &[query_cte(2, None)])?;
        assert_eq!(st.ctes.len(), 1);
        assert_eq!(st.ctes[0].id, 0);
        assert!(matches!(st.ctes[0].body, CteBodyPlan::Query(_)));
        unregister_ctes(&mut st);
        assert!(st.cte_scopes.is_empty());
        Ok(())
    }

    /// Needs PLN-01 (`build::build_query`) for the inlined body.
    #[test]
    fn single_reference_is_inlined_without_cte_def() -> Result<()> {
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
        let mut st = PlannerState::new(&ctx);
        register_ctes(&mut st, &[query_cte(1, None)])?;
        assert!(st.ctes.is_empty());
        let (source, columns) = plan_cte_reference(&mut st, &RangeKind::Cte { cte_index: 0, levels_up: 0, recursive_self: false, collations: Vec::new(), frame: 0 })?;
        assert!(matches!(source, ScanSource::Subquery(_)));
        assert!(columns.is_empty());
        unregister_ctes(&mut st);
        Ok(())
    }
}
