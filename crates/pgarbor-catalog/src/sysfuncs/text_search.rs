//! Text-search inspection functions: `ts_lexize`, `ts_parse`, `ts_token_type`, `ts_debug` and
//! `get_current_ts_config` (PG `tsearch/wparser.c`, `dict.c`, `tsginidx.c`).

use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::array::Array;
use pgarbor_types::catalog_data::BuiltinProc;
use pgarbor_types::tslex::{parse, TOKEN_TYPES};
use pgarbor_types::{oids, Datum};

use super::CatalogCallCtx;
use crate::ddl::text_search::DEFAULT_PARSER_ROW;
use pgarbor_types::context::{RegKind, TypeEnv};

pub const NAMES: &[&str] = &["ts_lexize", "ts_parse", "ts_token_type", "ts_debug", "get_current_ts_config"];
pub const SET_NAMES: &[&str] = &["ts_parse", "ts_token_type", "ts_debug"];

pub fn call(ctx: &CatalogCallCtx, proc: &BuiltinProc, args: &[Datum]) -> Result<Datum> {
    match (proc.name, args) {
        ("get_current_ts_config", []) => Ok(Datum::Oid(current_config(ctx)?)),
        ("ts_lexize", [Datum::Oid(dictionary), Datum::Text(token)]) => lexize(ctx, *dictionary, token),
        ("ts_lexize", _) => Ok(Datum::Null),
        _ => Err(PgError::internal(format!("function {} is not a scalar text search function", proc.name))),
    }
}

pub fn call_set(ctx: &CatalogCallCtx, proc: &BuiltinProc, args: &[Datum]) -> Result<Vec<Datum>> {
    match (proc.name, args) {
        ("ts_token_type", [parser]) => {
            check_parser(ctx, parser)?;
            Ok(TOKEN_TYPES
                .iter()
                .enumerate()
                .map(|(i, (alias, description))| {
                    Datum::Record(vec![Datum::Int4(i as i32 + 1), text(alias), text(description)])
                })
                .collect())
        }
        ("ts_parse", [parser, Datum::Text(document)]) => {
            check_parser(ctx, parser)?;
            Ok(parse(document)?
                .into_iter()
                .map(|t| Datum::Record(vec![Datum::Int4(i32::from(t.kind)), text(t.text)]))
                .collect())
        }
        ("ts_debug", [Datum::Oid(config), Datum::Text(document)]) => debug(ctx, *config, document),
        ("ts_debug", [Datum::Text(document)]) => debug(ctx, current_config(ctx)?, document),
        _ => Err(PgError::internal(format!("unexpected arguments for function {}", proc.name))),
    }
}

fn text(value: &str) -> Datum {
    Datum::Text(value.to_string())
}

fn current_config(ctx: &CatalogCallCtx) -> Result<Oid> {
    let name = ctx
        .session
        .setting("default_text_search_config")?
        .ok_or_else(|| PgError::internal("default_text_search_config is not set"))?;
    ctx.env.reg_lookup_impl(RegKind::Config, &name)?.ok_or_else(|| {
        PgError::new(SqlState::UNDEFINED_OBJECT, format!("text search configuration \"{name}\" does not exist"))
    })
}

/// The parser argument, given as OID or name. Only the builtin parser exists.
fn check_parser(ctx: &CatalogCallCtx, parser: &Datum) -> Result<()> {
    match parser {
        Datum::Oid(oid) if *oid == DEFAULT_PARSER_ROW.0 => Ok(()),
        Datum::Oid(oid) => Err(PgError::internal(format!("cache lookup failed for text search parser {oid}"))),
        Datum::Text(name) => ctx.env.check_ts_parser_name(name),
        _ => Err(PgError::internal("invalid text search parser argument")),
    }
}

fn lexemes(ctx: &CatalogCallCtx, dictionary: Oid, token: &str) -> Result<Option<Vec<Datum>>> {
    let found = ctx.env.ts_dictionary(dictionary)?.lexize(TypeEnv::database_text(ctx.env).ctype, token);
    Ok(found.map(|list| list.into_iter().map(|l| Datum::Text(l.text)).collect()))
}

fn array(elem: Oid, items: Vec<Datum>) -> Datum {
    Datum::Array(Box::new(Array::from_vec(elem, items)))
}

fn lexize(ctx: &CatalogCallCtx, dictionary: Oid, token: &str) -> Result<Datum> {
    Ok(lexemes(ctx, dictionary, token)?.map_or(Datum::Null, |items| array(oids::TEXT, items)))
}

fn debug(ctx: &CatalogCallCtx, config: Oid, document: &str) -> Result<Vec<Datum>> {
    let Some(config) = ctx.env.ts_config_by_oid(config) else {
        return Ok(Vec::new());
    };
    check_parser(ctx, &Datum::Oid(config.parser))?;
    let mut rows = Vec::new();
    for token in parse(document)? {
        let (alias, description) = TOKEN_TYPES[usize::from(token.kind) - 1];
        let chain = config.mappings.get(&i32::from(token.kind)).map_or(&[][..], Vec::as_slice);
        // The first dictionary that recognizes the token, else the first of the chain.
        let mut used = chain.first().map(|&d| (d, None));
        for &dictionary in chain {
            if let Some(found) = lexemes(ctx, dictionary, token.text)? {
                used = Some((dictionary, Some(found)));
                break;
            }
        }
        let (dictionary, found) = match used {
            Some((d, found)) => (Datum::Oid(d), found.map_or(Datum::Null, |f| array(oids::TEXT, f))),
            None => (Datum::Null, Datum::Null),
        };
        rows.push(Datum::Record(vec![
            text(alias),
            text(description),
            text(token.text),
            array(oids::REGDICTIONARY, chain.iter().map(|&d| Datum::Oid(d)).collect()),
            dictionary,
            found,
        ]));
    }
    Ok(rows)
}
