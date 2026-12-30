use super::*;

// ---------------------------------------------------------------------------------------------
// Conversions and casts
// ---------------------------------------------------------------------------------------------

pub(super) fn text_name(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Text(truncate_name(text_arg(a, 0)?)?))
}

pub(super) fn name_text(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Text(text_arg(a, 0)?.to_string()))
}

pub(super) fn bpchar_name(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Text(truncate_name(bpchar_trimmed(text_arg(a, 0)?))?))
}

pub(super) fn name_bpchar(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Text(text_arg(a, 0)?.to_string()))
}

/// `text_char` (PG `text_char`): a `\ooo` octal escape gives its byte, otherwise the first byte, or 0 for ''.
pub(super) fn text_char(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let s = text_arg(a, 0)?;
    let b = ctx.server_bytes(s);
    let b: &[u8] = &b;
    let octal = |c: u8| (b'0'..=b'7').contains(&c);
    let byte = match b {
        [b'\\', x, y, z] if octal(*x) && octal(*y) && octal(*z) => ((u32::from(*x - b'0') << 6) | (u32::from(*y - b'0') << 3) | u32::from(*z - b'0')) as u8,
        _ => b.first().copied().unwrap_or(0),
    };
    Ok(Datum::Char(byte))
}

/// A `"char"` byte as text (PG `char_text`, the conversion rules of `charout`): 0 is the empty string,
/// a byte with the high bit set is its `\ooo` octal escape, and any other byte is itself.
pub(super) fn char_to_string(c: u8) -> String {
    match c {
        0 => String::new(),
        0x80..=0xff => format!("\\{c:03o}"),
        _ => (c as char).to_string(),
    }
}

pub(super) fn char_text(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Text(char_to_string(char_arg(a, 0)?)))
}

pub(super) fn char_bpchar(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    // The byte itself, not its escape: a high-bit byte is not valid UTF-8 on its own.
    let c = char_arg(a, 0)?;
    if c >= 0x80 {
        return Err(invalid_utf8_byte(c));
    }
    Ok(Datum::Text(char_to_string(c)))
}

/// `chartoi4`: `(int32) (int8) c`, so bytes >= 0x80 are negative.
pub(super) fn chartoi4(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Int4(char_arg(a, 0)? as i8 as i32))
}

pub(super) fn i4tochar(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let v = int4_arg(a, 0)?;
    if !(-128..=127).contains(&v) {
        return Err(PgError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "\"char\" out of range"));
    }
    Ok(Datum::Char(v as i8 as u8))
}

pub(super) fn nameconcatoid(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let name = text_arg(a, 0)?;
    let oid = oid_arg(a, 1)?;
    Ok(Datum::Text(truncate_name(&format!("{name}_{oid}"))?))
}

// ---------------------------------------------------------------------------------------------
// String functions
// ---------------------------------------------------------------------------------------------

/// Whether a value of `len` bytes and its header can be allocated (18.6 `palloc`, `AllocSizeIsValid`).
pub(crate) fn check_value_size(len: usize) -> Result<()> {
    const HEADER: usize = 4;
    if len <= MAX_ALLOC_SIZE - HEADER {
        return Ok(());
    }
    Err(PgError::internal(format!("invalid memory alloc request size {}", len.saturating_add(HEADER))))
}

pub(super) fn concat_text(encoding: i32, x: &str, y: &str) -> Result<String> {
    if encoding == UTF8 && (has_raw_bytes(x) || has_raw_bytes(y)) {
        let bx = decode_raw_bytes(x);
        let by = decode_raw_bytes(y);
        check_value_size(bx.len().saturating_add(by.len()))?;
        let mut out = Vec::with_capacity(bx.len() + by.len());
        out.extend_from_slice(&bx);
        out.extend_from_slice(&by);
        return Ok(encode_raw_bytes(&out));
    }
    check_value_size(x.len().saturating_add(y.len()))?;
    let mut s = String::with_capacity(x.len() + y.len());
    s.push_str(x);
    s.push_str(y);
    Ok(s)
}

fn char_len_i32(ctx: &FuncCtx, s: &str) -> Result<i32> {
    if ctx.env.database_text().encoding == UTF8 && has_raw_bytes(s) {
        return i32::try_from(mbstrlen_with_len(UTF8, &decode_raw_bytes(s))?).map_err(|_| int4_overflow());
    }
    char_count_i32(s)
}

pub(super) fn textcat(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let x = text_arg(a, 0)?;
    let y = text_arg(a, 1)?;
    Ok(Datum::Text(concat_text(ctx.env.database_text().encoding, x, y)?))
}

pub(super) fn textlen(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Int4(char_len_i32(ctx, text_arg(a, 0)?)?))
}

pub(super) fn bpcharlen(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Int4(char_len_i32(ctx, bpchar_trimmed(text_arg(a, 0)?))?))
}

pub(super) fn textoctetlen(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Int4(byte_count_i32(ctx, text_arg(a, 0)?)?))
}

pub(super) fn bpcharoctetlen(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Int4(byte_count_i32(ctx, text_arg(a, 0)?)?))
}

/// SQL-language `bit_length(text)` (oid 1811): `octet_length(s) * 8`.
pub(super) fn bit_length(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let bytes = server_length(ctx.env.database_text().encoding, text_arg(a, 0)?);
    let bits = bytes.checked_mul(8).ok_or_else(int4_overflow)?;
    Ok(Datum::Int4(i32::try_from(bits).map_err(|_| int4_overflow())?))
}

/// PG `text_substring` (varlena.c), character based. `length == None` means "to the end".
fn substring_impl(s: &str, start: i64, length: Option<i64>) -> Result<String> {
    let s1 = start.max(1);
    let skip = (s1 - 1) as usize;
    match length {
        None => Ok(take_chars(s, skip, None).to_string()),
        Some(l) if l < 0 => Err(negative_substring()),
        Some(l) => {
            let end = start + l;
            if end < 1 {
                return Ok(String::new());
            }
            Ok(take_chars(s, skip, Some((end - s1) as usize)).to_string())
        }
    }
}

/// PG `text_substring` with raw UTF-8 byte handling (stops at NUL, raises 22021 on incomplete
/// multibyte characters within the requested slice).
fn substring_raw(encoding: i32, s: &str, start: i64, length: Option<i64>) -> Result<String> {
    if encoding != UTF8 || !has_raw_bytes(s) {
        return substring_impl(s, start, length);
    }
    let raw = decode_raw_bytes(s);
    let s1 = start.max(1);
    let (slice_strlen, e1) = match length {
        None => {
            let sl = mbstrlen_with_len(UTF8, &raw)? as i64;
            (sl, 1 + sl)
        }
        Some(l) if l < 0 => return Err(negative_substring()),
        Some(l) => match (i32::try_from(start), i32::try_from(l)) {
            (Ok(s32), Ok(l32)) => match s32.checked_add(l32) {
                None => {
                    let sl = mbstrlen_with_len(UTF8, &raw)? as i64;
                    (sl, 1 + sl)
                }
                Some(e) if e <= 1 => return Ok(String::new()),
                Some(e) => {
                    let sl = mbcharcliplen_chars(UTF8, &raw, (e - 1) as usize)? as i64;
                    (sl, (s1 + (e as i64 - s1)).min(1 + sl))
                }
            },
            _ => {
                let e = start.saturating_add(l);
                if e <= 1 {
                    return Ok(String::new());
                }
                let sl = mbcharcliplen_chars(UTF8, &raw, (e - 1) as usize)? as i64;
                (sl, e.min(1 + sl))
            }
        },
    };
    if s1 > slice_strlen {
        return Ok(String::new());
    }
    let mut pos = 0usize;
    for _ in 0..(s1 - 1) {
        pos = (pos + announced_length(UTF8, &raw[pos..])).min(raw.len());
    }
    let byte_start = pos;
    for _ in s1..e1 {
        pos = (pos + announced_length(UTF8, &raw[pos..])).min(raw.len());
    }
    Ok(encode_raw_bytes(&raw[byte_start..pos]))
}

pub(super) fn text_substr(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let s = text_arg(a, 0)?;
    let start = int4_arg(a, 1)? as i64;
    let len = int4_arg(a, 2)? as i64;
    Ok(Datum::Text(substring_raw(ctx.env.database_text().encoding, s, start, Some(len))?))
}

pub(super) fn text_substr_no_len(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let s = text_arg(a, 0)?;
    let start = int4_arg(a, 1)? as i64;
    Ok(Datum::Text(substring_raw(ctx.env.database_text().encoding, s, start, None)?))
}

/// PG `text_overlay`: `substring(s, 1, sp - 1) || placing || substring(s, sp + sl)`.
fn overlay_impl(encoding: i32, s: &str, placing: &str, sp: i32, sl: i32) -> Result<Datum> {
    if sp <= 0 {
        return Err(negative_substring());
    }
    let end = sp as i64 + sl as i64;
    if end > i32::MAX as i64 || end < i32::MIN as i64 {
        return Err(int4_overflow());
    }
    let head = substring_raw(encoding, s, 1, Some(sp as i64 - 1))?;
    let tail = substring_raw(encoding, s, end, None)?;
    let joined = concat_text(encoding, &head, placing)?;
    Ok(Datum::Text(concat_text(encoding, &joined, &tail)?))
}

pub(super) fn textoverlay(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let s = text_arg(a, 0)?;
    let placing = text_arg(a, 1)?;
    let sp = int4_arg(a, 2)?;
    let sl = int4_arg(a, 3)?;
    overlay_impl(ctx.env.database_text().encoding, s, placing, sp, sl)
}

pub(super) fn textoverlay_no_len(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let s = text_arg(a, 0)?;
    let placing = text_arg(a, 1)?;
    let sp = int4_arg(a, 2)?;
    let sl = char_len_i32(ctx, placing)?;
    overlay_impl(ctx.env.database_text().encoding, s, placing, sp, sl)
}

/// 1-based character position of `needle` in `s`, 0 if absent, 1 for an empty needle.
fn text_position(s: &str, needle: &str) -> Result<i32> {
    if needle.is_empty() {
        return Ok(1);
    }
    match s.find(needle) {
        Some(b) => {
            let n = s[..b].chars().count() + 1;
            i32::try_from(n).map_err(|_| int4_overflow())
        }
        None => Ok(0),
    }
}

pub(super) fn textpos(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let (s, needle) = (text_arg(a, 0)?, text_arg(a, 1)?);
    if let Some(c) = nondeterministic(ctx.env)?.filter(|_| !needle.is_empty()) {
        let before = c.find(s, needle).map(|(start, _)| s[..start].chars().count());
        let position = before.map_or(Ok(0), |n| i32::try_from(n + 1).map_err(|_| int4_overflow()))?;
        return Ok(Datum::Int4(position));
    }
    Ok(Datum::Int4(text_position(s, needle)?))
}

pub(super) fn text_starts_with(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    refuse_nondeterministic(ctx.env, "substring searches")?;
    Ok(Datum::Bool(text_arg(a, 0)?.starts_with(text_arg(a, 1)?)))
}

/// Simple (one-to-one) lowercase mapping, as PG's builtin provider uses for C.UTF-8.
pub(crate) fn simple_lower(c: char) -> char {
    c.to_lowercase().next().unwrap_or(c)
}

/// Simple uppercase mapping. A character whose full mapping is multi-character keeps itself
/// (`ß` stays `ß`), which is the simple mapping for it.
pub(in crate::text) fn simple_upper(c: char) -> char {
    // Greek vowels with an iota subscript have one-letter mappings although their full ones are longer.
    let subscript = match u32::from(c) {
        n @ (0x1F80..=0x1F87 | 0x1F90..=0x1F97 | 0x1FA0..=0x1FA7) => Some(n + 8),
        n @ (0x1FB3 | 0x1FC3 | 0x1FF3) => Some(n + 9),
        _ => None,
    };
    if let Some(upper) = subscript.and_then(char::from_u32) {
        return upper;
    }
    let mut it = c.to_uppercase();
    match (it.next(), it.next()) {
        (Some(u), None) => u,
        _ => c,
    }
}

/// Simple titlecase mapping: the Latin digraphs differ from uppercase, the rest use uppercase.
pub(in crate::text) fn simple_title(c: char) -> char {
    match c as u32 {
        0x1C4..=0x1C6 => '\u{1C5}',
        0x1C7..=0x1C9 => '\u{1C8}',
        0x1CA..=0x1CC => '\u{1CB}',
        0x1F1..=0x1F3 => '\u{1F2}',
        _ => simple_upper(c),
    }
}

/// 42P22 when the case mapping has no determinable collation. `casefold` reports itself as
/// `lower()`, as PostgreSQL does.
pub(in crate::text) fn check_case_collation(collation: u32, function: &str) -> Result<()> {
    if collation != oids::INDETERMINATE_COLLATION {
        return Ok(());
    }
    let msg = format!("could not determine which collation to use for {function}() function");
    Err(PgError::new(SqlState::INDETERMINATE_COLLATION, msg).with_hint("Use the COLLATE clause to set the collation explicitly."))
}

pub(super) fn lower(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    check_case_collation(ctx.collation, "lower")?;
    let s = text_arg(a, 0)?;
    if let TextOrder::Icu(c) = ctx.env.text_order() {
        return c.lower(s).map(Datum::Text);
    }
    Ok(Datum::Text(ctx.ctype().lower(s)))
}

pub(super) fn upper(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    check_case_collation(ctx.collation, "upper")?;
    let s = text_arg(a, 0)?;
    if let TextOrder::Icu(c) = ctx.env.text_order() {
        return c.upper(s).map(Datum::Text);
    }
    Ok(Datum::Text(ctx.ctype().upper(s)))
}

pub(super) fn initcap(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    check_case_collation(ctx.collation, "initcap")?;
    let s = text_arg(a, 0)?;
    if let TextOrder::Icu(c) = ctx.env.text_order() {
        return c.initcap(s).map(Datum::Text);
    }
    Ok(Datum::Text(ctx.ctype().initcap(s)))
}

pub(super) fn ltrim(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let s = text_arg(a, 0)?;
    let set = text_arg(a, 1)?;
    Ok(Datum::Text(s.trim_start_matches(|c: char| set.contains(c)).to_string()))
}

pub(super) fn rtrim(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let s = text_arg(a, 0)?;
    let set = text_arg(a, 1)?;
    Ok(Datum::Text(s.trim_end_matches(|c: char| set.contains(c)).to_string()))
}

pub(super) fn btrim(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let s = text_arg(a, 0)?;
    let set = text_arg(a, 1)?;
    Ok(Datum::Text(s.trim_matches(|c: char| set.contains(c)).to_string()))
}

pub(super) fn ltrim1(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Text(text_arg(a, 0)?.trim_start_matches(' ').to_string()))
}

pub(super) fn rtrim1(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Text(text_arg(a, 0)?.trim_end_matches(' ').to_string()))
}

pub(super) fn btrim1(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Text(text_arg(a, 0)?.trim_matches(' ').to_string()))
}

/// PG `lpad`/`rpad` (oracle_compat.c): truncate to `len` characters, then pad with the repeated
/// `fill` up to `len`. An empty fill never pads.
fn pad_impl(s: &str, len: i32, fill: &str, left: bool) -> Result<String> {
    let target: usize = if len < 0 { 0 } else { len as usize };
    let base = take_chars(s, 0, Some(target));
    if fill.is_empty() {
        return Ok(base.to_string());
    }
    crate::text::size_limit::padded_result_check(target)?;
    let m = target - base.chars().count();
    let fill_chars: Vec<char> = fill.chars().collect();
    let mut pad = String::with_capacity(m);
    for i in 0..m {
        pad.push(fill_chars[i % fill_chars.len()]);
    }
    let mut out = String::with_capacity(base.len() + pad.len());
    if left {
        out.push_str(&pad);
        out.push_str(base);
    } else {
        out.push_str(base);
        out.push_str(&pad);
    }
    Ok(out)
}

pub(super) fn lpad(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let s = text_arg(a, 0)?;
    let len = int4_arg(a, 1)?;
    let fill = text_arg(a, 2)?;
    Ok(Datum::Text(pad_impl(s, len, fill, true)?))
}

pub(super) fn rpad(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let s = text_arg(a, 0)?;
    let len = int4_arg(a, 1)?;
    let fill = text_arg(a, 2)?;
    Ok(Datum::Text(pad_impl(s, len, fill, false)?))
}

/// SQL-language `lpad(text, int4)` (oid 879): pads with spaces.
pub(super) fn lpad2(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let s = text_arg(a, 0)?;
    let len = int4_arg(a, 1)?;
    Ok(Datum::Text(pad_impl(s, len, " ", true)?))
}

/// SQL-language `rpad(text, int4)` (oid 880): pads with spaces.
pub(super) fn rpad2(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let s = text_arg(a, 0)?;
    let len = int4_arg(a, 1)?;
    Ok(Datum::Text(pad_impl(s, len, " ", false)?))
}

pub(super) fn repeat(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let s = text_arg(a, 0)?;
    let n = int4_arg(a, 1)?;
    if n <= 0 || s.is_empty() {
        return Ok(Datum::Text(String::new()));
    }
    let count = n as usize;
    let total = s.len().checked_mul(count).ok_or_else(requested_length_too_large)?;
    crate::text::size_limit::text_result_check(total)?;
    Ok(Datum::Text(s.repeat(count)))
}

pub(super) fn replace_text(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let s = text_arg(a, 0)?;
    let from = text_arg(a, 1)?;
    let to = text_arg(a, 2)?;
    if from.is_empty() {
        return Ok(Datum::Text(s.to_string()));
    }
    let may_overflow = s.len().saturating_mul(to.len()).saturating_add(s.len()) >= MAX_ALLOC_SIZE;
    Ok(Datum::Text(match nondeterministic(ctx.env)? {
        Some(c) => {
            if may_overflow {
                let total = count_pieces(c.split(s, from), to)?;
                build_pieces(c.split(s, from), to, total)?
            } else {
                join_pieces(c.split(s, from), to)?
            }
        }
        // Gone over as they are found: a list of them can take many times the memory of the value.
        None => {
            if may_overflow {
                let total = count_pieces(s.split(from), to)?;
                build_pieces(s.split(from), to, total)?
            } else {
                join_pieces(s.split(from), to)?
            }
        }
    }))
}

/// Count exact output bytes of joining `pieces` with `between` without allocating.
fn count_pieces<'a>(pieces: impl IntoIterator<Item = &'a str>, between: &str) -> Result<usize> {
    let mut len = 0usize;
    for (i, piece) in pieces.into_iter().enumerate() {
        if i > 0 {
            crate::text::format::check_room(len, between.len())?;
            len += between.len();
        }
        crate::text::format::check_room(len, piece.len())?;
        len += piece.len();
    }
    Ok(len)
}

fn build_pieces<'a>(pieces: impl IntoIterator<Item = &'a str>, between: &str, cap: usize) -> Result<String> {
    let mut out = String::with_capacity(cap);
    for (i, piece) in pieces.into_iter().enumerate() {
        if i > 0 {
            out.push_str(between);
        }
        out.push_str(piece);
    }
    Ok(out)
}

/// `pieces` with `between` between them, within PostgreSQL's limit on the size of a string.
fn join_pieces<'a>(pieces: impl IntoIterator<Item = &'a str>, between: &str) -> Result<String> {
    let mut out = String::new();
    for (i, piece) in pieces.into_iter().enumerate() {
        if i > 0 {
            crate::text::format::push_checked(&mut out, between)?;
        }
        crate::text::format::push_checked(&mut out, piece)?;
    }
    Ok(out)
}
