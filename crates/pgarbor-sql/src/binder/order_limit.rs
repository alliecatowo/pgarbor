//! LIMIT / OFFSET / FETCH binding and sort-key / operator helpers, split from `order.rs`.
use pgarbor_catalog::{index_am, CatalogEnv};
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_types::{compare, registry, Datum, TypeEnv, TypeId};
use sqlparser::ast::{
    Expr, Fetch, FunctionArg, FunctionArgExpr, FunctionArguments, LimitClause, ObjectName, ObjectNamePart,
    OrderByExpr, OrderBySort, UnaryOperator, Value,
};

use super::super::coerce::{coerce_to_specific, resolve_unknown_output};
use super::super::context::{Binder, BoundArg, ExprCtx};
use super::super::expr::bind_expr;
use super::super::expr_ops::{op_ref, resolve_named_op};
use super::IntConst;
use crate::diag::{self, ExprClause};
use crate::ir::{BoundExpr, CoercionForm, ExprKind, OpRef, OutputColumn, SortKey, TargetEntry};

/// LIMIT / OFFSET / FETCH (module docs).
pub fn bind_limit_clause(
    b: &mut Binder,
    limit_clause: Option<&LimitClause>,
    fetch: Option<&Fetch>,
) -> Result<(Option<BoundExpr>, Option<BoundExpr>, bool)> {
    let mut limit: Option<BoundExpr> = None;
    let mut offset: Option<BoundExpr> = None;
    let mut with_ties = false;
    if let Some(clause) = limit_clause {
        match clause {
            LimitClause::LimitOffset { limit: limit_expr, offset: offset_clause, limit_by } => {
                if let Some(first) = limit_by.first() {
                    return Err(diag::unsupported_construct("LIMIT ... BY", b.pos(first)));
                }
                if limit_expr.is_some() && fetch.is_some() {
                    return Err(diag::syntax_error_near("fetch", None));
                }
                if let Some(off) = offset_clause {
                    let ctx = ExprCtx { clause: ExprClause::Offset, ..ExprCtx::limit() };
                    offset = bind_count_expr(b, &off.value, ctx, "OFFSET")?;
                }
                if let Some(e) = limit_expr {
                    let tied = fetch_ties_count(b, e);
                    if tied.is_some_and(is_null_literal) {
                        return Err(with_ties_null_error());
                    }
                    with_ties = tied.is_some();
                    limit = bind_count_expr(b, tied.unwrap_or(e), ExprCtx::limit(), "LIMIT")?;
                }
            }
            LimitClause::OffsetCommaLimit { .. } => return Err(diag::syntax_error_near(",", None)),
        }
    }
    if let Some(f) = fetch {
        if f.percent {
            return Err(diag::unsupported_construct("FETCH FIRST ... PERCENT", None));
        }
        let fetch_limit = match &f.quantity {
            None => Some(BoundExpr::constant(Datum::Int8(1), TypeId::INT8)),
            Some(q) => {
                if f.with_ties && is_null_literal(q) {
                    return Err(with_ties_null_error());
                }
                bind_count_expr(b, q, ExprCtx::limit(), "FETCH")?
            }
        };
        return Ok((fetch_limit, offset, f.with_ties));
    }
    Ok((limit, offset, with_ties))
}

/// The count inside the parser's marker for `FETCH FIRST (..) ROWS WITH TIES`.
fn fetch_ties_count<'a>(b: &Binder, e: &'a Expr) -> Option<&'a Expr> {
    let Expr::Function(call) = e else { return None };
    let marked = matches!(call.name.0.as_slice(),
        [ObjectNamePart::Identifier(name)] if b.syntax_marker(name.span) == Some(&crate::table_layout::SyntaxMarker::FetchWithTies));
    let FunctionArguments::List(list) = &call.args else { return None };
    match list.args.as_slice() {
        [FunctionArg::Unnamed(FunctionArgExpr::Expr(count))] if marked => Some(count),
        _ => None,
    }
}

// ---------------------------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------------------------

/// Strip parentheses (PG's grammar returns the inner node for `( a_expr )`).
pub(super) fn strip_nested(e: &Expr) -> &Expr {
    match e {
        Expr::Nested(inner) => strip_nested(inner),
        _ => e,
    }
}

/// Strip implicit cast nodes the binder inserted (PG `strip_implicit_coercions`).
fn strip_implicit(e: &BoundExpr) -> &BoundExpr {
    match &e.kind {
        ExprKind::Cast(c) if c.form == CoercionForm::Implicit => strip_implicit(&c.arg),
        _ => e,
    }
}

/// `NULL` literal written directly (after parentheses).
fn is_null_literal(e: &Expr) -> bool {
    matches!(strip_nested(e), Expr::Value(v) if matches!(v.value, Value::Null))
}

/// PG `A_Const` view of an expression: integer constants (with a folded sign), other constants,
/// `None` for anything that is not a constant (placeholders are expressions, not constants).
pub(super) fn int_constant(e: &Expr) -> Option<IntConst> {
    match e {
        Expr::Value(v) => value_int_constant(&v.value, false),
        Expr::UnaryOp { op: UnaryOperator::Minus, expr } => match &**expr {
            Expr::Value(v) => value_int_constant(&v.value, true),
            _ => None,
        },
        _ => None,
    }
}

fn value_int_constant(v: &Value, negative: bool) -> Option<IntConst> {
    match v {
        Value::Number(..) => Some(parse_int_text(&v.to_string(), negative)),
        Value::Placeholder(_) => None,
        // `-'a'` is an operator application in PG, not a constant.
        _ if negative => None,
        _ => Some(IntConst::NonInteger),
    }
}

/// Decimal text of a numeric literal -> `Integer` when it fits PG's int4 `Integer` node (magnitude
/// `2147483648` allowed only when negative), else `NonInteger` (PG makes it a `Float` node).
pub(super) fn parse_int_text(text: &str, negative: bool) -> IntConst {
    let (neg, rest) = match text.strip_prefix('-') {
        Some(r) => (!negative, r),
        None => (negative, text),
    };
    let digits: String = rest.chars().filter(|c| *c != '_').collect();
    if digits.is_empty() || !digits.bytes().all(|c| c.is_ascii_digit()) {
        return IntConst::NonInteger;
    }
    let limit: u64 = if neg { 2_147_483_648 } else { 2_147_483_647 };
    match digits.parse::<u64>() {
        Ok(n) if n <= limit => IntConst::Integer(if neg { -(n as i64) } else { n as i64 }),
        _ => IntConst::NonInteger,
    }
}

/// Default NULL placement: `NULLS FIRST` for descending keys, `NULLS LAST` otherwise, unless explicit.
pub(super) fn nulls_first_for(explicit: Option<bool>, descending: bool) -> bool {
    explicit.unwrap_or(descending)
}

/// Resolve one ORDER BY / DISTINCT ON item to a target-list index (module docs, PG
/// `findTargetlistEntrySQL92` then `findTargetlistEntrySQL99`). Junk entries are appended when
/// `allow_junk` is set; otherwise a new expression is 42P10 `for SELECT DISTINCT, ...`.
pub(super) fn resolve_sort_item(
    b: &mut Binder,
    expr: &Expr,
    target_list: &mut Vec<TargetEntry>,
    clause: &'static str,
    allow_junk: bool,
) -> Result<usize> {
    let pos = b.pos(expr);
    let inner = strip_nested(expr);
    if let Some(ic) = int_constant(inner) {
        return match ic {
            IntConst::Integer(n) => {
                let found = if n >= 1 {
                    target_list.iter().enumerate().filter(|(_, t)| !t.junk).nth((n - 1) as usize).map(|(i, _)| i)
                } else {
                    None
                };
                match found {
                    Some(i) => Ok(i),
                    None => Err(diag::position_not_in_select_list(clause, n, b.pos(inner))),
                }
            }
            IntConst::NonInteger => Err(non_integer_constant(clause, b.pos(inner))),
        };
    }
    if let Expr::Identifier(id) = inner {
        let name = b.ident(id);
        let matches: Vec<usize> =
            target_list.iter().enumerate().filter(|(_, t)| !t.junk && t.name == name).map(|(i, _)| i).collect();
        // Text stored before such keys were qualified names the input column.
        let input = b.bare_outer.is_some() && !matches.is_empty() && super::super::scope::names_column(b, &name, pos)?;
        if input {
            let bound = bind_expr(b, inner, ExprCtx::order_by())?;
            if matches.iter().any(|&m| target_list[m].expr != bound) {
                b.bare_outer = Some(true);
            }
        }
        if let Some(&first) = matches.first().filter(|_| !input) {
            for &m in &matches[1..] {
                if target_list[m].expr != target_list[first].expr {
                    return Err(diag::output_name_ambiguous(clause, &name, pos));
                }
            }
            return Ok(first);
        }
    }
    let ec = ExprCtx { clause: ExprClause::Other(clause), ..ExprCtx::order_by() };
    let bound = bind_expr(b, expr, ec)?;
    if let Some(i) = target_list.iter().position(|t| t.expr == bound || strip_implicit(&t.expr) == &bound) {
        return Ok(i);
    }
    if !allow_junk {
        return Err(diag::distinct_order_by(pos));
    }
    target_list.push(TargetEntry { expr: bound, name: "?column?".to_string(), junk: true, origin: None });
    Ok(target_list.len() - 1)
}

/// Type of a target entry used for sorting; an `unknown` entry becomes `text` in place (PG
/// `addTargetToSortList` / `addTargetToGroupList`).
pub(super) fn sort_type_of(b: &mut Binder, target_list: &mut [TargetEntry], idx: usize, pos: Option<u32>) -> Result<TypeId> {
    if target_list[idx].expr.ty.oid != pgarbor_types::oids::UNKNOWN {
        return Ok(target_list[idx].expr.ty);
    }
    let expr = target_list[idx].expr.clone();
    let coerced = resolve_unknown_output(b, &BoundArg::new(expr, pos))?;
    let ty = coerced.ty;
    target_list[idx].expr = coerced;
    Ok(ty)
}

/// Build the sort key for one ORDER BY item over an already resolved target / output index
/// (PG `addTargetToSortList`).
pub(super) fn make_sort_key(b: &mut Binder, target_idx: usize, ty: TypeId, item: &OrderByExpr, pos: Option<u32>) -> Result<SortKey> {
    let (descending, using_op): (bool, Option<OpRef>) = match &item.options.sort {
        None | Some(OrderBySort::Asc) => (false, default_sort_op(b, ty, false, pos)?),
        Some(OrderBySort::Desc) => (true, default_sort_op(b, ty, true, pos)?),
        Some(OrderBySort::Using(name)) => {
            let op_name = super::super::expr_ops::using_operator_name(name);
            // PG `sortby` location: the operator token after USING (`qual_all_Op`), not the sort expression.
            let op_at = using_keyword_end(b, &item.expr);
            let op_pos = op_at.map(|at| b.src.pos_of_byte(at)).or(pos);
            if let Some(at) = op_at {
                check_using_operator_syntax(b, name, at)?;
            }
            let op = resolve_named_op(b, &op_name, ty, ty, op_pos)?;
            let descending = index_am::ordering_operator(b.env, op.op).ok_or_else(|| invalid_ordering_op(&op_name, op_pos))?;
            (descending, Some(op))
        }
    };
    let nulls_first = nulls_first_for(item.options.nulls_first, descending);
    Ok(SortKey { target_idx, descending, nulls_first, using_op })
}

/// Byte offset of the operator token that follows `USING` in `expr USING op` (the first word `using`
/// after the start of the sort expression that is in no quotes, comment or parentheses opened since
/// then). The expression's span can start inside parentheses or a `CAST(`, which close before `USING`.
fn using_keyword_end(b: &Binder, expr: &Expr) -> Option<usize> {
    use sqlparser::ast::Spanned;
    let text = b.src.text().as_bytes();
    let start = b.src.byte_offset(expr.span().start)?;
    let word = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    let mut depth = 0i32;
    let mut i = start;
    while i < text.len() {
        let c = text[i];
        let past_comment = skip_comment(text, i);
        if past_comment > i {
            i = past_comment;
            continue;
        }
        if c == b'\'' || c == b'"' {
            i += 1;
            while i < text.len() && text[i] != c {
                i += 1;
            }
        } else if c == b'(' {
            depth += 1;
        } else if c == b')' {
            depth -= 1;
        } else if depth <= 0
            && text.get(i..i + 5).is_some_and(|w| w.eq_ignore_ascii_case(b"using"))
            && (i == 0 || !word(text[i - 1]))
            && !text.get(i + 5).is_some_and(|&n| word(n))
        {
            let mut j = i + 5;
            loop {
                while j < text.len() && text[j].is_ascii_whitespace() {
                    j += 1;
                }
                let past_comment = skip_comment(text, j);
                if past_comment == j {
                    break;
                }
                j = past_comment;
            }
            // `USING (` belongs to a join.
            if text.get(j) != Some(&b'(') {
                return Some(j);
            }
        }
        i += 1;
    }
    None
}

/// The end of the comment that starts at `at`, or `at` when none does. Block comments nest.
fn skip_comment(text: &[u8], at: usize) -> usize {
    let starts = |i: usize, mark: &[u8]| text.get(i..i + 2) == Some(mark);
    let mut i = at;
    if starts(i, b"--") {
        while i < text.len() && text[i] != b'\n' && text[i] != b'\r' {
            i += 1;
        }
    } else if starts(i, b"/*") {
        let mut depth = 1u32;
        i += 2;
        while i < text.len() && depth > 0 {
            if starts(i, b"/*") {
                depth += 1;
                i += 2;
            } else if starts(i, b"*/") {
                depth -= 1;
                i += 2;
            } else {
                i += 1;
            }
        }
    }
    i
}

/// The grammar takes only a symbol operator after USING (`qual_all_Op`), optionally qualified inside
/// `OPERATOR(schema.op)`. Any other name is a syntax error at the token that does not fit: the name itself
/// for a bare name, the token after the name inside `OPERATOR(...)`.
fn check_using_operator_syntax(b: &Binder, name: &ObjectName, op_at: usize) -> Result<()> {
    let text = b.src.text().as_bytes();
    let Some(last) = name.0.last().and_then(|p| p.as_ident()) else {
        return Ok(());
    };
    let is_symbol = !last.value.is_empty() && last.value.chars().all(|c| "+-*/<>=~!@#%^&|`?".contains(c));
    if is_symbol {
        return Ok(());
    }
    let op_form = text.get(op_at..op_at + 8).is_some_and(|w| w.eq_ignore_ascii_case(b"operator"));
    if op_form {
        // The token after the name, e.g. `)`.
        let after = b.src.byte_offset(last.span.end).unwrap_or(op_at);
        let mut j = after;
        while j < text.len() && text[j].is_ascii_whitespace() {
            j += 1;
        }
        let tok_len = match text.get(j) {
            Some(b')' | b'.' | b',') => 1,
            _ => text[j.min(text.len())..].iter().take_while(|c| c.is_ascii_alphanumeric() || **c == b'_').count().max(1),
        };
        let tok = String::from_utf8_lossy(text.get(j..j + tok_len).unwrap_or_default()).into_owned();
        return Err(PgError::syntax(format!("syntax error at or near \"{tok}\""), Some(b.src.pos_of_byte(j))));
    }
    let len = text[op_at..].iter().take_while(|c| c.is_ascii_alphanumeric() || **c == b'_').count().max(1);
    let tok = String::from_utf8_lossy(text.get(op_at..op_at + len).unwrap_or_default()).into_owned();
    Err(PgError::syntax(format!("syntax error at or near \"{tok}\""), Some(b.src.pos_of_byte(op_at))))
}

/// Keep the first occurrence of each (index, direction, operator) key.
pub(super) fn push_sort_key(keys: &mut Vec<SortKey>, key: SortKey) {
    let dup = keys.iter().any(|k| {
        k.target_idx == key.target_idx
            && k.descending == key.descending
            && k.using_op.as_ref().map(|o| o.op) == key.using_op.as_ref().map(|o| o.op)
    });
    if !dup {
        keys.push(key);
    }
}

/// Look up an operator `name` for `ty op ty`. `Ok(None)` when none exists (42883 from resolution).
fn lookup_op(b: &mut Binder, name: &str, ty: TypeId, pos: Option<u32>) -> Result<Option<OpRef>> {
    match resolve_named_op(b, name, ty, ty, pos) {
        Ok(op) => Ok(Some(op)),
        Err(e) if e.sqlstate == SqlState::UNDEFINED_FUNCTION => Ok(None),
        Err(e) => Err(e),
    }
}

/// The type whose operators sort and group `ty`: a domain borrows its base type's default operator
/// class (PG `GetDefaultOpClass` calls `getBaseType`). This matters for a domain over an enum, where
/// `d = d` does not resolve but GROUP BY, DISTINCT and ORDER BY still work.
fn sort_group_type(env: &dyn TypeEnv, ty: TypeId) -> TypeId {
    match registry::base_type(env, ty.oid) {
        base if base != ty.oid => TypeId::of(base),
        _ => ty,
    }
}

/// The type whose `<`, `>` and `=` sort and group `ty`. A composite type is compared as `record` whatever casts it
/// has: PG takes the operators of its default operator class and does not look them up by name.
fn comparison_type(env: &dyn TypeEnv, ty: TypeId) -> TypeId {
    let base = sort_group_type(env, ty);
    match env.type_info(base.oid) {
        Some(info) if info.typtype == b'c' => TypeId::of(pgarbor_types::oids::RECORD),
        _ => base,
    }
}

/// The operator an ASC or DESC sort of `ty` uses when that is not the builtin one: the `<` or `>` of
/// the user operator class that is the default for the type.
fn default_sort_op(b: &mut Binder, ty: TypeId, descending: bool, pos: Option<u32>) -> Result<Option<OpRef>> {
    let env: &CatalogEnv = b.env;
    match index_am::user_sort_operator(env, ty.oid, descending) {
        Some(op) => op_ref(b, op).map(Some),
        None => check_default_sort_ops(b, ty, descending, pos).map(|()| None),
    }
}

/// Default ASC/DESC sorting needs `<` (or `>`) and `=` for the type (PG `get_sort_group_operators`).
fn check_default_sort_ops(b: &mut Binder, ty: TypeId, descending: bool, pos: Option<u32>) -> Result<()> {
    let lt = if descending { ">" } else { "<" };
    let op_ty = comparison_type(b.env, ty);
    if lookup_op(b, lt, op_ty, pos)?.is_none() || !compare::has_default_comparison(b.env, sort_group_type(b.env, ty).oid) {
        return Err(no_ordering_op(b.type_name(ty), pos));
    }
    check_equality_op(b, ty, pos)
}

/// Equality operator required for DISTINCT / DISTINCT ON / sorting (PG `get_sort_group_operators`).
pub(in crate::binder) fn require_equality_op(b: &mut Binder, ty: TypeId, pos: Option<u32>) -> Result<()> {
    check_equality_op(b, ty, pos)
}

pub(super) fn check_equality_op(b: &mut Binder, ty: TypeId, pos: Option<u32>) -> Result<()> {
    let op_ty = comparison_type(b.env, ty);
    // `=` on an array or composite resolves whatever it holds; the type has equality only if that does.
    if lookup_op(b, "=", op_ty, pos)?.is_none() || !compare::has_equality(b.env, sort_group_type(b.env, ty).oid) {
        return Err(no_equality_op(b.type_name(ty), pos));
    }
    Ok(())
}

/// Last identifier of a (possibly qualified) operator name.
/// Index of the set-operation output column an ORDER BY name refers to (module docs).
/// The result of a set operation is no range entry, so `ORDER BY t.col` finds no `t` unless an
/// enclosing query has one, and then the key is an expression.
pub fn check_setop_order_qualifiers(b: &mut Binder, order_by: &[OrderByExpr]) -> Result<()> {
    for item in order_by {
        let Expr::CompoundIdentifier(parts) = strip_nested(&item.expr) else { continue };
        let [table, _] = parts.as_slice() else { continue };
        let name = b.ident(table);
        let outer = b.scopes.iter().any(|s| s.namespace.iter().any(|n| n.alias.as_deref() == Some(name.as_str())));
        let pos = b.pos(&item.expr);
        return Err(if outer { diag::setop_order_by_expression(pos) } else { diag::missing_from_entry(&name, pos) });
    }
    Ok(())
}

pub(super) fn output_index_for_name(
    b: &mut Binder,
    inner: &Expr,
    output: &[OutputColumn],
    leaves: &[&[OutputColumn]],
    pos: Option<u32>,
) -> Result<usize> {
    let (name, qualified) = match inner {
        Expr::Identifier(id) => (b.ident(id), false),
        Expr::CompoundIdentifier(parts) => match parts.last() {
            Some(id) => (b.ident(id), true),
            None => return Err(diag::setop_order_by_expression(pos)),
        },
        _ => return Err(diag::setop_order_by_expression(pos)),
    };
    let matches: Vec<usize> = output.iter().enumerate().filter(|(_, c)| c.name == name).map(|(i, _)| i).collect();
    match matches.as_slice() {
        [] if qualified => Err(diag::setop_order_by_expression(pos)),
        [] => Err(setop_missing_column(&name, leaves, pos)),
        [one] => Ok(*one),
        _ => Err(diag::output_name_ambiguous("ORDER BY", &name, pos)),
    }
}

/// PG `errorMissingColumn` for an unqualified ORDER BY name of a set operation: the leaves are
/// range-table entries `*SELECT* N` (numbered from 1 in left-to-right order), and a leaf column
/// with that name explains why the name is not usable here.
pub(super) fn setop_missing_column(name: &str, leaves: &[&[OutputColumn]], pos: Option<u32>) -> PgError {
    let base = diag::undefined_column(None, name, pos);
    let holders: Vec<usize> =
        leaves.iter().enumerate().filter(|(_, cols)| cols.iter().any(|c| c.name == name)).map(|(i, _)| i + 1).collect();
    match holders.as_slice() {
        [] => base,
        [one] => base.with_detail(format!(
            "There is a column named \"{name}\" in table \"*SELECT* {one}\", but it cannot be referenced from this part of the query."
        )),
        _ => base
            .with_detail(format!(
                "There are columns named \"{name}\", but they are in tables that cannot be referenced from this part of the query."
            ))
            .with_hint("Try using a table-qualified name."),
    }
}

/// Bind a LIMIT / OFFSET / FETCH count, coerced to int8. A NULL constant means no limit.
fn bind_count_expr(b: &mut Binder, e: &Expr, ec: ExprCtx, what: &str) -> Result<Option<BoundExpr>> {
    let pos = b.pos(e);
    let bound = bind_expr(b, e, ec)?;
    let coerced = coerce_to_specific(b, &BoundArg::new(bound, pos), TypeId::INT8, what)?;
    if matches!(coerced.kind, ExprKind::Const(Datum::Null)) {
        Ok(None)
    } else {
        Ok(Some(coerced))
    }
}

/// DISTINCT ON prefix rule (PG `transformDistinctOnClause`). `on` = target indexes of the DISTINCT ON
/// expressions in written order, `sort` = target indexes of the ORDER BY keys in order. Ok when the
/// ORDER BY keys that match DISTINCT ON form a leading run and every DISTINCT ON expression is either
/// already a sort key or can follow the sort keys. `Err(j)` names the offending DISTINCT ON expression.
pub(super) fn check_distinct_on_prefix(on: &[usize], sort: &[usize]) -> std::result::Result<(), usize> {
    let mut skipped = false;
    for &s in sort {
        match on.iter().position(|&o| o == s) {
            Some(j) => {
                if skipped {
                    return Err(j);
                }
            }
            None => skipped = true,
        }
    }
    for (j, &o) in on.iter().enumerate() {
        if sort.contains(&o) {
            continue;
        }
        if skipped {
            return Err(j);
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Error builders (PG 18.6 wording)
// ---------------------------------------------------------------------------------------------

/// 42601 `non-integer constant in ORDER BY` (`clause` = ORDER BY | DISTINCT ON | GROUP BY).
pub(super) fn non_integer_constant(clause: &str, pos: Option<u32>) -> PgError {
    diag::syntax(format!("non-integer constant in {clause}"), pos)
}

/// 42883 `could not identify an ordering operator for type X` + HINT (parse_oper.c).
pub(super) fn no_ordering_op(type_name: String, pos: Option<u32>) -> PgError {
    diag::with_position(
        PgError::new(SqlState::UNDEFINED_FUNCTION, format!("could not identify an ordering operator for type {type_name}"))
            .with_hint("Use an explicit ordering operator or modify the query."),
        pos,
    )
}

/// 42883 `could not identify an equality operator for type X` (parse_oper.c).
pub(super) fn no_equality_op(type_name: String, pos: Option<u32>) -> PgError {
    diag::with_position(
        PgError::new(SqlState::UNDEFINED_FUNCTION, format!("could not identify an equality operator for type {type_name}")),
        pos,
    )
}

/// 42809 `operator X is not a valid ordering operator` + HINT (parse_clause.c, USING form).
pub(super) fn invalid_ordering_op(op: &str, pos: Option<u32>) -> PgError {
    diag::with_position(
        PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("operator {op} is not a valid ordering operator"))
            .with_hint("Ordering operators must be \"<\" or \">\" members of btree operator families."),
        pos,
    )
}

/// 2201W `row count cannot be null in FETCH FIRST ... WITH TIES clause`.
pub(super) fn with_ties_null_error() -> PgError {
    PgError::new(
        SqlState::INVALID_ROW_COUNT_IN_LIMIT_CLAUSE,
        "row count cannot be null in FETCH FIRST ... WITH TIES clause",
    )
}
