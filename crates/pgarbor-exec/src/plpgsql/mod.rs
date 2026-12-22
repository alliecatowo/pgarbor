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
pub mod compiled;
pub mod cursor;
pub mod hook;
pub mod state;
pub mod stmt;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use pgarbor_catalog::model::object::{Trigger, TriggerEvent};
use pgarbor_catalog::model::{ArgMode, FuncKind, Function};
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_types::context::TypeEnv;
use pgarbor_sql::plpgsql::{parse_body_with, PlBlock, PlFunction, PlSql, PlStmt, PlStmtKind};
use pgarbor_types::{oids, Datum, TypeId};

use crate::context::ExecContext;
use crate::plfunc::{self, CallOutput};
use crate::tabledesc::TableDesc;

use compiled::CallShape;
pub use state::Interp;

thread_local! {
    static TRIGGER_DEPTH: Cell<i32> = const { Cell::new(0) };
    static PARSED: RefCell<HashMap<String, Rc<PlFunction>>> = RefCell::new(HashMap::new());
}

/// Parse (cached) a body. Syntax errors with a cursor position are moved into the statement text
/// that contains the body (PG `function_parse_error_transpose`), or reported as an internal position
/// in the body; other compile errors get the `compilation of PL/pgSQL function "f" near line N`
/// CONTEXT line.
pub fn compile(cx: &ExecContext, body: &str, fname: &str, query: Option<&str>) -> Result<Rc<PlFunction>> {
    let standard = crate::spi::lex_settings(cx).standard_conforming_strings;
    if let Some(f) = PARSED.with(|p| p.borrow().get(body).filter(|_| standard).cloned()) {
        return Ok(f);
    }
    match parse_body_with(body, standard) {
        Ok(f) => {
            let f = Rc::new(f);
            if !standard {
                return Ok(f);
            }
            PARSED.with(|p| {
                let mut m = p.borrow_mut();
                if m.len() > 512 {
                    m.clear();
                }
                m.insert(body.to_string(), Rc::clone(&f));
            });
            Ok(f)
        }
        Err(pe) => {
            let mut e = pe.error;
            e.position = None;
            match pe.offset {
                Some(off) => {
                    let cursor = body.get(..off.min(body.len())).map(|s| s.chars().count()).unwrap_or(0) + 1;
                    match query.and_then(|q| transpose_position(body, q, cursor)) {
                        Some(p) => e.position = Some(p as u32),
                        None => {
                            e.internal_position = Some(cursor as u32);
                            e.internal_query = Some(body.to_string());
                        }
                    }
                    Err(e)
                }
                None => {
                    let line = body.get(..pe.near.min(body.len())).map(|s| s.matches('\n').count() + 1).unwrap_or(1);
                    Err(e.with_context_line(format!("compilation of PL/pgSQL function \"{fname}\" near line {line}")))
                }
            }
        }
    }
}

/// PG `match_prosrc_to_query`: the 1-based character position in `query` of character `cursor` of
/// `prosrc`, when `prosrc` occurs exactly once in `query` as a dollar-quoted or single-quoted literal.
pub fn transpose_position(prosrc: &str, query: &str, cursor: usize) -> Option<usize> {
    let q = query.as_bytes();
    let p = prosrc.as_bytes();
    let mut matchpos: Option<usize> = None;
    if q.len() < p.len() {
        return None;
    }
    for cur in 0..(q.len() - p.len()) {
        if q[cur] == b'$' && q.get(cur + 1..cur + 1 + p.len()) == Some(p) && q.get(cur + 1 + p.len()) == Some(&b'$') {
            if matchpos.is_some() {
                return None;
            }
            let chars_before = query.get(..cur + 1).map(|s| s.chars().count())?;
            matchpos = Some(chars_before + cursor);
        } else if q[cur] == b'\'' {
            if let Some(newcp) = match_literal(prosrc, &query[cur + 1..], cursor) {
                if matchpos.is_some() {
                    return None;
                }
                let chars_before = query.get(..cur + 1).map(|s| s.chars().count())?;
                matchpos = Some(chars_before + newcp);
            }
        }
    }
    matchpos.filter(|m| *m > 0)
}

/// PG `match_prosrc_to_literal`.
fn match_literal(prosrc: &str, literal: &str, cursor: usize) -> Option<usize> {
    let lit = literal.as_bytes();
    let mut li = 0usize;
    let mut newcp = cursor as i64;
    let mut cursorpos = cursor as i64;
    for ch in prosrc.chars() {
        cursorpos -= 1;
        if lit.get(li) == Some(&b'\\') {
            li += 1;
            if cursorpos > 0 {
                newcp += 1;
            }
        } else if lit.get(li) == Some(&b'\'') {
            if lit.get(li + 1) != Some(&b'\'') {
                return None;
            }
            li += 1;
            if cursorpos > 0 {
                newcp += 1;
            }
        }
        let mut buf = [0u8; 4];
        let enc = ch.encode_utf8(&mut buf).as_bytes();
        if lit.get(li..li + enc.len()) != Some(enc) {
            return None;
        }
        li += enc.len();
    }
    if lit.get(li) == Some(&b'\'') && lit.get(li + 1) != Some(&b'\'') {
        return Some(newcp.max(0) as usize);
    }
    None
}

/// Call a PL/pgSQL function (scalar or set-returning). `result_type` is the call's resolved type.
pub fn call_function(
    cx: &mut ExecContext,
    f: &Function,
    args: Vec<Datum>,
    arg_types: Vec<TypeId>,
    result_type: TypeId,
) -> Result<CallOutput> {
    let ast = compile(cx, &f.body, &f.name, None)?;
    let has_out = f.args.iter().any(|a| matches!(a.mode, ArgMode::Out | ArgMode::InOut | ArgMode::Table));
    let is_procedure = f.kind == FuncKind::Procedure;
    let rejection = return_value_rejection(f.retset, has_out, is_procedure, result_type.oid == oids::VOID);
    check_return_values(&ast.block, &f.body, cx.se.services.current_query().as_deref(), rejection)?;
    let sig = compiled::signature(cx, f, CallShape::of_call(f, arg_types.iter().copied()));
    let mut interp = Interp::new(sig, f.name.clone(), f.oid, ast.options);
    interp.read_only = f.volatility != pgarbor_catalog::model::FuncVolatility::Volatile;
    interp.retset = f.retset;
    interp.is_procedure = f.kind == FuncKind::Procedure;
    interp.ret_type = result_type;
    interp.atomic = true;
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
        let idx = interp.declare_var(cx, &name, ty, value)?;
        if is_in {
            // `$n` aliases the n-th input parameter.
            interp.param_slots.push(idx);
            if !a.name.is_empty() {
                interp.add_alias(&format!("${in_idx}"), idx);
            }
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
    match r {
        Ok(v) => Ok(v),
        Err(e) => Err(e),
    }
}

/// PG `make_return_stmt`: why a RETURN with a value is rejected in a routine of this shape, or None
/// when a value is allowed. The checks run in PG's order: set result, OUT parameters, procedure, void.
pub fn return_value_rejection(retset: bool, has_out: bool, is_procedure: bool, is_void: bool) -> Option<&'static str> {
    if retset {
        Some("RETURN cannot have a parameter in function returning set")
    } else if has_out {
        Some("RETURN cannot have a parameter in function with OUT parameters")
    } else if is_procedure {
        Some("RETURN cannot have a parameter in a procedure")
    } else if is_void {
        Some("RETURN cannot have a parameter in function returning void")
    } else {
        None
    }
}

/// The first RETURN with a value in a statement list, depth first in source order.
fn first_return_value(stmts: &[PlStmt]) -> Option<&PlSql> {
    stmts.iter().find_map(|s| match &s.kind {
        PlStmtKind::Return { expr: Some(e) } => Some(e),
        PlStmtKind::Block(b) => first_return_value_in_block(b),
        PlStmtKind::If { arms, else_body } | PlStmtKind::Case { arms, else_body, .. } => arms
            .iter()
            .find_map(|(_, body)| first_return_value(body))
            .or_else(|| else_body.as_deref().and_then(first_return_value)),
        PlStmtKind::Loop { body, .. }
        | PlStmtKind::While { body, .. }
        | PlStmtKind::ForInt { body, .. }
        | PlStmtKind::ForQuery { body, .. }
        | PlStmtKind::ForCursor { body, .. }
        | PlStmtKind::Foreach { body, .. } => first_return_value(body),
        _ => None,
    })
}

fn first_return_value_in_block(b: &PlBlock) -> Option<&PlSql> {
    first_return_value(&b.body).or_else(|| b.handlers.as_ref().and_then(|hs| hs.iter().find_map(|h| first_return_value(&h.body))))
}

/// Compile-time RETURN check (PG rejects it while parsing, before any statement runs). Errors at the
/// expression, positioned in the statement text when it can be mapped back to it.
pub fn check_return_values(block: &PlBlock, body: &str, query: Option<&str>, rejection: Option<&'static str>) -> Result<()> {
    let (Some(msg), Some(e)) = (rejection, first_return_value_in_block(block)) else {
        return Ok(());
    };
    let mut err = PgError::new(SqlState::DATATYPE_MISMATCH, msg);
    let cursor = body.get(..e.offset.min(body.len())).map(|s| s.chars().count()).unwrap_or(0) + 1;
    match query.and_then(|q| transpose_position(body, q, cursor)) {
        Some(p) => err.position = Some(p as u32),
        None => {
            err.internal_position = Some(cursor as u32);
            err.internal_query = Some(body.to_string());
        }
    }
    Err(err)
}

/// Run a DO block (`inline_code_block`). `nonatomic`: transaction control is allowed.
pub fn run_inline(cx: &mut ExecContext, code: &str, nonatomic: bool) -> Result<()> {
    let query = cx.se.services.current_query();
    let ast = compile(cx, code, "inline_code_block", query.as_deref())?;
    let _guard = plfunc::DepthGuard::enter()?;
    let mut interp = Interp::new("inline_code_block".to_string(), "inline_code_block".to_string(), 0, ast.options);
    interp.ret_type = TypeId::of(oids::VOID);
    interp.is_inline = true;
    interp.atomic = !nonatomic;
    check_return_values(&ast.block, code, query.as_deref(), return_value_rejection(false, false, false, true))?;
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
    let ast = compile(cx, &f.body, &f.name, None)?;
    let has_out = f.args.iter().any(|a| matches!(a.mode, ArgMode::Out | ArgMode::InOut | ArgMode::Table));
    check_return_values(&ast.block, &f.body, cx.se.services.current_query().as_deref(), return_value_rejection(false, has_out, true, true))?;
    // `arg_types` has a slot for every argument, OUT ones included.
    let inputs = f.args.iter().zip(&arg_types).filter(|(a, _)| a.mode != ArgMode::Out).map(|(_, t)| *t);
    let sig = compiled::signature(cx, f, CallShape::of_call(f, inputs));
    let mut interp = Interp::new(sig, f.name.clone(), f.oid, ast.options);
    interp.read_only = f.volatility != pgarbor_catalog::model::FuncVolatility::Volatile;
    interp.is_procedure = true;
    interp.ret_type = TypeId::of(oids::VOID);
    interp.atomic = !nonatomic;
    let mut in_idx = 0usize;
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
        if is_in {
            in_idx += 1;
            interp.param_slots.push(idx);
            if !a.name.is_empty() {
                interp.add_alias(&format!("${in_idx}"), idx);
            }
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
) -> Result<Option<Vec<Datum>>> {
    let snapshot = cx.se.env.snapshot();
    let f = &snapshot.function(trigger.function).cloned()
        .ok_or_else(|| PgError::internal("stored trigger function not found"))?;
    let rowtype = TypeId::of(snapshot.relation(td.oid).ok_or_else(|| PgError::internal("trigger table not found"))?.rowtype);
    crate::ddl_objects::validate_trigger_function(f)?;
    let _depth = plfunc::DepthGuard::enter()?;
    cx.check_interrupts()?;
    plfunc::with_function_context(cx, f, |cx| run_trigger_function(cx, f, trigger, td, rowtype, event, old, new))
}

/// The body of [`call_trigger`], inside the function's `SECURITY DEFINER` / `SET` context.
fn run_trigger_function(
    cx: &mut ExecContext,
    f: &Function,
    trigger: &Trigger,
    td: &TableDesc,
    rowtype: TypeId,
    event: TriggerEvent,
    old: Option<&[Datum]>,
    new: Option<&[Datum]>,
) -> Result<Option<Vec<Datum>>> {
    let ast = compile(cx, &f.body, &f.name, None)?;
    let mut interp = Interp::new(compiled::signature(cx, f, CallShape::Trigger(trigger.oid)), f.name.clone(), f.oid, ast.options);
    interp.read_only = f.volatility != pgarbor_catalog::model::FuncVolatility::Volatile;
    interp.ret_type = TypeId::of(oids::TRIGGER);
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
    result?;
    match interp.retval.take() {
        None => Err(PgError::new(SqlState(*b"2F005"), "control reached end of trigger procedure without RETURN")),
        Some((Datum::Null, _)) => Ok(None),
        // A statement-level trigger's result is ignored, whatever its shape.
        Some(_) if !trigger.row => Ok(None),
        Some((Datum::Record(values), ty)) => {
            returned_trigger_row(cx, td, rowtype, values, ty)
                .map(Some)
                .map_err(|e| e.with_context_line(format!("PL/pgSQL function {}() during function exit", f.name)))
        }
        // `exec_return` accepts rows and NULL only.
        Some(_) => Err(PgError::internal("trigger function returned a scalar")),
    }
}

/// The row a trigger returned as the table's live columns. A row of another type is matched by
/// position and must have exactly the table's column types (PG `convert_tuples_by_position`).
fn returned_trigger_row(
    cx: &ExecContext,
    td: &TableDesc,
    rowtype: TypeId,
    mut values: Vec<Datum>,
    ty: TypeId,
) -> Result<Vec<Datum>> {
    let expected: Vec<&crate::tabledesc::ColDesc> = td.live_cols().collect();
    if ty == rowtype && values.len() == expected.len() {
        return Ok(values);
    }
    let types: Vec<TypeId> = if let Some(fields) = cx.se.env.composite_fields(ty.oid) {
        // Named composites can carry slots for dropped attributes.
        if values.len() == fields.len() {
            values = values.into_iter().zip(fields.iter()).filter(|(_, f)| !f.dropped).map(|(v, _)| v).collect();
        }
        fields.iter().filter(|f| !f.dropped).map(|f| f.type_id).collect()
    } else if let Some(types) = pgarbor_types::anon_record::field_types(&cx.se.env, ty) {
        types.to_vec()
    } else {
        values.iter().map(|v| TypeId::of(state::datum_type(v))).collect()
    };
    let mismatch = |detail: String| {
        PgError::new(
            SqlState::DATATYPE_MISMATCH,
            "returned row structure does not match the structure of the triggering table",
        )
        .with_detail(detail)
    };
    for (i, (got, want)) in types.iter().zip(&expected).enumerate() {
        if got.oid != want.ty.oid || (got.typmod != want.ty.typmod && want.ty.typmod >= 0) {
            let name = |t: TypeId| pgarbor_types::names::format_type(&cx.se.env, t.oid, t.typmod);
            return Err(mismatch(format!(
                "Returned type {} does not match expected type {} in column \"{}\" (position {}).",
                name(*got)?,
                name(want.ty)?,
                want.name,
                i + 1
            )));
        }
    }
    if types.len() != expected.len() || values.len() != expected.len() {
        return Err(mismatch(format!(
            "Number of returned columns ({}) does not match expected column count ({}).",
            types.len(),
            expected.len()
        )));
    }
    Ok(values)
}

/// Run one event trigger function with `tg_event` and `tg_tag`; it returns no value.
pub(crate) fn call_event_trigger(cx: &mut ExecContext, f: &Function, event: &str, tag: &str) -> Result<()> {
    if f.language != plfunc::LANG_PLPGSQL {
        return Err(PgError::unimplemented("EXE-35", "event trigger function variant"));
    }
    let _depth = plfunc::DepthGuard::enter()?;
    cx.check_interrupts()?;
    plfunc::with_function_context(cx, f, |cx| run_event_trigger_function(cx, f, event, tag))
}

fn run_event_trigger_function(cx: &mut ExecContext, f: &Function, event: &str, tag: &str) -> Result<()> {
    let ast = compile(cx, &f.body, &f.name, None)?;
    let mut interp = Interp::new(compiled::signature(cx, f, CallShape::EventTrigger), f.name.clone(), f.oid, ast.options);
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

#[cfg(test)]
mod return_rejection_tests {
    use super::return_value_rejection;

    #[test]
    fn rejection_follows_pg_order() {
        // A set-returning routine is reported as such even when it is also void.
        assert_eq!(
            return_value_rejection(true, false, false, true),
            Some("RETURN cannot have a parameter in function returning set")
        );
        // OUT parameters win over the procedure and void reasons.
        assert_eq!(
            return_value_rejection(false, true, true, true),
            Some("RETURN cannot have a parameter in function with OUT parameters")
        );
        assert_eq!(
            return_value_rejection(false, false, true, true),
            Some("RETURN cannot have a parameter in a procedure")
        );
        assert_eq!(
            return_value_rejection(false, false, false, true),
            Some("RETURN cannot have a parameter in function returning void")
        );
        assert_eq!(return_value_rejection(false, false, false, false), None);
    }
}
