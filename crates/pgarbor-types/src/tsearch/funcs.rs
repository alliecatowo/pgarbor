//! The SQL functions and operators of text search.
use super::build::{self, config_of, Draft, Morph};
use super::headline::{self, Options};
use super::matching::matches;
use super::query::{combine, distance_error, Node, Op, TsQuery, MAX_DISTANCE};
use super::vector::{pos_of, weight_of, Lexeme, TsVector};
use super::{rank, rewrite, weight_letter, ConfigDef, TsResult};
use crate::tslex::parser;
use crate::array::Array;
use crate::catalog_data::BuiltinProc;
use crate::context::FuncCtx;
use crate::datum::{type_mismatch, Datum};
use crate::func::{FuncImpl, ScalarFn, SetFn, SetIter};
use crate::json::parse::{parse_json_value, JsonValue};
use crate::json::Jsonb;
use crate::oids;
use pgarbor_common::{PgError, SqlState};
use std::collections::BTreeMap;

fn vector(d: &Datum) -> TsResult<&TsVector> {
    match d {
        Datum::TsVector(v) => Ok(v),
        other => Err(type_mismatch("tsvector", other)),
    }
}
fn query(d: &Datum) -> TsResult<&TsQuery> {
    match d {
        Datum::TsQuery(q) => Ok(q),
        other => Err(type_mismatch("tsquery", other)),
    }
}
fn text(d: &Datum) -> TsResult<&str> {
    match d {
        Datum::Text(s) => Ok(s),
        other => Err(type_mismatch("text", other)),
    }
}
fn int(d: &Datum) -> TsResult<i32> {
    d.as_i32().ok_or_else(|| type_mismatch("integer", d))
}
fn oid(d: &Datum) -> TsResult<u32> {
    d.as_oid().ok_or_else(|| type_mismatch("oid", d))
}
fn array(d: &Datum) -> TsResult<&Array> {
    d.as_array().ok_or_else(|| type_mismatch("array", d))
}

fn new_vector(v: TsVector) -> Datum {
    Datum::TsVector(Box::new(v))
}
fn new_query(q: TsQuery) -> Datum {
    Datum::TsQuery(Box::new(q))
}
fn text_array(items: impl IntoIterator<Item = String>) -> Datum {
    Datum::array(Array::from_vec(oids::TEXT, items.into_iter().map(Datum::Text).collect()))
}

fn invalid(message: impl Into<String>) -> PgError {
    PgError::new(SqlState::INVALID_PARAMETER_VALUE, message)
}
fn null_element(message: &str) -> PgError {
    PgError::new(SqlState::NULL_VALUE_NOT_ALLOWED, message)
}

/// Split the optional leading `regconfig` argument, using the session default without it.
fn configured<'d>(args: &'d [Datum], explicit: bool, ctx: &FuncCtx) -> TsResult<(ConfigDef, &'d [Datum])> {
    let (id, rest) = match args.split_first() {
        Some((first, rest)) if explicit => (oid(first)?, rest),
        _ => (ctx.session.default_ts_config()?, args),
    };
    Ok((config_of(ctx, id)?, rest))
}

fn explicit_config(ctx: &FuncCtx) -> bool {
    ctx.arg_types.first().is_some_and(|t| t.oid == oids::REGCONFIG)
}

fn arg(args: &[Datum], i: usize) -> TsResult<&Datum> {
    args.get(i).ok_or_else(|| PgError::internal(format!("text search: missing argument {}", i + 1)))
}

// --- document and query construction ---------------------------------------------------------

fn to_tsvector(args: &[Datum], ctx: &FuncCtx) -> TsResult<Datum> {
    let (config, rest) = configured(args, explicit_config(ctx), ctx)?;
    Ok(new_vector(build::to_tsvector(ctx, &config, [text(arg(rest, 0)?)?])?))
}

#[derive(Clone, Copy)]
enum Flavor {
    Full,
    Plain,
    Phrase,
    Web,
}

fn make_query(args: &[Datum], ctx: &FuncCtx, flavor: Flavor) -> TsResult<Datum> {
    let (config, rest) = configured(args, explicit_config(ctx), ctx)?;
    let input = text(arg(rest, 0)?)?;
    let analyzer = build::analyzer(ctx, &config)?;
    let mut morph = Morph { ctx, analyzer: &analyzer, total: 0 };
    let whole = || super::query::Operand { word: input.to_string(), weight: 0, prefix: false };
    let draft: Option<Draft> = match flavor {
        Flavor::Full => TsQuery::parse(input)?.root.map(|root| morph.tree(&root)).transpose()?,
        Flavor::Plain if !input.is_empty() => Some(morph.operand(&whole(), Op::And)?),
        Flavor::Phrase if !input.is_empty() => Some(morph.operand(&whole(), Op::Phrase(1))?),
        Flavor::Web => build::web_query(&mut morph, input)?,
        _ => None,
    };
    Ok(new_query(build::finish_query(ctx, input, draft)?))
}

/// Strings of a `json` document in document order, selected by the flags of `json_to_tsvector`.
#[derive(Clone, Copy)]
struct Flags {
    string: bool,
    numeric: bool,
    boolean: bool,
    key: bool,
}

const STRINGS: Flags = Flags { string: true, numeric: false, boolean: false, key: false };

fn flags(value: &Jsonb) -> TsResult<Flags> {
    let hint = "Possible values are: \"string\", \"numeric\", \"boolean\", \"key\", and \"all\".";
    let items: &[Jsonb] = match value {
        Jsonb::Array(items) => items,
        Jsonb::Object(_) => return Err(invalid("wrong flag type, only arrays and scalars are allowed")),
        scalar => std::slice::from_ref(scalar),
    };
    let mut f = Flags { string: false, numeric: false, boolean: false, key: false };
    for item in items {
        let Jsonb::String(name) = item else {
            return Err(invalid("flag array element is not a string").with_hint(hint));
        };
        match name.to_ascii_lowercase().as_str() {
            "string" => f.string = true,
            "numeric" => f.numeric = true,
            "boolean" => f.boolean = true,
            "key" => f.key = true,
            "all" => f = Flags { string: true, numeric: true, boolean: true, key: true },
            _ => return Err(invalid(format!("wrong flag in flag array: \"{name}\"")).with_hint(hint)),
        }
    }
    Ok(f)
}

fn collect_jsonb(value: &Jsonb, f: Flags, out: &mut Vec<String>) -> TsResult<()> {
    match value {
        Jsonb::Null => {}
        Jsonb::Bool(b) if f.boolean => out.push(b.to_string()),
        Jsonb::Number(n) if f.numeric => {
            out.push(crate::numeric::io::format_numeric(n)?);
        }
        Jsonb::String(s) if f.string => out.push(s.clone()),
        Jsonb::Array(items) => {
            for v in items {
                collect_jsonb(v, f, out)?;
            }
        }
        Jsonb::Object(pairs) => {
            for (key, v) in pairs {
                if f.key {
                    out.push(key.clone());
                }
                collect_jsonb(v, f, out)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn collect_json(value: &JsonValue, f: Flags, out: &mut Vec<String>) {
    match value {
        JsonValue::Null => {}
        JsonValue::Bool(b) if f.boolean => out.push(b.to_string()),
        JsonValue::Number(n) if f.numeric => out.push(n.clone()),
        JsonValue::String(s) if f.string => out.push(s.clone()),
        JsonValue::Array(items) => items.iter().for_each(|v| collect_json(v, f, out)),
        JsonValue::Object(pairs) => {
            for (key, v) in pairs {
                if f.key {
                    out.push(key.clone());
                }
                collect_json(v, f, out);
            }
        }
        _ => {}
    }
}

/// `to_tsvector(json|jsonb)` and `json(b)_to_tsvector`.
fn json_vector(args: &[Datum], ctx: &FuncCtx) -> TsResult<Datum> {
    let (config, rest) = configured(args, explicit_config(ctx), ctx)?;
    let f = match rest.get(1) {
        Some(Datum::Jsonb(j)) => flags(j)?,
        _ => STRINGS,
    };
    let mut strings = Vec::new();
    match arg(rest, 0)? {
        Datum::Jsonb(j) => collect_jsonb(j, f, &mut strings)?,
        Datum::Json(s) => collect_json(&parse_json_value(s)?, f, &mut strings),
        other => return Err(type_mismatch("json", other)),
    }
    Ok(new_vector(build::to_tsvector(ctx, &config, strings.iter().map(String::as_str))?))
}

// --- headlines -------------------------------------------------------------------------------

fn json_headline(
    value: &JsonValue,
    f: &dyn Fn(&str) -> TsResult<String>,
    out: &mut String,
) -> TsResult<()> {
    let quote = |s: &str| crate::json::parse::escape_json(s);
    match value {
        JsonValue::Null => out.push_str("null"),
        JsonValue::Bool(b) => out.push_str(&b.to_string()),
        JsonValue::Number(n) => out.push_str(n),
        JsonValue::String(s) => out.push_str(&quote(&f(s)?)),
        JsonValue::Array(items) => {
            out.push('[');
            for (i, v) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                json_headline(v, f, out)?;
            }
            out.push(']');
        }
        JsonValue::Object(pairs) => {
            out.push('{');
            for (i, (key, v)) in pairs.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&quote(key));
                out.push(':');
                json_headline(v, f, out)?;
            }
            out.push('}');
        }
    }
    Ok(())
}

fn jsonb_headline(value: &Jsonb, f: &dyn Fn(&str) -> TsResult<String>) -> TsResult<Jsonb> {
    Ok(match value {
        Jsonb::String(s) => Jsonb::String(f(s)?),
        Jsonb::Array(items) => {
            Jsonb::Array(items.iter().map(|v| jsonb_headline(v, f)).collect::<TsResult<_>>()?)
        }
        Jsonb::Object(pairs) => Jsonb::Object(
            pairs
                .iter()
                .map(|(k, v)| Ok((k.clone(), jsonb_headline(v, f)?)))
                .collect::<TsResult<_>>()?,
        ),
        other => other.clone(),
    })
}

fn ts_headline(args: &[Datum], ctx: &FuncCtx) -> TsResult<Datum> {
    let (config, rest) = configured(args, explicit_config(ctx), ctx)?;
    let q = query(arg(rest, 1)?)?;
    let options = Options::parse(match rest.get(2) {
        Some(o) => text(o)?,
        None => "",
    })?;
    let one = |document: &str| headline::headline(ctx, &config, document, q, &options);
    Ok(match arg(rest, 0)? {
        Datum::Text(s) => Datum::Text(one(s)?),
        Datum::Jsonb(j) => Datum::Jsonb(jsonb_headline(j, &one)?),
        Datum::Json(s) => {
            let mut out = String::new();
            json_headline(&parse_json_value(s)?, &one, &mut out)?;
            Datum::Json(out)
        }
        other => return Err(type_mismatch("document", other)),
    })
}

// --- ranking ---------------------------------------------------------------------------------

fn weights(d: &Datum) -> TsResult<[f32; 4]> {
    let a = array(d)?;
    let bad = |message: &str| PgError::new(SqlState::ARRAY_SUBSCRIPT_ERROR, message);
    if a.dims.len() > 1 {
        return Err(bad("array of weight must be one-dimensional"));
    }
    if a.items.len() < 4 {
        return Err(bad("array of weight is too short"));
    }
    if a.items.iter().any(Datum::is_null) {
        return Err(null_element("array of weight must not contain nulls"));
    }
    let mut out = rank::DEFAULT_WEIGHTS;
    for (slot, item) in out.iter_mut().zip(&a.items) {
        let w = match item {
            Datum::Float4(w) => *w,
            other => return Err(type_mismatch("real", other)),
        };
        if w >= 0.0 {
            *slot = w;
        }
        if *slot > 1.0 {
            return Err(invalid("weight out of range"));
        }
    }
    Ok(out)
}

fn ranked(
    args: &[Datum],
    ctx: &FuncCtx,
    f: fn(&[f32; 4], &TsVector, &TsQuery, i32) -> f32,
) -> TsResult<Datum> {
    let weighted = ctx.arg_types.first().is_some_and(|t| t.oid != oids::TSVECTOR);
    let (w, rest) = match args.split_first() {
        Some((first, rest)) if weighted => (weights(first)?, rest),
        _ => (rank::DEFAULT_WEIGHTS, args),
    };
    let method = match rest.get(2) {
        Some(m) => int(m)?,
        None => 0,
    };
    Ok(Datum::Float4(f(&w, vector(arg(rest, 0)?)?, query(arg(rest, 1)?)?, method)))
}

// --- tsvector editing ------------------------------------------------------------------------

fn weight_code(c: u8) -> TsResult<u16> {
    match c {
        b'A' | b'a' => Ok(3),
        b'B' | b'b' => Ok(2),
        b'C' | b'c' => Ok(1),
        b'D' | b'd' => Ok(0),
        _ => Err(invalid(format!("unrecognized weight: \"{}\"", char::from(c)))),
    }
}

fn char_code(d: &Datum) -> TsResult<u8> {
    match d {
        Datum::Char(c) => Ok(*c),
        other => Err(type_mismatch("\"char\"", other)),
    }
}

/// The non-null elements of a text array.
fn strings(d: &Datum) -> TsResult<Vec<String>> {
    array(d)?.items.iter().filter(|i| !i.is_null()).map(|i| text(i).map(str::to_string)).collect()
}

fn setweight(args: &[Datum], _: &FuncCtx) -> TsResult<Datum> {
    let weight = weight_code(char_code(arg(args, 1)?)?)?;
    let only = args.get(2).map(strings).transpose()?;
    Ok(new_vector(vector(arg(args, 0)?)?.set_weight(weight, only.as_deref())))
}

fn ts_filter(args: &[Datum], _: &FuncCtx) -> TsResult<Datum> {
    let mut mask = 0u8;
    for item in &array(&args[1])?.items {
        if item.is_null() {
            return Err(null_element("weight array may not contain nulls"));
        }
        mask |= 1 << weight_code(char_code(item)?)?;
    }
    Ok(new_vector(vector(&args[0])?.filter(mask)))
}

fn array_to_tsvector(args: &[Datum], _: &FuncCtx) -> TsResult<Datum> {
    let mut lexemes = Vec::new();
    for item in &array(&args[0])?.items {
        if item.is_null() {
            return Err(null_element("lexeme array may not contain nulls"));
        }
        let word = text(item)?;
        if word.is_empty() {
            return Err(PgError::new(SqlState(*b"2200F"), "lexeme array may not contain empty strings"));
        }
        lexemes.push(Lexeme { word: word.to_string(), positions: Vec::new() });
    }
    Ok(new_vector(TsVector::from_lexemes(lexemes)?))
}

fn iterate(rows: Vec<Datum>) -> SetIter {
    Box::new(rows.into_iter().map(Ok))
}

fn unnest(args: &[Datum], _: &FuncCtx) -> TsResult<SetIter> {
    let rows = vector(&args[0])?
        .lexemes()
        .iter()
        .map(|l| {
            let (positions, weights) = if l.positions.is_empty() {
                (Datum::Null, Datum::Null)
            } else {
                (
                    Datum::array(Array::from_vec(
                        oids::INT2,
                        l.positions.iter().map(|p| Datum::Int2(pos_of(*p) as i16)).collect(),
                    )),
                    text_array(l.positions.iter().map(|p| weight_letter(weight_of(*p)).to_string())),
                )
            };
            Datum::record(vec![Datum::Text(l.word.clone()), positions, weights])
        })
        .collect();
    Ok(iterate(rows))
}

// --- parser and dictionaries -----------------------------------------------------------------

/// The only parser is `default`.
fn check_parser(d: &Datum) -> TsResult<()> {
    match d {
        Datum::Oid(id) if *id == super::config::DEFAULT_PARSER => Ok(()),
        Datum::Oid(id) => Err(PgError::internal(format!("cache lookup failed for text search parser {id}"))),
        Datum::Text(name) if name == "default" || name == "pg_catalog.default" => Ok(()),
        Datum::Text(name) => Err(PgError::new(
            SqlState::UNDEFINED_OBJECT,
            format!("text search parser \"{name}\" does not exist"),
        )),
        other => Err(type_mismatch("parser", other)),
    }
}

fn token_types(args: &[Datum], _: &FuncCtx) -> TsResult<SetIter> {
    check_parser(&args[0])?;
    let rows = parser::TOKEN_TYPES
        .iter()
        .enumerate()
        .map(|(i, (alias, description))| {
            Datum::record(vec![Datum::Int4(i as i32 + 1), Datum::text(*alias), Datum::text(*description)])
        })
        .collect();
    Ok(iterate(rows))
}

fn ts_parse(args: &[Datum], ctx: &FuncCtx) -> TsResult<SetIter> {
    check_parser(&args[0])?;
    let rows = parser::parse_in(ctx.env.database_text().encoding, text(&args[1])?)?
        .into_iter()
        .map(|t| Datum::record(vec![Datum::Int4(i32::from(t.kind)), Datum::text(t.text)]))
        .collect();
    Ok(iterate(rows))
}

fn ts_debug(args: &[Datum], ctx: &FuncCtx) -> TsResult<SetIter> {
    let (config, rest) = configured(args, explicit_config(ctx), ctx)?;
    let dictionaries = |ids: &[u32]| {
        Datum::array(Array::from_vec(oids::REGDICTIONARY, ids.iter().map(|d| Datum::Oid(*d)).collect()))
    };
    let mut rows = Vec::new();
    for token in parser::parse_in(ctx.env.database_text().encoding, text(arg(rest, 0)?)?)? {
        let (alias, description) = parser::TOKEN_TYPES[usize::from(token.kind) - 1];
        let chain = config.mappings.get(&i32::from(token.kind)).map_or(&[][..], Vec::as_slice);
        let (dictionary, lexemes) = match build::lexize_token(ctx, &config, token.kind, token.text)? {
            Some((id, lexemes)) => (Datum::Oid(id), text_array(lexemes)),
            None => (Datum::Null, Datum::Null),
        };
        rows.push(Datum::record(vec![
            Datum::text(alias),
            Datum::text(description),
            Datum::text(token.text),
            dictionaries(chain),
            dictionary,
            lexemes,
        ]));
    }
    Ok(iterate(rows))
}

fn ts_lexize(args: &[Datum], ctx: &FuncCtx) -> TsResult<Datum> {
    let dictionary = build::dictionary_of(ctx, oid(&args[0])?)?;
    Ok(build::lexize(ctx, &dictionary, text(&args[1])?).map_or(Datum::Null, text_array))
}

// --- statistics and rewriting from a query ---------------------------------------------------
//
// The executor runs the query text and passes the result here.

/// Whether a builtin takes SQL text that the executor has to run.
pub fn takes_query(proc: &BuiltinProc) -> bool {
    matches!(proc.prosrc, "ts_stat1" | "ts_stat2" | "tsquery_rewrite_query")
}

/// The rows of `ts_stat` over the result of its query.
pub fn ts_stat(types: &[u32], rows: &[Vec<Datum>], weights: Option<&str>) -> TsResult<Vec<Datum>> {
    if types != [oids::TSVECTOR] {
        return Err(invalid("ts_stat query must return one tsvector column"));
    }
    let mask = weights.map(|w| {
        w.bytes().filter_map(|c| weight_code(c).ok()).fold(0u8, |m, w| m | 1 << w)
    });
    let mut stats: BTreeMap<String, (i32, i32)> = BTreeMap::new();
    for row in rows {
        let Some(Datum::TsVector(v)) = row.first() else { continue };
        for l in v.lexemes() {
            let entries = match mask {
                Some(mask) => l.positions.iter().filter(|p| mask & (1 << weight_of(**p)) != 0).count(),
                None => l.positions.len().max(1),
            };
            if entries == 0 {
                continue;
            }
            let slot = stats.entry(l.word.clone()).or_default();
            slot.0 = slot.0.saturating_add(1);
            slot.1 = slot.1.saturating_add(entries as i32);
        }
    }
    // PostgreSQL walks its lexeme tree from the largest word down.
    Ok(stats
        .into_iter()
        .rev()
        .map(|(word, (docs, entries))| {
            Datum::record(vec![Datum::Text(word), Datum::Int4(docs), Datum::Int4(entries)])
        })
        .collect())
}

/// `ts_rewrite(query, sql)`: the (target, substitute) rows of its query, applied as they are read.
pub struct TsRewriteRows(rewrite::Rewriter);

impl TsRewriteRows {
    /// `types` are the result column types of the rule query.
    pub fn new(base: &Datum, types: &[u32]) -> TsResult<Self> {
        if types != [oids::TSQUERY, oids::TSQUERY] {
            return Err(invalid("ts_rewrite query must return two tsquery columns"));
        }
        Ok(Self(rewrite::Rewriter::new(query(base)?)))
    }

    /// Nothing is left to rewrite, so no further rows are needed.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn apply(&mut self, rows: &[Vec<Datum>]) -> TsResult<()> {
        for row in rows {
            if let [Datum::TsQuery(target), Datum::TsQuery(substitute)] = row.as_slice() {
                self.0.apply(target, substitute, true)?;
            }
        }
        Ok(())
    }

    pub fn finish(self) -> TsResult<Datum> {
        Ok(new_query(self.0.finish()?))
    }
}

fn ts_rewrite(args: &[Datum], _: &FuncCtx) -> TsResult<Datum> {
    let (original, target) = (query(&args[0])?, query(&args[1])?);
    // With nothing to look for, the query comes back as it was, not in canonical order.
    if target.root.is_none() {
        return Ok(args[0].clone());
    }
    let mut rewriter = rewrite::Rewriter::new(original);
    rewriter.apply(target, query(&args[2])?, false)?;
    Ok(new_query(rewriter.finish()?))
}

// --- queries ---------------------------------------------------------------------------------

fn tsquery_phrase(args: &[Datum], _: &FuncCtx) -> TsResult<Datum> {
    let distance = match args.get(2) {
        Some(d) => int(d)?,
        None => 1,
    };
    if !(0..=MAX_DISTANCE).contains(&distance) {
        return Err(distance_error());
    }
    Ok(new_query(combine(query(&args[0])?, query(&args[1])?, Op::Phrase(distance as u16))?))
}

fn tsquery_not(args: &[Datum], _: &FuncCtx) -> TsResult<Datum> {
    let root = query(&args[0])?.root.clone().map(Node::negate);
    Ok(new_query(TsQuery::checked(root)?))
}

macro_rules! compare {
    ($get:ident, $test:ident) => {
        |args, _| Ok(Datum::Bool($get(&args[0])?.pg_cmp($get(&args[1])?).$test()))
    };
}

fn cstring(args: &[Datum]) -> TsResult<&str> {
    args.first().and_then(Datum::as_str).ok_or_else(|| PgError::internal("text search input without text"))
}

fn needs_executor() -> PgError {
    PgError::unimplemented(super::LEASE, "running a query from a text search function here")
}

fn scalar(proc: &BuiltinProc) -> Option<ScalarFn> {
    Some(match proc.prosrc {
        "tsvector_lt" => compare!(vector, is_lt),
        "tsvector_le" => compare!(vector, is_le),
        "tsvector_eq" => compare!(vector, is_eq),
        "tsvector_ne" => compare!(vector, is_ne),
        "tsvector_ge" => compare!(vector, is_ge),
        "tsvector_gt" => compare!(vector, is_gt),
        "tsvector_cmp" => |a, _| Ok(Datum::Int4(vector(&a[0])?.pg_cmp(vector(&a[1])?) as i32)),
        "tsquery_lt" => compare!(query, is_lt),
        "tsquery_le" => compare!(query, is_le),
        "tsquery_eq" => compare!(query, is_eq),
        "tsquery_ne" => compare!(query, is_ne),
        "tsquery_ge" => compare!(query, is_ge),
        "tsquery_gt" => compare!(query, is_gt),
        "tsquery_cmp" => |a, _| Ok(Datum::Int4(query(&a[0])?.pg_cmp(query(&a[1])?) as i32)),
        "ts_match_vq" => |a, _| Ok(Datum::Bool(matches(vector(&a[0])?, query(&a[1])?))),
        "ts_match_qv" => |a, _| Ok(Datum::Bool(matches(vector(&a[1])?, query(&a[0])?))),
        "ts_match_tt" => |a, ctx| {
            let config = config_of(ctx, ctx.session.default_ts_config()?)?;
            let document = build::to_tsvector(ctx, &config, [text(&a[0])?])?;
            let input = text(&a[1])?;
            let analyzer = build::analyzer(ctx, &config)?;
    let mut morph = Morph { ctx, analyzer: &analyzer, total: 0 };
            let whole = super::query::Operand { word: input.to_string(), weight: 0, prefix: false };
            let draft = (!input.is_empty()).then(|| morph.operand(&whole, Op::And)).transpose()?;
            let q = build::finish_query(ctx, input, draft)?;
            Ok(Datum::Bool(matches(&document, &q)))
        },
        "ts_match_tq" => |a, ctx| {
            let config = config_of(ctx, ctx.session.default_ts_config()?)?;
            let document = build::to_tsvector(ctx, &config, [text(&a[0])?])?;
            Ok(Datum::Bool(matches(&document, query(&a[1])?)))
        },
        "tsvector_length" => |a, _| Ok(Datum::Int4(vector(&a[0])?.len() as i32)),
        "tsvector_strip" => |a, _| Ok(new_vector(vector(&a[0])?.strip())),
        "tsvector_setweight" | "tsvector_setweight_by_filter" => setweight,
        "tsvector_concat" => |a, _| Ok(new_vector(vector(&a[0])?.concat(vector(&a[1])?)?)),
        "tsvector_delete_str" => |a, _| Ok(new_vector(vector(&a[0])?.delete(&[text(&a[1])?.to_string()]))),
        "tsvector_delete_arr" => |a, _| Ok(new_vector(vector(&a[0])?.delete(&strings(&a[1])?))),
        "tsvector_filter" => ts_filter,
        "tsvector_to_array" => {
            |a, _| Ok(text_array(vector(&a[0])?.lexemes().iter().map(|l| l.word.clone())))
        }
        "array_to_tsvector" => array_to_tsvector,
        "tsquery_and" => |a, _| Ok(new_query(combine(query(&a[0])?, query(&a[1])?, Op::And)?)),
        "tsquery_or" => |a, _| Ok(new_query(combine(query(&a[0])?, query(&a[1])?, Op::Or)?)),
        "tsquery_not" => tsquery_not,
        "tsquery_phrase" | "tsquery_phrase_distance" => tsquery_phrase,
        "tsq_mcontains" => |a, _| Ok(Datum::Bool(query(&a[0])?.contains(query(&a[1])?))),
        "tsq_mcontained" => |a, _| Ok(Datum::Bool(query(&a[1])?.contains(query(&a[0])?))),
        "tsquery_numnode" => |a, _| Ok(Datum::Int4(query(&a[0])?.numnode() as i32)),
        "tsquerytree" => |a, _| Ok(Datum::Text(query(&a[0])?.querytree())),
        "tsquery_rewrite" => ts_rewrite,
        "to_tsvector_byid" | "to_tsvector" => to_tsvector,
        "to_tsquery_byid" | "to_tsquery" => |a, c| make_query(a, c, Flavor::Full),
        "plainto_tsquery_byid" | "plainto_tsquery" => |a, c| make_query(a, c, Flavor::Plain),
        "phraseto_tsquery_byid" | "phraseto_tsquery" => |a, c| make_query(a, c, Flavor::Phrase),
        "websearch_to_tsquery_byid" | "websearch_to_tsquery" => |a, c| make_query(a, c, Flavor::Web),
        "jsonb_string_to_tsvector" | "json_string_to_tsvector" | "jsonb_string_to_tsvector_byid"
        | "json_string_to_tsvector_byid" | "jsonb_to_tsvector" | "jsonb_to_tsvector_byid"
        | "json_to_tsvector" | "json_to_tsvector_byid" => json_vector,
        p if p.starts_with("ts_headline") => ts_headline,
        "ts_rank_wttf" | "ts_rank_wtt" | "ts_rank_ttf" | "ts_rank_tt" => {
            |a, c| ranked(a, c, rank::rank)
        }
        "ts_rankcd_wttf" | "ts_rankcd_wtt" | "ts_rankcd_ttf" | "ts_rankcd_tt" => {
            |a, c| ranked(a, c, rank::rank_cd)
        }
        "ts_lexize" => ts_lexize,
        "tsvectorin" => |a, _| Ok(Datum::TsVector(Box::new(TsVector::parse(cstring(a)?)?))),
        "tsvectorout" => |a, _| match a.first() {
            Some(Datum::TsVector(v)) => Ok(Datum::Text(v.output().into())),
            _ => Err(PgError::internal("tsvectorout without a tsvector")),
        },
        "tsqueryin" => |a, ctx| {
            let text = cstring(a)?;
            let q = TsQuery::parse(text)?;
            if let Some(n) = super::input_notice(&q, text) {
                ctx.session.notice(n);
            }
            Ok(new_query(q))
        },
        "tsqueryout" => |a, _| match a.first() {
            Some(Datum::TsQuery(q)) => Ok(Datum::Text(q.output().into())),
            _ => Err(PgError::internal("tsqueryout without a tsquery")),
        },
        "tsquery_rewrite_query" => |_, _| Err(needs_executor()),
        "get_current_ts_config" => |_, c| Ok(Datum::Oid(c.session.default_ts_config()?)),
        _ => return None,
    })
}

fn set_returning(proc: &BuiltinProc) -> Option<SetFn> {
    Some(match proc.prosrc {
        "tsvector_unnest" => unnest,
        "ts_token_type_byid" | "ts_token_type_byname" => token_types,
        "ts_parse_byid" | "ts_parse_byname" => ts_parse,
        "ts_stat1" | "ts_stat2" => |_, _| Err(needs_executor()),
        // `ts_debug` is SQL in PostgreSQL, so it has no internal name.
        _ if proc.name == "ts_debug" => ts_debug,
        _ => return None,
    })
}

pub(crate) fn lookup(proc: &BuiltinProc) -> Option<FuncImpl> {
    if proc.retset {
        set_returning(proc).map(FuncImpl::Set)
    } else {
        scalar(proc).map(FuncImpl::Scalar)
    }
}
