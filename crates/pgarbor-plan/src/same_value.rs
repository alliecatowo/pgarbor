//! Whether a condition could tell apart values that a grouping takes as one (PG `expression_has_grouping_conflict`). Such a
//! condition must see the value that the grouping has picked: checked before it, a group would keep the rows that pass,
//! and so exist where it does not. Examples are `*=` on records (`1.0` and `1.00` are equal, but their images differ) and
//! `=` under another collation than a nondeterministic one that the rows are grouped by.
use pgarbor_catalog::index_am;
use pgarbor_catalog::model::IndexMethod;
use pgarbor_catalog::CatalogEnv;
use pgarbor_common::Oid;
use pgarbor_sql::ir::{BoundExpr, ColumnRef, ExprKind};
use pgarbor_sql::predicate::strip_relabel;

use crate::context::PlannerState;

/// The access methods whose operators have a known relation to an equality, and their number of strategies.
const METHODS: [(IndexMethod, Oid, i16); 2] = [(IndexMethod::Btree, 403, 5), (IndexMethod::Hash, 405, 1)];

fn families(env: &CatalogEnv, op: Oid) -> impl Iterator<Item = Oid> + '_ {
    METHODS.into_iter().flat_map(move |(_, am, strategies)| (1..=strategies).flat_map(move |s| env.families_of(op, am, s)))
}

/// Whether the comparison `op` gives the same answer for all values of the type `ty` that a grouping takes as equal: both
/// belong to one operator family (PG `comparison_ops_are_compatible`).
fn agrees(env: &CatalogEnv, op: Oid, ty: Oid) -> bool {
    let own = METHODS.into_iter().filter_map(|(method, ..)| index_am::opclass_family(env, index_am::default_opclass(env, ty, method)?));
    let own: Vec<Oid> = own.collect();
    families(env, op).any(|f| own.contains(&f))
}

/// Whether `e`, a part of a condition, could differ between equal values of the columns that `grouped` names.
pub(crate) fn tells_apart(st: &PlannerState, e: &BoundExpr, grouped: &dyn Fn(&ColumnRef) -> bool) -> bool {
    walk(st, e, grouped, None)
}

/// `tested` is the column that the placeholders of the simple `CASE` around `e` stand for.
fn walk(st: &PlannerState, e: &BoundExpr, grouped: &dyn Fn(&ColumnRef) -> bool, tested: Option<&BoundExpr>) -> bool {
    let env = st.ctx.env;
    // Under such a collation, equal strings can differ in their bytes.
    let loose = |collation: Oid| env.collation_info(collation).is_some_and(|c| !c.deterministic);
    let operand = |arg: &BoundExpr, op: Oid, collation: Oid| {
        let column = strip_relabel(arg);
        let column = match (&column.kind, tested) {
            (ExprKind::CaseTestValue, Some(tested)) => tested,
            _ => column,
        };
        match &column.kind {
            ExprKind::Column(c) if grouped(c) => {
                !agrees(env, op, column.ty.oid) || loose(column.collation) && collation != column.collation
            }
            _ => walk(st, arg, grouped, tested),
        }
    };
    let compares = |op: Oid| families(env, op).next().is_some();
    match &e.kind {
        ExprKind::Column(c) => grouped(c) && loose(e.collation),
        ExprKind::CaseTestValue => tested.is_some_and(|column| walk(st, column, grouped, None)),
        ExprKind::Op(o) if compares(o.op.op) => o.args.iter().any(|a| operand(a, o.op.op, o.op.collation)),
        ExprKind::ScalarArrayOp(o) if compares(o.op.op) => {
            operand(&o.left, o.op.op, o.op.collation) || operand(&o.right, o.op.op, o.op.collation)
        }
        ExprKind::RowCompare(r) => {
            let pairs = r.left.iter().zip(&r.right).zip(&r.ops);
            pairs.into_iter().any(|((l, r), op)| operand(l, op.op, op.collation) || operand(r, op.op, op.collation))
        }
        // `CASE x WHEN v` compares `x` as each of its arms does (PG 18.7 `grouping_conflict_walker`).
        ExprKind::Case(c) if c.arg.is_some() => {
            let arg = c.arg.as_deref().map(strip_relabel);
            let column = arg.filter(|a| matches!(a.kind, ExprKind::Column(_)));
            column.is_none() && arg.is_some_and(|a| walk(st, a, grouped, tested))
                || c.arms.iter().any(|arm| walk(st, &arm.cond, grouped, column) || walk(st, &arm.result, grouped, tested))
                || c.default.as_deref().is_some_and(|d| walk(st, d, grouped, tested))
        }
        _ => {
            let mut found = false;
            e.for_each_child(&mut |child| found = found || walk(st, child, grouped, tested));
            found
        }
    }
}
