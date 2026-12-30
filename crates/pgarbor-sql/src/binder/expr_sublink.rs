//! Sub-select expressions (SQL-15). PG references: `parse_expr.c` (`transformSubLink`),
//! `parse_clause.c`, `parse_oper.c` (`make_scalar_array_op`), `analyze.c` (`transformSelectStmt` for
//! the nested query), `parse_expr.c` (`transformArrayExpr` for `ARRAY(select)`).
//!
//! The sub-query is bound with `select::bind_query` WITHOUT popping the enclosing scopes: it opens a
//! new scope on `b.scopes`, so references to enclosing queries become `Column{levels_up >= 1}`
//! (correlation). Set `has_sublinks` on the enclosing scope. Sub-links are rejected where
//! `!ec.sublinks_ok` (0A000 `cannot use subquery in <clause>`; PG wording for DEFAULT/CHECK:
//! `cannot use subquery in DEFAULT expression` / `cannot use subquery in check constraint`).
//!
//! | SQL | `SubLinkKind` | rules |
//! |---|---|---|
//! | `EXISTS (q)` | `Exists` | `ty` boolean; the query's select list is irrelevant (not validated for type); `NOT EXISTS` -> `Bool(Not)` |
//! | `(q)` scalar | `Scalar` | exactly one output column else 42601 `subquery must return only one column` (`diag::subquery_one_column`); `ty` = that column's type (unknown -> text) |
//! | `x IN (q)` / `x = ANY (q)` / `x <op> ANY\|SOME (q)` | `Any` | `test` = x; per-column operator resolved with `expr_ops::resolve_named_op(op, test_type, column_type)`; IN uses `=`; `NOT IN` -> `Bool(Not)` over `Any(=)`; row tests `(a,b) IN (select x,y)` need matching width: 42601 `subquery has too many columns` / `subquery has too few columns` (`diag::subquery_column_count`) |
//! | `x <op> ALL (q)` | `All` | like ANY |
//! | `ARRAY(q)` | `Array` | one column; `ty` = array of the column type |
//! | `(a,b) = (q)` | `Row` | width must match; comparison expanded like row comparison |
//! The nested `BoundQuery` is stored in `SubLink::subquery`. LATERAL-ish references to the enclosing
//! FROM items of the SAME level are not visible (a sub-select in WHERE sees the enclosing query's
//! full namespace as outer scope, which is what `levels_up` means).
//! `InUnnest { expr, array_expr }` (BigQuery) -> 42601.
//!
//! ## Implementation notes
//! * Order of checks follows PG `transformSubLink`: the sub-link context check, then the sub-select
//!   analysis, then the single-column check (EXPR/ARRAY), then the left operand, then the width check
//!   and the per-column operators.
//! * Operator resolution goes through `expr_ops::make_op` with a placeholder right operand typed as
//!   the sub-select column. `resolve_named_op` returns only the `OpRef`, but the sub-link needs the
//!   coerced left operand and the operator's right operand type as well, and `make_op` carries both
//!   (`args[0]` / `args[1].ty`). The `OpRef` of the resulting `Op` node is the one stored in `ops`.
//! * When the operator's right operand type differs from the sub-select column type, the column
//!   itself is cast in the sub-select's target list (`coerce_output_column`). Set-operation and
//!   VALUES bodies have no single target list to rewrite, so that case is 0A000.

use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_types::catalog_data::CastContext;
use pgarbor_types::registry::{array_type_of, is_array_type};
use pgarbor_types::{oids, TypeEnv, TypeId};
use sqlparser::ast::{BinaryOperator, Expr, Query};

use super::coerce;
use super::context::{Binder, BoundArg, ExprCtx};
use super::expr_ops::{self, CmpOperand};
use super::select::{self, QueryCtx};
use crate::diag::{self, ExprClause};
use crate::ir::{BoundExpr, BoundQuery, CoercionForm, ExprKind, OpRef, QueryBody, RowExpr, SubLink, SubLinkKind};

/// Bind a nested query as an expression sub-link body (opens/closes its scope; result type checks
/// are the callers'). `ec` is the context of the expression that holds the sub-link: it decides whether
/// an aggregate of the enclosing level may be written inside the sub-select.
pub fn bind_nested_query(b: &mut Binder, q: &Query, ec: ExprCtx) -> Result<BoundQuery> {
    let depth = std::mem::replace(&mut b.agg_depth, 0);
    let outer = b.scopes.last_mut().map(|s| s.sublink_ctx.replace((ec, depth)));
    let bound = select::bind_query(b, q, &QueryCtx::default());
    b.agg_depth = depth;
    if let (Some(scope), Some(outer)) = (b.scopes.last_mut(), outer) {
        scope.sublink_ctx = outer;
    }
    bound
}

/// `Expr::Exists { subquery, negated }`.
pub fn bind_exists(b: &mut Binder, q: &Query, negated: bool, ec: ExprCtx) -> Result<BoundExpr> {
    let pos = b.pos(q);
    check_sublinks_allowed(ec, pos)?;
    let sub = bind_nested_query(b, q, ec)?;
    b.scope_mut()?.has_sublinks = true;
    let link = sub_link_expr(SubLinkKind::Exists, sub, TypeId::BOOL);
    Ok(if negated { BoundExpr::not(link) } else { link })
}

/// `Expr::Subquery(q)` scalar sub-select.
pub fn bind_scalar_subquery(b: &mut Binder, q: &Query, ec: ExprCtx) -> Result<BoundExpr> {
    let pos = b.pos(q);
    // PG reports a scalar sub-link at its opening parenthesis (`SubLink.location`).
    check_sublinks_allowed(ec, open_paren_pos(b, pos))?;
    let mut sub = bind_nested_query(b, q, ec)?;
    if sub.width() != 1 {
        return Err(diag::subquery_one_column(open_paren_pos(b, pos)));
    }
    if sub.output[0].ty.oid == oids::UNKNOWN {
        coerce_output_column(b, &mut sub, 0, TypeId::TEXT, pos)?;
    }
    let ty = sub.output[0].ty;
    b.scope_mut()?.has_sublinks = true;
    Ok(sub_link_expr(SubLinkKind::Scalar, sub, ty))
}

/// The sub-select of `(1, 2) = (SELECT a, b ...)`, a row constructor of `width` fields compared with a
/// sub-select (PG `ROWCOMPARE_SUBLINK`, located at the operator): one `FieldSelect` per output column of
/// a single `SubLink{Row}` (NULL when the sub-select returns no row, 21000 for more than one).
pub fn bind_row_operand_subquery(
    b: &mut Binder,
    q: &Query,
    width: usize,
    op_pos: Option<u32>,
    ec: ExprCtx,
) -> Result<Vec<BoundExpr>> {
    check_sublinks_allowed(ec, op_pos)?;
    let mut sub = bind_nested_query(b, q, ec)?;
    if sub.width() != width {
        return Err(diag::subquery_column_count(width < sub.width(), op_pos));
    }
    for i in 0..width {
        if sub.output[i].ty.oid == oids::UNKNOWN {
            coerce_output_column(b, &mut sub, i, TypeId::TEXT, op_pos)?;
        }
    }
    let tys = sub.output_types();
    b.scope_mut()?.has_sublinks = true;
    let whole = sub_link_expr(SubLinkKind::Row, sub, TypeId::of(oids::RECORD));
    let mut fields: Vec<BoundExpr> = Vec::with_capacity(width);
    for (i, ty) in tys.into_iter().enumerate() {
        let field = i16::try_from(i + 1).map_err(|_| PgError::internal("sub-select row has too many columns"))?;
        let select = crate::ir::FieldSelect { arg: whole.clone(), field, field_name: format!("f{field}") };
        fields.push(BoundExpr::new(ExprKind::FieldSelect(Box::new(select)), ty));
    }
    Ok(fields)
}

/// The sub-link a field of [`bind_row_operand_subquery`] selects from.
pub(super) fn selected_row_link(field: &BoundExpr) -> Option<SubLink> {
    let ExprKind::FieldSelect(select) = &field.kind else { return None };
    match &select.arg.kind {
        ExprKind::SubLink(link) => Some((**link).clone()),
        _ => None,
    }
}

/// The comparison of a row with the one row of a sub-select, as one sub-link: `test` of a `SubLink{Row}` is
/// the whole comparison, whose fields read `link` (the same sub-query). The sub-select runs once however
/// many of its columns the comparison reads (PG `ROWCOMPARE_SUBLINK` and its `testexpr`).
pub(super) fn row_compare_link(link: SubLink, compared: BoundExpr) -> BoundExpr {
    let ty = compared.ty;
    let link = SubLink { test: Some(Box::new(compared)), ..link };
    BoundExpr::new(ExprKind::SubLink(Box::new(link)), ty)
}

/// `Expr::InSubquery { expr, subquery, negated }`; `op_pos` is the position of `IN` (or `NOT`).
pub fn bind_in_subquery(b: &mut Binder, e: &Expr, q: &Query, negated: bool, op_pos: Option<u32>, ec: ExprCtx) -> Result<BoundExpr> {
    check_sublinks_allowed(ec, op_pos)?;
    let mut sub = bind_nested_query(b, q, ec)?;
    let left = bind_test_side(b, e, ec)?;
    let test = compare_to_subquery(b, left, "=", &mut sub, op_pos)?;
    b.scope_mut()?.has_sublinks = true;
    let link = quantified_link(SubLinkKind::Any, test, sub);
    Ok(if negated { BoundExpr::not(link) } else { link })
}

/// Parameters for [`bind_any_all_subquery`].
pub struct QuantifiedSubquery<'a> {
    pub left: &'a Expr,
    pub op: &'a BinaryOperator,
    pub marked: Option<&'a str>,
    pub query: &'a Query,
    pub is_all: bool,
    pub op_pos: Option<u32>,
}

/// `AnyOp`/`AllOp` whose right side is `Expr::Subquery`.
/// `marked` is the operator the parser carries beside the sub-query, when sqlparser cannot quantify it.
pub fn bind_any_all_subquery(b: &mut Binder, sub: QuantifiedSubquery<'_>, ec: ExprCtx) -> Result<BoundExpr> {
    let QuantifiedSubquery { left, op, marked, query: q, is_all, op_pos } = sub;
    check_sublinks_allowed(ec, op_pos)?;
    let op_name = match marked {
        Some(name) => name.to_string(),
        None => operator_name(op, op_pos)?,
    };
    let mut sub = bind_nested_query(b, q, ec)?;
    let left = bind_test_side(b, left, ec)?;
    let test = compare_to_subquery(b, left, &op_name, &mut sub, op_pos)?;
    b.scope_mut()?.has_sublinks = true;
    Ok(quantified_link(if is_all { SubLinkKind::All } else { SubLinkKind::Any }, test, sub))
}

/// Position of the `(` that opens a parenthesized sub-select whose query starts at `pos` (PG
/// `SubLink.location` is the opening parenthesis). Falls back to `pos` when no `(` precedes it.
pub(super) fn open_paren_pos(b: &Binder, pos: Option<u32>) -> Option<u32> {
    let start = pos?;
    let chars: Vec<char> = b.src.text().chars().collect();
    // `start` is a 1-based character position: the character before the query is at index `start - 2`.
    let mut idx = (start as usize).checked_sub(2)?;
    loop {
        match chars.get(idx) {
            Some(c) if c.is_whitespace() => idx = idx.checked_sub(1)?,
            Some('(') => return Some(idx as u32 + 1),
            _ => return pos,
        }
    }
}

/// `ARRAY(select ...)`; `pos` is the position of `ARRAY`.
pub fn bind_array_subquery(b: &mut Binder, q: &Query, pos: Option<u32>, ec: ExprCtx) -> Result<BoundExpr> {
    check_sublinks_allowed(ec, pos)?;
    let mut sub = bind_nested_query(b, q, ec)?;
    if sub.width() != 1 {
        return Err(diag::subquery_one_column(pos));
    }
    if sub.output[0].ty.oid == oids::UNKNOWN {
        coerce_output_column(b, &mut sub, 0, TypeId::TEXT, pos)?;
    }
    let elem = sub.output[0].ty;
    let env: &dyn TypeEnv = b.env;
    // PG get_promoted_array_type: an array-valued column makes the (multidimensional) array type itself.
    let promoted = array_type_of(env, elem.oid).or_else(|| is_array_type(env, elem.oid).then_some(elem.oid));
    let array_oid = match promoted {
        Some(oid) => oid,
        None => {
            let mut e = PgError::new(
                SqlState::UNDEFINED_OBJECT,
                format!("could not find array type for data type {}", b.type_name(elem)),
            );
            e.position = pos;
            return Err(e);
        }
    };
    b.scope_mut()?.has_sublinks = true;
    Ok(sub_link_expr(SubLinkKind::Array, sub, TypeId { oid: array_oid, typmod: -1 }))
}

// ---------------------------------------------------------------------------------------------
// Private helpers
// ---------------------------------------------------------------------------------------------

/// Build the `SubLink` expression node.
fn sub_link_expr(kind: SubLinkKind, sub: BoundQuery, ty: TypeId) -> BoundExpr {
    let link = SubLink { kind, test: None, ops: Vec::new(), eq_ops: Vec::new(), subquery: std::sync::Arc::new(sub) };
    BoundExpr::new(ExprKind::SubLink(Box::new(link)), ty)
}

/// Build the node of `test op ANY/ALL (sub)`.
fn quantified_link(kind: SubLinkKind, test: RowTest, sub: BoundQuery) -> BoundExpr {
    let RowTest { test, ops, eq_ops } = test;
    let link = SubLink { kind, test: Some(Box::new(test)), ops, eq_ops, subquery: std::sync::Arc::new(sub) };
    BoundExpr::new(ExprKind::SubLink(Box::new(link)), TypeId::BOOL)
}

/// Reject sub-links in expression contexts that forbid them (PG `transformSubLink` switch on
/// `p_expr_kind`). The message names the clause with PG's wording for the sub-link check.
pub(super) fn check_sublinks_allowed(ec: ExprCtx, pos: Option<u32>) -> Result<()> {
    if ec.sublinks_ok {
        return Ok(());
    }
    let mut e = PgError::new(
        SqlState::FEATURE_NOT_SUPPORTED,
        format!("cannot use subquery in {}", sublink_clause_name(ec.clause)),
    );
    e.position = pos;
    Err(e)
}

/// Clause wording of `cannot use subquery in <clause>` (PG `transformSubLink`, one string per kind).
fn sublink_clause_name(clause: ExprClause) -> &'static str {
    match clause {
        ExprClause::CheckConstraint | ExprClause::DomainCheck => "check constraint",
        ExprClause::ColumnDefault => "DEFAULT expression",
        ExprClause::IndexExpression => "index expression",
        ExprClause::IndexPredicate => "index predicate",
        ExprClause::StatisticsExpression => "statistics expression",
        ExprClause::ExecuteParameter => "EXECUTE parameter",
        ExprClause::CallArgument => "CALL argument",
        ExprClause::CopyWhere => "COPY FROM WHERE condition",
        ExprClause::GeneratedColumn => "column generation expression",
        ExprClause::PolicyExpression => "policy expression",
        ExprClause::TriggerWhen => "trigger WHEN condition",
        ExprClause::AlterColumnType => "transform expression",
        // The sub-link check says the singular where the other messages of this clause say the plural.
        ExprClause::Other("partition key expressions") => "partition key expression",
        other => other.name(),
    }
}

/// PG operator spelling of the comparison operator of `ANY`/`ALL` (`expr_ops` module docs).
/// Operators that cannot be used as a sub-link comparison are 0A000.
fn operator_name(op: &BinaryOperator, pos: Option<u32>) -> Result<String> {
    let name: &str = match op {
        BinaryOperator::Eq => "=",
        BinaryOperator::NotEq => "<>",
        BinaryOperator::Lt => "<",
        BinaryOperator::Gt => ">",
        BinaryOperator::LtEq => "<=",
        BinaryOperator::GtEq => ">=",
        BinaryOperator::Plus => "+",
        BinaryOperator::Minus => "-",
        BinaryOperator::Multiply => "*",
        BinaryOperator::Divide => "/",
        BinaryOperator::Modulo => "%",
        BinaryOperator::StringConcat => "||",
        BinaryOperator::BitwiseOr => "|",
        BinaryOperator::BitwiseAnd => "&",
        BinaryOperator::BitwiseXor => "#",
        BinaryOperator::PGBitwiseXor => "#",
        BinaryOperator::PGBitwiseShiftLeft => "<<",
        BinaryOperator::PGBitwiseShiftRight => ">>",
        BinaryOperator::PGExp => "^",
        BinaryOperator::PGOverlap => "&&",
        BinaryOperator::PGRegexMatch => "~",
        BinaryOperator::PGRegexIMatch => "~*",
        BinaryOperator::PGRegexNotMatch => "!~",
        BinaryOperator::PGRegexNotIMatch => "!~*",
        BinaryOperator::PGLikeMatch => "~~",
        BinaryOperator::PGILikeMatch => "~~*",
        BinaryOperator::PGNotLikeMatch => "!~~",
        BinaryOperator::PGNotILikeMatch => "!~~*",
        BinaryOperator::PGStartsWith => "^@",
        BinaryOperator::Arrow => "->",
        BinaryOperator::LongArrow => "->>",
        BinaryOperator::HashArrow => "#>",
        BinaryOperator::HashLongArrow => "#>>",
        BinaryOperator::AtAt => "@@",
        BinaryOperator::AtArrow => "@>",
        BinaryOperator::ArrowAt => "<@",
        BinaryOperator::HashMinus => "#-",
        BinaryOperator::AtQuestion => "@?",
        BinaryOperator::Question => "?",
        BinaryOperator::QuestionAnd => "?&",
        BinaryOperator::QuestionPipe => "?|",
        BinaryOperator::DoubleHash => "##",
        BinaryOperator::LtDashGt => "<->",
        BinaryOperator::AndLt => "&<",
        BinaryOperator::AndGt => "&>",
        BinaryOperator::PGCustomBinaryOperator(parts) => return Ok(parts.join(".")),
        _ => return Err(diag::unsupported_construct("this operator in ANY/ALL (subquery)", pos)),
    };
    Ok(name.to_string())
}

/// Bind the left side of `x IN (q)` / `x op ANY (q)`: one argument per field of a row constructor
/// (unknown literals stay unknown and take the type of the sub-select column), else a single one.
fn bind_test_side(b: &mut Binder, e: &Expr, ec: ExprCtx) -> Result<Vec<BoundArg>> {
    Ok(match expr_ops::bind_cmp_operand(b, e, ec)? {
        CmpOperand::Row(fields, _) => fields,
        CmpOperand::Scalar(arg) => vec![arg],
    })
}

/// Resolved ANY/ALL/IN test: the coerced left side and the operators applied to each column.
struct RowTest {
    test: BoundExpr,
    ops: Vec<OpRef>,
    eq_ops: Vec<OpRef>,
}

/// Compare the bound left operands with the columns of the sub-select (ANY/ALL/IN test). Checks the
/// width (PG `transformSubLink`: 42601 `subquery has too many columns` when the left side is
/// narrower, `subquery has too few columns` when it is wider) and resolves one operator per column
/// pair (PG `make_row_comparison_op`: each must yield boolean, and several columns need an operator
/// with a row meaning).
fn compare_to_subquery(
    b: &mut Binder,
    left: Vec<BoundArg>,
    op_name: &str,
    sub: &mut BoundQuery,
    pos: Option<u32>,
) -> Result<RowTest> {
    let width = sub.width();
    if left.len() != width {
        return Err(diag::subquery_column_count(left.len() < width, pos));
    }
    if width == 0 {
        let e = PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "cannot compare rows of zero length");
        return Err(diag::with_position(e, pos));
    }
    let mut test_args: Vec<BoundExpr> = Vec::with_capacity(width);
    let mut ops: Vec<OpRef> = Vec::with_capacity(width);
    let mut eq_ops: Vec<OpRef> = Vec::new();
    let mut right_casts: Vec<(usize, TypeId)> = Vec::new();
    for (i, left) in left.into_iter().enumerate() {
        let col_ty = sub.output[i].ty;
        let probe = BoundArg::new(BoundExpr::input_ref(0, col_ty), None);
        let resolved = expr_ops::row_pair_op(b, op_name, left, probe, pos)?;
        let op_expr = match resolved.kind {
            ExprKind::Op(op_expr) => *op_expr,
            _ => return Err(PgError::internal("sub-link: operator resolution built no operator node")),
        };
        let mut args = op_expr.args;
        let right = args.pop().ok_or_else(|| PgError::internal("sub-link: operator without right operand"))?;
        let left_arg = args.pop().ok_or_else(|| PgError::internal("sub-link: operator without left operand"))?;
        if right.ty.oid != col_ty.oid {
            right_casts.push((i, right.ty));
        }
        if width > 1 {
            match op_expr.op.name.as_str() {
                "=" | "<>" => {}
                "<" | "<=" | ">" | ">=" => eq_ops.push(expr_ops::row_equality_op(b, &op_expr.op, left_arg.ty, right.ty, pos)?),
                other => return Err(diag::row_operator_uninterpretable(other, pos)),
            }
        }
        test_args.push(left_arg);
        ops.push(op_expr.op);
    }
    for (index, target) in right_casts {
        coerce_output_column(b, sub, index, target, pos)?;
    }
    let test = match (width > 1, test_args.pop()) {
        // A one-field row is compared like its field.
        (false, Some(only)) => only,
        (true, Some(last)) => {
            test_args.push(last);
            let names: Vec<String> = (1..=width).map(|i| format!("f{i}")).collect();
            BoundExpr::new(ExprKind::Row(Box::new(RowExpr { args: test_args, names, explicit_cast: false, join_alias: None, version: None })), TypeId::RECORD)
        }
        (_, None) => return Err(PgError::internal("sub-link: missing test expression")),
    };
    Ok(RowTest { test, ops, eq_ops })
}

/// Coerce output column `index` of a sub-select to `target` by casting its target-list entry, and
/// update the output type. VALUES and set operations get a SELECT around them to hold the cast.
fn coerce_output_column(b: &mut Binder, sub: &mut BoundQuery, index: usize, target: TypeId, pos: Option<u32>) -> Result<()> {
    if sub.output[index].ty.oid == target.oid {
        return Ok(());
    }
    if !matches!(sub.body, QueryBody::Select(_)) {
        super::setop::wrap_in_select(sub)?;
    }
    let QueryBody::Select(sel) = &mut sub.body else {
        return Err(PgError::internal("sub-link: sub-select without a target list"));
    };
    let entry = sel
        .target_list
        .iter_mut()
        .filter(|t| !t.junk)
        .nth(index)
        .ok_or_else(|| PgError::internal("sub-link: output column without a target entry"))?;
    let arg = BoundArg::new(entry.expr.clone(), pos);
    let coerced = coerce::coerce_strict(b, &arg, target, CastContext::Implicit, CoercionForm::Implicit)?;
    entry.expr = coerced;
    sub.output[index].ty = target;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::BoundStatement;
    use pgarbor_catalog::testing;
    use crate::{BindContext, BindSession};
    use pgarbor_types::context::IoConfig;

    #[test]
    fn operator_spelling_for_any_all() {
        assert_eq!(operator_name(&BinaryOperator::Eq, None).unwrap(), "=");
        assert_eq!(operator_name(&BinaryOperator::NotEq, None).unwrap(), "<>");
        assert_eq!(operator_name(&BinaryOperator::GtEq, None).unwrap(), ">=");
        assert_eq!(operator_name(&BinaryOperator::PGLikeMatch, None).unwrap(), "~~");
        assert_eq!(
            operator_name(&BinaryOperator::PGCustomBinaryOperator(vec!["pg_catalog".into(), "+".into()]), None)
                .unwrap(),
            "pg_catalog.+"
        );
        let err = operator_name(&BinaryOperator::And, Some(7)).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
        assert_eq!(err.position, Some(7));
    }

    #[test]
    fn sublink_context_messages() {
        let err = check_sublinks_allowed(ExprCtx::check(), Some(3)).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
        assert_eq!(err.message, "cannot use subquery in check constraint");
        assert_eq!(err.position, Some(3));

        let err = check_sublinks_allowed(ExprCtx::column_default(), None).unwrap_err();
        assert_eq!(err.message, "cannot use subquery in DEFAULT expression");

        assert!(check_sublinks_allowed(ExprCtx::where_(), None).is_ok());
        assert!(check_sublinks_allowed(ExprCtx::select_list(), None).is_ok());
    }

    /// Bind one statement against the bootstrapped catalog. Needs the parser and the binder
    /// lease bodies (SQL-01, SQL-05, SQL-10, SQL-11, SQL-16) to be implemented.
    fn bind_text(sql: &str) -> Result<BoundStatement> {
        let (_kv, env) = testing::bootstrapped()?;
        let stmts = crate::parse(sql)?;
        let ctx = BindContext {
            env: &env,
            session: BindSession { database: "postgres".to_string() },
            io_config: IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        Ok(crate::bind(&stmts[0], &ctx)?.statement)
    }

    fn first_target_kind(stmt: &BoundStatement) -> Option<&ExprKind> {
        match stmt {
            BoundStatement::Query(q) => q.as_select().and_then(|s| s.target_list.first()).map(|t| &t.expr.kind),
            _ => None,
        }
    }

    #[test]
    fn exists_binds_to_sublink() {
        let stmt = bind_text("select exists(select 1)").unwrap();
        match first_target_kind(&stmt) {
            Some(ExprKind::SubLink(link)) => assert_eq!(link.kind, SubLinkKind::Exists),
            other => panic!("expected an EXISTS sub-link, got {other:?}"),
        }
    }

    #[test]
    fn scalar_subquery_rejects_two_columns() {
        let err = bind_text("select (select 1, 2)").unwrap_err();
        assert_eq!(err.sqlstate, SqlState::SYNTAX_ERROR);
        assert_eq!(err.message, "subquery must return only one column");
    }

    #[test]
    fn in_subquery_rejects_too_many_columns() {
        let err = bind_text("select 1 in (select 1, 2)").unwrap_err();
        assert_eq!(err.sqlstate, SqlState::SYNTAX_ERROR);
        assert_eq!(err.message, "subquery has too many columns");
    }

    #[test]
    fn in_subquery_without_common_operator_is_42883() {
        let err = bind_text("select 1 in (select 'x')").unwrap_err();
        assert_eq!(err.sqlstate, SqlState::UNDEFINED_FUNCTION);
    }
}
