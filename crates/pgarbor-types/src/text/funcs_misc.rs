use super::ops::concat_text;
use super::*;

/// PG `split_part`: field numbers are 1-based, negative counts from the end.
pub(super) fn split_part(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let s = text_arg(a, 0)?;
    let sep = text_arg(a, 1)?;
    let n = int4_arg(a, 2)?;
    if n == 0 {
        return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "field position must not be zero"));
    }
    if s.is_empty() {
        return Ok(Datum::Text(String::new()));
    }
    if sep.is_empty() {
        return Ok(Datum::Text(if n == 1 || n == -1 { s.to_string() } else { String::new() }));
    }
    let fields: Vec<&str> = match nondeterministic(ctx.env)? {
        Some(c) => c.split(s, sep),
        None => s.split(sep).collect(),
    };
    let count = fields.len() as i64;
    let idx: i64 = if n > 0 { n as i64 - 1 } else { count + n as i64 };
    if idx < 0 || idx >= count {
        return Ok(Datum::Text(String::new()));
    }
    Ok(Datum::Text(fields[idx as usize].to_string()))
}

/// PG `translate`: the first occurrence of each `from` character decides; a character with no
/// counterpart in `to` is deleted.
pub(super) fn translate(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let s = text_arg(a, 0)?;
    let from: Vec<char> = text_arg(a, 1)?.chars().collect();
    let to: Vec<char> = text_arg(a, 2)?.chars().collect();
    crate::text::size_limit::translate_result_check(s.len())?;
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match from.iter().position(|&f| f == c) {
            Some(idx) => {
                if idx < to.len() {
                    out.push(to[idx]);
                }
            }
            None => out.push(c),
        }
    }
    Ok(Datum::Text(out))
}

pub(super) fn text_reverse(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let s = text_arg(a, 0)?;
    if ctx.env.database_text().encoding == UTF8 && has_raw_bytes(s) {
        let raw = decode_raw_bytes(s);
        let mut out = vec![0u8; raw.len()];
        let mut p = 0;
        let mut dst = raw.len();
        while p < raw.len() {
            let rest = &raw[p..];
            let sz = announced_length(UTF8, rest);
            if sz > rest.len() {
                return Err(invalid_character(UTF8, rest));
            }
            dst -= sz;
            out[dst..dst + sz].copy_from_slice(&rest[..sz]);
            p += sz;
        }
        return Ok(Datum::Text(encode_raw_bytes(&out)));
    }
    Ok(Datum::Text(s.chars().rev().collect()))
}

/// `left(s, n)`: first n characters; a negative n keeps all but the last |n|.
pub(super) fn text_left(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let s = text_arg(a, 0)?;
    let n = int4_arg(a, 1)? as i64;
    if ctx.env.database_text().encoding == UTF8 && has_raw_bytes(s) {
        let raw = decode_raw_bytes(s);
        let keep = if n < 0 {
            (mbstrlen_with_len(UTF8, &raw)? as i64 + n).max(0) as usize
        } else {
            n as usize
        };
        let mut pos = 0usize;
        for _ in 0..keep {
            if pos >= raw.len() || raw[pos] == 0 {
                break;
            }
            let sz = announced_length(UTF8, &raw[pos..]);
            if pos + sz > raw.len() {
                return Err(invalid_character(UTF8, &raw[pos..]));
            }
            pos += sz;
        }
        return Ok(Datum::Text(encode_raw_bytes(&raw[..pos])));
    }
    let keep: usize = if n < 0 {
        let c = s.chars().count() as i64 + n;
        if c < 0 {
            0
        } else {
            c as usize
        }
    } else {
        n as usize
    };
    Ok(Datum::Text(take_chars(s, 0, Some(keep)).to_string()))
}

/// `right(s, n)`: last n characters; a negative n drops the first |n|.
pub(super) fn text_right(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let s = text_arg(a, 0)?;
    let n = int4_arg(a, 1)? as i64;
    if ctx.env.database_text().encoding == UTF8 && has_raw_bytes(s) {
        let raw = decode_raw_bytes(s);
        let skip = if n < 0 {
            (-n) as usize
        } else {
            let len = mbstrlen_with_len(UTF8, &raw)? as i64;
            (len - n).max(0) as usize
        };
        let mut pos = 0usize;
        for _ in 0..skip {
            if pos >= raw.len() || raw[pos] == 0 {
                break;
            }
            let sz = announced_length(UTF8, &raw[pos..]);
            if pos + sz > raw.len() {
                return Err(invalid_character(UTF8, &raw[pos..]));
            }
            pos += sz;
        }
        return Ok(Datum::Text(encode_raw_bytes(&raw[pos..])));
    }
    let skip: usize = if n < 0 {
        // The negation is done in 64 bits, so the smallest int4 skips every character (18.7).
        (-n) as usize
    } else {
        let len = s.chars().count() as i64;
        if n >= len {
            0
        } else {
            (len - n) as usize
        }
    };
    Ok(Datum::Text(take_chars(s, skip, None).to_string()))
}

pub(super) fn ascii(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let s = text_arg(a, 0)?;
    if ctx.env.database_text().encoding != UTF8 {
        let first = s.chars().next();
        let byte = first.and_then(|c| ctx.server_bytes(c.encode_utf8(&mut [0; 4])).first().copied());
        return Ok(Datum::Int4(byte.unwrap_or(0).into()));
    }
    if has_raw_bytes(s) {
        let raw = decode_raw_bytes(s);
        let Some(&lead) = raw.first() else {
            return Ok(Datum::Int4(0));
        };
        if lead <= 127 {
            return Ok(Datum::Int4(i32::from(lead)));
        }
        let invalid_utf8 = || {
            PgError::new(
                SqlState::CHARACTER_NOT_IN_REPERTOIRE,
                "invalid byte sequence for encoding \"UTF8\"",
            )
        };
        let (mut result, tbytes) = if lead >= 0xF0 {
            (i32::from(lead & 0x07), 3)
        } else if lead >= 0xE0 {
            (i32::from(lead & 0x0F), 2)
        } else if lead > 0xC0 {
            (i32::from(lead & 0x1F), 1)
        } else {
            return Err(invalid_utf8());
        };
        if tbytes >= raw.len() {
            return Err(invalid_utf8());
        }
        for &cont in &raw[1..=tbytes] {
            if cont & 0xC0 != 0x80 {
                return Err(invalid_utf8());
            }
            result = (result << 6) + i32::from(cont & 0x3F);
        }
        return Ok(Datum::Int4(result));
    }
    let first = s.chars().next();
    Ok(Datum::Int4(first.map(|c| c as i32).unwrap_or(0)))
}

pub(super) fn chr(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let n = int4_arg(a, 0)?;
    if n < 0 {
        return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "character number must be positive"));
    }
    if n == 0 {
        return Err(PgError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, "null character not permitted"));
    }
    let cv = n as u32;
    let encoding = ctx.env.database_text().encoding;
    if cv > if encoding == UTF8 { 0x10_FFFF } else { 0xFF } {
        return Err(PgError::new(
            SqlState::PROGRAM_LIMIT_EXCEEDED,
            format!("requested character too large for encoding: {cv}"),
        ));
    }
    if encoding != UTF8 {
        return Ok(Datum::Text(server_text(encoding, &[cv as u8])?.into_owned()));
    }
    if (0xD800..=0xDFFF).contains(&cv) {
        return Err(PgError::new(
            SqlState::PROGRAM_LIMIT_EXCEEDED,
            format!("requested character not valid for encoding: {cv}"),
        ));
    }
    match char::from_u32(cv) {
        Some(c) => Ok(Datum::Text(c.to_string())),
        None => Err(PgError::internal("chr: invalid code point after range check")),
    }
}

fn hex_digit(b: u8) -> Option<u32> {
    match b {
        b'0'..=b'9' => Some((b - b'0') as u32),
        b'a'..=b'f' => Some((b - b'a' + 10) as u32),
        b'A'..=b'F' => Some((b - b'A' + 10) as u32),
        _ => None,
    }
}

/// Value of a run of hex digits; `None` when any byte is not a hex digit.
fn hex_run(b: &[u8]) -> Option<u32> {
    let mut v: u32 = 0;
    for &x in b {
        v = v * 16 + hex_digit(x)?;
    }
    Some(v)
}

/// Escape at the start of `rest` (which begins with a backslash): (code point, byte width).
fn unicode_escape(rest: &[u8]) -> Option<(u32, usize)> {
    if rest.len() >= 5
        && let Some(v) = hex_run(&rest[1..5]) {
            return Some((v, 5));
        }
    if rest.len() >= 6 && rest[1] == b'u'
        && let Some(v) = hex_run(&rest[2..6]) {
            return Some((v, 6));
        }
    if rest.len() >= 8 && rest[1] == b'+'
        && let Some(v) = hex_run(&rest[2..8]) {
            return Some((v, 8));
        }
    if rest.len() >= 10 && rest[1] == b'U'
        && let Some(v) = hex_run(&rest[2..10]) {
            return Some((v, 10));
        }
    None
}

fn is_utf16_first(c: u32) -> bool {
    (0xD800..=0xDBFF).contains(&c)
}

fn is_utf16_second(c: u32) -> bool {
    (0xDC00..=0xDFFF).contains(&c)
}

fn push_code_point(encoding: i32, out: &mut String, cp: u32) -> Result<()> {
    if cp == 0 {
        // Text values never hold U+0000 (TYP-13 rule), so the NUL escape is rejected.
        return Err(invalid_utf8_byte(0));
    }
    match char::from_u32(cp) {
        Some(c) => {
            out.push(unicode_to_server(encoding, c)?);
            Ok(())
        }
        None => Err(invalid_surrogate_pair()),
    }
}

/// PG `unistr` (varlena.c): `\XXXX`, `\+XXXXXX`, `\uXXXX`, `\UXXXXXXXX` and `\\`, with UTF-16
/// surrogate pairs combined.
fn unistr_impl(encoding: i32, s: &str) -> Result<String> {
    let b = s.as_bytes();
    let mut out = String::with_capacity(b.len());
    let mut pair_first: u32 = 0;
    let mut i = 0usize;
    while i < b.len() {
        if b[i] == b'\\' {
            let rest = &b[i..];
            if rest.len() >= 2 && rest[1] == b'\\' {
                if pair_first != 0 {
                    return Err(invalid_surrogate_pair());
                }
                out.push('\\');
                i += 2;
                continue;
            }
            let Some((mut cp, width)) = unicode_escape(rest) else {
                return Err(PgError::new(SqlState::SYNTAX_ERROR, "invalid Unicode escape").with_hint(
                    "Unicode escapes must be \\XXXX, \\+XXXXXX, \\uXXXX, or \\UXXXXXXXX.",
                ));
            };
            if cp > 0x10_FFFF {
                return Err(PgError::new(
                    SqlState::INVALID_PARAMETER_VALUE,
                    format!("invalid Unicode code point: {cp:04X}"),
                ));
            }
            if pair_first != 0 {
                if !is_utf16_second(cp) {
                    return Err(invalid_surrogate_pair());
                }
                cp = 0x10000 + ((pair_first - 0xD800) << 10) + (cp - 0xDC00);
                pair_first = 0;
            } else if is_utf16_second(cp) {
                return Err(invalid_surrogate_pair());
            }
            if is_utf16_first(cp) {
                pair_first = cp;
            } else {
                push_code_point(encoding, &mut out, cp)?;
            }
            i += width;
        } else {
            if pair_first != 0 {
                return Err(invalid_surrogate_pair());
            }
            let c = s
                .get(i..)
                .and_then(|t| t.chars().next())
                .ok_or_else(|| PgError::internal("unistr: byte offset is not a character boundary"))?;
            out.push(c);
            i += c.len_utf8();
        }
    }
    if pair_first != 0 {
        return Err(invalid_surrogate_pair());
    }
    Ok(out)
}

pub(super) fn unistr(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Text(unistr_impl(ctx.env.database_text().encoding, text_arg(a, 0)?)?))
}

/// `$n::text` as the SQL bodies of `textanycat`/`anytextcat` do: the output function, except that
/// boolean has its own cast (`booltext`: `true` / `false`).
fn cast_to_text(ctx: &FuncCtx, ty: TypeId, d: &Datum) -> Result<String> {
    if let Datum::Bool(b) = d {
        return Ok(if *b { "true" } else { "false" }.to_string());
    }
    io::output(&ctx.io_ctx(), ty, d)
}

/// SQL-language `textanycat` (oid 2003): `text || anynonarray`, the right side through its output
/// function.
pub(super) fn textanycat(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let head = text_arg(a, 0)?;
    let tail = cast_to_text(ctx, ctx.arg_type(1), datum_arg(a, 1)?)?;
    Ok(Datum::Text(concat_text(ctx.env.database_text().encoding, head, &tail)?))
}

/// SQL-language `anytextcat` (oid 2004): `anynonarray || text`.
pub(super) fn anytextcat(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let head = cast_to_text(ctx, ctx.arg_type(0), datum_arg(a, 0)?)?;
    let tail = text_arg(a, 1)?;
    Ok(Datum::Text(concat_text(ctx.env.database_text().encoding, &head, tail)?))
}
