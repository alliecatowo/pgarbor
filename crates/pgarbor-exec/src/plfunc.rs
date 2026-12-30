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

use std::cell::Cell;

use pgarbor_catalog::ext::LanguageEngine;
use pgarbor_catalog::model::{FuncVolatility, Function};
use pgarbor_common::{stack, Oid, PgError, Result};
use pgarbor_sql::binder::plhook::{PlConflict, PlVarHook};
use pgarbor_sql::ir::BoundExpr;
use pgarbor_types::{Datum, TypeId};

use crate::context::ExecContext;
use crate::spi;

#[path = "plfunc_call.rs"]
mod plfunc_call;
pub use plfunc_call::{
    call_sql_function, call_sql_function_for_call, check_domain, coerce_value, composite_fields,
    in_params, out_params, resolve_declared_type, result_fields, signature, type_name,
};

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

/// Call-site result shape, collation, and evaluation flags shared by routine dispatchers.
#[derive(Clone, Copy, Debug)]
pub struct CallShape {
    pub result_type: TypeId,
    pub collation: Oid,
    pub want_set: bool,
    pub const_args: bool,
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
    let shape = CallShape { result_type, collation, want_set, const_args: false };
    call_user_function_shaped(cx, oid, args, arg_types, shape)
}

/// Like `call_user_function`; `shape.const_args` says the call's argument expressions are all constants at the
/// call site, which is when PG evaluates the call at plan time (IMMUTABLE) or inlines it with the constants
/// folded (other volatilities). See `call_sql_function`.
pub fn call_user_function_shaped(
    cx: &mut ExecContext,
    oid: Oid,
    args: Vec<Datum>,
    arg_types: Vec<TypeId>,
    shape: CallShape,
) -> Result<CallOutput> {
    let f = lookup(cx, oid)?;
    crate::perm::require_call(cx, &f)?;
    call_checked_function(cx, f, args, arg_types, shape)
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
    let shape = CallShape { result_type: ret, collation: 0, want_set: false, const_args: false };
    let call = |cx: &mut ExecContext| call_checked_function(cx, checker, vec![Datum::Oid(func)], oid_type, shape);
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
    if let Some(symbol) = symbol
        && crate::fdw::validate_options(cx, &symbol, check)? {
            return Ok(());
        }
    let f = lookup(cx, check.validator)?;
    let null_is_void = f.ret == pgarbor_types::oids::VOID && f.language != pgarbor_catalog::builtin::LANG_SQL;
    let ret = TypeId::of(f.ret);
    let args = vec![pgarbor_catalog::vrel::rowbuild::d::text_array(&check.options), Datum::Oid(check.catalog)];
    let types = vec![TypeId::TEXT_ARRAY, TypeId::of(pgarbor_types::oids::OID)];
    let shape = CallShape { result_type: ret, collation: 0, want_set: false, const_args: false };
    let out = call_checked_function(cx, f, args, types, shape)?;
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
    shape: CallShape,
) -> Result<CallOutput> {
    let CallShape { result_type, collation, want_set, const_args: _ } = shape;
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
                let sql_shape = CallShape { collation: body_collation(collation), ..shape };
                call_sql_function(cx, &f, &args, &arg_types, sql_shape)
            }),
            Some(LanguageEngine::PlPgSql) => crate::stat_counts::call(cx, f.oid, true, |cx| {
                crate::plpgsql::call_function(cx, &f, args, arg_types, result_type, body_collation(collation))
            }),
            Some(LanguageEngine::Internal) => {
                crate::internal_fn::call(cx, &f, &args, &arg_types, result_type, want_set, collation)
            }
            Some(LanguageEngine::C) => match &f.probin {
                Some(file) if pgarbor_catalog::native::bundled(file).is_none() => {
                    crate::native::call(cx, crate::native::NativeCallSpec {
                        file,
                        symbol: &f.body,
                        args: &args,
                        arg_types: &arg_types,
                        result_type,
                        want_set,
                        collation,
                    })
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
