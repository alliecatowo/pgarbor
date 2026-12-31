//! Boolean connectives, IS [NOT] NULL/TRUE/FALSE/UNKNOWN, and AT TIME ZONE / AT LOCAL
//! (split from `expr_ops.rs`).
use super::*;

/// `a AND b AND c` / `a OR b OR c`: one node with every operand, bound and checked left to right. PG's
/// grammar makes the same list out of the left-nested chain (`makeAndExpr` / `makeOrExpr`).
pub(super) fn bind_connective(b: &mut Binder, left: &Expr, right: &Expr, op: BoolOp, ec: ExprCtx) -> Result<BoundExpr> {
    let what = if op == BoolOp::And { "AND" } else { "OR" };
    let operands = connective_operands(left, right, op);
    let mut args = Vec::with_capacity(operands.len());
    for e in operands {
        let arg = bind_operand(b, e, ec)?;
        args.push(coerce::coerce_to_boolean(b, &arg, what)?);
    }
    Ok(BoundExpr::new(ExprKind::Bool(Box::new(BoolExpr { op, args })), TypeId::BOOL))
}

/// The operands of a chain, in order. As in PG, the first operand continues the chain if it is one of
/// the same kind, with or without parentheses, and a later operand in parentheses is one operand.
/// Without them a right operand of the same kind is part of a long chain as `nesting` regroups it.
pub(super) fn connective_operands<'e>(left: &'e Expr, right: &'e Expr, op: BoolOp) -> Vec<&'e Expr> {
    let mut operands = Vec::new();
    // Operands still to take apart, the next one last, and whether the chain starts with them.
    let mut pending = vec![(right, false), (left, true)];
    while let Some((e, is_first)) = pending.pop() {
        match connective(if is_first { strip_nested(e) } else { e }) {
            Some((kind, left, right)) if kind == op => pending.extend([(right, false), (left, is_first)]),
            _ => operands.push(e),
        }
    }
    operands
}

/// `e` as `left AND right` or `left OR right`.
pub(super) fn connective(e: &Expr) -> Option<(BoolOp, &Expr, &Expr)> {
    match e {
        Expr::BinaryOp { left, op: BinaryOperator::And, right } => Some((BoolOp::And, left, right)),
        Expr::BinaryOp { left, op: BinaryOperator::Or, right } => Some((BoolOp::Or, left, right)),
        _ => None,
    }
}

/// `IS [NOT] NULL|TRUE|FALSE|UNKNOWN`. `test`: "null", "true", "false", "unknown".
/// `e IS NULL` (`is_null`) or `e IS NOT NULL` without row semantics, also for a composite value.
pub fn bind_scalar_null_test(b: &mut Binder, e: &Expr, is_null: bool, ec: ExprCtx) -> Result<BoundExpr> {
    let a = bind_operand(b, e, ec)?;
    let test = NullTest { arg: a.expr, is_null, row_semantics: false };
    Ok(BoundExpr::new(ExprKind::NullTest(Box::new(test)), TypeId::BOOL))
}

pub fn bind_is_test(
    b: &mut Binder,
    e: &Expr,
    test: &str,
    negated: bool,
    ec: ExprCtx,
) -> Result<BoundExpr> {
    let a = bind_operand(b, e, ec)?;
    match test {
        "null" => {
            // PG `argisrow`: a domain over a composite is a row too (`type_is_rowtype`).
            let base = registry::base_type(b.env, a.ty().oid);
            let row_semantics = is_row(&a.expr)
                || base == oids::RECORD
                || registry::type_info(b.env, base)
                    .map(|t| t.is_composite())
                    .unwrap_or(false);
            Ok(BoundExpr::new(
                ExprKind::NullTest(Box::new(NullTest {
                    arg: a.expr,
                    is_null: !negated,
                    row_semantics,
                })),
                TypeId::BOOL,
            ))
        }
        "true" | "false" | "unknown" => {
            let (clause, kind) = match (test, negated) {
                ("true", false) => ("IS TRUE", BoolTestKind::IsTrue),
                ("true", true) => ("IS NOT TRUE", BoolTestKind::IsNotTrue),
                ("false", false) => ("IS FALSE", BoolTestKind::IsFalse),
                ("false", true) => ("IS NOT FALSE", BoolTestKind::IsNotFalse),
                (_, false) => ("IS UNKNOWN", BoolTestKind::IsUnknown),
                (_, true) => ("IS NOT UNKNOWN", BoolTestKind::IsNotUnknown),
            };
            let arg = coerce::coerce_to_boolean(b, &a, clause)?;
            Ok(BoundExpr::new(
                ExprKind::BooleanTest(Box::new(BooleanTest { arg, test: kind })),
                TypeId::BOOL,
            ))
        }
        _ => Err(PgError::internal(format!("binder: unknown IS test {test}"))),
    }
}

/// Position of the last `AT TIME ZONE` written before the zone expression at `zone_pos`.
fn at_time_zone_pos(src: &crate::source::SourceMap, zone_pos: Option<u32>) -> Option<u32> {
    let end = (zone_pos? as usize).checked_sub(1)?;
    let text = src.text();
    let end = text.char_indices().nth(end).map_or(text.len(), |(byte, _)| byte);
    let before = text[..end].to_ascii_lowercase();
    let ats: Vec<usize> = before.match_indices("at").map(|(i, _)| i).collect();
    let at = ats.into_iter().rev().find(|&i| {
        before[..i].ends_with(|c: char| !c.is_alphanumeric() && c != '_')
            && before[i..].split_whitespace().take(3).eq(["at", "time", "zone"])
    })?;
    Some(src.pos_of_byte(at))
}

/// Whether the source text at the 1-based character position `pos` starts with the keyword `kw`
/// (ASCII case-insensitive) as a whole word.
fn keyword_at(src: &crate::source::SourceMap, pos: Option<u32>, kw: &str) -> bool {
    let Some(start) = pos.and_then(|p| (p as usize).checked_sub(1)) else { return false };
    let Some((byte, _)) = src.text().char_indices().nth(start) else { return false };
    let rest = &src.text()[byte..];
    rest.get(..kw.len()).is_some_and(|word| word.eq_ignore_ascii_case(kw))
        && !rest[kw.len()..].starts_with(|c: char| c.is_alphanumeric() || c == '_')
}

/// Marks a `timezone` call written as `ts AT TIME ZONE zone` (PG `COERCE_SQL_SYNTAX`).
fn mark_sql_at_time_zone(mut e: BoundExpr) -> BoundExpr {
    if let ExprKind::FuncCall(f) = &mut e.kind {
        f.sql_at_time_zone = true;
    }
    e
}

/// Marks a one-argument `timezone` call written as `ts AT LOCAL` (PG `COERCE_SQL_SYNTAX`).
fn mark_sql_at_local(mut e: BoundExpr) -> BoundExpr {
    if let ExprKind::FuncCall(f) = &mut e.kind {
        f.sql_at_local = true;
    }
    e
}

/// `AtTimeZone { timestamp, time_zone }` is `timezone(time_zone, timestamp)`; `ts AT LOCAL` (which the
/// parser writes as `ts AT TIME ZONE current_setting('TimeZone')` with the zone at the `LOCAL` keyword)
/// is the one-argument `timezone(ts)`.
pub fn bind_at_time_zone(
    b: &mut Binder,
    timestamp: &Expr,
    time_zone: &Expr,
    ec: ExprCtx,
) -> Result<BoundExpr> {
    // The grammar locates the call at the `AT` keyword.
    let pos = at_time_zone_pos(b.src, b.pos(time_zone)).or_else(|| b.pos(timestamp));
    // Only the parser's own `current_setting` call: a column may be named `local` too.
    let written_by_parser = matches!(time_zone, Expr::Function(f) if f.name.to_string() == "current_setting");
    if written_by_parser && keyword_at(b.src, b.pos(time_zone), "local") {
        let ts = bind_operand(b, timestamp, ec)?;
        return expr_func::call_function_by_name(b, "timezone", vec![ts], pos, ec).map(mark_sql_at_local);
    }
    let zone = bind_operand(b, time_zone, ec)?;
    let ts = bind_operand(b, timestamp, ec)?;
    expr_func::call_function_by_name(b, "timezone", vec![zone, ts], pos, ec).map(mark_sql_at_time_zone)
}
