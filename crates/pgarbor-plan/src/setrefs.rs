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
    AggSplit, AggregateNode, AppendNode, ConflictPlanAction, CteBodyPlan, KeyEq, NodeKind, OutCol, Plan, PlanNode,
    ProjectNode, TableRef,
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

/// Visit every expression field of `kind` (exhaustive over `NodeKind`), tagged with the row it is
/// evaluated over. Children nodes are not entered.
pub(crate) fn for_each_expr_mut(kind: &mut NodeKind, f: &mut ExprFn<'_>) -> Result<()> {
    match kind {
        NodeKind::Gather(n) => {
            for k in n.merge.iter_mut() {
                f(&mut k.expr, Scope::Own)?;
            }
        }
        NodeKind::Result(n) => {
            each_vec(&mut n.exprs, Scope::NoRow, f)?;
            each_opt(&mut n.one_time_filter, Scope::NoRow, f)?;
        }
        NodeKind::SeqScan(n) => {
            for e in n.sample.iter_mut().flat_map(|s| s.exprs_mut()) {
                f(e, Scope::NoRow)?;
            }
            if let Some(tid) = &mut n.tid {
                for v in tid.values_mut() {
                    f(v, Scope::NoRow)?;
                }
                each_vec(&mut tid.conds, Scope::Own, f)?;
            }
            each_opt(&mut n.filter, Scope::Own, f)?;
        }
        NodeKind::IndexScan(n) => {
            for k in n.bounds.eq.iter_mut() {
                match k {
                    KeyEq::Value(e) | KeyEq::AnyOf(e) => f(e, Scope::NoRow)?,
                    KeyEq::IsNull => {}
                }
            }
            if let Some(r) = n.bounds.lower.as_mut() {
                f(&mut r.value, Scope::NoRow)?;
            }
            if let Some(r) = n.bounds.upper.as_mut() {
                f(&mut r.value, Scope::NoRow)?;
            }
            if let Some(m) = &mut n.method {
                for value in m.values_mut() {
                    f(value, Scope::NoRow)?;
                }
                each_vec(&mut m.order_by, Scope::Own, f)?;
            }
            each_vec(&mut n.index_cond, Scope::Own, f)?;
            each_opt(&mut n.filter, Scope::Own, f)?;
        }
        NodeKind::BitmapHeapScan(n) => {
            each_vec(&mut n.recheck, Scope::Own, f)?;
            each_opt(&mut n.filter, Scope::Own, f)?;
        }
        NodeKind::BitmapIndexScan(n) => {
            let bounds = n.bounds.iter_mut().flat_map(|b| b.values_mut());
            for value in n.probes.iter_mut().filter_map(|p| p.test.value_mut()).chain(bounds) {
                f(value, Scope::NoRow)?;
            }
            each_vec(&mut n.index_cond, Scope::Own, f)?;
        }
        NodeKind::BitmapAnd(_) | NodeKind::BitmapOr(_) => {}
        NodeKind::ForeignScan(n) => each_opt(&mut n.filter, Scope::Own, f)?,
        NodeKind::VirtualScan(n) => {
            for e in n.sample.iter_mut().flat_map(|s| s.exprs_mut()) {
                f(e, Scope::NoRow)?;
            }
            for (_, e) in n.eq_filters.iter_mut() {
                f(e, Scope::NoRow)?;
            }
            each_opt(&mut n.filter, Scope::Own, f)?;
        }
        NodeKind::ValuesScan(n) => {
            if !n.all_const {
                for row in n.rows.iter_mut() {
                    each_vec(row, Scope::NoRow, f)?;
                }
            }
            each_opt(&mut n.filter, Scope::Own, f)?;
        }
        NodeKind::FunctionScan(n) => {
            for item in n.funcs.iter_mut() {
                f(&mut item.expr, Scope::NoRow)?;
            }
            each_opt(&mut n.filter, Scope::Own, f)?;
        }
        NodeKind::CteScan(n) => each_opt(&mut n.filter, Scope::Own, f)?,
        NodeKind::WorkTableScan(n) => each_opt(&mut n.filter, Scope::Own, f)?,
        NodeKind::TransitionScan(n) => each_opt(&mut n.filter, Scope::Own, f)?,
        NodeKind::Filter(n) => f(&mut n.predicate, Scope::Input)?,
        NodeKind::Project(n) => each_vec(&mut n.exprs, Scope::Input, f)?,
        NodeKind::ProjectSet(n) => each_vec(&mut n.exprs, Scope::Input, f)?,
        // Its parameters are read before there is an input row, and are values from around the level.
        NodeKind::BindCtes(_) => {}
        NodeKind::NestedLoop(n) => {
            each_opt(&mut n.qual, Scope::Input, f)?;
            each_vec(&mut n.inner_params, Scope::Outer, f)?;
        }
        NodeKind::HashJoin(n) => {
            each_vec(&mut n.outer_keys, Scope::Outer, f)?;
            each_vec(&mut n.inner_keys, Scope::Inner, f)?;
            each_opt(&mut n.qual, Scope::Input, f)?;
        }
        NodeKind::MergeJoin(n) => {
            for k in n.left_keys.iter_mut() {
                f(&mut k.expr, Scope::Outer)?;
            }
            for k in n.right_keys.iter_mut() {
                f(&mut k.expr, Scope::Inner)?;
            }
            each_opt(&mut n.qual, Scope::Input, f)?;
        }
        NodeKind::Aggregate(n) => {
            each_vec(&mut n.group_keys, Scope::Input, f)?;
            for a in n.aggs.iter_mut() {
                each_vec(&mut a.args, Scope::Input, f)?;
                each_vec(&mut a.direct_args, Scope::Input, f)?;
                each_opt(&mut a.filter, Scope::Input, f)?;
                for k in a.order_by.iter_mut() {
                    f(&mut k.expr, Scope::Input)?;
                }
            }
            each_opt(&mut n.having, Scope::Own, f)?;
        }
        NodeKind::WindowAgg(n) => {
            each_vec(&mut n.partition_by, Scope::Input, f)?;
            for k in n.order_by.iter_mut() {
                f(&mut k.expr, Scope::Input)?;
            }
            frame_bound_mut(&mut n.frame.start, f)?;
            frame_bound_mut(&mut n.frame.end, f)?;
            for w in n.funcs.iter_mut() {
                each_vec(&mut w.args, Scope::Input, f)?;
                each_opt(&mut w.filter, Scope::Input, f)?;
            }
            each_opt(&mut n.run_condition, Scope::Own, f)?;
            each_opt(&mut n.filter, Scope::Own, f)?;
        }
        NodeKind::Sort(n) => {
            for k in n.keys.iter_mut() {
                f(&mut k.expr, Scope::Input)?;
            }
        }
        NodeKind::Limit(n) => {
            each_opt(&mut n.count, Scope::NoRow, f)?;
            each_opt(&mut n.offset, Scope::NoRow, f)?;
            for k in n.ties_keys.iter_mut() {
                f(&mut k.expr, Scope::Input)?;
            }
        }
        NodeKind::Memoize(n) => each_vec(&mut n.keys, Scope::NoRow, f)?,
        NodeKind::Distinct(_)
        | NodeKind::SetOp(_)
        | NodeKind::Materialize(_)
        | NodeKind::LockRows(_) => {}
        NodeKind::Append(n) => {
            for k in n.merge.iter_mut() {
                f(&mut k.expr, Scope::Own)?;
            }
            if let Some(prune) = &mut n.prune {
                prune.each_expr_mut(&mut |e| f(e, Scope::NoRow))?;
            }
        }
        NodeKind::ModifyTable(n) => {
            // INSERT defaults/generated/ON CONFLICT and CHECK/RETURNING are pre-rewritten by the planner
            // to `InputRef` over the new row (build_dml.rs), so they are translated with no input row.
            if let Some(ins) = n.insert.as_mut() {
                for (_, e) in ins.defaults.iter_mut() {
                    f(e, Scope::NoRow)?;
                }
                for (_, e) in ins.generated.iter_mut() {
                    f(e, Scope::NoRow)?;
                }
                if let Some(conflict) = ins.on_conflict.as_mut()
                    && let ConflictPlanAction::DoUpdate { assignments, where_ } = &mut conflict.action {
                        for (_, e) in assignments.iter_mut() {
                            f(e, Scope::NoRow)?;
                        }
                        each_opt(where_, Scope::NoRow, f)?;
                    }
            }
            if let Some(upd) = n.update.as_mut() {
                for (_, e) in upd.assignments.iter_mut() {
                    f(e, Scope::Input)?;
                }
                for (_, e) in upd.generated.iter_mut() {
                    f(e, Scope::NoRow)?;
                }
            }
            for (_, _, e) in n.target.checks.iter_mut() {
                f(e, Scope::NoRow)?;
            }
            for w in n.target.wco.iter_mut() {
                f(&mut w.expr, Scope::NoRow)?;
            }
            if let Some(mg) = n.merge.as_mut() {
                for a in mg.actions.iter_mut() {
                    each_opt(&mut a.condition, Scope::NoRow, f)?;
                    match &mut a.kind {
                        crate::plan::MergePlanActionKind::Update(u) => {
                            for (_, e) in u.assignments.iter_mut().chain(u.generated.iter_mut()) {
                                f(e, Scope::NoRow)?;
                            }
                        }
                        crate::plan::MergePlanActionKind::Insert { values, spec } => {
                            each_vec(values, Scope::NoRow, f)?;
                            for (_, e) in spec.defaults.iter_mut().chain(spec.generated.iter_mut()) {
                                f(e, Scope::NoRow)?;
                            }
                        }
                        _ => {}
                    }
                }
            }
            each_vec(&mut n.returning, Scope::NoRow, f)?;
        }
    }
    Ok(())
}

/// Record every function any expression of `plan` calls in its dependencies, wherever the planner put it.
/// Invalidation needs them, and so does the executor to know that a statement may write while it runs.
pub(crate) fn note_function_deps(plan: &mut Plan) {
    let mut nodes: Vec<&PlanNode> = vec![&plan.root];
    nodes.extend(plan.subplans.iter().map(|sp| &sp.plan));
    for cte in &plan.ctes {
        match &cte.body {
            CteBodyPlan::Query(n) | CteBodyPlan::Modify(n) => nodes.push(n),
            CteBodyPlan::Recursive { non_recursive, recursive, .. } => nodes.extend([non_recursive, recursive]),
        }
    }
    let mut called = Vec::new();
    // A `regclass` constant names its relation: `nextval('s')` must look the name up again once
    // that relation is gone.
    let mut named = Vec::new();
    while let Some(node) = nodes.pop() {
        let mut exprs = Vec::new();
        collect_exprs(&node.kind, &mut exprs);
        for e in exprs {
            e.walk(&mut |x: &BoundExpr| {
                match &x.kind {
                    ExprKind::FuncCall(f) => called.push(f.func),
                    ExprKind::Const(Datum::Oid(relation)) if x.ty.oid == pgarbor_types::oids::REGCLASS => {
                        named.push(*relation)
                    }
                    _ => {}
                }
                true
            });
        }
        nodes.extend(node.children());
    }
    for f in called {
        if !plan.deps.functions.contains(&f) {
            plan.deps.functions.push(f);
        }
    }
    // PG also depends on the views a query names, whose definitions the plan has in place.
    for relation in named.into_iter().chain(plan.view_access.iter().map(|v| v.view)) {
        if !plan.deps.relations.contains(&relation) {
            plan.deps.relations.push(relation);
        }
    }
}

/// Read-only mirror of [`for_each_expr_mut`] used by `verify_executable`.
pub(crate) fn collect_exprs<'a>(kind: &'a NodeKind, out: &mut Vec<&'a BoundExpr>) {
    match kind {
        NodeKind::Gather(n) => {
            out.extend(n.merge.iter().map(|k| &k.expr));
        }
        NodeKind::Result(n) => {
            out.extend(n.exprs.iter());
            out.extend(n.one_time_filter.iter());
        }
        NodeKind::SeqScan(n) => {
            out.extend(n.sample.iter().flat_map(|s| s.exprs()));
            out.extend(n.tid.iter().flat_map(|t| t.values().chain(&t.conds)));
            out.extend(n.filter.iter());
        }
        NodeKind::IndexScan(n) => {
            for k in &n.bounds.eq {
                match k {
                    KeyEq::Value(e) | KeyEq::AnyOf(e) => out.push(e),
                    KeyEq::IsNull => {}
                }
            }
            if let Some(r) = &n.bounds.lower {
                out.push(&r.value);
            }
            if let Some(r) = &n.bounds.upper {
                out.push(&r.value);
            }
            out.extend(n.method.iter().flat_map(|m| m.values().chain(&m.order_by)));
            out.extend(n.index_cond.iter());
            out.extend(n.filter.iter());
        }
        NodeKind::BitmapHeapScan(n) => {
            out.extend(n.recheck.iter());
            out.extend(n.filter.iter());
        }
        NodeKind::BitmapIndexScan(n) => {
            out.extend(n.probes.iter().filter_map(|p| p.test.value()));
            out.extend(n.bounds.iter().flat_map(|b| b.values()));
            out.extend(n.index_cond.iter());
        }
        NodeKind::BitmapAnd(_) | NodeKind::BitmapOr(_) => {}
        NodeKind::ForeignScan(n) => out.extend(n.filter.iter()),
        NodeKind::VirtualScan(n) => {
            out.extend(n.sample.iter().flat_map(|s| s.exprs()));
            for (_, e) in &n.eq_filters {
                out.push(e);
            }
            out.extend(n.filter.iter());
        }
        NodeKind::ValuesScan(n) => {
            if !n.all_const {
                for row in &n.rows {
                    out.extend(row.iter());
                }
            }
            out.extend(n.filter.iter());
        }
        NodeKind::FunctionScan(n) => {
            for item in &n.funcs {
                out.push(&item.expr);
            }
            out.extend(n.filter.iter());
        }
        NodeKind::CteScan(n) => out.extend(n.filter.iter()),
        NodeKind::WorkTableScan(n) => out.extend(n.filter.iter()),
        NodeKind::TransitionScan(n) => out.extend(n.filter.iter()),
        NodeKind::Filter(n) => out.push(&n.predicate),
        NodeKind::Project(n) => out.extend(n.exprs.iter()),
        NodeKind::ProjectSet(n) => out.extend(n.exprs.iter()),
        NodeKind::BindCtes(n) => out.extend(n.binds.iter().flat_map(|b| &b.params)),
        NodeKind::NestedLoop(n) => {
            out.extend(n.qual.iter());
            out.extend(n.inner_params.iter());
        }
        NodeKind::HashJoin(n) => {
            out.extend(n.outer_keys.iter());
            out.extend(n.inner_keys.iter());
            out.extend(n.qual.iter());
        }
        NodeKind::MergeJoin(n) => {
            for k in &n.left_keys {
                out.push(&k.expr);
            }
            for k in &n.right_keys {
                out.push(&k.expr);
            }
            out.extend(n.qual.iter());
        }
        NodeKind::Aggregate(n) => {
            out.extend(n.group_keys.iter());
            for a in &n.aggs {
                out.extend(a.args.iter());
                out.extend(a.direct_args.iter());
                out.extend(a.filter.iter());
                for k in &a.order_by {
                    out.push(&k.expr);
                }
            }
            out.extend(n.having.iter());
        }
        NodeKind::WindowAgg(n) => {
            out.extend(n.partition_by.iter());
            for k in &n.order_by {
                out.push(&k.expr);
            }
            frame_bound_ref(&n.frame.start, out);
            frame_bound_ref(&n.frame.end, out);
            for w in &n.funcs {
                out.extend(w.args.iter());
                out.extend(w.filter.iter());
            }
            out.extend(n.run_condition.iter());
            out.extend(n.filter.iter());
        }
        NodeKind::Sort(n) => {
            for k in &n.keys {
                out.push(&k.expr);
            }
        }
        NodeKind::Limit(n) => {
            out.extend(n.count.iter());
            out.extend(n.offset.iter());
            for k in &n.ties_keys {
                out.push(&k.expr);
            }
        }
        NodeKind::Memoize(n) => out.extend(n.keys.iter()),
        NodeKind::Distinct(_)
        | NodeKind::SetOp(_)
        | NodeKind::Materialize(_)
        | NodeKind::LockRows(_) => {}
        NodeKind::Append(n) => {
            out.extend(n.merge.iter().map(|k| &k.expr));
            if let Some(prune) = &n.prune {
                prune.exprs(out);
            }
        }
        NodeKind::ModifyTable(n) => {
            if let Some(ins) = &n.insert {
                for (_, e) in &ins.defaults {
                    out.push(e);
                }
                for (_, e) in &ins.generated {
                    out.push(e);
                }
                if let Some(conflict) = &ins.on_conflict
                    && let ConflictPlanAction::DoUpdate { assignments, where_ } = &conflict.action {
                        for (_, e) in assignments {
                            out.push(e);
                        }
                        out.extend(where_.iter());
                    }
            }
            if let Some(upd) = &n.update {
                for (_, e) in &upd.assignments {
                    out.push(e);
                }
                for (_, e) in &upd.generated {
                    out.push(e);
                }
            }
            for (_, _, e) in &n.target.checks {
                out.push(e);
            }
            for w in &n.target.wco {
                out.push(&w.expr);
            }
            if let Some(mg) = &n.merge {
                for a in &mg.actions {
                    out.extend(a.condition.iter());
                    match &a.kind {
                        crate::plan::MergePlanActionKind::Update(u) => {
                            for (_, e) in u.assignments.iter().chain(u.generated.iter()) {
                                out.push(e);
                            }
                        }
                        crate::plan::MergePlanActionKind::Insert { values, spec } => {
                            out.extend(values.iter());
                            for (_, e) in spec.defaults.iter().chain(spec.generated.iter()) {
                                out.push(e);
                            }
                        }
                        _ => {}
                    }
                }
            }
            out.extend(n.returning.iter());
        }
    }
}

fn frame_bound_ref<'a>(b: &'a FrameBound, out: &mut Vec<&'a BoundExpr>) {
    match b {
        FrameBound::Preceding(e) | FrameBound::Following(e) => out.push(e),
        FrameBound::UnboundedPreceding | FrameBound::CurrentRow | FrameBound::UnboundedFollowing => {}
    }
}

// ---------------------------------------------------------------------------------------------
// Node traversal
// ---------------------------------------------------------------------------------------------

/// Derive the output slots of a node the planner left without them (PG `set_upper_references` builds
/// the target list types from the expressions). Idempotent; recurses into the input only where the
/// output of a WindowAgg is the input row followed by the window results.
pub(crate) fn ensure_out(node: &mut PlanNode) -> Result<()> {
    if !node.out.is_empty() {
        return Ok(());
    }
    match &mut node.kind {
        NodeKind::Project(p) => {
            if !p.exprs.is_empty() {
                node.out = p.exprs.iter().map(|e| OutCol { name: "?column?".to_string(), ty: e.ty }).collect();
            }
        }
        NodeKind::Aggregate(a) => {
            let mut out: Vec<OutCol> =
                a.group_keys.iter().map(|e| OutCol { name: "?column?".to_string(), ty: e.ty }).collect();
            out.extend(a.aggs.iter().map(|g| OutCol { name: g.name.clone(), ty: g.result_type }));
            if a.grouping_sets.is_some() {
                out.push(OutCol { name: "grouping".to_string(), ty: TypeId::INT8 });
            }
            node.out = out;
        }
        NodeKind::WindowAgg(w) => {
            ensure_out(&mut w.input)?;
            let mut out = w.input.out.clone();
            out.extend(w.funcs.iter().map(|f| OutCol { name: f.name.clone(), ty: f.result_type }));
            node.out = out;
        }
        _ => {}
    }
    Ok(())
}

/// Translate every expression of `node` (against its children's `vars`), then recurse into the
/// children, drop identity projections among them and clear the planner scratch fields.
fn combines_states(kind: &NodeKind) -> bool {
    let input = match kind {
        NodeKind::Aggregate(n) if n.split == AggSplit::Final => &n.input.kind,
        _ => return false,
    };
    let source = match input {
        NodeKind::Sort(s) if s.limit.is_none() => &s.input.kind,
        other => other,
    };
    matches!(source, NodeKind::Append(_) | NodeKind::Gather(_))
}

fn fix_node(node: &mut PlanNode) -> Result<()> {
    pgarbor_common::stack::check()?;
    ensure_out(node)?;
    let own_vars: Vec<BoundExpr> = std::mem::take(&mut node.vars);
    let own_mode = match &node.kind {
        NodeKind::Aggregate(a) => mode_of(&own_vars, aggregate_mode(a)),
        _ => GroupingMode::Absent,
    };
    let scan = match &node.kind {
        NodeKind::SeqScan(s) => Some(scan_info(&s.table, &node.out)),
        NodeKind::IndexScan(s) => Some(scan_info(&s.table, &node.out)),
        NodeKind::BitmapHeapScan(s) => Some(scan_info(&s.table, &node.out)),
        NodeKind::BitmapIndexScan(s) => Some(scan_info(&s.table, &[])),
        NodeKind::ForeignScan(s) => Some(scan_info(&s.table, &node.out)),
        NodeKind::VirtualScan(s) => Some(scan_info(&s.table, &node.out)),
        NodeKind::TransitionScan(s) => Some(ScanInfo {
            oid: s.table.relation,
            cols: node.out.iter().map(|o| ScanCol { ty: o.ty, name: o.name.clone() }).collect(),
        }),
        _ => None,
    };

    // Children's vars are moved out so the expressions of this node can be rewritten while the
    // contexts borrow them; they are put back before the children are processed.
    let mut child_vars: Vec<Vec<BoundExpr>> = Vec::new();
    let mut child_widths: Vec<u32> = Vec::new();
    let mut child_modes: Vec<GroupingMode> = Vec::new();
    for child in node.children_mut() {
        ensure_out(child)?;
        child_modes.push(mode_of(&child.vars, grouping_mode(child)));
        child_widths.push(child.width() as u32);
        child_vars.push(std::mem::take(&mut child.vars));
    }
    let mut offsets: Vec<u32> = Vec::with_capacity(child_widths.len());
    let mut acc: u32 = 0;
    for w in &child_widths {
        offsets.push(acc);
        acc = acc.saturating_add(*w);
    }
    let single_mode = if child_modes.len() == 1 {
        child_modes.first().copied().unwrap_or(GroupingMode::Absent)
    } else {
        GroupingMode::Absent
    };

    {
        let input_sides: Vec<Side<'_>> = child_vars
            .iter()
            .zip(offsets.iter())
            .map(|(vars, off)| Side { vars: vars.as_slice(), offset: *off })
            .collect();
        let outer_sides: Vec<Side<'_>> =
            child_vars.first().map(|vars| vec![Side { vars: vars.as_slice(), offset: 0 }]).unwrap_or_default();
        let inner_sides: Vec<Side<'_>> =
            child_vars.get(1).map(|vars| vec![Side { vars: vars.as_slice(), offset: 0 }]).unwrap_or_default();
        let scopes = Scopes {
            own: Ctx { sides: vec![Side { vars: own_vars.as_slice(), offset: 0 }], grouping: own_mode, scan: scan.as_ref() },
            input: Ctx { sides: input_sides, grouping: single_mode, scan: None },
            outer: Ctx { sides: outer_sides, grouping: GroupingMode::Absent, scan: None },
            inner: Ctx { sides: inner_sides, grouping: GroupingMode::Absent, scan: None },
            no_row: Ctx::empty(),
        };
        let mut visit = |e: &mut BoundExpr, scope: Scope| -> Result<()> {
            let taken = std::mem::replace(e, BoundExpr::bool_const(false));
            *e = translate(taken, scopes.get(scope))?;
            Ok(())
        };
        // A final step over partitions or gathered partial states computes nothing from their rows: its
        // keys and calls are those of the partial step below, which are resolved below.
        if combines_states(&node.kind)
            && let NodeKind::Aggregate(n) = &mut node.kind {
                n.group_keys.clear();
                n.aggs.clear();
            }
        match &mut node.kind {
            // A projection that hands its input on column by column, as a sub-query scan does, reads them by
            // position: two of them may be written the same way (`SELECT random() x, random() y`).
            NodeKind::Project(n) if child_vars.first().is_some_and(|vars| *vars == n.exprs) => {
                for (slot, e) in (0u32..).zip(n.exprs.iter_mut()) {
                    *e = BoundExpr::input_ref(slot, e.ty);
                }
            }
            kind => for_each_expr_mut(kind, &mut visit)?,
        }
    }

    for (child, vars) in node.children_mut().into_iter().zip(child_vars) {
        child.vars = vars;
    }
    for child in node.children_mut() {
        fix_node(child)?;
    }
    for child in node.children_mut() {
        elide_identity_project(child);
    }
    if combines_states(&node.kind)
        && let NodeKind::Aggregate(n) = &mut node.kind {
            let source = match &mut n.input.kind {
                NodeKind::Sort(s) if s.limit.is_none() => &mut s.input.kind,
                other => other,
            };
            let part = match source {
                NodeKind::Append(append) => append.children.first().and_then(|c| match &c.kind {
                    NodeKind::Aggregate(p) => Some(p),
                    _ => None,
                }),
                NodeKind::Gather(gather) => {
                    let below = match &gather.input.kind {
                        NodeKind::Sort(s) if s.limit.is_none() => &s.input.kind,
                        other => other,
                    };
                    match below {
                        NodeKind::Aggregate(p) => Some(p),
                        NodeKind::Append(append) => append.children.first().and_then(|c| match &c.kind {
                            NodeKind::Aggregate(p) => Some(p),
                            _ => None,
                        }),
                        _ => None,
                    }
                }
                _ => None,
            };
            if let Some(part) = part {
                let part_keys = part.group_keys.clone();
                let part_aggs = part.aggs.clone();
                n.group_keys = part_keys.clone();
                n.aggs = part_aggs;
                // node_agg.rs matches GatherNode::merge against Final's group_keys by expr equality.
                if let NodeKind::Gather(gather) = source {
                    for spec in &mut gather.merge {
                        if let ExprKind::InputRef(slot) = spec.expr.kind
                            && let Some(key) = part_keys.get(slot as usize) {
                                spec.expr = key.clone();
                            }
                    }
                }
            }
        }
    node.vars.clear();
    node.ordering.clear();
    node.level = 0;
    Ok(())
}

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
mod tests {
    use super::*;
    use crate::plan::{AggCall, AggStrategy, FilterNode, FrameSpec, JoinType, NestedLoopNode, PlanKind, SeqScan, SubPlanDef, WindowAggNode, WindowCall};
    use pgarbor_catalog::invalidation::PlanDeps;
    use pgarbor_catalog::persist::CatalogVersion;
    use pgarbor_sql::ir::{Aggref, FrameExclusion, FrameUnits, OuterRef, SubLinkKind, SubPlanRef, WindowFunc};
    use pgarbor_types::catalog_data::{AggKind, Volatility};

    fn col(rt: u32, attnum: i16) -> BoundExpr {
        BoundExpr::column(0, rt, attnum, TypeId::INT4)
    }

    fn outs(n: usize) -> Vec<OutCol> {
        (0..n).map(|i| OutCol { name: format!("c{}", i + 1), ty: TypeId::INT4 }).collect()
    }

    /// Scan of range-table entry `rt` with `ncols` int4 columns (a self join reuses the same OID).
    fn scan(rt: u32, ncols: u32) -> PlanNode {
        let table = TableRef {
            check_as: None,
            select_cols: Vec::new(),
            select_acl: None,
            oid: 16384,
            schema: "public".to_string(),
            name: "t".to_string(),
            alias: format!("t{rt}"),
            ncols,
            col_types: vec![TypeId::INT4; ncols as usize],
        };
        let mut node = PlanNode::new(
            NodeKind::SeqScan(SeqScan { table, filter: None, with_rowid: false, system: Vec::new(), needed: vec![true; ncols as usize], sample: None, tid: None }),
            outs(ncols as usize),
        );
        node.vars = (1..=ncols).map(|i| col(rt, i as i16)).collect();
        node
    }

    fn project(input: PlanNode, exprs: Vec<BoundExpr>, out: Vec<OutCol>) -> PlanNode {
        PlanNode::new(NodeKind::Project(Box::new(ProjectNode::new(input, exprs))), out)
    }

    fn plan_of(root: PlanNode) -> Plan {
        Plan {
            kind: PlanKind::Select,
            root,
            subplans: Vec::new(),
            ctes: Vec::new(),
            output: Vec::new(),
            param_types: Vec::new(),
            view_access: Vec::new(),
            depends_on_role: false,
            deps: PlanDeps::default(),
            unscanned: Vec::new(),
            partitioned: Vec::new(),
            catalog_version: CatalogVersion::default(),
        }
    }

    fn count_expr(arg: BoundExpr) -> BoundExpr {
        BoundExpr::new(
            ExprKind::Aggref(Box::new(Aggref {
                agg: 2147,
                name: "count".to_string(),
                args: vec![arg],
                direct_args: Vec::new(),
                kind: AggKind::Normal,
                distinct: false,
                filter: None,
                order_by: Vec::new(),
                star: false,
                variadic: false,
                levels_up: 0,
            })),
            TypeId::INT8,
        )
    }

    #[test]
    fn scan_filter_uses_own_vars() {
        let mut s = scan(1, 2);
        if let NodeKind::SeqScan(ss) = &mut s.kind {
            ss.filter = Some(BoundExpr::not(col(1, 2)));
        }
        let mut plan = plan_of(s);
        finalize(&mut plan).expect("finalize");
        match &plan.root.kind {
            NodeKind::SeqScan(ss) => {
                let f = ss.filter.as_ref().expect("filter kept");
                match &f.kind {
                    ExprKind::Bool(b) => assert_eq!(b.args[0].kind, ExprKind::InputRef(1)),
                    other => panic!("unexpected filter {other:?}"),
                }
            }
            other => panic!("root is not a scan: {other:?}"),
        }
        assert!(verify_executable(&plan).is_ok());
    }

    #[test]
    fn identity_project_over_scan_is_removed() {
        let p = project(scan(1, 2), vec![col(1, 1), col(1, 2)], outs(2));
        let mut plan = plan_of(p);
        finalize(&mut plan).expect("finalize");
        assert!(matches!(plan.root.kind, NodeKind::SeqScan(_)));
        assert_eq!(plan.root.out.len(), 2);
    }

    #[test]
    fn self_join_qual_and_project_slots() {
        let outer = scan(1, 2);
        let inner = scan(2, 2);
        let mut join_vars = outer.vars.clone();
        join_vars.extend(inner.vars.clone());
        let qual = BoundExpr::and_all(vec![col(1, 1), col(2, 1)]);
        let mut j = PlanNode::new(
            NodeKind::NestedLoop(Box::new(NestedLoopNode {
                inner_unique: false,
                join_type: JoinType::Inner,
                outer,
                inner,
                qual: Some(qual),
                inner_params: Vec::new(),
            })),
            outs(4),
        );
        j.vars = join_vars;
        let root = project(j, vec![col(2, 2), col(1, 2)], outs(2));
        let mut plan = plan_of(root);
        finalize(&mut plan).expect("finalize");
        let NodeKind::Project(p) = &plan.root.kind else {
            panic!("root is not a project");
        };
        assert_eq!(p.exprs[0].kind, ExprKind::InputRef(3));
        assert_eq!(p.exprs[1].kind, ExprKind::InputRef(1));
        let NodeKind::NestedLoop(nl) = &p.input.kind else {
            panic!("input is not a nested loop");
        };
        let q = nl.qual.as_ref().expect("qual kept");
        match &q.kind {
            ExprKind::Bool(b) => {
                assert_eq!(b.args[0].kind, ExprKind::InputRef(0));
                assert_eq!(b.args[1].kind, ExprKind::InputRef(2));
            }
            other => panic!("unexpected qual {other:?}"),
        }
    }

    #[test]
    fn aggregate_having_aggref_and_grouping_mask() {
        let agg_expr = count_expr(col(1, 2));
        let mut agg = PlanNode::new(
            NodeKind::Aggregate(Box::new(AggregateNode {
                split: Default::default(),
                strategy: AggStrategy::Hashed,
                input: scan(1, 2),
                group_keys: vec![col(1, 1)],
                aggs: vec![AggCall {
                    agg: 2147,
                    name: "count".to_string(),
                    args: vec![col(1, 2)],
                    direct_args: Vec::new(),
                    distinct: false,
                    filter: None,
                    order_by: Vec::new(),
                    star: false,
                    result_type: TypeId::INT8,
                    arg_types: vec![TypeId::INT4],
                }],
                grouping_sets: Some(vec![vec![0]]),
                rollups: Vec::new(),
                dependent: Vec::new(),
                key_order: Vec::new(),
                expected_groups: vec![1.0],
                having: Some(agg_expr.clone()),
            })),
            outs(3),
        );
        agg.vars = vec![col(1, 1), agg_expr.clone()];
        let grouping = BoundExpr::new(
            ExprKind::Grouping(Box::new(GroupingExpr { args: vec![0], exprs: Vec::new(), mask_slot: None, levels_up: 0 })),
            TypeId::INT4,
        );
        let root = project(agg, vec![agg_expr.clone(), grouping], outs(2));
        let mut plan = plan_of(root);
        finalize(&mut plan).expect("finalize");
        let NodeKind::Project(p) = &plan.root.kind else {
            panic!("root is not a project");
        };
        assert_eq!(p.exprs[0].kind, ExprKind::InputRef(1));
        assert_eq!(
            p.exprs[1].kind,
            ExprKind::Grouping(Box::new(GroupingExpr { args: vec![0], exprs: Vec::new(), mask_slot: Some(2), levels_up: 0 }))
        );
        let NodeKind::Aggregate(a) = &p.input.kind else {
            panic!("input is not an aggregate");
        };
        assert_eq!(a.group_keys[0].kind, ExprKind::InputRef(0));
        assert_eq!(a.aggs[0].args[0].kind, ExprKind::InputRef(1));
        assert_eq!(a.having.as_ref().map(|h| h.kind.clone()), Some(ExprKind::InputRef(1)));
    }

    #[test]
    fn pass_through_project_over_filtered_scan_disappears() {
        let mut s = scan(1, 2);
        if let NodeKind::SeqScan(ss) = &mut s.kind {
            ss.filter = Some(BoundExpr::not(col(1, 2)));
        }
        let mut inner = project(s, vec![col(1, 1), col(1, 2)], outs(2));
        inner.vars = vec![BoundExpr::column(0, 2, 1, TypeId::INT4), BoundExpr::column(0, 2, 2, TypeId::INT4)];
        let root = project(inner, vec![BoundExpr::column(0, 2, 2, TypeId::INT4)], outs(1));
        let mut plan = plan_of(root);
        finalize(&mut plan).expect("finalize");
        let NodeKind::Project(p) = &plan.root.kind else {
            panic!("root is not a project");
        };
        assert_eq!(p.exprs[0].kind, ExprKind::InputRef(1));
        assert!(matches!(p.input.kind, NodeKind::SeqScan(_)));
    }

    #[test]
    fn window_function_in_parent_project_maps_past_input_width() {
        let wf = BoundExpr::new(
            ExprKind::WindowFunc(Box::new(WindowFunc {
                func: 3100,
                name: "row_number".to_string(),
                args: Vec::new(),
                is_agg: false,
                star: false,
                distinct: false,
                variadic: false,
                filter: None,
                ignore_nulls: false,
                window: 0,
            })),
            TypeId::INT8,
        );
        let mut w = PlanNode::new(
            NodeKind::WindowAgg(Box::new(WindowAggNode {
                input: scan(1, 2),
                partition_by: Vec::new(),
                order_by: Vec::new(),
                frame: FrameSpec {
                    units: FrameUnits::Rows,
                    start: FrameBound::UnboundedPreceding,
                    end: FrameBound::CurrentRow,
                    exclusion: FrameExclusion::NoOthers,
                    is_default: false,
                    between: false,
                },
                window_name: "w".to_string(),
                run_condition: None,
                filter: None,
                top: true,
                funcs: vec![WindowCall {
                    func: 3100,
                    name: "row_number".to_string(),
                    args: Vec::new(),
                    is_agg: false,
                    star: false,
                    filter: None,
                    ignore_nulls: false,
                    result_type: TypeId::INT8,
                    arg_types: Vec::new(),
                }],
            })),
            outs(3),
        );
        w.vars = vec![col(1, 1), col(1, 2), wf.clone()];
        let root = project(w, vec![wf], outs(1));
        let mut plan = plan_of(root);
        finalize(&mut plan).expect("finalize");
        let NodeKind::Project(p) = &plan.root.kind else {
            panic!("root is not a project");
        };
        assert_eq!(p.exprs[0].kind, ExprKind::InputRef(2));
    }

    #[test]
    fn correlated_subplan_args_are_translated() {
        let mut sub_scan = scan(5, 1);
        if let NodeKind::SeqScan(ss) = &mut sub_scan.kind {
            ss.filter = Some(BoundExpr::not(BoundExpr::new(
                ExprKind::OuterRef(OuterRef { levels_up: 0, index: 0 }),
                TypeId::INT4,
            )));
        }
        let predicate = BoundExpr::new(
            ExprKind::SubPlan(Box::new(SubPlanRef {
                plan_id: 0,
                kind: SubLinkKind::Exists,
                test: None,
                ops: Vec::new(),
                eq_ops: Vec::new(),
                args: vec![col(1, 1)],
                use_hash: false,
                unknown_eq_false: false,
            })),
            TypeId::BOOL,
        );
        let filter = PlanNode::new(
            NodeKind::Filter(Box::new(FilterNode { input: scan(1, 2), predicate, gate: false })),
            outs(2),
        );
        let mut plan = plan_of(filter);
        plan.subplans.push(SubPlanDef {
            id: 0,
            plan_num: 0,
            kind: SubLinkKind::Exists,
            plan: sub_scan,
            n_params: 1,
            is_initplan: false,
            volatility: Volatility::Volatile,
        });
        finalize(&mut plan).expect("finalize");
        let NodeKind::Filter(f) = &plan.root.kind else {
            panic!("root is not a filter");
        };
        match &f.predicate.kind {
            ExprKind::SubPlan(sp) => assert_eq!(sp.args[0].kind, ExprKind::InputRef(0)),
            other => panic!("unexpected predicate {other:?}"),
        }
        let NodeKind::SeqScan(ss) = &plan.subplans[0].plan.kind else {
            panic!("sub-plan root is not a scan");
        };
        match ss.filter.as_ref().map(|e| &e.kind) {
            Some(ExprKind::Bool(b)) => {
                assert_eq!(b.args[0].kind, ExprKind::OuterRef(OuterRef { levels_up: 0, index: 0 }))
            }
            other => panic!("unexpected sub-plan filter {other:?}"),
        }
        assert!(verify_executable(&plan).is_ok());
    }

    #[test]
    fn unmatched_column_is_internal_error() {
        let p = project(scan(1, 2), vec![BoundExpr::column(0, 9, 1, TypeId::INT4)], outs(1));
        let mut plan = plan_of(p);
        let err = finalize(&mut plan).expect_err("unmatched column must fail");
        assert_eq!(err.sqlstate.code(), "XX000");
        assert_eq!(err.message, "variable not found in subplan target list");
    }

    #[test]
    fn verify_rejects_leftover_column() {
        let plan = plan_of(project(scan(1, 2), vec![col(1, 1)], outs(1)));
        assert!(verify_executable(&plan).is_err());
    }

    #[test]
    fn native_gather_merge_rewrites_merge_keys() {
        let s = scan(1, 2);
        let vars = s.vars.clone();
        let out = s.out.clone();
        let merge = vec![crate::plan::SortKeySpec {
            expr: col(1, 2),
            descending: false,
            nulls_first: false,
            collation: 0,
            using_op: None,
        }];
        let mut g = PlanNode::new(
            NodeKind::Gather(Box::new(crate::plan::GatherNode {
                input: s,
                workers: 2,
                single_copy: false,
                merge,
                hidden: false,
                serial: Vec::new(),
                append_aware: false,
            })),
            out,
        );
        g.vars = vars;
        let mut plan = plan_of(g);
        finalize(&mut plan).expect("finalize");
        let NodeKind::Gather(gn) = &plan.root.kind else {
            panic!("root is not a gather");
        };
        assert_eq!(gn.merge[0].expr.kind, ExprKind::InputRef(1));
        assert!(verify_executable(&plan).is_ok());
    }

    #[test]
    fn native_final_over_gather_merge_partial_aligns_merge_keys() {
        let s = scan(1, 2);
        let agg_expr = count_expr(col(1, 2));
        let mut partial = PlanNode::new(
            NodeKind::Aggregate(Box::new(AggregateNode {
                split: AggSplit::Partial,
                strategy: AggStrategy::Sorted,
                input: s,
                group_keys: vec![col(1, 2)],
                aggs: vec![AggCall {
                    agg: 2147,
                    name: "count".to_string(),
                    args: vec![col(1, 2)],
                    direct_args: Vec::new(),
                    distinct: false,
                    filter: None,
                    order_by: Vec::new(),
                    star: false,
                    result_type: TypeId::INT8,
                    arg_types: vec![TypeId::INT4],
                }],
                grouping_sets: None,
                rollups: Vec::new(),
                dependent: Vec::new(),
                key_order: Vec::new(),
                expected_groups: vec![1.0],
                having: None,
            })),
            outs(2),
        );
        partial.vars = vec![col(1, 2), agg_expr.clone()];
        let mut gathered = PlanNode::new(
            NodeKind::Gather(Box::new(crate::plan::GatherNode {
                input: partial,
                workers: 2,
                single_copy: false,
                merge: vec![crate::plan::SortKeySpec {
                    expr: col(1, 2),
                    descending: false,
                    nulls_first: false,
                    collation: 0,
                    using_op: None,
                }],
                hidden: false,
                serial: Vec::new(),
                append_aware: false,
            })),
            outs(2),
        );
        gathered.vars = vec![col(1, 2), agg_expr.clone()];
        let mut final_agg = PlanNode::new(
            NodeKind::Aggregate(Box::new(AggregateNode {
                split: AggSplit::Final,
                strategy: AggStrategy::Hashed,
                input: gathered,
                group_keys: vec![col(1, 2)],
                aggs: Vec::new(),
                grouping_sets: None,
                rollups: Vec::new(),
                dependent: Vec::new(),
                key_order: Vec::new(),
                expected_groups: vec![1.0],
                having: Some(agg_expr.clone()),
            })),
            outs(2),
        );
        final_agg.vars = vec![col(1, 2), agg_expr];
        let mut plan = plan_of(final_agg);
        finalize(&mut plan).expect("finalize");
        let NodeKind::Aggregate(fa) = &plan.root.kind else {
            panic!("root is not final aggregate");
        };
        assert_eq!(fa.split, AggSplit::Final);
        assert_eq!(fa.group_keys[0].kind, ExprKind::InputRef(1));
        assert_eq!(fa.having.as_ref().map(|h| h.kind.clone()), Some(ExprKind::InputRef(1)));
        let NodeKind::Gather(gn) = &fa.input.kind else {
            panic!("final input is not gather");
        };
        assert_eq!(gn.merge[0].expr.kind, ExprKind::InputRef(1));
        assert!(verify_executable(&plan).is_ok());
    }

    #[test]
    fn final_agg_over_sort_append_and_sort_gather_resolves_vars() {
        let agg_expr = BoundExpr::new(
            ExprKind::Aggref(Box::new(Aggref {
                agg: 2147,
                name: "count".to_string(),
                args: Vec::new(),
                direct_args: Vec::new(),
                kind: pgarbor_types::catalog_data::AggKind::Normal,
                distinct: false,
                filter: None,
                order_by: Vec::new(),
                star: true,
                variadic: false,
                levels_up: 0,
            })),
            TypeId::INT8,
        );
        let make_partial = || {
            let mut s = scan(1, 2);
            let mut partial = PlanNode::new(
                NodeKind::Aggregate(Box::new(AggregateNode {
                    split: AggSplit::Partial,
                    strategy: AggStrategy::Hashed,
                    input: std::mem::replace(&mut s, PlanNode::new(NodeKind::Append(AppendNode::default()), Vec::new())),
                    group_keys: vec![col(1, 2)],
                    aggs: vec![AggCall {
                        agg: 2147,
                        name: "count".to_string(),
                        args: Vec::new(),
                        direct_args: Vec::new(),
                        distinct: false,
                        filter: None,
                        order_by: Vec::new(),
                        star: true,
                        result_type: TypeId::INT8,
                        arg_types: Vec::new(),
                    }],
                    grouping_sets: None,
                    rollups: Vec::new(),
                    dependent: Vec::new(),
                    key_order: Vec::new(),
                    expected_groups: vec![1.0],
                    having: None,
                })),
                outs(2),
            );
            partial.vars = vec![col(1, 2), agg_expr.clone()];
            partial
        };
        let sort_key = crate::plan::SortKeySpec {
            expr: col(1, 2),
            descending: false,
            nulls_first: false,
            collation: 0,
            using_op: None,
        };

        // Case 1: Finalize GroupAggregate -> Sort -> Append -> Partial HashAggregate
        let mut append = PlanNode::new(
            NodeKind::Append(AppendNode { children: vec![make_partial(), make_partial()], ..AppendNode::default() }),
            outs(2),
        );
        append.vars = vec![col(1, 2), agg_expr.clone()];
        let mut sorted = PlanNode::new(
            NodeKind::Sort(Box::new(crate::plan::SortNode {
                input: append,
                keys: vec![sort_key.clone()],
                limit: None,
                presorted: 0,
            })),
            outs(2),
        );
        sorted.vars = vec![col(1, 2), agg_expr.clone()];
        let mut final_agg = PlanNode::new(
            NodeKind::Aggregate(Box::new(AggregateNode {
                split: AggSplit::Final,
                strategy: AggStrategy::Sorted,
                input: sorted,
                group_keys: vec![col(1, 2)],
                aggs: Vec::new(),
                grouping_sets: None,
                rollups: Vec::new(),
                dependent: Vec::new(),
                key_order: Vec::new(),
                expected_groups: vec![1.0],
                having: Some(agg_expr.clone()),
            })),
            outs(2),
        );
        final_agg.vars = vec![col(1, 2), agg_expr.clone()];
        let mut plan = plan_of(final_agg);
        finalize(&mut plan).expect("finalize sort->append");
        let NodeKind::Aggregate(fa) = &plan.root.kind else {
            panic!("root is not final aggregate");
        };
        assert_eq!(fa.group_keys[0].kind, ExprKind::InputRef(1));
        assert_eq!(fa.aggs.len(), 1);
        assert_eq!(fa.having.as_ref().map(|h| h.kind.clone()), Some(ExprKind::InputRef(1)));
        let NodeKind::Sort(sn) = &fa.input.kind else {
            panic!("final input is not sort");
        };
        assert_eq!(sn.keys[0].expr.kind, ExprKind::InputRef(0));
        assert!(matches!(sn.input.kind, NodeKind::Append(_)));
        assert!(verify_executable(&plan).is_ok());

        // Case 2: Finalize GroupAggregate -> Sort -> Gather -> Partial HashAggregate
        let mut gathered = PlanNode::new(
            NodeKind::Gather(Box::new(crate::plan::GatherNode {
                input: make_partial(),
                workers: 2,
                single_copy: false,
                merge: vec![sort_key.clone()],
                hidden: false,
                serial: Vec::new(),
                append_aware: false,
            })),
            outs(2),
        );
        gathered.vars = vec![col(1, 2), agg_expr.clone()];
        let mut sorted_g = PlanNode::new(
            NodeKind::Sort(Box::new(crate::plan::SortNode {
                input: gathered,
                keys: vec![sort_key],
                limit: None,
                presorted: 0,
            })),
            outs(2),
        );
        sorted_g.vars = vec![col(1, 2), agg_expr.clone()];
        let mut final_agg_g = PlanNode::new(
            NodeKind::Aggregate(Box::new(AggregateNode {
                split: AggSplit::Final,
                strategy: AggStrategy::Sorted,
                input: sorted_g,
                group_keys: vec![col(1, 2)],
                aggs: Vec::new(),
                grouping_sets: None,
                rollups: Vec::new(),
                dependent: Vec::new(),
                key_order: Vec::new(),
                expected_groups: vec![1.0],
                having: Some(agg_expr.clone()),
            })),
            outs(2),
        );
        final_agg_g.vars = vec![col(1, 2), agg_expr];
        let mut plan_g = plan_of(final_agg_g);
        finalize(&mut plan_g).expect("finalize sort->gather");
        let NodeKind::Aggregate(fa) = &plan_g.root.kind else {
            panic!("root is not final aggregate");
        };
        assert_eq!(fa.group_keys[0].kind, ExprKind::InputRef(1));
        assert_eq!(fa.aggs.len(), 1);
        let NodeKind::Sort(sn) = &fa.input.kind else {
            panic!("final input is not sort");
        };
        assert_eq!(sn.keys[0].expr.kind, ExprKind::InputRef(0));
        let NodeKind::Gather(gn) = &sn.input.kind else {
            panic!("sort input is not gather");
        };
        assert_eq!(gn.merge[0].expr.kind, ExprKind::InputRef(1));
        assert!(verify_executable(&plan_g).is_ok());
    }

    #[test]
    fn unwrap_redundant_null_case_collapses_scalar_identity_only() {
        let mk_case = |nt_arg: BoundExpr, row_semantics: bool, default: BoundExpr, node_ty: TypeId| {
            BoundExpr::new(
                ExprKind::Case(Box::new(CaseExpr {
                    arg: None,
                    arms: vec![CaseArm {
                        cond: BoundExpr::new(
                            ExprKind::NullTest(Box::new(NullTest { arg: nt_arg, is_null: true, row_semantics })),
                            TypeId::BOOL,
                        ),
                        result: BoundExpr::null(node_ty),
                    }],
                    default: Some(Box::new(default)),
                })),
                node_ty,
            )
        };
        let x = BoundExpr::input_ref(0, TypeId::RECORD);
        let y = BoundExpr::input_ref(1, TypeId::RECORD);

        // Matching scalar non-row-semantics identity collapses to `x`.
        assert_eq!(unwrap_redundant_null_case(mk_case(x.clone(), false, x.clone(), TypeId::RECORD)), x);
        // `row_semantics: true` must stay wrapped.
        let row_sem = mk_case(x.clone(), true, x.clone(), TypeId::RECORD);
        assert_eq!(unwrap_redundant_null_case(row_sem.clone()), row_sem);
        // Non-matching default (e.g., tableoid test around ROW(...)) must stay wrapped.
        let diff_def = mk_case(x.clone(), false, y, TypeId::RECORD);
        assert_eq!(unwrap_redundant_null_case(diff_def.clone()), diff_def);
        // Mismatched node type vs default type must stay wrapped.
        let diff_ty = mk_case(x.clone(), false, x, TypeId::TEXT);
        assert_eq!(unwrap_redundant_null_case(diff_ty.clone()), diff_ty);
    }

    #[test]
    fn grouping_expr_preserves_exprs_through_finalize() {
        let s = scan(1, 2);
        let agg_expr = count_expr(col(1, 2));
        let mut agg = PlanNode::new(
            NodeKind::Aggregate(Box::new(AggregateNode {
                strategy: AggStrategy::Hashed,
                split: Default::default(),
                input: s,
                group_keys: vec![col(1, 1)],
                aggs: vec![AggCall {
                    agg: 2108,
                    name: "sum".into(),
                    args: vec![col(1, 2)],
                    direct_args: Vec::new(),
                    distinct: false,
                    filter: None,
                    order_by: Vec::new(),
                    star: false,
                    result_type: TypeId::INT8,
                    arg_types: vec![TypeId::INT4],
                }],
                grouping_sets: Some(vec![vec![0], vec![]]),
                rollups: Vec::new(),
                dependent: Vec::new(),
                key_order: Vec::new(),
                expected_groups: vec![1.0],
                having: None,
            })),
            outs(3),
        );
        agg.vars = vec![col(1, 1), agg_expr];
        let carried = vec![BoundExpr::constant(Datum::Int4(42), TypeId::INT4)];
        let grouping = BoundExpr::new(
            ExprKind::Grouping(Box::new(GroupingExpr {
                args: vec![0],
                exprs: carried.clone(),
                mask_slot: None,
                levels_up: 0,
            })),
            TypeId::INT4,
        );
        let root = project(agg, vec![grouping], outs(1));
        let mut plan = plan_of(root);
        finalize(&mut plan).expect("finalize");
        let NodeKind::Project(p) = &plan.root.kind else {
            panic!("root is not a project");
        };
        assert_eq!(
            p.exprs[0].kind,
            ExprKind::Grouping(Box::new(GroupingExpr {
                args: vec![0],
                exprs: carried,
                mask_slot: Some(2),
                levels_up: 0,
            }))
        );
    }
}
