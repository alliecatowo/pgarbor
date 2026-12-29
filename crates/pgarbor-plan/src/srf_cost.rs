//! What a target list with set-returning functions costs (PostgreSQL `create_set_projection_path`).

use pgarbor_sql::ir::{BoundExpr, ExprKind};

use crate::context::PlannerState;
use crate::cost::{projection_cost, cpu_tuple_cost};

/// The rows that `exprs` make of one row: what the largest set-returning call in them returns.
fn rows_per_input(st: &PlannerState, exprs: &[BoundExpr]) -> f64 {
    let mut most = 1.0_f64;
    for e in exprs {
        e.walk(&mut |n| {
            match &n.kind {
                ExprKind::FuncCall(f) if f.retset => {
                    most = most.max(crate::func_rows::estimate(st.ctx.env, f));
                    false
                }
                _ => true,
            }
        });
    }
    most
}

/// The rows of the list `exprs` over `input_rows` rows, and what computing them adds to the cost of the input.
/// Each row of a set after the first costs half a tuple.
pub(crate) fn set_projection(st: &PlannerState, exprs: &[BoundExpr], input_rows: f64) -> (f64, f64) {
    let rows = input_rows * rows_per_input(st, exprs);
    let cost = projection_cost(st, exprs, input_rows) + cpu_tuple_cost() * input_rows + (rows - input_rows) * cpu_tuple_cost() / 2.0;
    (rows, cost)
}

/// `e` without what the node below has `computed` already (PG `search_indexed_tlist_for_non_var`): such a part
/// is read from the row below, so a set-returning call inside it is not one of this level's. The column that
/// stands for such a part names no real slot: the result is for decisions and estimates, never for a plan.
pub(crate) fn above(e: &BoundExpr, computed: &[BoundExpr]) -> BoundExpr {
    let mut e = e.clone();
    // The visitor fails on nothing, so neither does the walk.
    let _ = pgarbor_sql::binder::rule_walk::walk_expr(&mut e, 0, &mut |part, depth| {
        let read = depth == 0 && part.contains_srf() && computed.contains(part);
        if read {
            *part = BoundExpr::input_ref(0, part.ty);
        }
        Ok(read)
    });
    e
}

/// The parts of `e` that `wanted` picks, outermost first, leaving out what is inside a part that is `computed`.
pub(crate) fn parts_above(e: &BoundExpr, computed: &[BoundExpr], wanted: fn(&BoundExpr) -> bool) -> Vec<BoundExpr> {
    let mut found = Vec::new();
    // As in `above`.
    let _ = pgarbor_sql::binder::rule_walk::walk_expr(&mut e.clone(), 0, &mut |part, depth| {
        let read = depth == 0 && computed.contains(part);
        if !read && depth == 0 && wanted(part) {
            found.push(part.clone());
        }
        Ok(read)
    });
    found
}

/// Whether `e` still expands a set over rows that hold `computed`.
pub(crate) fn makes_set(e: &BoundExpr, computed: &[BoundExpr]) -> bool {
    e.contains_srf() && above(e, computed).contains_srf()
}
