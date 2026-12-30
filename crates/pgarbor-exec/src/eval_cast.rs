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

use pgarbor_common::{Oid, PgError, Result, SqlState, FIRST_NORMAL_OID};
use pgarbor_sql::ir::{
    ArrayExpr, BoundExpr, CastExpr, ExprKind, FieldAssignExpr, FieldSelect, RowExpr, SubscriptAssignExpr,
    SubscriptExpr, SubscriptItem,
};
use pgarbor_types::json::build::jsonb_set_element;
use pgarbor_types::json::Jsonb;
use pgarbor_types::array::subscript::{self, Subscript};
use pgarbor_types::array::Array;
use pgarbor_types::cast::{apply_cast, plan_cast, record_field_casts, CastContext, CastPlan, CastStep};
use pgarbor_types::datum::type_mismatch;
use pgarbor_types::{oids, record_version, registry, Datum, TypeEnv, TypeId};

use crate::context::ExecContext;
use crate::eval::eval;
use crate::eval_call::with_func_ctx;
use crate::runtime::Executor;

#[path = "eval_domain.rs"]
mod domain;

pub use domain::{check_param_domains, eval_coerce_to_domain, holds_domain};
pub(crate) use domain::{check_domain_input, eval_domain_in, rebind_domain_checks, DomainCheckError};
use domain::{check_container_parts, check_domain_value, check_value_domains};
#[cfg(test)]
use domain::{domain_name, domain_rt};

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
            CastStep::RecordCoerce { to } => {
                if let Datum::Record(fields) = value {
                    if to.oid == pgarbor_types::oids::RECORD {
                        if let Some(types) = pgarbor_types::anon_record::field_types(&ex.se().env, *to) {
                            for (ty, field) in types.iter().zip(fields.iter()) {
                                check_value_domains(ex, ty.oid, field)?;
                            }
                        }
                    } else {
                        check_container_parts(ex, to.oid, value)?;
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

#[cfg(test)]
#[path = "eval_cast_tests.rs"]
mod tests;
