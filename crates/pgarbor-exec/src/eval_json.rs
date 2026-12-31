//! SQL/JSON query functions, `JSON_TABLE`, `IS JSON` and the constructors (PG `ExecEvalJsonExpr`,
//! `ExecEvalJsonConstructor`, `nodeTableFuncscan.c` / `JsonTable*`).
use crate::json_casts::{self, JsonArgs};
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_sql::ir::{
    BoundExpr, ExprKind, IsJsonExpr, IsJsonKind, JsonBehavior, JsonCtorExpr, JsonCtorKind, JsonTableColumn, JsonTableExpr, JsonTableLevel,
    JsonWrapper, SqlJsonExpr, SqlJsonOp,
};
use pgarbor_types::text::encoding::{TextCodec, UTF8};
use pgarbor_types::cast::CastStep;
use pgarbor_types::json::parse::{self, JsonValue};
use pgarbor_types::json::Jsonb;
use pgarbor_types::jsonpath::datetime::{Dt, Zone};
use pgarbor_types::jsonpath::exec::{execute, execute_exists, Found};
use pgarbor_types::jsonpath::{self, Item, JsonPath, Vars};
use pgarbor_types::{oids, Datum, TypeEnv, TypeId};
use std::borrow::Cow;

use crate::eval::eval;
use crate::eval_call::with_func_ctx;
use crate::eval_cast::{check_domain_input, DomainCheckError};
use crate::runtime::Executor;

/// Evaluate `e` with `value` as the value of its `CaseTestValue`.
fn eval_with(ex: &mut Executor, e: &BoundExpr, value: Datum, row: &[Datum]) -> Result<Datum> {
    ex.rt.case_stack.push(value);
    let out = eval(ex, e, row);
    ex.rt.case_stack.pop();
    out
}

/// Evaluated `PASSING` values.
type Passing = Vec<(String, Item<'static>)>;

fn passing(ex: &mut Executor, list: &[(String, BoundExpr)], row: &[Datum]) -> Result<Passing> {
    let mut out = Vec::with_capacity(list.len());
    for (name, e) in list {
        let value = eval(ex, e, row)?;
        let env = ex.se().io_ctx().env;
        // PG JsonItemFromDatum takes text and varchar as strings; other string-category types
        // (character, name, domains over text) have no item.
        if !value.is_null()
            && pgarbor_types::registry::type_category(env, e.ty.oid) == b'S'
            && !matches!(e.ty.oid, oids::TEXT | oids::VARCHAR)
        {
            let name = pgarbor_types::names::display_name(env, e.ty.oid);
            return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("could not convert value of type {name} to jsonpath")));
        }
        let item = match &value {
            Datum::Null => Item::owned(Jsonb::Null),
            Datum::Bool(b) => Item::owned(Jsonb::Bool(*b)),
            Datum::Jsonb(j) => Item::owned(j.clone()),
            Datum::Json(s) => Item::owned(parse::parse_jsonb_in(ex.cx.se.io_ctx().env.database_text().encoding, ex.cx.se.io.max_stack_depth_kb, s)?),
            Datum::Text(s) => Item::owned(Jsonb::String(s.clone())),
            other => match Dt::from_datum(other)? {
                Some(dt) => Item::Datetime(dt),
                None => {
                    let number = match other {
                        Datum::Int2(v) => Some(i64::from(*v).to_string()),
                        Datum::Int4(v) => Some(i64::from(*v).to_string()),
                        Datum::Int8(v) => Some(v.to_string()),
                        Datum::Numeric(n) => Some(pgarbor_types::numeric::io::format_numeric(n)?),
                        Datum::Float4(v) => Some(v.to_string()),
                        Datum::Float8(v) => Some(v.to_string()),
                        _ => None,
                    };
                    match number {
                        Some(number) => Item::owned(Jsonb::Number(pgarbor_types::numeric::io::parse_numeric(&number)?)),
                        // Any other type passes as its `to_jsonb` value (PG `transformJsonPassingArgs` gives
                        // such an argument FORMAT JSON), so an array or a point is a JSON value too.
                        None => {
                            let args = std::slice::from_ref(other);
                            let converted = json_casts::convert_args(ex.cx, JsonArgs::Values, args, &[e.ty])?;
                            let other = converted.first().unwrap_or(other);
                            let json = with_func_ctx(&*ex.cx, &[], e.ty, |f| {
                                pgarbor_types::json::build::datum_to_jsonb(other, e.ty, f)
                            })?;
                            Item::owned(json)
                        }
                    }
                }
            },
        };
        out.push((name.clone(), item));
    }
    Ok(out)
}

fn path_of(value: &Datum) -> Result<JsonPath> {
    match value {
        Datum::Text(p) => jsonpath::parse(p),
        other => Err(PgError::internal(format!("jsonpath value expected, got {other:?}"))),
    }
}

/// Errors `ON ERROR` catches: data exceptions and constraint violations, not engine failures.
fn catchable(e: &PgError) -> bool {
    matches!(&e.sqlstate.code().get(..2), Some("22" | "23"))
}

/// The error of a jsonpath input that a coerced item fails to parse. PG `jsonpath_in` reports its syntax
/// errors softly (`ereturn` with the escontext of `json_populate_type`), so `ON ERROR` catches them too.
fn soft_jsonpath_input(e: &SqlJsonExpr, err: &PgError) -> bool {
    e.coerce_from.oid == oids::JSONPATH && err.sqlstate == SqlState::SYNTAX_ERROR
}

pub fn eval_sql_json(ex: &mut Executor, e: &SqlJsonExpr, _ty: TypeId, row: &[Datum]) -> Result<Datum> {
    let context = eval(ex, &e.context, row)?;
    let path = eval(ex, &e.path, row)?;
    ex.rt.domain_check_raised = false;
    if context.is_null() || path.is_null() {
        // PG `ExecEvalJsonExprPath`: the NULL is still coerced to the returning type, so that a domain's
        // constraints apply to it, and what they refuse is handled by `ON ERROR`.
        let result = finish(ex, e, Datum::Null, row);
        return handle_error(ex, e, result, row);
    }
    let Datum::Jsonb(context) = context else {
        return Err(PgError::internal("SQL/JSON context item is not jsonb"));
    };
    let path = path_of(&path)?;
    let vars = passing(ex, &e.passing, row)?;
    check_exists_type(ex, e)?;
    apply(ex, e, &context, &path, &vars, row)
}

/// An `EXISTS` column of a type other than boolean or integer must be able to hold the `ON ERROR`
/// value, which PG converts before it runs anything.
fn check_exists_type(ex: &mut Executor, e: &SqlJsonExpr) -> Result<()> {
    if e.op != SqlJsonOp::Exists || matches!(e.coerce_from.oid, oids::BOOL | oids::INT4) {
        return Ok(());
    }
    let value = match e.on_error {
        None | Some(JsonBehavior::False) => "false",
        Some(JsonBehavior::True) => "true",
        _ => return Ok(()),
    };
    coerce_text(ex, e, value, &[]).map(drop).map_err(|err| {
        if !catchable(&err) {
            return err;
        }
        PgError::new(
            SqlState(*b"42804"),
            format!("could not coerce ON ERROR expression ({}) to the RETURNING type", value.to_ascii_uppercase()),
        )
        .with_detail(err.into_inner().message)
    })
}

fn apply(
    ex: &mut Executor,
    e: &SqlJsonExpr,
    context: &Jsonb,
    path: &JsonPath,
    vars: &Passing,
    row: &[Datum],
) -> Result<Datum> {
    let raise = matches!(e.on_error, Some(JsonBehavior::Error));
    let mut warnings = Vec::new();
    let selected = {
        let vars = Vars { named: vars.clone() };
        let ctype = ex.se().io_ctx().env.database_text().ctype;
        let zone = Zone { io: &ex.cx.se.io, use_tz: false, ctype };
        let evaluate = if e.op == SqlJsonOp::Exists { execute_exists } else { execute };
        let encoding = ex.se().io_ctx().env.database_text().encoding;
        evaluate(path, Item::Json(Cow::Borrowed(context)), &vars, zone, encoding, !raise).and_then(|mut found| {
            warnings.append(&mut found.warnings);
            select(e, path.strict, found)
        })
    };
    for warning in warnings {
        ex.cx.notice(warning);
    }
    let result = match selected {
        Ok(Selected::Value(item)) => coerce_item(ex, e, item, row),
        Ok(Selected::Exists(found)) => coerce_bool(ex, e, found, row),
        Ok(Selected::Empty) => return on_empty(ex, e, row),
        Ok(Selected::Suppressed) => return on_behavior(ex, e, false, &e.on_error, None, row),
        Err(err) => Err(err),
    };
    handle_error(ex, e, result, row)
}

/// `ON ERROR` for a soft error of the conversion to the returning type. What a domain's CHECK expression
/// raised itself is not one: PG's error-save context holds only the violations of the constraints.
fn handle_error(ex: &mut Executor, e: &SqlJsonExpr, result: Result<Datum>, row: &[Datum]) -> Result<Datum> {
    let raise = matches!(e.on_error, Some(JsonBehavior::Error));
    match result {
        Err(err) if !raise && !ex.rt.domain_check_raised && (catchable(&err) || soft_jsonpath_input(e, &err)) => {
            on_behavior(ex, e, false, &e.on_error, Some(err), row)
        }
        other => other,
    }
}

enum Selected {
    Value(Option<Item<'static>>),
    Exists(bool),
    Empty,
    Suppressed,
}

fn select(e: &SqlJsonExpr, strict: bool, found: Found) -> Result<Selected> {
    let owned = |item: &Item| -> Item<'static> {
        match item {
            Item::Json(j) => Item::owned(j.as_ref().clone()),
            Item::Datetime(d) => Item::Datetime(*d),
        }
    };
    if e.op == SqlJsonOp::Exists {
        // Lax mode stops at the first item, so a later error does not count.
        return Ok(if found.suppressed && (strict || found.items.is_empty()) {
            Selected::Suppressed
        } else {
            Selected::Exists(!found.items.is_empty())
        });
    }
    if found.suppressed {
        return Ok(Selected::Suppressed);
    }
    let items = &found.items;
    if items.is_empty() {
        return Ok(Selected::Empty);
    }
    let of_column = e.column.as_ref().map(|c| format!(" for column \"{c}\"")).unwrap_or_default();
    let many = items.len() > 1;
    if e.op == SqlJsonOp::Query {
        let wrap = match e.wrapper {
            JsonWrapper::None => false,
            JsonWrapper::Conditional => many,
            JsonWrapper::Unconditional => true,
        };
        if wrap {
            let array = items.iter().map(Item::to_jsonb).collect::<Result<Vec<_>>>()?;
            return Ok(Selected::Value(Some(Item::owned(Jsonb::Array(array)))));
        }
        if many {
            // PG jsonpath_exec.c: a named column (JSON_TABLE) gets its own wording.
            let message = match &e.column {
                Some(c) => format!("JSON path expression for column \"{c}\" must return single item when no wrapper is requested"),
                None => "JSON path expression in JSON_QUERY must return single item when no wrapper is requested".to_string(),
            };
            return Err(PgError::new(SqlState(*b"22034"), message)
            .with_hint("Use the WITH WRAPPER clause to wrap SQL/JSON items into an array."));
        }
        return Ok(Selected::Value(items.first().map(owned)));
    }
    let single = |code: &[u8; 5]| {
        PgError::new(SqlState(*code), format!("JSON path expression in JSON_VALUE must return single scalar item{of_column}"))
    };
    if many {
        return Err(single(b"22034"));
    }
    match items.first() {
        Some(Item::Json(j)) if matches!(j.as_ref(), Jsonb::Array(_) | Jsonb::Object(_)) => Err(single(b"2203F")),
        Some(Item::Json(j)) if **j == Jsonb::Null => Ok(Selected::Value(None)),
        item => Ok(Selected::Value(item.map(owned))),
    }
}

/// Run the coercion expression over an input value of type `e.coerce_from`.
fn finish(ex: &mut Executor, e: &SqlJsonExpr, value: Datum, row: &[Datum]) -> Result<Datum> {
    let Some(c) = &e.coercion else { return Ok(value) };
    let ExprKind::CoerceToDomain(domain) = &c.kind else { return eval_with(ex, c, value, row) };
    let value = eval_with(ex, &domain.arg, value, row)?;
    check_domains(ex, c.ty, value)
}

/// `value`, which must satisfy every domain in `ty` (PG `domain_check`).
fn check_domains(ex: &mut Executor, ty: TypeId, value: Datum) -> Result<Datum> {
    match check_domain_input(ex, ty, &value) {
        Ok(()) => Ok(value),
        Err(DomainCheckError::Soft(err)) => Err(err),
        Err(DomainCheckError::Hard(err)) => {
            ex.rt.domain_check_raised = true;
            Err(err)
        }
    }
}

/// Text input of the returning type's base type, then its typmod and domain checks.
fn coerce_text(ex: &mut Executor, e: &SqlJsonExpr, text: &str, row: &[Datum]) -> Result<Datum> {
    let value = match e.coerce_from.oid {
        oids::TEXT => Datum::Text(text.to_string()),
        _ => pgarbor_types::io::input(&ex.cx.se.io_ctx(), e.coerce_from, text)?,
    };
    finish(ex, e, value, row)
}

fn coerce_item(ex: &mut Executor, e: &SqlJsonExpr, item: Option<Item>, row: &[Datum]) -> Result<Datum> {
    let Some(item) = item else {
        return finish(ex, e, Datum::Null, row);
    };
    let target = e.coerce_from.oid;
    if target == oids::JSONB && e.omit_quotes {
        // The unquoted string is the text of the result, read by the jsonb input function.
        if let Item::Json(j) = &item
            && let Jsonb::String(s) = j.as_ref() {
                return coerce_text(ex, e, s, row);
            }
    }
    if target == oids::JSONB {
        return finish(ex, e, Datum::Jsonb(item.to_jsonb()?), row);
    }
    let text = match &item {
        // A datetime item reaches a non-JSON target as its own type's output (session DateStyle and zone).
        Item::Datetime(d) => {
            let (datum, ty) = d.datum();
            pgarbor_types::io::output(&ex.cx.se.io_ctx(), ty, &datum)?
        }
        Item::Json(j) => match j.as_ref() {
            Jsonb::String(s) if e.op == SqlJsonOp::Value || e.omit_quotes => s.clone(),
            Jsonb::Bool(b) if e.op == SqlJsonOp::Value && e.json_coercion => String::from(if *b { "true" } else { "false" }),
            Jsonb::Bool(b) if e.op == SqlJsonOp::Value => String::from(if *b { "t" } else { "f" }),
            other => {
                let structured = matches!(other, Jsonb::Array(_) | Jsonb::Object(_) | Jsonb::String(_));
                let env: &dyn TypeEnv = &ex.cx.se.env;
                let populated = env.composite_fields(target).is_some()
                    || pgarbor_types::registry::is_array_type(env, target);
                let text = pgarbor_types::json::io::format_jsonb(other)?;
                // `JSON_QUERY` builds a composite or array from the item, whatever the item is.
                let query = e.op == SqlJsonOp::Query && !e.omit_quotes;
                if structured && populated && (query || !matches!(other, Jsonb::String(_))) {
                    let value = with_func_ctx(&*ex.cx, &[], e.coerce_from, |f| {
                        pgarbor_types::json::srf::populate_value(f, e.coerce_from, &text)
                    })?;
                    // PG `populate_record_field` ends in `domain_check`, for fields and elements too.
                    let value = check_domains(ex, e.coerce_from, value)?;
                    return finish(ex, e, value, row);
                }
                text
            }
        },
    };
    coerce_text(ex, e, &text, row)
}

fn coerce_bool(ex: &mut Executor, e: &SqlJsonExpr, value: bool, row: &[Datum]) -> Result<Datum> {
    match e.coerce_from.oid {
        oids::BOOL => finish(ex, e, Datum::Bool(value), row),
        oids::INT4 => finish(ex, e, Datum::Int4(i32::from(value)), row),
        _ => coerce_text(ex, e, if value { "true" } else { "false" }, row),
    }
}

fn no_item(e: &SqlJsonExpr) -> PgError {
    let of_column = e.column.as_ref().map(|c| format!(" of column \"{c}\"")).unwrap_or_default();
    PgError::new(SqlState(*b"22035"), format!("no SQL/JSON item found for specified path{of_column}"))
}

fn on_empty(ex: &mut Executor, e: &SqlJsonExpr, row: &[Datum]) -> Result<Datum> {
    match &e.on_empty {
        Some(JsonBehavior::Error) => Err(no_item(e)),
        Some(behavior) => on_behavior(ex, e, true, &Some(behavior.clone()), None, row),
        None => on_behavior(ex, e, true, &Some(JsonBehavior::Null), None, row),
    }
}

/// The value of an `ON EMPTY` / `ON ERROR` behavior. `cause` is the error being handled.
fn on_behavior(
    ex: &mut Executor,
    e: &SqlJsonExpr,
    empty: bool,
    behavior: &Option<JsonBehavior>,
    cause: Option<PgError>,
    row: &[Datum],
) -> Result<Datum> {
    // An empty container becomes the returning type the same way a matched one does.
    let container = |ex: &mut Executor, j: Jsonb| coerce_item(ex, e, Some(Item::Json(Cow::Owned(j))), row);
    let value = match behavior {
        None if e.op == SqlJsonOp::Exists => coerce_bool(ex, e, false, row),
        None | Some(JsonBehavior::Null) => finish(ex, e, Datum::Null, row),
        Some(JsonBehavior::Error) => Err(cause.unwrap_or_else(|| no_item(e))),
        Some(JsonBehavior::True) => coerce_bool(ex, e, true, row),
        Some(JsonBehavior::False) => coerce_bool(ex, e, false, row),
        Some(JsonBehavior::Unknown) => finish(ex, e, Datum::Null, row),
        Some(JsonBehavior::EmptyArray) => container(ex, Jsonb::Array(Vec::new())),
        Some(JsonBehavior::EmptyObject) => container(ex, Jsonb::Object(Vec::new())),
        Some(JsonBehavior::Default(d)) => return default_value(ex, e, empty, d, row),
    };
    // A constant behavior value the returning type cannot hold names the clause.
    let written = match behavior {
        // An EXISTS column's default ON ERROR / ON EMPTY is FALSE (PG `transformJsonBehavior`).
        None if e.op == SqlJsonOp::Exists => "FALSE",
        Some(JsonBehavior::Null) | None => "NULL",
        Some(JsonBehavior::True) => "TRUE",
        Some(JsonBehavior::False) => "FALSE",
        Some(JsonBehavior::Unknown) => "UNKNOWN",
        Some(JsonBehavior::EmptyArray) => "EMPTY ARRAY",
        Some(JsonBehavior::EmptyObject) => "EMPTY OBJECT",
        _ => return value,
    };
    if ex.rt.domain_check_raised {
        return value;
    }
    value.map_err(|err| coercion_error(err, empty, written))
}

/// A DEFAULT behavior value is evaluated, then coerced to the returning type (its coercion node is the top
/// of the bound expression). A coercion failure there names the clause, as PG `ExecEvalJsonCoercionFinish` does.
fn default_value(ex: &mut Executor, e: &SqlJsonExpr, empty: bool, d: &BoundExpr, row: &[Datum]) -> Result<Datum> {
    // A JSON default reaches a scalar returning type as a matched item does (PG coerces the JSON value),
    // not as the text of a cast.
    if let ExprKind::Cast(c) = &d.kind
        && matches!(c.arg.ty.oid, oids::JSON | oids::JSONB)
        && !matches!(d.ty.oid, oids::JSON | oids::JSONB)
    {
        let json = match eval(ex, &c.arg, row)? {
            Datum::Jsonb(j) => j,
            Datum::Json(s) => parse::parse_jsonb_in(ex.cx.se.io_ctx().env.database_text().encoding, ex.cx.se.io.max_stack_depth_kb, &s)?,
            _ => return finish(ex, e, Datum::Null, row),
        };
        // A JSON default that is a boolean reads `true` or `false` in a string result, where a matched item
        // reads as the SQL boolean does.
        let env: &dyn pgarbor_types::TypeEnv = &ex.cx.se.env;
        let base = pgarbor_types::registry::base_type(env, d.ty.oid);
        let json = match json {
            pgarbor_types::json::Jsonb::Bool(b)
                if e.op == pgarbor_sql::ir::SqlJsonOp::Value && pgarbor_types::registry::type_category(env, base) == b'S' =>
            {
                pgarbor_types::json::Jsonb::String(b.to_string())
            }
            other => other,
        };
        return coerce_item(ex, e, Some(Item::Json(Cow::Owned(json))), row).map_err(|err| coercion_error(err, empty, "DEFAULT"));
    }
    // With ERROR ON ERROR nothing here is a soft error.
    if matches!(e.on_error, Some(JsonBehavior::Error)) {
        return eval(ex, d, row);
    }
    eval_soft_default(ex, d, row).map_err(|(err, soft)| if soft { coercion_error(err, empty, "DEFAULT") } else { err })
}

/// Evaluate a DEFAULT behavior value the way PG does with an error-save context: the input function of
/// a conversion and a domain's checks, at any level of the coercions on top of the value, report their
/// errors softly; a function that raises does not. The flag of an error says which of the two it is.
fn eval_soft_default(ex: &mut Executor, d: &BoundExpr, row: &[Datum]) -> std::result::Result<Datum, (PgError, bool)> {
    let arg = match &d.kind {
        ExprKind::Cast(c) => &c.arg,
        ExprKind::CoerceToDomain(c) => &c.arg,
        // PG compiles the arguments of a function under the same error-save context, so a soft error in an
        // argument is saved while the function's own errors stay hard. Every argument is evaluated, as PG does.
        ExprKind::FuncCall(_) | ExprKind::Op(_) => {
            let mut node = d.clone();
            let mut failure = None;
            node.for_each_child_mut(&mut |child| {
                if failure.is_some() {
                    return;
                }
                match eval_soft_default(ex, child, row) {
                    Ok(value) => child.kind = ExprKind::Const(value),
                    Err(err) => failure = Some(err),
                }
            });
            if let Some(err) = failure {
                return Err(err);
            }
            return eval(ex, &node, row).map_err(|err| (err, false));
        }
        _ => return eval(ex, d, row).map_err(|err| (err, false)),
    };
    let value = eval_soft_default(ex, arg, row)?;
    if matches!(d.kind, ExprKind::CoerceToDomain(_)) {
        return check_domains(ex, d.ty, value).map_err(|err| (err, !ex.rt.domain_check_raised));
    }
    let mut node = d.clone();
    let soft = match &mut node.kind {
        ExprKind::Cast(c) => {
            // PG converts a constant through an immutable input function while planning: a hard error.
            let folded = matches!(c.arg.kind, ExprKind::Const(_)) && immutable_input(&ex.cx.se.env, d.ty.oid);
            c.arg.kind = ExprKind::Const(value);
            let via_io = c.plan.steps.iter().any(|step| matches!(step, CastStep::ViaIo { .. }));
            // PG coerces a boolean default at run time (`json_populate_type`) unless the type is integer.
            let boolean = c.arg.ty.oid == oids::BOOL
                && pgarbor_types::registry::base_type(&ex.cx.se.env, d.ty.oid) != oids::INT4;
            boolean || (via_io && !folded)
        }
        _ => false,
    };
    eval(ex, &node, row).map_err(|err| {
        let soft = soft || (matches!(d.kind, ExprKind::Cast(_)) && err.sqlstate == SqlState::CHECK_VIOLATION);
        (err, soft)
    })
}

/// Whether the input function of `ty` is immutable, among the types a JSON value is commonly read as.
fn immutable_input(env: &dyn TypeEnv, ty: u32) -> bool {
    matches!(
        pgarbor_types::registry::base_type(env, ty),
        oids::BOOL | oids::INT2 | oids::INT4 | oids::INT8 | oids::FLOAT4 | oids::FLOAT8 | oids::NUMERIC
            | oids::TEXT | oids::VARCHAR | oids::JSON | oids::JSONB | oids::UUID | oids::BYTEA
    )
}

/// A bound expression that is the NULL constant (possibly under a cast).
/// The error of a behavior value that does not coerce to the returning type.
fn coercion_error(err: PgError, empty: bool, written: &str) -> PgError {
    if !catchable(&err) {
        return err;
    }
    let clause = if empty { "ON EMPTY" } else { "ON ERROR" };
    PgError::new(SqlState(*b"42804"), format!("could not coerce {clause} expression ({written}) to the RETURNING type"))
        .with_detail(err.into_inner().message)
}

#[path = "eval_json_ctor.rs"]
mod eval_json_ctor;
pub use eval_json_ctor::{eval_is_json, eval_json_ctor, json_table_rows};
