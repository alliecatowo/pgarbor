//! SQL/JSON constructor syntax (PG `gram.y` `json_aggregate_func`, `JSON_OBJECT`, `JSON_SERIALIZE`;
//! `parse_expr.c` `transformJsonObjectConstructor`, `transformJsonAggConstructor`,
//! `transformJsonSerializeExpr`).
//!
//! sqlparser 0.63 parses these calls as ordinary function calls whose arguments are `key : value` /
//! `key VALUE value` (`FunctionArg::ExprNamed`) and whose `NULL ON NULL` / `ABSENT ON NULL` /
//! `RETURNING type` parts are `FunctionArgumentClause`s. `WITH UNIQUE KEYS` is turned into a name
//! marker by `parser::mark_json_unique_keys`.
//!
//! * `JSON_OBJECT`, `JSON_ARRAY`, `JSON()`, `JSON_SCALAR` and `JSON_SERIALIZE` bind to
//!   [`ExprKind::JsonCtor`] nodes.
//! * `JSON_ARRAYAGG` and `JSON_OBJECTAGG` bind to the `json[b]_agg` / `json[b]_object_agg` variant that
//!   their clauses select, marked with a [`JsonAgg`] so that they deparse as written.
//! * A `RETURNING` type other than the natural one is a `JsonCtorKind::Output` conversion around them.
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_types::catalog_data::CastContext;
use pgarbor_types::{oids, TypeId};
use sqlparser::ast::{
    DataType, Function, FunctionArg, FunctionArgExpr, FunctionArgOperator, FunctionArgumentClause,
    FunctionArgumentList, FunctionArguments, Ident, JsonNullClause, ObjectName, ObjectNamePart,
};
use sqlparser::tokenizer::Span;

use super::coerce;
use super::context::{Binder, BoundArg, ExprCtx};
use super::expr::bind_arg;
use super::expr_func::bind_function_call;
use super::types;
use crate::diag;
use crate::ir::{BoundExpr, CoercionForm, ExprKind, JsonAgg, JsonCtorExpr, JsonCtorKind};
use crate::parser::JSON_UNIQUE_KEYS_MARKER;
use crate::parser_sqljson::{OUTPUT_FORMAT_MARKER, VALUE_FORMAT_MARKER};

/// `(lower-case name, WITH UNIQUE KEYS was written)` of an unqualified, unquoted SQL/JSON constructor
/// call name (or of the renamed form produced by the parser marker).
fn call_name(f: &Function) -> Option<(String, bool)> {
    let [ObjectNamePart::Identifier(id)] = f.name.0.as_slice() else {
        return None;
    };
    match id.quote_style {
        None => Some((id.value.to_ascii_lowercase(), false)),
        Some('"') => id.value.strip_suffix(JSON_UNIQUE_KEYS_MARKER).map(|n| (n.to_string(), true)),
        _ => None,
    }
}

/// Span of the first name part, so a rewritten call keeps the error position of the original.
fn name_span(f: &Function) -> Span {
    match f.name.0.first() {
        Some(ObjectNamePart::Identifier(id)) => id.span,
        _ => Span::empty(),
    }
}

/// `pg_catalog.<name>` carrying the span of the original function name.
fn catalog_name(f: &Function, name: &str) -> ObjectName {
    let span = name_span(f);
    ObjectName(vec![
        ObjectNamePart::Identifier(Ident::with_span(span, "pg_catalog")),
        ObjectNamePart::Identifier(Ident::with_span(span, name)),
    ])
}

fn argument_list(f: &Function) -> Option<&FunctionArgumentList> {
    match &f.args {
        FunctionArguments::List(list) => Some(list),
        _ => None,
    }
}

/// Split the clauses of a constructor call: `Some(true)` = `ABSENT ON NULL`, `Some(false)` =
/// `NULL ON NULL`; the `RETURNING` type; and the remaining clauses (`ORDER BY` ..).
fn split_clauses(
    list: &FunctionArgumentList,
) -> (Option<bool>, Option<&DataType>, Vec<FunctionArgumentClause>) {
    let mut absent = None;
    let mut returning = None;
    let mut rest = Vec::new();
    for c in &list.clauses {
        match c {
            FunctionArgumentClause::JsonNullClause(JsonNullClause::AbsentOnNull) => absent = Some(true),
            FunctionArgumentClause::JsonNullClause(JsonNullClause::NullOnNull) => absent = Some(false),
            FunctionArgumentClause::JsonReturningClause(r) => returning = Some(&r.data_type),
            other => rest.push(other.clone()),
        }
    }
    (absent, returning, rest)
}

/// `f` with a new name and argument list (every other part of the call is kept).
fn rewritten(f: &Function, name: &str, args: Vec<FunctionArg>, list: &FunctionArgumentList, clauses: Vec<FunctionArgumentClause>) -> Function {
    let mut g = f.clone();
    g.name = catalog_name(f, name);
    g.args = FunctionArguments::List(FunctionArgumentList { duplicate_treatment: list.duplicate_treatment, args, clauses });
    g
}

fn is_key_value_operator(op: &FunctionArgOperator) -> bool {
    matches!(op, FunctionArgOperator::Colon | FunctionArgOperator::Value)
}

/// The `(key, value)` pair of one `key : value` / `key VALUE value` argument.
fn key_value(a: &FunctionArg) -> Option<(&sqlparser::ast::Expr, &sqlparser::ast::Expr)> {
    match a {
        FunctionArg::ExprNamed { name, arg: FunctionArgExpr::Expr(v), operator } if is_key_value_operator(operator) => {
            Some((name, v))
        }
        _ => None,
    }
}

fn unnamed(e: &sqlparser::ast::Expr) -> FunctionArg {
    FunctionArg::Unnamed(FunctionArgExpr::Expr(unknown_as_text(e)))
}

/// SQL/JSON value expressions take `text` for an untyped literal (`NULL`, `'a'`), where a plain call of
/// the polymorphic json_agg family would be 42804.
fn unknown_as_text(e: &sqlparser::ast::Expr) -> sqlparser::ast::Expr {
    use sqlparser::ast::{CastKind, Expr, Value};
    match e {
        Expr::Value(v) if matches!(v.value, Value::Null | Value::SingleQuotedString(_) | Value::DollarQuotedString(_)) => Expr::Cast {
            kind: CastKind::DoubleColon,
            expr: Box::new(e.clone()),
            data_type: DataType::Text,
            format: None,
        },
        _ => e.clone(),
    }
}

/// If `f` is an SQL/JSON constructor call (module docs), bind it and return the result.
pub fn bind_json_constructor(b: &mut Binder, f: &Function, ec: ExprCtx) -> Result<Option<BoundExpr>> {
    if let Some(e) = super::expr_sqljson::bind_call(b, f, ec)? {
        return Ok(Some(e));
    }
    if is_json_ctor(f) {
        return bind_parse(b, f, false, ec).map(Some);
    }
    if is_unique_json_ctor(f) {
        return bind_parse(b, f, true, ec).map(Some);
    }
    if let Some(e) = bind_format(b, f, ec)? {
        return Ok(Some(e));
    }
    // `RETURNING type FORMAT JSON [ENCODING e]` is noted in the name the parser gave the call.
    let mut plain;
    let mut f = f;
    let mut output = None;
    if let [ObjectNamePart::Identifier(id)] = f.name.0.as_slice()
        && let Some((name, note)) = id.value.split_once(OUTPUT_FORMAT_MARKER) {
            output = Some(FormatNote::parse(note)?);
            plain = f.clone();
            plain.name = ObjectName::from(vec![sqlparser::ast::Ident::new(name)]);
            f = &plain;
        }
    let Some((name, unique)) = call_name(f) else {
        return Ok(None);
    };
    if f.over.is_some() && name != "json_arrayagg" && name != "json_objectagg" {
        return Ok(None);
    }
    let pos = b.src.pos_of_span(name_span(f));
    match name.as_str() {
        "json_arrayagg" => bind_arrayagg(b, f, output, pos, ec).map(Some),
        "json_objectagg" => bind_objectagg(b, f, unique, output, pos, ec).map(Some),
        "json_object" => bind_object(b, f, unique, output, pos, ec),
        "json_array" => bind_array(b, f, output, pos, ec).map(Some),
        "json_serialize" => bind_serialize(b, f, output, pos, ec).map(Some),
        "json_scalar" => bind_scalar(b, f, ec),
        _ => Ok(None),
    }
}

fn is_json_ctor(f: &Function) -> bool {
    matches!(f.name.0.as_slice(), [ObjectNamePart::Identifier(id)]
        if id.quote_style.is_none() && id.value.eq_ignore_ascii_case("json"))
}

fn is_unique_json_ctor(f: &Function) -> bool {
    matches!(f.name.0.as_slice(), [ObjectNamePart::Identifier(id)] if id.value == crate::parser_sqljson::JSON_CTOR_UNIQUE_MARKER)
}

/// A written `FORMAT JSON [ENCODING e]` clause.
#[derive(Clone, Copy)]
struct FormatNote {
    pos: Option<u32>,
    encoding: Option<u32>,
}

impl FormatNote {
    fn parse(note: &str) -> Result<FormatNote> {
        let mut parts = note.split_whitespace().map(|p| p.parse::<u32>().ok());
        let (Some(Some(pos)), Some(Some(encoding))) = (parts.next(), parts.next()) else {
            return Err(PgError::internal("a FORMAT JSON note without its fields"));
        };
        Ok(FormatNote { pos: Some(pos).filter(|&p| p > 0), encoding: Some(encoding).filter(|&e| e > 0) })
    }
}

fn mismatch(message: &str, pos: Option<u32>) -> PgError {
    diag::with_position(PgError::new(SqlState::DATATYPE_MISMATCH, message.to_string()), pos)
}

fn category(b: &Binder, ty: TypeId) -> u8 {
    pgarbor_types::registry::type_category(b.env, ty.oid)
}

/// PG `transformJsonValueExpr`: a value with its `FORMAT` clause, or with the json format that
/// `JSON()` and `JSON_SERIALIZE` imply (`implied`).
fn value_expr(b: &mut Binder, arg: BoundExpr, format: Option<FormatNote>, implied: bool, pos: Option<u32>) -> Result<BoundExpr> {
    let is_json = matches!(arg.ty.oid, oids::JSON | oids::JSONB);
    if let Some(note) = format
        && note.encoding.is_some() && arg.ty.oid != oids::BYTEA {
            return Err(mismatch("JSON ENCODING clause is only allowed for bytea input type", note.pos));
        }
    if is_json || (format.is_none() && !implied) {
        return Ok(arg);
    }
    if arg.ty.oid != oids::BYTEA && category(b, arg.ty) != b'S' {
        return Err(match format {
            Some(note) => mismatch("cannot use non-string types with explicit FORMAT JSON clause", note.pos),
            None => mismatch("cannot use non-string types with implicit FORMAT JSON clause", pos),
        });
    }
    let kind = JsonCtorKind::Format {
        explicit: format.is_some(),
        encoding: format.and_then(|n| n.encoding).and_then(|e| u8::try_from(e).ok()),
    };
    let ctor = JsonCtorExpr { kind, args: vec![arg], absent_on_null: false, unique_keys: false };
    Ok(BoundExpr::new(ExprKind::JsonCtor(Box::new(ctor)), TypeId::of(oids::JSON)))
}

/// Bind `e`, an untyped literal being `text`.
fn text_arg(b: &mut Binder, e: &sqlparser::ast::Expr, ec: ExprCtx) -> Result<BoundArg> {
    let arg = bind_arg(b, e, ec)?;
    let pos = arg.pos;
    Ok(BoundArg::new(coerce::resolve_unknown_output(b, &arg)?, pos))
}

/// A `JSON_OBJECT` key; PG leaves an untyped literal as it is.
fn key_arg(b: &mut Binder, e: &sqlparser::ast::Expr, ec: ExprCtx) -> Result<BoundExpr> {
    let arg = bind_arg(b, e, ec)?;
    if arg.expr.ty.oid == oids::UNKNOWN && arg.expr.as_const().is_some_and(|d| !d.is_null()) {
        return Ok(arg.expr);
    }
    coerce::resolve_unknown_output(b, &arg)
}

/// The value the parser wrapped in `"\0jsonformat"(value, note)`.
fn bind_format(b: &mut Binder, f: &Function, ec: ExprCtx) -> Result<Option<BoundExpr>> {
    if !matches!(f.name.0.as_slice(), [ObjectNamePart::Identifier(id)] if id.value == VALUE_FORMAT_MARKER) {
        return Ok(None);
    }
    let broken = || PgError::internal("a malformed FORMAT JSON value");
    let Some([FunctionArg::Unnamed(FunctionArgExpr::Expr(e)), FunctionArg::Unnamed(FunctionArgExpr::Expr(note))]) =
        argument_list(f).map(|l| l.args.as_slice())
    else {
        return Err(broken());
    };
    let sqlparser::ast::Expr::Value(note) = note else { return Err(broken()) };
    let sqlparser::ast::Value::SingleQuotedString(note) = &note.value else { return Err(broken()) };
    let note = FormatNote::parse(note)?;
    let arg = text_arg(b, e, ec)?;
    value_expr(b, arg.expr, Some(note), false, arg.pos).map(Some)
}

/// `JSON(x [FORMAT JSON] [WITH UNIQUE KEYS])`
fn bind_parse(b: &mut Binder, f: &Function, unique: bool, ec: ExprCtx) -> Result<BoundExpr> {
    let span = name_span(f);
    let pos = b.src.pos_of_span(span);
    let list = argument_list(f);
    if list.is_some_and(|l| l.args.is_empty()) {
        return Err(diag::syntax_error_near(")", pos.map(|p| p + "JSON(".len() as u32)));
    }
    let Some([FunctionArg::Unnamed(FunctionArgExpr::Expr(e))]) = list.map(|l| l.args.as_slice()) else {
        return Err(diag::syntax("syntax error", pos));
    };
    let arg = text_arg(b, e, ec)?;
    // PG `transformJsonParseArg`: a string-category input is coerced implicitly to text first, so a type
    // without that cast is refused (42846) at the argument.
    let arg = if arg.ty().oid != oids::TEXT && category(b, arg.ty()) == b'S' {
        let pos = arg.pos;
        let text = coerce::coerce_strict(b, &arg, TypeId::of(oids::TEXT), CastContext::Implicit, CoercionForm::Implicit)?;
        BoundArg::new(text, pos)
    } else {
        arg
    };
    let formatted = matches!(&arg.expr.kind, ExprKind::JsonCtor(j) if matches!(j.kind, JsonCtorKind::Format { .. }));
    let value = if unique {
        // PG parses the text itself to check the keys, so the value stays as written.
        if !formatted && arg.ty().oid != oids::BYTEA && category(b, arg.ty()) != b'S' {
            return Err(mismatch("cannot use non-string types with WITH UNIQUE KEYS clause", pos));
        }
        match arg.ty().oid {
            oids::BYTEA => value_expr(b, arg.expr, None, true, pos)?,
            _ => arg.expr,
        }
    } else if formatted {
        arg.expr
    } else if pgarbor_types::TypeEnv::user_cast(b.env, arg.ty().oid, oids::JSON).is_some() {
        // A type with its own cast to json is converted by that cast.
        coerce::coerce_strict(b, &arg, TypeId::JSON, CastContext::Explicit, CoercionForm::Implicit)?
    } else {
        let at = arg.pos;
        if !matches!(arg.ty().oid, oids::JSON | oids::JSONB | oids::BYTEA) && category(b, arg.ty()) != b'S' {
            return Err(diag::cannot_cast(&b.type_name(arg.ty()), "json", at));
        }
        value_expr(b, arg.expr, None, true, at)?
    };
    let ctor = JsonCtorExpr { kind: JsonCtorKind::Parse, args: vec![value], absent_on_null: false, unique_keys: unique };
    super::expr_sqljson::finish_ctor(b, ctor, TypeId::of(oids::JSON))
}

/// The `RETURNING` type of a constructor (PG `transformJsonOutput`): `jsonb` when omitted and any
/// argument is `jsonb`.
fn returning_type(
    b: &mut Binder,
    returning: Option<&DataType>,
    output: Option<FormatNote>,
    args: &[BoundExpr],
    pos: Option<u32>,
) -> Result<TypeId> {
    let Some(dt) = returning else {
        let jsonb = args.iter().any(|a| a.ty.oid == oids::JSONB);
        return Ok(TypeId::of(if jsonb { oids::JSONB } else { oids::JSON }));
    };
    let ty = types::resolve_data_type(b, dt, pos)?.id;
    if category(b, ty) == b'P' {
        return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "returning pseudo-types is not supported in SQL/JSON functions"));
    }
    if let Some(note) = output {
        check_output_format(b, ty, note)?;
    }
    Ok(ty)
}

/// PG `checkJsonOutputFormat`.
fn check_output_format(b: &Binder, ty: TypeId, note: FormatNote) -> Result<()> {
    let refuse = |message: &str| diag::with_position(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, message.to_string()), note.pos);
    if !matches!(ty.oid, oids::BYTEA | oids::JSON | oids::JSONB) && category(b, ty) != b'S' {
        return Err(refuse("cannot use JSON format with non-string output types"));
    }
    if ty.oid != oids::BYTEA && note.encoding.is_some() {
        return Err(refuse("cannot set JSON encoding for non-bytea output types"));
    }
    if note.encoding.is_some_and(|e| e != 8) {
        return Err(refuse("unsupported JSON encoding").with_hint("Only UTF8 JSON encoding is supported."));
    }
    Ok(())
}

/// `JSON_OBJECT(k : v, .. [NULL|ABSENT ON NULL] [WITH UNIQUE KEYS] [RETURNING t])`. `None` for the
/// ordinary functions `json_object(text[])` and `json_object(text[], text[])`.
fn bind_object(
    b: &mut Binder,
    f: &Function,
    unique: bool,
    output: Option<FormatNote>,
    pos: Option<u32>,
    ec: ExprCtx,
) -> Result<Option<BoundExpr>> {
    let empty = FunctionArgumentList { duplicate_treatment: None, args: Vec::new(), clauses: Vec::new() };
    let list = match &f.args {
        FunctionArguments::List(list) => list,
        FunctionArguments::None => &empty,
        FunctionArguments::Subquery(_) => return Ok(None),
    };
    let constructor = unique
        || list.args.is_empty()
        || !list.clauses.is_empty()
        || list.args.iter().any(|a| key_value(a).is_some());
    if !constructor {
        return Ok(None);
    }
    let (absent, returning, rest) = split_clauses(list);
    if !rest.is_empty() || list.duplicate_treatment.is_some() {
        return Err(diag::syntax("syntax error", pos));
    }
    let mut args = Vec::with_capacity(list.args.len() * 2);
    for a in &list.args {
        let Some((k, v)) = key_value(a) else { return Err(diag::syntax("syntax error", pos)) };
        args.push(key_arg(b, k, ec)?);
        args.push(text_arg(b, v, ec)?.expr);
    }
    let returning = returning_type(b, returning, output, &args, pos)?;
    let ctor = JsonCtorExpr { kind: JsonCtorKind::Object, args, absent_on_null: absent.unwrap_or(false), unique_keys: unique };
    super::expr_sqljson::finish_ctor(b, ctor, returning).map(Some)
}

/// `JSON_ARRAY(v, .. [NULL|ABSENT ON NULL] [RETURNING t])`
fn bind_array(b: &mut Binder, f: &Function, output: Option<FormatNote>, pos: Option<u32>, ec: ExprCtx) -> Result<BoundExpr> {
    let Some(list) = argument_list(f) else { return Err(diag::syntax("syntax error", pos)) };
    let (absent, returning, rest) = split_clauses(list);
    if !rest.is_empty() || list.duplicate_treatment.is_some() {
        return Err(diag::syntax("syntax error", pos));
    }
    let mut args = Vec::with_capacity(list.args.len());
    for a in &list.args {
        let FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) = a else { return Err(diag::syntax("syntax error", pos)) };
        args.push(text_arg(b, e, ec)?.expr);
    }
    let returning = returning_type(b, returning, output, &args, pos)?;
    let ctor = JsonCtorExpr {
        kind: JsonCtorKind::Array,
        args,
        absent_on_null: absent.unwrap_or(true),
        unique_keys: false,
    };
    super::expr_sqljson::finish_ctor(b, ctor, returning)
}

/// `JSON_SCALAR(v)`. `JSON_SCALAR()` is a syntax error at the `)`.
fn bind_scalar(b: &mut Binder, f: &Function, ec: ExprCtx) -> Result<Option<BoundExpr>> {
    let pos = b.src.pos_of_span(name_span(f));
    let Some(list) = argument_list(f) else {
        return Ok(None);
    };
    if list.args.is_empty() && list.clauses.is_empty() {
        return Err(diag::syntax_error_near(")", pos.map(|p| p + "JSON_SCALAR(".len() as u32)));
    }
    let [FunctionArg::Unnamed(FunctionArgExpr::Expr(e))] = list.args.as_slice() else {
        return Ok(None);
    };
    if !list.clauses.is_empty() || list.duplicate_treatment.is_some() {
        return Ok(None);
    }
    let arg = text_arg(b, e, ec)?.expr;
    let ctor = JsonCtorExpr { kind: JsonCtorKind::Scalar, args: vec![arg], absent_on_null: false, unique_keys: false };
    super::expr_sqljson::finish_ctor(b, ctor, TypeId::of(oids::JSON)).map(Some)
}

struct JsonAggCall<'a> {
    function: &'a str,
    args: Vec<FunctionArg>,
    rest: Vec<FunctionArgumentClause>,
    json: JsonAgg,
    untyped_key: bool,
}

/// Bind the aggregate that carries out a `JSON_ARRAYAGG` or `JSON_OBJECTAGG`.
fn bind_json_aggregate(b: &mut Binder, f: &Function, spec: JsonAggCall<'_>, ec: ExprCtx) -> Result<BoundExpr> {
    let JsonAggCall { function, args, rest, json, untyped_key } = spec;
    let Some(list) = argument_list(f) else { return Err(PgError::internal("an aggregate without arguments")) };
    let g = rewritten(f, function, args, list, rest);
    let mut bound = bind_function_call(b, &g, ec)?;
    let key = match &mut bound.kind {
        ExprKind::Aggref(a) => a.args.first_mut(),
        ExprKind::WindowFunc(w) => w.args.first_mut(),
        _ => return Err(PgError::internal("an SQL/JSON aggregate that is not one")),
    };
    // PG leaves an untyped literal as the key as it is, as in `JSON_OBJECT`.
    if let Some(key) = key.filter(|key| untyped_key && key.ty.oid == oids::TEXT) {
        key.ty = TypeId::of(oids::UNKNOWN);
    }
    let ty = bound.ty;
    let ctor = JsonCtorExpr { kind: JsonCtorKind::Agg(json), args: vec![bound], absent_on_null: json.absent_on_null, unique_keys: json.unique_keys };
    Ok(BoundExpr::new(ExprKind::JsonCtor(Box::new(ctor)), ty))
}

/// The result type of an SQL/JSON aggregate, from its bound arguments.
fn aggregate_returning(
    b: &mut Binder,
    returning: Option<&DataType>,
    output: Option<FormatNote>,
    values: &[&sqlparser::ast::Expr],
    pos: Option<u32>,
    ec: ExprCtx,
) -> Result<TypeId> {
    if returning.is_some() {
        return returning_type(b, returning, output, &[], pos);
    }
    // Which aggregate to call depends on the types, so the values are bound once to read them.
    let mut args = Vec::with_capacity(values.len());
    for e in values {
        args.push(text_arg(b, e, ec)?.expr);
    }
    returning_type(b, None, output, &args, pos)
}

fn bind_arrayagg(b: &mut Binder, f: &Function, output: Option<FormatNote>, pos: Option<u32>, ec: ExprCtx) -> Result<BoundExpr> {
    let Some(list) = argument_list(f) else {
        return Err(diag::syntax("syntax error", pos));
    };
    let (absent, returning, rest) = split_clauses(list);
    let [FunctionArg::Unnamed(FunctionArgExpr::Expr(e))] = list.args.as_slice() else {
        return Err(diag::syntax("syntax error", pos));
    };
    // PG: JSON_ARRAYAGG defaults to ABSENT ON NULL.
    let strict = absent.unwrap_or(true);
    let ty = aggregate_returning(b, returning, output, &[e], pos, ec)?;
    let jsonb = ty.oid == oids::JSONB;
    let name = format!("{}_agg{}", if jsonb { "jsonb" } else { "json" }, if strict { "_strict" } else { "" });
    let json = JsonAgg { object: false, absent_on_null: strict, unique_keys: false, returning: ty };
    let bound = bind_json_aggregate(
        b,
        f,
        JsonAggCall { function: &name, args: vec![unnamed(e)], rest, json, untyped_key: false },
        ec,
    )?;
    super::expr_sqljson::cast_ctor_result(b, bound, ty)
}

fn bind_objectagg(
    b: &mut Binder,
    f: &Function,
    unique: bool,
    output: Option<FormatNote>,
    pos: Option<u32>,
    ec: ExprCtx,
) -> Result<BoundExpr> {
    let Some(list) = argument_list(f) else {
        return Err(diag::syntax("syntax error", pos));
    };
    let (absent, returning, rest) = split_clauses(list);
    let [one] = list.args.as_slice() else {
        return Err(diag::syntax("syntax error", pos));
    };
    let Some((k, v)) = key_value(one) else {
        return Err(diag::syntax("syntax error", pos));
    };
    // PG: JSON_OBJECTAGG defaults to NULL ON NULL.
    let strict = absent.unwrap_or(false);
    let ty = aggregate_returning(b, returning, output, &[k, v], pos, ec)?;
    let jsonb = ty.oid == oids::JSONB;
    let name = format!(
        "{}_object_agg{}{}",
        if jsonb { "jsonb" } else { "json" },
        if unique { "_unique" } else { "" },
        if strict { "_strict" } else { "" }
    );
    let json = JsonAgg { object: true, absent_on_null: strict, unique_keys: unique, returning: ty };
    let untyped_key = matches!(k, sqlparser::ast::Expr::Value(literal) if matches!(literal.value, sqlparser::ast::Value::SingleQuotedString(_)));
    let bound = bind_json_aggregate(
        b,
        f,
        JsonAggCall { function: &name, args: vec![unnamed(k), unnamed(v)], rest, json, untyped_key },
        ec,
    )?;
    super::expr_sqljson::cast_ctor_result(b, bound, ty)
}

/// `JSON_SERIALIZE(expr [FORMAT JSON] [RETURNING type])`
fn bind_serialize(b: &mut Binder, f: &Function, output: Option<FormatNote>, pos: Option<u32>, ec: ExprCtx) -> Result<BoundExpr> {
    let Some(list) = argument_list(f) else {
        return Err(diag::syntax("syntax error", pos));
    };
    if list.args.is_empty() {
        return Err(diag::syntax_error_near(")", pos.map(|p| p + "JSON_SERIALIZE(".len() as u32)));
    }
    let (absent, returning, rest) = split_clauses(list);
    let [FunctionArg::Unnamed(FunctionArgExpr::Expr(e))] = list.args.as_slice() else {
        return Err(diag::syntax("syntax error", pos));
    };
    if absent.is_some() || !rest.is_empty() || list.duplicate_treatment.is_some() {
        return Err(diag::syntax("syntax error", pos));
    }
    let arg = text_arg(b, e, ec)?;
    let at = arg.pos;
    let value = match &arg.expr.kind {
        ExprKind::JsonCtor(j) if matches!(j.kind, JsonCtorKind::Format { .. }) => arg.expr,
        _ => value_expr(b, arg.expr, None, true, at)?,
    };
    let ty = match returning {
        None => TypeId::of(oids::TEXT),
        Some(_) => returning_type(b, returning, output, &[], pos)?,
    };
    if ty.oid != oids::BYTEA && category(b, ty) != b'S' {
        return Err(PgError::new(
            SqlState::DATATYPE_MISMATCH,
            format!("cannot use type {} in RETURNING clause of JSON_SERIALIZE()", b.type_name(ty)),
        )
        .with_hint("Try returning a string type or bytea."));
    }
    let natural = TypeId::of(if ty.oid == oids::BYTEA { oids::BYTEA } else { oids::TEXT });
    let ctor = JsonCtorExpr { kind: JsonCtorKind::Serialize, args: vec![value], absent_on_null: false, unique_keys: false };
    let node = BoundExpr::new(ExprKind::JsonCtor(Box::new(ctor)), natural);
    super::expr_sqljson::cast_ctor_result(b, node, ty)
}
