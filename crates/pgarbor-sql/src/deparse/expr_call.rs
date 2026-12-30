//! Function, operator, boolean, CASE, aggregate, window, and compound expression deparsing helpers.

use pgarbor_common::{Oid, PgError, Result};
use pgarbor_types::cast::CastStep;
use pgarbor_types::catalog_data::AggKind;
use pgarbor_types::text::format::quote_identifier;
use pgarbor_types::{oids, registry, Datum, TypeId};

use super::ops::{
    arith_rank, function_display_name, implicit_coercion_operand, named_args, op_name, op_name_for, operand,
    own_paren, push_args, row_fields, sort_list, type_display_name, Parent,
};
use super::{coercion, const_expr, expr, is_two_step, join_row_name, push_named, require_explain, DeparseCtx};
use crate::ir::{
    Aggref, BoolExpr, BoolOp, BoolTestKind, BooleanTest, BoundExpr, CaseExpr, CastExpr, CoercionForm, CollateExpr,
    ColumnRef, DistinctFrom, ExprKind, FieldSelect, FuncCallExpr, GroupingExpr, JsonAgg, NullTest, OpExpr,
    RowCompare, RowCompareKind, RowExpr, ScalarArrayOp, SqlValueOp, SubLinkKind, SubscriptExpr, WindowFunc,
};

/// `pg_collation_for(any)`, the call `COLLATION FOR (expr)` becomes (`binder::expr_misc::PG_COLLATION_FOR`).
const PG_COLLATION_FOR: Oid = 3162;

pub(super) fn null_test(ctx: &DeparseCtx, n: &NullTest, out: &mut String) -> Result<()> {
    own_paren(ctx, '(', out);
    operand(ctx, &n.arg, Parent::Other, true, out)?;
    // A scalar test of a composite value has no `IS NULL` spelling (PG `get_rule_expr`). PG's
    // `type_is_rowtype` also counts a domain over a composite, so the base type decides.
    let base = pgarbor_types::registry::base_type(ctx.env, n.arg.ty.oid);
    let composite = !n.row_semantics
        && (base == pgarbor_types::oids::RECORD
            || pgarbor_types::registry::type_info(ctx.env, base).is_ok_and(|t| t.is_composite()));
    out.push_str(match (composite, n.is_null) {
        (false, true) => " IS NULL",
        (false, false) => " IS NOT NULL",
        (true, true) => " IS NOT DISTINCT FROM NULL",
        (true, false) => " IS DISTINCT FROM NULL",
    });
    own_paren(ctx, ')', out);
    Ok(())
}

pub(super) fn boolean_test(ctx: &DeparseCtx, b: &BooleanTest, out: &mut String) -> Result<()> {
    own_paren(ctx, '(', out);
    operand(ctx, &b.arg, Parent::Other, false, out)?;
    out.push_str(match b.test {
        BoolTestKind::IsTrue => " IS TRUE",
        BoolTestKind::IsNotTrue => " IS NOT TRUE",
        BoolTestKind::IsFalse => " IS FALSE",
        BoolTestKind::IsNotFalse => " IS NOT FALSE",
        BoolTestKind::IsUnknown => " IS UNKNOWN",
        BoolTestKind::IsNotUnknown => " IS NOT UNKNOWN",
    });
    own_paren(ctx, ')', out);
    Ok(())
}

pub(super) fn distinct_from(ctx: &DeparseCtx, d: &DistinctFrom, out: &mut String) -> Result<()> {
    // PG keeps `IS NOT DISTINCT FROM` as a NOT over the distinct test and prints it that way.
    own_paren(ctx, '(', out);
    if d.negated {
        out.push_str("NOT ");
        own_paren(ctx, '(', out);
    }
    operand(ctx, &d.left, Parent::Other, true, out)?;
    out.push_str(" IS DISTINCT FROM ");
    operand(ctx, &d.right, Parent::Other, true, out)?;
    if d.negated {
        own_paren(ctx, ')', out);
    }
    own_paren(ctx, ')', out);
    Ok(())
}

pub(super) fn cast_expr(ctx: &DeparseCtx, e: &BoundExpr, c: &CastExpr, out: &mut String) -> Result<()> {
    match c.form {
        CoercionForm::Implicit => {
            // PG `EXPLAIN` displays `ConvertRowtypeExpr` (implicit `RecordCoerce` to a parent table's row type).
            if ctx.opts.explain
                && c.arg.ty.oid != e.ty.oid
                && e.ty.oid != oids::RECORD
                && matches!(c.plan.steps.as_slice(), [CastStep::RecordCoerce { .. }])
            {
                coercion(ctx, &c.arg, e.ty, false, out)
            } else {
                operand(ctx, &c.arg, Parent::Other, false, out)
            }
        }
        CoercionForm::Explicit | CoercionForm::ExplicitCall => {
            // PG folds `textout(const)` to `cstring` before `record_in` in `CoerceViaIO`.
            if ctx.opts.explain
                && matches!(c.arg.kind, ExprKind::Const(Datum::Text(_)))
                && matches!(c.plan.steps.as_slice(), [CastStep::ViaIo { from, to }] if from.oid == oids::TEXT && ctx.env.type_info(to.oid).is_some_and(|t| t.is_composite()))
            {
                let mut arg = c.arg.clone();
                arg.ty = TypeId::of(oids::CSTRING);
                coercion(ctx, &arg, e.ty, false, out)
            } else {
                coercion(ctx, &c.arg, e.ty, is_two_step(c, e.ty), out)
            }
        }
    }
}

pub(super) fn collate_expr(ctx: &DeparseCtx, e: &BoundExpr, c: &CollateExpr, out: &mut String) -> Result<()> {
    // The planner puts the collation into a constant and makes a conversion of what is around another value.
    if ctx.opts.explain && !c.arg.is_const() {
        return coercion(ctx, &c.arg, e.ty, false, out);
    }
    if ctx.opts.explain {
        expr(ctx, &c.arg, out)?;
        out.push_str(" COLLATE ");
        let name = ctx.catalog.format_collation(c.collation);
        out.push_str(&name.ok_or_else(|| PgError::internal("collation not found"))?);
        return Ok(());
    }
    own_paren(ctx, '(', out);
    operand(ctx, &c.arg, Parent::Other, true, out)?;
    out.push_str(" COLLATE ");
    let name = ctx.catalog.format_collation(c.collation);
    out.push_str(&name.ok_or_else(|| PgError::internal("collation not found"))?);
    own_paren(ctx, ')', out);
    Ok(())
}

pub(super) fn row_expr(ctx: &DeparseCtx, e: &BoundExpr, r: &RowExpr, out: &mut String) -> Result<()> {
    if let Some(name) = join_row_name(ctx, Some(e)) {
        out.push_str(&name);
        out.push_str(".*");
        return Ok(());
    }
    out.push_str("ROW(");
    // The fields of a row of a named type are those of its attributes: a dropped one is not
    // written, and one that the type gained since is a bare NULL (PG `get_rule_expr`).
    let attributes = ctx.env.composite_fields(registry::base_type(ctx.env, e.ty.oid));
    let dropped = |i: usize| attributes.as_ref().is_some_and(|a| a.get(i).is_some_and(|f| f.dropped));
    for (n, (_, field)) in r.args.iter().enumerate().filter(|(i, _)| !dropped(*i)).enumerate() {
        if n > 0 {
            out.push_str(", ");
        }
        if field.ty == TypeId::UNKNOWN && matches!(field.kind, ExprKind::Const(Datum::Null)) {
            out.push_str("NULL");
            continue;
        }
        expr(ctx, field, out)?;
        // PG `get_rule_expr_toplevel`: a bare `t.*` in a row would expand to the columns of `t`.
        if matches!(&field.kind, ExprKind::Column(c) if c.attnum == 0) {
            out.push_str("::");
            out.push_str(&type_display_name(ctx, field.ty)?);
        }
    }
    out.push(')');
    if r.explicit_cast {
        out.push_str("::");
        out.push_str(&type_display_name(ctx, TypeId::new(e.ty.oid, -1))?);
    }
    Ok(())
}

pub(super) fn field_select(ctx: &DeparseCtx, f: &FieldSelect, out: &mut String) -> Result<()> {
    // A column of the row a sub-plan returns is named by its place there.
    if let ExprKind::SubPlan(p) = &f.arg.kind
        && p.kind == SubLinkKind::Row {
            require_explain(ctx)?;
            ctx.namer.subplan(p.plan_id).ok_or_else(|| PgError::internal("could not deparse subplan"))?;
            let num = ctx.namer.subplan_number(p.plan_id);
            let initplan = ctx.namer.subplan_is_initplan(p.plan_id).unwrap_or(p.args.is_empty());
            let what = if initplan { "InitPlan" } else { "SubPlan" };
            out.push_str(&format!("({what} {num}).col{}", f.field));
            return Ok(());
        }
    let need_parens = !matches!(f.arg.kind, ExprKind::Subscript(_) | ExprKind::FieldSelect(_));
    if need_parens {
        out.push('(');
    }
    expr(ctx, &f.arg, out)?;
    if need_parens {
        out.push(')');
    }
    out.push('.');
    // The composite type can be a table's, whose column may have been renamed since binding.
    if ctx.opts.explain && ctx.namer.dummy_record_fields() && f.arg.ty.oid == oids::RECORD {
        out.push_str(&format!("f{}", f.field));
        return Ok(());
    }
    let table = ctx.env.type_info(registry::base_type(ctx.env, f.arg.ty.oid)).map(|t| t.relid);
    let column = table
        .and_then(|oid| ctx.catalog.snapshot().relation(oid))
        .and_then(|r| r.columns.iter().find(|c| c.attnum == f.field));
    out.push_str(&quote_identifier(column.map_or(&f.field_name, |c| &c.name))?);
    Ok(())
}

pub(super) fn subscript_expr(ctx: &DeparseCtx, s: &SubscriptExpr, out: &mut String) -> Result<()> {
    // An implicit domain coercion of the container is not written, so a domain-typed column
    // subscripts without parentheses (PG prints the Var itself).
    let array = implicit_coercion_operand(&s.array);
    // A domain CHECK's `VALUE` is no column reference to PostgreSQL, so it takes parentheses (a
    // column of that name prints quoted).
    let domain_value = matches!(&array.kind, ExprKind::Column(c) if ctx.namer.column(c).as_deref() == Some("VALUE"));
    let need_parens =
        domain_value || !matches!(array.kind, ExprKind::Column(_) | ExprKind::InputRef(_) | ExprKind::FieldSelect(_));
    if need_parens {
        out.push('(');
    }
    expr(ctx, array, out)?;
    if need_parens {
        out.push(')');
    }
    for item in &s.subscripts {
        out.push('[');
        if s.is_slice {
            if let Some(lo) = &item.lower {
                expr(ctx, lo, out)?;
            }
            out.push(':');
            if let Some(hi) = &item.upper {
                expr(ctx, hi, out)?;
            }
        } else {
            match &item.lower {
                Some(ix) => expr(ctx, ix, out)?,
                None => return Err(PgError::internal("subscript without an index")),
            }
        }
        out.push(']');
    }
    Ok(())
}

pub(super) fn scalar_array_op(ctx: &DeparseCtx, s: &ScalarArrayOp, out: &mut String) -> Result<()> {
    own_paren(ctx, '(', out);
    operand(ctx, &s.left, Parent::Other, true, out)?;
    out.push(' ');
    let element = ctx.env.type_info(s.right.ty.oid).map_or(0, |t| t.elem);
    out.push_str(&op_name(ctx, &s.op, Some(s.left.ty.oid), element)?);
    out.push_str(if s.use_or { " ANY (" } else { " ALL (" });
    // PG: a bare sub-SELECT here would read back as `op ANY (SELECT ...)`.
    let scalar = matches!(&s.right.kind, ExprKind::SubLink(link) if link.kind == SubLinkKind::Scalar);
    operand(ctx, &s.right, Parent::Other, true, out)?;
    if scalar {
        out.push_str("::");
        out.push_str(&type_display_name(ctx, s.right.ty)?);
    }
    out.push(')');
    own_paren(ctx, ')', out);
    Ok(())
}

pub(super) fn row_compare(ctx: &DeparseCtx, r: &RowCompare, out: &mut String) -> Result<()> {
    out.push_str("(ROW(");
    row_fields(ctx, &r.left, out)?;
    out.push_str(") ");
    out.push_str(match r.kind {
        RowCompareKind::Lt => "<",
        RowCompareKind::Le => "<=",
        RowCompareKind::Gt => ">",
        RowCompareKind::Ge => ">=",
    });
    out.push_str(" ROW(");
    row_fields(ctx, &r.right, out)?;
    out.push_str("))");
    Ok(())
}

pub(super) fn grouping_expr(ctx: &DeparseCtx, g: &GroupingExpr, out: &mut String) -> Result<()> {
    let own_has_subplan = !g.exprs.is_empty()
        && g.exprs.len() == g.args.len()
        && g.exprs.iter().any(|x| x.any(&mut |part| matches!(part.kind, ExprKind::SubPlan(_))));
    if own_has_subplan {
        out.push_str("GROUPING(");
        for (i, arg) in g.exprs.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            expr(ctx, arg, out)?;
        }
        out.push(')');
        return Ok(());
    }
    let key = |&index: &usize| match g.levels_up {
        0 => ctx.namer.grouping_key(index).or_else(|| super::query::grouping_key(index, 0)),
        up => super::query::grouping_key(index, up),
    };
    let keys: Option<Vec<String>> = g.args.iter().map(key).collect();
    let keys = keys.ok_or_else(|| PgError::internal("GROUPING outside of its grouped query"))?;
    out.push_str(&format!("GROUPING({})", keys.join(", ")));
    Ok(())
}

pub(super) fn sql_value(ctx: &DeparseCtx, e: &BoundExpr, op: &SqlValueOp, out: &mut String) -> Result<()> {
    if let SqlValueOp::LostColumn { rt_index, levels_up, attnum, has, .. } = op {
        return match has {
            // PG `ruleutils.c` `get_variable`: view/rule deparsing emits "?dropped?column?" for a lost column,
            // while EXPLAIN uses the plan range table's column name (falling back only if no name exists).
            None if !ctx.opts.explain => {
                out.push_str("\"?dropped?column?\"");
                Ok(())
            }
            _ => {
                let column = ColumnRef { rt_index: *rt_index, levels_up: *levels_up, attnum: *attnum, pos: 0 };
                match ctx.namer.column(&column) {
                    Some(name) => {
                        out.push_str(&name);
                        Ok(())
                    }
                    None if has.is_none() => {
                        out.push_str("\"?dropped?column?\"");
                        Ok(())
                    }
                    None => push_named(out, None),
                }
            }
        };
    }
    let typmod = e.ty.typmod;
    let text = match op {
        SqlValueOp::CurrentDate => "CURRENT_DATE".to_string(),
        SqlValueOp::CurrentTime if typmod >= 0 => format!("CURRENT_TIME({typmod})"),
        SqlValueOp::CurrentTime => "CURRENT_TIME".to_string(),
        SqlValueOp::CurrentTimestamp if typmod >= 0 => format!("CURRENT_TIMESTAMP({typmod})"),
        SqlValueOp::CurrentTimestamp => "CURRENT_TIMESTAMP".to_string(),
        SqlValueOp::LocalTime if typmod >= 0 => format!("LOCALTIME({typmod})"),
        SqlValueOp::LocalTime => "LOCALTIME".to_string(),
        SqlValueOp::LocalTimestamp if typmod >= 0 => format!("LOCALTIMESTAMP({typmod})"),
        SqlValueOp::LocalTimestamp => "LOCALTIMESTAMP".to_string(),
        SqlValueOp::CurrentRole => "CURRENT_ROLE".to_string(),
        SqlValueOp::CurrentUser => "CURRENT_USER".to_string(),
        SqlValueOp::SessionUser => "SESSION_USER".to_string(),
        SqlValueOp::User => "USER".to_string(),
        SqlValueOp::CurrentCatalog => "CURRENT_CATALOG".to_string(),
        SqlValueOp::CurrentSchema => "CURRENT_SCHEMA".to_string(),
        SqlValueOp::LostColumn { .. } => return Err(PgError::internal("lost column printed as a value")),
    };
    out.push_str(&text);
    Ok(())
}

pub(super) fn func_call(ctx: &DeparseCtx, f: &FuncCallExpr, ty: TypeId, out: &mut String) -> Result<()> {
    // The planner added how the column's row keeps its values.
    if f.packed_arg && f.args.len() > 1 {
        let shown = FuncCallExpr { args: f.args[..1].to_vec(), ..f.clone() };
        return func_call(ctx, &shown, ty, out);
    }
    if f.is_cast_call && f.args.len() == 1 {
        return coercion(ctx, &f.args[0], ty, false, out);
    }
    // PG `COERCE_SQL_SYNTAX` `COLLATION FOR (expr)`: the call `pg_collation_for(expr)` (oid 3162).
    if f.func == PG_COLLATION_FOR && f.args.len() == 1 {
        out.push_str("COLLATION FOR (");
        expr(ctx, &f.args[0], out)?;
        out.push(')');
        return Ok(());
    }
    if f.func == 6311 && f.args.is_empty() {
        out.push_str("SYSTEM_USER");
        return Ok(());
    }
    if f.sql_normalize && crate::deparse::sql_syntax::call(ctx, f, out)? {
        return Ok(());
    }
    // PG `COERCE_SQL_SYNTAX`: `EXTRACT(field FROM src)`; the field is the constant the binder put first.
    if f.sql_extract && f.args.len() == 2
        && let ExprKind::Const(field) = &f.args[0].kind
            && let Some(field) = field.as_str() {
                out.push_str("EXTRACT(");
                out.push_str(field);
                out.push_str(" FROM ");
                expr(ctx, &f.args[1], out)?;
                out.push(')');
                return Ok(());
            }
    // PG `COERCE_SQL_SYNTAX` `timezone`: `(ts AT TIME ZONE zone)` (the binder put the zone first) and `(ts AT LOCAL)`.
    if f.sql_at_time_zone && f.args.len() == 2 {
        out.push('(');
        operand(ctx, &f.args[1], Parent::Other, false, out)?;
        out.push_str(" AT TIME ZONE ");
        operand(ctx, &f.args[0], Parent::Other, false, out)?;
        out.push(')');
        return Ok(());
    }
    if f.sql_at_local && f.args.len() == 1 {
        out.push('(');
        operand(ctx, &f.args[0], Parent::Other, false, out)?;
        out.push_str(" AT LOCAL)");
        return Ok(());
    }
    out.push_str(&function_display_name(ctx, f.func, &f.name, &f.args, f.variadic)?);
    out.push('(');
    match f.written_args.as_deref().filter(|_| !ctx.opts.explain) {
        Some(written) => named_args(ctx, written, &f.args, f.variadic, out)?,
        None => push_args(ctx, &f.args, f.variadic, out)?,
    }
    out.push(')');
    Ok(())
}

pub(super) fn op_expr(ctx: &DeparseCtx, op: &OpExpr, out: &mut String) -> Result<()> {
    let name = op_name_for(ctx, &op.op, &op.args)?;
    let rank = arith_rank(ctx, op);
    own_paren(ctx, '(', out);
    match op.args.as_slice() {
        [l, r] => {
            operand(ctx, l, Parent::Op { rank, first: true }, true, out)?;
            out.push(' ');
            out.push_str(&name);
            out.push(' ');
            operand(ctx, r, Parent::Op { rank, first: false }, true, out)?;
        }
        [a] => {
            out.push_str(&name);
            out.push(' ');
            operand(ctx, a, Parent::Op { rank, first: true }, true, out)?;
        }
        _ => return Err(PgError::internal("operator expression needs one or two operands")),
    }
    own_paren(ctx, ')', out);
    Ok(())
}

pub(super) fn bool_expr(ctx: &DeparseCtx, b: &BoolExpr, out: &mut String) -> Result<()> {
    match b.op {
        BoolOp::And | BoolOp::Or => {
            if b.args.is_empty() {
                return Err(PgError::internal("boolean expression without operands"));
            }
            let sep = if b.op == BoolOp::And { " AND " } else { " OR " };
            own_paren(ctx, '(', out);
            for (i, a) in b.args.iter().enumerate() {
                if i > 0 {
                    out.push_str(sep);
                }
                operand(ctx, a, Parent::Bool(b.op), false, out)?;
            }
            own_paren(ctx, ')', out);
        }
        BoolOp::Not => {
            if b.args.len() != 1 {
                return Err(PgError::internal("NOT needs exactly one operand"));
            }
            own_paren(ctx, '(', out);
            out.push_str("NOT ");
            operand(ctx, &b.args[0], Parent::Bool(BoolOp::Not), false, out)?;
            own_paren(ctx, ')', out);
        }
    }
    Ok(())
}

pub(super) fn case_expr(ctx: &DeparseCtx, e: &BoundExpr, c: &CaseExpr, out: &mut String) -> Result<()> {
    let layout = super::query::CaseLayout::open(out);
    if let Some(arg) = &c.arg {
        out.push(' ');
        expr(ctx, arg, out)?;
    }
    for arm in &c.arms {
        layout.branch(out, "WHEN");
        match (&c.arg, &arm.cond.kind) {
            // Simple form: the condition is `CaseTestValue = value`; print only the value.
            (Some(_), ExprKind::Op(op)) => match op.args.as_slice() {
                [l, r] if matches!(l.kind, ExprKind::CaseTestValue) => expr(ctx, r, out)?,
                _ => return Err(PgError::internal("simple CASE arm without CaseTestValue")),
            },
            _ => expr(ctx, &arm.cond, out)?,
        }
        out.push_str(" THEN ");
        expr(ctx, &arm.result, out)?;
    }
    layout.branch(out, "ELSE");
    match &c.default {
        Some(d) => expr(ctx, d, out)?,
        None => const_expr(ctx, &Datum::Null, e.ty, 0, out)?,
    }
    layout.end(out);
    Ok(())
}

pub(super) fn window_expr(ctx: &DeparseCtx, w: &WindowFunc, json: Option<(JsonAgg, &BoundExpr)>, out: &mut String) -> Result<()> {
    // A plan names the window where it shows the call: the constructor around it takes the name from there.
    let planned = json.and_then(|(_, call)| ctx.namer.merged_column(call).or_else(|| ctx.namer.window_call(call)));
    let planned = planned.as_deref().and_then(|text| text.rsplit_once(" OVER ")).map(|(_, name)| name.trim_end_matches(')').to_string());
    let over = planned
        .or_else(|| super::query::window_over(w.window))
        .ok_or_else(|| PgError::unimplemented("SQL-43", "window function deparse outside its query"))?;
    let json = json.map(|(json, _)| json);
    match json {
        Some(json) => out.push_str(if json.object { "JSON_OBJECTAGG" } else { "JSON_ARRAYAGG" }),
        None => out.push_str(&function_display_name(ctx, w.func, &w.name, &w.args, w.variadic)?),
    }
    out.push('(');
    if w.star {
        out.push('*');
    } else {
        if w.distinct {
            out.push_str("DISTINCT ");
        }
        match (json, w.args.as_slice()) {
            (Some(json), [key, value]) if json.object => {
                expr(ctx, key, out)?;
                out.push_str(" : ");
                expr(ctx, value, out)?;
            }
            _ => push_args(ctx, &w.args, w.variadic, out)?,
        }
    }
    if let Some(json) = json {
        crate::deparse::json::aggregate_clauses(ctx, json, out)?;
    }
    out.push(')');
    if let Some(f) = &w.filter {
        out.push_str(" FILTER (WHERE ");
        expr(ctx, f, out)?;
        out.push(')');
    }
    out.push_str(" OVER ");
    out.push_str(&over);
    Ok(())
}

pub(super) fn agg_expr(ctx: &DeparseCtx, a: &Aggref, json: Option<JsonAgg>, out: &mut String) -> Result<()> {
    if let Some(json) = json {
        out.push_str(if json.object { "JSON_OBJECTAGG(" } else { "JSON_ARRAYAGG(" });
    } else {
        out.push_str(&function_display_name(ctx, a.agg, &a.name, &a.args, a.variadic)?);
        out.push('(');
    }
    match a.kind {
        AggKind::Normal => {
            if a.star {
                out.push('*');
            } else {
                if a.distinct {
                    out.push_str("DISTINCT ");
                }
                match (json, a.args.as_slice()) {
                    (Some(json), [key, value]) if json.object => {
                        expr(ctx, key, out)?;
                        out.push_str(" : ");
                        expr(ctx, value, out)?;
                    }
                    _ => push_args(ctx, &a.args, a.variadic, out)?,
                }
                if !a.order_by.is_empty() {
                    out.push_str(" ORDER BY ");
                    sort_list(ctx, &a.order_by, out)?;
                }
            }
            if let Some(json) = json {
                crate::deparse::json::aggregate_clauses(ctx, json, out)?;
            }
            out.push(')');
        }
        AggKind::OrderedSet | AggKind::Hypothetical => {
            if a.order_by.is_empty() {
                return Err(PgError::internal("ordered-set aggregate without WITHIN GROUP keys"));
            }
            push_args(ctx, &a.direct_args, false, out)?;
            out.push_str(") WITHIN GROUP (ORDER BY ");
            sort_list(ctx, &a.order_by, out)?;
            out.push(')');
        }
    }
    if let Some(f) = &a.filter {
        out.push_str(" FILTER (WHERE ");
        expr(ctx, f, out)?;
        out.push(')');
    }
    Ok(())
}
