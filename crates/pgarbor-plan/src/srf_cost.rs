//! What a target list with set-returning functions costs (PostgreSQL `create_set_projection_path`).

use pgarbor_sql::ir::{BoundExpr, ExprKind};

use crate::context::PlannerState;
use crate::cost::{projection_cost, CPU_TUPLE_COST};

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
    let cost = projection_cost(st, exprs, input_rows) + CPU_TUPLE_COST * input_rows + (rows - input_rows) * CPU_TUPLE_COST / 2.0;
    (rows, cost)
}
