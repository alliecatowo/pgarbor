//! SQL/JSON query functions, `JSON_TABLE` and `IS JSON` (PG `transformJsonFuncExpr`,
//! `parse_jsontable.c`, `transformJsonIsPredicate`). The calls arrive as rewritten by
//! `parser_sqljson`.
use std::collections::HashSet;

use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_types::catalog_data::CastContext;
use pgarbor_types::json::parse::parse_jsonb;
use pgarbor_types::json::Jsonb;
use pgarbor_types::registry::{base_type_and_typmod, is_array_type};
use pgarbor_types::{jsonpath, oids, Datum, TypeEnv, TypeId};
use sqlparser::ast::{Expr, Function, FunctionArg, FunctionArgExpr, FunctionArguments, ObjectNamePart, Value};

use super::coerce;
use super::context::{Binder, BoundArg, ExprCtx};
use super::expr::bind_arg;
use super::types;
use crate::diag;
use crate::ir::{
    BoundExpr, CoercionForm, ExprKind, IsJsonExpr, IsJsonKind, JsonBehavior, JsonCtorExpr, JsonCtorKind, JsonTableColumn,
    JsonTableExpr, JsonTableLevel, JsonWrapper, RangeColumn, SqlJsonExpr, SqlJsonOp,
};
use crate::parser_sqljson::{IS_JSON_MARKER, SQLJSON_MARKER};

/// The description and arguments of a rewritten call.
struct Call<'a> {
    spec: Jsonb,
    args: Vec<&'a Expr>,
}

fn broken() -> PgError {
    PgError::internal("malformed SQL/JSON call")
}

fn text<'j>(j: &'j Jsonb, key: &str) -> Option<&'j str> {
    match j.get_key(key) {
        Some(Jsonb::String(s)) => Some(s),
        _ => None,
    }
}

fn number(j: &Jsonb, key: &str) -> Option<u32> {
    match j.get_key(key) {
        Some(Jsonb::Number(n)) => pgarbor_types::numeric::funcs::to_i32(n).ok().and_then(|v| u32::try_from(v).ok()),
        _ => None,
    }
}

fn list<'j>(j: &'j Jsonb, key: &str) -> &'j [Jsonb] {
    match j.get_key(key) {
        Some(Jsonb::Array(a)) => a,
        _ => &[],
    }
}

fn at(e: PgError, pos: Option<u32>) -> PgError {
    diag::with_position(e, pos.filter(|&p| p > 0))
}

/// PG `transformJsonBehavior`: a DEFAULT expression must have the collation that the RETURNING type gives the
/// JSON result (42P21 `collation of DEFAULT expression conflicts with RETURNING clause`, detail `"x" versus "y"`).
fn check_default_collation(b: &Binder, value: &BoundExpr, returning: TypeId, pos: Option<u32>) -> Result<()> {
    let target = TypeEnv::type_info(b.env, returning.oid).map_or(0, |t| t.collation);
    // A `COLLATE` that orders as the default stays on its own node only.
    let got = match (&value.kind, value.collation) {
        (ExprKind::Collate(c), _) => c.collation,
        (_, 0) => TypeEnv::type_info(b.env, value.ty.oid).map_or(0, |t| t.collation),
        (_, c) => c,
    };
    if target == 0 || got == 0 || got == target {
        return Ok(());
    }
    let name = |c: u32| b.env.collation_info(c).map_or_else(String::new, |info| info.name);
    let err = PgError::new(SqlState::COLLATION_MISMATCH, "collation of DEFAULT expression conflicts with RETURNING clause")
        .with_detail(format!("\"{}\" versus \"{}\"", name(got), name(target)));
    Err(at(err, pos))
}

impl<'a> Call<'a> {
    fn of(f: &'a Function) -> Result<Option<Call<'a>>> {
        let [ObjectNamePart::Identifier(id)] = f.name.0.as_slice() else { return Ok(None) };
        if id.quote_style != Some('"') || id.value != SQLJSON_MARKER {
            return Ok(None);
        }
        let FunctionArguments::List(list) = &f.args else { return Err(broken()) };
        Call::from_args(&list.args).map(Some)
    }

    fn from_args(list: &'a [FunctionArg]) -> Result<Call<'a>> {
        let mut args = Vec::with_capacity(list.len());
        for a in list {
            let FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) = a else { return Err(broken()) };
            args.push(e);
        }
        if args.is_empty() {
            return Err(broken());
        }
        let Expr::Value(v) = args.remove(0) else { return Err(broken()) };
        let Value::SingleQuotedString(spec) = &v.value else { return Err(broken()) };
        Ok(Call { spec: parse_jsonb(spec)?, args })
    }

    fn expr(&self, index: Option<u32>) -> Result<&'a Expr> {
        index.and_then(|i| self.args.get(i as usize)).copied().ok_or_else(broken)
    }

    /// The type of a `CAST(NULL AS t)` argument.
    fn returning(&self, b: &mut Binder, index: Option<u32>) -> Result<TypeId> {
        let Expr::Cast { data_type, .. } = self.expr(index)? else { return Err(broken()) };
        let pos = None;
        let name = data_type.to_string().to_ascii_lowercase();
        if matches!(name.as_str(), "record" | "anyarray" | "anyelement") {
            return Err(at(pseudo_returning(), None));
        }
        let ty = types::resolve_data_type(b, data_type, pos)?.id;
        if types::is_pseudo_type(ty.oid) {
            return Err(pseudo_returning());
        }
        Ok(ty)
    }
}

fn pseudo_returning() -> PgError {
    PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "returning pseudo-types is not supported in SQL/JSON functions")
}

/// PG `ValidJsonBehaviorDefaultExpr` and the two checks after it: a DEFAULT is a constant, a function or an
/// operator (under casts and domain checks), with no column reference and no set.
fn check_default_expr(e: &BoundExpr, pos: Option<u32>) -> Result<()> {
    fn valid_shape(e: &BoundExpr) -> bool {
        match &e.kind {
            ExprKind::Const(_) | ExprKind::FuncCall(_) | ExprKind::Op(_) => true,
            ExprKind::Cast(c) => valid_shape(&c.arg),
            ExprKind::CoerceToDomain(c) => valid_shape(&c.arg),
            ExprKind::Collate(c) => valid_shape(&c.arg),
            _ => false,
        }
    }
    let data = |msg: &str| at(PgError::new(SqlState(*b"42804"), msg), pos);
    if !valid_shape(e) {
        return Err(data("can only specify a constant, non-aggregate function, or operator expression for DEFAULT"));
    }
    if e.any(&mut |x| matches!(x.kind, ExprKind::Column(_))) {
        return Err(data("DEFAULT expression must not contain column references"));
    }
    if e.contains_srf() {
        return Err(data("DEFAULT expression must not return a set"));
    }
    Ok(())
}

fn is_string(env: &dyn TypeEnv, oid: u32) -> bool {
    let base = base_type_and_typmod(env, oid, -1).0;
    pgarbor_types::registry::type_category(env, base) == b'S'
}

/// The context item, as `jsonb`.
fn context_item(b: &mut Binder, e: &Expr, ec: ExprCtx) -> Result<BoundExpr> {
    let arg = bind_arg(b, e, ec)?;
    let ty = arg.ty();
    // An unknown literal stays text, so that malformed input is reported when the query runs.
    let arg = BoundArg::new(coerce::resolve_unknown_output(b, &arg)?, arg.pos);
    let ty = if ty.oid == oids::UNKNOWN { arg.ty() } else { ty };
    let base = base_type_and_typmod(b.env, ty.oid, -1).0;
    if base != oids::JSONB && base != oids::JSON && !is_string(b.env, ty.oid) {
        return Err(at(diag::cannot_cast(&b.type_name(ty), "jsonb", None), arg.pos));
    }
    coerce::coerce_strict(b, &arg, TypeId::of(oids::JSONB), CastContext::Explicit, CoercionForm::Implicit)
}

fn path_item(b: &mut Binder, e: &Expr, ec: ExprCtx) -> Result<BoundExpr> {
    let arg = bind_arg(b, e, ec)?;
    let ty = arg.ty();
    if !arg.is_unknown() && ty.oid != oids::JSONPATH && !is_string(b.env, ty.oid) {
        let msg = format!("JSON path expression must be of type jsonpath, not of type {}", b.type_name(ty));
        return Err(at(PgError::new(SqlState(*b"42804"), msg), arg.pos));
    }
    coerce::coerce_strict(b, &arg, TypeId::of(oids::JSONPATH), CastContext::Explicit, CoercionForm::Implicit)
}

/// A `PASSING` value: a type that jsonpath has no item for is passed as its JSON (PG
/// `transformJsonValueExpr` with `isarg`).
/// A PASSING value binds as it is. PostgreSQL's `transformJsonValueExpr` leaves it unconverted for
/// the executor (`eval_json::passing`), which makes the jsonpath item: text is a string, a native
/// type its own item, and any other type its `to_jsonb` value.
fn passing_value(b: &mut Binder, e: &sqlparser::ast::Expr, ec: ExprCtx) -> Result<BoundArg> {
    bind_arg(b, e, ec)
}

fn passing(b: &mut Binder, call: &Call, spec: &Jsonb, ec: ExprCtx) -> Result<Vec<(String, BoundExpr)>> {
    let mut out = Vec::new();
    for p in list(spec, "passing") {
        let arg = passing_value(b, call.expr(number(p, "arg"))?, ec)?;
        let mut value = coerce::resolve_unknown_output(b, &arg)?;
        // PG casts a `json` value to `jsonb` here, without writing the cast back into stored text.
        if value.ty.oid == oids::JSON {
            let value_arg = BoundArg::new(value, arg.pos);
            value = coerce::coerce_strict(b, &value_arg, TypeId::of(oids::JSONB), CastContext::Explicit, CoercionForm::Implicit)?;
        }
        out.push((text(p, "name").ok_or_else(broken)?.to_string(), value));
    }
    Ok(out)
}

/// The coercion from the selected item to the returning type: see [`SqlJsonExpr::coercion`].
fn coercion(b: &mut Binder, returning: TypeId) -> Result<(TypeId, Option<BoundExpr>)> {
    let env: &dyn TypeEnv = b.env;
    let base = base_type_and_typmod(env, returning.oid, -1).0;
    let from = match base {
        oids::JSON | oids::JSONB => TypeId::of(oids::JSONB),
        _ => TypeId::of(base),
    };
    if from == returning {
        return Ok((from, None));
    }
    let input = BoundArg::new(BoundExpr::new(ExprKind::CaseTestValue, from), None);
    let converted = match coerce::try_coerce(b, &input, returning, CastContext::Assignment, CoercionForm::Implicit)? {
        Some(e) => e,
        None => coerce::coerce_strict(b, &input, returning, CastContext::Explicit, CoercionForm::Implicit)?,
    };
    Ok((from, Some(converted)))
}

/// PG `use_json_coercion` for a `JSON_VALUE` result: a domain with checks is coerced from the item's JSON value.
fn json_coercion(b: &Binder, op: SqlJsonOp, returning: TypeId) -> bool {
    op == SqlJsonOp::Value
        && pgarbor_types::registry::type_info(b.env, returning.oid).is_ok_and(|t| t.is_domain())
        && super::ddl_alter::domain_has_constraints(b, returning.oid)
}

/// The location PG reports for a DEFAULT expression: a sub-select is at its opening parenthesis (its SubLink
/// location), and a cast, collation or parenthesized expression is located where its operand is.
fn default_location(b: &Binder, src: &Expr) -> Option<u32> {
    match src {
        Expr::Subquery(q) => super::expr_sublink::open_paren_pos(b, b.pos(&**q)),
        Expr::Cast { expr, .. } | Expr::Collate { expr, .. } | Expr::Nested(expr) => default_location(b, expr),
        _ => None,
    }
}

struct BehaviorCtx<'a> {
    op: SqlJsonOp,
    column: Option<&'a str>,
    returning: TypeId,
}

/// Read `empty` / `error` and check that the function (or column kind) allows them.
fn behavior(
    b: &mut Binder,
    call: &Call,
    spec: &Jsonb,
    target: &str,
    ctx: BehaviorCtx<'_>,
    ec: ExprCtx,
) -> Result<Option<JsonBehavior>> {
    let BehaviorCtx { op, column, returning } = ctx;
    let Some(item) = spec.get_key(target) else { return Ok(None) };
    let pos = number(item, "at");
    let kind = text(item, "b").ok_or_else(broken)?;
    let parsed = match (kind, op) {
        ("error", _) => Some(JsonBehavior::Error),
        ("null", SqlJsonOp::Value | SqlJsonOp::Query) => Some(JsonBehavior::Null),
        ("true", SqlJsonOp::Exists) => Some(JsonBehavior::True),
        ("false", SqlJsonOp::Exists) => Some(JsonBehavior::False),
        ("unknown", SqlJsonOp::Exists) => Some(JsonBehavior::Unknown),
        ("empty" | "empty_array", SqlJsonOp::Query) => Some(JsonBehavior::EmptyArray),
        ("empty_object", SqlJsonOp::Query) => Some(JsonBehavior::EmptyObject),
        ("default", SqlJsonOp::Value | SqlJsonOp::Query) => {
            let src = call.expr(number(item, "arg"))?;
            let arg = bind_arg(b, src, ec)?;
            let pos = default_location(b, src).or(arg.pos);
            check_default_expr(&arg.expr, pos)?;
            // PG `transformJsonBehavior`: a string or bit target takes an assignment cast, any other an explicit one.
            let env: &dyn TypeEnv = b.env;
            let base = base_type_and_typmod(env, returning.oid, -1).0;
            let context = if is_string(env, base) || matches!(base, oids::BIT | oids::VARBIT) {
                CastContext::Assignment
            } else {
                CastContext::Explicit
            };
            // PG 18.6 turns a boolean DEFAULT of a string result, whatever it says, into the jsonb `false`.
            let arg = if arg.ty().oid == oids::BOOL && is_string(env, base) && !arg.expr.as_const().is_some_and(Datum::is_null) {
                let jsonb = Datum::Jsonb(pgarbor_types::json::Jsonb::Bool(false));
                BoundArg::new(BoundExpr::constant(jsonb, TypeId::of(oids::JSONB)), arg.pos)
            } else {
                arg
            };
            // The cast PG adds here is an explicit one, so the stored definition shows it. What it coerces at
            // run time (a jsonb, a null, a boolean for other than integer) has none.
            let at_run_time = arg.ty().oid == oids::JSONB
                || arg.expr.as_const().is_some_and(Datum::is_null)
                || (arg.ty().oid == oids::BOOL && base != oids::INT4);
            let form = if at_run_time { CoercionForm::Implicit } else { CoercionForm::Explicit };
            let value = match coerce::try_coerce(b, &arg, returning, context, form)? {
                Some(v) => v,
                // A jsonb value is coerced at run time (`json_populate_type`), so it is not refused here.
                None if arg.ty().oid == oids::JSONB => {
                    let plan = pgarbor_types::cast::CastPlan { from: arg.ty(), to: returning, context: CastContext::Explicit, steps: Vec::new() };
                    coerce::make_cast_node(arg.expr.clone(), plan, CoercionForm::Implicit)
                }
                None => {
                    let msg = format!("cannot cast behavior expression of type {} to {}", b.type_name(arg.ty()), b.type_name(returning));
                    let hint = format!("You will need to explicitly cast the expression to type {}.", b.type_name(returning));
                    return Err(at(PgError::new(SqlState(*b"42846"), msg).with_hint(hint), arg.pos));
                }
            };
            // Of the expression as written: the coercion gives it the collation of the target.
            check_default_collation(b, &arg.expr, returning, arg.pos)?;
            Some(JsonBehavior::Default(Box::new(value)))
        }
        _ => None,
    };
    if op == SqlJsonOp::Exists && target == "empty" {
        return Err(at(PgError::syntax("syntax error at or near \"ON\"", None), pos));
    }
    if let Some(p) = parsed {
        return Ok(Some(p));
    }
    let clause = if target == "empty" { "ON EMPTY" } else { "ON ERROR" };
    let (of_column, subject) = match column {
        Some(c) => {
            let kind = match op {
                SqlJsonOp::Exists => "EXISTS columns",
                SqlJsonOp::Query => "formatted columns",
                SqlJsonOp::Value => "scalar columns",
            };
            (format!(" for column \"{c}\""), kind.to_string())
        }
        None => {
            let name = match op {
                SqlJsonOp::Exists => "JSON_EXISTS()",
                SqlJsonOp::Query => "JSON_QUERY()",
                SqlJsonOp::Value => "JSON_VALUE()",
            };
            (String::new(), name.to_string())
        }
    };
    let allowed = match op {
        SqlJsonOp::Exists => "ERROR, TRUE, FALSE, or UNKNOWN is",
        SqlJsonOp::Query => "ERROR, NULL, EMPTY ARRAY, EMPTY OBJECT, or DEFAULT expression is",
        SqlJsonOp::Value => "ERROR, NULL, or DEFAULT expression is",
    };
    let e = PgError::syntax(format!("invalid {clause} behavior{of_column}"), None)
        .with_detail(format!("Only {allowed} allowed in {clause} for {subject}."));
    Err(at(e, pos))
}

fn wrapper(spec: &Jsonb) -> JsonWrapper {
    match text(spec, "wrapper") {
        Some("cond") => JsonWrapper::Conditional,
        Some("uncond") => JsonWrapper::Unconditional,
        _ => JsonWrapper::None,
    }
}

/// The output column name of a rewritten call (PG `FigureColname`), `None` for other functions.
pub(super) fn column_name(f: &Function) -> Option<String> {
    let [ObjectNamePart::Identifier(id)] = f.name.0.as_slice() else { return None };
    if id.value == crate::parser_sqljson::JSON_CTOR_UNIQUE_MARKER {
        return Some("json".to_string());
    }
    if let Some((name, _)) = id.value.split_once(crate::parser_sqljson::OUTPUT_FORMAT_MARKER).filter(|(n, _)| !n.is_empty()) {
        return Some(name.trim_end_matches(crate::parser::JSON_UNIQUE_KEYS_MARKER).to_ascii_lowercase());
    }
    let call = Call::of(f).ok()??;
    let name = text(&call.spec, "fn")?.to_ascii_lowercase();
    Some(name.strip_suffix("_query").filter(|n| *n == "json_array").map_or(name.clone(), str::to_string))
}

/// A rewritten SQL/JSON call in expression position, or `None` for any other function.
pub(super) fn bind_call(b: &mut Binder, f: &Function, ec: ExprCtx) -> Result<Option<BoundExpr>> {
    let Some(call) = Call::of(f)? else { return Ok(None) };
    let spec = &call.spec;
    let func = text(spec, "fn").ok_or_else(broken)?;
    let pos = number(spec, "at");
    let op = match func {
        "JSON_EXISTS" => SqlJsonOp::Exists,
        "JSON_QUERY" => SqlJsonOp::Query,
        "JSON_VALUE" => SqlJsonOp::Value,
        "JSON_ARRAY_QUERY" => return bind_array_query(b, &call, ec).map(Some),
        "JSON_TABLE" => {
            let e = PgError::syntax("syntax error at or near \"JSON_TABLE\"", None);
            return Err(at(e, pos));
        }
        _ => return Err(broken()),
    };
    let context = context_item(b, call.expr(number(spec, "context"))?, ec)?;
    let path = path_item(b, call.expr(number(spec, "path"))?, ec)?;
    if func == "JSON_VALUE" && matches!(spec.get_key("format"), Some(Jsonb::Bool(true))) {
        let e = PgError::syntax("cannot specify FORMAT JSON in RETURNING clause of JSON_VALUE()", None);
        return Err(at(e, number(spec, "format_at")));
    }
    let passing = passing(b, &call, spec, ec)?;
    let returning = match number(spec, "returning") {
        Some(i) => call.returning(b, Some(i))?,
        None => TypeId::of(match op {
            SqlJsonOp::Exists => oids::BOOL,
            SqlJsonOp::Query => oids::JSONB,
            SqlJsonOp::Value => oids::TEXT,
        }),
    };
    let on_empty = behavior(b, &call, spec, "empty", BehaviorCtx { op, column: None, returning }, ec)?;
    let on_error = behavior(b, &call, spec, "error", BehaviorCtx { op, column: None, returning }, ec)?;
    let (coerce_from, coercion) = coercion(b, returning)?;
    let expr = SqlJsonExpr {
        op,
        context,
        path,
        passing,
        coercion,
        coerce_from,
        json_coercion: json_coercion(b, op, returning),
        wrapper: wrapper(spec),
        omit_quotes: text(spec, "quotes") == Some("omit"),
        on_empty,
        on_error,
        column: None,
    };
    Ok(Some(BoundExpr::new(ExprKind::SqlJson(Box::new(expr)), returning)))
}

/// `JSON_ARRAY(query)`: the parser made the `JSON_ARRAYAGG` sub-query that PG makes of it
/// (`transformJsonArrayQueryConstructor`), which holds the query once; binding its alias checks that the query
/// has one column.
fn bind_array_query(b: &mut Binder, call: &Call, ec: ExprCtx) -> Result<BoundExpr> {
    let bound = bind_arg(b, call.expr(number(&call.spec, "aggregate"))?, ec).map_err(|mut e| {
        if e.message == "subquery must return only one column" {
            e.position = None;
            at(e, number(&call.spec, "at"))
        } else {
            e
        }
    })?;
    Ok(bound.expr)
}

/// Build a constructor node, converting its json result to a non-json `RETURNING` type.
pub(super) fn finish_ctor(b: &mut Binder, ctor: JsonCtorExpr, returning: TypeId) -> Result<BoundExpr> {
    let natural = TypeId::of(if returning.oid == oids::JSONB { oids::JSONB } else { oids::JSON });
    let node = BoundExpr::new(ExprKind::JsonCtor(Box::new(ctor)), natural);
    cast_ctor_result(b, node, returning)
}

fn plumbing(kind: JsonCtorKind, arg: BoundExpr, ty: TypeId) -> BoundExpr {
    let ctor = JsonCtorExpr { kind, args: vec![arg], absent_on_null: false, unique_keys: false };
    BoundExpr::new(ExprKind::JsonCtor(Box::new(ctor)), ty)
}

/// Convert a constructor's result to its `RETURNING` type, by assignment (PG `coerceJsonFuncExpr`).
pub(super) fn cast_ctor_result(b: &mut Binder, node: BoundExpr, returning: TypeId) -> Result<BoundExpr> {
    if returning == node.ty {
        return Ok(node);
    }
    let converted = if returning.oid == oids::BYTEA {
        plumbing(JsonCtorKind::Encode, node, returning)
    } else {
        let arg = BoundArg::new(node, None);
        coerce::coerce_strict(b, &arg, returning, CastContext::Assignment, CoercionForm::Implicit)?
    };
    Ok(plumbing(JsonCtorKind::Output, converted, returning))
}

/// `FROM JSON_TABLE(..)`: the expression and its output columns, or `None` for any other function.
pub(super) fn bind_table(b: &mut Binder, args: &[FunctionArg]) -> Result<(BoundExpr, Vec<RangeColumn>)> {
    let call = Call::from_args(args)?;
    let spec = &call.spec;
    if text(spec, "fn") != Some("JSON_TABLE") {
        return Err(broken());
    }
    let ec = ExprCtx::function_in_from();
    let context = context_item(b, call.expr(number(spec, "context"))?, ec)?;
    let passing = passing(b, &call, spec, ec)?;
    let mut names = HashSet::new();
    let mut generated = 0;
    let mut columns = Vec::new();
    let root = level(b, &call, spec, &mut names, &mut generated, &mut columns)?;
    let error_on_error = match spec.get_key("error").and_then(|e| text(e, "b")) {
        Some("error") => Some(JsonBehavior::Error),
        Some(_) => Some(JsonBehavior::EmptyArray),
        None => None,
    };
    let table = JsonTableExpr { context, passing, root, error_on_error };
    let expr = BoundExpr::new(ExprKind::JsonTable(Box::new(table)), TypeId::RECORD);
    Ok((expr, columns))
}

fn claim(names: &mut HashSet<String>, name: &str, pos: Option<u32>) -> Result<()> {
    if names.insert(name.to_string()) {
        return Ok(());
    }
    let msg = format!("duplicate JSON_TABLE column or path name: {name}");
    Err(at(PgError::new(SqlState(*b"42712"), msg), pos))
}

/// A constant path of `JSON_TABLE`, in canonical form.
fn constant_path(item: &Jsonb) -> Result<String> {
    let path = item.get_key("path").ok_or_else(broken)?;
    let source = text(path, "text").ok_or_else(broken)?;
    jsonpath::canonicalize(source).map_err(|e| at(e, number(path, "at")))
}

fn level(
    b: &mut Binder,
    call: &Call,
    spec: &Jsonb,
    names: &mut HashSet<String>,
    generated: &mut u32,
    out: &mut Vec<RangeColumn>,
) -> Result<JsonTableLevel> {
    let path = constant_path(spec)?;
    let path_name = match text(spec, "pathname") {
        Some(n) => {
            claim(names, n, number(spec, "pathname_at"))?;
            n.to_string()
        }
        None => {
            let n = format!("json_table_path_{generated}");
            *generated += 1;
            n
        }
    };
    let mut columns = Vec::new();
    // As PG `transformJsonTableColumns`: a level's own columns come before those of its nested
    // paths, wherever NESTED was written.
    let mut nested_columns = Vec::new();
    let mut nested_out = Vec::new();
    for column in list(spec, "columns") {
        let kind = text(column, "k").ok_or_else(broken)?;
        if kind == "nested" {
            let nested = level(b, call, column, names, generated, &mut nested_out)?;
            nested_columns.push(JsonTableColumn::Nested(Box::new(nested)));
            continue;
        }
        let name = text(column, "name").ok_or_else(broken)?.to_string();
        claim(names, &name, number(column, "at"))?;
        if kind == "ordinality" {
            out.push(RangeColumn { name: name.clone(), ty: TypeId::of(oids::INT4), dropped: false, mark: Default::default() });
            columns.push(JsonTableColumn::Ordinality { name });
            continue;
        }
        let ty = call.returning(b, number(column, "type"))?;
        out.push(RangeColumn { name: name.clone(), ty, dropped: false, mark: Default::default() });
        let format_json = matches!(column.get_key("format"), Some(Jsonb::Bool(true)));
        let env: &dyn TypeEnv = b.env;
        let base = base_type_and_typmod(env, ty.oid, -1).0;
        let structured = matches!(base, oids::JSON | oids::JSONB)
            || is_array_type(env, base)
            || env.composite_fields(base).is_some();
        let op = if kind == "exists" {
            SqlJsonOp::Exists
        } else if format_json || structured || column.get_key("wrapper").is_some() || column.get_key("quotes").is_some() {
            SqlJsonOp::Query
        } else {
            SqlJsonOp::Value
        };
        let source = match column.get_key("path") {
            Some(_) => constant_path(column)?,
            None => jsonpath::canonicalize(&format!("$.{}", pgarbor_types::json::parse::escape_json(&name)))?,
        };
        let ec = ExprCtx::function_in_from();
        let on_empty = behavior(b, call, column, "empty", BehaviorCtx { op, column: Some(&name), returning: ty }, ec)?;
        let on_error = behavior(b, call, column, "error", BehaviorCtx { op, column: Some(&name), returning: ty }, ec)?;
        let (coerce_from, coercion) = coercion(b, ty)?;
        let expr = SqlJsonExpr {
            op,
            context: BoundExpr::new(ExprKind::CaseTestValue, TypeId::of(oids::JSONB)),
            path: BoundExpr::constant(Datum::Text(source), TypeId::of(oids::JSONPATH)),
            passing: Vec::new(),
            coercion,
            coerce_from,
            json_coercion: json_coercion(b, op, ty),
            wrapper: wrapper(column),
            omit_quotes: text(column, "quotes") == Some("omit"),
            on_empty,
            on_error,
            column: Some(name),
        };
        // PG `get_json_table_columns`: only a string column of a query prints its FORMAT JSON.
        let printed = format_json && kind != "exists" && pgarbor_types::registry::type_category(b.env, ty.oid) == b'S';
        columns.push(JsonTableColumn::Value { expr: Box::new(expr), ty, format_json: printed });
    }
    columns.append(&mut nested_columns);
    out.append(&mut nested_out);
    Ok(JsonTableLevel { path, path_name, columns })
}

/// `value IS NULL IN (marker)`, the rewritten form of an `IS JSON` predicate.
pub(super) fn bind_is_json(b: &mut Binder, left: &Expr, list: &[Expr], ec: ExprCtx) -> Result<Option<BoundExpr>> {
    let (Expr::IsNull(left), [Expr::Identifier(id)]) = (left, list) else { return Ok(None) };
    if id.quote_style != Some('"') {
        return Ok(None);
    }
    let Some(rest) = id.value.strip_prefix(IS_JSON_MARKER) else { return Ok(None) };
    let mut words = rest.split_whitespace();
    let negated = words.next() == Some("1");
    let kind = match words.next() {
        Some("SCALAR") => IsJsonKind::Scalar,
        Some("ARRAY") => IsJsonKind::Array,
        Some("OBJECT") => IsJsonKind::Object,
        _ => IsJsonKind::Value,
    };
    let unique_keys = words.next() == Some("1");
    let arg = bind_arg(b, left, ec)?;
    let value = coerce::resolve_unknown_output(b, &arg)?;
    let ty = value.ty;
    let env: &dyn TypeEnv = b.env;
    let base = base_type_and_typmod(env, ty.oid, -1).0;
    if !matches!(base, oids::JSON | oids::JSONB | oids::BYTEA) && !is_string(env, base) {
        // PG `transformJsonIsPredicate` gives this error no position.
        let msg = format!("cannot use type {} in IS JSON predicate", b.type_name(ty));
        return Err(PgError::new(SqlState(*b"42804"), msg));
    }
    // PG `transformJsonParseArg`: a string-category input is coerced implicitly to text, and a type without
    // that cast is refused (42846) at the argument.
    let value = if is_string(env, base) {
        coerce::coerce_strict(b, &BoundArg::new(value, arg.pos), TypeId::of(oids::TEXT), CastContext::Implicit, CoercionForm::Implicit)?
    } else {
        value
    };
    let node = IsJsonExpr { arg: value, negated, kind, unique_keys };
    Ok(Some(BoundExpr::new(ExprKind::IsJson(Box::new(node)), TypeId::BOOL)))
}
