//! JSON lexer/parser with PostgreSQL's exact error reporting (TYPE-08). Lease TYP-32.
//!
//! PG18 reference: `src/common/jsonapi.c` (`json_lex`, `json_lex_string`, `json_lex_number`,
//! `parse_scalar`, `parse_object`, `parse_array`, `json_errdetail`), `utils/adt/jsonfuncs.c`
//! (`json_errsave_error`, `report_json_context`).
//!
//! Grammar: RFC 8259 JSON as PG accepts it: whitespace = space, \t, \n, \r; numbers `-?(0|[1-9]\d*)(\.\d+)?([eE][+-]?\d+)?`;
//! literals `true`, `false`, `null` (case-sensitive); strings with escapes `\" \\ \/ \b \f \n \r \t \uXXXX`
//! (surrogate pairs combined). Nesting depth limit: PG uses stack-depth checks; use 128 levels → 54001
//! `stack depth limit exceeded`.
//!
//! Every syntax error is 22P02 `invalid input syntax for type json` with a DETAIL (exact text below).
//! PG also sends CONTEXT `JSON data, line 1: <input up to the error>`; `PgError` has no context field
//! in contract v1 (amendment `pgarbor-types-02-error-context` requests one), so omit it.
//! DETAIL texts (oracle-verified):
//! - unexpected end: `The input string ended unexpectedly.` (`'[1,2'`, `''`)
//! - bad token: `Token "a" is invalid.` (token = maximal run of non-delimiter chars: `'{a'` → `a`,
//!   `'01'` → `01`, `'1.'` → `1.`, `'tru'` → `tru`, `'"abc'` (unterminated) → `"abc`, trailing `'[1,2] x'` → `x`)
//! - `Expected ":", but found "1".`; `Expected JSON value, but found "}".`;
//!   `Expected "," or "]", but found "x".`; `Expected "," or "}", but found "x".`;
//!   `Expected string, but found "1".`; `Expected string or "}", but found "1".`;
//!   `Expected array element or "]", but found "x".`; `Expected end of input, but found "x".`
//! - escapes: `Escape sequence "\x" is invalid.`; `"\u" must be followed by four hexadecimal digits.`;
//!   `Unicode high surrogate must not follow a high surrogate.`; `Unicode low surrogate must follow a high surrogate.`
//! - control char in string: `Character with value 0x0a must be escaped.`
//! - `\u0000` is accepted by `json` (kept verbatim) but rejected when converting to text/jsonb:
//!   22P05 `unsupported Unicode escape sequence`, DETAIL `\u0000 cannot be converted to text.`
//!
//! Implementation notes (worker-level, not contract):
//! - PG's `json_in` validates with `need_escapes = false`: escapes are checked for syntax only, so lone
//!   surrogates and `\u0000` are accepted. PG's `jsonb_in` and the json functions (`need_escapes = true`)
//!   also enforce surrogate pairing and reject `\u0000`. `validate_json` follows the first rule; `parse_jsonb` and
//!   `parse_json_value` follow the second. The `'"\ud83d"'` acceptance line therefore applies to jsonb, not json.
//! - The parser is iterative; the conservative 128-level limit also protects recursive consumers,
//!   cloning and destruction on a 2 MiB stack (amendment pgarbor-types-05-json-depth-safety).
//! - Error ordering follows PG: each token is lexed when the previous one is consumed, a scalar's semantic
//!   action (number conversion) runs after the following token is lexed, and the top-level end check is last.
use super::{jsonb_key_cmp_in, Jsonb};
use crate::numeric::io::parse_numeric;
use crate::text::encoding::{name_of, UTF8};
use pgarbor_common::{PgError, Result, SqlState};

/// Maximum open containers (PG `check_stack_depth` analogue; see module docs).
const MAX_DEPTH: usize = 128;

/// Validate `json` input text (PG `json_in`), subject to the documented nesting limit. The 54001 hint
/// names the default `max_stack_depth`; a session passes its own to [`validate_json_in`].
// CONTRACT
pub fn validate_json(s: &str) -> Result<()> {
    validate_json_in(DEFAULT_STACK_DEPTH_KB, s)
}

/// [`validate_json`] under a session's `max_stack_depth` (kB), which its 54001 hint names.
pub fn validate_json_in(stack_kb: u32, s: &str) -> Result<()> {
    run::<ValidateBuilder>(UTF8, stack_kb, s)
}

/// Parse text into a normalized `Jsonb` (PG `jsonb_in`): duplicate keys → last wins, keys sorted,
/// numbers parsed with `numeric::io::parse_numeric`, `\u0000` → 22P05 (see module docs).
// CONTRACT
pub fn parse_jsonb(s: &str) -> Result<Jsonb> {
    parse_jsonb_in(UTF8, DEFAULT_STACK_DEPTH_KB, s)
}

/// [`parse_jsonb`] in a database with `encoding`, which may lack the character of a `\u` escape, under a
/// session's `max_stack_depth` (kB).
pub fn parse_jsonb_in(encoding: i32, stack_kb: u32, s: &str) -> Result<Jsonb> {
    run::<JsonbBuilder>(encoding, stack_kb, s)
}

/// Parse `json` text into a NON-normalized tree for json functions (`json_each`, `->` on json):
/// object members in input order, duplicates kept, as `(key, value)` pairs.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub enum JsonValue {
    Null,
    Bool(bool),
    /// Number exactly as written in the input (`1.0e2` stays `1.0e2`).
    Number(String),
    String(String),
    Array(Vec<JsonValue>),
    Object(Vec<(String, JsonValue)>),
}

/// Parse `json` text preserving order/duplicates/number spelling (see `JsonValue`).
// CONTRACT
pub fn parse_json_value(s: &str) -> Result<JsonValue> {
    parse_json_value_in(UTF8, DEFAULT_STACK_DEPTH_KB, s)
}

/// [`parse_json_value`] in a database with `encoding`, which may lack the character of a `\u` escape,
/// under a session's `max_stack_depth` (kB).
pub fn parse_json_value_in(encoding: i32, stack_kb: u32, s: &str) -> Result<JsonValue> {
    run::<ValueBuilder>(encoding, stack_kb, s)
}

/// Whether any object in the value repeats a key.
pub fn has_duplicate_keys(v: &JsonValue) -> bool {
    let mut stack = vec![v];
    while let Some(v) = stack.pop() {
        match v {
            JsonValue::Array(items) => stack.extend(items),
            JsonValue::Object(pairs) => {
                let mut seen = std::collections::HashSet::new();
                if !pairs.iter().all(|(k, _)| seen.insert(k.as_str())) {
                    return true;
                }
                stack.extend(pairs.iter().map(|(_, v)| v));
            }
            _ => {}
        }
    }
    false
}

/// Escape a string as a JSON string literal including quotes (PG `escape_json`):
/// `"` → `\"`, `\` → `\\`, \b \f \n \r \t, other chars < 0x20 → `\u00XX` (lowercase hex), rest raw.
pub fn escape_json(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0C}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

// ---------------------------------------------------------------------------------------------
// Builders: what the parser produces for each value. `DECODE` mirrors PG's `need_escapes`.
// ---------------------------------------------------------------------------------------------

trait Builder {
    type Value;
    /// Decode string contents and apply the surrogate / `\u0000` rules (PG `need_escapes`).
    const DECODE: bool;
    fn null() -> Self::Value;
    fn boolean(b: bool) -> Self::Value;
    /// `lit` is the number exactly as written in the input.
    fn number(lit: &str) -> Result<Self::Value>;
    fn string(s: String) -> Self::Value;
    fn array(items: Vec<Self::Value>) -> Self::Value;
    fn object(encoding: i32, pairs: Vec<(String, Self::Value)>) -> Self::Value;
}

/// `json_in`: syntax check only.
struct ValidateBuilder;

impl Builder for ValidateBuilder {
    type Value = ();
    const DECODE: bool = false;
    fn null() {}
    fn boolean(_b: bool) {}
    fn number(_lit: &str) -> Result<()> {
        Ok(())
    }
    fn string(_s: String) {}
    fn array(_items: Vec<()>) {}
    fn object(_encoding: i32, _pairs: Vec<(String, ())>) {}
}

/// Order- and duplicate-preserving tree for json functions.
struct ValueBuilder;

impl Builder for ValueBuilder {
    type Value = JsonValue;
    const DECODE: bool = true;
    fn null() -> JsonValue {
        JsonValue::Null
    }
    fn boolean(b: bool) -> JsonValue {
        JsonValue::Bool(b)
    }
    fn number(lit: &str) -> Result<JsonValue> {
        Ok(JsonValue::Number(lit.to_string()))
    }
    fn string(s: String) -> JsonValue {
        JsonValue::String(s)
    }
    fn array(items: Vec<JsonValue>) -> JsonValue {
        JsonValue::Array(items)
    }
    fn object(_encoding: i32, pairs: Vec<(String, JsonValue)>) -> JsonValue {
        JsonValue::Object(pairs)
    }
}

/// Normalized jsonb tree (`jsonb_in`).
struct JsonbBuilder;

impl Builder for JsonbBuilder {
    type Value = Jsonb;
    const DECODE: bool = true;
    fn null() -> Jsonb {
        Jsonb::Null
    }
    fn boolean(b: bool) -> Jsonb {
        Jsonb::Bool(b)
    }
    fn number(lit: &str) -> Result<Jsonb> {
        parse_numeric(lit).map(Jsonb::Number)
    }
    fn string(s: String) -> Jsonb {
        Jsonb::String(s)
    }
    fn array(items: Vec<Jsonb>) -> Jsonb {
        Jsonb::Array(items)
    }
    fn object(encoding: i32, pairs: Vec<(String, Jsonb)>) -> Jsonb {
        normalize_object(encoding, pairs)
    }
}

/// jsonb object normalization: stable sort by jsonb key order, then the LAST duplicate wins.
fn normalize_object(encoding: i32, mut pairs: Vec<(String, Jsonb)>) -> Jsonb {
    pairs.sort_by(|a, b| jsonb_key_cmp_in(encoding, &a.0, &b.0));
    let mut out: Vec<(String, Jsonb)> = Vec::with_capacity(pairs.len());
    for (k, v) in pairs {
        if let Some(last) = out.last_mut()
            && last.0 == k {
                last.1 = v;
                continue;
            }
        out.push((k, v));
    }
    Jsonb::Object(out)
}

// ---------------------------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------------------------

/// PG's default `max_stack_depth`, in kB, for entry points that have no session.
pub(crate) const DEFAULT_STACK_DEPTH_KB: u32 = 2048;

fn depth_error(stack_kb: u32) -> PgError {
    PgError::new(SqlState::STATEMENT_TOO_COMPLEX, "stack depth limit exceeded").with_hint(format!(
        "Increase the configuration parameter \"max_stack_depth\" (currently {stack_kb}kB), after ensuring the platform's stack depth limit is adequate."
    ))
}

/// 22P05 for a `\u` escape of a character the database encoding does not have.
pub(super) fn not_in_encoding(encoding: i32) -> PgError {
    PgError::new(SqlState::UNTRANSLATABLE_CHARACTER, "unsupported Unicode escape sequence").with_detail(format!(
        "Unicode escape value could not be translated to the server's encoding {}.",
        name_of(encoding)
    ))
}

#[path = "parse_lex.rs"]
mod parse_lex;

use parse_lex::{Ctx, Kind, Scanner};

// ---------------------------------------------------------------------------------------------
// Parser (jsonapi.c parse_scalar / parse_object / parse_array, made iterative)
// ---------------------------------------------------------------------------------------------

/// An open container while parsing.
enum Frame<V> {
    Array(Vec<V>),
    /// Collected members plus the key of the member whose value is being parsed.
    Object(Vec<(String, V)>, String),
}

fn run<B: Builder>(encoding: i32, stack_kb: u32, src: &str) -> Result<B::Value> {
    let mut sc = Scanner::new(encoding, src, B::DECODE)?;
    let mut stack: Vec<Frame<B::Value>> = Vec::new();

    'value: loop {
        // Start of a value at the current token.
        let mut done: B::Value = match sc.cur.kind {
            Kind::ObjStart => {
                if stack.len() >= MAX_DEPTH {
                    return Err(depth_error(stack_kb));
                }
                sc.advance()?;
                match sc.cur.kind {
                    Kind::Str => {
                        let key = sc.take_key()?;
                        stack.push(Frame::Object(Vec::new(), key));
                        continue 'value;
                    }
                    Kind::ObjEnd => {
                        sc.advance()?;
                        B::object(encoding, Vec::new())
                    }
                    _ => return Err(sc.report(Ctx::ObjectStart)),
                }
            }
            Kind::ArrStart => {
                if stack.len() >= MAX_DEPTH {
                    return Err(depth_error(stack_kb));
                }
                sc.advance()?;
                if sc.cur.kind == Kind::ArrEnd {
                    sc.advance()?;
                    B::array(Vec::new())
                } else {
                    stack.push(Frame::Array(Vec::new()));
                    continue 'value;
                }
            }
            Kind::Str => {
                let s = std::mem::take(&mut sc.cur.text);
                sc.advance()?;
                B::string(s)
            }
            Kind::Num => {
                let (s, e) = (sc.cur.start, sc.cur.end);
                sc.advance()?;
                B::number(sc.slice(s, e))?
            }
            Kind::True => {
                sc.advance()?;
                B::boolean(true)
            }
            Kind::False => {
                sc.advance()?;
                B::boolean(false)
            }
            Kind::Null => {
                sc.advance()?;
                B::null()
            }
            _ => return Err(sc.report(Ctx::Value)),
        };

        // A value is complete: attach it to its parent, closing containers as needed.
        loop {
            match stack.last_mut() {
                None => {
                    if sc.cur.kind != Kind::End {
                        return Err(sc.report(Ctx::End));
                    }
                    return Ok(done);
                }
                Some(Frame::Array(items)) => {
                    items.push(done);
                    if sc.cur.kind == Kind::Comma {
                        sc.advance()?;
                        continue 'value;
                    }
                    sc.expect(Kind::ArrEnd, Ctx::ArrayNext)?;
                    let Some(Frame::Array(items)) = stack.pop() else {
                        return Err(PgError::internal("json parser frame stack corrupted"));
                    };
                    done = B::array(items);
                }
                Some(Frame::Object(pairs, key)) => {
                    pairs.push((std::mem::take(key), done));
                    if sc.cur.kind == Kind::Comma {
                        sc.advance()?;
                        if sc.cur.kind != Kind::Str {
                            return Err(sc.report(Ctx::String));
                        }
                        *key = sc.take_key()?;
                        continue 'value;
                    }
                    sc.expect(Kind::ObjEnd, Ctx::ObjectNext)?;
                    let Some(Frame::Object(pairs, _)) = stack.pop() else {
                        return Err(PgError::internal("json parser frame stack corrupted"));
                    };
                    done = B::object(encoding, pairs);
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "parse_tests.rs"]
mod tests;
