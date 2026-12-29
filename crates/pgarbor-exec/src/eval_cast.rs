//! Expression evaluator, part 3: casts, domains, constructors, field and element access
//! (lease EXE-07, north-star).
//!
//! * `Cast(c)`: evaluate `c.arg`; NULL -> NULL; `pgarbor_types::cast::apply_cast(&c.plan, value,
//!   &FuncCtx)` with `arg_types = [c.arg.ty]`, `result_type = e.ty`. Errors are the cast's own
//!   (22P02 `invalid input syntax for type integer: "abc"`, 22003 `integer out of range`, 22001 `value
//!   too long for type character varying(3)`, ...).
//! * `CoerceToDomain{arg, domain}` - PG `ExecEvalConstraintNotNull/Check`: evaluate `arg`; then apply the
//!   constraints of the domain and, base-first, of the domains it is built on (`env.snapshot().
//!   type_obj(domain)` for the NOT NULL flag and base type, `snapshot.domain_constraints(domain)` for the
//!   CHECKs). The bound form of a domain is cached in `ex.rt.domains` (`runtime::DomainRt`): each stored
//!   CHECK text (`Constraint::check.sql`, which refers to the value as `VALUE`) is bound ONCE per
//!   execution by pushing a synthetic scope with `pgarbor_sql::binder::stored::table_expr_scope(b,
//!   "domain", &[("value".into(), base_type)])` (so `VALUE` resolves to `Column{rt_index: 1, attnum: 1}`),
//!   parsing with `pgarbor_sql::parse_expr_text` and binding with the binder's expression entry point
//!   (read `crates/pgarbor-sql/src/binder/expr.rs`), then rewriting the column to `InputRef(0)`
//!   (`tabledesc::columns_to_input_refs`). Evaluate each check over the row `[value]`.
//!   NOT NULL violated -> 23502 `domain {d} does not allow null values` (DATATYPE field = domain name);
//!   a check evaluating to FALSE -> 23514 `value for domain {d} violates check constraint "{c}"`
//!   (oracle: `value for domain zz_d violates check constraint "zz_d_check"`; DATATYPE = domain, CONSTRAINT =
//!   constraint name); NULL passes. NULL input passes unless the domain is NOT NULL. Return the value.
//! * `Array(a)`: evaluate elements in order. `multidims == false`: 1-D array
//!   `Array{elem: a.elem_type, dims: [(n, 1)], items}` (n = 0 -> empty array: no dims); NULL elements
//!   allowed. `multidims == true`: every element is itself an array value of identical dims; the
//!   result has one more leading dimension; a mismatch is 2202E `multidimensional arrays must have
//!   array expressions with matching dimensions`; NULL sub-array elements are an error as in PG.
//! * `Row(r)`: `Datum::Record(values)` in order.
//! * `FieldSelect{arg, field}`: evaluate `arg` (a `Datum::Record`); NULL record -> NULL; value
//!   `fields[field - 1]`; out of range -> XX000. Composite columns of user composite types are
//!   `Record` too (same layout).
//! * `Subscript{array, subscripts, is_slice}` - PG `array_get_element/array_get_slice`: evaluate the
//!   array and every index (int4, NULL index -> NULL result); element access with indexes outside the
//!   dims or on a NULL/empty array -> NULL (never an error); each subscript position uses the
//!   dimension's lower bound; slices clamp to the bounds and return an array of the same type
//!   (`{}` when entirely out of range); if any position is a slice all are treated as slices.
//!   Build `Vec<Option<subscript::Subscript>>` (`None` = NULL subscript, `Index(i)` for `[i]`,
//!   `Slice(lo, hi)` for `[lo:hi]` with `None` = omitted bound) and call
//!   `pgarbor_types::array::subscript::fetch(&array, &subs)` instead of re-implementing. A NULL
//!   array operand gives NULL. `ARRAY[..]` construction uses `subscript::construct(elem_oid, items,
//!   elements_are_arrays)`.
//!
//! ## Implementation notes
//! * Child expressions are evaluated with `crate::eval::eval` (EXE-05). `FuncCtx` values are built with
//!   `crate::eval_call::with_func_ctx` (EXE-06), the shared constructor.
//! * Domain constraints are evaluated for NULL input too, as PG does (`VALUE IS NOT NULL` checks reject
//!   NULL); a NULL check result passes.
//! * Subscript positions in slice mode: `lower`/`upper` are optional bounds; a scalar position written
//!   inside a slice expression arrives as a bounded pair (the binder turns `[2]` into `[1:2]`).
//!   Outside slice mode `lower` is the index.
//!   Source: PG `executor/execExprInterp.c` (`EEOP_SBSREF_SUBSCRIPTS` jumps to the end on the first NULL
//!   subscript; the container is evaluated before the subscripts).

use std::rc::Rc;

use pgarbor_catalog::model::{StoredExpr, TypeDef};
use pgarbor_common::{Oid, PgError, Result, SqlState, FIRST_NORMAL_OID};
use pgarbor_sql::binder::context::{Binder, BindContext, BindSession, ExprCtx};
use pgarbor_sql::binder::expr::bind_expr;
use pgarbor_sql::binder::stored::table_expr_scope;
use pgarbor_sql::ir::{
    ArrayExpr, BoundExpr, CastExpr, CoerceToDomain, ExprKind, FieldAssignExpr, FieldSelect, RowExpr, SubscriptAssignExpr,
    SubscriptExpr, SubscriptItem,
};
use pgarbor_sql::{parse_expr_text, SourceMap};
use pgarbor_types::json::build::jsonb_set_element;
use pgarbor_types::json::Jsonb;
use pgarbor_types::array::subscript::{self, Subscript};
use pgarbor_types::array::Array;
use pgarbor_types::cast::{apply_cast, plan_cast, record_field_casts, CastContext, CastPlan, CastStep};
use pgarbor_types::datum::type_mismatch;
use pgarbor_types::range::Range;
use pgarbor_types::{oids, record_version, registry, Datum, TypeEnv, TypeId};

use crate::context::{EngineServices, ExecContext, SessionEnv};
use crate::eval::eval;
use crate::eval_call::with_func_ctx;
use crate::runtime::{DomainCheckRt, DomainRt, Executor};
use crate::tabledesc::columns_to_input_refs;

/// Guard against corrupt catalogs whose domains are nested without end.
const MAX_DOMAIN_DEPTH: usize = 64;

/// `Cast(c)`: NULL input -> NULL, otherwise the planned cast applied with the cast's own errors.
pub fn eval_cast(ex: &mut Executor, c: &CastExpr, result_type: TypeId, row: &[Datum]) -> Result<Datum> {
    let value = eval(ex, &c.arg, row)?;
    cast_evaluated(ex, c, result_type, value)
}

fn cast_evaluated(ex: &mut Executor, c: &CastExpr, result_type: TypeId, value: Datum) -> Result<Datum> {
    if value.is_null() && c.plan.user_functions().is_empty() {
        return Ok(Datum::Null);
    }
    let out = run_cast(ex.cx, &c.plan, value, c.arg.ty, result_type)?;
    // An I/O conversion builds its result as the target's input function does, which checks every
    // domain inside the value. The outer domain's check is already in the cast plan.
    if c.plan.steps.iter().any(|s| matches!(s, CastStep::ViaIo { .. }))
        && registry::contains_domain(&ex.se().env, result_type.oid)
    {
        let base = registry::base_type(&ex.se().env, result_type.oid);
        check_container_parts(ex, base, &out)?;
    }
    check_cast_domains(ex, &c.plan.steps, &out)?;
    Ok(out)
}

/// PG `ExecInitFunc` checks EXECUTE on every function an expression calls, the element function of an array
/// coercion included (the planner leaves such a cast unfolded when the function's privileges were changed).
fn require_element_functions(cx: &ExecContext, plan: &CastPlan) -> Result<()> {
    if !plan.steps.iter().any(|s| matches!(s, CastStep::ArrayCoerce { .. })) {
        return Ok(());
    }
    let mut procs = Vec::new();
    plan.for_each_step(&mut |_, step| {
        if let CastStep::Func { proc, .. } = step {
            procs.push(*proc);
        }
    });
    for proc in procs {
        if proc < FIRST_NORMAL_OID {
            crate::perm::require_builtin_privilege(&cx.se, proc)?;
        } else if let Some(f) = cx.se.env.snapshot().function(proc) {
            crate::perm::require_function_privilege(&cx.se, f)?;
        }
    }
    Ok(())
}

/// Apply a planned cast, calling the user functions behind CREATE CAST. `arg_type` and `result_type`
/// are the static types of the operand and the result.
fn run_cast(cx: &mut ExecContext, plan: &CastPlan, value: Datum, arg_type: TypeId, result_type: TypeId) -> Result<Datum> {
    require_element_functions(cx, plan)?;
    // Field casts of a row are only known once its types are looked up.
    let mut builtin_only = true;
    plan.for_each_step(&mut |_, step| match step {
        CastStep::Func { proc, .. } if *proc >= FIRST_NORMAL_OID => builtin_only = false,
        CastStep::RecordCoerce { .. } => builtin_only = false,
        _ => {}
    });
    if builtin_only {
        return with_func_ctx(cx, &[arg_type], result_type, |fc| apply_cast(plan, value, fc));
    }
    let mut value = value;
    for step in &plan.steps {
        value = match step {
            CastStep::Func { proc, .. } if *proc >= FIRST_NORMAL_OID => call_cast_function(cx, plan, *proc, value)?,
            _ if value.is_null() => Datum::Null,
            CastStep::ArrayCoerce { elem_plan } => match value {
                Datum::Array(arr) => {
                    let Array { dims, items, .. } = *arr;
                    let mut out = Vec::with_capacity(items.len());
                    for item in items {
                        out.push(run_cast(cx, elem_plan, item, elem_plan.from, elem_plan.to)?);
                    }
                    Datum::array(Array { elem: elem_plan.to.oid, dims, items: out })
                }
                other => return Err(type_mismatch("Array", &other)),
            },
            CastStep::RecordCoerce { to } => {
                let (stamp_oid, out_shape) = if to.oid == oids::RECORD {
                    if to.typmod >= 0 {
                        (oids::RECORD, Some(to.typmod))
                    } else {
                        match &value {
                            Datum::Record(values) => {
                                let own = record_version::own_type(plan.from.oid, values);
                                let shape = (own == oids::RECORD)
                                    .then(|| {
                                        values.shape().or_else(|| {
                                            (plan.from.oid == oids::RECORD && plan.from.typmod >= 0)
                                                .then_some(plan.from.typmod)
                                        })
                                    })
                                    .flatten();
                                (own, shape)
                            }
                            _ => (to.oid, None),
                        }
                    }
                } else {
                    (to.oid, None)
                };
                let fields = with_func_ctx(cx, &[arg_type], result_type, |fc| record_field_casts(plan, *to, value, fc))?;
                let mut out = Vec::with_capacity(fields.len());
                for field in fields {
                    out.push(match field {
                        Some((p, v)) => run_cast(cx, &p, v, p.from, p.to)?,
                        None => Datum::Null,
                    });
                }
                if let Some(typmod) = out_shape {
                    Datum::Record(pgarbor_types::composite::Record::from(out).with_shape(typmod))
                } else {
                    crate::record_check::new_row(cx, stamp_oid, out)
                }
            }
            step => {
                let one = CastPlan { from: plan.from, to: plan.to, context: plan.context, steps: vec![step.clone()] };
                with_func_ctx(cx, &[arg_type], result_type, |fc| apply_cast(&one, value, fc))?
            }
        };
    }
    Ok(value)
}

/// Call cast function `proc` with the value and, when it takes them, the target's type modifier and
/// whether the cast is explicit (PG `build_coercion_expression`). Only a strict function skips NULL.
fn call_cast_function(cx: &mut ExecContext, plan: &CastPlan, proc: Oid, value: Datum) -> Result<Datum> {
    let types: Vec<TypeId> = crate::plfunc::lookup(cx, proc)?.in_arg_types().into_iter().map(TypeId::of).collect();
    let mut args = vec![value, Datum::Int4(plan.to.typmod), Datum::Bool(plan.context == CastContext::Explicit)];
    args.truncate(types.len());
    let result = TypeId::of(pgarbor_types::registry::base_type(&cx.se.env, plan.to.oid));
    Ok(crate::plfunc::call_user_function(cx, proc, args, types, result, false, 0)?.into_scalar())
}

/// Plan and apply the cast of one value in `context` (an operation the binder made no Cast node for).
pub fn cast_value(cx: &mut ExecContext, value: Datum, from: TypeId, to: TypeId, context: CastContext) -> Result<Datum> {
    let plan = plan_cast(&cx.se.env, from, to, context)?;
    run_cast(cx, &plan, value, from, to)
}

/// Run the domain checks recorded in a cast plan on the cast's result: `DomainCheck` steps check the
/// value itself, `ArrayCoerce` steps check every element (`posint[]` element checks). The type crate
/// leaves these steps as identity, so the constraints are enforced here.
fn check_cast_domains(ex: &mut Executor, steps: &[CastStep], value: &Datum) -> Result<()> {
    for step in steps {
        match step {
            CastStep::DomainCheck { domain } => check_domain_value(ex, *domain, value)?,
            CastStep::ArrayCoerce { elem_plan } if needs_domain_check(&elem_plan.steps) => {
                if let Datum::Array(arr) = value {
                    for item in &arr.items {
                        check_cast_domains(ex, &elem_plan.steps, item)?;
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// True when a cast plan (or an element plan) contains a `DomainCheck` step at any depth.
fn needs_domain_check(steps: &[CastStep]) -> bool {
    steps.iter().any(|step| match step {
        CastStep::DomainCheck { .. } => true,
        CastStep::ArrayCoerce { elem_plan } => needs_domain_check(&elem_plan.steps),
        _ => false,
    })
}

/// `CoerceToDomain`: NOT NULL and CHECK enforcement of `c.domain` (module docs). The bound constraints
/// are cached per execution in `ex.rt.domains`.
pub fn eval_coerce_to_domain(ex: &mut Executor, c: &CoerceToDomain, result_type: TypeId, row: &[Datum]) -> Result<Datum> {
    let _ = result_type;
    let value = eval(ex, &c.arg, row)?;
    // A literal of a container type reports the error at the literal, as PG's input function does.
    check_value_domains(ex, c.domain, &value).map_err(PgError::from).map_err(|e| match c.pos {
        Some(p) => e.with_position(p),
        None => e,
    })?;
    Ok(value)
}

/// Input conversion may report a failed domain constraint softly; an error
/// raised by an expression evaluating the constraint remains a hard error.
pub(crate) enum DomainCheckError {
    Soft(PgError),
    Hard(PgError),
}

impl From<PgError> for DomainCheckError {
    fn from(error: PgError) -> Self { Self::Hard(error) }
}

impl From<DomainCheckError> for PgError {
    fn from(error: DomainCheckError) -> Self {
        match error {
            DomainCheckError::Soft(e) | DomainCheckError::Hard(e) => e,
        }
    }
}

type DomainCheckResult = std::result::Result<(), DomainCheckError>;

/// The domain constraints an input function applies to its result (PG `domain_in`): `value` was read as
/// type `ty`, which may be a domain or hold domains in array elements or composite fields.
pub(crate) fn check_domain_input(ex: &mut Executor, ty: TypeId, value: &Datum) -> DomainCheckResult {
    check_value_domains(ex, ty.oid, value)
}

/// Whether a value of type `ty` is, or can hold, a value of a domain.
pub fn holds_domain(env: &dyn TypeEnv, ty: Oid) -> bool {
    let Some(info) = env.type_info(ty) else { return false };
    if info.is_domain() {
        return true;
    }
    if info.is_array() {
        return holds_domain(env, info.elem);
    }
    if info.is_composite() {
        return env
            .composite_fields(ty)
            .is_some_and(|cols| cols.iter().any(|col| !col.dropped && holds_domain(env, col.type_id.oid)));
    }
    pgarbor_types::range::range_subtype_of(env, ty).is_some_and(|sub| holds_domain(env, sub))
}

/// The domain constraints on a parameter value read as type `ty` (PG `exec_bind_message`, which applies
/// them in the type's input or receive function, NULL included).
pub fn check_param_domains(cx: &mut ExecContext, ty: TypeId, value: &Datum) -> Result<()> {
    let mut rt = crate::runtime::Runtime::default();
    let mut ex = Executor::new(&mut rt, cx);
    Ok(check_domain_input(&mut ex, ty, value)?)
}

/// Checks every domain value held by `value`, of type `ty`: `ty` itself when it is a domain (its
/// constraints, then the base type's parts), and the elements and fields of arrays and composites at
/// any depth. PG checks these while building the value, so NULL elements and fields are checked too.
fn check_value_domains(ex: &mut Executor, ty: Oid, value: &Datum) -> DomainCheckResult {
    let Some(info) = ex.se().env.type_info(ty) else { return Ok(()) };
    if info.is_domain() {
        check_domain_value(ex, ty, value)?;
        let base = pgarbor_types::registry::base_type(&ex.se().env, ty);
        return check_container_parts(ex, base, value);
    }
    check_container_parts(ex, ty, value)
}

/// The element or field checks of a non-domain `ty` (arrays and composites); scalars have none.
fn check_container_parts(ex: &mut Executor, ty: Oid, value: &Datum) -> DomainCheckResult {
    if value.is_null() {
        return Ok(());
    }
    let Some(info) = ex.se().env.type_info(ty) else { return Ok(()) };
    match value {
        Datum::Array(arr) if info.is_array() => {
            for item in &arr.items {
                check_value_domains(ex, info.elem, item)?;
            }
        }
        Datum::Record(fields) if info.is_composite() => {
            if let Some(cols) = ex.se().env.composite_fields(ty) {
                for (col, field) in cols.iter().zip(fields) {
                    if !col.dropped {
                        check_value_domains(ex, col.type_id.oid, field)?;
                    }
                }
            }
        }
        Datum::Range(range) if info.is_range() => check_range_bounds(ex, ty, range)?,
        Datum::Multirange(multi) if info.is_multirange() => {
            for range in &multi.ranges {
                check_range_bounds(ex, range.type_oid, range)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// The bounds of a range are values of its subtype, which may be or hold a domain.
fn check_range_bounds(ex: &mut Executor, ty: Oid, range: &Range) -> DomainCheckResult {
    if let Some(subtype) = pgarbor_types::range::range_subtype_of(&ex.se().env, ty) {
        for bound in range.values() {
            check_value_domains(ex, subtype, bound)?;
        }
    }
    Ok(())
}

/// PG `ExecEvalConstraintNotNull` / `ExecEvalConstraintCheck` for `domain` over `value`: NOT NULL
/// violations and CHECK results of FALSE are errors; a NULL check result passes.
fn check_domain_value(ex: &mut Executor, domain: Oid, value: &Datum) -> DomainCheckResult {
    let rt = domain_rt(ex, domain)?;
    if rt.not_null && value.is_null() {
        let name = domain_name(ex, domain)?;
        let shown = domain_shown(ex, domain)?;
        let msg = format!("domain {shown} does not allow null values");
        let mut err = PgError::new(SqlState::NOT_NULL_VIOLATION, msg).with_datatype(name);
        err.schema = domain_schema(ex, domain);
        return Err(DomainCheckError::Soft(err));
    }
    for check in &rt.checks {
        let result = eval(ex, &check.expr, std::slice::from_ref(value))?;
        if matches!(result, Datum::Bool(false)) {
            let name = domain_name(ex, domain)?;
            let shown = domain_shown(ex, domain)?;
            let msg = format!("value for domain {shown} violates check constraint \"{}\"", check.name);
            let mut err = PgError::new(SqlState::CHECK_VIOLATION, msg)
                .with_datatype(name)
                .with_constraint(check.name.clone());
            err.schema = domain_schema(ex, domain);
            return Err(DomainCheckError::Soft(err));
        }
    }
    Ok(())
}

/// `ARRAY[...]`: evaluate the elements in order and build the array with `subscript::construct`
/// (which applies the multidimensional rules).
pub fn eval_array(ex: &mut Executor, a: &ArrayExpr, row: &[Datum]) -> Result<Datum> {
    let mut items = Vec::with_capacity(a.elements.len());
    for e in &a.elements {
        items.push(eval(ex, e, row)?);
    }
    let arr = subscript::construct(a.elem_type, items, a.multidims)?;
    Ok(Datum::Array(Box::new(arr)))
}

/// `ROW(...)`: a row of type `ty` with the evaluated arguments in order.
pub fn eval_row(ex: &mut Executor, r: &RowExpr, ty: TypeId, row: &[Datum]) -> Result<Datum> {
    let mut fields = Vec::with_capacity(r.args.len());
    for e in &r.args {
        fields.push(eval(ex, e, row)?);
    }
    Ok(Datum::Record(record_version::planned(&ex.cx.se.env, ty, r.version, fields)))
}

/// `(composite).field`: NULL record -> NULL; otherwise the 1-based field of the record.
pub fn eval_field_select(ex: &mut Executor, f: &FieldSelect, result_type: TypeId, row: &[Datum]) -> Result<Datum> {
    let value = eval(ex, &f.arg, row)?;
    match value {
        Datum::Null => Ok(Datum::Null),
        Datum::Record(fields) => {
            let idx = i64::from(f.field) - 1;
            let index = usize::try_from(idx).map_err(|_| PgError::internal("invalid composite field number"))?;
            crate::record_check::check_field_type(ex.cx, f.arg.ty.oid, index, result_type)?;
            if f.arg.ty.oid == pgarbor_types::oids::RECORD && matches!(f.arg.kind, ExprKind::FuncCall(_)) {
                crate::record_check::check_returned_field(ex.cx, &fields, index, result_type)?;
            }
            let io = ex.cx.se.io_ctx();
            let read = record_version::check_fields(io.env, io.config.composite_mismatch, f.arg.ty.oid, &fields)?;
            let mut fields = read.unwrap_or_else(|| fields.into_fields());
            if index < fields.len() {
                return Ok(fields.swap_remove(index));
            }
            // Metadata-only ADD ATTRIBUTE can leave stored tuples physically shorter than the
            // current descriptor. PostgreSQL reads such trailing attributes as NULL.
            if ex.se().env.composite_fields(f.arg.ty.oid).is_some_and(|desc| index < desc.len()) {
                return Ok(Datum::Null);
            }
            Err(PgError::internal(format!("record has no field {}", f.field)))
        }
        other => Err(type_mismatch("record", &other)),
    }
}

/// `arr[...]` / `arr[lo:hi]` (module docs). NULL subscripts and NULL arrays give NULL; out-of-range
/// elements give NULL. The subscripts are evaluated after the array, as PG does.
pub fn eval_subscript(ex: &mut Executor, s: &SubscriptExpr, result_type: TypeId, row: &[Datum]) -> Result<Datum> {
    let _ = result_type;
    let array = eval(ex, &s.array, row)?;
    // PG's subscript fetch is strict in the container: the subscripts of a NULL one are not evaluated.
    if array.is_null() {
        return Ok(Datum::Null);
    }
    if let Datum::Jsonb(j) = &array {
        let mut keys = Vec::with_capacity(s.subscripts.len());
        for item in &s.subscripts {
            let key = item.lower.as_ref().ok_or_else(|| PgError::internal("jsonb subscript without a key"))?;
            keys.push(eval(ex, key, row)?);
        }
        let encoding = ex.cx.se.io_ctx().env.database_text().encoding;
        return pgarbor_types::json::ops::jsonb_subscript(encoding, j, &keys);
    }
    // Every subscript is evaluated, even after one that is NULL.
    let mut subs: Vec<Option<Subscript>> = Vec::with_capacity(s.subscripts.len());
    let mut any_null = false;
    for item in &s.subscripts {
        match subscript_position(ex, item, s.is_slice, row)? {
            Some(sub) => subs.push(Some(sub)),
            None => any_null = true,
        }
    }
    if any_null {
        return Ok(Datum::Null);
    }
    let arr = match array {
        Datum::Array(a) => a,
        // Fixed-length geometric arrays take exactly one zero-based subscript.
        Datum::Geo(geo) => {
            return Ok(match subs.as_slice() {
                [Some(Subscript::Index(i))] => geo.component(*i),
                _ => Datum::Null,
            });
        }
        // `name` is a zero-based array of NAMEDATALEN "char"s, zero-padded past the text.
        Datum::Text(name) => {
            return Ok(match subs.as_slice() {
                [Some(Subscript::Index(i @ 0..=63))] => {
                    Datum::Char(usize::try_from(*i).ok().and_then(|i| name.as_bytes().get(i).copied()).unwrap_or(0))
                }
                _ => Datum::Null,
            });
        }
        other => return Err(type_mismatch("array", &other)),
    };
    subscript::fetch(&arr, &subs)
}

/// `container[subs] = value` (PG `array_subscript_assign`). An array container (or NULL, which is an
/// empty array) takes the element or slice through `subscript::assign`. A fixed-length geometric
/// container is updated component-wise; a NULL value or container leaves it unchanged. A NULL
/// subscript is an error.
pub fn eval_subscript_assign(ex: &mut Executor, s: &SubscriptAssignExpr, row: &[Datum]) -> Result<Datum> {
    let container = eval(ex, &s.container, row)?;
    assign_subscript(ex, s, row, container)
}

fn assign_subscript(ex: &mut Executor, s: &SubscriptAssignExpr, row: &[Datum], container: Datum) -> Result<Datum> {
    if registry::base_type(&ex.se().env, s.container.ty.oid) == oids::JSONB {
        return assign_jsonb(ex, s, container, row);
    }
    let mut subs: Vec<Option<Subscript>> = Vec::with_capacity(s.subscripts.len());
    for item in &s.subscripts {
        subs.push(Some(eval_assign_subscript(ex, item, s.is_slice, row)?));
    }
    let value = if s.nested {
        let old = match &container {
            Datum::Array(a) => subscript::fetch(a, &subs)?,
            Datum::Null => Datum::Null,
            other => return Err(type_mismatch("array", other)),
        };
        assign_nested(ex, &s.value, row, old)?
    } else {
        eval(ex, &s.value, row)?
    };
    let env: &dyn TypeEnv = &ex.se().env;
    let base = registry::base_type(env, s.container.ty.oid);
    if matches!(base, oids::POINT | oids::LINE | oids::LSEG | oids::BOX) {
        return assign_geometric(container, value, &subs);
    }
    let Some(elem) = registry::element_type_of(env, base) else {
        return Err(PgError::internal("subscript assignment into a type without element type"));
    };
    let arr = match container {
        Datum::Array(a) => Some(*a),
        Datum::Null => None,
        other => return Err(type_mismatch("array", &other)),
    };
    Ok(Datum::Array(Box::new(subscript::assign(arr.as_ref(), elem, &subs, value)?)))
}

/// One subscript of an assignment. A subscript or slice bound that is written but evaluates to NULL is
/// an error (PG `array_subscript_check_subscripts`); a slice bound that is not written is open.
fn eval_assign_subscript(ex: &mut Executor, item: &SubscriptItem, is_slice: bool, row: &[Datum]) -> Result<Subscript> {
    let null_subscript = || PgError::new(SqlState::NULL_VALUE_NOT_ALLOWED, "array subscript in assignment must not be null");
    if !is_slice {
        let Some(e) = &item.lower else {
            return Err(PgError::internal("array subscript without an index expression"));
        };
        return match eval(ex, e, row)? {
            Datum::Int4(i) => Ok(Subscript::Index(i)),
            Datum::Null => Err(null_subscript()),
            other => Err(type_mismatch("integer", &other)),
        };
    }
    let mut bound = |e: &Option<BoundExpr>| -> Result<Option<i32>> {
        match e {
            None => Ok(None),
            Some(e) => match eval(ex, e, row)? {
                Datum::Int4(i) => Ok(Some(i)),
                Datum::Null => Err(null_subscript()),
                other => Err(type_mismatch("integer", &other)),
            },
        }
    };
    let lo = bound(&item.lower)?;
    let hi = bound(&item.upper)?;
    Ok(Subscript::Slice(lo, hi))
}

/// `jsonb[..] = value`: each subscript is an object key or array index; a SQL NULL value is stored as
/// JSON null.
fn assign_jsonb(ex: &mut Executor, s: &SubscriptAssignExpr, container: Datum, row: &[Datum]) -> Result<Datum> {
    let mut path = Vec::with_capacity(s.subscripts.len());
    for item in &s.subscripts {
        let Some(e) = &item.lower else {
            return Err(PgError::internal("jsonb subscript without an expression"));
        };
        path.push(match eval(ex, e, row)? {
            Datum::Int4(i) => i.to_string(),
            Datum::Null => {
                let msg = "jsonb subscript in assignment must not be null";
                return Err(PgError::new(SqlState::NULL_VALUE_NOT_ALLOWED, msg));
            }
            other => match other.as_str() {
                Some(key) => key.to_string(),
                None => return Err(type_mismatch("text", &other)),
            },
        });
    }
    let value = match eval(ex, &s.value, row)? {
        Datum::Jsonb(j) => j,
        Datum::Null => Jsonb::Null,
        other => return Err(type_mismatch("jsonb", &other)),
    };
    let container = match &container {
        Datum::Jsonb(j) => Some(j),
        Datum::Null => None,
        other => return Err(type_mismatch("jsonb", other)),
    };
    let first_is_integer = s.subscripts.first().and_then(|i| i.lower.as_ref()).is_some_and(|e| e.ty == TypeId::INT4);
    let encoding = ex.cx.se.io_ctx().env.database_text().encoding;
    Ok(Datum::Jsonb(jsonb_set_element(encoding, container, &path, first_is_integer, &value)?))
}

/// Component-wise update of a fixed-length geometric value (see [`eval_subscript_assign`]).
fn assign_geometric(container: Datum, value: Datum, subs: &[Option<Subscript>]) -> Result<Datum> {
    let mut geo = match container {
        Datum::Geo(geo) if !value.is_null() => geo,
        unchanged => return Ok(unchanged),
    };
    let out_of_range = |message: &str| PgError::new(SqlState::ARRAY_SUBSCRIPT_ERROR, message);
    let [Some(Subscript::Index(index))] = subs else {
        return Err(out_of_range("wrong number of array subscripts"));
    };
    if !geo.set_component(*index, &value) {
        return Err(out_of_range("array subscript out of range"));
    }
    Ok(Datum::Geo(geo))
}

/// `container.field = value` (PG `ExecEvalFieldStore`). A NULL container reads as a row of NULL
/// fields, so the result is never NULL.
pub fn eval_field_assign(ex: &mut Executor, f: &FieldAssignExpr, row: &[Datum]) -> Result<Datum> {
    let container = eval(ex, &f.container, row)?;
    assign_field(ex, f, row, container)
}

fn assign_field(ex: &mut Executor, f: &FieldAssignExpr, row: &[Datum], container: Datum) -> Result<Datum> {
    let index = usize::try_from(i64::from(f.field) - 1).map_err(|_| PgError::internal("invalid composite field number"))?;
    let type_oid = f.container.ty.oid;
    let Some(desc) = ex.se().env.composite_fields(type_oid) else {
        return Err(PgError::internal("field assignment into a value without composite type"));
    };
    let mut fields = match crate::record_check::readable(ex.cx, type_oid, container)? {
        Datum::Record(fields) => fields.into_fields(),
        Datum::Null => Vec::new(),
        other => return Err(type_mismatch("record", &other)),
    };
    // A value made before the last attributes were added is shorter.
    fields.resize(fields.len().max(desc.len()).max(index + 1), Datum::Null);
    fields[index] = if f.nested {
        let old = std::mem::replace(&mut fields[index], Datum::Null);
        assign_nested(ex, &f.value, row, old)?
    } else {
        eval(ex, &f.value, row)?
    };
    Ok(crate::record_check::new_row(ex.cx, type_oid, fields))
}

/// Evaluate the next step of an assignment using the selected field or element of the parent.
fn assign_nested(ex: &mut Executor, expr: &BoundExpr, row: &[Datum], old: Datum) -> Result<Datum> {
    match &expr.kind {
        ExprKind::FieldAssign(f) => assign_field(ex, f, row, old),
        ExprKind::SubscriptAssign(s) => assign_subscript(ex, s, row, old),
        ExprKind::Cast(c) => {
            let value = assign_nested(ex, &c.arg, row, old)?;
            cast_evaluated(ex, c, expr.ty, value)
        }
        ExprKind::CoerceToDomain(c) => {
            let value = assign_nested(ex, &c.arg, row, old)?;
            check_value_domains(ex, c.domain, &value)?;
            Ok(value)
        }
        _ => Err(PgError::internal("invalid nested assignment expression")),
    }
}

/// Helper shared with `eval_srf`/`dml_*`: apply an assignment-context cast of `value` from `from` to
/// `to` using the same machinery as `Cast` with `CastContext::Assignment`.
pub fn coerce_assignment(ex: &mut Executor, value: Datum, from: TypeId, to: TypeId) -> Result<Datum> {
    if from == to || value.is_null() {
        return Ok(value);
    }
    cast_value(ex.cx, value, from, to, CastContext::Assignment)
}

/// Evaluate an expression and coerce the result with `coerce_assignment` if its static type differs
/// from `to`.
pub fn eval_coerced(ex: &mut Executor, e: &BoundExpr, row: &[Datum], to: TypeId) -> Result<Datum> {
    let value = eval(ex, e, row)?;
    if e.ty == to {
        return Ok(value);
    }
    coerce_assignment(ex, value, e.ty, to)
}

// ----------------------------------------------------------------------------------------------
// Subscripts

/// Evaluate an integer subscript: `Ok(None)` for a NULL value.
fn eval_index(ex: &mut Executor, e: &BoundExpr, row: &[Datum]) -> Result<Option<i32>> {
    match eval(ex, e, row)? {
        Datum::Null => Ok(None),
        Datum::Int4(i) => Ok(Some(i)),
        other => Err(type_mismatch("integer", &other)),
    }
}

/// One subscript position. `Ok(None)` means the position is NULL, which makes the whole result NULL.
fn subscript_position(ex: &mut Executor, item: &SubscriptItem, is_slice: bool, row: &[Datum]) -> Result<Option<Subscript>> {
    if !is_slice {
        let idx = match &item.lower {
            Some(e) => e,
            None => return Err(PgError::internal("array subscript without an index expression")),
        };
        return Ok(eval_index(ex, idx, row)?.map(Subscript::Index));
    }
    let lo = match &item.lower {
        Some(e) => match eval_index(ex, e, row)? {
            Some(v) => Some(v),
            None => return Ok(None),
        },
        None => None,
    };
    let hi = match &item.upper {
        Some(e) => match eval_index(ex, e, row)? {
            Some(v) => Some(v),
            None => return Ok(None),
        },
        None => None,
    };
    Ok(Some(Subscript::Slice(lo, hi)))
}

// ----------------------------------------------------------------------------------------------
// Domains

/// Name of a domain for error messages (`format_type_be` in PG; the unqualified type name here).
fn domain_name(ex: &Executor, domain: Oid) -> Result<String> {
    ex.se()
        .env
        .snapshot()
        .type_obj(domain)
        .map(|t| t.name.clone())
        .or_else(|| pgarbor_types::catalog_data::builtin_type(domain).map(|t| t.name.to_string()))
        .ok_or_else(|| PgError::internal(format!("domain type {domain} does not exist")))
}

/// Domain as PG `format_type_be` prints it in messages: schema-qualified unless the schema is on
/// the search path (the DATATYPE field stays the bare name, see `domain_name`).
fn domain_shown(ex: &Executor, domain: Oid) -> Result<String> {
    pgarbor_types::names::format_type(&ex.se().env, domain, -1)
}

/// Schema name of a domain for error fields (PG `errdatatype` sets `schema_name` from the type's namespace).
fn domain_schema(ex: &Executor, domain: Oid) -> Option<String> {
    let snap = ex.se().env.snapshot();
    let ns = snap.type_obj(domain)?.namespace;
    snap.namespace(ns).map(|n| n.name.clone())
}

/// Bound constraints of `domain`, from the per-execution cache or freshly bound and cached.
fn domain_rt(ex: &mut Executor, domain: Oid) -> Result<Rc<DomainRt>> {
    if let Some(found) = ex.rt.domains.get(&domain) {
        return Ok(found.clone());
    }
    let built = Rc::new(build_domain_rt(ex.se(), domain)?);
    ex.rt.domains.insert(domain, built.clone());
    Ok(built)
}

/// Bind every domain's CHECK constraints again after a composite type's attribute changed its type,
/// so that one which no longer binds refuses the change.
pub(crate) fn rebind_domain_checks(se: &SessionEnv) -> Result<()> {
    for domain in se.env.snapshot().user_domains() {
        build_domain_rt(se, domain).map_err(|mut e| {
            e.position = None;
            e
        })?;
    }
    Ok(())
}

/// Collect the NOT NULL flags and bound CHECKs of `domain` and of every domain it is built on,
/// base-first (module docs).
fn build_domain_rt(se: &SessionEnv, domain: Oid) -> Result<DomainRt> {
    let snap = se.env.snapshot();
    // (domain oid, base type, not_null), outermost domain first.
    let mut levels: Vec<(Oid, TypeId, bool)> = Vec::new();
    let mut cur = domain;
    loop {
        if levels.len() >= MAX_DOMAIN_DEPTH {
            return Err(PgError::internal(format!("domain {domain} nests too deeply")));
        }
        let (base, not_null) = match snap.type_obj(cur) {
            Some(obj) => match &obj.def {
                TypeDef::Domain { base, not_null, .. } => (*base, *not_null),
                _ => return Err(PgError::internal(format!("type {cur} is not a domain"))),
            },
            // Builtin information_schema domains (sql_identifier, character_data, ...) live in the
            // static type table, not in the user-type catalog; they carry no enforced NOT NULL.
            None => match pgarbor_types::catalog_data::builtin_type(cur) {
                Some(t) if t.typtype == b'd' => (TypeId::new(t.basetype, t.typmod), false),
                _ => return Err(PgError::internal(format!("domain type {cur} does not exist"))),
            },
        };
        levels.push((cur, base, not_null));
        let base_is_domain = snap.type_obj(base.oid).is_some_and(|t| t.is_domain());
        if !base_is_domain {
            break;
        }
        cur = base.oid;
    }

    let mut out = DomainRt { not_null: false, checks: Vec::new() };
    for &(dom, base, not_null) in levels.iter().rev() {
        if not_null {
            out.not_null = true;
        }
        // PG `load_domaintype_info` applies one domain's CHECKs in constraint-name order (`dcs_cmp`,
        // strcmp), so the first failing name is the one reported.
        let mut cons = snap.domain_constraints(dom);
        cons.sort_by(|a, b| a.name.cmp(&b.name));
        for con in cons {
            if con.kind != pgarbor_catalog::ConstraintKind::Check || !con.enforced {
                continue;
            }
            let stored = con
                .check
                .as_ref()
                .ok_or_else(|| PgError::internal(format!("check constraint {} has no expression", con.name)))?;
            let expr = bind_domain_check(se, base, stored)?;
            out.checks.push(DomainCheckRt { name: con.name.clone(), expr });
        }
    }
    Ok(out)
}

/// Parse and bind one stored CHECK text whose `VALUE` is a column of type `base`, then rewrite it to
/// read the value from `InputRef(0)`.
fn bind_domain_check(se: &SessionEnv, base: TypeId, stored: &StoredExpr) -> Result<BoundExpr> {
    let sql = stored.sql.as_str();
    let env = se.stored_text_env();
    let _names = env.enter_stored(&stored.sql, &stored.depends_on);
    let _casts = env.enter_stored_casts(stored);
    let ctx = BindContext {
        env: &env,
        session: BindSession { database: EngineServices::database_name(se.services) },
        io_config: se.io.clone(),
        statement_timestamp: se.statement_ts,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    let src = SourceMap::new(sql);
    let mut b = Binder::new(&ctx, &src);
    table_expr_scope(&mut b, "domain", &[("value".to_string(), base)])?;
    let parsed = parse_expr_text(sql)?;
    let bound = bind_expr(&mut b, &parsed, ExprCtx::check())?;
    b.scopes.pop();
    columns_to_input_refs(bound)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{ExecContext, NoGuc, NoServices, SessionEnv};
    use crate::memtxn::MemTxn;
    use crate::runtime::Runtime;
    use pgarbor_catalog::testing;
    use pgarbor_sql::ir::{CoercionForm, ExprKind};
    use pgarbor_types::cast::plan_cast;
    use pgarbor_types::IoConfig;
    use std::cell::Cell;

    /// Run `f` over a fresh executor with a bootstrapped catalog and an in-memory transaction.
    fn run<T>(f: impl FnOnce(&mut Executor) -> Result<T>) -> Result<T> {
        let (_kv, env) = testing::bootstrapped()?;
        let mut txn = MemTxn::new();
        let rng = Cell::new(1u128);
        let se = SessionEnv::new(env, IoConfig::default(), &NoGuc, &NoServices, &rng, 0, 0);
        let mut cx = ExecContext::new(&mut txn, se);
        let mut rt = Runtime::default();
        let mut ex = Executor::new(&mut rt, &mut cx);
        f(&mut ex)
    }

    fn int4(v: i32) -> BoundExpr {
        BoundExpr::constant(Datum::Int4(v), TypeId::INT4)
    }

    #[test]
    fn int4_to_int8_cast() {
        run(|ex| {
            let plan = plan_cast(&ex.se().env, TypeId::INT4, TypeId::INT8, CastContext::Explicit)?;
            let c = CastExpr { arg: int4(7), plan, form: CoercionForm::Explicit };
            let d = eval_cast(ex, &c, TypeId::INT8, &[])?;
            assert!(matches!(d, Datum::Int8(7)));
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn text_to_int4_failure_message() {
        let err = run(|ex| {
            let plan = plan_cast(&ex.se().env, TypeId::TEXT, TypeId::INT4, CastContext::Explicit)?;
            let arg = BoundExpr::constant(Datum::Text("abc".to_string()), TypeId::TEXT);
            let c = CastExpr { arg, plan, form: CoercionForm::Explicit };
            eval_cast(ex, &c, TypeId::INT4, &[])
        })
        .unwrap_err();
        assert_eq!(err.sqlstate.code(), "22P02");
        assert_eq!(err.message, "invalid input syntax for type integer: \"abc\"");
    }

    #[test]
    fn array_element_and_slice() {
        run(|ex| {
            let elements = vec![int4(10), int4(20), int4(30)];
            let arr = ArrayExpr { elements, elem_type: TypeId::INT4.oid, multidims: false };
            let array = BoundExpr::new(ExprKind::Array(Box::new(arr)), TypeId::INT4_ARRAY);

            // ARRAY[10,20,30][2] = 20
            let element = SubscriptExpr {
                array: array.clone(),
                subscripts: vec![SubscriptItem { lower: Some(int4(2)), upper: None }],
                is_slice: false,
            };
            assert!(matches!(eval_subscript(ex, &element, TypeId::INT4, &[])?, Datum::Int4(20)));

            // ARRAY[10,20,30][5] = NULL
            let missing = SubscriptExpr {
                array: array.clone(),
                subscripts: vec![SubscriptItem { lower: Some(int4(5)), upper: None }],
                is_slice: false,
            };
            assert!(matches!(eval_subscript(ex, &missing, TypeId::INT4, &[])?, Datum::Null));

            // ARRAY[10,20,30][2:3] = {20,30}
            let slice = SubscriptExpr {
                array,
                subscripts: vec![SubscriptItem { lower: Some(int4(2)), upper: Some(int4(3)) }],
                is_slice: true,
            };
            match eval_subscript(ex, &slice, TypeId::INT4_ARRAY, &[])? {
                Datum::Array(a) => assert_eq!(a.items, vec![Datum::Int4(20), Datum::Int4(30)]),
                other => panic!("expected an array, got {other:?}"),
            }
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn row_field_select() {
        run(|ex| {
            let args = vec![
                int4(1),
                BoundExpr::constant(Datum::Text("x".to_string()), TypeId::TEXT),
            ];
            let row = RowExpr { args, names: vec!["a".to_string(), "b".to_string()], explicit_cast: false, join_alias: None, version: None };
            let record = BoundExpr::new(ExprKind::Row(Box::new(row)), TypeId::of(2249));
            let sel = FieldSelect { arg: record, field: 2, field_name: "b".to_string() };
            match eval_field_select(ex, &sel, TypeId::TEXT, &[])? {
                Datum::Text(s) => assert_eq!(s, "x"),
                other => panic!("expected text, got {other:?}"),
            }
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn coerce_assignment_identity_needs_no_cast() {
        run(|ex| {
            let v = coerce_assignment(ex, Datum::Int4(3), TypeId::INT4, TypeId::INT4)?;
            assert!(matches!(v, Datum::Int4(3)));
            let n = coerce_assignment(ex, Datum::Null, TypeId::INT4, TypeId::INT8)?;
            assert!(matches!(n, Datum::Null));
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn builtin_information_schema_domain_resolves() {
        run(|ex| {
            // information_schema.sql_identifier (13312), a builtin domain over `name`.
            assert_eq!(domain_name(ex, 13312)?, "sql_identifier");
            let rt = domain_rt(ex, 13312)?;
            assert!(!rt.not_null && rt.checks.is_empty());
            assert!(domain_rt(ex, 999_999).is_err());
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn record_coerce_to_record_preserves_composite_stamp() {
        let (mut kv, env) = pgarbor_catalog::testing::bootstrapped().unwrap();
        let spec = pgarbor_catalog::ddl::spec::CreateCompositeSpec {
            namespace: 2200,
            name: "pair_d_p2_4".into(),
            owner: 10,
            attributes: vec![
                pgarbor_catalog::ddl::spec::ColumnSpec::new("a", TypeId::INT4),
                pgarbor_catalog::ddl::spec::ColumnSpec::new("b", TypeId::TEXT),
            ],
        };
        let mut rel_oid = 0;
        let (_, env) = pgarbor_catalog::testing::run(&mut kv, &env, |t| {
            rel_oid = t.create_composite(&spec)?;
            Ok(())
        })
        .unwrap();
        let oid = env.snapshot().relation(rel_oid).unwrap().rowtype;
        let guc = crate::context::NoGuc;
        let svc = crate::context::NoServices;
        let rng = std::cell::Cell::new(1);
        let mut txn = crate::memtxn::MemTxn::new();
        txn.kv = kv;
        let se = SessionEnv::new(env, pgarbor_types::IoConfig::default(), &guc, &svc, &rng, 0, 0);
        let mut cx = ExecContext::new(&mut txn, se);

        let stamped = crate::record_check::new_row(&cx, oid, vec![Datum::Int4(1), Datum::Text("hi".into())]);
        let plan = CastPlan {
            from: TypeId::of(oid),
            to: TypeId::RECORD,
            context: CastContext::Implicit,
            steps: vec![CastStep::RecordCoerce { to: TypeId::RECORD }],
        };
        let out = run_cast(&mut cx, &plan, stamped, TypeId::of(oid), TypeId::RECORD).unwrap();
        match out {
            Datum::Record(rec) => {
                assert_eq!(rec.stamp().map(|s| s.type_oid()), Some(oid));
                assert_eq!(rec.as_slice(), &[Datum::Int4(1), Datum::Text("hi".into())]);
            }
            other => panic!("expected stamped record, got {other:?}"),
        }
    }

    #[test]
    fn record_coerce_anon_shaped_to_shapeless_preserves_shape() {
        let (kv, env) = pgarbor_catalog::testing::bootstrapped().unwrap();
        let shape_ty = pgarbor_types::anon_record::record_type(&env, [TypeId::INT4, TypeId::TEXT]).unwrap();
        let guc = crate::context::NoGuc;
        let svc = crate::context::NoServices;
        let rng = std::cell::Cell::new(1);
        let mut txn = crate::memtxn::MemTxn::new();
        txn.kv = kv;
        let se = SessionEnv::new(env, pgarbor_types::IoConfig::default(), &guc, &svc, &rng, 0, 0);
        let mut cx = ExecContext::new(&mut txn, se);

        let shaped = Datum::Record(
            pgarbor_types::composite::Record::from(vec![Datum::Int4(7), Datum::Text("ok".into())])
                .with_shape(shape_ty.typmod),
        );
        let plan = CastPlan {
            from: shape_ty,
            to: TypeId::RECORD,
            context: CastContext::Implicit,
            steps: vec![CastStep::RecordCoerce { to: TypeId::RECORD }],
        };
        let out = run_cast(&mut cx, &plan, shaped, shape_ty, TypeId::RECORD).unwrap();
        match out {
            Datum::Record(rec) => {
                assert_eq!(rec.shape(), Some(shape_ty.typmod));
                assert_eq!(rec.stamp(), None);
                assert_eq!(rec.as_slice(), &[Datum::Int4(7), Datum::Text("ok".into())]);
            }
            other => panic!("expected shaped anonymous record, got {other:?}"),
        }
    }

    #[test]
    fn record_coerce_named_composite_to_shaped_anon_drops_stamp() {
        let (mut kv, env) = pgarbor_catalog::testing::bootstrapped().unwrap();
        let spec = pgarbor_catalog::ddl::spec::CreateCompositeSpec {
            namespace: 2200,
            name: "pair_c_p1_1".into(),
            owner: 10,
            attributes: vec![
                pgarbor_catalog::ddl::spec::ColumnSpec::new("a", TypeId::INT4),
                pgarbor_catalog::ddl::spec::ColumnSpec::new("b", TypeId::TEXT),
            ],
        };
        let mut rel_oid = 0;
        let (_, env) = pgarbor_catalog::testing::run(&mut kv, &env, |t| {
            rel_oid = t.create_composite(&spec)?;
            Ok(())
        })
        .unwrap();
        let oid = env.snapshot().relation(rel_oid).unwrap().rowtype;
        let shape_ty = pgarbor_types::anon_record::record_type(&env, [TypeId::INT8, TypeId::TEXT]).unwrap();
        let guc = crate::context::NoGuc;
        let svc = crate::context::NoServices;
        let rng = std::cell::Cell::new(1);
        let mut txn = crate::memtxn::MemTxn::new();
        txn.kv = kv;
        let se = SessionEnv::new(env, pgarbor_types::IoConfig::default(), &guc, &svc, &rng, 0, 0);
        let mut cx = ExecContext::new(&mut txn, se);

        let stamped = crate::record_check::new_row(&cx, oid, vec![Datum::Int4(9), Datum::Text("hey".into())]);
        let plan = CastPlan {
            from: TypeId::of(oid),
            to: shape_ty,
            context: CastContext::Implicit,
            steps: vec![CastStep::RecordCoerce { to: shape_ty }],
        };
        let out = run_cast(&mut cx, &plan, stamped, TypeId::of(oid), shape_ty).unwrap();
        match out {
            Datum::Record(rec) => {
                assert_eq!(rec.stamp(), None);
                assert_eq!(rec.shape(), Some(shape_ty.typmod));
                assert_eq!(rec.as_slice(), &[Datum::Int8(9), Datum::Text("hey".into())]);
            }
            other => panic!("expected shaped anonymous record without stamp, got {other:?}"),
        }
    }
}
