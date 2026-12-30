//! PL/pgSQL execution (lease EXE-06; PG `pl_exec.c`). The body is parsed by
//! `pgarbor_sql::plpgsql` (cached per body text) and interpreted statement by statement over the
//! caller's [`ExecContext`]: every SQL expression and statement runs through [`crate::spi`] with the
//! routine's variables bound as `$n` parameters by a binder hook ([`hook::VarHook`]).
//!
//! Module map: [`state`] (variables, scopes, name resolution, assignment), [`hook`] (binder hook and
//! expression / query evaluation with PG's error decoration), [`stmt`] (statement execution),
//! [`cursor`] (OPEN / FETCH / MOVE / CLOSE over materialized portals).
//!
//! Error CONTEXT lines follow `plpgsql_exec_error_callback`: `PL/pgSQL function f(integer) line 3 at
//! RAISE` for the innermost statement executing in each frame; `SQL statement "..."` /
//! `PL/pgSQL expression "..."` for SPI-run text (replaced by `internal_query` / `internal_position`
//! when the error has a position in that text). Notices raised while a statement runs get the same
//! lines.
pub mod cursor;
pub mod hook;
mod rowmatch;
pub mod state;
pub mod stmt;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use pgarbor_catalog::model::object::{Trigger, TriggerEvent};
use pgarbor_catalog::model::{ArgMode, FuncKind, Function};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::datum::Record;
use pgarbor_sql::plpgsql::{compile_body, Compile, PlFunction, Routine};
use pgarbor_types::{oids, Datum, TypeId};

use crate::context::ExecContext;
use crate::plfunc::{self, CallOutput};
use crate::tabledesc::TableDesc;
use crate::triggers::TransitionTables;

pub use state::Interp;

thread_local! {
    static TRIGGER_DEPTH: Cell<i32> = const { Cell::new(0) };
    static COMPILED: RefCell<HashMap<String, Rc<PlFunction>>> = RefCell::new(HashMap::new());
}

/// What loading the PL/pgSQL library does to the session: its settings' prefix is reserved.
pub fn load_library(cx: &ExecContext) {
    for warning in cx.se.guc.reserve_prefix("plpgsql") {
        cx.se.notice(warning);
    }
}

/// Compile (cached) the body of a routine. `CREATE FUNCTION` and `DO` have done it before; what is refused
/// here was created with `check_function_bodies` off, or names an object that is gone.
fn compile(cx: &ExecContext, body: &str, routine: &Routine) -> Result<Rc<PlFunction>> {
    load_library(cx);
    // As PG, a compiled body keeps the literals of its first compile whatever is SET afterwards.
    let key = format!("{routine:?}\n{body}");
    if let Some(f) = COMPILED.with(|p| p.borrow().get(&key).cloned()) {
        return Ok(f);
    }
    // The session env may predate a SET of standard_conforming_strings: the body is lexed under the current one.
    let env = cx.se.env.clone().with_standard_strings(crate::spi::lexing(cx).standard_conforming_strings);
    // PG applies the extra checks of compilation only for the validator (`forValidator`).
    let env = env.with_plpgsql_extra_checks(0, 0);
    let compiled = compile_body(body, &Compile { env: &env, routine, check_syntax: false });
    let f = Rc::new(compiled.map_err(|e| e.report(body, &routine.name, None))?);
    COMPILED.with(|p| {
        let mut m = p.borrow_mut();
        if m.len() > 512 {
            m.clear();
        }
        m.insert(key, Rc::clone(&f));
    });
    Ok(f)
}

/// The types of all parameters of `f` in a call with input arguments of these types.
fn parameter_types(cx: &ExecContext, f: &Function, arg_types: &[TypeId]) -> Vec<Oid> {
    let mut given = arg_types.iter();
    (f.args.iter())
        .map(|a| match a.mode {
            ArgMode::In | ArgMode::InOut | ArgMode::Variadic => match given.next() {
                Some(t) if pgarbor_types::registry::is_polymorphic(a.type_oid) => t.oid,
                _ => a.type_oid,
            },
            ArgMode::Out | ArgMode::Table => plfunc::resolve_declared_type(cx, f, a.type_oid, arg_types).oid,
        })
        .collect()
}

/// Call a PL/pgSQL function (scalar or set-returning). `result_type` is the call's resolved type.
pub fn call_function(
    cx: &mut ExecContext,
    f: &Function,
    args: Vec<Datum>,
    arg_types: Vec<TypeId>,
    result_type: TypeId,
    collation: Oid,
) -> Result<CallOutput> {
    // Taken before any statement of the body runs, which may call other functions.
    let record_desc = cx.stmt.record_desc.take();
    let has_out = f.args.iter().any(|a| matches!(a.mode, ArgMode::Out | ArgMode::InOut | ArgMode::Table));
    let types = parameter_types(cx, f, &arg_types);
    // PG do_compile: a parameter whose type is still polymorphic (an `anyarray` argument that names
    // no element type) cannot become a variable.
    if let Some(&t) = types.iter().find(|t| pgarbor_types::registry::is_polymorphic(**t)) {
        return Err(PgError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            format!("PL/pgSQL functions cannot accept type {}", plfunc::type_name(cx, TypeId::of(t))),
        )
        .with_context_line(format!("compilation of PL/pgSQL function \"{}\" near line 1", f.name)));
    }
    let ast = compile(cx, &f.body, &Routine::called(f, &types, result_type.oid))?;
    let sig = plfunc::signature(cx, f);
    let mut interp = Interp::new(sig, f.name.clone(), f.oid, ast.options);
    interp.read_only = f.volatility != pgarbor_catalog::model::FuncVolatility::Volatile;
    interp.retset = f.retset;
    interp.is_procedure = f.kind == FuncKind::Procedure;
    interp.ret_type = result_type;
    interp.record_desc = record_desc;
    interp.atomic = true;
    interp.collation = collation;
    if result_type.oid == oids::TRIGGER || result_type.oid == oids::EVENT_TRIGGER {
        return Err(PgError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            "trigger functions can only be called as triggers",
        )
        .with_context_line(format!("compilation of PL/pgSQL function \"{}\" near line 1", f.name)));
    }
    // Parameters: IN / INOUT / VARIADIC take the argument values; OUT parameters start NULL.
    let mut in_idx = 0usize;
    let mut out_vars = Vec::new();
    interp.push_scope(Some(f.name.clone()));
    for (pos, a) in f.args.iter().enumerate() {
        let is_in = matches!(a.mode, ArgMode::In | ArgMode::InOut | ArgMode::Variadic);
        let ty = if is_in {
            let t = arg_types.get(in_idx).copied().unwrap_or(TypeId::of(a.type_oid));
            if pgarbor_types::registry::is_polymorphic(a.type_oid) { t } else { TypeId::of(a.type_oid) }
        } else {
            plfunc::resolve_declared_type(cx, f, a.type_oid, &arg_types)
        };
        let value = if is_in { args.get(in_idx).cloned().unwrap_or(Datum::Null) } else { Datum::Null };
        if is_in {
            in_idx += 1;
        }
        let name = if a.name.is_empty() { format!("${}", pos + 1) } else { a.name.clone() };
        let value = crate::record_check::readable(cx, ty.oid, value).map_err(|e| {
            e.with_context_line(format!(
                "PL/pgSQL function {} while storing call arguments into local variables",
                interp.sig
            ))
        })?;
        let idx = interp.declare_var(cx, &name, ty, value)?;
        // `$n` names the n-th parameter, OUT parameters included.
        interp.param_slots.push(idx);
        if !a.name.is_empty() {
            interp.add_alias(&format!("${}", pos + 1), idx);
        }
        if matches!(a.mode, ArgMode::Out | ArgMode::InOut | ArgMode::Table) {
            out_vars.push(idx);
        }
    }
    // PG `plpgsql_compile`: a polymorphic result without OUT parameters is also the variable `$0`.
    if pgarbor_types::registry::is_polymorphic(f.ret) && !has_out && !f.retset {
        interp.declare_var(cx, "$0", result_type, Datum::Null)?;
    }
    interp.out_vars = out_vars;
    interp.declare_found(cx)?;
    let r = interp.run_block_top(cx, &ast.block);
    let r = r.and_then(|_| interp.finish(cx, f, &arg_types));
    interp.close_local_cursors();
    r
}

/// Run a DO block (`inline_code_block`). `nonatomic`: transaction control is allowed.
pub fn run_inline(cx: &mut ExecContext, code: &str, nonatomic: bool) -> Result<()> {
    let ast = compile(cx, code, &Routine::inline())?;
    let _guard = plfunc::DepthGuard::enter(plfunc::PLPGSQL_FRAME)?;
    let mut interp = Interp::new("inline_code_block".to_string(), "inline_code_block".to_string(), 0, ast.options);
    interp.ret_type = TypeId::of(oids::VOID);
    interp.is_inline = true;
    interp.atomic = !nonatomic;
    interp.push_scope(None);
    interp.declare_found(cx)?;
    let r = interp.run_block_top(cx, &ast.block);
    interp.close_local_cursors();
    r.map(|_| ())
}

/// Call a procedure (CALL): returns the values of the OUT / INOUT parameters (empty when none).
pub fn call_procedure(
    cx: &mut ExecContext,
    f: &Function,
    args: Vec<Datum>,
    arg_types: Vec<TypeId>,
    nonatomic: bool,
) -> Result<Vec<Datum>> {
    let types: Vec<Oid> = (f.args.iter().enumerate())
        .map(|(i, a)| match arg_types.get(i) {
            Some(t) if pgarbor_types::registry::is_polymorphic(a.type_oid) => t.oid,
            _ => a.type_oid,
        })
        .collect();
    let ast = compile(cx, &f.body, &Routine::called(f, &types, f.ret))?;
    let sig = plfunc::signature(cx, f);
    let mut interp = Interp::new(sig, f.name.clone(), f.oid, ast.options);
    interp.read_only = f.volatility != pgarbor_catalog::model::FuncVolatility::Volatile;
    interp.is_procedure = true;
    interp.ret_type = TypeId::of(oids::VOID);
    interp.atomic = !nonatomic;
    let mut out_vars = Vec::new();
    interp.push_scope(Some(f.name.clone()));
    for (pos, a) in f.args.iter().enumerate() {
        // Procedures take every non-OUT argument; OUT arguments are passed as NULL placeholders.
        let is_in = matches!(a.mode, ArgMode::In | ArgMode::InOut | ArgMode::Variadic);
        let value = args.get(pos).cloned().unwrap_or(Datum::Null);
        let ty = match arg_types.get(pos) {
            Some(t) if pgarbor_types::registry::is_polymorphic(a.type_oid) => *t,
            _ => TypeId::of(a.type_oid),
        };
        let name = if a.name.is_empty() { format!("${}", pos + 1) } else { a.name.clone() };
        let idx = interp.declare_var(cx, &name, ty, if is_in { value } else { Datum::Null })?;
        interp.param_slots.push(idx);
        if !a.name.is_empty() {
            interp.add_alias(&format!("${}", pos + 1), idx);
        }
        if matches!(a.mode, ArgMode::Out | ArgMode::InOut) {
            out_vars.push(idx);
        }
    }
    interp.out_vars = out_vars.clone();
    interp.declare_found(cx)?;
    let r = interp.run_block_top(cx, &ast.block);
    interp.close_local_cursors();
    r?;
    Ok(out_vars.iter().map(|&i| interp.var_value(i)).collect())
}


/// Call a trigger function with OLD / NEW images. `None`: it returned NULL.
pub(crate) fn call_trigger(
    cx: &mut ExecContext,
    trigger: &Trigger,
    td: &TableDesc,
    event: TriggerEvent,
    old: Option<&[Datum]>,
    new: Option<&[Datum]>,
    tables: TransitionTables,
) -> Result<Option<Vec<Datum>>> {
    let snapshot = cx.se.env.snapshot();
    let f = &snapshot.function(trigger.function).cloned()
        .ok_or_else(|| PgError::internal("stored trigger function not found"))?;
    let rowtype = TypeId::of(snapshot.relation(td.oid).ok_or_else(|| PgError::internal("trigger table not found"))?.rowtype);
    crate::ddl_objects::validate_trigger_function(f)?;
    let _depth = plfunc::DepthGuard::enter(plfunc::TRIGGER_FRAME)?;
    cx.check_interrupts()?;
    let inv = TriggerInvocation { trigger, td, rowtype, event, old, new };
    plfunc::with_function_context(cx, f, |cx| run_trigger_function(cx, f, inv, tables))
}

/// Trigger event metadata and row images passed to [`run_trigger_function`].
struct TriggerInvocation<'a> {
    trigger: &'a Trigger,
    td: &'a TableDesc,
    rowtype: TypeId,
    event: TriggerEvent,
    old: Option<&'a [Datum]>,
    new: Option<&'a [Datum]>,
}

/// The body of [`call_trigger`], inside the function's `SECURITY DEFINER` / `SET` context.
fn run_trigger_function(
    cx: &mut ExecContext,
    f: &Function,
    inv: TriggerInvocation<'_>,
    tables: TransitionTables,
) -> Result<Option<Vec<Datum>>> {
    let TriggerInvocation { trigger, td, rowtype, event, old, new } = inv;
    let ast = compile(cx, &f.body, &Routine::called(f, &[], f.ret))?;
    let mut interp = Interp::new(plfunc::signature(cx, f), f.name.clone(), f.oid, ast.options);
    interp.transition_tables = Rc::new(tables);
    interp.read_only = f.volatility != pgarbor_catalog::model::FuncVolatility::Volatile;
    interp.ret_type = TypeId::of(oids::TRIGGER);
    interp.trigger_oid = trigger.oid;
    interp.push_scope(Some(f.name.clone()));
    for (name, image) in [("old", old), ("new", new)] {
        let value = match image {
            Some(row) => Datum::Record(td.cols.iter().zip(row)
                .filter(|(col, _)| !col.dropped).map(|(_, val)| val.clone()).collect()),
            None => Datum::Null,
        };
        interp.declare_var(cx, name, rowtype, value)?;
    }
    let level = if trigger.row { "ROW" } else { "STATEMENT" };
    for (name, ty, value) in [
        ("tg_name", oids::NAME, trigger.name.as_str()), ("tg_when", oids::TEXT, trigger.timing.sql()),
        ("tg_level", oids::TEXT, level), ("tg_op", oids::TEXT, event.sql()), ("tg_table_name", oids::NAME, &td.name),
        ("tg_relname", oids::NAME, &td.name), ("tg_table_schema", oids::NAME, &td.schema),
    ] {
        interp.declare_var(cx, name, TypeId::of(ty), Datum::Text(value.into()))?;
    }
    interp.declare_var(cx, "tg_relid", TypeId::of(oids::OID), Datum::Oid(td.oid))?;
    let nargs = trigger.args.len() as i32;
    interp.declare_var(cx, "tg_nargs", TypeId::INT4, Datum::Int4(nargs))?;
    // TG_ARGV is numbered from 0, and NULL without arguments.
    let argv = if trigger.args.is_empty() {
        Datum::Null
    } else {
        Datum::Array(Box::new(pgarbor_types::array::Array {
            elem: oids::TEXT,
            dims: vec![(nargs, 0)],
            items: trigger.args.iter().map(|a| Datum::Text(a.as_str().into())).collect(),
        }))
    };
    interp.declare_var(cx, "tg_argv", TypeId::of(1009), argv)?;
    interp.declare_found(cx)?;
    let caller_view = cx.stmt.view.clone();
    if f.volatility == pgarbor_catalog::model::FuncVolatility::Volatile {
        cx.stmt.view = None;
    } else if cx.stmt.view.is_none() {
        // AFTER triggers: a non-volatile function reads as the calling statement did.
        cx.stmt.view = cx.stmt.trigger_view.clone();
    }
    let temp_writes = cx.txn.set_temp_writes(false);
    let result = at_trigger_depth(|| interp.run_block_top(cx, &ast.block));
    cx.txn.set_temp_writes(temp_writes);
    cx.stmt.view = caller_view;
    interp.close_local_cursors();
    interp.close_cursors_over_transition_tables(cx);
    result?;
    match interp.retval.take() {
        None => Err(PgError::new(SqlState(*b"2F005"), "control reached end of trigger procedure without RETURN")),
        Some((Datum::Null, _)) => Ok(None),
        // A statement-level trigger's result is ignored, whatever its shape.
        Some(_) if !trigger.row => Ok(None),
        Some((Datum::Record(values), ty)) => {
            let var_fields = interp.retval_fields.take();
            let own = pgarbor_types::record_version::own_type(ty.oid, &values);
            crate::record_check::readable(cx, ty.oid, Datum::Record(values))
                .and_then(|value| match value {
                    Datum::Record(values) => returned_trigger_row(cx, td, rowtype, values, ty, var_fields.as_deref()),
                    _ => Err(PgError::internal("trigger function returned a scalar")),
                })
                .map(Some)
                .map_err(|e| {
                    if e.sqlstate == SqlState(*b"22P07") && own != rowtype.oid {
                        e
                    } else {
                        e.with_context_line(format!("PL/pgSQL function {}() during function exit", f.name))
                    }
                })
        }
        // `exec_return` accepts rows and NULL only.
        Some(_) => Err(PgError::internal("trigger function returned a scalar")),
    }
}

/// The row a trigger returned as the table's live columns. A row of another type is matched by
/// position and must have exactly the table's column types (PG `convert_tuples_by_position`).
fn returned_trigger_row(
    cx: &mut ExecContext,
    td: &TableDesc,
    rowtype: TypeId,
    values: Record,
    ty: TypeId,
    var_fields: Option<&[(String, TypeId)]>,
) -> Result<Vec<Datum>> {
    let expected: Vec<&crate::tabledesc::ColDesc> = td.live_cols().collect();
    let own = pgarbor_types::record_version::own_type(ty.oid, &values);
    let values = match crate::record_check::live_values(cx, ty.oid, Datum::Record(values)) {
        Datum::Record(values) => values.into_fields(),
        _ => Vec::new(),
    };
    if own == rowtype.oid && values.len() == expected.len() {
        return Ok(values);
    }
    let want: Vec<(String, TypeId)> = expected.iter().map(|c| (c.name.clone(), c.ty)).collect();
    let got = rowmatch::RowColumns::of(cx, ty, var_fields);
    rowmatch::convert_by_position(cx, values, &got, &want, "returned row structure does not match the structure of the triggering table")
}

/// Run one event trigger function with `tg_event` and `tg_tag`; it returns no value.
pub(crate) fn call_event_trigger(cx: &mut ExecContext, f: &Function, event: &str, tag: &str) -> Result<()> {
    if f.language != plfunc::LANG_PLPGSQL {
        return Err(PgError::unimplemented("EXE-35", "event trigger function variant"));
    }
    let _depth = plfunc::DepthGuard::enter(plfunc::TRIGGER_FRAME)?;
    cx.check_interrupts()?;
    plfunc::with_function_context(cx, f, |cx| run_event_trigger_function(cx, f, event, tag))
}

fn run_event_trigger_function(cx: &mut ExecContext, f: &Function, event: &str, tag: &str) -> Result<()> {
    let ast = compile(cx, &f.body, &Routine::called(f, &[], f.ret))?;
    let mut interp = Interp::new(plfunc::signature(cx, f), f.name.clone(), f.oid, ast.options);
    interp.read_only = f.volatility != pgarbor_catalog::model::FuncVolatility::Volatile;
    interp.ret_type = TypeId::of(oids::EVENT_TRIGGER);
    interp.push_scope(Some(f.name.clone()));
    for (name, value) in [("tg_event", event), ("tg_tag", tag)] {
        interp.declare_var(cx, name, TypeId::of(oids::TEXT), Datum::Text(value.into()))?;
    }
    interp.declare_found(cx)?;
    let caller_view = cx.stmt.view.clone();
    if f.volatility == pgarbor_catalog::model::FuncVolatility::Volatile {
        cx.stmt.view = None;
    }
    let result = interp.run_block_top(cx, &ast.block);
    cx.stmt.view = caller_view;
    interp.close_local_cursors();
    result
}

/// Run `body` as the work of a trigger, which `pg_trigger_depth()` counts. Referential actions are
/// triggers in PostgreSQL and count as well.
pub(crate) fn at_trigger_depth<T>(body: impl FnOnce() -> T) -> T {
    TRIGGER_DEPTH.with(|depth| depth.set(depth.get() + 1));
    let out = body();
    TRIGGER_DEPTH.with(|depth| depth.set(depth.get() - 1));
    out
}

pub(crate) fn trigger_depth() -> i32 {
    TRIGGER_DEPTH.with(Cell::get)
}
