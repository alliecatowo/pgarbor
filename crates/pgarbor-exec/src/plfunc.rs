//! User-defined functions and procedures (lease EXE-06): calls of `pg_proc` rows with OID >= 16384
//! from expressions, FROM items, `CALL` and `DO`.
//!
//! * [`call_user_function`] looks the function up in the statement's catalog snapshot, applies
//!   strictness (`proisstrict`: a NULL argument returns NULL / no rows without running the body), guards
//!   the recursion depth (54001 where PG's `max_stack_depth` check gives it) and dispatches on `prolang`:
//!   `sql` (14) -> [`call_sql_function`], `plpgsql` (13647) -> `crate::plpgsql`, anything else 0A000.
//! * SQL functions (PG `functions.c`): the body is split into statements; each statement is bound just
//!   before it runs (so earlier DDL is visible), with `$n` and the parameter names (column names win
//!   over parameter names, PG `sql_fn_post_column_ref`) resolving to the arguments. The result is the
//!   first row of the last statement (all rows for SETOF), coerced to the declared result type with
//!   assignment casts (PG `check_sql_fn_retval`); a composite result is built from the row's columns.
//!   Errors carry the CONTEXT line `SQL function "f" statement N` unless the function is a simple
//!   single-expression `SELECT` that PG would inline.
use std::hash::{DefaultHasher, Hash, Hasher};
use std::cell::Cell;
use std::rc::Rc;

use pgarbor_catalog::ext::LanguageEngine;
use pgarbor_catalog::model::{ArgMode, FuncKind, FuncVolatility, Function};
use pgarbor_common::{stack, Oid, PgError, Result, SqlState};
use pgarbor_sql::binder::inline::{body_error, inlinable_value, Purpose};
use pgarbor_sql::binder::plhook::{PlConflict, PlVarHook};
use pgarbor_sql::ir::{BoundExpr, BoundStatement, ExprKind, QueryBody};
use pgarbor_types::resolve::coerce::can_coerce_type;
use pgarbor_types::cast::{find_cast, CastContext, CastPathway};
use pgarbor_types::context::TypeEnv;
use pgarbor_types::{oids, Datum, TypeId};

use crate::context::ExecContext;
use crate::spi;

/// First OID of user objects.
pub const FIRST_USER_OID: u32 = 16384;
/// `pg_language` OIDs.
pub const LANG_INTERNAL: Oid = 12;
pub const LANG_C: Oid = 13;
pub const LANG_SQL: Oid = 14;
pub const LANG_PLPGSQL: Oid = 13647;

/// Stack PG 18.6 uses for one level of recursion through each kind of routine call, in bytes: 2MB
/// (`max_stack_depth`) / the depth the simplest such recursion reaches.
pub const SQL_FRAME: u32 = 272;
pub const PLPGSQL_FRAME: u32 = 2614;
pub const TRIGGER_FRAME: u32 = 3880;
pub const CALL_FRAME: u32 = 4348;

thread_local! {
    /// Stack PG would have used for the routine calls in progress.
    static DEPTH: Cell<u32> = const { Cell::new(0) };
}

/// A routine call in progress; takes its frame off the depth when it ends.
pub struct DepthGuard {
    frame: u32,
}

impl DepthGuard {
    /// Enter a call for which PG would use `frame` bytes of stack; 54001 when calls nest too deeply.
    pub fn enter(frame: u32) -> Result<DepthGuard> {
        let depth = DEPTH.with(|c| c.get()).saturating_add(frame);
        if depth > stack::PG_STACK_BYTES {
            return Err(stack::depth_error());
        }
        stack::check()?;
        DEPTH.with(|c| c.set(depth));
        Ok(DepthGuard { frame })
    }
}

impl Drop for DepthGuard {
    fn drop(&mut self) {
        DEPTH.with(|c| c.set(c.get().saturating_sub(self.frame)));
    }
}

/// Result of a user routine call.
#[derive(Clone, Debug)]
pub enum CallOutput {
    Scalar(Datum),
    Set(Vec<Datum>),
}

impl CallOutput {
    pub fn into_scalar(self) -> Datum {
        match self {
            CallOutput::Scalar(d) => d,
            CallOutput::Set(mut v) => {
                if v.is_empty() {
                    Datum::Null
                } else {
                    v.swap_remove(0)
                }
            }
        }
    }
    pub fn into_set(self) -> Vec<Datum> {
        match self {
            CallOutput::Scalar(d) => vec![d],
            CallOutput::Set(v) => v,
        }
    }
}

/// The catalog row of a user function.
pub fn lookup(cx: &ExecContext, oid: Oid) -> Result<Function> {
    cx.se
        .env
        .snapshot()
        .function(oid)
        .cloned()
        .ok_or_else(|| PgError::internal(format!("cache lookup failed for function {oid}")))
}

/// Call user function `oid` (module docs). `arg_types` are the static types of the evaluated
/// arguments (resolved polymorphic types), `result_type` the call's resolved result type and
/// `collation` its input collation (0 = the database default).
pub fn call_user_function(
    cx: &mut ExecContext,
    oid: Oid,
    args: Vec<Datum>,
    arg_types: Vec<TypeId>,
    result_type: TypeId,
    want_set: bool,
    collation: Oid,
) -> Result<CallOutput> {
    call_user_function_shaped(cx, oid, args, arg_types, result_type, want_set, false, collation)
}

/// Like `call_user_function`; `const_args` says the call's argument expressions are all constants at the
/// call site, which is when PG evaluates the call at plan time (IMMUTABLE) or inlines it with the constants
/// folded (other volatilities). See `call_sql_function`.
pub fn call_user_function_shaped(
    cx: &mut ExecContext,
    oid: Oid,
    args: Vec<Datum>,
    arg_types: Vec<TypeId>,
    result_type: TypeId,
    want_set: bool,
    const_args: bool,
    collation: Oid,
) -> Result<CallOutput> {
    let f = lookup(cx, oid)?;
    crate::perm::require_call(cx, &f)?;
    call_checked_function(cx, f, args, arg_types, result_type, want_set, const_args, collation)
}

/// Call the language validator `validator`, a user function, for the new routine `func` (the end of PG
/// `ProcedureCreate`): with the routine's own SET clauses in effect unless `check_function_bodies` is
/// off, without an EXECUTE check, and with its result ignored.
pub(crate) fn validate_function(cx: &mut ExecContext, validator: Oid, func: Oid) -> Result<()> {
    let checker = lookup(cx, validator)?;
    let routine = lookup(cx, func)?;
    // An SQL function that returns void has the result NULL.
    let null_is_void = checker.ret == pgarbor_types::oids::VOID && checker.language != pgarbor_catalog::builtin::LANG_SQL;
    let ret = TypeId::of(checker.ret);
    let oid_type = vec![TypeId::of(pgarbor_types::oids::OID)];
    let call = |cx: &mut ExecContext| call_checked_function(cx, checker, vec![Datum::Oid(func)], oid_type, ret, false, false, 0);
    let out = if cx.se.env.check_function_bodies() { with_proconfig(cx, &routine, call)? } else { call(cx)? };
    if out.into_scalar().is_null() && !null_is_void {
        return Err(PgError::internal(format!("function {validator} returned NULL")));
    }
    Ok(())
}

/// Record the name a new PL/pgSQL routine is compiled under. PG `plpgsql_validator` compiles the body under the
/// creator's search path, and the compiled function keeps that name (`format_procedure`) for every later call in
/// the session, even one made under a restricted search path (REINDEX, CREATE INDEX).
pub(crate) fn note_compiled_name(cx: &ExecContext, func: Oid) -> Result<()> {
    let routine = lookup(cx, func)?;
    signature(cx, &routine);
    Ok(())
}

/// Call the user function that validates the options of a foreign object. No options are an empty array;
/// the result is ignored.
pub(crate) fn validate_options(cx: &mut ExecContext, check: &pgarbor_catalog::ddl::foreign::OptionCheck) -> Result<()> {
    let symbol = pgarbor_catalog::ddl::foreign::c_symbol(cx.se.env.snapshot(), check.validator).map(str::to_string);
    if let Some(symbol) = symbol {
        if crate::fdw::validate_options(cx, &symbol, check)? {
            return Ok(());
        }
    }
    let f = lookup(cx, check.validator)?;
    let null_is_void = f.ret == pgarbor_types::oids::VOID && f.language != pgarbor_catalog::builtin::LANG_SQL;
    let ret = TypeId::of(f.ret);
    let args = vec![pgarbor_catalog::vrel::rowbuild::d::text_array(&check.options), Datum::Oid(check.catalog)];
    let types = vec![TypeId::TEXT_ARRAY, TypeId::of(pgarbor_types::oids::OID)];
    let out = call_checked_function(cx, f, args, types, ret, false, false, 0)?;
    if out.into_scalar().is_null() && !null_is_void {
        return Err(PgError::internal(format!("function {} returned NULL", check.validator)));
    }
    Ok(())
}

/// Run a function after its EXECUTE privilege has been checked for the appropriate role.
pub(crate) fn call_checked_function(
    cx: &mut ExecContext,
    f: Function,
    args: Vec<Datum>,
    arg_types: Vec<TypeId>,
    result_type: TypeId,
    want_set: bool,
    const_args: bool,
    collation: Oid,
) -> Result<CallOutput> {
    if f.strict && args.iter().any(|a| a.is_null()) {
        return Ok(if want_set || f.retset { CallOutput::Set(Vec::new()) } else { CallOutput::Scalar(Datum::Null) });
    }
    let _guard = DepthGuard::enter(if f.language == LANG_PLPGSQL { PLPGSQL_FRAME } else { SQL_FRAME })?;
    cx.check_interrupts()?;
    // A function's own statements decide for themselves whether they write a temporary relation.
    let temp_writes = cx.txn.set_temp_writes(false);
    let result = with_function_context(cx, &f, |cx| {
        // A volatile function's statements see everything written so far, including by the calling
        // statement; stable and immutable ones read with the caller's view.
        let caller_view = cx.stmt.view.clone();
        if f.volatility == FuncVolatility::Volatile {
            cx.stmt.view = None;
        }
        // The engine follows the language's handler (a CREATE LANGUAGE one may run PL/pgSQL).
        let engine = cx.se.env.snapshot().language(f.language).map(|l| l.engine());
        let out = match engine {
            Some(LanguageEngine::Sql) => crate::stat_counts::call(cx, f.oid, false, |cx| {
                call_sql_function(cx, &f, &args, &arg_types, result_type, body_collation(collation), want_set, const_args)
            }),
            Some(LanguageEngine::PlPgSql) => crate::stat_counts::call(cx, f.oid, true, |cx| {
                crate::plpgsql::call_function(cx, &f, args, arg_types, result_type, body_collation(collation))
            }),
            Some(LanguageEngine::Internal) => {
                crate::internal_fn::call(cx, &f, &args, &arg_types, result_type, want_set, collation)
            }
            Some(LanguageEngine::C) => match &f.probin {
                Some(file) if pgarbor_catalog::native::bundled(file).is_none() => {
                    crate::native::call(cx, file, &f.body, &args, &arg_types, result_type, want_set, collation)
                }
                _ => crate::internal_fn::call_extension(cx, &f, &args, want_set, collation),
            },
            Some(LanguageEngine::Unknown) | None => {
                Err(PgError::unimplemented("EXE-06", format!("functions in language with OID {}", f.language)))
            }
        };
        cx.stmt.view = caller_view;
        out
    });
    cx.txn.set_temp_writes(temp_writes);
    result
}

/// The collation a function body is bound with: arguments that conflict give it none.
fn body_collation(call: Oid) -> Oid {
    match call {
        pgarbor_types::oids::INDETERMINATE_COLLATION => 0,
        c => c,
    }
}

/// Run `body` as routine `f` asks: a `SECURITY DEFINER` routine acts as its owner, and the
/// routine's `SET` clause applies for the duration. Callers must enter the depth guard first.
/// PostgreSQL applies the settings under the owner's identity (fmgr_security_definer).
pub(crate) fn with_function_context<T>(
    cx: &mut ExecContext,
    f: &Function,
    body: impl FnOnce(&mut ExecContext) -> Result<T>,
) -> Result<T> {
    let of_caller = std::mem::take(&mut cx.stmt.executable);
    let out = if f.security_definer {
        // A definer function may not change the role, by its SET clause either.
        as_user(cx, f.owner, |cx| with_proconfig(cx, f, body))
    } else {
        with_proconfig(cx, f, body)
    };
    cx.stmt.executable = of_caller;
    out
}

/// Run `body` as `user`, who may not change the role meanwhile (PG `SECURITY_LOCAL_USERID_CHANGE`).
pub(crate) fn as_user<T>(
    cx: &mut ExecContext,
    user: Oid,
    body: impl FnOnce(&mut ExecContext) -> Result<T>,
) -> Result<T> {
    let caller = cx.se.env.clone();
    let caller_path = cx.se.guc.get("search_path");
    act_as(cx, user)?;
    cx.stmt.security_definer_depth += 1;
    let out = body(cx);
    cx.stmt.security_definer_depth -= 1;
    // Restore the caller before propagating any setup, body, or settings cleanup error.
    let snapshot = cx.se.env.snapshot().clone();
    let catalog_changed = !caller.snapshot().ptr_eq(&snapshot);
    cx.se.env = caller.with_snapshot(snapshot);
    let value = out?;
    // Resolve as the caller against the final catalog and GUC value. A new schema can
    // change the resolved path even when the GUC text stayed the same.
    if catalog_changed || cx.se.guc.get("search_path") != caller_path {
        act_as(cx, caller.current_user())?;
    }
    Ok(value)
}

/// Make `user` the current user of the environment (the settings are left alone).
fn act_as(cx: &mut ExecContext, user: Oid) -> Result<()> {
    // Embedded test sessions have no GUC store: resolve with the default path.
    let path = cx.se.guc.get("search_path").unwrap_or_else(|| "\"$user\", public".to_string());
    let path = pgarbor_catalog::search_path::SearchPath::parse(&path)?;
    cx.se.env = cx.se.env.with_current_user(user, &path)?;
    Ok(())
}

fn with_proconfig<T>(
    cx: &mut ExecContext,
    f: &Function,
    body: impl FnOnce(&mut ExecContext) -> Result<T>,
) -> Result<T> {
    let config = apply_proconfig(cx, f)?;
    let out = body(cx);
    // A plain SET made by the body outlives the SET clause when the call succeeds; when the call
    // fails, the statement's rollback puts the caller's value back.
    let keep_session = out.is_ok();
    // The body's own error wins over one from putting the settings back.
    let restored = restore_proconfig(cx, config, keep_session);
    out.and_then(|v| restored.map(|()| v))
}

/// A setting to put back: name, earlier value and the user then current.
type SavedSetting = (String, Option<String>, Oid);

/// `proconfig` (`SET x = y` on the function): applied for the duration of the call.
fn apply_proconfig(cx: &mut ExecContext, f: &Function) -> Result<Vec<SavedSetting>> {
    let mut saved = Vec::new();
    for item in &f.config {
        let Some((name, value)) = item.split_once('=') else { continue };
        let old = cx.se.guc.get(name);
        let user = cx.se.env.current_user();
        if let Err(e) = spi::set_setting(cx, name, value, true) {
            // Put back what was already applied: a handler may carry on after this error.
            let _ = restore_proconfig(cx, saved, false);
            return Err(e);
        }
        saved.push((name.to_string(), old, user));
    }
    Ok(saved)
}

fn restore_proconfig(cx: &mut ExecContext, saved: Vec<SavedSetting>, keep_session: bool) -> Result<()> {
    let mut restored = Ok(());
    for (name, old, user) in saved.into_iter().rev() {
        let Some(v) = old else { continue };
        if keep_session && cx.se.guc.set_outlives_local(&name) {
            continue;
        }
        // The caller's role was authorized when it was set: it is not checked again. Every other
        // setting is put back even if one fails.
        let result = if name.eq_ignore_ascii_case("role") {
            spi::switch_role(cx, &v, user, true)
        } else {
            spi::restore_setting(cx, &name, &v)
        };
        restored = restored.and(result);
    }
    restored
}

/// Names visible in a SQL function body: `$n`, the parameter names and `fname.param`.
struct SqlFnHook {
    fname: String,
    names: Vec<String>,
    types: Vec<TypeId>,
    /// Collation of the call, or 0.
    collation: Oid,
}

impl PlVarHook for SqlFnHook {
    fn call_collation(&self) -> Oid {
        self.collation
    }
    fn resolve(&self, qualifier: &[String], name: &str, _pos: Option<u32>) -> Result<Option<BoundExpr>> {
        let matches_qual = match qualifier {
            [] => true,
            [q] => *q == self.fname,
            _ => false,
        };
        if !matches_qual {
            return Ok(None);
        }
        for (i, n) in self.names.iter().enumerate() {
            if !n.is_empty() && n == name {
                let ty = self.types.get(i).copied().unwrap_or(TypeId::UNKNOWN);
                return Ok(Some(BoundExpr::param(i as u32 + 1, ty)));
            }
        }
        Ok(None)
    }
    fn conflict(&self) -> PlConflict {
        PlConflict::UseColumn
    }
    fn composite_params(&self) -> bool {
        true
    }
}

/// Input parameters (IN, INOUT, VARIADIC) of `f` in order with their names.
pub fn in_params(f: &Function) -> Vec<&pgarbor_catalog::model::FuncArg> {
    f.args.iter().filter(|a| matches!(a.mode, ArgMode::In | ArgMode::InOut | ArgMode::Variadic)).collect()
}

/// Output parameters (OUT, INOUT, TABLE).
pub fn out_params(f: &Function) -> Vec<&pgarbor_catalog::model::FuncArg> {
    f.args.iter().filter(|a| matches!(a.mode, ArgMode::Out | ArgMode::InOut | ArgMode::Table)).collect()
}

/// Resolve a declared (possibly polymorphic) type from the actual input argument types.
pub fn resolve_declared_type(cx: &ExecContext, f: &Function, declared: Oid, actual_in: &[TypeId]) -> TypeId {
    if !pgarbor_types::registry::is_polymorphic(declared) {
        return TypeId::of(declared);
    }
    let decl_in: Vec<Oid> = f.in_arg_types();
    let actual: Vec<Oid> = actual_in.iter().map(|t| t.oid).collect();
    if decl_in.len() == actual.len() {
        if let Ok((_, t)) =
            pgarbor_types::resolve::polymorphic::enforce_generic_type_consistency(&cx.se.env, &actual, &decl_in, declared)
        {
            return TypeId::of(t);
        }
    }
    TypeId::of(declared)
}

/// The fields a composite result must have: named composite type fields, or the OUT parameters
/// (resolved). `None` for a scalar result.
pub fn result_fields(cx: &ExecContext, f: &Function, result_type: TypeId, arg_types: &[TypeId]) -> Option<Vec<(String, TypeId)>> {
    let outs = out_params(f);
    // A function's only output parameter of type record is its result, not a field of a row around it.
    if f.kind != FuncKind::Procedure && matches!(outs.as_slice(), [one] if one.type_oid == oids::RECORD) {
        return None;
    }
    if outs.len() >= 2 || (result_type.oid == oids::RECORD && !outs.is_empty()) {
        return Some(
            outs.iter()
                .enumerate()
                .map(|(i, a)| {
                    let name = if a.name.is_empty() { format!("column{}", i + 1) } else { a.name.clone() };
                    (name, resolve_declared_type(cx, f, a.type_oid, arg_types))
                })
                .collect(),
        );
    }
    composite_fields(cx, result_type.oid)
}

/// Live (non-dropped) fields of a named composite type; `None` when `oid` is not composite.
pub fn composite_fields(cx: &ExecContext, oid: Oid) -> Option<Vec<(String, TypeId)>> {
    let oid = pgarbor_types::registry::base_type(&cx.se.env, oid);
    let info = cx.se.env.type_info(oid)?;
    if !info.is_composite() {
        return None;
    }
    let fields = cx.se.env.composite_fields(oid)?;
    Some(fields.iter().filter(|f| !f.dropped).map(|f| (f.name.clone(), f.type_id)).collect())
}

/// Coerce `value` of type `from` to `to` with PL assignment rules (assignment cast, else I/O
/// conversion, then domain constraints).
pub fn coerce_value(cx: &mut ExecContext, value: Datum, from: TypeId, to: TypeId) -> Result<Datum> {
    if value.is_null() {
        return check_domain(cx, value, to);
    }
    if from.oid == to.oid && (to.typmod < 0 || from.typmod == to.typmod) {
        // A variable of a domain type checks the domain's constraints on every assignment (PG
        // `exec_cast_value`), even when the value already has that type.
        return check_domain(cx, value, to);
    }
    if to.oid == oids::RECORD || to.oid == 0 || to.oid == oids::ANYELEMENT || from.oid == oids::UNKNOWN && to.oid == oids::TEXT {
        if let (Datum::Text(_), true) = (&value, from.oid == oids::UNKNOWN) {
            return Ok(value);
        }
        if to.oid == oids::RECORD {
            return Ok(value);
        }
    }
    let base_to = pgarbor_types::registry::base_type(&cx.se.env, to.oid);
    let target = if base_to != to.oid { TypeId { oid: base_to, typmod: to.typmod } } else { to };
    let by_user_function = matches!(
        find_cast(&cx.se.env, from.oid, target.oid, CastContext::Assignment)?,
        Some(CastPathway::Func(f)) if f >= FIRST_USER_OID
    );
    let v = match crate::eval_cast::cast_value(cx, value.clone(), from, target, CastContext::Assignment) {
        Ok(v) => v,
        // An error of a user's cast function is the result.
        Err(e) if by_user_function => return Err(e),
        Err(e) if e.sqlstate == SqlState::CANNOT_COERCE || e.sqlstate == SqlState::DATATYPE_MISMATCH || e.sqlstate == SqlState::UNDEFINED_FUNCTION => {
            // PL/pgSQL falls back to I/O conversion (COERCION_PLPGSQL).
            let io = cx.se.io_ctx();
            let text = pgarbor_types::io::output(&io, from, &value)?;
            pgarbor_types::io::input(&io, target, &text)?
        }
        Err(e) => return Err(e),
    };
    check_domain(cx, v, to)
}

/// Apply the constraints of domain `to` (no-op for other types).
pub fn check_domain(cx: &mut ExecContext, value: Datum, to: TypeId) -> Result<Datum> {
    let is_domain = cx.se.env.type_info(to.oid).is_some_and(|t| t.is_domain());
    if !is_domain {
        return Ok(value);
    }
    let base = pgarbor_types::registry::base_type(&cx.se.env, to.oid);
    let e = BoundExpr {
        kind: ExprKind::CoerceToDomain(Box::new(pgarbor_sql::ir::CoerceToDomain {
            arg: BoundExpr::constant(value, TypeId::of(base)),
            domain: to.oid,
            form: pgarbor_sql::ir::CoercionForm::Implicit,
            pos: None,
        })),
        ty: to,
        collation: 0,
    };
    crate::eval::eval_standalone(cx, &e, &[])
}

/// Format a type for messages (`integer`, `character varying`).
pub fn type_name(cx: &ExecContext, ty: TypeId) -> String {
    pgarbor_types::names::display_name(&cx.se.env, ty.oid)
}

/// `name(argtypes)` as PG `format_procedure` prints it (schema-qualified when not visible).
pub fn signature(cx: &ExecContext, f: &Function) -> String {
    let current = cx
        .se
        .env
        .reg_name(pgarbor_types::context::RegKind::Procedure, f.oid)
        .unwrap_or_else(|| format!("{}()", f.name));
    // What makes PG compile the function again: a changed definition.
    let mut version = DefaultHasher::new();
    (f.oid, &f.name, f.namespace, &f.body).hash(&mut version);
    for a in &f.args {
        a.type_oid.hash(&mut version);
    }
    cx.se.services.compiled_signature(version.finish(), current)
}

/// PG `inline_function` analyzes the body of a function with one statement before it looks at what that does, so an
/// analysis error is reported from there even when the body is not inlined afterwards. A utility statement is
/// analyzed only when it runs.
fn analyzed_by_inlining(f: &Function, stmts: &[pgarbor_sql::RawStatement]) -> bool {
    let [stmt] = stmts else { return false };
    !f.retset
        && f.ret != oids::RECORD
        && !f.security_definer
        && f.config.is_empty()
        && pgarbor_sql::binder::plhook::is_analyzed(&stmt.parsed)
}

/// Run a SQL-language function (module docs).
pub fn call_sql_function(
    cx: &mut ExecContext,
    f: &Function,
    args: &[Datum],
    arg_types: &[TypeId],
    result_type: TypeId,
    collation: Oid,
    want_set: bool,
    const_args: bool,
) -> Result<CallOutput> {
    // Taken before any statement of the body runs, which may call other functions.
    let record_desc = cx.stmt.record_desc.take();
    let stmts = match &f.sql_body {
        Some(body) => pgarbor_sql::parse_routine_body_in(cx.se.io_ctx().env.database_text().encoding, &body.sql),
        None => spi::parse_in_session(cx, &f.body),
    }
    .map_err(|e| sql_fn_context(e, f, 0, None))?;
    // PG evaluates an IMMUTABLE call with constant arguments at plan time through the SQL executor, so its
    // errors carry the `statement N` CONTEXT; any other call is inlined, where constant arguments are
    // folded into the body and only that folding fails `during inlining`.
    let folded = const_args && f.volatility == FuncVolatility::Immutable;
    let early_analysis = !folded && f.kind != FuncKind::Procedure && analyzed_by_inlining(f, &stmts);
    let names: Vec<String> = in_params(f).iter().map(|a| a.name.clone()).collect();
    // A SQL-standard body was analyzed when the function was created, so the caller's collation is not its own.
    let collation = if f.sql_body.is_some() { 0 } else { collation };
    let hook: Rc<dyn PlVarHook> = Rc::new(SqlFnHook { fname: f.name.clone(), names, types: arg_types.to_vec(), collation });
    let initial_fields = (result_type.oid != oids::RECORD).then(|| result_fields(cx, f, result_type, arg_types)).flatten();
    let initial_layout = crate::record_check::RowLayout::of_type(cx, result_type.oid);
    let n = stmts.len();
    let mut inline = false;
    let mut last: Option<spi::SpiResult> = None;
    for (i, raw) in stmts.iter().enumerate() {
        // Analysis errors of a single statement, and folding errors of an inlinable body, are raised while PG
        // inlines it into the caller's plan; run-time errors of an inlined expression carry no CONTEXT line.
        let in_statement = |e: PgError| sql_fn_context(e, f, i + 1, Some(&raw.text));
        // Row security is applied by query rewrite, which inlining does not do, so what it refuses (42501)
        // is reported by the statement that runs.
        let analysis = |e: PgError| {
            if early_analysis && e.sqlstate != SqlState::INSUFFICIENT_PRIVILEGE { body_error(e, f, Purpose::Inline) } else { in_statement(e) }
        };
        let mut run = |cx: &mut ExecContext| -> Result<spi::SpiResult> {
            // DECLARE, FETCH, MOVE and CLOSE are cursor commands of the session, run as PL/pgSQL EXECUTE runs them.
            if let Some(command) = crate::cursor_commands::parse(cx, &raw.text).map_err(&in_statement)? {
                let using: Vec<(Datum, TypeId)> = args.iter().cloned().zip(arg_types.iter().copied()).collect();
                return crate::cursor_commands::run(cx, &command, &raw.text, Rc::clone(&hook), &using).map_err(&in_statement);
            }
            let cache_key = f.sql_body.is_none().then(|| {
                let mut body_hash = DefaultHasher::new();
                f.body.hash(&mut body_hash);
                let key = crate::context::PlStatementKey {
                    function: f.oid,
                    body: body_hash.finish(),
                    arg_types: arg_types.to_vec(),
                    trigger: 0,
                    site: i,
                    text: raw.text.clone(),
                };
                let path = cx.se.env.path();
                let search_path = (path.effective_for_relations.clone(), path.creation_namespace);
                (key, search_path)
            });
            let cache_plan = !early_analysis && (arg_types.is_empty() || !const_args);
            let cached_plan = if cache_plan {
                cache_key.as_ref().and_then(|(key, sp)| {
                    cx.se.services.plsql_plan(key, sp, cx.se.env.snapshot())
                })
            } else {
                None
            };
            if let Some((_transform, plan)) = cached_plan {
                let ptypes = arg_types;
                let empty_stmt = pgarbor_sql::ir::BoundStatement::Query(Box::new(pgarbor_sql::ir::BoundQuery {
                    ctes: Vec::new(),
                    body: QueryBody::Select(Box::new(pgarbor_sql::ir::BoundSelect::empty())),
                    order_by: Vec::new(),
                    limit: None,
                    offset: None,
                    limit_with_ties: false,
                    limit_all: false,
                    locking: Vec::new(),
                    output: Vec::new(),
                }));
                return spi::execute_bound(cx, &empty_stmt, Some(&plan), ptypes, args)
                    .map_err(|e| sql_fn_context(e, f, i + 1, Some(&raw.text)));
            }
            let bound = {
                // A SQL-standard body was analyzed when the function was created: it keeps the objects it
                // named then, whatever the caller's search_path.
                let _stored = f.sql_body.as_ref().map(|body| {
                    (cx.se.env.enter_stored(&body.sql, &body.depends_on), cx.se.env.enter_stored_casts(&body))
                });
                let cached_transform = cache_key.as_ref().and_then(|(key, sp)| {
                    cx.se.services.plpgsql_analysis(key, sp, cx.se.env.snapshot())
                });
                let transform = cached_transform.unwrap_or_else(|| spi::transform_null_equals(cx));
                let bound = spi::analyze(cx, raw, arg_types, Some(Rc::clone(&hook)), transform).map_err(analysis)?;
                if cached_transform.is_none() {
                    if let Some((key, search_path)) = cache_key.clone() {
                        let mut deps = pgarbor_catalog::invalidation::PlanDeps {
                            relations: bound.views.clone(),
                            uses_search_path: true,
                            ..pgarbor_catalog::invalidation::PlanDeps::default()
                        };
                        if let Ok(objects) = pgarbor_sql::deparse::query::statement_dependencies(&cx.se.env, &bound.statement) {
                            for obj in objects {
                                match obj.class {
                                    pgarbor_catalog::model::ObjClass::Relation => deps.relations.push(obj.oid),
                                    pgarbor_catalog::model::ObjClass::Type => deps.types.push(obj.oid),
                                    pgarbor_catalog::model::ObjClass::Proc => deps.functions.push(obj.oid),
                                    _ => {}
                                }
                            }
                        }
                        cx.se.services.plpgsql_analyzed(
                            key,
                            crate::context::PlAnalysis {
                                search_path,
                                transform_null_equals: transform,
                                snapshot: cx.se.env.snapshot().clone(),
                                deps,
                            },
                        );
                    }
                }
                (bound, cache_key, transform)
            };
            let (bound, cache_key, transform) = bound;
            spi::lock_views(cx, &bound)?;
            check_sql_statement(f, &bound.statement).map_err(in_statement)?;
            inline = early_analysis && inlinable_value(f, &bound.statement, Purpose::Inline).is_some();
            let ptypes = spi::merged_types(arg_types, &bound.param_types);
            let folded_args = (inline && const_args).then_some(args);
            let plan = spi::plan_custom(cx, &bound.statement, &ptypes, folded_args)
                .map_err(|e| if inline { analysis(e) } else { in_statement(e) })?;
            if !inline && (arg_types.is_empty() || !const_args) && bound.param_types.is_empty() {
                if let (Some(p), Some((key, search_path))) = (&plan, cache_key) {
                    let mut deps = p.deps.clone();
                    deps.uses_search_path = true;
                    cx.se.services.plsql_planned(
                        key,
                        crate::context::PlSqlCachedPlan {
                            search_path,
                            transform_null_equals: transform,
                            snapshot: cx.se.env.snapshot().clone(),
                            deps,
                            plan: p.clone(),
                        },
                    );
                }
            }
            spi::execute_bound(cx, &bound.statement, plan.as_ref(), &ptypes, args).map_err(|e| {
                if inline {
                    e
                } else {
                    sql_fn_context(e, f, i + 1, Some(&raw.text))
                }
            })
        };
        let step = if f.volatility == FuncVolatility::Volatile { spi::in_own_snapshot(cx, run) } else { run(cx) };
        match step {
            Ok(r) => {
                if i + 1 == n {
                    last = Some(r);
                }
            }
            Err(e) => return Err(e),
        }
    }
    if result_type.oid == oids::VOID || (f.kind == FuncKind::Procedure && result_type.oid != oids::RECORD) {
        return Ok(if want_set || f.retset { CallOutput::Set(Vec::new()) } else { CallOutput::Scalar(Datum::Null) });
    }
    // PG checks the final statement's shape when the function starts, so these are `during startup`.
    let final_stmt_mismatch = || {
        PgError::new(SqlState(*b"42P13"), format!("return type mismatch in function declared to return {}", type_name(cx, result_type)))
            .with_detail("Function's final statement must be SELECT or INSERT/UPDATE/DELETE/MERGE RETURNING.")
            .with_context_line(format!("SQL function \"{}\" during startup", f.name))
    };
    let last = last.ok_or_else(final_stmt_mismatch)?;
    if !last.returns_rows {
        return Err(final_stmt_mismatch());
    }
    let fields = initial_fields.or_else(|| result_fields(cx, f, result_type, arg_types));
    let col_types: Vec<TypeId> = last.columns.iter().map(|c| c.type_id).collect();
    // A scan of the function gives the columns it expects.
    let as_returned = record_desc.is_some();
    // A `record` function takes its row shape from the caller's column definition list.
    let fields = match fields {
        None if result_type.oid == oids::RECORD => match record_desc {
            // A single composite column is the result row itself.
            Some(desc) if !(col_types.len() == 1 && is_row_type(cx, col_types[0].oid)) => {
                let types: Vec<TypeId> = desc.iter().map(|(_, ty)| *ty).collect();
                check_record_columns(cx, f, n, &col_types, &types)?;
                Some(desc)
            }
            _ => None,
        },
        fields => fields,
    };
    let mut out = Vec::new();
    let take = if f.retset || want_set { last.rows.len() } else { last.rows.len().min(1) };
    for row in last.rows.into_iter().take(take) {
        let shaped = shape_result_row(
            cx,
            f,
            row,
            &col_types,
            result_type,
            fields.as_deref(),
            initial_layout.as_ref(),
            inline,
            as_returned,
        );
        out.push(shaped.map_err(|e| {
            // A shape mismatch is found where PG checks the body: while inlining it, else in the statement.
            if e.sqlstate.code() != "42P13" || e.context.is_some() {
                e
            } else if inline {
                body_error(e, f, Purpose::Inline)
            } else {
                sql_fn_context(e, f, n, None)
            }
        })?);
    }
    if f.retset || want_set {
        Ok(CallOutput::Set(out))
    } else {
        Ok(CallOutput::Scalar(out.into_iter().next().unwrap_or(Datum::Null)))
    }
}

fn is_row_type(cx: &ExecContext, oid: Oid) -> bool {
    oid == oids::RECORD || cx.se.env.type_info(oid).is_some_and(|t| t.is_composite())
}

/// PG `check_sql_fn_retval` against a column definition list: statement `stmt` (the last one) must
/// give one assignment-coercible column per definition.
fn check_record_columns(cx: &ExecContext, f: &Function, stmt: usize, actual: &[TypeId], declared: &[TypeId]) -> Result<()> {
    let mismatch = |detail: String| {
        PgError::new(SqlState(*b"42P13"), "return type mismatch in function declared to return record")
            .with_detail(detail)
            .with_context_line(format!("SQL function \"{}\" statement {stmt}", f.name))
    };
    for (i, (from, to)) in actual.iter().zip(declared).enumerate() {
        if !can_coerce_type(&cx.se.env, &[from.oid], &[to.oid], CastContext::Assignment)? {
            return Err(mismatch(format!(
                "Final statement returns {} instead of {} at column {}.",
                type_name(cx, *from),
                type_name(cx, *to),
                i + 1
            )));
        }
    }
    if actual.len() != declared.len() {
        let many = if actual.len() < declared.len() { "few" } else { "many" };
        return Err(mismatch(format!("Final statement returns too {many} columns.")));
    }
    Ok(())
}

/// CALL of a SQL procedure: `result_type` is `record` when it has OUT / INOUT parameters (their
/// values come from the final statement's first row), else `void`.
pub fn call_sql_function_for_call(cx: &mut ExecContext, f: &Function, args: &[Datum], arg_types: &[TypeId], result_type: TypeId) -> Result<Datum> {
    Ok(call_sql_function(cx, f, args, arg_types, result_type, 0, false, false)?.into_scalar())
}

/// Turn one row of the final statement into the function's result value (PG `check_sql_fn_retval`).
fn shape_result_row(
    cx: &mut ExecContext,
    f: &Function,
    mut row: Vec<Datum>,
    col_types: &[TypeId],
    result_type: TypeId,
    fields: Option<&[(String, TypeId)]>,
    initial_layout: Option<&crate::record_check::RowLayout>,
    inline: bool,
    _as_returned: bool,
) -> Result<Datum> {
    let mismatch = |cx: &ExecContext, actual: TypeId| {
        let e = PgError::new(
            SqlState(*b"42P13"),
            format!("return type mismatch in function declared to return {}", type_name(cx, result_type)),
        )
        .with_detail(format!("Actual return type is {}.", type_name(cx, actual)));
        if inline {
            e
        } else {
            e.with_context_line(format!("SQL function \"{}\" during startup", f.name))
        }
    };
    match fields {
        None => {
            let (v, t) = match (row.len(), col_types.first()) {
                (1, Some(t)) => (row.pop().unwrap_or(Datum::Null), *t),
                (_, Some(_)) if result_type.oid == oids::RECORD => return Ok(Datum::record(row)),
                (_, Some(t)) => return Err(mismatch(cx, *t)),
                (_, None) => return Ok(Datum::Null),
            };
            if result_type.oid == oids::RECORD {
                return Ok(match v {
                    v @ (Datum::Record(_) | Datum::Null) => v,
                    v if t.oid == oids::RECORD => v,
                    v => Datum::record(vec![v]),
                });
            }
            if t.oid == result_type.oid {
                return Ok(v);
            }
            match coerce_value(cx, v, t, result_type) {
                Ok(v) => Ok(v),
                Err(e) if e.sqlstate == SqlState::INVALID_TEXT_REPRESENTATION => Err(mismatch(cx, t)),
                Err(e) => Err(e),
            }
        }
        Some(fields) => {
            // A single column that is, or converts by assignment to, the declared type is the result itself.
            let t = col_types.first().copied().unwrap_or(TypeId::UNKNOWN);
            if row.len() == 1 && result_type.oid != oids::RECORD {
                // A ROW(..) for a type of several columns is converted field by field below.
                if t.oid == result_type.oid || (t.oid == oids::RECORD && fields.len() == 1) {
                    return Ok(row.pop().unwrap_or(Datum::Null));
                }
                if cx.se.env.user_cast(t.oid, result_type.oid).is_some_and(|c| c.context <= CastContext::Assignment) {
                    let v = row.pop().unwrap_or(Datum::Null);
                    return crate::eval_cast::cast_value(cx, v, t, result_type, CastContext::Assignment);
                }
            }
            // A ROW(...) final column keeps its field types in its typmod: each field converts to the
            // declared field by assignment, as PG coerces a ROW to the composite it is returned as. A `record`
            // result (OUT parameters) is returned as it is: whoever reads a field checks its type.
            if row.len() == 1 && fields.len() != 1 && t.oid == oids::RECORD && result_type.oid != oids::RECORD {
                let shape = pgarbor_types::anon_record::field_types(&cx.se.env, t);
                if let (Datum::Record(inner), Some(src)) = (&row[0], shape) {
                    if inner.len() == fields.len() && src.len() == fields.len() {
                        let mut vals = Vec::with_capacity(fields.len());
                        for ((v, src_t), (_, ft)) in inner.clone().into_iter().zip(src.iter()).zip(fields.iter()) {
                            vals.push(coerce_value(cx, v, *src_t, *ft)?);
                        }
                        return Ok(match initial_layout {
                            Some(layout) => layout.outer_value(&pgarbor_types::datum::Record::with_stamp(vals, None)),
                            None => crate::record_check::new_row(cx, result_type.oid, vals),
                        });
                    }
                }
            }
            if row.len() == 1 && fields.len() != 1 {
                if t.oid == result_type.oid || t.oid == oids::RECORD || matches!(row[0], Datum::Record(_) | Datum::Null) {
                    return Ok(row.pop().unwrap_or(Datum::Null));
                }
            }
            if row.len() != fields.len() {
                let t = col_types.first().copied().unwrap_or(TypeId::UNKNOWN);
                let e = PgError::new(
                    SqlState(*b"42P13"),
                    format!("return type mismatch in function declared to return {}", type_name(cx, result_type)),
                )
                .with_detail(if row.len() < fields.len() {
                    "Final statement returns too few columns.".to_string()
                } else {
                    "Final statement returns too many columns.".to_string()
                });
                let _ = t;
                return Err(e);
            }
            let mut vals = Vec::with_capacity(fields.len());
            for ((v, (_, ft)), ct) in row.into_iter().zip(fields.iter()).zip(col_types.iter()) {
                vals.push(coerce_value(cx, v, *ct, *ft)?);
            }
            Ok(match initial_layout {
                Some(layout) => layout.outer_value(&pgarbor_types::datum::Record::with_stamp(vals, None)),
                None => crate::record_check::new_row(cx, result_type.oid, vals),
            })
        }
    }
}

/// Statements a SQL function may not contain (PG `init_execution_state` / `check_sql_fn_statements`).
fn check_sql_statement(f: &Function, stmt: &BoundStatement) -> Result<()> {
    if let BoundStatement::Transaction(_) = stmt {
        return Err(PgError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            format!("{} is not allowed in an SQL function", stmt.tag()),
        ));
    }
    if f.volatility != FuncVolatility::Volatile {
        let modifies = matches!(stmt, BoundStatement::Insert(_) | BoundStatement::Update(_) | BoundStatement::Delete(_));
        let query_modifies = matches!(stmt, BoundStatement::Query(q) if matches!(q.body, QueryBody::Select(_)) && !q.ctes.is_empty() && q.ctes.iter().any(|c| matches!(c.body, pgarbor_sql::ir::CteBody::Modify(_))));
        if modifies || query_modifies {
            return Err(PgError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                format!("{} is not allowed in a non-volatile function", stmt.tag()),
            ));
        }
    }
    Ok(())
}

/// Add the `SQL function "f" statement N` CONTEXT line; a positioned error inside the body moves its
/// position to `internal_position`/`internal_query`.
fn sql_fn_context(mut e: PgError, f: &Function, stmt_no: usize, text: Option<&str>) -> PgError {
    if let Some(p) = e.position.take() {
        e.internal_position = Some(p);
        e.internal_query = Some(f.body.clone());
        let _ = text;
    }
    let line = if stmt_no == 0 { format!("SQL function \"{}\" during startup", f.name) } else { format!("SQL function \"{}\" statement {}", f.name, stmt_no) };
    e.with_context_line(line)
}
