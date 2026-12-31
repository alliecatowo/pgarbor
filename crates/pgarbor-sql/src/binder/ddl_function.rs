//! CALL and DO, and the compile-time checks of a PL/pgSQL body (functioncmds.c `ExecuteCallStmt`,
//! `ExecuteDoStmt`; pl_comp.c). `CREATE FUNCTION | PROCEDURE` is in [`super::routine`].
//!
//! `bind_call(b, stmt)` (`Statement::Call(FunctionCall)`): resolve a PROCEDURE by name + argument types
//! (`resolve_function` with kind Procedure; 42883 `procedure p(integer) does not exist`; a function
//! called with CALL: 42809 `f(integer) is not a procedure` HINT `To call a function, use SELECT.`) ->
//! `BoundStatement::Call(BoundCall{procedure, name, args})`, args coerced; OUT args as NULL placeholders.
//! `CALL` resolves against procedure candidates first (`resolve_function`); a matching non-procedure
//! gives 42809, otherwise 42883 / 42725 are re-worded as `procedure ...`. OUT parameters are supplied
//! by the caller as placeholders (positional calls): they are dropped for matching and re-inserted as
//! NULL in the bound argument list.
//!
//! `bind_do(b, ..)`: `DO [LANGUAGE l] 'code'` -> `BoundStatement::Do(BoundDo{language, code})`
//! (`language` defaults to `plpgsql`; unknown language 42704).
use pgarbor_catalog::ext::LanguageEngine;
use pgarbor_catalog::model::{ArgMode, FuncArg, Function};
use pgarbor_catalog::{CatalogEnv, StoredExpr};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::catalog_data::{CastContext, ProcKind};
use pgarbor_types::registry::is_polymorphic;
use pgarbor_types::resolve::coerce::can_coerce_type;
use pgarbor_types::resolve::func::{resolve_function, signature_string, FuncCall, FuncCandidate, ResolvedFunc};
use pgarbor_types::resolve::polymorphic::enforce_generic_type_consistency;
use pgarbor_types::TypeId;
use sqlparser::ast::{Expr, FunctionArg, FunctionArgExpr, FunctionArguments, Ident, Statement};

use super::coerce::coerce_strict;
use super::routine::find_language;
use super::context::{Binder, BoundArg, ExprCtx};
use super::expr::{bind_arg, bind_expr};
use super::stored::table_expr_scope;
use crate::diag::ExprClause;
use super::expr_func::{add_arg_name, is_variadic_marker, variadic_arg_name, variadic_call};
use crate::diag;
use crate::ir::{BoundCall, BoundDo, BoundExpr, BoundStatement, CoercionForm, OutputColumn};
use crate::plpgsql::{compile_body, Compile, PlParseError, Routine};

/// SQLSTATE 42P13 `invalid_function_definition`.
pub(super) const INVALID_FUNCTION_DEFINITION: SqlState = SqlState(*b"42P13");

/// The position of a `VARIADIC` argument. PG places `ARRAY[..]` at its keyword, which the parser's
/// span of the constructor leaves out.
pub(super) fn variadic_pos(b: &Binder, e: &Expr) -> Option<u32> {
    let pos = b.pos(e)?;
    if !matches!(e, Expr::Array(a) if a.named) {
        return Some(pos);
    }
    let head: String = b.src.text().chars().take(pos.saturating_sub(1) as usize).collect();
    let head = head.trim_end().strip_suffix('[').map(str::trim_end).unwrap_or(&head);
    let keyword = head.len().checked_sub("ARRAY".len()).and_then(|at| head.get(at..).map(|word| (at, word)));
    match keyword {
        Some((at, word)) if word.eq_ignore_ascii_case("ARRAY") => u32::try_from(head[..at].chars().count() + 1).ok(),
        _ => Some(pos),
    }
}

/// CALL.
pub fn bind_call(b: &mut Binder, stmt: &Statement) -> Result<BoundStatement> {
    let Statement::Call(func) = stmt else {
        return Err(PgError::internal("bind_call: statement is not CALL"));
    };
    bind_call_function(b, func)
}

/// DO (from `ExtraStatement::Do`).
pub fn bind_do(b: &mut Binder, language: Option<&Ident>, code: &str) -> Result<BoundStatement> {
    let name = match language {
        Some(id) => b.ident(id),
        None => "plpgsql".to_string(),
    };
    let lang = find_language(b.env, &name)?;
    // PG ExecuteDoStmt: a language without an inline handler cannot run DO blocks.
    if lang.inline_handler == 0 {
        // The privilege check comes first; for the other languages it is made at execution.
        let graph = pgarbor_catalog::acl::RoleGraph::build(b.env.snapshot(), b.env.database())?;
        pgarbor_catalog::ddl::ext_language::require_code_in_language(&graph, b.env.current_user(), &lang)?;
        return Err(PgError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            format!("language \"{name}\" does not support inline code execution"),
        ));
    }
    if lang.engine() == LanguageEngine::PlPgSql {
        // PG `plpgsql_compile_inline` makes no extra checks: those are for the validator of a routine.
        let env = b.env.clone().with_plpgsql_extra_checks(0, 0);
        check_plpgsql(b, &env, &Routine::inline(), code)?;
    }
    Ok(BoundStatement::Do(BoundDo { language: name, code: code.to_string() }))
}

// ---------------------------------------------------------------- small helpers

pub(super) fn invalid_fn_def(msg: impl Into<String>) -> PgError {
    PgError::new(INVALID_FUNCTION_DEFINITION, msg)
}

/// 0A000 for syntax that PGArbor accepts from sqlparser but does not implement yet.
fn unsupported(what: &str) -> PgError {
    PgError::new(SqlState::FEATURE_NOT_SUPPORTED, format!("{what} is not supported by PGArbor yet"))
}

fn at(mut e: PgError, pos: Option<u32>) -> PgError {
    if pos.is_some() {
        e.position = pos;
    }
    e
}

/// Run `f` with an empty table scope pushed, so column references fail with the normal errors
/// instead of XX000 `no open query scope`. The scope is popped on every path.
pub(super) fn with_empty_scope<T>(b: &mut Binder<'_>, f: impl FnOnce(&mut Binder<'_>) -> Result<T>) -> Result<T> {
    table_expr_scope(b, "", &[])?;
    let r = f(b);
    b.scopes.pop();
    r
}

/// Bind a stored default of a catalog function (used when CALL omits a trailing argument).
fn bind_stored_default(b: &mut Binder<'_>, sd: &StoredExpr, ty: Oid) -> Result<BoundExpr> {
    let _names = b.env.enter_stored(&sd.sql, &sd.depends_on);
    let _casts = b.env.enter_stored_casts(sd);
    b.in_stored_text(|b| {
        with_empty_scope(b, |b| {
            let (e, markers) = crate::parser::parse_expr_with_markers(&sd.sql)?;
            let bound = b.with_extra_markers(markers, |b| bind_expr(b, &e, ExprCtx::column_default()))?;
            coerce_strict(b, &BoundArg::new(bound, None), TypeId::of(ty), CastContext::Assignment, CoercionForm::Implicit)
        })
    })
}

/// Compile the body of a PL/pgSQL routine (PG `plpgsql_validator`).
pub(super) fn check_plpgsql_body(b: &mut Binder<'_>, f: &Function) -> Result<()> {
    check_plpgsql(b, b.env, &Routine::validated(f), &f.body)
}

fn check_plpgsql(b: &mut Binder<'_>, env: &CatalogEnv, routine: &Routine, body: &str) -> Result<()> {
    let cx = Compile { env, routine, check_syntax: b.env.check_function_bodies() };
    let warning = |w: PlParseError, b: &mut Binder<'_>| {
        let n = w.report(body, &routine.name, Some(b.src.text())).with_severity(pgarbor_common::Severity::Warning);
        b.notice(n);
    };
    match compile_body(body, &cx) {
        Ok(f) => {
            // The warnings of plpgsql.extra_warnings are sent by the validator (PG `plpgsql_validator`).
            f.warnings.into_iter().for_each(|w| warning(w, b));
            Ok(())
        }
        Err(mut e) => {
            std::mem::take(&mut e.earlier).into_iter().for_each(|w| warning(w, b));
            Err(e.report(body, &routine.name, Some(b.src.text())))
        }
    }
}

// ---------------------------------------------------------------- CALL

/// Number of declared parameters that are OUT-only, when the call lists one value per declared
/// parameter (PG: CALL requires placeholders for OUT arguments).
/// Which call arguments are OUT-parameter placeholders of candidate `c` (PG 14+: CALL passes every
/// OUT argument). Positional arguments take the declared positions; a named argument is a
/// placeholder when it names an OUT parameter. `None` when `c` has no OUT parameter or the call does
/// not supply each of them exactly once.
fn out_placeholders(env: &CatalogEnv, c: &FuncCandidate, names: &[Option<String>]) -> Option<Vec<bool>> {
    let f = env.snapshot().function(c.oid)?;
    let nout = f.args.iter().filter(|a| a.mode == ArgMode::Out).count();
    if nout == 0 {
        return None;
    }
    let mut drop = Vec::with_capacity(names.len());
    for (i, n) in names.iter().enumerate() {
        let is_out = match n {
            None => f.args.get(i).is_some_and(|a| a.mode == ArgMode::Out),
            Some(n) => f.args.iter().any(|a| a.mode == ArgMode::Out && a.name == *n),
        };
        drop.push(is_out);
    }
    if drop.iter().filter(|d| **d).count() != nout {
        return None;
    }
    Some(drop)
}

/// PG matches CALL arguments against all arguments including OUT ones: each argument supplied for
/// an OUT parameter must convert to its type implicitly.
fn out_args_coercible(env: &CatalogEnv, c: &FuncCandidate, names: &[Option<String>], arg_oids: &[Oid], drop: &[bool]) -> bool {
    let Some(f) = env.snapshot().function(c.oid) else { return false };
    for (i, d) in drop.iter().enumerate() {
        if !*d {
            continue;
        }
        let decl = match &names[i] {
            None => f.args.get(i),
            Some(n) => f.args.iter().find(|a| a.mode == ArgMode::Out && a.name == *n),
        };
        let Some(decl) = decl else { return false };
        if !can_coerce_type(env, &[arg_oids[i]], &[decl.type_oid], CastContext::Implicit).unwrap_or(false) {
            return false;
        }
    }
    true
}

/// Types of every declared argument (IN and OUT, in order): PG's `proallargtypes` view of a procedure.
fn all_arg_types(env: &CatalogEnv, oid: Oid) -> Vec<Oid> {
    env.snapshot().function(oid).map(|f| f.args.iter().map(|a| a.type_oid).collect()).unwrap_or_default()
}

/// True when procedure candidate `c` has OUT parameters.
fn has_out_params(env: &CatalogEnv, c: &FuncCandidate) -> bool {
    env.snapshot().function(c.oid).is_some_and(|f| f.args.iter().any(|a| a.mode == ArgMode::Out))
}

/// Bind the argument list of a `CALL` statement, returning bound args, optional names, and whether
/// the `VARIADIC` keyword appeared.
fn bind_call_args(
    b: &mut Binder<'_>,
    func: &sqlparser::ast::Function,
    name_pos: Option<u32>,
) -> Result<(Vec<BoundArg>, Vec<Option<String>>, bool)> {
    let list: &[FunctionArg] = match &func.args {
        FunctionArguments::List(l) => l.args.as_slice(),
        FunctionArguments::None => {
            // `CALL p` without parentheses: the grammar needs the argument list.
            let len = b.src.text().chars().count() as u32;
            return Err(PgError::syntax("syntax error at end of input", Some(len + 1)));
        }
        FunctionArguments::Subquery(_) => return Err(unsupported("CALL with a subquery argument")),
    };

    let ctx = ExprCtx {
        clause: ExprClause::Other("CALL arguments"),
        aggs_ok: false,
        windows_ok: false,
        srf_ok: false,
        sublinks_ok: true,
        columns_ok: true,
    };
    // `CALL p(VARIADIC arr)`: the keyword is only allowed on the last argument (PG grammar).
    let variadic_kw = variadic_call(b, func, name_pos)?;
    let mut args: Vec<BoundArg> = Vec::with_capacity(list.len());
    let mut names: Vec<Option<String>> = Vec::with_capacity(list.len());
    let mut seen_named = false;
    for a in list {
        if is_variadic_marker(b, a) {
            // The VARIADIC marker also sets the keyword flag.
            let (FunctionArg::Named { arg: FunctionArgExpr::Expr(e), .. }
            | FunctionArg::ExprNamed { arg: FunctionArgExpr::Expr(e), .. }) = a
            else {
                return Err(unsupported("this CALL argument form"));
            };
            let name = match variadic_arg_name(b, a) {
                Some(id) => add_arg_name(b, &names, &id)?,
                None if seen_named => {
                    return Err(diag::syntax("positional argument cannot follow named argument", variadic_pos(b, e)));
                }
                None => None,
            };
            args.push(bind_arg(b, e, ctx)?);
            names.push(name);
            continue;
        }
        match a {
            FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => {
                if seen_named {
                    return Err(diag::syntax("positional argument cannot follow named argument", b.pos(e)));
                }
                args.push(bind_arg(b, e, ctx)?);
                names.push(None);
            }
            FunctionArg::Named { name, arg: FunctionArgExpr::Expr(e), .. }
            | FunctionArg::ExprNamed { name: Expr::Identifier(name), arg: FunctionArgExpr::Expr(e), .. } => {
                seen_named = true;
                let name = add_arg_name(b, &names, name)?;
                args.push(bind_arg(b, e, ctx)?);
                names.push(name);
            }
            _ => return Err(unsupported("this CALL argument form")),
        }
    }
    Ok((args, names, variadic_kw))
}

/// Resolve the target procedure of a `CALL`, preferring candidates without OUT parameters and then
/// retrying with OUT-parameter placeholders dropped.
fn resolve_call_procedure(
    env: &CatalogEnv,
    qn: &crate::names::QualName,
    name_pos: Option<u32>,
    names: &[Option<String>],
    arg_oids: &[Oid],
    variadic_kw: bool,
) -> Result<(ResolvedFunc, Vec<bool>)> {
    let named = names.iter().any(|n| n.is_some());
    // PG `func_signature_string` keeps the written qualifier: `procedure s1.p(integer) does not exist`.
    let sig = if named {
        // PG `func_signature_string`: named arguments print as `name => type`.
        let parts: Vec<String> = names
            .iter()
            .zip(arg_oids.iter())
            .map(|(n, t)| {
                let tn = pgarbor_types::names::display_name(env, *t);
                match n {
                    Some(n) => format!("{n} => {tn}"),
                    None => tn,
                }
            })
            .collect();
        format!("{}({})", qn.display(), parts.join(", "))
    } else {
        signature_string(env, &qn.display(), arg_oids)?
    };
    let call = FuncCall {
        name: qn.name.clone(),
        arg_types: arg_oids.to_vec(),
        arg_names: names.to_vec(),
        variadic_keyword: variadic_kw,
    };
    let all = env.function_candidates(qn.schema.as_deref(), &qn.name).map_err(|e| at(e, name_pos))?;
    let all_procs: Vec<FuncCandidate> = all.iter().filter(|c| matches!(c.kind, ProcKind::Procedure)).cloned().collect();
    // Procedures with OUT parameters only match calls that pass their OUT arguments (second pass).
    let procs: Vec<FuncCandidate> = all_procs.iter().filter(|c| !has_out_params(env, c)).cloned().collect();

    // Procedures first; then procedures with OUT placeholders dropped (positional calls only).
    let no_drop = vec![false; arg_oids.len()];
    let mut plan: Option<(ResolvedFunc, Vec<bool>)> = None;
    let mut first_err: Option<PgError> = None;
    match resolve_function(env, &call, &procs) {
        Ok(r) => plan = Some((r, no_drop)),
        Err(e) => first_err = Some(e),
    }
    if let Some((r, _)) = &plan {
        // An OUT-parameter overload with the same full argument list as the match is equally good.
        let chosen = all_arg_types(env, r.oid);
        for c in all_procs.iter().filter(|c| c.oid != r.oid) {
            let Some(drop) = out_placeholders(env, c, names) else { continue };
            if out_args_coercible(env, c, names, arg_oids, &drop) && all_arg_types(env, c.oid) == chosen {
                return Err(at(
                    PgError::new(SqlState::AMBIGUOUS_FUNCTION, format!("procedure {sig} is not unique"))
                        .with_hint("Could not choose a best candidate procedure. You might need to add explicit type casts."),
                    name_pos,
                ));
            }
        }
    }
    if plan.is_none() {
        for c in all_procs.iter() {
            let Some(drop) = out_placeholders(env, c, names) else {
                continue;
            };
            if !out_args_coercible(env, c, names, arg_oids, &drop) {
                continue;
            }
            let kept_types: Vec<Oid> =
                arg_oids.iter().zip(drop.iter()).filter(|(_, d)| !**d).map(|(t, _)| *t).collect();
            let kept_names: Vec<Option<String>> =
                names.iter().zip(drop.iter()).filter(|(_, d)| !**d).map(|(n, _)| n.clone()).collect();
            let sc = FuncCall {
                name: qn.name.clone(),
                arg_types: kept_types,
                arg_names: kept_names,
                variadic_keyword: false,
            };
            if let Ok(r) = resolve_function(env, &sc, std::slice::from_ref(c)) {
                plan = Some((r, drop));
                break;
            }
        }
    }
    match plan {
        Some(p) => Ok(p),
        None => {
            // A function (not a procedure) matches: PG reports the kind first.
            if let Ok(r) = resolve_function(env, &call, &all)
                && !matches!(r.kind, ProcKind::Procedure)
            {
                return Err(at(
                    PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("{sig} is not a procedure"))
                        .with_hint("To call a function, use SELECT."),
                    name_pos,
                ));
            }
            if let Some(e) = first_err {
                if e.sqlstate != SqlState::UNDEFINED_FUNCTION && e.sqlstate != SqlState::AMBIGUOUS_FUNCTION {
                    return Err(at(e, name_pos));
                }
                if e.sqlstate == SqlState::AMBIGUOUS_FUNCTION {
                    return Err(at(
                        PgError::new(SqlState::AMBIGUOUS_FUNCTION, format!("procedure {sig} is not unique"))
                            .with_hint("Could not choose a best candidate procedure. You might need to add explicit type casts."),
                        name_pos,
                    ));
                }
            }
            Err(at(
                PgError::new(SqlState::UNDEFINED_FUNCTION, format!("procedure {sig} does not exist")).with_hint(
                    "No procedure matches the given name and argument types. You might need to add explicit type casts.",
                ),
                name_pos,
            ))
        }
    }
}

fn bind_call_function(b: &mut Binder<'_>, func: &sqlparser::ast::Function) -> Result<BoundStatement> {
    let env: &CatalogEnv = b.env;
    let qn = b.qual(&func.name)?;
    let name_pos = b.pos(&func.name);
    let (args, names, variadic_kw) = bind_call_args(b, func, name_pos)?;
    let arg_oids: Vec<Oid> = args.iter().map(|a| a.ty().oid).collect();
    let (resolved, drop) = resolve_call_procedure(env, &qn, name_pos, &names, &arg_oids, variadic_kw)?;
    let target = env
        .snapshot()
        .function(resolved.oid)
        .ok_or_else(|| PgError::internal(format!("CALL target {} is not a catalog procedure", resolved.oid)))?;

    // The supplied argument of each OUT / INOUT parameter, in declared order: the argument named
    // after it, else the one at its position (positional arguments come first).
    let supplied: Vec<(Option<usize>, &FuncArg)> = target
        .args
        .iter()
        .enumerate()
        .filter(|(_, a)| matches!(a.mode, ArgMode::Out | ArgMode::InOut))
        .map(|(d, decl)| {
            let by_name = names.iter().position(|n| n.as_deref() == Some(decl.name.as_str()));
            (by_name.or_else(|| (d < names.len() && names[d].is_none()).then_some(d)), decl)
        })
        .collect();
    let outputs: Vec<BoundExpr> = supplied
        .iter()
        .map(|(at, decl)| match at.and_then(|j| args.get(j)) {
            Some(a) => a.expr.clone(),
            None => BoundExpr::null(TypeId::of(decl.type_oid)),
        })
        .collect();

    let kept: Vec<BoundArg> =
        args.iter().zip(drop.iter()).filter(|(_, d)| !**d).map(|(a, _)| a.clone()).collect();

    // Input-side arguments: supplied (coerced) or filled from the stored default.
    let in_decl: Vec<&FuncArg> = target
        .args
        .iter()
        .filter(|a| matches!(a.mode, ArgMode::In | ArgMode::InOut | ArgMode::Variadic))
        .collect();
    let mut in_exprs: Vec<BoundExpr> = Vec::with_capacity(in_decl.len());
    for (p, decl) in in_decl.iter().enumerate() {
        if resolved.nvariadic > 0 && p + 1 == in_decl.len() {
            // Expanded VARIADIC call: the trailing arguments become the elements of the variadic array,
            // packed the way a function call packs them (binder `expr_func`).
            let nvariadic = resolved.nvariadic;
            let elem = resolved
                .coerce_to
                .get(p)
                .copied()
                .ok_or_else(|| PgError::internal("CALL: variadic element type missing"))?;
            let mut elements: Vec<BoundExpr> = Vec::with_capacity(nvariadic);
            for j in p..p + nvariadic {
                let arg = kept.get(j).ok_or_else(|| PgError::internal("CALL: variadic argument missing"))?;
                elements.push(coerce_strict(b, arg, TypeId::of(elem), CastContext::Implicit, CoercionForm::Implicit)?);
            }
            let arr = pgarbor_types::registry::array_type_of(env, elem)
                .ok_or_else(|| PgError::internal("CALL: no array type for the variadic element type"))?;
            let arr_expr = crate::ir::ArrayExpr { elements, elem_type: elem, multidims: false };
            in_exprs.push(BoundExpr::new(crate::ir::ExprKind::Array(Box::new(arr_expr)), TypeId::of(arr)));
            continue;
        }
        let idx = resolved.arg_order.get(p).copied().unwrap_or(usize::MAX);
        if idx != usize::MAX && idx < kept.len() {
            let ty = resolved.coerce_to.get(idx).copied().unwrap_or(decl.type_oid);
            let expr = coerce_strict(b, &kept[idx], TypeId::of(ty), CastContext::Implicit, CoercionForm::Implicit)?;
            in_exprs.push(expr);
        } else {
            let sd = decl
                .default
                .as_ref()
                .ok_or_else(|| PgError::internal("CALL: missing argument without a default"))?;
            in_exprs.push(bind_stored_default(b, sd, decl.type_oid)?);
        }
    }

    // PG transformCallStmt: each OUT argument is coerced to its declared type, a polymorphic one
    // resolved from the input arguments. That coercion is what types an unknown parameter or literal
    // supplied for it; the supplied value itself is never evaluated (it stays in `outputs`).
    let in_actual: Vec<Oid> = in_exprs.iter().map(|e| e.ty.oid).collect();
    let in_declared: Vec<Oid> = in_decl.iter().map(|d| d.type_oid).collect();
    let mut out_types: Vec<TypeId> = Vec::new();
    for (at, decl) in &supplied {
        if decl.mode != ArgMode::Out {
            continue;
        }
        let ty = if is_polymorphic(decl.type_oid) {
            TypeId::of(enforce_generic_type_consistency(env, &in_actual, &in_declared, decl.type_oid)?.1)
        } else {
            TypeId::of(decl.type_oid)
        };
        if let Some(a) = at.and_then(|j| args.get(j)) {
            coerce_strict(b, a, ty, CastContext::Implicit, CoercionForm::Implicit)?;
        }
        out_types.push(ty);
    }

    // Full declared list: OUT positions become typed NULL placeholders.
    let mut ins = in_exprs.into_iter();
    let mut out_types = out_types.into_iter();
    let mut all_args: Vec<BoundExpr> = Vec::with_capacity(target.args.len());
    for a in target.args.iter() {
        match a.mode {
            ArgMode::Out => match out_types.next() {
                Some(ty) => all_args.push(BoundExpr::null(ty)),
                None => return Err(PgError::internal("CALL: OUT argument type missing")),
            },
            ArgMode::Table => all_args.push(BoundExpr::null(TypeId::of(a.type_oid))),
            _ => match ins.next() {
                Some(e) => all_args.push(e),
                None => return Err(PgError::internal("CALL: argument count mismatch")),
            },
        }
    }
    let columns = target
        .args
        .iter()
        .enumerate()
        .filter(|(_, a)| matches!(a.mode, ArgMode::Out | ArgMode::InOut))
        .map(|(i, a)| {
            let resolved_type = all_args.get(i).filter(|_| is_polymorphic(a.type_oid)).map(|e| e.ty);
            OutputColumn {
                name: if a.name.is_empty() { format!("column{}", i + 1) } else { a.name.clone() },
                ty: resolved_type.unwrap_or(TypeId::of(a.type_oid)),
                origin: None,
            }
        })
        .collect();
    Ok(BoundStatement::Call(Box::new(BoundCall { procedure: resolved.oid, name: qn.name, args: all_args, outputs, columns })))
}

#[cfg(test)]
mod call_argument_tests {
    use super::super::context::{BindContext, BindSession};
    use super::*;
    use crate::parser::{parse, Parsed};
    use crate::source::SourceMap;
    use pgarbor_catalog::testing;
    use pgarbor_types::context::IoConfig;

    #[test]
    fn call_positional_after_named_is_42601_at_the_positional_argument() {
        let sql = "CALL p_def(a => 1, 2)";
        let mut stmts = parse(sql).expect("test SQL parses");
        let parsed = stmts.remove(0).parsed;
        let Parsed::Ast(stmt) = &parsed else { panic!("CALL is a plain statement") };
        let (_kv, env) = testing::bootstrapped().expect("bootstrap");
        let ctx = BindContext {
            env: &env,
            session: BindSession { database: "postgres".to_string() },
            io_config: IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        let src = SourceMap::new(sql);
        let mut b = Binder::new(&ctx, &src);
        let err = bind_call(&mut b, &**stmt).expect_err("a positional argument after a named one must fail");
        assert_eq!(err.sqlstate, SqlState::SYNTAX_ERROR);
        assert_eq!(err.message, "positional argument cannot follow named argument");
        assert_eq!(err.position, Some(20));
    }
}
