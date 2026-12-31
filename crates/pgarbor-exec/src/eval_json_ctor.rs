//! `JSON_TABLE`, `IS JSON`, and SQL/JSON constructor evaluation.
//! Split from `eval_json.rs`.
use super::*;

const MAX_TABLE_ROWS: usize = 10_000_000;

/// All rows of a `JSON_TABLE`, each with one value per column, in the order of the bound levels.
pub fn json_table_rows(ex: &mut Executor, t: &JsonTableExpr, row: &[Datum]) -> Result<Vec<Vec<Datum>>> {
    let context = eval(ex, &t.context, row)?;
    let vars = passing(ex, &t.passing, row)?;
    let context = match context {
        Datum::Null => return Ok(Vec::new()),
        Datum::Jsonb(j) => j,
        _ => return Err(PgError::internal("JSON_TABLE context item is not jsonb")),
    };
    let raise = matches!(t.error_on_error, Some(JsonBehavior::Error));
    let mut out = Vec::new();
    let ctx = JsonTableCtx { vars: &vars, raise, row };
    for (i, item) in path_items(ex, &t.root, &context, &vars, raise)?.iter().enumerate() {
        level_rows(ex, &t.root, item, i, &ctx, &mut out)?;
    }
    Ok(out)
}

fn path_items(ex: &mut Executor, level: &JsonTableLevel, context: &Jsonb, vars: &Passing, raise: bool) -> Result<Vec<Jsonb>> {
    let path = jsonpath::parse(&level.path)?;
    let vars = Vars { named: vars.clone() };
    let ctype = ex.se().io_ctx().env.database_text().ctype;
    let zone = Zone { io: &ex.cx.se.io, use_tz: false, ctype };
    let encoding = ex.se().io_ctx().env.database_text().encoding;
    let mut found = execute(&path, Item::Json(Cow::Borrowed(context)), &vars, zone, encoding, !raise)?;
    for warning in found.warnings.drain(..) {
        ex.cx.notice(warning);
    }
    if found.suppressed {
        return Ok(Vec::new());
    }
    found.items.iter().map(Item::to_jsonb).collect()
}

fn width(level: &JsonTableLevel) -> usize {
    level.columns.iter().map(|c| if let JsonTableColumn::Nested(n) = c { width(n) } else { 1 }).sum()
}

/// Invariant evaluation context shared across recursive `JSON_TABLE` level calls.
struct JsonTableCtx<'a> {
    vars: &'a Passing,
    raise: bool,
    row: &'a [Datum],
}

/// The rows one item of `level` produces: its own columns joined (outer) with the union of the
/// rows of its nested paths.
fn level_rows(
    ex: &mut Executor,
    level: &JsonTableLevel,
    item: &Jsonb,
    ordinal: usize,
    ctx: &JsonTableCtx<'_>,
    out: &mut Vec<Vec<Datum>>,
) -> Result<()> {
    let JsonTableCtx { vars, raise, row } = *ctx;
    let total = width(level);
    let mut own = vec![Datum::Null; total];
    let mut nested = Vec::new();
    let mut at = 0;
    for column in &level.columns {
        match column {
            JsonTableColumn::Ordinality { .. } => {
                own[at] = Datum::Int4(i32::try_from(ordinal + 1).unwrap_or(i32::MAX));
                at += 1;
            }
            JsonTableColumn::Value { expr, .. } => {
                let path = eval(ex, &expr.path, row)?;
                let path = path_of(&path)?;
                check_exists_type(ex, expr)?;
                own[at] = apply(ex, expr, item, &path, vars, row)?;
                at += 1;
            }
            JsonTableColumn::Nested(n) => {
                nested.push((at, n));
                at += width(n);
            }
        }
    }
    let before = out.len();
    for (offset, n) in nested {
        for (i, child) in path_items(ex, n, item, vars, raise)?.iter().enumerate() {
            let mut rows = Vec::new();
            level_rows(ex, n, child, i, ctx, &mut rows)?;
            for r in rows {
                let mut full = own.clone();
                for (k, v) in r.into_iter().enumerate() {
                    full[offset + k] = v;
                }
                out.push(full);
            }
        }
    }
    if out.len() == before {
        out.push(own);
    }
    if out.len() > MAX_TABLE_ROWS {
        return Err(PgError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, "JSON_TABLE produces too many rows"));
    }
    Ok(())
}

/// `FORMAT JSON ENCODING UTF8`: UTF-8 bytes as text of the database.
fn utf8(ex: &Executor, bytes: &[u8]) -> Result<String> {
    let server = ex.se().io_ctx().env.database_text().encoding;
    TextCodec { client: UTF8, server }.decode(bytes).map(|text| text.into_owned())
}

pub fn eval_is_json(ex: &mut Executor, e: &IsJsonExpr, row: &[Datum]) -> Result<Datum> {
    let value = match eval(ex, &e.arg, row)? {
        Datum::Bytea(bytes) => Datum::Text(utf8(ex, &bytes)?),
        other => other,
    };
    let parsed = match &value {
        Datum::Null => return Ok(Datum::Null),
        Datum::Jsonb(j) => {
            let kind = match j {
                Jsonb::Array(_) => IsJsonKind::Array,
                Jsonb::Object(_) => IsJsonKind::Object,
                _ => IsJsonKind::Scalar,
            };
            Some((kind, false))
        }
        Datum::Json(s) | Datum::Text(s) => match parse::parse_json_value(s) {
            Ok(v) => {
                let kind = match &v {
                    JsonValue::Array(_) => IsJsonKind::Array,
                    JsonValue::Object(_) => IsJsonKind::Object,
                    _ => IsJsonKind::Scalar,
                };
                Some((kind, e.unique_keys && parse::has_duplicate_keys(&v)))
            }
            Err(err) if catchable(&err) => None,
            Err(err) => return Err(err),
        },
        other => return Err(PgError::internal(format!("IS JSON over {other:?}"))),
    };
    let is = parsed.is_some_and(|(kind, duplicated)| (e.kind == IsJsonKind::Value || e.kind == kind) && !duplicated);
    Ok(Datum::Bool(is != e.negated))
}

pub fn eval_json_ctor(ex: &mut Executor, e: &JsonCtorExpr, ty: TypeId, row: &[Datum]) -> Result<Datum> {
    let mut args = Vec::with_capacity(e.args.len());
    let mut types = Vec::with_capacity(e.args.len());
    for a in &e.args {
        args.push(eval(ex, a, row)?);
        types.push(a.ty);
    }
    // The constructors and JSON_SCALAR build JSON from arbitrary values.
    let layout = match e.kind {
        JsonCtorKind::Object => Some(JsonArgs::Pairs),
        JsonCtorKind::Array | JsonCtorKind::Scalar | JsonCtorKind::Format { .. } => Some(JsonArgs::Values),
        _ => None,
    };
    if let Some(layout) = layout
        && let std::borrow::Cow::Owned(converted) = json_casts::convert_args(ex.cx, layout, &args, &types)? {
            args = converted;
        }
    match e.kind {
        JsonCtorKind::Object | JsonCtorKind::Array => {}
        JsonCtorKind::Output | JsonCtorKind::Agg(_) => return Ok(args.pop().unwrap_or(Datum::Null)),
        JsonCtorKind::Format { encoding, .. } => {
            let text = match args.pop() {
                Some(Datum::Bytea(bytes)) => match encoding {
                    Some(e) if e != 8 => {
                        return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("invalid source encoding name \"UTF{e}\"")));
                    }
                    _ => utf8(ex, &bytes)?,
                },
                Some(Datum::Text(text)) => text,
                None | Some(Datum::Null) => return Ok(Datum::Null),
                Some(json @ (Datum::Json(_) | Datum::Jsonb(_))) => return Ok(json),
                Some(other) => {
                    return with_func_ctx(&*ex.cx, &types, ty, |f| {
                        Ok(Datum::Json(pgarbor_types::json::build::datum_to_json_text(&other, types[0], f)?))
                    });
                }
            };
            parse::validate_json_in(ex.cx.se.io.max_stack_depth_kb, &text)?;
            return Ok(Datum::Json(text));
        }
        JsonCtorKind::Parse => {
            let text = match args.pop() {
                Some(Datum::Json(s)) => s,
                Some(Datum::Text(s)) => {
                    parse::validate_json_in(ex.cx.se.io.max_stack_depth_kb, &s)?;
                    s
                }
                Some(Datum::Jsonb(j)) => pgarbor_types::json::io::format_jsonb(&j)?,
                _ => return Ok(Datum::Null),
            };
            if e.unique_keys && parse::has_duplicate_keys(&parse::parse_json_value(&text)?) {
                return Err(PgError::new(SqlState(*b"22030"), "duplicate JSON object key value"));
            }
            return Ok(Datum::Json(text));
        }
        JsonCtorKind::Scalar => {
            return match args.pop() {
                None | Some(Datum::Null) => Ok(Datum::Null),
                Some(d) => with_func_ctx(&*ex.cx, &types, ty, |f| {
                    Ok(Datum::Json(pgarbor_types::json::build::datum_to_json_text(&d, types[0], f)?))
                }),
            };
        }
        JsonCtorKind::Serialize | JsonCtorKind::Encode => {
            let bytes = ty.oid == oids::BYTEA;
            return match args.pop() {
                Some(Datum::Json(s)) if bytes => Ok(Datum::Bytea(s.into_bytes())),
                Some(Datum::Json(s)) => Ok(Datum::Text(s)),
                Some(Datum::Jsonb(j)) => serialized_jsonb(&j, bytes),
                _ => Ok(Datum::Null),
            };
        }
    }
    let jsonb = ty.oid == oids::JSONB;
    with_func_ctx(&*ex.cx, &types, ty, |f| {
        let object = e.kind == JsonCtorKind::Object;
        let opts = pgarbor_types::json::build::JsonCtorOptions {
            object,
            absent: e.absent_on_null,
            unique: e.unique_keys,
            jsonb,
        };
        pgarbor_types::json::build::sql_json_constructor(&args, f, opts)
    })
}

/// `JSON_SERIALIZE` of a `jsonb`: PostgreSQL 18 hands on the binary value itself (`execExpr.c`,
/// `JSCTOR_JSON_SERIALIZE`), which reads as text up to its first zero byte. That is inside the header of
/// the outermost container, its number of members and its kind, unless it has 65793 members or more.
fn serialized_jsonb(j: &Jsonb, bytea: bool) -> Result<Datum> {
    // PG `JB_FOBJECT`, `JB_FARRAY`, and `JB_FSCALAR` for the one-element array a scalar is stored as.
    let (kind, members) = match j {
        Jsonb::Object(pairs) => (0x2000_0000u32, pairs.len()),
        Jsonb::Array(items) => (0x4000_0000, items.len()),
        _ => (0x5000_0000, 1),
    };
    let header = (kind | u32::try_from(members).unwrap_or(u32::MAX)).to_le_bytes();
    let Some(end) = header.iter().position(|&b| b == 0) else {
        return Err(PgError::unimplemented("SQL-10", "JSON_SERIALIZE of a jsonb with 65793 or more members"));
    };
    let value = &header[..end];
    // Making `bytea` of it checks the encoding, `text` does not.
    match (pgarbor_types::text::io::verify_utf8(value), bytea) {
        (Ok(_), true) => Ok(Datum::Bytea(value.to_vec())),
        (Ok(text), false) => Ok(Datum::Text(text.to_string())),
        (Err(e), true) => Err(e),
        (Err(_), false) => Err(PgError::unimplemented("SQL-10", "JSON_SERIALIZE of this jsonb as text that is not UTF-8")),
    }
}
