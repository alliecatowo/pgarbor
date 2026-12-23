//! `jsonb_path_*` functions, the `@?` / `@@` operator functions and binary I/O of `jsonpath`.
use crate::text::encoding::TextCodec;
use super::datetime::Zone;
use super::exec::{execute, execute_exists, Found, Item, Vars};
use super::parse;
use crate::catalog_data::BuiltinProc;
use crate::context::FuncCtx;
use crate::datum::{type_mismatch, Datum};
use crate::func::{FuncImpl, ScalarFn, SetIter};
use crate::json::Jsonb;
use pgarbor_common::{PgError, Result, SqlState};
use std::borrow::Cow;

/// `jsonpath_recv`: a version byte (1) followed by the text form.
pub fn recv(codec: TextCodec, buf: &[u8]) -> Result<Datum> {
    let Some((&version, text)) = buf.split_first() else {
        return Err(PgError::new(SqlState::PROTOCOL_VIOLATION, "insufficient data left in message"));
    };
    if version != 1 {
        return Err(PgError::internal(format!("unsupported jsonpath version number: {version}")));
    }
    super::canonicalize(&codec.decode(text)?).map(Datum::Text)
}

pub fn send(codec: TextCodec, d: &Datum) -> Result<Vec<u8>> {
    let Datum::Text(path) = d else { return Err(type_mismatch("jsonpath", d)) };
    let mut out = vec![1];
    out.extend_from_slice(&codec.encode(path)?);
    Ok(out)
}

/// Evaluate with the arguments `(target, path [, vars, silent])` and hand the result to `use_it`.
fn run<T>(args: &[Datum], ctx: &FuncCtx, use_tz: bool, silent: bool, exists_only: bool, use_it: impl FnOnce(bool, Found) -> Result<T>) -> Result<T> {
    let jsonb = |i: usize| match args.get(i) {
        Some(Datum::Jsonb(j)) => Ok(j),
        other => Err(type_mismatch("jsonb", other.unwrap_or(&Datum::Null))),
    };
    let target = jsonb(0)?;
    let path = match args.get(1) {
        Some(Datum::Text(p)) => parse(p)?,
        other => return Err(type_mismatch("jsonpath", other.unwrap_or(&Datum::Null))),
    };
    let vars = if args.len() > 2 { Vars::from_object(jsonb(2)?)? } else { Vars::default() };
    let zone = Zone { io: ctx.io, use_tz, ctype: ctx.env.database_text().ctype };
    let evaluate = if exists_only { execute_exists } else { execute };
    let encoding = ctx.env.database_text().encoding;
    let mut found = evaluate(&path, Item::Json(Cow::Borrowed(target)), &vars, zone, encoding, silent)?;
    for warning in found.warnings.drain(..) {
        ctx.session.notice(warning);
    }
    use_it(path.strict, found)
}

fn silent_arg(args: &[Datum]) -> bool {
    matches!(args.get(3), Some(Datum::Bool(true)))
}

fn exists(args: &[Datum], ctx: &FuncCtx, tz: bool, silent: bool) -> Result<Datum> {
    run(args, ctx, tz, silent, true, |strict, found| {
        // Strict mode reads the whole sequence, so an error after an item still counts.
        Ok(if found.suppressed && (strict || found.items.is_empty()) {
            Datum::Null
        } else {
            Datum::Bool(!found.items.is_empty())
        })
    })
}

fn matches(args: &[Datum], ctx: &FuncCtx, tz: bool, silent: bool) -> Result<Datum> {
    run(args, ctx, tz, silent, false, |_, found| {
        if !found.suppressed {
            if let [Item::Json(j)] = found.items.as_slice() {
                match j.as_ref() {
                    Jsonb::Bool(b) => return Ok(Datum::Bool(*b)),
                    Jsonb::Null => return Ok(Datum::Null),
                    _ => {}
                }
            }
        }
        if silent {
            return Ok(Datum::Null);
        }
        Err(PgError::new(SqlState(*b"22038"), "single boolean result is expected"))
    })
}

fn items(args: &[Datum], ctx: &FuncCtx, tz: bool) -> Result<Vec<Jsonb>> {
    run(args, ctx, tz, silent_arg(args), false, |_, found| found.items.iter().map(Item::to_jsonb).collect())
}

fn query(args: &[Datum], ctx: &FuncCtx, tz: bool) -> Result<SetIter> {
    Ok(Box::new(items(args, ctx, tz)?.into_iter().map(|j| Ok(Datum::Jsonb(j)))))
}

fn query_array(args: &[Datum], ctx: &FuncCtx, tz: bool) -> Result<Datum> {
    Ok(Datum::Jsonb(Jsonb::Array(items(args, ctx, tz)?)))
}

fn query_first(args: &[Datum], ctx: &FuncCtx, tz: bool) -> Result<Datum> {
    Ok(items(args, ctx, tz)?.into_iter().next().map_or(Datum::Null, Datum::Jsonb))
}

/// Function registry hook.
pub(crate) fn lookup(proc: &BuiltinProc) -> Option<FuncImpl> {
    let f: ScalarFn = match proc.prosrc {
        "jsonb_path_query" => return Some(FuncImpl::Set(|a, c| query(a, c, false))),
        "jsonb_path_query_tz" => return Some(FuncImpl::Set(|a, c| query(a, c, true))),
        "jsonb_path_exists" => |a, c| exists(a, c, false, silent_arg(a)),
        "jsonb_path_exists_tz" => |a, c| exists(a, c, true, silent_arg(a)),
        "jsonb_path_exists_opr" => |a, c| exists(a, c, false, true),
        "jsonb_path_match" => |a, c| matches(a, c, false, silent_arg(a)),
        "jsonb_path_match_tz" => |a, c| matches(a, c, true, silent_arg(a)),
        "jsonb_path_match_opr" => |a, c| matches(a, c, false, true),
        "jsonb_path_query_array" => |a, c| query_array(a, c, false),
        "jsonb_path_query_array_tz" => |a, c| query_array(a, c, true),
        "jsonb_path_query_first" => |a, c| query_first(a, c, false),
        "jsonb_path_query_first_tz" => |a, c| query_first(a, c, true),
        _ => return None,
    };
    Some(FuncImpl::Scalar(f))
}
