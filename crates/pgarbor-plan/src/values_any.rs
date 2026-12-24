//! `x IN (VALUES (a), (b), ..)` with constant values is `x = ANY('{a,b,..}')` (PG `convert_VALUES_to_ANY`), which an
//! index can answer.
use pgarbor_common::Result;
use pgarbor_sql::ir::{
    ArrayExpr, BoundExpr, BoundSelect, BoundValues, DistinctSpec, ExprKind, FromItem, QueryBody, RangeKind, ScalarArrayOp, SubLink,
    SubLinkKind,
};
use pgarbor_types::registry::{array_type_of, element_type_of};
use pgarbor_types::TypeId;

use crate::context::PlannerState;
use crate::simplify::{simplify_expr, split_conjuncts};

/// `condition` with such of its conjuncts rewritten, or `None` if there are none.
pub(crate) fn convert(st: &mut PlannerState, condition: Option<&BoundExpr>) -> Result<Option<BoundExpr>> {
    let Some(condition) = condition.filter(|c| c.contains_sublink()) else { return Ok(None) };
    let mut conjuncts = split_conjuncts(condition.clone());
    let mut changed = false;
    for conjunct in &mut conjuncts {
        let ExprKind::SubLink(link) = &conjunct.kind else { continue };
        if let Some(found) = any_of_array(st, link)? {
            *conjunct = found;
            changed = true;
        }
    }
    Ok(changed.then(|| BoundExpr::and_all(conjuncts)))
}

/// `sel` with its `WHERE` clause rewritten so.
pub(crate) fn convert_select(st: &mut PlannerState, sel: &BoundSelect) -> Result<Option<BoundSelect>> {
    Ok(convert(st, sel.where_.as_ref())?.map(|where_| BoundSelect { where_: Some(where_), ..sel.clone() }))
}

/// The rows of a sub-query that is a `VALUES` list, which the binder reads as `SELECT *` of it.
fn values_of(body: &QueryBody) -> Option<&BoundValues> {
    let sel = match body {
        QueryBody::Values(values) => return Some(values),
        QueryBody::Select(sel) => sel,
        QueryBody::SetOp(_) => return None,
    };
    let ([FromItem::Range(1)], [entry], [target]) = (sel.from.as_slice(), sel.range_table.as_slice(), sel.target_list.as_slice()) else {
        return None;
    };
    let first = matches!(&target.expr.kind, ExprKind::Column(c) if c.levels_up == 0 && c.rt_index == 1 && c.attnum == 1);
    let bare = sel.where_.is_none()
        && sel.having.is_none()
        && !(sel.has_aggs || sel.has_windows || sel.has_target_srfs)
        && sel.group_by.exprs.is_empty()
        && sel.group_by.sets.is_none()
        && matches!(sel.distinct, DistinctSpec::None);
    match &entry.kind {
        RangeKind::Values { values } if first && bare => Some(values),
        _ => None,
    }
}

fn any_of_array(st: &mut PlannerState, link: &SubLink) -> Result<Option<BoundExpr>> {
    let query = &link.subquery;
    let plain = query.ctes.is_empty()
        && query.order_by.is_empty()
        && query.limit.is_none()
        && query.offset.is_none()
        && query.locking.is_empty();
    let (SubLinkKind::Any, true, Some(values)) = (link.kind, plain && link.eq_ops.is_empty(), values_of(&query.body)) else {
        return Ok(None);
    };
    let (Some(test), [op], [ty]) = (link.test.as_deref(), link.ops.as_slice(), values.types.as_slice()) else { return Ok(None) };
    if element_type_of(st.ctx.env, ty.oid).is_some() {
        return Ok(None);
    }
    let Some(array) = array_type_of(st.ctx.env, ty.oid) else { return Ok(None) };
    let mut elements = Vec::with_capacity(values.rows.len());
    let mut collation = 0;
    for row in &values.rows {
        let [value] = row.as_slice() else { return Ok(None) };
        if value.contains_sublink() {
            return Ok(None);
        }
        // What is not a constant now, a parameter or a column, leaves the sub-query as it is.
        let value = simplify_expr(st, value.clone())?;
        if value.as_const().is_none() || value.ty.oid != ty.oid {
            return Ok(None);
        }
        collation = value.collation;
        elements.push(value);
    }
    let right = BoundExpr {
        kind: ExprKind::Array(Box::new(ArrayExpr { elements, elem_type: ty.oid, multidims: false })),
        ty: TypeId::of(array),
        collation,
    };
    let test = ScalarArrayOp { op: op.clone(), use_or: true, left: test.clone(), right };
    Ok(Some(BoundExpr::new(ExprKind::ScalarArrayOp(Box::new(test)), TypeId::BOOL)))
}
