//! Final expression translation: bind-time -> executable (PLN-14, sonnet). PG reference:
//! `optimizer/plan/setrefs.c` (`set_plan_references`, `set_plan_refs`, `set_upper_references`,
//! `set_join_references`, `fix_join_expr`, `fix_upper_expr`, `search_indexed_tlist_for_var`,
//! `search_indexed_tlist_for_non_var`, `build_tlist_index`).
//!
//! `finalize(plan)` walks the tree top-down (the root first, then children with their own `vars`) and
//! rewrites every expression stored in a node so it only contains executable forms (see `plan.rs` module
//! docs). The contract between planner and `setrefs` is the `PlanNode::vars` list: for each node, the
//! bind-time expression producing each output slot.
//!
//! ## Rules per node
//! * **Scans** (`SeqScan`, `IndexScan`, `VirtualScan`, `FunctionScan`, `ValuesScan`, `CteScan`,
//!   `WorkTableScan`): the scan's quals and other expressions are translated against the scan's OWN `vars`
//!   (the bind-time expressions it produces, `Column{0, rt_index, attnum}` in its own query level's terms),
//!   exactly like any other node translates against its child's vars: `Column` equal to `vars[i]` ->
//!   `InputRef(i)`. Scan nodes carry no rt_index: rt indexes restart in every sub-query, CTE and sub-plan
//!   and self-joins reuse one table OID, so NEVER key anything by rt_index across nodes. Whole-row
//!   `attnum 0` -> `Row` of the scan's column `InputRef`s; `tableoid` -> constant table OID; other system
//!   columns 0A000. `narrow` has set the `needed` masks before.
//! * **Project/ProjectSet/Filter/Sort/Limit/Distinct/Aggregate(input exprs)/WindowAgg/Materialize/LockRows/
//!   ModifyTable input exprs**: each `Column` or non-trivial subtree equal (`PartialEq`, ignoring
//!   `ColumnRef::pos`) to `child.vars[i]` becomes `InputRef(i)` (search the WHOLE subtree first, then
//!   recurse into children if no match - `search_indexed_tlist_for_non_var`), so shared subexpressions
//!   already computed by a lower node (grouping expressions, aggregates, window functions, SRF outputs) are
//!   referenced, not recomputed. A `Column` with no match in the child's vars is an internal error
//!   (XX000 `variable not found in subplan target list`).
//! * **Joins**: expressions over `outer ++ inner`: search the outer child's vars (slot `i`) then the inner
//!   child's vars (slot `outer.width() + i`). Join keys (`outer_keys`/`left_keys`) are translated against
//!   their own child only. `NestedLoop::inner_params` are translated against the OUTER child; inside the
//!   inner subtree `OuterRef{levels_up: 0, index}` is already in place (created by the join planner).
//! * **Aggregate**: `group_keys`, `aggs[*].args/filter/order_by/direct_args` against the input;
//!   `having` against the OUTPUT (`group_keys ++ aggs`): `Aggref` -> `InputRef(n_keys + k)` by structural
//!   match with the corresponding `AggCall`'s source `Aggref` (kept in `vars`); a group-key subexpression ->
//!   `InputRef(i)`. `Grouping{args}` -> `Grouping{args, mask_slot: Some(n_keys + n_aggs)}`.
//! * **WindowAgg**: partition/order/args/frame offsets against the input; the parent Project's
//!   `WindowFunc` -> `InputRef(input.width() + k)`.
//! * **Sub-plans**: `SubPlanRef::test` against the evaluating node's input; `SubPlanRef::args` are
//!   translated like any expression of that node; the `SubPlanDef.plan` trees are finalized
//!   independently with their own `vars` (their `OuterRef`s were created by `subplan`).
//! * **ModifyTable**: translate `insert.defaults/generated`, `update.assignments/generated`, `checks`
//!   (over the NEW row layout documented in `plan.rs`), `returning` (RETURNING input row layout),
//!   `ConflictPlanAction` expressions (existing ++ excluded layout).
//! * `Param`, `Const`, `OuterRef`, `SqlValue`, `CaseTestValue`, `SetToDefault` (error if left) unchanged.
//! * **Pass-through projections** (planner.rs sub-query boundaries): a `Project` whose translated `exprs`
//!   are exactly `InputRef(0)..InputRef(n-1)` with `n == child.width()` is removed (replaced by its child,
//!   keeping the Project's `out` names and `est`); do this bottom-up AFTER translating the node and its
//!   children so that parents' `InputRef` slots (which refer to the Project's slots) stay valid.
//!
//! After translation clear every `PlanNode::vars`/`ordering` (set to empty, `level` to 0). Also re-derive each node's `out` types from the translated expressions when
//! the planner left them empty (`Project`, `Aggregate`, `WindowAgg`).
//!
//! Postconditions asserted in debug builds: no `Column`/`SubLink`/`Aggref`/`WindowFunc` anywhere in
//! `Plan` (use `BoundExpr::any`); `Grouping` only with `mask_slot: Some`.
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_sql::ir::{BoundExpr, CaseArm, CaseExpr, ColumnRef, ExprKind, FrameBound, GroupingExpr, NullTest, RowExpr};
use pgarbor_types::{Datum, TypeEnv, TypeId};

use crate::agg::grouping_mask;
use crate::plan::{
    AggregateNode, AppendNode, CteBodyPlan, NodeKind, OutCol, Plan, PlanNode, ProjectNode, TableRef,
};

/// Convert all expressions of `plan` (root, sub-plans and CTE bodies) to executable form.
pub fn finalize(plan: &mut Plan) -> Result<()> {
    fix_root(&mut plan.root)?;
    for sp in plan.subplans.iter_mut() {
        fix_root(&mut sp.plan)?;
    }
    for cte in plan.ctes.iter_mut() {
        match &mut cte.body {
            CteBodyPlan::Query(n) | CteBodyPlan::Modify(n) => fix_root(n)?,
            CteBodyPlan::Recursive { non_recursive, recursive, .. } => {
                fix_root(non_recursive)?;
                fix_root(recursive)?;
            }
        }
    }
    verify_executable(plan)
}

/// A row of a named composite type that no cast made (a whole-row reference) is a value of the type as it was
/// when the query started, not as a command nested in it leaves it (PG takes the tuple descriptor at executor
/// startup): its version is fixed here.
pub(crate) fn stamp_rows(plan: &mut Plan, env: &dyn TypeEnv) -> Result<()> {
    fn expr(e: &mut BoundExpr, env: &dyn TypeEnv) {
        if let ExprKind::Row(row) = &mut e.kind
            && row.version.is_none() {
                // Only a row with a field for each attribute has the layout the version describes.
                row.version = env.row_version(e.ty.oid, usize::MAX).filter(|now| now.natts == row.args.len()).map(|now| now.version);
            }
        e.for_each_child_mut(&mut |child| expr(child, env));
    }
    fn node(n: &mut PlanNode, env: &dyn TypeEnv) -> Result<()> {
        pgarbor_common::stack::check()?;
        for_each_expr_mut(&mut n.kind, &mut |e, _| {
            expr(e, env);
            Ok(())
        })?;
        n.children_mut().into_iter().try_for_each(|child| node(child, env))
    }
    node(&mut plan.root, env)?;
    for sp in plan.subplans.iter_mut() {
        node(&mut sp.plan, env)?;
    }
    for cte in plan.ctes.iter_mut() {
        match &mut cte.body {
            CteBodyPlan::Query(n) | CteBodyPlan::Modify(n) => node(n, env)?,
            CteBodyPlan::Recursive { non_recursive, recursive, .. } => {
                node(non_recursive, env)?;
                node(recursive, env)?;
            }
        }
    }
    Ok(())
}

/// Check the executable-form postconditions (module docs); returns XX000 describing the first offending
/// node. Used by tests and `debug_assert`s.
pub fn verify_executable(plan: &Plan) -> Result<()> {
    verify_tree(&plan.root)?;
    for sp in &plan.subplans {
        verify_tree(&sp.plan)?;
    }
    for cte in &plan.ctes {
        match &cte.body {
            CteBodyPlan::Query(n) | CteBodyPlan::Modify(n) => verify_tree(n)?,
            CteBodyPlan::Recursive { non_recursive, recursive, .. } => {
                verify_tree(non_recursive)?;
                verify_tree(recursive)?;
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Translation context
// ---------------------------------------------------------------------------------------------

/// How `GROUPING(...)` in an expression evaluated over a node's input is executed (PG
/// `set_upper_references`: the grouping mask is an extra Agg output column).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GroupingMode {
    /// No aggregate below: GROUPING is not allowed here.
    Absent,
    /// Aggregate without grouping sets: no mask column exists; every argument is grouped, so the
    /// result is always 0 (PG `GROUPING` semantics for a single grouping set).
    Zero,
    /// Aggregate with grouping sets: the mask is input slot `n`.
    Slot(u32),
}

/// One row source a set of bind-time expressions is matched against.
#[derive(Clone, Copy)]
struct Side<'a> {
    /// Bind-time expression producing each slot of this source (`PlanNode::vars`).
    vars: &'a [BoundExpr],
    /// Slot offset of this source inside the row the expressions are evaluated over.
    offset: u32,
}

/// Owned description of a scan's table, used for whole-row and `tableoid` references.
struct ScanCol {
    ty: TypeId,
    name: String,
}

struct ScanInfo {
    oid: Oid,
    cols: Vec<ScanCol>,
}

impl ScanInfo {
    /// Whole-row reference `t` = `ROW(col1, ..)` over the live (non-dropped) slots of the scan row.
    fn whole_row(&self, ty: TypeId) -> BoundExpr {
        let mut args = Vec::with_capacity(self.cols.len());
        let mut names = Vec::with_capacity(self.cols.len());
        for (i, col) in self.cols.iter().enumerate() {
            if col.ty.oid == 0 {
                // Composite Datum fields keep physical attribute positions, including dropped slots.
                args.push(BoundExpr::null(TypeId::TEXT));
                names.push(col.name.clone());
                continue;
            }
            args.push(BoundExpr::input_ref(i as u32, col.ty));
            names.push(col.name.clone());
        }
        BoundExpr::new(ExprKind::Row(Box::new(RowExpr { args, names, explicit_cast: false, join_alias: None, version: None })), ty)
    }
}

fn scan_info(table: &TableRef, out: &[OutCol]) -> ScanInfo {
    let cols = table
        .col_types
        .iter()
        .enumerate()
        .map(|(i, ty)| ScanCol {
            ty: *ty,
            name: out.get(i).map(|o| o.name.clone()).unwrap_or_else(|| format!("f{}", i + 1)),
        })
        .collect();
    ScanInfo { oid: table.oid, cols }
}

/// Matching context for one group of expressions.
struct Ctx<'a> {
    /// Searched in order; offsets make the concatenation `outer ++ inner` of joins.
    sides: Vec<Side<'a>>,
    grouping: GroupingMode,
    /// Set only for a scan's own quals: enables whole-row and `tableoid` resolution.
    scan: Option<&'a ScanInfo>,
}

impl<'a> Ctx<'a> {
    fn empty() -> Ctx<'a> {
        Ctx { sides: Vec::new(), grouping: GroupingMode::Absent, scan: None }
    }

    /// Slot of the first source whose vars structurally equal `e` (`PartialEq`, ignoring positions).
    fn lookup(&self, e: &BoundExpr) -> Option<u32> {
        for side in &self.sides {
            if let Some(i) = side.vars.iter().position(|v| v == e) {
                return Some(side.offset + i as u32);
            }
        }
        None
    }
}

/// Which row an expression slot of a node is evaluated over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Scope {
    /// The node's own output row (scan quals, HAVING).
    Own,
    /// The child row (or `outer ++ inner` for joins).
    Input,
    /// The outer child alone (join keys, NestedLoop parameters).
    Outer,
    /// The inner child alone (join keys).
    Inner,
    /// No input row (Result, VALUES cells, function arguments, LIMIT, frame offsets, DML pre-rewritten).
    NoRow,
}

struct Scopes<'a> {
    own: Ctx<'a>,
    input: Ctx<'a>,
    outer: Ctx<'a>,
    inner: Ctx<'a>,
    no_row: Ctx<'a>,
}

impl<'a> Scopes<'a> {
    fn get(&self, s: Scope) -> &Ctx<'a> {
        match s {
            Scope::Own => &self.own,
            Scope::Input => &self.input,
            Scope::Outer => &self.outer,
            Scope::Inner => &self.inner,
            Scope::NoRow => &self.no_row,
        }
    }
}

fn aggregate_mode(a: &AggregateNode) -> GroupingMode {
    match &a.grouping_sets {
        Some(_) => GroupingMode::Slot((a.group_keys.len() + a.aggs.len()) as u32),
        None => GroupingMode::Zero,
    }
}

/// Grouping mode of the expressions evaluated over `node`'s output: found through slot-preserving
/// nodes down to an Aggregate.
fn grouping_mode(node: &PlanNode) -> GroupingMode {
    match &node.kind {
        // A projection puts the mask where its var is ([`mode_of`]).
        NodeKind::Project(n) if grouping_mode(&n.input) == GroupingMode::Zero => GroupingMode::Zero,
        NodeKind::Aggregate(a) => aggregate_mode(a),
        NodeKind::Filter(n) => grouping_mode(&n.input),
        NodeKind::Sort(n) => grouping_mode(&n.input),
        NodeKind::Limit(n) => grouping_mode(&n.input),
        NodeKind::Distinct(n) => grouping_mode(&n.input),
        NodeKind::Materialize(n) => grouping_mode(&n.input),
        NodeKind::LockRows(n) => grouping_mode(&n.input),
        NodeKind::BindCtes(n) => grouping_mode(&n.input),
        NodeKind::WindowAgg(n) => grouping_mode(&n.input),
        NodeKind::Gather(n) => grouping_mode(&n.input),
        _ => GroupingMode::Absent,
    }
}

/// `mode` of a row whose columns are `vars`: the mask column is where its var is.
fn mode_of(vars: &[BoundExpr], mode: GroupingMode) -> GroupingMode {
    let mask = grouping_mask();
    vars.iter().position(|v| *v == mask).map_or(mode, |slot| GroupingMode::Slot(slot as u32))
}

// ---------------------------------------------------------------------------------------------
// Expression translation
// ---------------------------------------------------------------------------------------------

/// Translate one expression: every subtree equal to a source var becomes `InputRef`, top-down
/// (PG `search_indexed_tlist_for_non_var` / `fix_join_expr`), then collapse redundant
/// `CASE WHEN (x IS NOT DISTINCT FROM NULL) THEN NULL ELSE x END` wrappers bottom-up.
fn translate(e: BoundExpr, ctx: &Ctx<'_>) -> Result<BoundExpr> {
    let translated = e.transform_down(&mut |n| translate_step(n, ctx))?;
    translated.transform(&mut |n| Ok(unwrap_redundant_null_case(n)))
}

/// Collapse `CASE WHEN (x IS NOT DISTINCT FROM NULL) THEN NULL ELSE x END` (with scalar,
/// non-row-semantics null test and matching type) to `x`, since both branches yield `x`.
fn unwrap_redundant_null_case(node: BoundExpr) -> BoundExpr {
    let ExprKind::Case(case) = &node.kind else { return node };
    if case.arg.is_some() || case.arms.len() != 1 {
        return node;
    }
    let Some(default) = case.default.as_deref() else { return node };
    let arm = &case.arms[0];
    let is_null_result = matches!(&arm.result.kind, ExprKind::Const(Datum::Null));
    let ExprKind::NullTest(nt) = &arm.cond.kind else { return node };
    if is_null_result && nt.is_null && !nt.row_semantics && default.ty == node.ty && nt.arg == *default {
        return default.clone();
    }
    node
}

fn translate_step(node: BoundExpr, ctx: &Ctx<'_>) -> Result<(BoundExpr, bool)> {
    let node = unwrap_redundant_null_case(node);
    if let Some(slot) = ctx.lookup(&node) {
        let ty = node.ty;
        return Ok((BoundExpr::new(ExprKind::InputRef(slot), ty), false));
    }
    let ty = node.ty;
    let descend = match &node.kind {
        ExprKind::Column(c) => {
            let c = *c;
            return Ok((resolve_column(c, ty, ctx)?, false));
        }
        ExprKind::Grouping(g) => {
            let args = g.args.clone();
            let exprs = g.exprs.clone();
            return Ok((grouping_expr(args, exprs, ctx)?, false));
        }
        ExprKind::SetToDefault { .. } => {
            return Err(PgError::new(SqlState::SYNTAX_ERROR, "DEFAULT is not allowed in this context"));
        }
        ExprKind::SubLink(_) => {
            return Err(PgError::internal("sub-link was not converted to a sub-plan"));
        }
        ExprKind::Aggref(_) => {
            return Err(PgError::internal("aggregate function not found in subplan target list"));
        }
        ExprKind::WindowFunc(_) => {
            return Err(PgError::internal("window function not found in subplan target list"));
        }
        ExprKind::Const(_)
        | ExprKind::Param(_)
        | ExprKind::OuterRef(_)
        | ExprKind::InputRef(_)
        | ExprKind::CaseTestValue
        | ExprKind::SqlValue(_) => false,
        _ => true,
    };
    Ok((node, descend))
}

/// A column that is not a var of the context: whole-row and `tableoid` of a scan's own quals, else
/// the internal error of PG `set_plan_refs` (`variable not found in subplan target list`).
fn resolve_column(c: ColumnRef, ty: TypeId, ctx: &Ctx<'_>) -> Result<BoundExpr> {
    // The row identity `CURRENT OF` compares: the slot after the table's columns, which the scan of an
    // UPDATE or DELETE target always has.
    if c.attnum == crate::planner::ROWID_ATTNUM && c.levels_up == 0
        && let Some(info) = ctx.scan {
            return Ok(BoundExpr::input_ref(info.cols.len() as u32, ty));
        }
    if c.attnum < 0 && c.attnum != -6 {
        return Err(PgError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            format!("system column \"{}\" is not supported", system_column_name(c.attnum)),
        ));
    }
    if c.levels_up == 0
        && let Some(info) = ctx.scan {
            if c.attnum == 0 {
                return Ok(info.whole_row(ty));
            }
            if c.attnum == -6 {
                return Ok(BoundExpr::constant(Datum::Oid(info.oid), ty));
            }
        }
    if c.levels_up == 0 && c.attnum == 0
        && let Some(row) = whole_row_from_sides(c, ty, ctx) {
            return Ok(row);
        }
    Err(PgError::internal("variable not found in subplan target list"))
}

/// Whole-row reference above the scan: `ROW(col1, ..)` over the slots of the row source that
/// produce `Column{rt_index, 1..n}` (PG expands whole-row vars into a `RowExpr` of the base vars
/// during planning). Dropped columns (type oid 0) are skipped. `None` if no column of the
/// range entry is present.
fn whole_row_from_sides(c: ColumnRef, ty: TypeId, ctx: &Ctx<'_>) -> Option<BoundExpr> {
    let mut cols: Vec<(i16, u32, TypeId)> = Vec::new();
    let mut identity = None;
    for side in &ctx.sides {
        for (i, v) in side.vars.iter().enumerate() {
            if let ExprKind::Column(vc) = &v.kind {
                if vc.levels_up == 0 && vc.rt_index == c.rt_index && vc.attnum == -6 {
                    identity = Some(BoundExpr::input_ref(side.offset + i as u32, v.ty));
                }
                if vc.levels_up == 0 && vc.rt_index == c.rt_index && vc.attnum > 0 {
                    cols.push((vc.attnum, side.offset + i as u32, v.ty));
                }
            }
        }
    }
    if cols.is_empty() && identity.is_none() {
        return None;
    }
    cols.sort_by_key(|(attnum, _, _)| *attnum);
    cols.dedup_by_key(|(attnum, _, _)| *attnum);
    let args: Vec<BoundExpr> = cols.iter().map(|(_, slot, cty)| {
        if cty.oid == 0 { BoundExpr::null(TypeId::TEXT) } else { BoundExpr::input_ref(*slot, *cty) }
    }).collect();
    let names: Vec<String> = (1..=args.len()).map(|i| format!("f{i}")).collect();
    let row = BoundExpr::new(ExprKind::Row(Box::new(RowExpr { args, names, explicit_cast: false, join_alias: None, version: None })), ty);
    Some(match identity {
        Some(arg) => BoundExpr::new(ExprKind::Case(Box::new(CaseExpr {
            arg: None,
            arms: vec![CaseArm {
                cond: BoundExpr::new(ExprKind::NullTest(Box::new(NullTest { arg, is_null: true, row_semantics: false })), TypeId::BOOL),
                result: BoundExpr::null(ty),
            }],
            default: Some(Box::new(row)),
        })), ty),
        None => row,
    })
}

fn system_column_name(attnum: i16) -> &'static str {
    match attnum {
        -1 => "ctid",
        -2 => "xmin",
        -3 => "cmin",
        -4 => "xmax",
        -5 => "cmax",
        -6 => "tableoid",
        crate::planner::ROWID_ATTNUM => "ctid",
        _ => "unknown",
    }
}

/// `GROUPING(args)` evaluated over an aggregate's output (PG `set_upper_references`, `Grouping`).
fn grouping_expr(args: Vec<usize>, exprs: Vec<BoundExpr>, ctx: &Ctx<'_>) -> Result<BoundExpr> {
    match ctx.grouping {
        GroupingMode::Absent => Err(PgError::internal("GROUPING is not allowed in this context")),
        GroupingMode::Zero => Ok(BoundExpr::constant(Datum::Int4(0), TypeId::INT4)),
        GroupingMode::Slot(slot) => Ok(BoundExpr::new(
            ExprKind::Grouping(Box::new(GroupingExpr { args, exprs, mask_slot: Some(slot), levels_up: 0 })),
            TypeId::INT4,
        )),
    }
}

// ---------------------------------------------------------------------------------------------
// Expression enumeration (every expression field of every node kind)
// ---------------------------------------------------------------------------------------------

pub(crate) type ExprFn<'f> = dyn FnMut(&mut BoundExpr, Scope) -> Result<()> + 'f;

fn each_opt(e: &mut Option<BoundExpr>, scope: Scope, f: &mut ExprFn<'_>) -> Result<()> {
    match e {
        Some(x) => f(x, scope),
        None => Ok(()),
    }
}

fn each_vec(v: &mut [BoundExpr], scope: Scope, f: &mut ExprFn<'_>) -> Result<()> {
    for x in v.iter_mut() {
        f(x, scope)?;
    }
    Ok(())
}

fn frame_bound_mut(b: &mut FrameBound, f: &mut ExprFn<'_>) -> Result<()> {
    match b {
        FrameBound::Preceding(e) | FrameBound::Following(e) => f(e, Scope::NoRow),
        FrameBound::UnboundedPreceding | FrameBound::CurrentRow | FrameBound::UnboundedFollowing => Ok(()),
    }
}

#[path = "setrefs_exprs.rs"]
mod setrefs_exprs;
pub(crate) use self::setrefs_exprs::{collect_exprs, ensure_out, for_each_expr_mut, note_function_deps};
use self::setrefs_exprs::fix_node;

fn fix_root(node: &mut PlanNode) -> Result<()> {
    fix_node(node)?;
    elide_identity_project(node);
    Ok(())
}

/// A `Project` whose expressions are exactly `InputRef(0..n)` over an input of width `n` (the
/// pass-through projections of sub-query boundaries).
fn is_identity_project(node: &PlanNode) -> bool {
    match &node.kind {
        // EXPLAIN shows a node for it.
        NodeKind::Project(p) if p.shown.is_some() => false,
        NodeKind::Project(p) => {
            p.exprs.len() == p.input.width()
                && p.exprs.iter().enumerate().all(|(i, e)| matches!(&e.kind, ExprKind::InputRef(j) if *j as usize == i))
        }
        _ => false,
    }
}

/// Replace an identity projection by its input, keeping the projection's output names and estimate.
fn elide_identity_project(node: &mut PlanNode) {
    if !is_identity_project(node) {
        return;
    }
    let old = std::mem::replace(node, PlanNode::new(NodeKind::Append(AppendNode::default()), Vec::new()));
    let PlanNode { kind, out, est, props, vars, ordering, level, hints } = old;
    match kind {
        NodeKind::Project(p) => {
            let ProjectNode { mut input, .. } = *p;
            input.out = out; input.est = est;
            hints.merge_into(&mut input.hints);
            *node = input;
        }
        other => {
            *node = PlanNode { kind: other, out, est, props, vars, ordering, level, hints };
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Verification
// ---------------------------------------------------------------------------------------------

fn verify_tree(node: &PlanNode) -> Result<()> {
    if !node.vars.is_empty() || !node.ordering.is_empty() {
        return Err(PgError::internal("planner scratch fields left in executable plan node"));
    }
    let mut exprs: Vec<&BoundExpr> = Vec::new();
    collect_exprs(&node.kind, &mut exprs);
    for e in exprs {
        verify_expr(e)?;
    }
    for child in node.children() {
        verify_tree(child)?;
    }
    Ok(())
}

fn verify_expr(e: &BoundExpr) -> Result<()> {
    let bad = e.any(&mut |x| {
        matches!(
            x.kind,
            ExprKind::Column(_)
                | ExprKind::SubLink(_)
                | ExprKind::Aggref(_)
                | ExprKind::WindowFunc(_)
                | ExprKind::SetToDefault { .. }
        )
    });
    if bad {
        return Err(PgError::internal(
            "executable plan still contains a Column, SubLink, Aggref, WindowFunc or DEFAULT expression",
        ));
    }
    let bad_grouping = e.any(&mut |x| matches!(&x.kind, ExprKind::Grouping(g) if g.mask_slot.is_none()));
    if bad_grouping {
        return Err(PgError::internal("GROUPING without a grouping mask slot in executable plan"));
    }
    Ok(())
}

#[cfg(test)]
#[path = "setrefs_tests.rs"]
mod tests;
#[cfg(test)]
#[path = "setrefs_tests_agg.rs"]
mod tests_agg;
