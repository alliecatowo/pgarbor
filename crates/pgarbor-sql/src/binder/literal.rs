//! Literals: `sqlparser::ast::Value` -> typed constants (SQL-08).
//! PG references: `parse_expr.c` (`make_const`), `parse_node.c` (`make_const`), `scan.l` (literal
//! lexing rules), `gram.y` `AexprConst`, `parse_type.c`/`parse_coerce.c` for typed literals.
//!
//! ## Typing rules (PG `make_const`)
//! * Integer literal `123`: `int4` if it fits in i32, else `int8` if it fits in i64, else `numeric`.
//!   `-` is a separate unary operator (`-5` = `-(5)`, constant folded to `-5` int4; `-2147483648` is
//!   int4 after folding because PG's lexer/grammar `doNegate` folds the sign into the literal: do the
//!   same for a unary minus applied directly to a numeric literal).
//! * Decimal/exponent literal `1.5`, `1e3`, `1.` -> `numeric` with scale from the text (`1.50` has
//!   scale 2; `1e3` numeric 1000, scale 0).
//! * Hex/octal/binary integer literals (`0x1F`, `0o17`, `0b101`, PG 16+) and `1_000` underscores:
//!   int4/int8/numeric by magnitude; sqlparser exposes them as `Value::Number` text or
//!   `HexStringLiteral`; follow `scan.l` (`integer_junk`, `numeric_junk` -> 42601 `trailing junk
//!   after numeric literal at or near "1a"`).
//! * String literal `'abc'` (also `E'..'`, `$$..$$`, `U&'..'`, national `N'..'`): type `unknown`
//!   with value `Datum::Text(decoded)`; represented as `BoundExpr::constant(Datum::Text(s),
//!   TypeId::UNKNOWN)`. Conversion to a concrete type happens in `coerce` (position-aware).
//!   `E'..'` escapes decoded here: `\n \t \r \b \f \\ \' \" \ooo \xhh \uXXXX \UXXXXXXXX`,
//!   invalid -> 22P05? (`invalid Unicode escape`, 22025 `invalid escape string`...). `U&'\0041'`
//!   with optional `UESCAPE`. Standard strings (`standard_conforming_strings=on`, the pinned
//!   setting) treat backslash literally; sqlparser already folds `''`.
//! * `NULL` -> `Const(Datum::Null)` typed `unknown`.
//! * `TRUE`/`FALSE` -> `bool` constants. `X'1F'` hex-string and `B'101'` bit-string literals: both bind as unmodified `bit` values.
//! * Typed literal `DATE '2020-01-01'`, `TIMESTAMP '..'`, `INTERVAL '1 day' DAY TO SECOND`,
//!   `type 'str'` via `Expr::TypedString`: resolve the type (`types`), then convert the string with
//!   `pgarbor_types::io::input` NOW (constant) so errors carry the literal's position:
//!   `22007 invalid input syntax for type date: "xx"` at the string token. Special datetime inputs
//!   (`'now'`, `'today'`, ...) use `Binder::io_ctx()` (with the statement timestamp). Result is a
//!   `Const` of the target type (typmod applied by `input`).
//! * Placeholder values (`$1`) go to `params::bind_param`.
//!
//! Positions: errors use the `ValueWithSpan` span start.
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_types::io as type_io;
use pgarbor_types::numeric::io::parse_numeric;
use pgarbor_types::{Datum, TypeEnv, TypeId};
use sqlparser::ast::{DataType, Value, ValueWithSpan};
use sqlparser::tokenizer::Span;

#[path = "literal_escape.rs"]
mod escape;

use super::context::Binder;
use super::params::bind_param;
use super::types::resolve_data_type;
use crate::diag;
use crate::ir::BoundExpr;
use crate::source::SourceMap;
use escape::{decode_e_body, decode_uescape_string};
#[cfg(test)]
use escape::decode_u_body;
pub(crate) use escape::{decode_escape_bytes, escaped_text};

/// Bind a literal value (typing rules above). `negate`: the literal is the direct operand of a unary
/// minus and the sign must be folded into the constant.
pub fn bind_value(b: &mut Binder, v: &ValueWithSpan, negate: bool) -> Result<BoundExpr> {
    let pos = b.pos_span(v.span);
    match &v.value {
        Value::Number(text, _) => numeric_literal(b, text.as_str(), negate, pos),
        Value::Boolean(t) => {
            reject_negate(negate, "boolean", pos)?;
            Ok(BoundExpr::constant(Datum::Bool(*t), TypeId::BOOL))
        }
        Value::Null => {
            reject_negate(negate, "unknown", pos)?;
            Ok(BoundExpr::null(TypeId::UNKNOWN))
        }
        Value::SingleQuotedString(_)
        | Value::DollarQuotedString(_)
        | Value::EscapedStringLiteral(_)
        | Value::UnicodeStringLiteral(_)
        | Value::NationalStringLiteral(_) => {
            reject_negate(negate, "unknown", pos)?;
            let s = string_value(b, v)?;
            Ok(unknown_text(s))
        }
        Value::HexStringLiteral(digits) => {
            if is_hex_integer(b.src, v) {
                let text = format!("0x{digits}");
                numeric_literal(b, &text, negate, pos)
            } else {
                bit_literal(b, digits, false, negate, pos)
            }
        }
        // sqlparser represents PostgreSQL binary bit literals as byte strings.
        Value::SingleQuotedByteStringLiteral(digits) => {
            bit_literal(b, digits, true, negate, pos)
        }
        Value::Placeholder(text) => {
            if negate {
                return Err(PgError::internal(
                    "negation flag set on a parameter placeholder (the unary operator must bind it)",
                ));
            }
            bind_param(b, text.as_str(), pos)
        }
        other => Err(diag::syntax_error_near(&other.to_string(), pos)),
    }
}

/// `type 'string'` / `DATE '..'`: resolve `data_type`, convert `value` (must be a string-like
/// literal: `SingleQuotedString`, `EscapedStringLiteral`, `DollarQuotedString`, ...) with
/// `io::input` and return the typed constant.
pub fn bind_typed_string(b: &mut Binder, data_type: &DataType, value: &ValueWithSpan) -> Result<BoundExpr> {
    let pos = b.pos_span(value.span);
    let resolved = resolve_data_type(b, data_type, pos)?;
    let text = string_value(b, value)?;
    let ctx = b.io_ctx();
    let datum = type_io::input(&ctx, resolved.id, &text).map_err(|e| diag::with_position(e, pos))?;
    Ok(BoundExpr::constant(datum, resolved.id))
}

/// Classify numeric literal text into the narrowest of int4 / int8 / numeric and produce the
/// constant. `text` is the literal text WITHOUT sign (`"2147483648"` -> int8). Unit-testable helper.
pub fn numeric_literal(b: &mut Binder, text: &str, negate: bool, pos: Option<u32>) -> Result<BoundExpr> {
    // The binder is not needed for literal typing; keep the parameter for the frozen signature.
    let _ = b;
    let (datum, ty) = number_to_const(text, negate).map_err(|e| diag::with_position(e, pos))?;
    Ok(BoundExpr::constant(datum, ty))
}

/// Is this `HexStringLiteral` the integer `0x1F` (PG 16+) rather than the bit string `X'1F'`?
/// sqlparser yields the same variant for both; the source text tells them apart.
pub fn is_hex_integer(src: &SourceMap, v: &ValueWithSpan) -> bool {
    match raw_token(src, &v.span) {
        Some(raw) => {
            let rb = raw.as_bytes();
            rb.len() >= 2 && rb[0] == b'0' && (rb[1] == b'x' || rb[1] == b'X')
        }
        None => false,
    }
}

/// Decode an `E'...'` escape-string body (the text between the quotes, still containing
/// backslash escapes) into the string value. Errors: 22025 `invalid escape string`? Use PG's
/// messages from `scan.l`: `invalid Unicode escape`, `invalid Unicode surrogate pair`,
/// `invalid hexadecimal digit`? (see `addunicode`, `check_escape_warning`), all 22P05 /
/// 22025 / 42601 as in the grammar; position = start of the string token.
pub fn decode_escape_string(body: &str, encoding: i32, pos: Option<u32>) -> Result<String> {
    decode_e_body(body, encoding).map_err(|(e, at)| {
        // `pos` is that of the `E`; scan.l points at the offending escape, past `E'`.
        let before = body.get(..at).map_or(0, |head| head.chars().count());
        diag::with_position(e, pos.map(|pos| pos + 2 + u32::try_from(before).unwrap_or(0)))
    })
}

/// The `unknown`-typed constant for a string value (shared constructor, fully implemented).
pub fn unknown_text(s: String) -> BoundExpr {
    BoundExpr::constant(pgarbor_types::Datum::Text(s), TypeId::UNKNOWN)
}

/// Is this expression an `unknown`-typed string/NULL literal constant (awaiting coercion)?
pub fn is_unknown_literal(e: &BoundExpr) -> bool {
    e.ty.oid == pgarbor_types::oids::UNKNOWN && matches!(e.kind, crate::ir::ExprKind::Const(_))
}

// ---------------------------------------------------------------------------------------------
// Helpers: source access and string values
// ---------------------------------------------------------------------------------------------

fn bit_literal(b: &Binder, digits: &str, binary: bool, negate: bool, pos: Option<u32>) -> Result<BoundExpr> {
    if negate {
        return Err(diag::with_position(
            PgError::new(SqlState::UNDEFINED_FUNCTION, "operator does not exist: - bit"),
            pos,
        ));
    }
    let ty = TypeId::of(pgarbor_types::oids::BIT);
    let prefix = if binary { 'b' } else { 'x' };
    let value = type_io::input(&b.io_ctx(), ty, &format!("{prefix}{digits}"))
        .map_err(|error| diag::with_position(error, pos))?;
    Ok(BoundExpr::constant(value, ty))
}

/// Source text covered by a token span (sqlparser spans are inclusive of the last character).
fn raw_token<'s>(src: &'s SourceMap, span: &Span) -> Option<&'s str> {
    let start = src.byte_offset(span.start)?;
    let end = src.byte_offset(span.end)?;
    // A span ends before the character that follows its token.
    src.text().get(start..end)
}

/// Body of a `U&'..'` token between its quotes (the parser decodes `UESCAPE` forms itself).
pub(crate) fn unicode_string_body(src: &SourceMap, span: &Span) -> Option<String> {
    Some(quoted_segments(raw_token(src, span)?, 2, false)?.concat())
}

/// The bodies of a quoted literal such as `'...'` preceded by `prefix_len` bytes of prefix
/// (`E` -> 1, `U&` -> 2) and of the literals continuing it on later lines. `backslashes`: a
/// backslash takes the next character with it. `None` if the raw token does not have that shape.
pub(crate) fn quoted_segments(raw: &str, prefix_len: usize, backslashes: bool) -> Option<Vec<&str>> {
    let b = raw.as_bytes();
    let mut open = prefix_len;
    let mut parts = Vec::new();
    loop {
        if b.get(open) != Some(&b'\'') {
            return None;
        }
        let mut i = open + 1;
        if backslashes {
            i = crate::legacy_strings::escape_string_end(b, open).checked_sub(1)?;
        } else {
            while i < b.len() && (b[i] != b'\'' || b.get(i + 1) == Some(&b'\'')) {
                i += if b[i] == b'\'' { 2 } else { 1 };
            }
        }
        parts.push(raw.get(open + 1..i)?);
        match crate::legacy_strings::continuation(b, i + 1) {
            Some(next) => open = next,
            None => return (i + 1 == b.len()).then_some(parts),
        }
    }
}

/// Decoded text of any string-like literal. `E'..'` and `U&'..'` are decoded from the raw source
/// text so that backslashes are processed exactly once; sqlparser's already-decoded value is only
/// used when the raw token is not available.
fn string_value(b: &Binder, v: &ValueWithSpan) -> Result<String> {
    let encoding = TypeEnv::database_text(b.env).encoding;
    let pos = b.pos_span(v.span);
    match &v.value {
        Value::SingleQuotedString(s) | Value::NationalStringLiteral(s) => Ok(s.clone()),
        Value::DollarQuotedString(d) => Ok(d.value.clone()),
        // scan.l decodes escapes segment by segment into one buffer, and checks the encoding of the whole.
        Value::EscapedStringLiteral(decoded) => match raw_token(b.src, &v.span).and_then(|r| quoted_segments(r, 1, true)) {
            Some(parts) => {
                let mut bytes = Vec::new();
                parts
                    .into_iter()
                    .try_for_each(|body| decode_escape_bytes(body, encoding, &mut bytes).map_err(|(e, _)| e))
                    .and_then(|()| escaped_text(&bytes, encoding))
                    // PostgreSQL gives no position for bytes that are not text in the encoding.
                    .map_err(|e| {
                        let at = pos.filter(|_| e.sqlstate != SqlState::CHARACTER_NOT_IN_REPERTOIRE);
                        diag::with_position(e, at)
                    })
            }
            None => Ok(decoded.clone()),
        },
        Value::UnicodeStringLiteral(decoded) => match unicode_string_body(b.src, &v.span) {
            Some(body) => decode_uescape_string(&body, encoding, pos),
            None => Ok(decoded.clone()),
        },
        other => Err(diag::syntax_error_near(&other.to_string(), pos)),
    }
}

/// `negate` on a non-numeric literal cannot be folded: PG reports the missing unary operator.
fn reject_negate(negate: bool, operand_type: &str, pos: Option<u32>) -> Result<()> {
    if !negate {
        return Ok(());
    }
    let err = if operand_type == "boolean" {
        PgError::new(SqlState::UNDEFINED_FUNCTION, "operator does not exist: - boolean")
    } else {
        PgError::new(SqlState::AMBIGUOUS_FUNCTION, "operator is not unique: - unknown")
    };
    Err(diag::with_position(err, pos))
}

// ---------------------------------------------------------------------------------------------
// Helpers: numeric literals (scan.l integer/decimal rules, make_const)
// ---------------------------------------------------------------------------------------------

fn junk_error(text: &str) -> PgError {
    PgError::syntax(format!("trailing junk after numeric literal at or near \"{text}\""), None)
}

/// Remove `_` digit separators (PG 16+). An underscore must sit between two alphanumeric
/// characters (digits, or hex letters after `0x`); anything else is trailing junk.
fn strip_underscores(text: &str) -> Result<String> {
    if !text.contains('_') {
        return Ok(text.to_string());
    }
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    for (i, &c) in bytes.iter().enumerate() {
        if c == b'_' {
            let before_ok = i > 0 && bytes[i - 1].is_ascii_alphanumeric();
            let after_ok = bytes.get(i + 1).is_some_and(|n| n.is_ascii_alphanumeric());
            if !(before_ok && after_ok) {
                return Err(junk_error(text));
            }
        } else {
            out.push(c as char);
        }
    }
    Ok(out)
}

/// Prefix the sign when the literal was the operand of a unary minus.
fn signed(negate: bool, digits: &str) -> String {
    if negate {
        format!("-{digits}")
    } else {
        digits.to_string()
    }
}

/// Narrowest integer type for a signed decimal integer string (`make_const`).
fn integer_const(s: &str) -> Result<(Datum, TypeId)> {
    if let Ok(v) = s.parse::<i32>() {
        return Ok((Datum::Int4(v), TypeId::INT4));
    }
    if let Ok(v) = s.parse::<i64>() {
        return Ok((Datum::Int8(v), TypeId::INT8));
    }
    let n = parse_numeric(s)?;
    Ok((Datum::Numeric(n), TypeId::NUMERIC))
}

/// Convert digits in `radix` (2, 8 or 16) to a decimal digit string of arbitrary length.
fn radix_to_decimal(digits: &str, radix: u32, text: &str) -> Result<String> {
    if digits.is_empty() {
        return Err(junk_error(text));
    }
    // Little-endian limbs in base 10^9.
    let mut limbs: Vec<u64> = vec![0];
    for c in digits.chars() {
        let d = match c.to_digit(radix) {
            Some(d) => u64::from(d),
            None => return Err(junk_error(text)),
        };
        let mut carry = d;
        for limb in limbs.iter_mut() {
            let v = *limb * u64::from(radix) + carry;
            *limb = v % 1_000_000_000;
            carry = v / 1_000_000_000;
        }
        while carry > 0 {
            limbs.push(carry % 1_000_000_000);
            carry /= 1_000_000_000;
        }
    }
    let mut out = String::with_capacity(limbs.len() * 9);
    for (idx, limb) in limbs.iter().rev().enumerate() {
        if idx == 0 {
            out.push_str(&limb.to_string());
        } else {
            out.push_str(&format!("{limb:09}"));
        }
    }
    Ok(out)
}

/// Classify and convert the literal text (without sign) into a typed constant.
fn number_to_const(text: &str, negate: bool) -> Result<(Datum, TypeId)> {
    let clean = strip_underscores(text)?;
    let bytes = clean.as_bytes();
    let radix: u32 = if bytes.len() >= 2 && bytes[0] == b'0' {
        match bytes[1] {
            b'x' | b'X' => 16,
            b'o' | b'O' => 8,
            b'b' | b'B' => 2,
            _ => 10,
        }
    } else {
        10
    };
    if radix != 10 {
        // The prefix is two ASCII bytes, so slicing at 2 is on a char boundary.
        let dec = radix_to_decimal(&clean[2..], radix, text)?;
        return integer_const(&signed(negate, &dec));
    }
    if clean.is_empty() {
        return Err(junk_error(text));
    }
    if clean.bytes().all(|c| c.is_ascii_digit()) {
        return integer_const(&signed(negate, &clean));
    }
    // Decimal point or exponent: numeric, scale taken from the text.
    let n = parse_numeric(&signed(negate, &clean))?;
    Ok((Datum::Numeric(n), TypeId::NUMERIC))
}

#[cfg(test)]
#[path = "literal_tests.rs"]
mod tests;
