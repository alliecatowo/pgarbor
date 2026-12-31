//! LIKE/ILIKE/SIMILAR TO, ANY/ALL array quantifiers, and IS [NOT] DISTINCT FROM
//! (split from `expr_ops_cmp.rs`).
use super::super::*;
use super::{infix_pos, row_fields_of};

/// `Like`/`ILike`/`SimilarTo` (module docs). `kind`: 0 = LIKE, 1 = ILIKE, 2 = SIMILAR TO.
///
/// `escape` is a literal ESCAPE character (the only form the signature can carry).
pub fn bind_like(
    b: &mut Binder,
    kind: u8,
    negated: bool,
    e: &Expr,
    pattern: &Expr,
    escape: Option<&Expr>,
    ec: ExprCtx,
) -> Result<BoundExpr> {
    let pos = infix_pos(b, e);
    let subject = bind_operand(b, e, ec)?;
    let pat = bind_operand(b, pattern, ec)?;
    let esc = if let Some(e) = escape {
        let arg = bind_operand(b, e, ec)?;
        // The escape helper merges its own input collations before the operator
        // merges the helper's result collation with the subject's.
        check_operator_collations(b, &pat, &arg, e)?;
        check_operator_collations(b, &subject, &arg, e)?;
        Some(arg)
    } else {
        None
    };
    check_operator_collations(b, &subject, &pat, pattern)?;
    let (opname, pattern_arg) = match kind {
        0 | 1 => {
            let name = match (kind, negated) {
                (0, false) => "~~",
                (0, true) => "!~~",
                (_, false) => "~~*",
                (_, true) => "!~~*",
            };
            let p = match esc {
                Some(x) => {
                    let f =
                        expr_func::call_function_by_name(b, "like_escape", vec![pat, x], pos, ec)?;
                    BoundArg::new(f, pos)
                }
                None => pat,
            };
            (name, p)
        }
        2 => {
            let mut args = vec![pat];
            if let Some(x) = esc {
                args.push(x);
            }
            let f = expr_func::call_function_by_name(b, "similar_to_escape", args, pos, ec)?;
            (if negated { "!~" } else { "~" }, BoundArg::new(f, pos))
        }
        _ => return Err(PgError::internal("binder: unknown LIKE kind")),
    };
    make_op(b, opname, Some(subject), pattern_arg, pos)
}

/// The operator name, its token and the right operand of `AnyOp`/`AllOp` when the parser carries an
/// operator sqlparser cannot quantify in a marked tuple.
pub(in crate::binder) fn marked_quantifier<'a>(
    b: &Binder,
    compare_op: &BinaryOperator,
    right: &'a Expr,
) -> Option<(String, &'a Expr, &'a [Expr])> {
    let (BinaryOperator::PGRegexMatch, Expr::Tuple(items)) = (compare_op, right) else { return None };
    let marker = items.first()?;
    let Expr::Identifier(id) = marker else { return None };
    let Some(crate::table_layout::SyntaxMarker::QuantifiedOperator(name)) = b.syntax_marker(id.span) else {
        return None;
    };
    Some((name.clone(), marker, items.get(1..)?))
}

/// `AnyOp`/`AllOp` against an array expression (`compare_op`, `right`, `is_some`).
///
/// The operator is resolved for (left type, array element type). An `unknown` right side (a string
/// literal such as `'{1,2}'`) is converted to the array type of the left operand.
pub fn bind_any_all_array(
    b: &mut Binder,
    left: &Expr,
    compare_op: &BinaryOperator,
    right: &Expr,
    is_all: bool,
    op_pos: Option<u32>,
    ec: ExprCtx,
) -> Result<BoundExpr> {
    let (name, right, op_pos) = match marked_quantifier(b, compare_op, right) {
        Some((name, marker, [operand])) => (name, operand, b.pos(marker).or(op_pos)),
        Some(_) => return Err(diag::syntax_error_near(",", op_pos)),
        None => match binary_op_name(compare_op) {
            Some(name) => (name.to_string(), right, op_pos),
            None => return Err(diag::syntax_error_near(&compare_op.to_string(), op_pos)),
        },
    };
    let name = name.as_str();
    let l = bind_operand(b, left, ec)?;
    let r = bind_operand(b, right, ec)?;
    let pos = op_pos.or(l.pos);
    let rpos = r.pos;
    // `make_scalar_array_op`: an array of unknown type takes its element type from the operator, which is
    // chosen as for one unknown operand.
    let untyped = r.ty().oid == oids::UNKNOWN;
    let env: &dyn TypeEnv = b.env;
    let elem = if untyped {
        oids::UNKNOWN
    } else {
        registry::element_type_of(env, r.ty().oid).ok_or_else(|| diag::any_all_needs_array(pos))?
    };
    let (bare, cands) = operator_candidates(b, name, pos)?;
    let resolved = ops::resolve_operator_spelled(env, name, &bare, Some(l.ty().oid), elem, &cands)
        .map_err(|e| diag::with_position(e, pos))?;
    if resolved.result.oid != oids::BOOL {
        return Err(diag::with_position(
            PgError::new(
                SqlState::WRONG_OBJECT_TYPE,
                "op ANY/ALL (array) requires operator to yield boolean",
            ),
            pos,
        ));
    }
    let lt = resolved.left.unwrap_or(l.ty().oid);
    let op = op_ref(b, resolved.oid)?;
    let left_expr = coerce_operand(b, l, lt)?;
    let right_expr = if elem == resolved.right
        || (resolved.right == oids::RECORD && env.type_info(elem).is_some_and(|t| t.typtype == b'c'))
    {
        r.expr
    } else {
        let env: &dyn TypeEnv = b.env;
        let arr = registry::array_type_of(env, resolved.right).ok_or_else(|| diag::any_all_needs_array(pos))?;
        coerce_operand(b, BoundArg::new(r.expr, rpos), arr)?
    };
    Ok(BoundExpr::new(
        ExprKind::ScalarArrayOp(Box::new(ScalarArrayOp {
            op,
            use_or: !is_all,
            left: left_expr,
            right: right_expr,
        })),
        TypeId::BOOL,
    ))
}

/// `IS [NOT] DISTINCT FROM`.
pub fn bind_distinct_from(
    b: &mut Binder,
    left: &Expr,
    right: &Expr,
    negated: bool,
    op_pos: Option<u32>,
    ec: ExprCtx,
) -> Result<BoundExpr> {
    // PG `make_nulltest_from_distinct`: against a plain NULL this is a null test, which needs no `=` operator.
    if is_null_literal(left) || is_null_literal(right) {
        let other = if is_null_literal(right) { left } else { right };
        let arg = bind_operand(b, other, ec)?.expr;
        let test = NullTest { arg, is_null: negated, row_semantics: false };
        return Ok(BoundExpr::new(ExprKind::NullTest(Box::new(test)), TypeId::BOOL));
    }
    let l = bind_cmp_operand(b, left, ec)?;
    let r = bind_cmp_operand(b, right, ec)?;
    // PG locates the A_Expr at the `IS` token.
    let pos = op_pos.or_else(|| b.pos(left));
    let (l, r) = match (row_fields_of(&l), row_fields_of(&r)) {
        (Some(lf), Some(rf)) => (CmpOperand::Row(lf, pos), CmpOperand::Row(rf, pos)),
        _ => (l, r),
    };
    match (l, r) {
        (CmpOperand::Row(l, _), CmpOperand::Row(r, _)) => {
            // PG `make_row_distinct_op`: zero-length rows are not distinct.
            if l.len() != r.len() {
                return Err(diag::unequal_row_entries(pos));
            }
            if l.is_empty() {
                return Ok(BoundExpr::constant(Datum::Bool(negated), TypeId::BOOL));
            }
            let mut parts = Vec::with_capacity(l.len());
            for (x, y) in l.into_iter().zip(r) {
                parts.push(distinct_pair(b, x, y, negated, pos)?);
            }
            Ok(if negated { BoundExpr::and_all(parts) } else { BoundExpr::or_all(parts) })
        }
        (l, r) => {
            let (l, r) = (l.into_arg(b)?, r.into_arg(b)?);
            distinct_pair(b, l, r, negated, pos)
        }
    }
}

fn distinct_pair(
    b: &mut Binder,
    l: BoundArg,
    r: BoundArg,
    negated: bool,
    pos: Option<u32>,
) -> Result<BoundExpr> {
    let (resolved, args) = resolve_coerce(b, "=", Some(l), r, pos)?;
    if resolved.result.oid != oids::BOOL {
        return Err(diag::with_position(
            PgError::new(
                SqlState::DATATYPE_MISMATCH,
                "IS DISTINCT FROM requires = operator to yield boolean",
            ),
            pos,
        ));
    }
    let eq = op_ref(b, resolved.oid)?;
    let mut it = args.into_iter();
    let left = it
        .next()
        .ok_or_else(|| PgError::internal("binder: DISTINCT operand missing"))?;
    let right = it
        .next()
        .ok_or_else(|| PgError::internal("binder: DISTINCT operand missing"))?;
    Ok(BoundExpr::new(
        ExprKind::DistinctFrom(Box::new(DistinctFrom {
            left,
            right,
            eq,
            negated,
        })),
        TypeId::BOOL,
    ))
}
