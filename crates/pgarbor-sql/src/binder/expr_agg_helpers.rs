//! Helper routines for aggregate, window, and `GROUPING()` binding.
use pgarbor_catalog::index_am;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::catalog_data::CastContext;
use pgarbor_types::compare::{self, is_orderable};
use pgarbor_types::resolve::func::ResolvedFunc;
use pgarbor_types::TypeId;
use sqlparser::ast::{
    DuplicateTreatment, Expr, Function, FunctionArg, FunctionArgExpr, FunctionArgumentClause, FunctionArgumentList,
    FunctionArguments, Ident, NullTreatment, ObjectName, ObjectNamePart, OrderByExpr, OrderBySort,
};

use super::super::coerce::{coerce_strict, coerce_to_boolean};
use super::super::context::{Binder, BoundArg, ExprCtx};
use super::super::expr::bind_expr;
use super::super::expr_func::{collation_name, explicit_collation};
use super::super::expr_ops::{op_ref, resolve_named_op};
use crate::diag::{self, ExprClause};
use crate::ir::{
    BoundExpr, BoundQuery, BoundSelect, BoundValues, CoercionForm, CteBody, ExprKind, FrameBound, FromItem,
    QueryBody, RangeKind, SortExpr,
};

/// The query level (0 = current) an aggregate with these bound arguments/filter belongs to:
/// the minimum `levels_up` over all `Column` nodes at the aggregate's own nesting (columns inside
/// sub-selects count with their level adjusted by the sub-select depth). No columns -> 0.
/// Pure helper over bound expressions (`BoundExpr::collect_columns`), fully testable.
///
/// Nested aggregate calls contribute their own level like PG's `check_agg_arguments_walker`, and
/// sub-selects are entered (a sub-select at depth `k` referencing `levels_up = L` contributes `L - k`
/// when `L >= k`).
pub fn aggregate_level(args: &[BoundExpr], filter: Option<&BoundExpr>) -> Result<u32> {
    let mut scan = LevelScan::default();
    for e in args.iter().chain(filter) {
        scan_expr(e, 0, &mut scan);
    }
    Ok(scan.min_level.unwrap_or(0))
}

// ---------------------------------------------------------------------------------------------
// Private helpers.
// ---------------------------------------------------------------------------------------------

/// Position of the aggregate nested in the arguments of the call at `pos` (PG `locate_agg_of_level`):
/// the first one after it in the text that the scope `owner` evaluates.
pub(super) fn nested_position(b: &Binder, owner: usize, pos: Option<u32>) -> Option<u32> {
    b.outer_agg_pos.iter().filter(|(scope, at)| *scope == owner && *at > pos).filter_map(|(_, at)| *at).min().or(pos)
}

/// Lowest level found and the levels of nested aggregates found.
#[derive(Default)]
pub(super) struct LevelScan {
    /// Minimum over variables and aggregates (PG `min_varlevel` / `min_agglevel`).
    pub(super) min_level: Option<u32>,
    /// Lowest variable level with the position of its first variable (0 = unknown).
    pub(super) min_var: Option<(u32, u32)>,
    /// Levels of every aggregate found in the arguments (for the nested-aggregate check).
    pub(super) agg_levels: Vec<u32>,
}

impl LevelScan {
    /// A variable reference `levels_up` levels out, seen at sub-select depth `depth`.
    fn note_var(&mut self, levels_up: u32, pos: u32, depth: u32) {
        if let Some(level) = levels_up.checked_sub(depth) {
            if self.min_var.is_none_or(|(lowest, _)| level < lowest) {
                self.min_var = Some((level, pos));
            }
            self.min_level = Some(self.min_level.map_or(level, |m| m.min(level)));
        }
    }

    /// A nested aggregate `levels_up` levels out, seen at sub-select depth `depth`.
    fn note_agg(&mut self, levels_up: u32, depth: u32) {
        if let Some(level) = levels_up.checked_sub(depth) {
            self.min_level = Some(self.min_level.map_or(level, |m| m.min(level)));
            self.agg_levels.push(level);
        }
    }
}

pub(super) fn scan_expr(e: &BoundExpr, depth: u32, sc: &mut LevelScan) {
    e.walk(&mut |n: &BoundExpr| {
        match &n.kind {
            ExprKind::Column(c) => sc.note_var(c.levels_up, c.pos, depth),
            ExprKind::Aggref(a) => sc.note_agg(a.levels_up, depth),
            ExprKind::SubLink(s) => scan_query(&s.subquery, depth + 1, &mut *sc),
            _ => {}
        }
        true
    });
}

fn scan_query(q: &BoundQuery, depth: u32, sc: &mut LevelScan) {
    // WITH queries and the arms of a set operation open one scope each, like the query's own body.
    for cte in &q.ctes {
        if let CteBody::Query(inner) = &cte.body {
            scan_query(inner, depth, &mut *sc);
        }
    }
    match &q.body {
        QueryBody::Select(s) => scan_select(s, depth, &mut *sc),
        QueryBody::Values(v) => scan_values(v, depth, &mut *sc),
        QueryBody::SetOp(op) => {
            scan_query(&op.left, depth, &mut *sc);
            scan_query(&op.right, depth, &mut *sc);
        }
    }
    if let Some(e) = &q.limit {
        scan_expr(e, depth, &mut *sc);
    }
    if let Some(e) = &q.offset {
        scan_expr(e, depth, &mut *sc);
    }
}

fn scan_select(s: &BoundSelect, depth: u32, sc: &mut LevelScan) {
    for entry in &s.range_table {
        match &entry.kind {
            RangeKind::Subquery { query } => scan_query(query, depth + 1, &mut *sc),
            RangeKind::Function { funcs, .. } => {
                for f in funcs {
                    scan_expr(&f.expr, depth, &mut *sc);
                }
            }
            RangeKind::Values { values } => scan_values(values, depth, &mut *sc),
            RangeKind::Relation { sample, .. } => {
                for e in sample.iter().flat_map(|s| s.exprs()) {
                    scan_expr(e, depth, &mut *sc);
                }
            }
            RangeKind::Computed { exprs, .. } => {
                for (_, e) in exprs {
                    scan_expr(e, depth, &mut *sc);
                }
            }
            RangeKind::Cte { .. } | RangeKind::Transition { .. } => {}
        }
    }
    for item in &s.from {
        scan_from(item, depth, &mut *sc);
    }
    for e in s.where_.iter().chain(s.having.iter()) {
        scan_expr(e, depth, &mut *sc);
    }
    for t in &s.target_list {
        scan_expr(&t.expr, depth, &mut *sc);
    }
    for w in &s.windows {
        for e in &w.partition_by {
            scan_expr(e, depth, &mut *sc);
        }
        for k in &w.order_by {
            scan_expr(&k.expr, depth, &mut *sc);
        }
        for bound in [&w.start, &w.end] {
            if let FrameBound::Preceding(e) | FrameBound::Following(e) = bound {
                scan_expr(e, depth, &mut *sc);
            }
        }
    }
}

fn scan_from(item: &FromItem, depth: u32, sc: &mut LevelScan) {
    match item {
        FromItem::Range(_) => {}
        FromItem::Join(j) => {
            scan_from(&j.left, depth, &mut *sc);
            scan_from(&j.right, depth, &mut *sc);
            if let Some(q) = &j.quals {
                scan_expr(q, depth, &mut *sc);
            }
        }
    }
}

fn scan_values(v: &BoundValues, depth: u32, sc: &mut LevelScan) {
    for row in &v.rows {
        for e in row {
            scan_expr(e, depth, &mut *sc);
        }
    }
}

/// Clauses of an aggregate or window call that this module handles.
pub(super) struct CallClauses<'a> {
    /// `ORDER BY` inside the call (plain aggregates only; `WITHIN GROUP` is `f.within_group`).
    pub(super) order_by: Vec<&'a OrderByExpr>,
    /// `FILTER (WHERE ..)` (or the GoogleSQL inline `WHERE` in the argument list).
    pub(super) filter: Option<&'a Expr>,
    /// `Some(true)` = IGNORE NULLS, `Some(false)` = RESPECT NULLS, `None` = not written.
    pub(super) ignore_nulls: Option<bool>,
}

pub(super) fn call_clauses(f: &Function, pos: Option<u32>) -> Result<CallClauses<'_>> {
    let mut out = CallClauses { order_by: Vec::new(), filter: f.filter.as_deref(), ignore_nulls: None };
    if let Some(n) = &f.null_treatment {
        out.ignore_nulls = Some(matches!(n, NullTreatment::IgnoreNulls));
    }
    if let Some(list) = arg_list(f) {
        for clause in &list.clauses {
            match clause {
                FunctionArgumentClause::OrderBy(items) => out.order_by.extend(items.iter()),
                FunctionArgumentClause::Where(e) => {
                    if out.filter.is_some() {
                        return Err(diag::unsupported_construct("a second FILTER clause", pos));
                    }
                    out.filter = Some(e);
                }
                FunctionArgumentClause::IgnoreOrRespectNulls(n) => {
                    out.ignore_nulls = Some(matches!(n, NullTreatment::IgnoreNulls));
                }
                _ => return Err(diag::unsupported_construct("this argument clause of an aggregate or window call", pos)),
            }
        }
    }
    Ok(out)
}

pub(super) fn arg_list(f: &Function) -> Option<&FunctionArgumentList> {
    match &f.args {
        FunctionArguments::List(l) => Some(l),
        _ => None,
    }
}

fn is_wildcard_arg(a: &FunctionArg) -> bool {
    matches!(a, FunctionArg::Unnamed(FunctionArgExpr::Wildcard))
}

/// `count(*)`: the only argument is the wildcard.
pub(super) fn is_star_call(f: &Function) -> bool {
    match arg_list(f) {
        Some(l) => matches!(l.args.as_slice(), [a] if is_wildcard_arg(a)),
        None => false,
    }
}

/// Number of non-wildcard arguments written in the call (direct arguments for ordered-set calls).
pub(super) fn positional_count(f: &Function) -> usize {
    arg_list(f).map_or(0, |l| l.args.iter().filter(|a| !is_wildcard_arg(a)).count())
}

pub(super) fn distinct_flag(f: &Function) -> bool {
    arg_list(f)
        .and_then(|l| l.duplicate_treatment.as_ref())
        .is_some_and(|d| matches!(d, DuplicateTreatment::Distinct))
}

/// Identifier text as PG folds it (unquoted names lower-cased).
fn ident_text(id: &Ident) -> String {
    if id.quote_style.is_some() {
        id.value.clone()
    } else {
        id.value.to_lowercase()
    }
}

/// `NameListToString` of a function name (`pg_catalog.sum`).
pub(super) fn qualified_name(name: &ObjectName) -> String {
    let parts: Vec<String> = name
        .0
        .iter()
        .filter_map(|p| match p {
            ObjectNamePart::Identifier(id) => Some(ident_text(id)),
            ObjectNamePart::Function(_) => None,
        })
        .collect();
    parts.join(".")
}

/// The unqualified (last) part of a function name.
pub(super) fn bare_name(name: &ObjectName) -> String {
    name.0
        .iter()
        .rev()
        .find_map(|p| match p {
            ObjectNamePart::Identifier(id) => Some(ident_text(id)),
            ObjectNamePart::Function(_) => None,
        })
        .unwrap_or_default()
}

pub(super) fn at(mut e: PgError, pos: Option<u32>) -> PgError {
    e.position = pos;
    e
}

pub(super) fn grouping_not_allowed(clause: ExprClause, pos: Option<u32>) -> PgError {
    at(PgError::new(SqlState::GROUPING_ERROR, format!("grouping operations are not allowed in {}", clause.name())), pos)
}

/// Bind one ORDER BY item expression (not yet coerced).
pub(super) fn bind_sort_key(b: &mut Binder, item: &OrderByExpr, ctx: ExprCtx) -> Result<BoundArg> {
    let pos = b.pos(&item.expr);
    let expr = bind_expr(b, &item.expr, ctx)?;
    Ok(BoundArg::new(expr, pos))
}

/// Bind the FILTER expression: boolean, aggregates/windows/SRFs not allowed.
pub(super) fn bind_filter(b: &mut Binder, e: &Expr) -> Result<BoundExpr> {
    let ctx = ExprCtx {
        clause: ExprClause::Other("FILTER"),
        aggs_ok: false,
        windows_ok: false,
        srf_ok: false,
        sublinks_ok: true,
        columns_ok: true,
    };
    let fpos = b.pos(e);
    let bound = bind_expr(b, e, ctx)?;
    coerce_to_boolean(b, &BoundArg::new(bound, fpos), "FILTER")
}

/// Coerce argument `idx` to the declared parameter type from the resolution.
pub(super) fn coerce_arg(b: &mut Binder, resolved: &ResolvedFunc, idx: usize, arg: &BoundArg) -> Result<BoundExpr> {
    let target: Oid = match resolved.coerce_to.get(idx).copied() {
        Some(oid) => oid,
        None => return Err(PgError::internal("aggregate call: missing argument coercion target")),
    };
    coerce_strict(b, arg, TypeId::of(target), CastContext::Implicit, CoercionForm::Implicit)
}

fn user_sort_op(b: &Binder, ty: TypeId, descending: bool) -> Result<Option<crate::ir::OpRef>> {
    index_am::user_sort_operator(b.env, ty.oid, descending).map(|op| op_ref(b, op)).transpose()
}

/// Sort key of an aggregate ORDER BY / WITHIN GROUP item: direction, null placement and the
/// `USING` operator (PG `addTargetToSortList`, `get_sort_group_operators`). Without `USING` the
/// type's default ordering operator is used at run time (`using_op: None`).
pub(super) fn make_sort(b: &mut Binder, item: &OrderByExpr, expr: BoundExpr, pos: Option<u32>) -> Result<SortExpr> {
    if item.with_fill.is_some() {
        return Err(diag::unsupported_construct("WITH FILL", pos));
    }
    let ty = expr.ty;
    let (descending, using_op) = match &item.options.sort {
        None | Some(OrderBySort::Asc) => (false, user_sort_op(b, ty, false)?),
        Some(OrderBySort::Desc) => (true, user_sort_op(b, ty, true)?),
        Some(OrderBySort::Using(name)) => {
            let op_name = super::super::expr_ops::using_operator_name(name);
            let op = resolve_named_op(b, &op_name, ty, ty, pos)?;
            (index_am::ordering_operator(b.env, op.op).unwrap_or(op_name == ">"), Some(op))
        }
    };
    if using_op.is_none() && (!is_orderable(b.env, ty)? || !compare::has_default_comparison(b.env, ty.oid)) {
        let msg = format!("could not identify an ordering operator for type {}", b.type_name(ty));
        return Err(at(PgError::new(SqlState::UNDEFINED_FUNCTION, msg), pos));
    }
    super::super::order::check_sort_entry_collation(b, &expr, &item.expr)?;
    let nulls_first = item.options.nulls_first.unwrap_or(descending);
    Ok(SortExpr { expr, descending, nulls_first, using_op })
}

/// Two explicit collations of a hypothetical argument and its WITHIN GROUP key conflict (42P21), reported at
/// the `COLLATE` clause of the key.
pub(super) fn hypothetical_collation_check(b: &Binder, key_expr: &Expr, hyp: &BoundArg, key: &BoundArg) -> Result<()> {
    let (Some(hc), Some(kc)) = (explicit_collation(&hyp.expr), explicit_collation(&key.expr)) else {
        return Ok(());
    };
    if hc == kc {
        return Ok(());
    }
    let msg = format!(
        "collation mismatch between explicit collations \"{}\" and \"{}\"",
        collation_name(b, hc)?,
        collation_name(b, kc)?
    );
    let mut inner = key_expr;
    while let Expr::Nested(e) = inner {
        inner = e;
    }
    let pos = match inner {
        Expr::Collate { expr, .. } => super::super::expr::collate_keyword_pos(b.src, expr),
        _ => super::super::expr::collate_keyword_pos(b.src, key_expr),
    }
    .or(key.pos);
    Err(diag::with_position(PgError::new(SqlState::COLLATION_MISMATCH, msg), pos))
}

/// Position of the `WITHIN` keyword of the `WITHIN GROUP (ORDER BY ...)` clause whose first sort key
/// is `first`: the last `within` written before the key (only `GROUP (ORDER BY` sits between them).
pub(super) fn within_keyword_pos(src: &crate::source::SourceMap, first: &Expr) -> Option<u32> {
    let start = src.byte_offset(sqlparser::ast::Spanned::span(first).start)?;
    let head = src.text().get(..start)?.to_ascii_lowercase();
    head.rfind("within").map(|at| src.pos_of_byte(at))
}
