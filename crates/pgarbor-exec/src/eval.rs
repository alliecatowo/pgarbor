//! Expression evaluator, part 1: dispatcher and the "control-flow" expression kinds (lease EXE-05,
//! north-star). Related files: `eval_call` (functions, operators, ANY/ALL, row comparison),
//! `eval_cast` (casts, domains, constructors, subscripts), `subplan` (SubPlan), `eval_srf`
//! (set-returning functions).
//!
//! The evaluated tree is an EXECUTABLE `BoundExpr` (plan.rs module docs): no `Column`, `SubLink`,
//! `Aggref`, `WindowFunc`, `SetToDefault`; `Grouping` only with `mask_slot: Some`. Meeting one of
//! those is XX000 via `error::not_executable("<kind>")`. The row argument is the evaluating node's
//! INPUT ROW (`InputRef(i)` = `row[i]`); `OuterRef` reads `Executor::outer_value`.
//!
//! ## Semantics per kind (PG: `executor/execExprInterp.c`, `nodes/primnodes.h`)
//! * `Const(d)`: `d.clone()`. `Param(n)` (1-based): `ex.cx.se.params[n-1].clone()`; `n` beyond the
//!   supplied values -> 08P01 `bind message supplies {have} parameters, but prepared statement
//!   requires {n}`.
//! * `InputRef(i)`: `row[i]` (out of range -> XX000 `input reference {i} out of range`).
//! * `Bool`: three-valued with PG's evaluation order and SHORT-CIRCUITING: `AND` evaluates arguments
//!   left to right and stops at the first FALSE (a later erroring argument is never evaluated);
//!   NULL is remembered and yields NULL only if no FALSE is found; `OR` stops at the first TRUE;
//!   `NOT` of NULL is NULL. Arguments must be boolean (`logic::datum_to_bool3`).
//! * `NullTest`: scalar: `arg IS [NOT] NULL`. `row_semantics` (composite `Datum::Record`): `IS NULL`
//!   is true iff EVERY field is NULL; `IS NOT NULL` is true iff EVERY field is non-NULL (a record with
//!   one NULL field is neither). A NULL record itself counts as all-NULL. Never returns NULL.
//! * `BooleanTest`: `IS TRUE/NOT TRUE/FALSE/NOT FALSE/UNKNOWN/NOT UNKNOWN`; never NULL.
//! * `DistinctFrom`: `compare::not_distinct(env, left.ty, l, r)` (types are equal after binding);
//!   `negated` flips: IS NOT DISTINCT FROM. Never NULL.
//! * `Case`: if `arg` is present evaluate it once and push it on `rt.case_stack` while evaluating the
//!   arms' conditions (`CaseTestValue` reads the top). Arms evaluated in order, the first whose
//!   condition is TRUE returns its result (lazy: other results are not evaluated); no match -> the
//!   `default` or NULL.
//! * `Coalesce`: first non-NULL argument (lazy). `NullIf(a, b)`: evaluate `a`; if NULL -> NULL;
//!   evaluate `b`; `a = b` via the `eq` operator (`eval_call::call_operator`) TRUE -> NULL else `a`.
//! * `MinMax` (GREATEST/LEAST): NULL arguments are ignored; NULL only if all are NULL; comparison with
//!   `compare::cmp_datums(env, e.ty, ..)`; ties keep the first.
//! * `Collate(arg)`: evaluates `arg` (v1 sorts by code point).
//! * `SqlValue`: `CurrentDate` (date of `txn_ts` in the session TimeZone), `CurrentTime` (timetz),
//!   `CurrentTimestamp` (timestamptz = `txn_ts`; apply the precision in `e.ty.typmod` by casting to
//!   `e.ty`), `LocalTime` (time), `LocalTimestamp` (timestamp), use `cast::cast_datum` from
//!   timestamptz with the session `IoConfig` time zone; `CurrentUser`/`CurrentRole`/`User` -> name of
//!   `env.current_user()`, `SessionUser` -> `env.session_user()`, `CurrentCatalog` ->
//!   `se.services.database_name()`, `CurrentSchema` -> name of the first existing schema of the
//!   search path (NULL if none). Names are `Datum::Text`.
//! * `Grouping{ args, mask_slot: Some(s) }`: `mask = row[s]` (Int8); result Int4: for each arg `a`
//!   (position in `AggregateNode::group_keys`) in order, `result = (result << 1) | ((mask >> a) & 1)`.
//! * `FuncCall`/`Op`/`ScalarArrayOp`/`RowCompare` -> `eval_call`; `Cast`/`CoerceToDomain`/`Array`/`Row`/
//!   `FieldSelect`/`Subscript` -> `eval_cast`; `SubPlan` -> `subplan::eval_subplan`.
//! * `eval` checks `ex.check_interrupts()` only in loops (callers do it per row), not per node.
use std::cmp::Ordering;

use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_sql::ir::{
    BoolExpr, BoolOp, BooleanTest, BoolTestKind, BoundExpr, CaseExpr, DistinctFrom, ExprKind, GroupingExpr,
    MinMaxExpr, NullIfExpr, NullTest, SqlValueOp, SubPlanRef,
};
use pgarbor_types::cast::{cast_datum, CastContext};
use pgarbor_types::compare::{cmp_datums, has_default_comparison};
use pgarbor_types::names::display_name;
use pgarbor_types::record_version;
use pgarbor_types::text::collate::with_collation;
use pgarbor_types::logic::{and3, bool3_to_datum, datum_to_bool3, is_false, is_true, is_unknown, not3, or3, qualifies};
use pgarbor_types::{Datum, TypeId};

use crate::context::ExecContext;
use crate::eval_call::{self, with_func_ctx};
use crate::eval_cast;
use crate::runtime::{Executor, Runtime};
use crate::subplan;

/// Evaluate `e` over `row` (module docs).
pub fn eval(ex: &mut Executor, e: &BoundExpr, row: &[Datum]) -> Result<Datum> {
    match &e.kind {
        ExprKind::Const(d) => Ok(d.clone()),
        ExprKind::Param(n) => eval_param(ex, *n),
        ExprKind::InputRef(i) => row
            .get(*i as usize)
            .cloned()
            .ok_or_else(|| PgError::internal(format!("input reference {i} out of range"))),
        ExprKind::OuterRef(o) => ex.outer_value(o.levels_up, o.index),
        ExprKind::Column(c) if c.attnum < 0 && ex.rt.in_copy_where => Err(PgError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            "cannot retrieve a system column in this context",
        )),
        ExprKind::Column(_) => Err(crate::error::not_executable("Column")),
        ExprKind::Aggref(_) => Err(crate::error::not_executable("Aggref")),
        ExprKind::WindowFunc(_) => Err(crate::error::not_executable("WindowFunc")),
        ExprKind::SubLink(_) => Err(crate::error::not_executable("SubLink")),
        ExprKind::SetToDefault { .. } => Err(crate::error::not_executable("SetToDefault")),
        ExprKind::Grouping(g) => eval_grouping(ex, g, row),
        ExprKind::FuncCall(f) => eval_call::eval_func_call(ex, f, e.ty, row),
        ExprKind::Op(o) => eval_call::eval_op(ex, o, e.ty, row),
        ExprKind::Bool(b) => Ok(bool3_to_datum(eval_connective(ex, b, row)?)),
        ExprKind::NullTest(n) => eval_null_test(ex, n, row),
        ExprKind::BooleanTest(t) => eval_boolean_test(ex, t, row),
        ExprKind::DistinctFrom(d) => eval_distinct_from(ex, d, row),
        ExprKind::Case(c) => eval_case(ex, c, row),
        ExprKind::CaseTestValue => ex
            .rt
            .case_stack
            .last()
            .cloned()
            .ok_or_else(|| PgError::internal("CASE test value used outside of a CASE expression")),
        ExprKind::Coalesce(args) => eval_coalesce(ex, args, row),
        ExprKind::NullIf(n) => eval_nullif(ex, n, row),
        ExprKind::MinMax(m) => eval_minmax(ex, m, e, row),
        ExprKind::Cast(c) => eval_cast::eval_cast(ex, c, e.ty, row),
        ExprKind::CoerceToDomain(c) => eval_cast::eval_coerce_to_domain(ex, c, e.ty, row),
        ExprKind::Collate(c) => eval(ex, &c.arg, row),
        ExprKind::Array(a) => eval_cast::eval_array(ex, a, row),
        ExprKind::Row(r) => eval_cast::eval_row(ex, r, e.ty, row),
        ExprKind::FieldSelect(f) => eval_cast::eval_field_select(ex, f, e.ty, row),
        ExprKind::Subscript(s) => eval_cast::eval_subscript(ex, s, e.ty, row),
        ExprKind::SubscriptAssign(s) => eval_cast::eval_subscript_assign(ex, s, row),
        ExprKind::FieldAssign(f) => eval_cast::eval_field_assign(ex, f, row),
        ExprKind::ScalarArrayOp(s) => eval_call::eval_scalar_array_op(ex, s, row),
        ExprKind::RowCompare(r) => eval_call::eval_row_compare(ex, r, row),
        ExprKind::SubPlan(sp) => eval_sub_plan(ex, sp, row),
        ExprKind::SqlValue(op) => eval_sql_value(ex, *op, e.ty),
        ExprKind::SqlJson(j) => crate::eval_json::eval_sql_json(ex, j, e.ty, row),
        ExprKind::IsJson(j) => crate::eval_json::eval_is_json(ex, j, row),
        ExprKind::JsonCtor(j) => crate::eval_json::eval_json_ctor(ex, j, e.ty, row),
        ExprKind::Xml(x) => crate::eval_xml::eval_xml(ex, x, e.ty, row),
        ExprKind::CurrentOf(args) => {
            let at = crate::cursors::current_row(ex, args)?;
            let here = args.get(2).map(|a| eval(ex, a, row)).transpose()?;
            // The row identity slot of the scan.
            let here = here.filter(|d| !matches!(d, Datum::Null)).map(|d| pgarbor_types::tid::to_rowid(&d)).transpose()?;
            Ok(Datum::Bool(at.is_some() && at == here))
        }
        ExprKind::JsonTable(_) => Err(PgError::internal("JSON_TABLE outside a FROM item")),
    }
}

/// `$n` (1-based) from the session parameter values (module docs).
fn eval_param(ex: &Executor, n: u32) -> Result<Datum> {
    if n == 0 {
        return Err(PgError::internal("parameter number 0 is not valid"));
    }
    let se = ex.se();
    match se.params.get((n - 1) as usize) {
        Some(v) => Ok(v.clone()),
        None => Err(PgError::new(
            SqlState::PROTOCOL_VIOLATION,
            format!("bind message supplies {} parameters, but prepared statement requires {}", se.params.len(), n),
        )),
    }
}

/// AND / OR / NOT with PG's left-to-right short-circuit evaluation (module docs).
fn eval_connective(ex: &mut Executor, b: &BoolExpr, row: &[Datum]) -> Result<Option<bool>> {
    match b.op {
        BoolOp::And => {
            let mut acc = Some(true);
            for a in &b.args {
                acc = and3(acc, eval_bool3(ex, a, row)?);
                if acc == Some(false) {
                    break;
                }
            }
            Ok(acc)
        }
        BoolOp::Or => {
            let mut acc = Some(false);
            for a in &b.args {
                acc = or3(acc, eval_bool3(ex, a, row)?);
                if acc == Some(true) {
                    break;
                }
            }
            Ok(acc)
        }
        BoolOp::Not => match b.args.first() {
            Some(a) => Ok(not3(eval_bool3(ex, a, row)?)),
            None => Err(PgError::internal("NOT expression without an argument")),
        },
    }
}

/// `x IS [NOT] NULL` (module docs for row semantics).
fn eval_null_test(ex: &mut Executor, n: &NullTest, row: &[Datum]) -> Result<Datum> {
    let v = eval(ex, &n.arg, row)?;
    let r = if !n.row_semantics {
        v.is_null() == n.is_null
    } else {
        match &v {
            Datum::Record(fields) => {
                // A composite value keeps a slot for each dropped attribute of its type, which the
                // test skips, and has none for an attribute added after it was made, which is NULL.
                let env = &ex.cx.se.env;
                let ty = pgarbor_types::registry::base_type(env, n.arg.ty.oid);
                let ty = record_version::own_type(ty, fields);
                let live: Vec<&Datum> = if pgarbor_types::TypeEnv::composite_fields(env, ty).is_some() {
                    record_version::attributes_as(env, ty, fields, |_| ())?.into_iter().map(|(_, v)| v).collect()
                } else {
                    fields.iter().collect()
                };
                let mut live = live.into_iter();
                if n.is_null {
                    live.all(|f| f.is_null())
                } else {
                    live.all(|f| !f.is_null())
                }
            }
            Datum::Null => n.is_null,
            _ => v.is_null() == n.is_null,
        }
    };
    Ok(Datum::Bool(r))
}

/// `x IS [NOT] TRUE|FALSE|UNKNOWN` (never NULL).
fn eval_boolean_test(ex: &mut Executor, t: &BooleanTest, row: &[Datum]) -> Result<Datum> {
    let v = eval(ex, &t.arg, row)?;
    let b = datum_to_bool3(&v)?;
    let r = match t.test {
        BoolTestKind::IsTrue => is_true(b),
        BoolTestKind::IsNotTrue => !is_true(b),
        BoolTestKind::IsFalse => is_false(b),
        BoolTestKind::IsNotFalse => !is_false(b),
        BoolTestKind::IsUnknown => is_unknown(b),
        BoolTestKind::IsNotUnknown => !is_unknown(b),
    };
    Ok(Datum::Bool(r))
}

/// `a IS [NOT] DISTINCT FROM b` (never NULL): `IS NOT DISTINCT` is `not_distinct`, `IS DISTINCT`
/// its negation.
fn eval_distinct_from(ex: &mut Executor, d: &DistinctFrom, row: &[Datum]) -> Result<Datum> {
    let l = eval(ex, &d.left, row)?;
    let r = eval(ex, &d.right, row)?;
    let same = match (l.is_null(), r.is_null()) {
        (true, true) => true,
        (true, false) | (false, true) => false,
        (false, false) => eval_call::call_operator(ex, &d.eq, &[l, r], &[d.left.ty, d.right.ty], TypeId::BOOL)?
            .as_bool().ok_or_else(|| PgError::internal("DISTINCT equality did not return boolean"))?,
    };
    Ok(Datum::Bool(same == d.negated))
}

/// Searched and simple CASE (module docs). The simple operand is evaluated once and kept on
/// `rt.case_stack` while the arm conditions run.
fn eval_case(ex: &mut Executor, c: &CaseExpr, row: &[Datum]) -> Result<Datum> {
    let pushed = match &c.arg {
        Some(arg) => {
            let v = eval(ex, arg, row)?;
            ex.rt.case_stack.push(v);
            true
        }
        None => false,
    };
    let result = eval_case_arms(ex, c, row);
    if pushed {
        ex.rt.case_stack.pop();
    }
    result
}

fn eval_case_arms(ex: &mut Executor, c: &CaseExpr, row: &[Datum]) -> Result<Datum> {
    for arm in &c.arms {
        if eval_bool3(ex, &arm.cond, row)? == Some(true) {
            return eval(ex, &arm.result, row);
        }
    }
    match &c.default {
        Some(d) => eval(ex, d, row),
        None => Ok(Datum::Null),
    }
}

/// First non-NULL argument; later arguments are not evaluated.
fn eval_coalesce(ex: &mut Executor, args: &[BoundExpr], row: &[Datum]) -> Result<Datum> {
    for a in args {
        let v = eval(ex, a, row)?;
        if !v.is_null() {
            return Ok(v);
        }
    }
    Ok(Datum::Null)
}

/// `NULLIF(a, b)`: NULL when `a` is NULL (`b` is not evaluated then); otherwise NULL when `a = b`
/// is TRUE, else `a`.
fn eval_nullif(ex: &mut Executor, n: &NullIfExpr, row: &[Datum]) -> Result<Datum> {
    let l = eval(ex, &n.left, row)?;
    if l.is_null() {
        return Ok(Datum::Null);
    }
    let r = eval(ex, &n.right, row)?;
    let eq = eval_call::call_operator(ex, &n.eq, &[l.clone(), r], &[n.left.ty, n.right.ty], TypeId::BOOL)?;
    if datum_to_bool3(&eq)? == Some(true) {
        Ok(Datum::Null)
    } else {
        Ok(l)
    }
}

/// GREATEST / LEAST: NULLs are skipped; ties keep the first non-NULL argument.
fn eval_minmax(ex: &mut Executor, m: &MinMaxExpr, e: &BoundExpr, row: &[Datum]) -> Result<Datum> {
    // PG looks up the comparison of the result type before it evaluates an argument, and names it.
    if !has_default_comparison(&ex.se().env, e.ty.oid) {
        let name = display_name(&ex.se().env, e.ty.oid);
        return Err(PgError::new(SqlState::UNDEFINED_FUNCTION, format!("could not identify a comparison function for type {name}")));
    }
    let mut best: Option<Datum> = None;
    for a in &m.args {
        let v = eval(ex, a, row)?;
        if v.is_null() {
            continue;
        }
        let replace = match &best {
            None => true,
            Some(cur) => {
                let ord = with_collation(&ex.se().env, e.collation, |env| cmp_datums(env, e.ty, &v, cur))?;
                if m.greatest {
                    ord == Ordering::Greater
                } else {
                    ord == Ordering::Less
                }
            }
        };
        if replace {
            best = Some(v);
        }
    }
    Ok(best.unwrap_or(Datum::Null))
}

/// `GROUPING(args)` from the mask column of the Aggregate node (module docs).
fn eval_grouping(_ex: &mut Executor, g: &GroupingExpr, row: &[Datum]) -> Result<Datum> {
    let slot = match g.mask_slot {
        Some(s) => s as usize,
        None => return Err(crate::error::not_executable("Grouping")),
    };
    let mask: i64 = match row.get(slot) {
        Some(Datum::Int8(m)) => *m,
        _ => return Err(PgError::internal(format!("grouping mask slot {slot} is not int8"))),
    };
    let mut result: i64 = 0;
    for &a in &g.args {
        let bit = mask.checked_shr(a as u32).unwrap_or(0) & 1;
        result = (result << 1) | bit;
    }
    Ok(Datum::Int4(result as i32))
}

/// A sub-plan reference is only meaningful inside a plan whose runtime holds the sub-plan.
fn eval_sub_plan(ex: &mut Executor, sp: &SubPlanRef, row: &[Datum]) -> Result<Datum> {
    pgarbor_common::stack::check()?;
    if sp.plan_id as usize >= ex.rt.subplans.len() {
        return Err(PgError::internal(format!("sub-plan {} is not available in this expression", sp.plan_id)));
    }
    subplan::eval_subplan(ex, sp, row)
}

/// The SQL-standard value functions (module docs).
fn eval_sql_value(ex: &mut Executor, op: SqlValueOp, ty: TypeId) -> Result<Datum> {
    match op {
        SqlValueOp::CurrentDate
        | SqlValueOp::CurrentTime
        | SqlValueOp::CurrentTimestamp
        | SqlValueOp::LocalTime
        | SqlValueOp::LocalTimestamp => {
            let ts = ex.se().txn_ts;
            with_func_ctx(&*ex.cx, &[TypeId::TIMESTAMPTZ], ty, |ctx| {
                cast_datum(Datum::TimestampTz(ts), TypeId::TIMESTAMPTZ, ty, CastContext::Explicit, ctx)
            })
        }
        SqlValueOp::CurrentRole | SqlValueOp::CurrentUser | SqlValueOp::User => {
            let oid = ex.se().env.current_user();
            Ok(Datum::Text(role_name(ex, oid)?))
        }
        SqlValueOp::LostColumn { attnum, has, expected, .. } => Err(match has {
            None => PgError::new(SqlState::UNDEFINED_COLUMN, format!("attribute {attnum} of type record has been dropped")),
            Some(now) => {
                let env = &ex.se().env;
                let name = |oid| pgarbor_types::names::format_type(env, oid, -1);
                PgError::new(SqlState::DATATYPE_MISMATCH, format!("attribute {attnum} of type record has wrong type"))
                    .with_detail(format!("Table has type {}, but query expects {}.", name(now)?, name(expected)?))
            }
        }),
        SqlValueOp::SessionUser => {
            let oid = ex.se().env.session_user();
            Ok(Datum::Text(role_name(ex, oid)?))
        }
        SqlValueOp::CurrentCatalog => Ok(Datum::Text(ex.se().services.database_name())),
        SqlValueOp::CurrentSchema => {
            crate::temp::init_pending_namespace(ex.cx)?;
            let se = ex.se();
            let env = &se.env;
            for oid in &env.path().explicit {
                if let Some(ns) = env.snapshot().namespace(*oid) {
                    return Ok(Datum::Text(ns.name.clone()));
                }
            }
            Ok(Datum::Null)
        }
    }
}

fn role_name(ex: &Executor, oid: Oid) -> Result<String> {
    match ex.se().env.snapshot().role_name(oid) {
        Some(name) => Ok(name.to_string()),
        None => Err(PgError::internal(format!("role with OID {oid} does not exist"))),
    }
}

/// Evaluate a boolean expression to three-valued logic (`None` = NULL). A non-boolean result is
/// XX000 `expression of type X used as a qualification`.
pub fn eval_bool3(ex: &mut Executor, e: &BoundExpr, row: &[Datum]) -> Result<Option<bool>> {
    if let ExprKind::Bool(b) = &e.kind {
        return eval_connective(ex, b, row);
    }
    match eval(ex, e, row)? {
        Datum::Null => Ok(None),
        Datum::Bool(b) => Ok(Some(b)),
        _ => {
            let name = pgarbor_types::names::format_type(&ex.se().env, e.ty.oid, e.ty.typmod)?;
            Err(PgError::internal(format!("expression of type {name} used as a qualification")))
        }
    }
}

/// WHERE/ON/HAVING semantics: true only for TRUE (NULL and FALSE both reject).
pub fn eval_qual(ex: &mut Executor, e: &BoundExpr, row: &[Datum]) -> Result<bool> {
    Ok(qualifies(eval_bool3(ex, e, row)?))
}

/// `eval_qual` for an optional qualification (`None` = TRUE).
pub fn eval_opt_qual(ex: &mut Executor, e: &Option<BoundExpr>, row: &[Datum]) -> Result<bool> {
    match e {
        Some(q) => eval_qual(ex, q, row),
        None => Ok(true),
    }
}

/// Evaluate a list of expressions (projection) over one row.
pub fn eval_exprs(ex: &mut Executor, exprs: &[BoundExpr], row: &[Datum]) -> Result<Vec<Datum>> {
    let mut out = Vec::with_capacity(exprs.len());
    for e in exprs {
        out.push(eval(ex, e, row)?);
    }
    Ok(out)
}

/// Evaluate an expression that contains no sub-plans outside any plan (column defaults in DDL
/// paths, CHECK validation, index builds): creates a throw-away `Runtime` and `Executor` over `cx`.
/// Sub-plans inside the expression are XX000.
pub fn eval_standalone(cx: &mut ExecContext, e: &BoundExpr, row: &[Datum]) -> Result<Datum> {
    let mut rt = Runtime::default();
    let mut ex = Executor::new(&mut rt, cx);
    eval(&mut ex, e, row)
}

#[cfg(test)]
#[path = "eval_tests.rs"]
mod tests;
