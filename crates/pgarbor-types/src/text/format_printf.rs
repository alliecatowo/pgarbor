//! format(): port of varlena.c text_format (PG 18).

use super::{quote_identifier_with, quote_literal, text_of, value_str, PERCENT_HINT};
use crate::context::FuncCtx;
use crate::datum::Datum;
use pgarbor_common::{PgError, Result, SqlState};
use std::borrow::Cow;
use std::num::IntErrorKind;

fn unterminated() -> PgError {
    PgError::new(SqlState::INVALID_PARAMETER_VALUE, "unterminated format() type specifier").with_hint(PERCENT_HINT)
}

fn too_few_arguments() -> PgError {
    PgError::new(SqlState::INVALID_PARAMETER_VALUE, "too few arguments for format()")
}

fn argument_zero() -> PgError {
    PgError::new(
        SqlState::INVALID_PARAMETER_VALUE,
        "format specifies argument 0, but arguments are numbered from 1",
    )
}

/// Step past the byte at `*i`; the format string must not end there (PG ADVANCE_PARSE_POINTER).
fn advance(b: &[u8], i: &mut usize) -> Result<()> {
    *i += 1;
    if *i >= b.len() { Err(unterminated()) } else { Ok(()) }
}

/// Byte at `i`, or 0 past the end (callers keep the invariant that `i` is in range).
fn peek(b: &[u8], i: usize) -> u8 {
    b.get(i).copied().unwrap_or(0)
}

/// Parse contiguous decimal digits at `*i` (PG text_format_parse_digits).
fn parse_digits(b: &[u8], i: &mut usize) -> Result<Option<i32>> {
    let mut val: i32 = 0;
    let mut found = false;
    while *i < b.len() && b[*i].is_ascii_digit() {
        let digit = i32::from(b[*i] - b'0');
        val = val
            .checked_mul(10)
            .and_then(|v| v.checked_add(digit))
            .ok_or_else(|| PgError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "number is out of range"))?;
        advance(b, i)?;
        found = true;
    }
    Ok(if found { Some(val) } else { None })
}

/// A parsed `[argpos$][flags][width]` prefix (the type character is not consumed here).
#[derive(Default)]
struct Spec {
    /// Explicit argument position (`%2$s`).
    argpos: Option<usize>,
    /// Indirect width position: `Some(0)` = next argument (`*`), `Some(n)` = `*n$`, `None` = direct.
    width_arg: Option<usize>,
    /// `-` flag: left-justify.
    minus: bool,
    /// Direct width (`%10s`), 0 when omitted or indirect.
    width: i32,
}

fn parse_spec(b: &[u8], i: &mut usize) -> Result<Spec> {
    let mut spec = Spec::default();
    if let Some(n) = parse_digits(b, i)? {
        if peek(b, *i) != b'$' {
            // Only a width, followed by the type character.
            spec.width = n;
            return Ok(spec);
        }
        if n == 0 {
            return Err(argument_zero());
        }
        spec.argpos = Some(n as usize);
        advance(b, i)?;
    }
    while peek(b, *i) == b'-' {
        spec.minus = true;
        advance(b, i)?;
    }
    if peek(b, *i) == b'*' {
        advance(b, i)?;
        match parse_digits(b, i)? {
            Some(n) => {
                if peek(b, *i) != b'$' {
                    return Err(PgError::new(
                        SqlState::INVALID_PARAMETER_VALUE,
                        "width argument position must be ended by \"$\"",
                    ));
                }
                if n == 0 {
                    return Err(argument_zero());
                }
                spec.width_arg = Some(n as usize);
                advance(b, i)?;
            }
            None => spec.width_arg = Some(0),
        }
    } else if let Some(n) = parse_digits(b, i)? {
        spec.width = n;
    }
    Ok(spec)
}

/// Integer value of a non-int4/int2 width argument, via its text form (PG pg_strtoint32).
fn parse_width_text(s: &str) -> Result<i32> {
    let t = s.trim_matches(|c: char| c.is_ascii_whitespace());
    t.parse::<i32>().map_err(|e| match e.kind() {
        IntErrorKind::PosOverflow | IntErrorKind::NegOverflow => PgError::new(
            SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
            format!("value \"{s}\" is out of range for type integer"),
        ),
        _ => PgError::new(
            SqlState::INVALID_TEXT_REPRESENTATION,
            format!("invalid input syntax for type integer: \"{s}\""),
        ),
    })
}

/// PostgreSQL's limit on a string it builds (`MaxAllocSize`): refuses to add `more` bytes to `len`.
pub(crate) fn check_room(len: usize, more: usize) -> Result<()> {
    const MAX_ALLOC_SIZE: usize = 0x3fff_ffff;
    if more < MAX_ALLOC_SIZE.saturating_sub(len) {
        return Ok(());
    }
    let message = format!("string buffer exceeds maximum allowed length ({MAX_ALLOC_SIZE} bytes)");
    Err(PgError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, message)
        .with_detail(format!("Cannot enlarge string buffer containing {len} bytes by {more} more bytes.")))
}

/// `appendStringInfo(buf, "%s%s", first, second)` with PostgreSQL's limit: the formatted text is asked
/// for in one piece, with its terminator.
pub(crate) fn push_formatted(out: &mut String, first: &str, second: &str) -> Result<()> {
    check_room(out.len(), first.len() + second.len() + 1)?;
    out.push_str(first);
    out.push_str(second);
    Ok(())
}

/// `appendStringInfoString` with PostgreSQL's limit.
pub(crate) fn push_checked(out: &mut String, s: &str) -> Result<()> {
    check_room(out.len(), s.len())?;
    out.push_str(s);
    Ok(())
}

/// Output sink that can count exact byte length without allocating (used to fail fast on >1 GB strings).
pub(super) enum StrSink {
    Buf(String),
    Count(usize),
}

impl StrSink {
    pub(super) fn len(&self) -> usize {
        match self {
            StrSink::Buf(s) => s.len(),
            StrSink::Count(n) => *n,
        }
    }

    pub(super) fn push_str(&mut self, s: &str) {
        match self {
            StrSink::Buf(buf) => buf.push_str(s),
            StrSink::Count(n) => *n = n.saturating_add(s.len()),
        }
    }

    fn push_byte_char(&mut self, ch: char) {
        match self {
            StrSink::Buf(buf) => buf.push(ch),
            StrSink::Count(n) => *n = n.saturating_add(ch.len_utf8()),
        }
    }

    fn push_spaces(&mut self, count: usize) {
        match self {
            StrSink::Buf(buf) => buf.extend(std::iter::repeat_n(' ', count)),
            StrSink::Count(n) => *n = n.saturating_add(count),
        }
    }
}

/// Append `s` padded to `width` characters (PG text_format_append_string). A negative width
/// implies left justification.
fn push_padded_sink(out: &mut StrSink, s: &str, minus: bool, width: i32) -> Result<()> {
    if width == 0 {
        check_room(out.len(), s.len())?;
        out.push_str(s);
        return Ok(());
    }
    let mut left = minus;
    let w: usize = if width < 0 {
        if width == i32::MIN {
            return Err(PgError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "number is out of range"));
        }
        left = true;
        width.unsigned_abs() as usize
    } else {
        width as usize
    };
    let pad = w.saturating_sub(s.chars().count());
    if left {
        out.push_str(s);
        check_room(out.len(), pad)?;
        out.push_spaces(pad);
    } else {
        check_room(out.len(), pad)?;
        out.push_spaces(pad);
        out.push_str(s);
    }
    Ok(())
}

fn format_into(fmt: &str, args: &[Datum], ctx: &FuncCtx, mut out: StrSink) -> Result<StrSink> {
    let ioc = ctx.io_ctx();
    let b = fmt.as_bytes();
    // Next argument position to print (PG `arg`); position 0 is the format string itself.
    let mut arg: usize = 1;
    let mut i: usize = 0;
    while i < b.len() {
        if b[i] != b'%' {
            let end = b[i..].iter().position(|&c| c == b'%').map_or(b.len(), |p| i + p);
            let chunk = fmt.get(i..end).ok_or_else(|| PgError::internal("format() scan out of bounds"))?;
            out.push_str(chunk);
            i = end;
            continue;
        }
        advance(b, &mut i)?;
        if peek(b, i) == b'%' {
            out.push_byte_char('%');
            i += 1;
            continue;
        }
        let spec = parse_spec(b, &mut i)?;
        let conv = peek(b, i);
        if !matches!(conv, b's' | b'I' | b'L') {
            let ch = fmt.get(i..).and_then(|s| s.chars().next()).unwrap_or('?');
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("unrecognized format() type specifier \"{ch}\""),
            )
            .with_hint(PERCENT_HINT));
        }

        // Indirect width, taken before the value.
        let mut width = spec.width;
        if let Some(wp) = spec.width_arg {
            if wp > 0 {
                arg = wp;
            }
            if arg >= args.len() {
                return Err(too_few_arguments());
            }
            let d = &args[arg];
            width = match d {
                Datum::Null => 0,
                Datum::Int4(v) => *v,
                Datum::Int2(v) => i32::from(*v),
                other => parse_width_text(&value_str(&ioc, ctx.arg_type(arg), other)?)?,
            };
            arg += 1;
        }

        // The value.
        if let Some(p) = spec.argpos {
            arg = p;
        }
        if arg >= args.len() {
            return Err(too_few_arguments());
        }
        let d = &args[arg];
        let ty = ctx.arg_type(arg);
        arg += 1;
        i += 1; // the conversion character is ASCII

        let text: Cow<str> = if d.is_null() {
            match conv {
                b'I' => {
                    return Err(PgError::new(
                        SqlState::NULL_VALUE_NOT_ALLOWED,
                        "null values cannot be formatted as an SQL identifier",
                    ));
                }
                b'L' => Cow::Borrowed("NULL"),
                _ => Cow::Borrowed(""),
            }
        } else {
            let s = value_str(&ioc, ty, d)?;
            match conv {
                b'I' => Cow::Owned(quote_identifier_with(&s, ctx.io.quote_all_identifiers)?),
                b'L' => Cow::Owned(quote_literal(&s)?),
                _ => s,
            }
        };
        push_padded_sink(&mut out, &text, spec.minus, width)?;
    }
    Ok(out)
}

/// `format(text, VARIADIC "any")` and `format(text)`. A NULL format string yields NULL.
pub(super) fn format_fn(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let fmt_arg = match args.first() {
        None | Some(Datum::Null) => return Ok(Datum::Null),
        Some(d) => d,
    };
    let fmt = text_of(fmt_arg)?;
    let max_arg_bytes = args
        .iter()
        .skip(1)
        .map(|d| match d {
            Datum::Text(s) => s.len(),
            _ => 0,
        })
        .max()
        .unwrap_or(0);
    let max_specs = fmt.len() / 2;
    let may_overflow = max_arg_bytes.saturating_mul(max_specs) >= crate::text::size_limit::MAX_ALLOC_SIZE;
    let total = if may_overflow {
        // Count exact output bytes first so >1 GB format() calls fail without allocating a gigabyte.
        match format_into(fmt, args, ctx, StrSink::Count(0))? {
            StrSink::Count(n) => Some(n),
            StrSink::Buf(s) => return Ok(Datum::Text(s)),
        }
    } else {
        None
    };
    let cap = total.unwrap_or_else(|| fmt.len() + 16);
    match format_into(fmt, args, ctx, StrSink::Buf(String::with_capacity(cap)))? {
        StrSink::Buf(s) => Ok(Datum::Text(s)),
        StrSink::Count(_) => Err(PgError::internal("format() produced count sink unexpectedly")),
    }
}
