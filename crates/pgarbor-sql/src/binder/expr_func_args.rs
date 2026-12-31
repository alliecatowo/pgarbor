//! Function call argument binding, variadic packing, default resolution, overload helpers,
//! and whole-row/default expression binding.
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::catalog_data::CastContext;
use pgarbor_types::resolve::func::{self, FuncCall, FuncCandidate, ResolvedFunc};
use pgarbor_types::resolve::polymorphic;
use pgarbor_types::{oids, registry, TypeId};
use sqlparser::ast::{
    DuplicateTreatment, Expr, Function, FunctionArg, FunctionArgExpr, FunctionArgumentClause,
    FunctionArguments, ObjectName,
};

use pgarbor_catalog::StoredExpr;
use super::super::coerce;
use super::super::context::{Binder, BoundArg, ExprCtx};
use super::super::expr::{bind_arg, bind_expr};
use super::super::scope;
use super::{resolve_and_build_call, ProcInfo, PG_CATALOG};
use crate::diag;
use crate::ir::{ArrayExpr, BoundExpr, CoercionForm, ExprKind};

/// Split the comma-separated default expression list of `pg_proc.proargdefaults` (commas inside
/// parentheses, brackets, string literals and quoted identifiers do not split).
pub(super) fn split_defaults(text: &str) -> Vec<String> {
    if text.trim().is_empty() {
        return Vec::new();
    }
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut depth: i32 = 0;
    let mut in_str = false;
    let mut in_ident = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if in_str {
            cur.push(c);
            if c == '\'' {
                if chars.peek() == Some(&'\'') {
                    cur.push('\'');
                    chars.next();
                } else {
                    in_str = false;
                }
            }
        } else if in_ident {
            cur.push(c);
            if c == '"' {
                in_ident = false;
            }
        } else {
            match c {
                '\'' => {
                    in_str = true;
                    cur.push(c);
                }
                '"' => {
                    in_ident = true;
                    cur.push(c);
                }
                '(' | '[' | '{' => {
                    depth += 1;
                    cur.push(c);
                }
                ')' | ']' | '}' => {
                    depth -= 1;
                    cur.push(c);
                }
                ',' if depth == 0 => {
                    out.push(cur.trim().to_string());
                    cur.clear();
                }
                _ => cur.push(c),
            }
        }
    }
    out.push(cur.trim().to_string());
    out
}

/// Coerce every supplied call argument to its resolved input type.
pub(super) fn coerce_call_args(b: &mut Binder, resolved: &ResolvedFunc, args: &[BoundArg]) -> Result<Vec<Option<BoundExpr>>> {
    let mut coerced: Vec<Option<BoundExpr>> = Vec::with_capacity(args.len());
    for (j, a) in args.iter().enumerate() {
        let target = TypeId::of(
            resolved
                .coerce_to
                .get(j)
                .copied()
                .ok_or_else(|| PgError::internal("binder: missing argument coercion target"))?,
        );
        let e = coerce::coerce_strict(b, a, target, CastContext::Implicit, CoercionForm::Implicit)?;
        coerced.push(Some(e));
    }
    Ok(coerced)
}

/// Place fixed arguments and pack trailing VARIADIC arguments into the final parameter slot.
pub(super) fn pack_variadic_args(
    b: &Binder,
    coerced: &mut [Option<BoundExpr>],
    slots: &mut [Option<BoundExpr>],
    resolved: &ResolvedFunc,
    nparams: usize,
    nargs: usize,
    pos: Option<u32>,
) -> Result<()> {
    let fixed = nparams
        .checked_sub(1)
        .ok_or_else(|| PgError::internal("variadic call without a variadic parameter"))?;
    if fixed + resolved.nvariadic != nargs {
        return Err(PgError::internal("binder: variadic argument count mismatch"));
    }
    let elem = resolved
        .coerce_to
        .get(fixed)
        .copied()
        .ok_or_else(|| PgError::internal("binder: missing variadic element coercion target"))?;
    if slots.len() <= fixed {
        return Err(PgError::internal("binder: variadic slot out of range"));
    }
    for (p, slot) in slots.iter_mut().enumerate().take(fixed) {
        *slot = Some(take_arg(coerced, p)?);
    }
    let mut elements: Vec<BoundExpr> = Vec::with_capacity(resolved.nvariadic);
    for j in fixed..nargs {
        elements.push(take_arg(coerced, j)?);
    }
    let arr = registry::array_type_of(b.env, elem).ok_or_else(|| {
        diag::with_position(
            PgError::new(
                SqlState::UNDEFINED_OBJECT,
                format!("could not find array type for data type {}", b.type_name(TypeId::of(elem))),
            ),
            pos,
        )
    })?;
    slots[fixed] = Some(BoundExpr::new(
        ExprKind::Array(Box::new(ArrayExpr { elements, elem_type: elem, multidims: false })),
        TypeId::of(arr),
    ));
    Ok(())
}

/// The call of a polymorphic function that leaves parameters to their defaults: the resolved call
/// and, per declared parameter, the type it resolved to.
pub(super) fn resolve_defaulted_call(
    b: &mut Binder,
    resolved: &ResolvedFunc,
    info: &ProcInfo,
    declared: &[Oid],
    args: &[BoundArg],
) -> Result<(ResolvedFunc, Vec<Oid>)> {
    let nparams = declared.len();
    let param_of = |j: usize| {
        if resolved.arg_order.len() == nparams {
            resolved.arg_order.iter().position(|i| *i == j)
        } else {
            Some(j)
        }
    };
    let mut actual: Vec<Option<Oid>> = vec![None; nparams];
    for (j, a) in args.iter().enumerate() {
        match param_of(j).and_then(|p| actual.get_mut(p)) {
            Some(slot) => *slot = Some(a.ty().oid),
            None => return Err(PgError::internal("binder: argument without a parameter")),
        }
    }
    let first_default = nparams.saturating_sub(info.arg_defaults.len());
    let mut types = Vec::with_capacity(nparams);
    for (p, t) in actual.into_iter().enumerate() {
        types.push(match t {
            Some(t) => t,
            None => match p.checked_sub(first_default).and_then(|i| info.arg_defaults.get(i)) {
                Some(stored) => bind_default(b, stored)?.ty.oid,
                None => return Err(PgError::internal("binder: argument without a default")),
            },
        });
    }
    let (targets, ret) =
        pgarbor_types::resolve::polymorphic::enforce_generic_type_consistency(b.env, &types, declared, info.ret)?;
    let mut call = resolved.clone();
    call.ret = TypeId::of(ret);
    for (j, to) in call.coerce_to.iter_mut().enumerate() {
        match param_of(j).and_then(|p| targets.get(p)) {
            Some(t) if *to != oids::ANY => *to = *t,
            _ => {}
        }
    }
    Ok((call, targets))
}

// ---------------------------------------------------------------------------------------------
// Private helpers
// ---------------------------------------------------------------------------------------------

/// Flags of the aggregate-only decorations of one call (checked for non-aggregates).
pub(super) struct CallFlags {
    pub(super) distinct: bool,
    pub(super) order_by: bool,
}

/// Is this argument the parser's `VARIADIC` marker (`SyntaxMarker::Variadic`)?
pub(in super::super) fn is_variadic_marker(b: &Binder, a: &FunctionArg) -> bool {
    variadic_marker(b, a).is_some()
}

fn variadic_marker<'a>(b: &'a Binder, a: &FunctionArg) -> Option<&'a crate::table_layout::SyntaxMarker> {
    let id = match a {
        FunctionArg::Named { name, .. } => Some(name),
        FunctionArg::ExprNamed { name: Expr::Identifier(id), .. } => Some(id),
        _ => None,
    }?;
    matches!(b.syntax_marker(id.span), Some(crate::table_layout::SyntaxMarker::Variadic { .. }))
        .then(|| b.syntax_marker(id.span))
        .flatten()
}

/// The parameter that a `VARIADIC name => expr` argument names.
pub(in super::super) fn variadic_arg_name(b: &Binder, a: &FunctionArg) -> Option<sqlparser::ast::Ident> {
    let id = match a {
        FunctionArg::Named { name, .. } => Some(name),
        FunctionArg::ExprNamed { name: Expr::Identifier(id), .. } => Some(id),
        _ => None,
    }?;
    match variadic_marker(b, a)? {
        crate::table_layout::SyntaxMarker::Variadic { name: Some(value), quoted } => Some(sqlparser::ast::Ident {
            value: value.clone(),
            quote_style: quoted.then_some('"'),
            span: id.span,
        }),
        _ => None,
    }
}

/// Note that a call names parameter `id`, which it may do once.
pub(in super::super) fn add_arg_name(b: &mut Binder, names: &[Option<String>], id: &sqlparser::ast::Ident) -> Result<Option<String>> {
    let n = b.ident(id);
    if names.iter().any(|x| x.as_deref() == Some(n.as_str())) {
        return Err(diag::syntax(format!("argument name \"{n}\" used more than once"), b.pos_span(id.span)));
    }
    Ok(Some(n))
}

/// Does the call use the VARIADIC keyword (`f(a, VARIADIC arr)`)? PG grammar allows it only as the
/// last argument, so a marker anywhere else is a syntax error.
pub(in super::super) fn variadic_call(b: &Binder, f: &Function, pos: Option<u32>) -> Result<bool> {
    let FunctionArguments::List(list) = &f.args else {
        return Ok(false);
    };
    let marks: Vec<usize> = list.args.iter().enumerate().filter(|(_, a)| is_variadic_marker(b, a)).map(|(i, _)| i).collect();
    match marks.as_slice() {
        [] => Ok(false),
        [i] if *i + 1 == list.args.len() => Ok(true),
        _ => Err(diag::syntax("syntax error", pos)),
    }
}

pub(super) fn call_flags(f: &Function, pos: Option<u32>) -> Result<CallFlags> {
    let mut flags = CallFlags { distinct: false, order_by: false };
    if let FunctionArguments::List(list) = &f.args {
        flags.distinct = list.duplicate_treatment == Some(DuplicateTreatment::Distinct);
        for c in &list.clauses {
            match c {
                FunctionArgumentClause::OrderBy(_) => flags.order_by = true,
                FunctionArgumentClause::IgnoreOrRespectNulls(_) => {}
                _ => return Err(diag::syntax("syntax error", pos)),
            }
        }
    }
    Ok(flags)
}

/// `f(*)`: the single wildcard argument.
pub(super) fn is_star_call(f: &Function) -> bool {
    match &f.args {
        FunctionArguments::List(list) => {
            list.duplicate_treatment.is_none()
                && list.clauses.is_empty()
                && matches!(list.args.as_slice(), [FunctionArg::Unnamed(FunctionArgExpr::Wildcard)])
        }
        _ => false,
    }
}

/// `t.*` as a call argument: the whole-row reference to `t` (PG `transformColumnRef`, `A_Star` after
/// a relation name). An unknown `t` reports the PG missing-FROM-entry error.
pub(in super::super) fn whole_row_arg(b: &mut Binder, name: &ObjectName) -> Result<BoundArg> {
    let q = b.qual(name)?;
    if q.catalog.is_none() && q.schema.is_none() {
        // `rec.*` names a PL/pgSQL row or record variable's whole row before any FROM item (PG
        // `plpgsql_post_column_ref`).
        // The FROM whole-row lookup is the hook's column side, so the configured conflict policy sees both.
        let var = super::super::plhook::resolve_with_hook(b.src, std::slice::from_ref(&q.name), "*", q.pos, || {
            Ok(scope::whole_row_qualified(b, None, &q.name, q.pos)?.map(|row| row.expr))
        })?;
        if let Some(e) = var {
            return Ok(BoundArg::new(e, q.pos));
        }
    }
    if let Some(cat) = &q.catalog
        && cat != &b.ctx.session.database {
            return Err(diag::cross_database(&format!("{cat}.{}.*", q.display()), q.pos));
        }
    // `f.p.*` names the parameter `p` of the routine `f` (PG `sql_fn_post_column_ref`): its whole value.
    // That hook runs only when the FROM lookup of `schema.name.*` finds nothing, so the FROM whole row is
    // the hook's column side and wins. PG 18.7 also allows a 3-part `current_db.schema.t.*`.
    let whole = match q.schema.clone() {
        Some(routine) if q.catalog.is_none() => super::super::plhook::resolve_with_hook(b.src, &[routine], &q.name, q.pos, || {
            Ok(scope::whole_row_qualified(b, q.schema_str(), &q.name, q.pos)?.map(|row| row.expr))
        })?,
        _ => scope::whole_row_qualified(b, q.schema_str(), &q.name, q.pos)?.map(|row| row.expr),
    };
    if let Some(e) = whole {
        return Ok(BoundArg::new(e, q.pos));
    }
    let mut local = q;
    local.catalog = None;
    let _ = scope::expand_star(b, Some(&local), local.pos)?;
    Err(PgError::internal("whole-row reference resolution mismatch"))
}

/// Named/positional argument binding of a call (module docs step 3). WITHIN GROUP sort keys are
/// appended after the explicit arguments, as PG's `ParseFuncOrColumn` does (`fargs` = direct
/// arguments ++ WITHIN GROUP expressions).
pub(super) fn bind_call_args(b: &mut Binder, f: &Function, ec: ExprCtx, pos: Option<u32>) -> Result<(Vec<BoundArg>, Vec<Option<String>>)> {
    let mut args: Vec<BoundArg> = Vec::new();
    let mut names: Vec<Option<String>> = Vec::new();
    match &f.args {
        FunctionArguments::None => {}
        FunctionArguments::Subquery(_) => return Err(diag::syntax("syntax error", pos)),
        FunctionArguments::List(list) => {
            let mut seen_named = false;
            for a in &list.args {
                if is_variadic_marker(b, a) {
                    // The last argument, with or without a name; the variadic flag itself comes from
                    // `variadic_call`.
                    let (FunctionArg::Named { arg: FunctionArgExpr::Expr(e), .. }
                    | FunctionArg::ExprNamed { arg: FunctionArgExpr::Expr(e), .. }) = a
                    else {
                        return Err(diag::syntax("syntax error", pos));
                    };
                    let name = match variadic_arg_name(b, a) {
                        Some(id) => add_arg_name(b, &names, &id)?,
                        None if seen_named => {
                            return Err(diag::syntax("positional argument cannot follow named argument", super::super::ddl_function::variadic_pos(b, e)));
                        }
                        None => None,
                    };
                    args.push(bind_arg(b, e, ec)?);
                    names.push(name);
                    continue;
                }
                match a {
                    FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => {
                        if seen_named {
                            return Err(diag::syntax("positional argument cannot follow named argument", b.pos(e)));
                        }
                        let arg = bind_arg(b, e, ec)?;
                        args.push(arg);
                        names.push(None);
                    }
                    FunctionArg::Unnamed(FunctionArgExpr::QualifiedWildcard(name)) => {
                        if seen_named {
                            return Err(diag::syntax("positional argument cannot follow named argument", pos));
                        }
                        let arg = whole_row_arg(b, name)?;
                        args.push(arg);
                        names.push(None);
                    }
                    FunctionArg::Named { name, arg: FunctionArgExpr::Expr(e), .. } => {
                        seen_named = true;
                        let name = add_arg_name(b, &names, name)?;
                        let arg = bind_arg(b, e, ec)?;
                        args.push(arg);
                        names.push(name);
                    }
                    FunctionArg::ExprNamed { name: Expr::Identifier(id), arg: FunctionArgExpr::Expr(e), .. } => {
                        seen_named = true;
                        let name = add_arg_name(b, &names, id)?;
                        let arg = bind_arg(b, e, ec)?;
                        args.push(arg);
                        names.push(name);
                    }
                    _ => return Err(diag::syntax("syntax error", pos)),
                }
            }
        }
    }
    for ob in &f.within_group {
        let arg = bind_arg(b, &ob.expr, ec)?;
        args.push(arg);
        names.push(None);
    }
    Ok((args, names))
}

/// Overload resolution against an already listed candidate set.
pub(super) fn resolve_with(
    b: &Binder,
    cands: &[FuncCandidate],
    name: &str,
    arg_types: Vec<Oid>,
    arg_names: Vec<Option<String>>,
    variadic_kw: bool,
    pos: Option<u32>,
) -> Result<ResolvedFunc> {
    let call = FuncCall { name: name.to_string(), arg_types, arg_names, variadic_keyword: variadic_kw };
    let found = func::resolve_function(b.env, &call, cands).map_err(|e| {
        // PG `enforce_generic_type_consistency` reports no error position.
        if e.sqlstate == SqlState::DATATYPE_MISMATCH { e } else { diag::with_position(e, pos) }
    })?;
    // A call in a query, unlike the lookup of a support function by declared types, needs the element
    // type of an `anyarray` value.
    if call.arg_types.contains(&oids::ANYARRAY) && found.ndefaults_used == 0 && found.nvariadic == 0
        && let Some(cand) = cands.iter().find(|c| c.oid == found.oid) {
            // Named arguments: the declared types by call position.
            let mut declared = cand.arg_types.clone();
            for (param, arg) in found.arg_order.iter().enumerate() {
                if let (Some(slot), Some(t)) = (declared.get_mut(*arg), cand.arg_types.get(param)) {
                    *slot = *t;
                }
            }
            polymorphic::check_pseudo_anyarray_input(&call.arg_types, &declared, cand.ret)?;
        }
    Ok(found)
}

/// `pg_catalog.<name>(args)` through [`resolve_and_build_call`].
pub(super) fn pg_call(b: &mut Binder, name: &str, args: Vec<BoundArg>, pos: Option<u32>, ec: ExprCtx) -> Result<BoundExpr> {
    let n = args.len();
    resolve_and_build_call(
        b,
        super::CallSpec { schema: Some(PG_CATALOG), name, args, arg_names: vec![None; n], variadic_kw: false, pos },
        ec,
    )
}

/// PG `ParseFuncOrColumn`: an undefined aggregate call with more than one ORDER BY item is a
/// misplaced ORDER BY (`string_agg(k ORDER BY k, ',')`), reported with its own HINT.
/// PG reports `VARIADIC argument must be an array` at the argument that is not an array (the one
/// after `VARIADIC`, which is the last argument of the call).
pub(super) fn variadic_array_error(b: &Binder, e: PgError, f: &Function) -> PgError {
    if e.message != func::VARIADIC_NOT_ARRAY {
        return e;
    }
    let FunctionArguments::List(list) = &f.args else {
        return e;
    };
    let pos = list.args.last().and_then(|a| {
        let arg = match a {
            FunctionArg::Named { arg, .. } | FunctionArg::ExprNamed { arg, .. } | FunctionArg::Unnamed(arg) => arg,
        };
        match arg {
            FunctionArgExpr::Expr(x) => b.pos(x),
            _ => None,
        }
    });
    diag::with_position(e, pos)
}

pub(super) fn misplaced_order_by(e: PgError, f: &Function) -> PgError {
    let FunctionArguments::List(list) = &f.args else {
        return e;
    };
    let order_items: usize = list
        .clauses
        .iter()
        .map(|c| match c {
            FunctionArgumentClause::OrderBy(items) => items.len(),
            _ => 0,
        })
        .sum();
    if e.sqlstate == SqlState::UNDEFINED_FUNCTION && order_items > 1 && f.within_group.is_empty() {
        return e.with_hint(
            "No aggregate function matches the given name and argument types. Perhaps you misplaced ORDER BY; ORDER BY must appear after all regular arguments of the aggregate.",
        );
    }
    e
}

/// Take the coerced argument at `i` (each call argument is used exactly once).
pub(super) fn take_arg(v: &mut [Option<BoundExpr>], i: usize) -> Result<BoundExpr> {
    v.get_mut(i)
        .and_then(|s| s.take())
        .ok_or_else(|| PgError::internal("binder: function argument used twice or missing"))
}

/// Bind one default expression text in an empty scope (no column references are possible).
pub(super) fn bind_default(b: &mut Binder, stored: &StoredExpr) -> Result<BoundExpr> {
    let (expr, markers) = crate::parser::parse_expr_with_markers(&stored.sql)?;
    let _names = b.env.enter_stored(&stored.sql, &stored.depends_on);
    let _casts = b.env.enter_stored_casts(stored);
    b.with_extra_markers(markers, |b| b.in_stored_text(|b| bind_expr(b, &expr, ExprCtx::column_default())))
}
