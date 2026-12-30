//! Expression evaluator, part 2: function calls, operators, `ANY/ALL (array)`, row comparison
//! (lease EXE-06, north-star).
//!
//! ## Function and operator calls
//! `FuncCall(f)`: resolve the builtin with [`resolve_handle`] (cached in `rt.funcs`); a proc OID
//! `>= 16384` is a user function -> `error::user_function_unsupported("EXE-06", name)` (0A000).
//! Evaluate `f.args` left to right (no short circuit, PG evaluates all arguments of an ordinary
//! function), then:
//! * **strict** procs (`handle.proc.strict` or `f.strict`): any NULL argument -> NULL without calling;
//! * `FuncImpl::Scalar` -> `handle.call(args, &FuncCtx)`;
//! * `FuncImpl::External`: FIRST ask [`crate::session_fns::handles`]`(proc)`; exec-owned procs
//!   (`nextval`, `setval`, `currval`, `lastval`, advisory locks, `set_config`, ...) run through
//!   `session_fns::call(ex, proc, &args, arg_types)` because they need `&mut` transaction access.
//!   Otherwise `sysfuncs::handles(proc)` -> `handle.call` (the `SessionContext` forwards to the catalog
//!   functions); otherwise 0A000 `function {name} is not supported`;
//! * `FuncImpl::Set` / retset=true in a scalar position: XX000 (the planner puts SRFs in `ProjectSet`
//!   / `FunctionScan`, see `eval_srf`);
//! * `FuncImpl::Aggregate` / `Window`: XX000 `aggregate function called as a plain function`.
//!   `FuncCtx` = `{env: &cx.se.env, io: &cx.se.io, session: &ExecSessionContext, arg_types (the static
//! types of the argument expressions), result_type: e.ty, collation: 0}`; build it with
//!   [`with_func_ctx`].
//!
//! `Op(o)`: identical, using `o.op.proc` as the function and `o.args` (1 or 2 arguments).
//! [`call_operator`] evaluates an `OpRef` over ALREADY evaluated datums (used by NULLIF, row
//! comparison, hash/merge join residuals, sort `USING`, ANY/ALL).
//!
//! ## ScalarArrayOp (`x op ANY|ALL (array)`) - PG `ExecEvalScalarArrayOp`
//! Evaluate `left`, then `right` (array); NULL array -> NULL. NULL left with a non-empty array -> NULL
//! (when `op` is strict). Walk elements in order calling `op` on `(left, elem)` (element type =
//! operator right type): `use_or` (ANY): first TRUE -> TRUE; remember NULL results; end -> NULL if any
//! NULL seen else FALSE. ALL: first FALSE -> FALSE; NULL results remembered; end -> NULL if any NULL
//! else TRUE. Empty array: ANY -> FALSE, ALL -> TRUE (even for NULL left). `IN (list)` arrives as
//! `ScalarArrayOp` over `Array` literal expressions; optimize `Const` arrays of equality tests on
//! hashable types with a set only if it keeps results identical (optional).
//!
//! ## RowCompare (`(a,b) < (c,d)`) - PG `ExecEvalRowCompare`
//! For i in 0..n: `r = eq_ops[i](left[i], right[i])` for i < n-1 style: compare columns left to right;
//! if the pair is NULL on either side the whole comparison is NULL unless an EARLIER pair was decisive;
//! the first column pair that is not equal decides using `ops[i]` of that pair (`<`, `<=`, `>`, `>=`
//! per `kind`); if all earlier pairs are equal and the last pair decides with `ops[n-1]`. All pairs
//! equal: `Le`/`Ge` -> TRUE, `Lt`/`Gt` -> FALSE. A NULL in a pair examined before a decisive result
//! yields NULL.
use pgarbor_types::tsearch::funcs;
use pgarbor_catalog::sysfuncs;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::anon_record::element_type;
use pgarbor_sql::ir::{BoundExpr, ExprKind, FuncCallExpr, OpExpr, OpRef, RowCompare, RowCompareKind, ScalarArrayOp};
use pgarbor_types::context::{FuncCtx, TypeEnv};
use pgarbor_types::text::collate::with_collation;
use pgarbor_types::func::{self, FuncHandle, FuncImpl};
use pgarbor_types::{Datum, TypeId};

use crate::context::ExecContext;
use crate::error;
use crate::eval;
use crate::exec_session::ExecSessionContext;
use crate::runtime::Executor;
use crate::session_fns;

/// `array_to_string(anyarray, text)`.
const ARRAY_TO_STRING: u32 = 395;

/// Lease that owns this file (used for `unimplemented` / user-function errors).
const LEASE: &str = "EXE-06";

/// First OID handed out to user-created objects; smaller OIDs are catalog builtins.
pub(crate) const FIRST_USER_OID: u32 = 16384;

/// Resolve (and cache in `ex.rt.funcs`) the builtin `pg_proc` implementation. User functions
/// (`oid >= 16384`) -> 0A000 via `error::user_function_unsupported`. The first use by each effective role
/// checks EXECUTE: one executor can serve several (REINDEX builds each index as its table's owner).
pub fn resolve_handle(ex: &mut Executor, proc_oid: u32, name: &str) -> Result<FuncHandle> {
    if proc_oid >= FIRST_USER_OID {
        return Err(error::user_function_unsupported(LEASE, name));
    }
    let key = (ex.cx.se.env.current_user(), proc_oid);
    if let Some(h) = ex.rt.funcs.get(&key) {
        return Ok(*h);
    }
    if !ex.cx.stmt.executable.contains(&proc_oid) {
        crate::perm::require_builtin_privilege(&ex.cx.se, proc_oid)?;
    }
    let h = func::implementation(proc_oid)?;
    ex.rt.funcs.insert(key, h);
    Ok(h)
}

/// [`resolve_handle`] for a support function of a user aggregate. PostgreSQL checks EXECUTE on it as the
/// aggregate's owner, not as the current user, so the caller has done that.
pub(crate) fn resolve_support_handle(ex: &mut Executor, proc_oid: u32) -> Result<FuncHandle> {
    if let Some(h) = ex.rt.support_funcs.get(&proc_oid) {
        return Ok(*h);
    }
    let h = func::implementation(proc_oid)?;
    ex.rt.support_funcs.insert(proc_oid, h);
    Ok(h)
}

/// [`with_func_ctx`] for a call with the input collation `collation` (`BoundExpr::collation` of its arguments).
pub fn with_collated_ctx<T>(
    cx: &ExecContext,
    collation: Oid,
    arg_types: &[TypeId],
    result_type: TypeId,
    f: impl FnOnce(&FuncCtx) -> Result<T>,
) -> Result<T> {
    with_func_ctx(cx, arg_types, result_type, |ctx| {
        with_collation(ctx.env, collation, |env| f(&FuncCtx { collation, env, ..*ctx }))
    })
}

/// Run `f` with a `FuncCtx` for a call whose argument expression types are `arg_types` and whose
/// result type is `result_type` (module docs). Only shared borrows of `cx` are needed.
pub fn with_func_ctx<T>(
    cx: &ExecContext,
    arg_types: &[TypeId],
    result_type: TypeId,
    f: impl FnOnce(&FuncCtx) -> Result<T>,
) -> Result<T> {
    let session = ExecSessionContext::new(&cx.se, &*cx.txn);
    let ctx = FuncCtx {
        env: &cx.se.env,
        io: &cx.se.io,
        session: &session,
        arg_types,
        result_type,
        collation: 0,
    };
    f(&ctx)
}

/// XX000 for a set-returning function reached in a scalar position (the planner must route it to
/// `ProjectSet` / `FunctionScan`).
fn set_in_scalar_context() -> PgError {
    PgError::internal("set-valued function called in context that cannot accept a set")
}

/// Shared core of every scalar invocation: checks the implementation kind, applies strictness
/// (`strict` is the call-site flag; the proc's own `proisstrict` is honored too), then dispatches
/// exec-owned, catalog-owned or builtin implementations.
fn invoke(
    ex: &mut Executor,
    handle: &FuncHandle,
    strict: bool,
    args: &[Datum],
    arg_types: &[TypeId],
    result_type: TypeId,
) -> Result<Datum> {
    invoke_collated(ex, handle, strict, args, arg_types, result_type, 0)
}

/// [`invoke`] with the input collation the call resolved to (0 = the database default).
fn invoke_collated(
    ex: &mut Executor,
    handle: &FuncHandle,
    strict: bool,
    args: &[Datum],
    arg_types: &[TypeId],
    result_type: TypeId,
    collation: u32,
) -> Result<Datum> {
    let proc = handle.proc;
    match handle.imp {
        FuncImpl::Scalar(_) | FuncImpl::External => {}
        FuncImpl::Set(_) => return Err(set_in_scalar_context()),
        FuncImpl::Aggregate => return Err(PgError::internal("aggregate function called as a plain function")),
        FuncImpl::Window => return Err(PgError::internal("window function called as a plain function")),
    }
    if proc.retset {
        return Err(set_in_scalar_context());
    }
    if proc.name == "pgarbor_file_schema" {
        crate::eval_srf::require_file_read_role(&*ex.cx, proc.name)?;
    }
    if (strict || proc.strict) && args.iter().any(|a| a.is_null()) {
        return Ok(Datum::Null);
    }
    if funcs::takes_query(proc) {
        let base = args.first().ok_or_else(|| PgError::internal("ts_rewrite without a query"))?;
        if matches!(base, Datum::TsQuery(query) if query.is_empty()) {
            return Ok(base.clone());
        }
        // PG `tsquery_rewrite_query` reads a cursor 100 rows at a time, and has already fetched
        // the next batch when it sees that the query is empty.
        let mut cursor = crate::spi::open_query(ex.cx, text_arg(args, 1)?)?;
        let mut rows = cursor.fetch(ex.cx, Some(100))?;
        let mut rewrite = funcs::TsRewriteRows::new(base, &cursor.types())?;
        while !rows.is_empty() && !rewrite.is_empty() {
            rewrite.apply(&rows)?;
            rows = cursor.fetch(ex.cx, Some(100))?;
        }
        return rewrite.finish();
    }
    if let FuncImpl::External = handle.imp {
        if proc.prosrc == "domain_in" && proc.nargs == 3 {
            return crate::eval_cast::eval_domain_in(ex, args);
        }
        if matches!(proc.name, "current_schema" | "current_schemas") {
            crate::temp::init_pending_namespace(ex.cx)?;
        }
        if session_fns::handles(proc) {
            return session_fns::call(ex, proc, args, arg_types);
        }
        if proc.name == "pgarbor_file_schema" {
            return crate::eval_srf::call_file_schema(&*ex.cx, args);
        }
        if !sysfuncs::handles(proc) {
            return Err(PgError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                format!("function {} is not supported", proc.name),
            ));
        }
    }
    let converted = match crate::json_casts::builder(proc.name) {
        Some(layout) => crate::json_casts::convert_args(ex.cx, layout, args, arg_types)?,
        None => std::borrow::Cow::Borrowed(args),
    };
    let args = &*converted;
    let out = with_collated_ctx(&*ex.cx, collation, arg_types, result_type, |ctx| handle.call(args, ctx))?;
    if is_populate_record(proc.name) {
        check_populated_record(ex, result_type, &out)?;
    }
    match proc.name {
        "jsonb_populate_record_valid" if out == Datum::Bool(true) => {
            populated_record_is_valid(ex, args, arg_types, collation)
        }
        "pg_input_is_valid" if out == Datum::Bool(true) => {
            Ok(Datum::Bool(input_constraint_error(ex, args)?.is_none()))
        }
        "pg_input_error_info" if matches!(&out, Datum::Record(f) if f.iter().all(Datum::is_null)) => {
            Ok(match input_constraint_error(ex, args)? {
                Some(e) => Datum::record(vec![
                    Datum::Text(e.message.clone()),
                    e.detail.clone().map_or(Datum::Null, Datum::Text),
                    e.hint.clone().map_or(Datum::Null, Datum::Text),
                    Datum::text(e.sqlstate.code()),
                ]),
                None => out,
            })
        }
        _ => Ok(out),
    }
}

/// The functions that build a row from JSON, whose values are input like any other.
pub(crate) fn is_populate_record(name: &str) -> bool {
    matches!(
        name,
        "json_populate_record"
            | "jsonb_populate_record"
            | "json_populate_recordset"
            | "jsonb_populate_recordset"
            | "json_to_record"
            | "jsonb_to_record"
            | "json_to_recordset"
            | "jsonb_to_recordset"
    )
}

/// The domain constraints of a row such a function built (PG `populate_record_field` ends in
/// `domain_check`). The row type is a named composite, a domain over one, or a column definition
/// list. A kept field of the base record was checked when that record was made.
pub(crate) fn check_populated_record(ex: &mut Executor, row_ty: TypeId, row: &Datum) -> Result<()> {
    use crate::eval_cast::check_domain_input;
    let columns = ex.cx.se.env.record_shapes().named_fields(row_ty);
    match (columns, row) {
        (Some(columns), Datum::Record(fields)) => {
            for ((_, ty), field) in columns.into_iter().zip(fields) {
                check_domain_input(ex, ty, field)?;
            }
        }
        (Some(_), _) => {}
        (None, _) => check_domain_input(ex, row_ty, row)?,
    }
    Ok(())
}

/// `jsonb_populate_record_valid` for input the types accepted: false when a domain refuses it.
fn populated_record_is_valid(
    ex: &mut Executor,
    args: &[Datum],
    arg_types: &[TypeId],
    collation: u32,
) -> Result<Datum> {
    use crate::eval_cast::DomainCheckError;
    const JSONB_POPULATE_RECORD: Oid = 3209;
    let row_ty = arg_types.first().copied().ok_or_else(|| PgError::internal("no row argument"))?;
    let handle = func::implementation(JSONB_POPULATE_RECORD)?;
    let row = with_collated_ctx(&*ex.cx, collation, arg_types, row_ty, |ctx| handle.call(args, ctx))?;
    match crate::eval_cast::check_domain_input(ex, row_ty, &row) {
        Ok(()) => Ok(Datum::Bool(true)),
        Err(DomainCheckError::Soft(_)) => Ok(Datum::Bool(false)),
        Err(DomainCheckError::Hard(e)) => Err(e),
    }
}

/// The domain constraint `value` breaks as input of `type_name`, given that the type's own input
/// function already accepted it. Catalog functions cannot evaluate CHECK expressions.
fn input_constraint_error(ex: &mut Executor, args: &[Datum]) -> Result<Option<PgError>> {
    let ty = pgarbor_types::names::parse_type_string(&ex.cx.se.env, text_arg(args, 1)?)?;
    let value = {
        let mut io = pgarbor_types::IoCtx::new(&ex.cx.se.env, &ex.cx.se.io);
        use pgarbor_types::context::SessionContext;
        io.now = Some(crate::exec_session::ExecSessionContext::new(&ex.cx.se, &*ex.cx.txn).transaction_timestamp());
        pgarbor_types::io::input(&io, ty, text_arg(args, 0)?)?
    };
    use crate::eval_cast::DomainCheckError;
    match crate::eval_cast::check_domain_input(ex, ty, &value) {
        Ok(()) => Ok(None),
        Err(DomainCheckError::Soft(e)) => Ok(Some(e)),
        Err(DomainCheckError::Hard(e)) => Err(e),
    }
}

/// A text argument of a strict function.
pub(crate) fn text_arg(args: &[Datum], i: usize) -> Result<&str> {
    args.get(i).and_then(Datum::as_str).ok_or_else(|| PgError::internal("missing text argument"))
}

/// Evaluate expressions left to right, collecting their values and static types.
fn eval_args(ex: &mut Executor, exprs: &[BoundExpr], row: &[Datum]) -> Result<(Vec<Datum>, Vec<TypeId>)> {
    let mut vals = Vec::with_capacity(exprs.len());
    let mut types = Vec::with_capacity(exprs.len());
    for e in exprs {
        vals.push(eval::eval(ex, e, row)?);
        types.push(e.ty);
    }
    Ok((vals, types))
}

/// Call a resolved scalar function with evaluated arguments (applies strictness, routes External
/// procs per the module docs).
pub fn call_function(
    ex: &mut Executor,
    handle: &FuncHandle,
    args: &[Datum],
    arg_types: &[TypeId],
    result_type: TypeId,
) -> Result<Datum> {
    invoke(ex, handle, false, args, arg_types, result_type)
}

/// [`call_function`] with an input collation.
pub fn call_collated(
    ex: &mut Executor,
    handle: &FuncHandle,
    args: &[Datum],
    arg_types: &[TypeId],
    result_type: TypeId,
    collation: Oid,
) -> Result<Datum> {
    invoke_collated(ex, handle, false, args, arg_types, result_type, collation)
}

/// Call support function `proc` of an operator class, a built-in function or one of a user. PostgreSQL asks for no EXECUTE
/// privilege on it: that was needed to make the class.
pub(crate) fn call_support_proc(
    ex: &mut Executor,
    proc: Oid,
    args: &[Datum],
    arg_types: &[TypeId],
    result_type: TypeId,
    collation: Oid,
) -> Result<Datum> {
    if proc < FIRST_USER_OID {
        let handle = resolve_support_handle(ex, proc)?;
        return call_collated(ex, &handle, args, arg_types, result_type, collation);
    }
    let f = ex.cx.se.env.snapshot().function(proc).cloned();
    let f = f.ok_or_else(|| PgError::internal(format!("cache lookup failed for function {proc}")))?;
    let shape = crate::plfunc::CallShape { result_type, collation, want_set: false, const_args: false };
    crate::plfunc::call_checked_function(&mut *ex.cx, f, args.to_vec(), arg_types.to_vec(), shape).map(|o| o.into_scalar())
}

/// An argument PG would have folded to a constant at plan time: a literal, possibly cast, or an
/// ARRAY of such literals.
fn is_constant_arg(arg: &BoundExpr) -> bool {
    match &arg.kind {
        ExprKind::Const(_) => true,
        ExprKind::Cast(c) => is_constant_arg(&c.arg),
        ExprKind::Array(a) => a.elements.iter().all(is_constant_arg),
        _ => false,
    }
}

/// Evaluate a `FuncCall` expression node over `row`.
pub fn eval_func_call(ex: &mut Executor, f: &FuncCallExpr, result_type: TypeId, row: &[Datum]) -> Result<Datum> {
    if f.func >= FIRST_USER_OID {
        let (args, arg_types) = eval_args(ex, &f.args, row)?;
        let const_args = f.args.iter().all(is_constant_arg);
        let shape = crate::plfunc::CallShape { result_type, collation: f.input_collation, want_set: false, const_args };
        return crate::plfunc::call_user_function_shaped(&mut *ex.cx, f.func, args, arg_types, shape).map(|o| o.into_scalar());
    }
    if f.func == crate::partition::SATISFIES_HASH_PARTITION {
        let (args, arg_types) = eval_args(ex, &f.args, row)?;
        return crate::partition::satisfies_hash_partition(ex, &args, &arg_types, f.variadic);
    }
    let handle = resolve_handle(ex, f.func, &f.name)?;
    let (mut args, mut arg_types) = eval_args(ex, &f.args, row)?;
    if f.identity_next
        && let [Datum::Oid(sequence)] = args.as_slice() {
            return session_fns::identity_nextval(ex, *sequence);
        }
    if f.packed_arg {
        match args.as_slice() {
            [Datum::Null, ..] => return Ok(Datum::Null),
            // The planner added how the row keeps its values, and the number of the column.
            [_, forms, attnum] => return crate::toast::column_fact(f.func, forms, attnum),
            [value, ..] if f.func != pgarbor_plan::PG_COLUMN_SIZE => {
                let ty = arg_types.first().map_or(0, |t| t.oid);
                let varlena = ex.se().env.type_info(ty).is_some_and(|i| i.len == -1);
                if !varlena || pgarbor_types::physical::stored_size(&ex.se().env, ty, value)? <= pgarbor_types::physical::NEVER_MOVED {
                    return Ok(Datum::Null);
                }
                return Err(PgError::unimplemented("TYP-60", format!("{} of a column read through a sub-query or in DML", f.name)));
            }
            _ => {}
        }
    }
    if f.func == 1269 && f.packed_arg {
        let varlena = arg_types.first().is_some_and(|t| ex.se().env.type_info(t.oid).is_some_and(|i| i.len == -1));
        if let (true, Some(value), Some(ty)) = (varlena, args.first().filter(|v| !v.is_null()), arg_types.first()) {
            let size = pgarbor_types::physical::stored_size(&ex.se().env, ty.oid, value)?;
            return Ok(Datum::Int4(i32::try_from(size).unwrap_or(i32::MAX)));
        }
    }
    if f.variadic && handle.proc.variadic == pgarbor_types::oids::ANY {
        // `f(VARIADIC arr)` on a `VARIADIC "any"` proc: PG hands the array over with funcvariadic set
        // and the proc unpacks it. The builtins here take the elements one by one, so unpack first.
        match args.pop().zip(arg_types.pop()) {
            Some((Datum::Null, _)) => {
                // PG `extract_variadic_args` returns -1 for a NULL array: these procs return NULL.
                // `format` instead sees no variadic values.
                let null_yields_null = matches!(
                    handle.proc.name,
                    "concat" | "concat_ws" | "json_build_object" | "json_build_array" | "jsonb_build_object" | "jsonb_build_array" | "num_nulls" | "num_nonnulls"
                );
                if null_yields_null {
                    return Ok(Datum::Null);
                }
            }
            Some((array @ Datum::Array(_), ty)) if matches!(handle.proc.name, "concat" | "concat_ws") => {
                // PG `concat_internal`: the elements are joined as `array_to_string` joins them, which
                // also shows in the message about a result that gets too long.
                let separator = match handle.proc.name {
                    "concat_ws" => args.pop().unwrap_or(Datum::Null),
                    _ => Datum::Text(String::new()),
                };
                let join = resolve_handle(ex, ARRAY_TO_STRING, "array_to_string")?;
                let types = [ty, TypeId::TEXT];
                return invoke_collated(ex, &join, true, &[array, separator], &types, result_type, f.input_collation);
            }
            Some((Datum::Array(arr), _)) => {
                let elem = TypeId::of(arr.elem);
                for item in arr.items.iter() {
                    args.push(item.clone());
                    arg_types.push(elem);
                }
            }
            Some((other, ty)) => {
                args.push(other);
                arg_types.push(ty);
            }
            None => {}
        }
    }
    let out = invoke_collated(ex, &handle, f.strict, &args, &arg_types, result_type, f.input_collation)?;
    if matches!(handle.proc.name, "json_populate_record" | "jsonb_populate_record") {
        let site = f as *const FuncCallExpr as usize;
        let cached = ex.rt.populate_layouts.get(&site).cloned();
        if let Some(layout) = cached {
            if let Datum::Record(r) = out {
                if r.stamp().is_some_and(|s| s.type_oid() == layout.type_oid() && s.version != layout.stamp().version) {
                    return Ok(Datum::Record(pgarbor_types::composite::Record::with_stamp(
                        r.into_fields(),
                        Some(layout.stamp()),
                    )));
                }
                return Ok(Datum::Record(r));
            }
        } else if let Some(layout) = crate::record_check::RowLayout::of_type(ex.cx, result_type.oid) {
            ex.rt.populate_layouts.insert(site, layout);
        }
    }
    Ok(out)
}

/// Evaluate an `Op` expression node over `row`.
pub fn eval_op(ex: &mut Executor, o: &OpExpr, result_type: TypeId, row: &[Datum]) -> Result<Datum> {
    if o.op.proc >= FIRST_USER_OID {
        let (args, arg_types) = eval_args(ex, &o.args, row)?;
        if o.op.strict && args.iter().any(|a| a.is_null()) {
            return Ok(Datum::Null);
        }
        return crate::plfunc::call_user_function(&mut *ex.cx, o.op.proc, args, arg_types, result_type, false, o.op.collation)
            .map(|o| o.into_scalar());
    }
    let handle = resolve_handle(ex, o.op.proc, &o.op.name)?;
    let (args, arg_types) = eval_args(ex, &o.args, row)?;
    invoke_collated(ex, &handle, o.op.strict, &args, &arg_types, result_type, o.op.collation)
}

/// Apply operator `op` to evaluated arguments (`arg_types` parallel to `args`); strict operators
/// return NULL for any NULL argument.
pub fn call_operator(ex: &mut Executor, op: &OpRef, args: &[Datum], arg_types: &[TypeId], result_type: TypeId) -> Result<Datum> {
    if op.proc >= FIRST_USER_OID {
        if op.strict && args.iter().any(|a| a.is_null()) {
            return Ok(Datum::Null);
        }
        return crate::plfunc::call_user_function(&mut *ex.cx, op.proc, args.to_vec(), arg_types.to_vec(), result_type, false, op.collation)
            .map(|o| o.into_scalar());
    }
    let handle = resolve_handle(ex, op.proc, &op.name)?;
    invoke_collated(ex, &handle, op.strict, args, arg_types, result_type, op.collation)
}

/// `left op ANY|ALL (right)` over already evaluated operands (module docs, ScalarArrayOp).
fn any_all_values(
    ex: &mut Executor,
    op: &OpRef,
    use_or: bool,
    left: &Datum,
    left_ty: TypeId,
    right: &Datum,
    right_ty: TypeId,
) -> Result<Datum> {
    let arr = match right {
        Datum::Null => return Ok(Datum::Null),
        Datum::Array(a) => a,
        _ => return Err(PgError::internal("ANY/ALL right operand is not an array")),
    };
    // An empty array decides the result before the operator (and the NULL left operand) matter.
    if arr.items.is_empty() {
        return Ok(Datum::Bool(!use_or));
    }
    if left.is_null() && op.strict {
        return Ok(Datum::Null);
    }
    let types = [left_ty, element_type(right_ty, arr.elem)];
    let mut saw_null = false;
    let mut ticks: u32 = 0;
    for item in arr.items.iter() {
        ex.tick(&mut ticks)?;
        let args = [left.clone(), item.clone()];
        match call_operator(ex, op, &args, &types, TypeId::BOOL)? {
            // ANY: first TRUE decides. ALL: first FALSE decides.
            Datum::Bool(b) => {
                if b == use_or {
                    return Ok(Datum::Bool(b));
                }
            }
            Datum::Null => saw_null = true,
            _ => return Err(PgError::internal("operator in ANY/ALL did not return a boolean")),
        }
    }
    Ok(if saw_null { Datum::Null } else { Datum::Bool(!use_or) })
}

/// Evaluate `x op ANY|ALL (array)` (module docs).
pub fn eval_scalar_array_op(ex: &mut Executor, s: &ScalarArrayOp, row: &[Datum]) -> Result<Datum> {
    let left = eval::eval(ex, &s.left, row)?;
    let right = eval::eval(ex, &s.right, row)?;
    any_all_values(ex, &s.op, s.use_or, &left, s.left.ty, &right, s.right.ty)
}

/// Row comparison core (module docs, RowCompare). `operand(ex, i)` yields the values of column pair
/// `i` on the left and right; it is called lazily, left to right, and stops as soon as a pair decides.
fn row_compare_with(
    ex: &mut Executor,
    r: &RowCompare,
    mut operand: impl FnMut(&mut Executor, usize) -> Result<(Datum, Datum)>,
) -> Result<Datum> {
    let n = r.left.len();
    if r.right.len() != n || r.ops.len() != n {
        return Err(PgError::internal("row comparison operands have different lengths"));
    }
    if n == 0 {
        // Vacuously equal rows.
        return Ok(Datum::Bool(matches!(r.kind, RowCompareKind::Le | RowCompareKind::Ge)));
    }
    for i in 0..n {
        let (lv, rv) = operand(&mut *ex, i)?;
        let types = [r.left[i].ty, r.right[i].ty];
        let op = &r.ops[i];
        if i + 1 == n {
            // The last pair decides with its own comparison operator (NULL allowed).
            return call_operator(ex, op, &[lv, rv], &types, TypeId::BOOL);
        }
        let eq = r
            .eq_ops
            .get(i)
            .ok_or_else(|| PgError::internal("row comparison is missing an equality operator"))?;
        match call_operator(ex, eq, &[lv.clone(), rv.clone()], &types, TypeId::BOOL)? {
            // Equal so far: continue with the next column pair.
            Datum::Bool(true) => {}
            // First unequal pair decides with the column's ordering operator.
            Datum::Bool(false) => {
                return call_operator(ex, op, &[lv, rv], &types, TypeId::BOOL);
            }
            // Undecided at this column: the whole comparison is NULL.
            Datum::Null => return Ok(Datum::Null),
            _ => return Err(PgError::internal("row comparison equality did not return a boolean")),
        }
    }
    // Unreachable: the last pair always returns above. Kept total for safety.
    Ok(Datum::Bool(matches!(r.kind, RowCompareKind::Le | RowCompareKind::Ge)))
}

/// Evaluate a row-wise comparison (module docs).
pub fn eval_row_compare(ex: &mut Executor, r: &RowCompare, row: &[Datum]) -> Result<Datum> {
    row_compare_with(ex, r, |ex, i| {
        let l = eval::eval(ex, &r.left[i], row)?;
        let rv = eval::eval(ex, &r.right[i], row)?;
        Ok((l, rv))
    })
}

/// Convenience for operators over bound expression operands (hash/merge join keys etc.).
pub fn eval_operator_exprs(ex: &mut Executor, op: &OpRef, left: &BoundExpr, right: &BoundExpr, row: &[Datum]) -> Result<Datum> {
    let l = eval::eval(ex, left, row)?;
    let r = eval::eval(ex, right, row)?;
    let handle = resolve_handle(ex, op.proc, &op.name)?;
    // The declared result type of the implementing proc (exact for non-polymorphic operators).
    invoke(ex, &handle, op.strict, &[l, r], &[left.ty, right.ty], TypeId::of(handle.proc.ret))
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;
    use crate::context::{NoGuc, NoServices, SessionEnv};
    use crate::memtxn::MemTxn;
    use crate::runtime::Runtime;
    use pgarbor_sql::ir::ExprKind;
    use pgarbor_types::array::Array;
    use pgarbor_types::catalog_data::Volatility;
    use pgarbor_types::context::IoConfig;
    use pgarbor_types::oids;

    // Catalog OIDs (contracts/reference/pg18/pg_proc.csv, pg_operator.csv).
    const INT4PL_OPER: u32 = 551;
    const INT4PL_PROC: u32 = 177;
    const INT4EQ_OPER: u32 = 96;
    const INT4EQ_PROC: u32 = 65;
    const INT4NE_OPER: u32 = 518;
    const INT4NE_PROC: u32 = 144;
    const INT4LT_PROC: u32 = 66;
    const INT4GT_PROC: u32 = 147;
    const INT4LE_PROC: u32 = 149;
    const INT4GE_PROC: u32 = 150;

    fn op(oper: u32, proc: u32, name: &str, strict: bool) -> OpRef {
        OpRef { op: oper, proc, name: name.to_string(), volatility: Volatility::Immutable, strict, collation: 0 }
    }

    fn dummy_expr() -> BoundExpr {
        BoundExpr { kind: ExprKind::Const(Datum::Null), ty: TypeId::INT4, collation: 0 }
    }

    fn int_array(vals: Vec<Datum>) -> Datum {
        Datum::Array(Box::new(Array::from_vec(oids::INT4, vals)))
    }

    /// Run `f` with an executor over an in-memory transaction and the bootstrapped catalog.
    fn with_exec<T>(f: impl FnOnce(&mut Executor) -> Result<T>) -> Result<T> {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let mut txn = MemTxn::new();
        let guc = NoGuc;
        let services = NoServices;
        let rng = Cell::new(1u128);
        let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
        let mut cx = ExecContext::new(&mut txn, se);
        let mut rt = Runtime::default();
        let mut ex = Executor::new(&mut rt, &mut cx);
        f(&mut ex)
    }

    fn row_cmp(kind: RowCompareKind, n: usize) -> RowCompare {
        let (lt_proc, name) = match kind {
            RowCompareKind::Lt => (INT4LT_PROC, "<"),
            RowCompareKind::Le => (INT4LE_PROC, "<="),
            RowCompareKind::Gt => (INT4GT_PROC, ">"),
            RowCompareKind::Ge => (INT4GE_PROC, ">="),
        };
        RowCompare {
            kind,
            left: (0..n).map(|_| dummy_expr()).collect(),
            right: (0..n).map(|_| dummy_expr()).collect(),
            ops: (0..n).map(|_| op(0, lt_proc, name, true)).collect(),
            eq_ops: (0..n).map(|_| op(0, INT4EQ_PROC, "=", true)).collect(),
        }
    }

    fn run_row_cmp(kind: RowCompareKind, l: Vec<Datum>, r: Vec<Datum>) -> Datum {
        let rc = row_cmp(kind, l.len());
        with_exec(|ex| row_compare_with(ex, &rc, |_, i| Ok((l[i].clone(), r[i].clone())))).expect("row compare")
    }

    #[test]
    fn int4pl_through_operator_call() {
        let plus = op(INT4PL_OPER, INT4PL_PROC, "+", true);
        let v = with_exec(|ex| {
            call_operator(ex, &plus, &[Datum::Int4(1), Datum::Int4(2)], &[TypeId::INT4, TypeId::INT4], TypeId::INT4)
        })
        .expect("int4pl");
        assert_eq!(v, Datum::Int4(3));
    }

    #[test]
    fn strict_operator_returns_null_for_null_argument() {
        let plus = op(INT4PL_OPER, INT4PL_PROC, "+", true);
        let v = with_exec(|ex| {
            call_operator(ex, &plus, &[Datum::Null, Datum::Int4(2)], &[TypeId::INT4, TypeId::INT4], TypeId::INT4)
        })
        .expect("null + 2");
        assert_eq!(v, Datum::Null);
    }

    #[test]
    fn user_function_oid_is_unsupported() {
        let err = with_exec(|ex| resolve_handle(ex, 16384, "myfunc")).err().expect("user function must fail");
        assert!(err.sqlstate == SqlState::FEATURE_NOT_SUPPORTED);
    }

    #[test]
    fn any_is_three_valued() {
        let eq = op(INT4EQ_OPER, INT4EQ_PROC, "=", true);
        let arr = int_array(vec![Datum::Int4(1), Datum::Null, Datum::Int4(2)]);
        let ty = TypeId::INT4;
        let two = with_exec(|ex| any_all_values(ex, &eq, true, &Datum::Int4(2), ty, &arr, TypeId::of(pgarbor_types::oids::INT4_ARRAY))).expect("2 = any");
        assert_eq!(two, Datum::Bool(true));
        let three = with_exec(|ex| any_all_values(ex, &eq, true, &Datum::Int4(3), ty, &arr, TypeId::of(pgarbor_types::oids::INT4_ARRAY))).expect("3 = any");
        assert_eq!(three, Datum::Null);
        let empty = Datum::Array(Box::new(Array::empty(oids::INT4)));
        let none = with_exec(|ex| any_all_values(ex, &eq, true, &Datum::Int4(3), ty, &empty, TypeId::of(pgarbor_types::oids::INT4_ARRAY))).expect("3 = any('{}')");
        assert_eq!(none, Datum::Bool(false));
    }

    #[test]
    fn all_with_not_equal() {
        let ne = op(INT4NE_OPER, INT4NE_PROC, "<>", true);
        let arr = int_array(vec![Datum::Int4(1), Datum::Int4(2)]);
        let v = with_exec(|ex| any_all_values(ex, &ne, false, &Datum::Int4(3), TypeId::INT4, &arr, TypeId::of(pgarbor_types::oids::INT4_ARRAY))).expect("3 <> all");
        assert_eq!(v, Datum::Bool(true));
    }

    #[test]
    fn row_compare_lexicographic_with_nulls() {
        assert_eq!(run_row_cmp(RowCompareKind::Lt, vec![Datum::Int4(1), Datum::Int4(2)], vec![Datum::Int4(1), Datum::Int4(3)]), Datum::Bool(true));
        assert_eq!(run_row_cmp(RowCompareKind::Lt, vec![Datum::Int4(1), Datum::Null], vec![Datum::Int4(2), Datum::Int4(3)]), Datum::Bool(true));
        assert_eq!(run_row_cmp(RowCompareKind::Lt, vec![Datum::Int4(1), Datum::Null], vec![Datum::Int4(1), Datum::Int4(3)]), Datum::Null);
        assert_eq!(run_row_cmp(RowCompareKind::Le, vec![Datum::Int4(1), Datum::Int4(2)], vec![Datum::Int4(1), Datum::Int4(2)]), Datum::Bool(true));
        assert_eq!(run_row_cmp(RowCompareKind::Gt, vec![Datum::Int4(1), Datum::Int4(2)], vec![Datum::Int4(1), Datum::Int4(2)]), Datum::Bool(false));
    }

    #[test]
    fn row_compare_decisive_first_column_uses_kind_operator() {
        // (5,0) > (1,0): the first column decides with the `>` operator of its type.
        let rc = row_cmp(RowCompareKind::Gt, 2);
        let v = with_exec(|ex| {
            row_compare_with(ex, &rc, |_, i| {
                Ok(if i == 0 { (Datum::Int4(5), Datum::Int4(1)) } else { (Datum::Int4(0), Datum::Int4(0)) })
            })
        })
        .expect("(5,0) > (1,0)");
        assert_eq!(v, Datum::Bool(true));
    }

    #[test]
    fn op_expr_evaluates_constants() {
        let plus = op(INT4PL_OPER, INT4PL_PROC, "+", true);
        let c = |d: Datum| BoundExpr { kind: ExprKind::Const(d), ty: TypeId::INT4, collation: 0 };
        let o = OpExpr { op: plus, args: vec![c(Datum::Int4(1)), c(Datum::Int4(2))] };
        let v = with_exec(|ex| eval_op(ex, &o, TypeId::INT4, &[])).expect("1 + 2");
        assert_eq!(v, Datum::Int4(3));
        let n = OpExpr { op: op(INT4PL_OPER, INT4PL_PROC, "+", true), args: vec![c(Datum::Null), c(Datum::Int4(2))] };
        assert_eq!(with_exec(|ex| eval_op(ex, &n, TypeId::INT4, &[])).expect("NULL + 2"), Datum::Null);
    }

    #[test]
    fn row_compare_expression_with_nulls() {
        let c = |d: Datum| BoundExpr { kind: ExprKind::Const(d), ty: TypeId::INT4, collation: 0 };
        let mut rc = row_cmp(RowCompareKind::Lt, 2);
        rc.left = vec![c(Datum::Int4(1)), c(Datum::Null)];
        rc.right = vec![c(Datum::Int4(2)), c(Datum::Int4(3))];
        assert_eq!(with_exec(|ex| eval_row_compare(ex, &rc, &[])).expect("(1,NULL) < (2,3)"), Datum::Bool(true));
    }
}
