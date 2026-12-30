//! SubLink and SubPlan deparsing helpers.

use pgarbor_common::{PgError, Result};

use super::ops::{argument, op_name, operand, tested_type, Parent};
use super::query::deparse_query_inline;
use super::{expr, require_explain, DeparseCtx};
use crate::ir::{BoundExpr, BoundQuery, ColumnRef, DistinctSpec, ExprKind, QueryBody, RangeKind, RowCompareKind, SubLink, SubLinkKind, SubPlanRef};

fn push_query(ctx: &DeparseCtx, q: &BoundQuery, out: &mut String) -> Result<()> {
    let values = written_values(q);
    let text = deparse_query_inline(ctx, values.as_ref().unwrap_or(q))?;
    out.push_str(&text);
    Ok(())
}

/// A sub-link written as `(VALUES ...)` is parsed as `SELECT * FROM (VALUES ...) "*VALUES*"`
/// (`parser::values_subqueries`); this gives back the query as written.
fn written_values(q: &BoundQuery) -> Option<BoundQuery> {
    let QueryBody::Select(sel) = &q.body else { return None };
    let [entry] = sel.range_table.as_slice() else { return None };
    let all_columns = sel.target_list.iter().filter(|t| !t.junk).count() == entry.columns.len()
        && sel.target_list.iter().enumerate().all(|(i, t)| {
            matches!(&t.expr.kind, ExprKind::Column(c) if c.levels_up == 0 && usize::try_from(c.attnum).is_ok_and(|n| n == i + 1))
        });
    let bare = all_columns
        && sel.where_.is_none()
        && sel.having.is_none()
        && sel.group_by.exprs.is_empty()
        && sel.group_by.sets.is_none()
        && sel.windows.is_empty()
        && sel.distinct == DistinctSpec::None
        && q.ctes.is_empty();
    if !bare {
        return None;
    }
    match &entry.kind {
        RangeKind::Values { values } if entry.alias == "*VALUES*" => {
            Some(BoundQuery { body: QueryBody::Values(values.clone()), ..q.clone() })
        }
        // `(VALUES ... ORDER BY 1)` keeps its tail inside.
        // Removing the wrapper moves the VALUES one level out, so a child that reads an outer
        // column (or nests a sub-link) keeps the wrapper: its `levels_up` would be off by one.
        RangeKind::Subquery { query }
            if matches!(entry.alias.as_str(), "*VALUES*" | "unnamed_subquery")
                && matches!(query.body, QueryBody::Values(_))
                && q.order_by.is_empty()
                && q.limit.is_none()
                && q.offset.is_none()
                && !reads_outside(query) =>
        {
            Some((**query).clone())
        }
        _ => None,
    }
}

/// Whether a `VALUES` query reads a column of an enclosing query, or nests a sub-link or an aggregate
/// of one (their levels are relative to the query that holds them).
fn reads_outside(q: &BoundQuery) -> bool {
    let QueryBody::Values(values) = &q.body else { return true };
    let outside = |e: &BoundExpr| {
        e.any(&mut |x| match &x.kind {
            ExprKind::Column(c) => c.levels_up > 0,
            ExprKind::Aggref(a) => a.levels_up > 0,
            ExprKind::SubLink(_) | ExprKind::SubPlan(_) => true,
            _ => false,
        })
    };
    !q.ctes.is_empty()
        || values.rows.iter().flatten().any(outside)
        || q.limit.as_ref().is_some_and(outside)
        || q.offset.as_ref().is_some_and(outside)
}

pub(super) fn sublink_expr(ctx: &DeparseCtx, s: &SubLink, out: &mut String) -> Result<()> {
    match s.kind {
        SubLinkKind::Exists => {
            out.push_str("(EXISTS (");
            push_query(ctx, &s.subquery, out)?;
            out.push_str("))");
        }
        SubLinkKind::Scalar => {
            out.push('(');
            push_query(ctx, &s.subquery, out)?;
            out.push(')');
        }
        SubLinkKind::Array => {
            out.push_str("ARRAY(");
            push_query(ctx, &s.subquery, out)?;
            out.push(')');
        }
        SubLinkKind::Any | SubLinkKind::All => {
            let test = s.test.as_deref().ok_or_else(|| PgError::internal("ANY/ALL sub-select without a test"))?;
            let op = s.ops.first().ok_or_else(|| PgError::internal("ANY/ALL sub-select without an operator"))?;
            out.push('(');
            let right = s.subquery.output.first().map_or(0, |c| c.ty.oid);
            let name = op_name(ctx, op, Some(tested_type(test)), right)?;
            // PG `get_sublink_expr`: a row tested against several columns is a comparison per column,
            // printed as the bare list `(a, c) IN (...)`, not as `ROW(a, c) IN (...)`.
            match &test.kind {
                ExprKind::Row(r) if s.subquery.output.len() > 1 => {
                    out.push('(');
                    for (i, field) in r.args.iter().enumerate() {
                        if i > 0 {
                            out.push_str(", ");
                        }
                        argument(ctx, field, out)?;
                    }
                    out.push(')');
                }
                _ => operand(ctx, test, Parent::Other, true, out)?,
            }
            match (s.kind == SubLinkKind::Any, &*name) {
                (true, "=") => out.push_str(" IN ("),
                (any, name) => {
                    out.push(' ');
                    out.push_str(name);
                    out.push_str(if any { " ANY (" } else { " ALL (" });
                }
            }
            push_query(ctx, &s.subquery, out)?;
            out.push_str("))");
        }
        // Without a comparison it is `(a, b) = (SELECT ..)` of an UPDATE.
        SubLinkKind::Row if s.test.is_none() => {
            out.push('(');
            push_query(ctx, &s.subquery, out)?;
            out.push(')');
        }
        SubLinkKind::Row => row_comparison_sublink(ctx, s, out)?,
    }
    Ok(())
}

/// A row compared with a sub-select (PG `ROWCOMPARE_SUBLINK`): the binder's `test` is the comparison of each
/// column with a field of the sub-select's row, and what is printed is the row, the operator and the sub-select.
fn row_comparison_sublink(ctx: &DeparseCtx, s: &SubLink, out: &mut String) -> Result<()> {
    let malformed = || PgError::internal("deparse: malformed ROWCOMPARE_SUBLINK test expression");
    let Some(test) = s.test.as_deref() else { return Err(malformed()) };
    let (left, name): (Vec<&BoundExpr>, String) = match &test.kind {
        ExprKind::RowCompare(compare) => {
            let name = match compare.kind {
                RowCompareKind::Lt => "<",
                RowCompareKind::Le => "<=",
                RowCompareKind::Gt => ">",
                RowCompareKind::Ge => ">=",
            };
            (compare.left.iter().collect(), name.to_string())
        }
        _ => {
            let columns: Vec<&BoundExpr> = match &test.kind {
                ExprKind::Bool(b) => b.args.iter().collect(),
                _ => vec![test],
            };
            let mut left = Vec::with_capacity(columns.len());
            let mut name = String::new();
            for column in columns {
                let ExprKind::Op(o) = &column.kind else { return Err(malformed()) };
                let [own, selected] = o.args.as_slice() else { return Err(malformed()) };
                left.push(own);
                name = op_name(ctx, &o.op, Some(tested_type(own)), selected.ty.oid)?.to_string();
            }
            (left, name)
        }
    };
    out.push_str(if left.len() > 1 { "((" } else { "(ROW(" });
    for (i, column) in left.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        argument(ctx, column, out)?;
    }
    out.push_str(&format!(") {name} ( "));
    let mut query = String::new();
    push_query(ctx, &s.subquery, &mut query)?;
    out.push_str(query.trim_start());
    out.push_str("))");
    Ok(())
}

/// A planned sub-query, as PG's EXPLAIN refers to it (`get_rule_expr`, `T_SubPlan` and its output parameters): the
/// plan is shown elsewhere, so what is printed is how its result is used.
pub(super) fn subplan_expr(ctx: &DeparseCtx, p: &SubPlanRef, out: &mut String) -> Result<()> {
    require_explain(ctx)?;
    ctx.namer.subplan(p.plan_id).ok_or_else(|| PgError::internal("could not deparse subplan"))?;
    let number = ctx.namer.subplan_number(p.plan_id);
    let tested = matches!(p.kind, SubLinkKind::Any | SubLinkKind::All);
    // A sub-query with one result that takes no parameter from its immediate owner level runs as an init plan.
    let initplan = !tested && ctx.namer.subplan_is_initplan(p.plan_id).unwrap_or(p.args.is_empty());
    let plan = format!("{}SubPlan {number}", if p.use_hash { "hashed " } else { "" });
    // A row comparison shows what it compares (PG `ROWCOMPARE_SUBLINK`).
    if let (SubLinkKind::Row, Some(compared)) = (p.kind, &p.test) {
        out.push('(');
        expr(ctx, compared, out)?;
        out.push(')');
        return Ok(());
    }
    if tested {
        if let Some(inlined) = ctx.namer.subplan_test(p.plan_id) {
            struct TestParamNamer<'a> {
                inner: &'a dyn super::ColumnNamer,
                col: String,
            }
            impl super::ColumnNamer for TestParamNamer<'_> {
                fn column(&self, col: &ColumnRef) -> Option<String> { self.inner.column(col) }
                fn outer_column(&self, col: &ColumnRef) -> Option<String> { self.inner.outer_column(col) }
                fn column_name(&self, col: &ColumnRef) -> Option<String> { self.inner.column_name(col) }
                fn refnames(&self) -> Vec<String> { self.inner.refnames() }
                fn join_refname(&self, alias: &str) -> Option<String> { self.inner.join_refname(alias) }
                fn merged_size(&self) -> usize { self.inner.merged_size() }
                fn merged_column(&self, e: &BoundExpr) -> Option<String> { self.inner.merged_column(e) }
                fn input_ref(&self, index: u32) -> Option<String> { self.inner.input_ref(index) }
                fn window_call(&self, call: &BoundExpr) -> Option<String> { self.inner.window_call(call) }
                fn grouping_key(&self, index: usize) -> Option<String> { self.inner.grouping_key(index) }
                fn outer_ref(&self, outer: &crate::ir::OuterRef) -> Option<String> { self.inner.outer_ref(outer) }
                fn subplan(&self, plan_id: u32) -> Option<String> { self.inner.subplan(plan_id) }
                fn subplan_number(&self, plan_id: u32) -> u32 { self.inner.subplan_number(plan_id) }
                fn subplan_is_initplan(&self, plan_id: u32) -> Option<bool> { self.inner.subplan_is_initplan(plan_id) }
                fn subplan_test(&self, plan_id: u32) -> Option<&BoundExpr> { self.inner.subplan_test(plan_id) }
                fn dummy_record_fields(&self) -> bool { self.inner.dummy_record_fields() }
                fn param(&self, n: u32, qualified: bool) -> Option<String> {
                    if n == 0 { Some(self.col.clone()) } else { self.inner.param(n, qualified) }
                }
            }
            let namer = TestParamNamer { inner: ctx.namer, col: format!("({plan}).col1") };
            let test_ctx = DeparseCtx { env: ctx.env, catalog: ctx.catalog, namer: &namer, opts: ctx.opts, io: ctx.io };
            out.push_str(if p.kind == SubLinkKind::Any { "(ANY " } else { "(ALL " });
            expr(&test_ctx, inlined, out)?;
            out.push(')');
            return Ok(());
        }
        let test = p.test.as_deref().ok_or_else(|| PgError::internal("ANY/ALL subplan without a test"))?;
        let left: Vec<&BoundExpr> = match &test.kind {
            ExprKind::Row(row) if p.ops.len() > 1 => row.args.iter().collect(),
            _ => vec![test],
        };
        if left.len() != p.ops.len() {
            return Err(PgError::internal("ANY/ALL subplan with a test of another width"));
        }
        out.push_str(if p.kind == SubLinkKind::Any { "(ANY " } else { "(ALL " });
        if left.len() > 1 {
            out.push('(');
        }
        for (column, (left, op)) in left.iter().zip(&p.ops).enumerate() {
            if column > 0 {
                out.push_str(" AND ");
            }
            out.push('(');
            argument(ctx, left, out)?;
            let name = op_name(ctx, op, Some(tested_type(left)), tested_type(left))?;
            out.push_str(&format!(" {name} ({plan}).col{})", column + 1));
        }
        if left.len() > 1 {
            out.push(')');
        }
        out.push(')');
    } else if initplan {
        out.push_str(&format!("(InitPlan {number}).col1"));
    } else if p.kind == SubLinkKind::Row {
        // The hidden target list entry of `SET (a, b) = (SELECT ..)`; its columns are `FieldSelect`s.
        out.push_str(&format!("(rescan {plan})"));
    } else {
        match p.kind {
            SubLinkKind::Exists => out.push_str(&format!("EXISTS({plan})")),
            SubLinkKind::Array => out.push_str(&format!("ARRAY({plan})")),
            _ => out.push_str(&format!("({plan})")),
        }
    }
    Ok(())
}
