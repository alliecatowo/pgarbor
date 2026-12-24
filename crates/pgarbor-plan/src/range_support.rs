//! `element <@ constant range` as comparisons with the bounds of the range (PG `rangetypes.c`:
//! `elem_contained_by_range_support`, `find_simplified_clause`), which a btree on the element can answer.
use pgarbor_catalog::index_am::strategy_operator;
use pgarbor_common::{Oid, Result};
use pgarbor_types::context::TypeEnv;
use pgarbor_sql::ir::{BoolOp, BoundExpr, ExprKind, OpExpr, OpRef};
use pgarbor_types::catalog_data::{builtin_operator, builtin_proc};
use pgarbor_types::range::{range_subtype, Range, RangeBound};
use pgarbor_types::{Datum, TypeId};

use crate::context::PlanContext;

/// The procedures of the built-in `<@` (`elem_contained_by_range`) and `@>` (`range_contains_elem`) operators.
const ELEM_CONTAINED_BY_RANGE: Oid = 3860;
const RANGE_CONTAINS_ELEM: Oid = 3858;

/// Btree strategy numbers.
const LESS: i16 = 1;
const LESS_EQUAL: i16 = 2;
const GREATER_EQUAL: i16 = 4;
const GREATER: i16 = 5;

/// What `op`, a containment test between an element and a constant range, says about the element; `None` when the
/// call stays as it is.
pub(crate) fn simplify_containment(ctx: &PlanContext, op: &OpExpr) -> Result<Option<BoundExpr>> {
    let [left, right] = op.args.as_slice() else { return Ok(None) };
    // PG attaches the support function to the implementing procedure: an operator of the same name over another
    // procedure, such as one in a user's schema, keeps its meaning.
    let (elem, range) = match (op.op.proc, op.op.name.as_str()) {
        (ELEM_CONTAINED_BY_RANGE, "<@") => (left, right),
        (RANGE_CONTAINS_ELEM, "@>") => (right, left),
        _ => return Ok(None),
    };
    let ExprKind::Const(Datum::Range(value)) = &range.kind else { return Ok(None) };
    // Not a test of a range in a range.
    if range_subtype(ctx.env, elem.ty.oid).is_some() || range_subtype(ctx.env, range.ty.oid) != Some(elem.ty.oid) {
        return Ok(None);
    }
    let Some(bounds) = bounds_of(value) else { return Ok(Some(boolean(false))) };
    let (lower, upper) = bounds;
    if lower.value.is_none() && upper.value.is_none() {
        return Ok(Some(boolean(true)));
    }
    // The element would be evaluated twice.
    if lower.value.is_some() && upper.value.is_some() && !cheap_to_repeat(elem) {
        return Ok(None);
    }
    let Some(info) = ctx.env.range_info(value.type_oid) else { return Ok(None) };
    let mut tests = Vec::with_capacity(2);
    for (bound, inclusive, exclusive) in [(lower, GREATER_EQUAL, GREATER), (upper, LESS_EQUAL, LESS)] {
        let Some(datum) = &bound.value else { continue };
        let strategy = if bound.inclusive { inclusive } else { exclusive };
        let Some(test) = comparison(ctx, info.subopc, strategy, info.collation, elem, datum) else { return Ok(None) };
        tests.push(test);
    }
    Ok(match tests.len() {
        1 => tests.pop(),
        _ => Some(BoundExpr {
            kind: ExprKind::Bool(Box::new(pgarbor_sql::ir::BoolExpr { op: BoolOp::And, args: tests })),
            ty: TypeId::BOOL,
            collation: 0,
        }),
    })
}

fn bounds_of(range: &Range) -> Option<(&RangeBound, &RangeBound)> {
    range.bounds.as_ref().map(|(lower, upper)| (lower, upper))
}

fn boolean(value: bool) -> BoundExpr {
    BoundExpr::constant(Datum::Bool(value), TypeId::BOOL)
}

fn cheap_to_repeat(e: &BoundExpr) -> bool {
    !crate::pushdown::is_volatile(e) && !matches!(e.kind, ExprKind::SubLink(_))
}

/// `elem OP bound` with the operator of `strategy` in the operator class `opclass`.
fn comparison(
    ctx: &PlanContext,
    opclass: Oid,
    strategy: i16,
    collation: Oid,
    elem: &BoundExpr,
    bound: &Datum,
) -> Option<BoundExpr> {
    let found = builtin_operator(strategy_operator(ctx.env, opclass, strategy)?)?;
    let proc = builtin_proc(found.proc)?;
    let collation = if collation != 0 { collation } else { elem.collation };
    let op = OpRef {
        op: found.oid,
        proc: found.proc,
        name: found.name.to_string(),
        volatility: proc.volatility,
        strict: proc.strict,
        collation,
    };
    let value = BoundExpr::constant(bound.clone(), elem.ty);
    Some(BoundExpr {
        kind: ExprKind::Op(Box::new(OpExpr { op, args: vec![elem.clone(), value] })),
        ty: TypeId::BOOL,
        collation: 0,
    })
}
