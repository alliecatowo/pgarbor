//! EXPLAIN support, part 1: node labels, properties, annotation pass (PLN-15). PG references:
//! `commands/explain.c` (`ExplainNode`, `show_plan_tlist`, `show_scan_qual`, `show_upper_qual`,
//! `show_sort_keys`, `show_agg_keys`, `show_expression`, `ExplainSubPlans`, `ExplainPreScanNode`,
//! `explain_get_index_name`), `utils/adt/ruleutils.c` (`deparse_expression`, `set_deparse_context_plan`).
//!
//! `COSTS OFF` output is what the differential tests compare. Fixtures below are PG 18.6 output for the
//! shapes PGArbor produces (PGArbor has no table statistics, so plan SHAPES may legitimately differ from
//! PG's choice; the FORMAT of every line must match).
//!
//! ## Node labels ([`node_label`], first line of a node, text format)
//! | NodeKind | label |
//! |---|---|
//! | `SeqScan` | `Seq Scan on t` / `Seq Scan on t x` when alias != name; schema-qualified as `s.t` only in VERBOSE (`Seq Scan on scr_tmp.u`) |
//! | `IndexScan` | `Index Scan using t_pkey on t`; `Index Scan Backward using t_pkey on t` |
//! | `VirtualScan` | `Seq Scan on pg_class` (PG shows catalogs as seq scans; `Sample Scan` with `TABLESAMPLE`) |
//! | `ValuesScan` | `Values Scan on "*VALUES*"` (alias as given: `v`) |
//! | `FunctionScan` | `Function Scan on generate_series g` (function name then alias; alias omitted when equal) |
//! | `CteScan` | `CTE Scan on r` / `CTE Scan on x y` ; `WorkTableScan` `WorkTable Scan on r` |
//! | `Result` | `Result` |
//! | `Filter` | (no node: filters are shown as the child's `Filter:` property; a standalone Filter node prints as `Result` with `One-Time Filter` only if constant, else `Filter` is merged into its child's props by `annotate`) |
//! | `Project` | no node in PG output unless it computes: PGArbor `Project` nodes are NOT shown (their expressions are shown as `Output:` in VERBOSE); skip the node, show its child |
//! | `ProjectSet` | `ProjectSet` |
//! | `NestedLoop` | `Nested Loop`, `Nested Loop Left Join`, `Nested Loop Semi Join`, `Nested Loop Anti Join` |
//! | `HashJoin` | `Hash Join`, `Hash Left Join`, `Hash Right Join`, `Hash Full Join`, `Hash Semi Join`, `Hash Anti Join`; the INNER child is rendered under an extra `->  Hash` node (no props; verbose: `Output:`) |
//! | `MergeJoin` | `Merge Join` / `Merge Left Join` ...; props `Merge Cond: (a = b)` |
//! | `Aggregate` | `Aggregate` (Plain), `HashAggregate` (+`Group Key: b, c`), `GroupAggregate` (Sorted, +`Group Key`), grouping sets: `MixedAggregate`/`HashAggregate` with `Hash Key`/`Group Key: (a, b)` lines per set (`Group Key: ()` for the empty set) |
//! | `WindowAgg` | `WindowAgg` + `Window: w1 AS (PARTITION BY b ORDER BY a ROWS UNBOUNDED PRECEDING)` (frame text only when non-default) |
//! | `Sort` | `Sort` + `Sort Key: b, a DESC NULLS FIRST` (direction/nulls only when non-default); top-N: `Sort Method` only with ANALYZE |
//! | `Limit` | `Limit` |
//! | `Distinct` | Hashed: `HashAggregate` + `Group Key: b`; Sorted: `Unique` (no props; keys shown only VERBOSE) |
//! | `SetOp` | `HashSetOp Intersect`, `HashSetOp Intersect All`, `HashSetOp Except`, `HashSetOp Except All` |
//! | `Append` | `Append` |
//! | `Materialize` | `Materialize` |
//! | `LockRows` | `LockRows` |
//! | `ModifyTable` | `Insert on t` / `Update on t` / `Delete on t` (alias after the name when it differs: `Update on t x`); INSERT ... VALUES root shows `->  Result` / `->  Values Scan on "*VALUES*"`; `ON CONFLICT`: props `Conflict Resolution: NOTHING` / `UPDATE`, `Conflict Arbiter Indexes: t_pkey`, `Conflict Filter: ...` |
//!
//! ## Properties ([`annotate_plan`] fills `PlanNode::props`, in this order, only when non-empty)
//! scans: `Index Cond: (a = 5)` (IndexScan: from `index_cond`, AND-ed conjuncts joined `AND`, each
//! parenthesized as `deparse_expr` gives; single condition printed bare `(a = 5)`), `Filter: (...)`;
//! joins: `Join Filter:` (NestedLoop qual), `Hash Cond: (u.a = t.a)` (outer key = inner key per key
//! pair), `Merge Cond:`, plus `Filter:` for HashJoin/MergeJoin residual `qual` printed as `Join Filter`;
//! `Sort Key`, `Group Key`, `Filter` (HAVING on Aggregate), `One-Time Filter: false`, `Recheck`
//! none. VERBOSE adds `Output: a, b` (the node's `vars` deparsed) and schema-qualified names. Expressions
//! are rendered by `deparse::expr::deparse_expr` with a [`PlanColumnNamer`] built from
//! `PlannerState::range_names[node.level]` (each node remembers its query level). **Qualification** (PG
//! `show_scan_qual` / `show_upper_qual` / `get_parameter`, oracle-verified): scan nodes (`Filter`, `Index
//! Cond`, `Recheck`) print bare column names unless VERBOSE; "upper" nodes (join conditions, `Join
//! Filter`, `Sort Key`, `Group Key`, `Merge Cond`, `Hash Cond`, one-time filters, projections) print
//! `alias.col` when the plan's flattened range table has more than one entry (count the relation entries of
//! ALL levels in `range_names`) or VERBOSE; a column of ANOTHER plan node reached through a parameter
//! (`OuterRef`, e.g. `Index Cond: (a = u.a)` under a nested loop) is always qualified. Constants print like
//! `get_const_expr` (`(c > '2'::numeric)`).
//! Sub-plan references print `(SubPlan 1)` / `(InitPlan 2).col1`; `Param` `$1`.
//!
//! ## Sub-plans and CTEs in the text tree
//! A node that owns sub-plans prints, AFTER its own properties and BEFORE its `->` children, one block per
//! initplan, and AFTER its children one block per correlated sub-plan:
//! ```text
//! Seq Scan on t
//!   Filter: (a = (InitPlan 2).col1)
//!   InitPlan 2
//!     ->  Result
//!           InitPlan 1
//!             ->  Limit
//!                   ->  Index Only Scan Backward using u_a_idx on u
//!                         Index Cond: (a IS NOT NULL)
//! ```
//! ```text
//! Seq Scan on t
//!   SubPlan 1
//!     ->  Aggregate
//!           ->  Bitmap Heap Scan on u
//! ```
//! CTE blocks `CTE x` + `->` plan are printed on the node where the CTE belongs (the root node of the
//! query level that defines it), after props, before children (see fixtures in `explain_fmt`).
//! Numbering: `plan_id + 1` for SubPlan/InitPlan; CTEs by name.
//!
//! Fixtures (PG 18.6, `COSTS OFF`, shape depends on statistics; format is what matters):
//! ```text
//! Limit
//!   ->  Index Scan Backward using t_pkey on t
//! Hash Join
//!   Hash Cond: (u.a = t.a)
//!   ->  Seq Scan on u
//!   ->  Hash
//!         ->  Seq Scan on t
//! Nested Loop
//!   Join Filter: ((t.a + 1) < u.d)
//!   ->  Seq Scan on u
//!   ->  Materialize
//!         ->  Seq Scan on t
//! Sort
//!   Sort Key: (count(*)) DESC
//!   ->  HashAggregate
//!         Group Key: b
//!         ->  Seq Scan on t
//! Update on t
//!   ->  Nested Loop
//!         ->  Seq Scan on u
//!               Filter: (d = 1)
//!         ->  Index Scan using t_pkey on t
//!               Index Cond: (a = u.a)
//! WindowAgg
//!   Window: w1 AS (PARTITION BY b ORDER BY a ROWS UNBOUNDED PRECEDING)
//!   ->  Sort
//!         Sort Key: b, a
//!         ->  Seq Scan on t
//! ```
//! (Aggregate output references inside Sort Key print as `(count(*))` with parentheses: a non-Var
//! expression referring to a child output prints parenthesized.)
use pgarbor_common::Result;
use pgarbor_sql::ir::{BoundExpr, ExplainOptions, ExprKind};

use crate::context::PlannerState;
use crate::explain_scan::{mark_shown, over_input, over_row, terms_level};
use crate::plan::{
    AggCall, AppendNode, CteBodyPlan, NodeKind, Plan, PlanNode, ProjectNode, ShownProject,
};

#[path = "explain_labels.rs"]
mod labels;
#[path = "explain_expr.rs"]
mod expr;
#[path = "explain_props.rs"]
mod props;
#[path = "explain_annotate.rs"]
mod annotate;
#[path = "explain_dml_output.rs"]
mod dml_output;
#[path = "explain_dml_join.rs"]
mod dml_join;
#[path = "explain_ann_shown.rs"]
mod ann_shown_mod;
#[path = "explain_ann_shown_prep.rs"]
mod ann_shown_prep;
#[path = "explain_output.rs"]
mod output;
#[path = "explain_node_props.rs"]
mod node_props_mod;
#[path = "explain_node_props_output.rs"]
mod node_props_output;

pub use labels::{node_label, PlanColumnNamer};
pub(crate) use labels::{rel_display, schema_shown, seq_scan_name, table_function_name};
pub(crate) use props::{ATTACH_CTES_PROP, HASH_OUTPUT, HAS_GROUPING_PROP, INNER_UNIQUE, SET_OPERATION};
pub(crate) use dml_output::drops_junk;

use annotate::annotate_all;
use dml_output::columns_of;

/// Annotate a whole finished (but not yet finalized) plan: root, every `SubPlanDef::plan`, every CTE body.
pub fn annotate_plan(st: &mut PlannerState<'_>, root: &mut PlanNode) -> Result<()> {
    let converted = std::mem::take(&mut st.converted);
    let mut named = Ok(());
    each_node(st, root, &mut |node| {
        if named.is_ok() {
            named = crate::subplan::name_subplans(&converted, node);
        }
    });
    named?;
    // Which sub-selects keep a scan of their own decides which range entries are named.
    let names = st.range_names.clone();
    let mut marked = Ok(());
    each_tree(st, root, &mut |tree| {
        if marked.is_ok() {
            marked = mark_shown(&names, tree, false, None, None);
        }
    });
    marked?;
    each_tree(st, root, &mut |tree| show_inherited_projection(tree));
    let partitioned_rts: std::collections::HashSet<(u32, u32)> = {
        let snap = st.ctx.env.snapshot();
        st.range_tables
            .iter()
            .filter_map(|(&key, &oid)| snap.is_partitioned(oid).then_some(key))
            .collect()
    };
    each_tree(st, root, &mut |tree| show_sort_append_result(&partitioned_rts, tree));
    each_tree(st, root, &mut |tree| show_gather_merge_sort_result(tree));
    crate::explain_names::name_ranges(st, root);
    crate::optimizer::parallel_append_agg::align_nested_append_aliases(st, root);
    let mut result = Ok(());
    each_tree(st, root, &mut |tree| {
        if result.is_ok() {
            result = show_shared_subplans(tree, &mut Vec::new());
        }
    });
    result?;
    annotate_all(st, root)
}

/// PostgreSQL computes the new values of an UPDATE above the `Append` of an inheritance tree, in a `Result` of its
/// own, because an `Append` computes nothing. A partitioned table has them computed by each member's scan.
fn show_inherited_projection(node: &mut PlanNode) {
    for child in node.children_mut() {
        show_inherited_projection(child);
    }
    let NodeKind::ModifyTable(m) = &mut node.kind else { return };
    let inherited = !m.target.members.is_empty() && m.target.meta.kind != pgarbor_catalog::model::RelKind::PartitionedTable;
    let computes = m.update.as_ref().is_some_and(|u| {
        u.assignments.iter().any(|(_, value)| !matches!(value.kind, ExprKind::InputRef(_) | ExprKind::Column(_)))
    });
    // A join or a scan computes the values itself, but the scans of an inheritance tree are planned apart from them.
    let mut shown = &m.input;
    while let NodeKind::Project(p) = &shown.kind
        && p.shown.is_none()
    {
        shown = &p.input;
    }
    let apart = matches!(shown.kind, NodeKind::Append(_) | NodeKind::SeqScan(_) | NodeKind::IndexScan(_) | NodeKind::BitmapHeapScan(_));
    if !inherited || !computes || !apart {
        return;
    }
    let (vars, out, est) = (m.input.vars.clone(), m.input.out.clone(), m.input.est);
    let exprs = (0u32..).zip(&out).map(|(i, col)| BoundExpr::new(ExprKind::InputRef(i), col.ty)).collect();
    let input = std::mem::replace(&mut m.input, PlanNode::new(NodeKind::Append(AppendNode::default()), Vec::new()));
    let mut project = ProjectNode::new(input, exprs);
    project.shown = Some(ShownProject::Result);
    m.input = PlanNode::new(NodeKind::Project(Box::new(project)), out);
    m.input.vars = vars;
    m.input.est = est;
}

/// PostgreSQL computes non-column `ORDER BY` expressions above an unmerged inheritance `Append` in a
/// `Result` node (`inherit.out:1667`), because an `Append` cannot project expressions. Partitioned
/// `Append`s (both table scans and partitionwise joins) drop old paths and project below the `Append`
/// per `planner.c:8088`, so they never emit `Result -> Append`.
fn show_sort_append_result(partitioned_rts: &std::collections::HashSet<(u32, u32)>, node: &mut PlanNode) {
    for child in node.children_mut() {
        show_sort_append_result(partitioned_rts, child);
    }
    let NodeKind::Sort(s) = &mut node.kind else { return };
    let mut cur = &s.input;
    while let NodeKind::Project(p) = &cur.kind
        && p.shown.is_none()
    {
        cur = &p.input;
    }
    let NodeKind::Append(a) = &cur.kind else { return };
    let level = terms_level(cur);
    let is_partitioned_append = a.rels.len() > 1
        || a.rels.iter().any(|rt| partitioned_rts.contains(&(level, *rt)));
    if !a.merge.is_empty() || a.rels.is_empty() || is_partitioned_append {
        return;
    }
    let computed = s
        .keys
        .iter()
        .any(|k| !matches!(pgarbor_sql::predicate::strip_relabel(&k.expr).kind, ExprKind::Column(_) | ExprKind::Const(_)) && !cur.vars.contains(&k.expr));
    if !computed {
        return;
    }
    let (vars, out, est) = (s.input.vars.clone(), s.input.out.clone(), s.input.est);
    let exprs = (0u32..).zip(&out).map(|(i, col)| BoundExpr::new(ExprKind::InputRef(i), col.ty)).collect();
    let input = std::mem::replace(&mut s.input, PlanNode::new(NodeKind::Append(AppendNode::default()), Vec::new()));
    let mut project = ProjectNode::new(input, exprs);
    project.shown = Some(ShownProject::Result);
    s.input = PlanNode::new(NodeKind::Project(Box::new(project)), out);
    s.input.vars = vars;
    s.input.est = est;
}

/// PostgreSQL places a `Result` between `Gather Merge` and `Sort` under a `ProjectSet` when the
/// `Sort` output order (sort keys first) differs from the `Gather Merge` target list order
/// (`select_parallel:1254`).
fn show_gather_merge_sort_result(node: &mut PlanNode) {
    for child in node.children_mut() {
        show_gather_merge_sort_result(child);
    }
    let NodeKind::ProjectSet(ps) = &mut node.kind else { return };
    let ps_exprs = ps.exprs.clone();
    let ps_input_vars = ps.input.vars.clone();
    let mut g_node = &mut ps.input;
    while let NodeKind::Project(p) = &g_node.kind && p.shown.is_none() {
        g_node = match &mut g_node.kind {
            NodeKind::Project(p) => &mut p.input,
            _ => return,
        };
    }
    let NodeKind::Gather(g) = &mut g_node.kind else { return };
    if g.merge.is_empty() || g.input.vars.len() < 2 {
        return;
    }
    let mut s_cur = &g.input;
    while let NodeKind::Project(p) = &s_cur.kind && p.shown.is_none() {
        s_cur = &p.input;
    }
    let NodeKind::Sort(s) = &s_cur.kind else { return };
    if s.keys.is_empty() {
        return;
    }
    let mut query_order: Vec<BoundExpr> = Vec::new();
    for e in &ps_exprs {
        for c in columns_of(std::slice::from_ref(&over_row(e, &ps_input_vars))) {
            if g.input.vars.contains(&c) && !query_order.contains(&c) {
                query_order.push(c);
            }
        }
    }
    for v in &g.input.vars {
        if !query_order.contains(v) {
            query_order.push(v.clone());
        }
    }
    let mut sort_order: Vec<BoundExpr> = Vec::new();
    for k in &s.keys {
        let ke = over_input(&k.expr, &s.input);
        if g.input.vars.contains(&ke) && !sort_order.contains(&ke) {
            sort_order.push(ke);
        }
    }
    for v in &query_order {
        if !sort_order.contains(v) {
            sort_order.push(v.clone());
        }
    }
    if query_order == sort_order {
        return;
    }
    let (vars, out, est) = (g.input.vars.clone(), g.input.out.clone(), g.input.est);
    let exprs = (0u32..).zip(&out).map(|(i, col)| BoundExpr::new(ExprKind::InputRef(i), col.ty)).collect();
    let input = std::mem::replace(&mut g.input, PlanNode::new(NodeKind::Append(AppendNode::default()), Vec::new()));
    let mut project = ProjectNode::new(input, exprs);
    project.shown = Some(ShownProject::Result);
    g.input = PlanNode::new(NodeKind::Project(Box::new(project)), out);
    g.input.vars = vars;
    g.input.est = est;
}

/// A node finds what a lower node computed by the expression as it was written. Where that holds a
/// sub-select, write the sub-plan into both, so that the node above names the sub-plan too. `known` lists
/// `(as written, with its sub-plans)` for the nodes below, each with its query level.
fn show_shared_subplans(node: &mut PlanNode, known: &mut Vec<(u32, BoundExpr, BoundExpr)>) -> Result<()> {
    let outside = known.len();
    for child in node.children_mut() {
        show_shared_subplans(child, known)?;
    }
    let level = node.level;
    let replace = |e: &mut BoundExpr, known: &[(u32, BoundExpr, BoundExpr)]| -> Result<()> {
        if known.is_empty() || !e.contains_sublink() {
            return Ok(());
        }
        let taken = std::mem::replace(e, BoundExpr::bool_const(false));
        *e = taken.transform_down(&mut |part| {
            Ok(match known.iter().find(|(at, written, _)| *at == level && *written == part) {
                Some((_, _, planned)) => (planned.clone(), false),
                None => (part, true),
            })
        })?;
        Ok(())
    };
    let below: Vec<_> = known.split_off(outside);
    crate::setrefs::for_each_expr_mut(&mut node.kind, &mut |e, _| replace(e, &below))?;
    for e in node.vars.iter_mut().chain(node.ordering.iter_mut().map(|k| &mut k.expr)) {
        replace(e, &below)?;
    }
    let own: Vec<BoundExpr> = match &node.kind {
        NodeKind::Project(p) => p.exprs.clone(),
        NodeKind::Aggregate(a) => {
            let keys = a.group_keys.iter().cloned();
            keys.chain(node.vars.iter().skip(a.group_keys.len()).zip(&a.aggs).map(|(v, c)| planned_aggregate(v, c))).collect()
        }
        _ => Vec::new(),
    };
    known.extend(below);
    for (var, planned) in node.vars.iter_mut().zip(own) {
        if var.contains_sublink() && !matches!(planned.kind, ExprKind::InputRef(_)) && *var != planned {
            let written = std::mem::replace(var, planned.clone());
            known.push((level, written, planned));
        }
    }
    // HAVING reads the node's own columns.
    crate::setrefs::for_each_expr_mut(&mut node.kind, &mut |e, row| match row {
        crate::setrefs::Scope::Own => replace(e, known),
        _ => Ok(()),
    })
}

/// The aggregate `var` with the arguments that `call` evaluates.
fn planned_aggregate(var: &BoundExpr, call: &AggCall) -> BoundExpr {
    let mut planned = var.clone();
    if let ExprKind::Aggref(a) = &mut planned.kind {
        a.args.clone_from(&call.args);
        a.direct_args.clone_from(&call.direct_args);
        a.filter = call.filter.clone().map(Box::new);
        for (sort, key) in a.order_by.iter_mut().zip(&call.order_by) {
            sort.expr.clone_from(&key.expr);
        }
    }
    planned
}

/// Every node of the plan, sub-plans after the tree that uses them.
pub(crate) fn each_node(st: &mut PlannerState<'_>, root: &mut PlanNode, f: &mut dyn FnMut(&mut PlanNode)) {
    fn walk(node: &mut PlanNode, f: &mut dyn FnMut(&mut PlanNode)) {
        f(node);
        for child in node.children_mut() {
            walk(child, f);
        }
    }
    each_tree(st, root, &mut |tree| walk(tree, f));
}

/// The root of the plan, then its WITH queries and sub-plans (matching PG `ExplainPrintPlan` order).
fn each_tree(st: &mut PlannerState<'_>, root: &mut PlanNode, walk: &mut dyn FnMut(&mut PlanNode)) {
    walk(root);
    for cte in &mut st.ctes {
        match &mut cte.body {
            CteBodyPlan::Query(n) | CteBodyPlan::Modify(n) => walk(n),
            CteBodyPlan::Recursive { non_recursive, recursive, .. } => {
                walk(non_recursive);
                walk(recursive);
            }
        }
    }
    for sub in &mut st.subplans {
        walk(&mut sub.plan);
    }
}

/// Render a finalized plan as EXPLAIN output lines in the format of `options` (delegates to
/// `explain_fmt`): `Text` -> lines; `Json`/`Yaml`/`Xml` -> the document split into lines by `\n`
/// (the executor wraps them as the single-column result `QUERY PLAN`; JSON is ONE row containing the
/// whole document).
pub fn explain_plan(
    plan: &Plan,
    options: &ExplainOptions,
    session: &crate::explain_fmt::ExplainSession,
) -> Result<Vec<String>> {
    crate::explain_fmt::render(plan, options, session)
}

/// Is `kind` rendered as a node in the EXPLAIN tree? (`Project` and `Filter` are folded into their
/// child, see the label table.) Fully implemented.
pub fn is_shown(kind: &NodeKind) -> bool {
    match kind {
        NodeKind::Project(p) => p.shown.is_some(),
        NodeKind::Filter(f) => f.gate,
        NodeKind::BindCtes(_) => false,
        _ => true,
    }
}


#[cfg(test)]
#[path = "explain_tests_a.rs"]
mod tests_a;
#[cfg(test)]
#[path = "explain_tests_b.rs"]
mod tests_b;
