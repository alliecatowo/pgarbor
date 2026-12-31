//! Comparison, unary, BETWEEN, IN, LIKE, ANY/ALL, and DISTINCT operators (split from `expr_ops.rs`).
use super::*;

/// Implicit (column) collation of a bare column operand of the current query level: `Some(oid)` for
/// a collatable table column whose collation is not the default one. Any other shape is not
/// modelled and yields `None`, which can only hide a conflict, never invent one.
fn column_implicit_collation(b: &Binder, e: &BoundExpr) -> Option<Oid> {
    let ExprKind::Column(cr) = &e.kind else {
        return None;
    };
    if cr.levels_up != 0 || cr.attnum <= 0 {
        return None;
    }
    let scope = b.scope().ok()?;
    let entry = scope.range_table.get((cr.rt_index as usize).checked_sub(1)?)?;
    let crate::ir::RangeKind::Relation { oid, .. } = &entry.table().kind else {
        return None;
    };
    let col = b.env.snapshot().relation(*oid)?.columns.get((cr.attnum as usize) - 1)?;
    if col.collation == 0 || col.collation == oids::DEFAULT_COLLATION {
        return None;
    }
    Some(col.collation)
}

/// PG `assign_collations`: two operands of an ordering comparison with different implicit
/// collations have no determinable collation; the comparison fails with 42P22 (PG raises it when
/// the comparison function runs).
pub(super) fn check_implicit_collation_conflict(
    b: &Binder,
    name: &str,
    l: &BoundArg,
    r: &BoundArg,
) -> Result<()> {
    if !matches!(name, "<" | "<=" | ">" | ">=") {
        return Ok(());
    }
    let (Some(lc), Some(rc)) = (column_implicit_collation(b, &l.expr), column_implicit_collation(b, &r.expr)) else {
        return Ok(());
    };
    if lc == rc {
        return Ok(());
    }
    Err(PgError::new(
        SqlState::INDETERMINATE_COLLATION,
        "could not determine which collation to use for string comparison",
    )
    .with_hint("Use the COLLATE clause to set the collation explicitly."))
}

/// PG `assign_collations` for a binary operator: two different explicit collations on the operands
/// conflict (42P21 `collation mismatch between explicit collations "a" and "b"`), reported at the
/// `COLLATE` clause of the right operand. Only operands written `x COLLATE c` carry an explicit
/// collation here.
pub(super) fn check_operator_collations(b: &Binder, l: &BoundArg, r: &BoundArg, right: &Expr) -> Result<()> {
    let (ExprKind::Collate(lc), ExprKind::Collate(rc)) = (&l.expr.kind, &r.expr.kind) else {
        return Ok(());
    };
    if lc.collation == rc.collation {
        return Ok(());
    }
    let msg = format!(
        "collation mismatch between explicit collations \"{}\" and \"{}\"",
        expr_func::collation_name(b, lc.collation)?,
        expr_func::collation_name(b, rc.collation)?
    );
    let pos = match strip_nested(right) {
        Expr::Collate { expr, .. } => collate_keyword_pos(b.src, expr),
        _ => None,
    }
    .or(r.pos);
    Err(diag::with_position(PgError::new(SqlState::COLLATION_MISMATCH, msg), pos))
}

/// A comparison operator applied to two bound operands; two row constructors compare field by field.
fn compare(b: &mut Binder, name: &str, l: CmpOperand, r: CmpOperand, pos: Option<u32>) -> Result<BoundExpr> {
    match (l, r) {
        (CmpOperand::Row(l, _), CmpOperand::Row(r, _)) => row_comparison(b, name, l, r, pos),
        (l, r) => {
            let (l, r) = (l.into_arg(b)?, r.into_arg(b)?);
            make_op(b, name, Some(l), r, pos)
        }
    }
}

/// `(a1,..,an) op (b1,..,bn)` (PG `make_row_comparison_op`): `=` is the AND of the pairwise operators,
/// `<>` their OR, and the `<` family `ExprKind::RowCompare` with that operator and `=` per column pair.
pub(super) fn row_comparison(
    b: &mut Binder,
    name: &str,
    l: Vec<BoundArg>,
    r: Vec<BoundArg>,
    pos: Option<u32>,
) -> Result<BoundExpr> {
    let mut pairs = Vec::with_capacity(l.len());
    check_row_widths(&l, &r, pos)?;
    for (x, y) in l.into_iter().zip(r) {
        pairs.push(row_pair_op(b, name, x, y, pos)?);
    }
    if pairs.len() == 1
        && let Some(only) = pairs.pop() {
            return Ok(only);
        }
    let Some(op) = pairs.first().and_then(pair_operator).map(|op| op.name.clone()) else {
        return Err(PgError::internal("binder: row comparison without an operator"));
    };
    let kind = match op.as_str() {
        "=" => return Ok(BoundExpr::and_all(pairs)),
        "<>" => return Ok(BoundExpr::or_all(pairs)),
        "<" => RowCompareKind::Lt,
        "<=" => RowCompareKind::Le,
        ">" => RowCompareKind::Gt,
        ">=" => RowCompareKind::Ge,
        // PG `make_row_comparison_op`: another operator means what its btree strategy says (`~<=~` is the
        // `<=` of text_pattern_ops). Strategy 3 is equality, which the names above already cover.
        other => {
            let strategy = pairs.first().and_then(pair_operator).and_then(|o| pgarbor_catalog::index_am::btree_strategy(o.op));
            match strategy {
                Some(1) => RowCompareKind::Lt,
                Some(2) => RowCompareKind::Le,
                Some(4) => RowCompareKind::Ge,
                Some(5) => RowCompareKind::Gt,
                _ => return Err(diag::row_operator_uninterpretable(other, pos)),
            }
        }
    };
    let mut node = RowCompare { kind, left: Vec::new(), right: Vec::new(), ops: Vec::new(), eq_ops: Vec::new() };
    for pair in pairs {
        let ExprKind::Op(op) = pair.kind else {
            return Err(PgError::internal("binder: row comparison without an operator"));
        };
        let OpExpr { op, args } = *op;
        let mut it = args.into_iter();
        let (Some(ll), Some(rr), None) = (it.next(), it.next(), it.next()) else {
            return Err(PgError::internal("binder: row comparison operand missing"));
        };
        node.eq_ops.push(row_equality_op(b, &op, ll.ty, rr.ty, pos)?);
        node.ops.push(op);
        node.left.push(ll);
        node.right.push(rr);
    }
    Ok(BoundExpr::new(ExprKind::RowCompare(Box::new(node)), TypeId::BOOL))
}

fn pair_operator(e: &BoundExpr) -> Option<&OpRef> {
    match &e.kind {
        ExprKind::Op(op) => Some(&op.op),
        _ => None,
    }
}

/// Two row constructors must have the same, non-zero number of fields.
fn check_row_widths(l: &[BoundArg], r: &[BoundArg], pos: Option<u32>) -> Result<()> {
    if l.len() != r.len() {
        return Err(diag::unequal_row_entries(pos));
    }
    if l.is_empty() {
        let e = PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "cannot compare rows of zero length");
        return Err(diag::with_position(e, pos));
    }
    Ok(())
}

/// The operator of one column of a row comparison; it must yield boolean.
pub(in crate::binder) fn row_pair_op(b: &mut Binder, name: &str, l: BoundArg, r: BoundArg, pos: Option<u32>) -> Result<BoundExpr> {
    let e = make_op(b, name, Some(l), r, pos)?;
    if e.ty.oid != oids::BOOL {
        let msg = format!("row comparison operator must yield type boolean, not type {}", b.type_name(e.ty));
        return Err(diag::with_position(PgError::new(SqlState::DATATYPE_MISMATCH, msg), pos));
    }
    Ok(e)
}

/// `(a, b) OVERLAPS (c, d)` is the function call `overlaps(a, b, c, d)`.
pub(super) fn bind_overlaps(
    b: &mut Binder,
    left: &Expr,
    right: &Expr,
    op_pos: Option<u32>,
    ec: ExprCtx,
) -> Result<BoundExpr> {
    let lhs = match tuple_items(left) {
        Some(v) if v.len() == 2 => v,
        _ => {
            return Err(diag::syntax(
                "wrong number of parameters on left side of OVERLAPS expression",
                op_pos,
            ))
        }
    };
    let rhs = match tuple_items(right) {
        Some(v) if v.len() == 2 => v,
        _ => {
            return Err(diag::syntax(
                "wrong number of parameters on right side of OVERLAPS expression",
                op_pos,
            ))
        }
    };
    let mut args = Vec::with_capacity(4);
    for e in lhs.iter().chain(rhs.iter()) {
        args.push(bind_operand(b, e, ec)?);
    }
    let mut call = expr_func::call_function_by_name(b, "overlaps", args, op_pos, ec)?;
    if let ExprKind::FuncCall(f) = &mut call.kind {
        f.sql_normalize = true;
    }
    Ok(call)
}

/// `UnaryOp` including `NOT`.
pub fn bind_unary_op(
    b: &mut Binder,
    op: &UnaryOperator,
    operand: &Expr,
    op_pos: Option<u32>,
    ec: ExprCtx,
) -> Result<BoundExpr> {
    match op {
        UnaryOperator::Not => {
            let a = bind_operand(b, operand, ec)?;
            let arg = coerce::coerce_to_boolean(b, &a, "NOT")?;
            Ok(BoundExpr::not(arg))
        }
        UnaryOperator::Minus => {
            // `-5` is a negative constant (PG `doNegate`), not a call to the prefix `-` operator.
            if let Expr::Value(v) = strip_nested(operand) {
                let numeric = match &v.value {
                    Value::Number(..) => true,
                    Value::HexStringLiteral(_) => literal::is_hex_integer(b.src, v),
                    _ => false,
                };
                if numeric {
                    return literal::bind_value(b, v, true);
                }
            }
            prefix_op(b, "-", operand, op_pos, ec)
        }
        UnaryOperator::BangNot | UnaryOperator::PGPostfixFactorial => {
            Err(diag::syntax_error_near("!", op_pos))
        }
        UnaryOperator::PGPrefixFactorial => prefix_op(b, "!!", operand, op_pos, ec),
        other => match unary_op_name(other) {
            Some(name) => prefix_op(b, name, operand, op_pos, ec),
            None => Err(diag::syntax_error_near(&other.to_string(), op_pos)),
        },
    }
}

/// `OPERATOR([schema.]op) operand`: a prefix operator applied by name (see `expr::qualified_prefix_operator`).
pub(in crate::binder) fn bind_named_prefix_op(
    b: &mut Binder,
    name: &str,
    operand: &Expr,
    op_pos: Option<u32>,
    ec: ExprCtx,
) -> Result<BoundExpr> {
    prefix_op(b, name, operand, op_pos, ec)
}

fn prefix_op(
    b: &mut Binder,
    name: &str,
    operand: &Expr,
    op_pos: Option<u32>,
    ec: ExprCtx,
) -> Result<BoundExpr> {
    let a = bind_operand(b, operand, ec)?;
    let pos = op_pos.or_else(|| b.pos(operand));
    let bound = make_op(b, name, None, a, pos)?;
    if !ec.srf_ok && matches!(&bound.kind, ExprKind::FuncCall(f) if f.retset) {
        return Err(diag::srf_not_allowed(ec.clause, pos));
    }
    Ok(bound)
}

/// The lower bound of `x BETWEEN SYMMETRIC low AND high`
/// (`crate::table_layout::SyntaxMarker::Symmetric`). `None` for a plain bound.
fn symmetric_low<'a>(b: &Binder, low: &'a Expr) -> Option<&'a Expr> {
    use sqlparser::ast::{FunctionArg, FunctionArgExpr, FunctionArguments, ObjectNamePart};
    let Expr::Function(f) = low else { return None };
    let [ObjectNamePart::Identifier(id)] = f.name.0.as_slice() else { return None };
    if id.quote_style != Some('"') || b.syntax_marker(id.span) != Some(&crate::table_layout::SyntaxMarker::Symmetric) {
        return None;
    }
    let FunctionArguments::List(list) = &f.args else { return None };
    match list.args.as_slice() {
        [FunctionArg::Unnamed(FunctionArgExpr::Expr(inner))] => Some(inner),
        _ => None,
    }
}

/// `Between { expr, negated, low, high }`: `x >= a AND x <= b`, `NOT BETWEEN` is `x < a OR x > b`.
/// The left operand is bound once and cloned. (sqlparser 0.63 has no SYMMETRIC flag.)
pub fn bind_between(
    b: &mut Binder,
    e: &Expr,
    negated: bool,
    low: &Expr,
    high: &Expr,
    ec: ExprCtx,
) -> Result<BoundExpr> {
    let pos = infix_pos(b, e);
    let symmetric = symmetric_low(b, low);
    let x = bind_cmp_operand(b, e, ec)?;
    let lo = bind_cmp_operand(b, symmetric.unwrap_or(low), ec)?;
    let hi = bind_cmp_operand(b, high, ec)?;
    // `x BETWEEN a AND b` is `x >= a AND x <= b`, its negation `x < a OR x > b`.
    let (lo_op, hi_op) = if negated { ("<", ">") } else { (">=", "<=") };
    let within = |parts| if negated { BoundExpr::or_all(parts) } else { BoundExpr::and_all(parts) };
    let first = vec![
        compare(b, lo_op, x.clone(), lo.clone(), pos)?,
        compare(b, hi_op, x.clone(), hi.clone(), pos)?,
    ];
    if symmetric.is_none() {
        return Ok(within(first));
    }
    // PG `transformAExprBetween`: SYMMETRIC also accepts the bounds the other way round.
    let second = vec![compare(b, lo_op, x.clone(), hi, pos)?, compare(b, hi_op, x, lo, pos)?];
    let both = vec![within(first), within(second)];
    Ok(if negated { BoundExpr::and_all(both) } else { BoundExpr::or_all(both) })
}

/// Position of the operator or keyword written after the operand `left` (PG locates an `A_Expr` there).
fn infix_pos(b: &Binder, left: &Expr) -> Option<u32> {
    binary_op_pos(b.src, left).or_else(|| b.pos(left))
}

/// `InList { expr, list, negated }`.
pub fn bind_in_list(
    b: &mut Binder,
    e: &Expr,
    list: &[Expr],
    negated: bool,
    ec: ExprCtx,
) -> Result<BoundExpr> {
    let pos = infix_pos(b, e);
    let x = bind_cmp_operand(b, e, ec)?;
    if list.is_empty() {
        return Err(diag::syntax_error_near(")", pos));
    }
    let mut items = Vec::with_capacity(list.len());
    for it in list {
        items.push(bind_cmp_operand(b, it, ec)?);
    }
    bind_in_items(b, x, items, negated, pos)
}

/// `x IN (items)` (`negated`: `x NOT IN (items)`, operator `<>` combined with AND).
///
/// Mirrors PG `transformAExprIn`: two or more items without columns of this query become a
/// `ScalarArrayOp` over an `ArrayExpr` of the common type (`x = ANY (ARRAY[..])`) when the left side and
/// those items have a common type with an array type. Every other item is its own comparison.
fn bind_in_items(
    b: &mut Binder,
    x: CmpOperand,
    items: Vec<CmpOperand>,
    negated: bool,
    pos: Option<u32>,
) -> Result<BoundExpr> {
    let name = if negated { "<>" } else { "=" };
    let mut parts = Vec::with_capacity(items.len());
    let mut separate = items;
    if let CmpOperand::Scalar(left) = &x {
        let mut elements: Vec<BoundArg> = Vec::with_capacity(separate.len());
        let mut others: Vec<CmpOperand> = Vec::new();
        for item in &separate {
            match item {
                CmpOperand::Scalar(arg) if !has_local_column(&arg.expr) => elements.push(arg.clone()),
                other => others.push(other.clone()),
            }
        }
        if elements.len() > 1
            && let Some(test) = in_array_test(b, name, left, elements, negated, pos)? {
                parts.push(test);
                separate = others;
            }
    }
    for item in separate {
        let (l, r) = match (row_fields_of(&x), row_fields_of(&item)) {
            (Some(l), Some(r)) => (CmpOperand::Row(l, pos), CmpOperand::Row(r, pos)),
            _ => (x.clone(), item),
        };
        parts.push(compare(b, name, l, r, pos)?);
    }
    Ok(if negated {
        BoundExpr::and_all(parts)
    } else {
        BoundExpr::or_all(parts)
    })
}

/// The fields of a row operand as PG's `transformAExprIn` and `transformAExprDistinct` see it: both test the
/// transformed operands for `RowExpr`. A `ROW(...)` is one, and so is a composite cast of a row constructor
/// (`ROW(1,NULL)::ct1`, bound as a row with coerced fields). The `=` operator tests raw syntax, so it does not.
fn row_fields_of(op: &CmpOperand) -> Option<Vec<BoundArg>> {
    match op {
        CmpOperand::Row(fields, _) => Some(fields.clone()),
        CmpOperand::Scalar(arg) => match &arg.expr.kind {
            ExprKind::Row(row) => Some(row.args.iter().map(|e| BoundArg::new(e.clone(), arg.pos)).collect()),
            _ => None,
        },
    }
}

/// Does the expression use a column of the query being bound (PG `contain_vars_of_level(.., 0)`)?
fn has_local_column(e: &BoundExpr) -> bool {
    let mut cols = Vec::new();
    e.collect_columns(0, &mut cols);
    !cols.is_empty()
}

/// `left = ANY (ARRAY[elements])` (`<> ALL` when negated); `None` when the operands have no common type
/// or that type has no array type.
fn in_array_test(
    b: &mut Binder,
    name: &str,
    left: &BoundArg,
    elements: Vec<BoundArg>,
    negated: bool,
    pos: Option<u32>,
) -> Result<Option<BoundExpr>> {
    let env: &dyn TypeEnv = b.env;
    let mut types: Vec<Oid> = vec![left.ty().oid];
    types.extend(elements.iter().map(|a| a.ty().oid));
    let Ok(common) = select_common_type(env, &types, "IN") else { return Ok(None) };
    if common == oids::RECORD
        || verify_common_type(env, &types, common, "IN").is_err()
        || registry::array_type_of(env, common).is_none()
    {
        return Ok(None);
    }
    let (name, cands) = operator_candidates(b, name, pos)?;
    let resolved = ops::resolve_operator(env, &name, Some(left.ty().oid), common, &cands)
        .map_err(|e| diag::with_position(e, pos))?;
    let Some(array_type) = registry::array_type_of(env, resolved.right) else { return Ok(None) };
    let op = op_ref(b, resolved.oid)?;
    let left_expr = coerce_operand(b, left.clone(), resolved.left.unwrap_or(left.ty().oid))?;
    let mut coerced = Vec::with_capacity(elements.len());
    // As in PG, the items take the common type before the operator's input type: `varchar_col IN ($1, $2)`
    // types the parameters as varchar even though the operator that compares them takes text.
    for element in elements {
        let expr = coerce_operand(b, element, common)?;
        coerced.push(expr);
    }
    let Some(common_array) = registry::array_type_of(b.env, common) else { return Ok(None) };
    let mut array = BoundExpr::new(
        ExprKind::Array(Box::new(ArrayExpr { elements: coerced, elem_type: common, multidims: false })),
        TypeId::of(common_array),
    );
    // PG `coerce_to_target_type`: coercing a specific composite array type to record[] is a no-op
    // (returns the original node unchanged, without wrapping in a cast or relabel).
    let complex_to_record_array = array_type == oids::RECORD_ARRAY
        && b.env.type_info(common).is_some_and(|t| t.is_composite());
    if common_array != array_type && !complex_to_record_array {
        array = coerce_operand(b, BoundArg::new(array, pos), array_type)?;
    }
    let test = ScalarArrayOp { op, use_or: !negated, left: left_expr, right: array };
    Ok(Some(BoundExpr::new(ExprKind::ScalarArrayOp(Box::new(test)), TypeId::BOOL)))
}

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
