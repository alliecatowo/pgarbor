//! Encoding conversion functions (`convert`, `convert_from`, `convert_to`,
//! `length(bytea, name)`), after the rules of `mbutils.c`.
//!
//! Every conversion PostgreSQL has is here (`encoding_conv`), between all its encodings. UTF8, SQL_ASCII and
//! the single-byte server encodings can also be the encoding of a database; the multibyte server encodings
//! (EUC_*, MULE_INTERNAL) cannot.
//!
//! Values are Rust strings whatever the encoding of the database is:
//!
//! - In a single-byte encoding a string holds the Unicode characters its bytes stand for. A byte without one
//!   (0x81 in WIN1252) is kept as [`UNMAPPED`] plus the byte; no client can send such a character.
//! - In SQL_ASCII, which gives bytes above 0x7f no meaning, the character U+0080 to U+00FF is that byte.
//!
//! So a character is what PostgreSQL counts as one. [`server_bytes`] gives the bytes PostgreSQL stores, for
//! everything that looks at bytes: lengths, hashes, order, conversions.

use std::borrow::Cow;

use pgarbor_common::{PgError, Result, SqlState};

use super::encoding_conv::{self, Stop};
use super::encoding_data::TO_UNICODE;
use super::encoding_mb;
use crate::catalog_data::BuiltinProc;
use crate::context::{FuncCtx, TypeEnv};
use crate::datum::Datum;
use crate::func::{FuncImpl, ScalarFn};
use crate::json::Jsonb;
use crate::system_funcs::ENCODINGS;
pub use crate::system_funcs::encoding_id;

pub const SQL_ASCII: i32 = 0;
pub const UTF8: i32 = 6;
pub const MULE_INTERNAL: i32 = 7;

pub(crate) fn lookup(proc: &BuiltinProc) -> Option<FuncImpl> {
    let f: ScalarFn = match proc.prosrc {
        "pg_convert" => convert,
        "pg_convert_from" => convert_from,
        "pg_convert_to" => convert_to,
        "length_in_encoding" => length_in_encoding,
        "to_ascii_default" => to_ascii_default,
        "to_ascii_enc" => to_ascii_enc,
        "to_ascii_encname" => to_ascii_encname,
        _ => return None,
    };
    Some(FuncImpl::Scalar(f))
}

/// PG `PG_VALID_BE_ENCODING`: an encoding a database can have. The others are for clients only.
pub fn is_server_encoding(encoding: i32) -> bool {
    const KOI8U: i32 = 34;
    (SQL_ASCII..=KOI8U).contains(&encoding)
}

/// The canonical name (PG `pg_encoding_to_char`), empty for an unknown number.
pub fn name_of(encoding: i32) -> &'static str {
    usize::try_from(encoding).ok().and_then(|i| ENCODINGS.get(i)).map_or("", |e| e.0)
}

fn single_byte(encoding: i32) -> Option<&'static [u16; 128]> {
    TO_UNICODE.iter().find(|(id, _)| *id == encoding).map(|(_, table)| table)
}

fn hex_bytes(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("0x{b:02x}")).collect::<Vec<_>>().join(" ")
}

fn invalid_sequence(encoding: i32, rest: &[u8]) -> PgError {
    // The reported bytes are those of the character the lead byte announces.
    let announced = announced_length(encoding, rest);
    PgError::new(
        SqlState::CHARACTER_NOT_IN_REPERTOIRE,
        format!(
            "invalid byte sequence for encoding \"{}\": {}",
            name_of(encoding),
            hex_bytes(rest.get(..announced.min(rest.len())).unwrap_or(rest))
        ),
    )
}

fn untranslatable(bytes: &[u8], from: i32, to: i32) -> PgError {
    PgError::new(
        SqlState::UNTRANSLATABLE_CHARACTER,
        format!(
            "character with byte sequence {} in encoding \"{}\" has no equivalent in encoding \"{}\"",
            hex_bytes(bytes),
            name_of(from),
            name_of(to)
        ),
    )
}

/// First of the 256 private characters that stand for bytes without a character.
pub const UNMAPPED: u32 = 0x10_FF00;
pub const LATIN1: i32 = 8;

/// Plane 14 noncharacter prefix (`U+EFFFE U+EFFFF`) + two nibbles (`U+FDE0..=U+FDEF`) used to
/// carry invalid UTF-8 and embedded NUL bytes inside a `String` for `test_bytea_to_text` /
/// `test_wchars_to_text`. Avoids BMP noncharacters (`U+FDD0..=U+FDEF`) and `UNMAPPED` (`U+10FF00..`).
/// Full separation from normal UTF-8 `text` requires a dedicated `Datum` variant (follow-up).
const RAW_ESC_BYTES: [u8; 8] = [0xF3, 0xAF, 0xBF, 0xBE, 0xF3, 0xAF, 0xBF, 0xBF];
const RAW_ESC_LEN: usize = RAW_ESC_BYTES.len() + 6;
const RAW_NIBBLE_BASE: u32 = 0xFDE0;

fn raw_escape_at(b: &[u8]) -> Option<u8> {
    let n = RAW_ESC_BYTES.len();
    if b.len() >= RAW_ESC_LEN
        && b[..n] == RAW_ESC_BYTES
        && b[n] == 0xEF && b[n + 1] == 0xB7 && (0xA0..=0xAF).contains(&b[n + 2])
        && b[n + 3] == 0xEF && b[n + 4] == 0xB7 && (0xA0..=0xAF).contains(&b[n + 5])
    {
        Some(((b[n + 2] - 0xA0) << 4) | (b[n + 5] - 0xA0))
    } else {
        None
    }
}

fn find_raw_escape(b: &[u8]) -> Option<usize> {
    if b.len() < RAW_ESC_LEN || !b.contains(&RAW_ESC_BYTES[0]) {
        return None;
    }
    let mut i = 0;
    while i + RAW_ESC_LEN <= b.len() {
        if b[i] == RAW_ESC_BYTES[0] && raw_escape_at(&b[i..]).is_some() {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn push_raw_byte(out: &mut String, byte: u8) {
    out.push('\u{EFFFE}');
    out.push('\u{EFFFF}');
    if let Some(hi) = char::from_u32(RAW_NIBBLE_BASE + u32::from(byte >> 4)) { out.push(hi); }
    if let Some(lo) = char::from_u32(RAW_NIBBLE_BASE + u32::from(byte & 0x0F)) { out.push(lo); }
}

/// Whether `text` contains any raw-byte escape sequence produced by [`encode_raw_bytes`].
pub fn has_raw_bytes(text: &str) -> bool {
    find_raw_escape(text.as_bytes()).is_some()
}

/// Encode arbitrary bytes into a valid UTF-8 `String` without NUL bytes.
/// Valid UTF-8 without NUL or the escape marker is returned verbatim.
pub fn encode_raw_bytes(bytes: &[u8]) -> String {
    if !bytes.contains(&0) {
        if let Ok(s) = std::str::from_utf8(bytes) {
            if !has_raw_bytes(s) {
                return s.to_string();
            }
        }
    }
    let mut out = String::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match std::str::from_utf8(&bytes[i..]) {
            Ok(s) => {
                let sb = s.as_bytes();
                let stop = match (sb.iter().position(|&x| x == 0), find_raw_escape(sb)) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (a, b) => a.or(b),
                };
                match stop {
                    None => {
                        out.push_str(s);
                        break;
                    }
                    Some(pos) => {
                        out.push_str(&s[..pos]);
                        push_raw_byte(&mut out, bytes[i + pos]);
                        i += pos + 1;
                    }
                }
            }
            Err(e) => {
                let valid_len = e.valid_up_to();
                let valid = &bytes[i..i + valid_len];
                let stop = match (valid.iter().position(|&x| x == 0), find_raw_escape(valid)) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (a, b) => a.or(b),
                };
                match stop {
                    Some(pos) => {
                        if let Ok(prefix) = std::str::from_utf8(&valid[..pos]) {
                            out.push_str(prefix);
                        }
                        push_raw_byte(&mut out, bytes[i + pos]);
                        i += pos + 1;
                    }
                    None => {
                        if let Ok(prefix) = std::str::from_utf8(valid) {
                            out.push_str(prefix);
                        }
                        push_raw_byte(&mut out, bytes[i + valid_len]);
                        i += valid_len + 1;
                    }
                }
            }
        }
    }
    out
}

/// Decode a `String` produced by [`encode_raw_bytes`] back to its exact raw byte sequence.
pub fn decode_raw_bytes(text: &str) -> Cow<'_, [u8]> {
    let b = text.as_bytes();
    let Some(first) = find_raw_escape(b) else {
        return Cow::Borrowed(b);
    };
    let mut out = Vec::with_capacity(b.len());
    out.extend_from_slice(&b[..first]);
    let mut i = first;
    while i < b.len() {
        if b[i] == RAW_ESC_BYTES[0] {
            if let Some(byte) = raw_escape_at(&b[i..]) {
                out.push(byte);
                i += RAW_ESC_LEN;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    Cow::Owned(out)
}

/// Byte length of `text` after decoding any raw-byte escape sequences.
pub fn raw_byte_len(text: &str) -> usize {
    let b = text.as_bytes();
    let Some(mut i) = find_raw_escape(b) else {
        return b.len();
    };
    let mut len = b.len();
    while i + RAW_ESC_LEN <= b.len() {
        if b[i] == RAW_ESC_BYTES[0] && raw_escape_at(&b[i..]).is_some() {
            len -= RAW_ESC_LEN - 1;
            i += RAW_ESC_LEN;
        } else {
            i += 1;
        }
    }
    len
}

/// Longest prefix of raw UTF-8 bytes before the first NUL or incomplete/invalid character,
/// matching PostgreSQL's `textout` (C-string termination) + psql's `mbprint.c`.
pub fn utf8_display_prefix(bytes: &[u8]) -> &str {
    let mut i = 0;
    while i < bytes.len() && bytes[i] != 0 {
        let len = announced_length(UTF8, &bytes[i..]);
        if i + len > bytes.len() {
            break;
        }
        if std::str::from_utf8(&bytes[i..i + len]).is_err() {
            break;
        }
        i += len;
    }
    std::str::from_utf8(&bytes[..i]).unwrap_or("")
}

/// PG `pg_encoding_max_length`: maximum bytes per character in `encoding`.
pub fn max_length(encoding: i32) -> usize {
    match encoding {
        encoding_mb::EUC_JP
        | encoding_mb::EUC_CN
        | encoding_mb::EUC_KR
        | encoding_mb::EUC_JIS_2004
        | encoding_mb::JOHAB => 3,
        encoding_mb::EUC_TW | UTF8 | MULE_INTERNAL | encoding_mb::GB18030 => 4,
        encoding_mb::SJIS
        | encoding_mb::BIG5
        | encoding_mb::GBK
        | encoding_mb::UHC
        | encoding_mb::SHIFT_JIS_2004 => 2,
        _ => 1,
    }
}

/// PG `pg_mbstrlen_with_len`: character count up to `bytes.len()` or the first NUL byte.
/// Errors with 22021 if a multibyte character extends past `bytes.len()`.
pub fn mbstrlen_with_len(encoding: i32, bytes: &[u8]) -> Result<usize> {
    if max_length(encoding) == 1 {
        return Ok(bytes.len());
    }
    let mut i = 0;
    let mut chars = 0;
    while i < bytes.len() && bytes[i] != 0 {
        let len = announced_length(encoding, &bytes[i..]);
        if i + len > bytes.len() {
            return Err(invalid_character(encoding, &bytes[i..]));
        }
        i += len;
        chars += 1;
    }
    Ok(chars)
}

/// PG `pg_mbcharcliplen_chars`: character count up to `limit` characters, `bytes.len()`, or the
/// first NUL byte. Errors with 22021 if a multibyte character extends past `bytes.len()`.
pub fn mbcharcliplen_chars(encoding: i32, bytes: &[u8], limit: usize) -> Result<usize> {
    if limit == 0 || bytes.is_empty() {
        return Ok(0);
    }
    if max_length(encoding) == 1 {
        return Ok(bytes.len().min(limit));
    }
    let mut i = 0;
    let mut chars = 0;
    while i < bytes.len() && bytes[i] != 0 {
        let len = announced_length(encoding, &bytes[i..]);
        if i + len > bytes.len() {
            return Err(invalid_character(encoding, &bytes[i..]));
        }
        chars += 1;
        if chars == limit {
            break;
        }
        i += len;
    }
    Ok(chars)
}

/// PG `pg_encoding_mb2wchar_with_len` (src/common/wchar.c), returning `(wchar, byte_start)` pairs.
/// Stops at NUL or any incomplete trailing multibyte sequence without raising an error.
pub fn mb2wchar_with_offsets(encoding: i32, bytes: &[u8]) -> Result<Vec<(u32, usize)>> {
    if !is_server_encoding(encoding) {
        return Err(PgError::internal(format!("encoding \"{}\" has no wchar conversion", name_of(encoding))));
    }
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    let rem = |pos: usize| bytes.len() - pos;
    match encoding {
        encoding_mb::EUC_JP | encoding_mb::EUC_KR | encoding_mb::EUC_JIS_2004 => {
            while i < bytes.len() && bytes[i] != 0 {
                let start = i;
                let b0 = bytes[i];
                let w = if b0 == 0x8e {
                    if rem(i) < 2 {
                        break;
                    }
                    i += 2;
                    (0x8eu32 << 8) | u32::from(bytes[start + 1])
                } else if b0 == 0x8f {
                    if rem(i) < 3 {
                        break;
                    }
                    i += 3;
                    (0x8fu32 << 16) | (u32::from(bytes[start + 1]) << 8) | u32::from(bytes[start + 2])
                } else if b0 >= 0x80 {
                    if rem(i) < 2 {
                        break;
                    }
                    i += 2;
                    (u32::from(b0) << 8) | u32::from(bytes[start + 1])
                } else {
                    i += 1;
                    u32::from(b0)
                };
                out.push((w, start));
            }
        }
        encoding_mb::EUC_CN => {
            while i < bytes.len() && bytes[i] != 0 {
                let start = i;
                let b0 = bytes[i];
                let w = if b0 == 0x8e || b0 == 0x8f {
                    if rem(i) < 3 {
                        break;
                    }
                    i += 3;
                    (u32::from(b0) << 16) | (u32::from(bytes[start + 1]) << 8) | u32::from(bytes[start + 2])
                } else if b0 >= 0x80 {
                    if rem(i) < 2 {
                        break;
                    }
                    i += 2;
                    (u32::from(b0) << 8) | u32::from(bytes[start + 1])
                } else {
                    i += 1;
                    u32::from(b0)
                };
                out.push((w, start));
            }
        }
        encoding_mb::EUC_TW => {
            while i < bytes.len() && bytes[i] != 0 {
                let start = i;
                let b0 = bytes[i];
                let w = if b0 == 0x8e {
                    if rem(i) < 4 {
                        break;
                    }
                    i += 4;
                    (0x8eu32 << 24)
                        | (u32::from(bytes[start + 1]) << 16)
                        | (u32::from(bytes[start + 2]) << 8)
                        | u32::from(bytes[start + 3])
                } else if b0 == 0x8f {
                    if rem(i) < 3 {
                        break;
                    }
                    i += 3;
                    (0x8fu32 << 16) | (u32::from(bytes[start + 1]) << 8) | u32::from(bytes[start + 2])
                } else if b0 >= 0x80 {
                    if rem(i) < 2 {
                        break;
                    }
                    i += 2;
                    (u32::from(b0) << 8) | u32::from(bytes[start + 1])
                } else {
                    i += 1;
                    u32::from(b0)
                };
                out.push((w, start));
            }
        }
        UTF8 => {
            while i < bytes.len() && bytes[i] != 0 {
                let start = i;
                let b0 = bytes[i];
                let w = if b0 & 0x80 == 0 {
                    i += 1;
                    u32::from(b0)
                } else if b0 & 0xe0 == 0xc0 {
                    if rem(i) < 2 {
                        break;
                    }
                    i += 2;
                    (u32::from(b0 & 0x1f) << 6) | u32::from(bytes[start + 1] & 0x3f)
                } else if b0 & 0xf0 == 0xe0 {
                    if rem(i) < 3 {
                        break;
                    }
                    i += 3;
                    (u32::from(b0 & 0x0f) << 12)
                        | (u32::from(bytes[start + 1] & 0x3f) << 6)
                        | u32::from(bytes[start + 2] & 0x3f)
                } else if b0 & 0xf8 == 0xf0 {
                    if rem(i) < 4 {
                        break;
                    }
                    i += 4;
                    (u32::from(b0 & 0x07) << 18)
                        | (u32::from(bytes[start + 1] & 0x3f) << 12)
                        | (u32::from(bytes[start + 2] & 0x3f) << 6)
                        | u32::from(bytes[start + 3] & 0x3f)
                } else {
                    i += 1;
                    u32::from(b0)
                };
                out.push((w, start));
            }
        }
        MULE_INTERNAL => {
            while i < bytes.len() && bytes[i] != 0 {
                let start = i;
                let b0 = bytes[i];
                let w = if (0x81..=0x8d).contains(&b0) {
                    if rem(i) < 2 {
                        break;
                    }
                    i += 2;
                    (u32::from(b0) << 16) | u32::from(bytes[start + 1])
                } else if b0 == 0x9a || b0 == 0x9b {
                    if rem(i) < 3 {
                        break;
                    }
                    i += 3;
                    (u32::from(bytes[start + 1]) << 16) | u32::from(bytes[start + 2])
                } else if (0x90..=0x99).contains(&b0) {
                    if rem(i) < 3 {
                        break;
                    }
                    i += 3;
                    (u32::from(b0) << 16) | (u32::from(bytes[start + 1]) << 8) | u32::from(bytes[start + 2])
                } else if b0 == 0x9c || b0 == 0x9d {
                    if rem(i) < 4 {
                        break;
                    }
                    i += 4;
                    (u32::from(bytes[start + 1]) << 16)
                        | (u32::from(bytes[start + 2]) << 8)
                        | u32::from(bytes[start + 3])
                } else {
                    i += 1;
                    u32::from(b0)
                };
                out.push((w, start));
            }
        }
        _ => {
            // Single-byte server encodings (SQL_ASCII, LATIN1..=KOI8U).
            while i < bytes.len() && bytes[i] != 0 {
                out.push((u32::from(bytes[i]), i));
                i += 1;
            }
        }
    }
    Ok(out)
}

/// PG `pg_encoding_mb2wchar_with_len`: convert raw bytes in `encoding` to `pg_wchar` values.
pub fn mb2wchar_with_len(encoding: i32, bytes: &[u8]) -> Result<Vec<u32>> {
    Ok(mb2wchar_with_offsets(encoding, bytes)?.into_iter().map(|(w, _)| w).collect())
}

/// PG `pg_encoding_wchar2mb_with_len` (src/common/wchar.c): convert `pg_wchar` values to bytes.
pub fn wchar2mb_with_len(encoding: i32, wchars: &[u32]) -> Result<Vec<u8>> {
    if !is_server_encoding(encoding) {
        return Err(PgError::internal(format!("encoding \"{}\" has no wchar conversion", name_of(encoding))));
    }
    let mut out = Vec::with_capacity(wchars.len().saturating_mul(max_length(encoding)));
    match encoding {
        encoding_mb::EUC_JP
        | encoding_mb::EUC_CN
        | encoding_mb::EUC_KR
        | encoding_mb::EUC_TW
        | encoding_mb::EUC_JIS_2004 => {
            for &w in wchars {
                if w == 0 {
                    break;
                }
                if (w >> 24) != 0 {
                    out.extend_from_slice(&[(w >> 24) as u8, (w >> 16) as u8, (w >> 8) as u8, w as u8]);
                } else if (w >> 16) != 0 {
                    out.extend_from_slice(&[(w >> 16) as u8, (w >> 8) as u8, w as u8]);
                } else if (w >> 8) != 0 {
                    out.extend_from_slice(&[(w >> 8) as u8, w as u8]);
                } else {
                    out.push(w as u8);
                }
            }
        }
        UTF8 => {
            for &w in wchars {
                if w == 0 {
                    break;
                }
                if w <= 0x7f {
                    out.push(w as u8);
                } else if w <= 0x7ff {
                    out.push((0xc0 | ((w >> 6) & 0x1f)) as u8);
                    out.push((0x80 | (w & 0x3f)) as u8);
                } else if w <= 0xffff {
                    out.push((0xe0 | ((w >> 12) & 0x0f)) as u8);
                    out.push((0x80 | ((w >> 6) & 0x3f)) as u8);
                    out.push((0x80 | (w & 0x3f)) as u8);
                } else {
                    out.push((0xf0 | ((w >> 18) & 0x07)) as u8);
                    out.push((0x80 | ((w >> 12) & 0x3f)) as u8);
                    out.push((0x80 | ((w >> 6) & 0x3f)) as u8);
                    out.push((0x80 | (w & 0x3f)) as u8);
                }
            }
        }
        MULE_INTERNAL => {
            for &w in wchars {
                if w == 0 {
                    break;
                }
                let lb = (w >> 16) as u8;
                match lb {
                    0x81..=0x8d => out.extend_from_slice(&[lb, w as u8]),
                    0x90..=0x99 => out.extend_from_slice(&[lb, (w >> 8) as u8, w as u8]),
                    0xa0..=0xdf => out.extend_from_slice(&[0x9a, lb, w as u8]),
                    0xe0..=0xef => out.extend_from_slice(&[0x9b, lb, w as u8]),
                    0xf0..=0xf4 => out.extend_from_slice(&[0x9c, lb, (w >> 8) as u8, w as u8]),
                    0xf5..=0xfe => out.extend_from_slice(&[0x9d, lb, (w >> 8) as u8, w as u8]),
                    _ => out.push(w as u8),
                }
            }
        }
        _ => {
            for &w in wchars {
                if w == 0 {
                    break;
                }
                out.push(w as u8);
            }
        }
    }
    Ok(out)
}

/// Whether PGArbor can keep text in this server encoding.
pub fn is_supported_server_encoding(encoding: i32) -> bool {
    matches!(encoding, UTF8 | SQL_ASCII) || (is_server_encoding(encoding) && single_byte(encoding).is_some())
}

/// The bytes `text` has in a database with `encoding`.
pub fn server_bytes(encoding: i32, text: &str) -> Cow<'_, [u8]> {
    if encoding == UTF8 {
        return decode_raw_bytes(text);
    }
    if text.is_ascii() {
        return Cow::Borrowed(text.as_bytes());
    }
    let table = single_byte(encoding);
    let byte = |c: char| {
        let code = u32::from(c);
        let mapped = table.and_then(|t| t.iter().position(|&u| u != 0 && u32::from(u) == code)).map(|i| i as u8 | 0x80);
        // Below 0x100 is a byte of SQL_ASCII, from UNMAPPED on a byte without a character.
        mapped.filter(|_| !c.is_ascii()).unwrap_or((code & 0xff) as u8)
    };
    Cow::Owned(text.chars().map(byte).collect())
}

/// Number of bytes `text` has in a database with `encoding`.
pub fn server_length(encoding: i32, text: &str) -> usize {
    if encoding == UTF8 { raw_byte_len(text) } else { text.chars().count() }
}

/// `name` cut to the length of an identifier, which is 63 bytes of the database encoding, on a character
/// boundary (PG `truncate_identifier`).
pub fn clip_identifier(encoding: i32, name: &str) -> &str {
    let end = if encoding == UTF8 {
        let mut end = name.len().min(63);
        while !name.is_char_boundary(end) {
            end -= 1;
        }
        end
    } else {
        // A character of the other encodings kept here is one byte.
        name.char_indices().nth(63).map_or(name.len(), |(i, _)| i)
    };
    &name[..end]
}

/// The string for `bytes`, which must be valid in the database encoding `encoding` (22021 if not).
pub fn server_text(encoding: i32, bytes: &[u8]) -> Result<Cow<'_, str>> {
    verify(bytes, encoding)?;
    if encoding == UTF8 || bytes.is_ascii() {
        return std::str::from_utf8(bytes).map(Cow::Borrowed).map_err(|e| {
            invalid_sequence(UTF8, bytes.get(e.valid_up_to()..).unwrap_or_default())
        });
    }
    let table = single_byte(encoding);
    let character = |&b: &u8| match table.and_then(|t| t.get(usize::from(b.checked_sub(0x80)?))) {
        Some(0) => char::from_u32(UNMAPPED + u32::from(b)),
        Some(&u) => char::from_u32(u32::from(u)),
        None => None,
    };
    Ok(Cow::Owned(bytes.iter().map(|b| character(b).unwrap_or(char::from(*b))).collect()))
}

/// The string for a character given as Unicode code point, as `\u` escapes do (PG `pg_unicode_to_server`).
pub fn unicode_to_server(encoding: i32, c: char) -> Result<char> {
    if c.is_ascii() || encoding == UTF8 {
        return Ok(c);
    }
    if encoding == SQL_ASCII {
        return Err(no_conversion(UTF8, SQL_ASCII));
    }
    transcode(c.encode_utf8(&mut [0; 4]).as_bytes(), UTF8, encoding).map(|_| c)
}

/// Whether a database with `encoding` can keep the character `c` of a string.
fn is_kept(encoding: i32, c: char) -> bool {
    let code = u32::from(c);
    match single_byte(encoding) {
        _ if c.is_ascii() => true,
        Some(table) => (UNMAPPED..UNMAPPED + 0x100).contains(&code) || table.iter().any(|&u| u32::from(u) == code),
        None => encoding == UTF8 || code < 0x100,
    }
}

/// 22P05 when a function made a character that the database encoding does not have, out of an escape in its
/// argument or as the other case of a character.
pub fn check_result(env: &dyn TypeEnv, result: &Datum) -> Result<()> {
    let encoding = env.database_text().encoding;
    if encoding == UTF8 {
        return Ok(());
    }
    let check = |s: &str| match s.chars().find(|c| !is_kept(encoding, *c)) {
        Some(c) => unicode_to_server(encoding, c).map(drop),
        None => Ok(()),
    };
    match result {
        Datum::Text(s) | Datum::Json(s) => check(s),
        Datum::Jsonb(value) => {
            let mut stack = vec![value];
            while let Some(value) = stack.pop() {
                match value {
                    Jsonb::String(s) => check(s)?,
                    Jsonb::Array(items) => stack.extend(items),
                    Jsonb::Object(pairs) => {
                        pairs.iter().try_for_each(|(key, _)| check(key))?;
                        stack.extend(pairs.iter().map(|(_, value)| value));
                    }
                    Jsonb::Null | Jsonb::Bool(_) | Jsonb::Number(_) => {}
                }
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn no_conversion(from: i32, to: i32) -> PgError {
    let e = format!("conversion between {} and {} is not supported", name_of(from), name_of(to));
    PgError::new(SqlState::FEATURE_NOT_SUPPORTED, e)
}

/// Whether clients with the encoding `client` can use a database in `server` (PG `SetClientEncoding`).
pub fn check_client_encoding(client: i32, server: i32) -> Result<()> {
    let same = client == server || client == SQL_ASCII || server == SQL_ASCII;
    let both_ways = encoding_conv::exists(client, server) && encoding_conv::exists(server, client);
    if same || both_ways { Ok(()) } else { Err(no_conversion(client, server)) }
}

/// What a client sent, as the string a database in `server` keeps (PG `pg_client_to_server`).
pub fn from_client(bytes: &[u8], client: i32, server: i32) -> Result<Cow<'_, str>> {
    if client == server || client == SQL_ASCII {
        return server_text(server, bytes);
    }
    if server == SQL_ASCII {
        // The bytes are kept as they are; those of an encoding only clients have must be ASCII.
        if is_server_encoding(client) {
            verify(bytes, client)?;
        } else if let Some(at) = bytes.iter().position(|&b| b == 0 || b >= 0x80) {
            return Err(invalid_sequence(SQL_ASCII, bytes.get(at..).unwrap_or_default()));
        }
        return server_text(server, bytes);
    }
    match transcode(bytes, client, server)? {
        converted if converted == bytes => server_text(server, bytes),
        converted => Ok(Cow::Owned(server_text(server, &converted)?.into_owned())),
    }
}

/// `text` of a database in `server` in the encoding of a client (PG `pg_server_to_client`).
pub fn to_client(text: &str, server: i32, client: i32) -> Result<Cow<'_, [u8]>> {
    let bytes = server_bytes(server, text);
    if client == server || client == SQL_ASCII {
        return Ok(bytes);
    }
    if server == SQL_ASCII {
        verify(&bytes, client)?;
        return Ok(bytes);
    }
    transcode(&bytes, server, client).map(Cow::Owned)
}

/// Converts between what a client sends and receives and the strings of its database.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextCodec {
    pub client: i32,
    pub server: i32,
}

impl Default for TextCodec {
    fn default() -> TextCodec {
        TextCodec { client: UTF8, server: UTF8 }
    }
}

impl TextCodec {
    pub fn decode<'b>(&self, bytes: &'b [u8]) -> Result<Cow<'b, str>> {
        from_client(bytes, self.client, self.server)
    }
    pub fn encode<'t>(&self, text: &'t str) -> Result<Cow<'t, [u8]>> {
        to_client(text, self.server, self.client)
    }
}

/// Check that `bytes` is valid in `encoding` and return its length in characters.
fn verify(bytes: &[u8], encoding: i32) -> Result<usize> {
    let nul = bytes.iter().position(|&b| b == 0);
    let bad_from = |at: usize| invalid_sequence(encoding, bytes.get(at..).unwrap_or_default());
    if encoding == UTF8 {
        let valid = std::str::from_utf8(bytes);
        let bad = valid.as_ref().err().map(|e| e.valid_up_to());
        return match (nul.into_iter().chain(bad).min(), valid) {
            (None, Ok(s)) => Ok(s.chars().count()),
            (at, _) => Err(bad_from(at.unwrap_or(0))),
        };
    }
    // A multibyte check reports a NUL where PostgreSQL does: at a character boundary it is the
    // invalid byte itself, and inside a character the error starts at the character's lead byte.
    if encoding_mb::is_multibyte(encoding) {
        return encoding_mb::check(encoding, bytes).map_err(bad_from);
    }
    match nul {
        Some(at) => Err(bad_from(at)),
        None => Ok(bytes.len()),
    }
}

/// Convert as far as the input is good, which is what a conversion function reports when it may not fail:
/// the bytes consumed, their conversion and the error that stopped it. `Err` when there is no conversion.
pub fn convert_prefix(bytes: &[u8], from: i32, to: i32) -> Result<(usize, Vec<u8>, Option<PgError>)> {
    let copied = from == to || from == SQL_ASCII || to == SQL_ASCII;
    if !copied && !encoding_conv::exists(from, to) {
        return Err(PgError::new(
            SqlState::UNDEFINED_FUNCTION,
            format!(
                "default conversion function for encoding \"{}\" to \"{}\" does not exist",
                name_of(from),
                name_of(to)
            ),
        ));
    }
    let mut out = Vec::with_capacity(bytes.len());
    if copied {
        // Nothing to convert: the bytes have to be good in the encoding that gives them a meaning.
        let source = if from == SQL_ASCII { to } else { from };
        let good = match verify(bytes, source) {
            Ok(_) => (bytes.len(), None),
            Err(e) => (good_length(bytes, source), Some(e)),
        };
        out.extend_from_slice(bytes.get(..good.0).unwrap_or_default());
        return Ok((good.0, out, good.1));
    }
    let mut at = 0;
    while let Some(rest) = bytes.get(at..).filter(|rest| !rest.is_empty()) {
        match encoding_conv::step(from, to, rest, &mut out) {
            Ok(taken) => at += taken.max(1),
            Err(Stop::Invalid(bad)) => return Ok((at, out, Some(invalid_sequence(from, bad)))),
            Err(Stop::Untranslatable(bad)) => {
                let length = announced_length(from, bad).min(bad.len());
                return Ok((at, out, Some(untranslatable(bad.get(..length).unwrap_or(bad), from, to))));
            }
        }
    }
    Ok((at, out, None))
}

/// The number of bytes before the first character that is bad in `encoding`.
fn good_length(bytes: &[u8], encoding: i32) -> usize {
    if encoding == UTF8 {
        let valid = match std::str::from_utf8(bytes) {
            Ok(_) => bytes.len(),
            Err(e) => e.valid_up_to(),
        };
        return bytes.iter().position(|&b| b == 0).map_or(valid, |nul| nul.min(valid));
    }
    if encoding_mb::is_multibyte(encoding) {
        return encoding_mb::check(encoding, bytes).map_or_else(|at| at, |_| bytes.len());
    }
    bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len())
}

/// PG `pg_encoding_mblen`: the length the first character announces.
pub fn announced_length(encoding: i32, bytes: &[u8]) -> usize {
    match bytes.first() {
        Some(b) if encoding == UTF8 && b & 0xe0 == 0xc0 => 2,
        Some(b) if encoding == UTF8 && b & 0xf0 == 0xe0 => 3,
        Some(b) if encoding == UTF8 && b & 0xf8 == 0xf0 => 4,
        Some(_) if encoding_mb::is_multibyte(encoding) => encoding_mb::mblen(encoding, bytes),
        _ => 1,
    }
}

/// The error for a character that `bytes` does not hold whole.
pub fn invalid_character(encoding: i32, bytes: &[u8]) -> PgError {
    invalid_sequence(encoding, bytes)
}

/// PG `pg_verify_mbstr` with `noError`: whether the bytes are good, and how many are before the first bad one.
pub fn valid_prefix(encoding: i32, bytes: &[u8]) -> usize {
    good_length(bytes, encoding)
}

/// Convert all of `bytes`, which are `from`, into `to`.
fn transcode(bytes: &[u8], from: i32, to: i32) -> Result<Vec<u8>> {
    match convert_prefix(bytes, from, to)? {
        (_, converted, None) => Ok(converted),
        (_, _, Some(error)) => Err(error),
    }
}

fn bytes_arg(args: &[Datum], i: usize) -> Result<&[u8]> {
    match args.get(i) {
        Some(Datum::Bytea(b)) => Ok(b),
        _ => Err(PgError::internal("conversion function expects a bytea argument")),
    }
}

fn text_arg(args: &[Datum], i: usize) -> Result<&str> {
    match args.get(i) {
        Some(Datum::Text(s)) => Ok(s),
        _ => Err(PgError::internal("conversion function expects a text argument")),
    }
}

/// The encoding named by argument `i`; `role` is the wording of the error for an unknown name.
fn encoding_arg(args: &[Datum], i: usize, role: &str) -> Result<i32> {
    let name = text_arg(args, i)?;
    encoding_id(name).ok_or_else(|| {
        PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("invalid {role}encoding name \"{name}\""))
    })
}

fn converted(bytes: &[u8], from: i32, to: i32) -> Result<Vec<u8>> {
    verify(bytes, from)?;
    transcode(bytes, from, to)
}

fn convert(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let from = encoding_arg(args, 1, "source ")?;
    let to = encoding_arg(args, 2, "destination ")?;
    Ok(Datum::Bytea(converted(bytes_arg(args, 0)?, from, to)?))
}

fn convert_from(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let from = encoding_arg(args, 1, "source ")?;
    let server = ctx.env.database_text().encoding;
    server_text(server, &converted(bytes_arg(args, 0)?, from, server)?).map(|s| Datum::Text(s.into_owned()))
}

fn convert_to(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let to = encoding_arg(args, 1, "destination ")?;
    let server = ctx.env.database_text().encoding;
    Ok(Datum::Bytea(converted(&server_bytes(server, text_arg(args, 0)?), server, to)?))
}

fn length_in_encoding(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let encoding = encoding_arg(args, 1, "")?;
    let length = verify(bytes_arg(args, 0)?, encoding)?;
    i32::try_from(length)
        .map(Datum::Int4)
        .map_err(|_| PgError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "integer out of range"))
}

/// What `to_ascii` writes for the bytes 0x80 to 0xff, per encoding it knows.
const ASCII_APPROXIMATIONS: [(i32, &[u8; 128]); 4] = [
    (8, b"                                  cL Y  \"Ca  -R     'u .,      ?AAAAAAACEEEEIIII NOOOOOxOUUUUYTBaaaaaaaceeeeiiii nooooo/ouuuuyty"),
    (9, b"                                 A L LS \"SSTZ-ZZ a,l'ls ,sstz\"zzRAAAALCCCEEEEIIDDNNOOOOxRUUUUYTBraaaalccceeeeiiddnnoooo/ruuuuyt."),
    (16, b"                                  cL YS sCa  -R     Zu .z   EeY?AAAAAAACEEEEIIII NOOOOOxOUUUUYTBaaaaaaaceeeeiiii nooooo/ouuuuyty"),
    (29, b"  ' \"    %S<STZZ `'\"\".--  s>stzz   L A  \"CS  -RZ  ,l'u .,as L\"lzRAAAALCCCEEEEIIDDNNOOOOxRUUUUYTBraaaalccceeeeiiddnnoooo/ruuuuyt "),
];

/// `to_ascii` of the bytes `text` has in the database, read as `encoding` (PG `ascii.c`).
fn ascii_of(text: &str, server: i32, encoding: i32) -> Result<Datum> {
    let Some((_, table)) = ASCII_APPROXIMATIONS.iter().find(|(id, _)| *id == encoding) else {
        let e = format!("encoding conversion from {} to ASCII not supported", name_of(encoding));
        return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, e));
    };
    let ascii = |&b: &u8| char::from(b.checked_sub(0x80).and_then(|i| table.get(usize::from(i))).copied().unwrap_or(b));
    Ok(Datum::Text(server_bytes(server, text).iter().map(ascii).collect()))
}

fn to_ascii_default(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let server = ctx.env.database_text().encoding;
    ascii_of(text_arg(args, 0)?, server, server)
}

fn to_ascii_enc(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let Some(&Datum::Int4(encoding)) = args.get(1) else {
        return Err(PgError::internal("to_ascii expects an integer encoding"));
    };
    if name_of(encoding).is_empty() {
        let e = format!("{encoding} is not a valid encoding code");
        return Err(PgError::new(SqlState::UNDEFINED_OBJECT, e));
    }
    ascii_of(text_arg(args, 0)?, ctx.env.database_text().encoding, encoding)
}

fn to_ascii_encname(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let name = text_arg(args, 1)?;
    let Some(encoding) = encoding_id(name) else {
        let e = format!("{name} is not a valid encoding name");
        return Err(PgError::new(SqlState::UNDEFINED_OBJECT, e));
    };
    ascii_of(text_arg(args, 0)?, ctx.env.database_text().encoding, encoding)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(name: &str) -> i32 {
        encoding_id(name).unwrap()
    }

    #[test]
    fn identifiers_are_cut_at_63_bytes_of_the_database_encoding() {
        // PostgreSQL 18.6: a LATIN1 database keeps 63 of 70 "\u{e9}", a UTF8 one 31.
        let name = "\u{e9}".repeat(70);
        assert_eq!(clip_identifier(LATIN1, &name).chars().count(), 63);
        assert_eq!(clip_identifier(UTF8, &name).chars().count(), 31);
    }

    #[test]
    fn to_ascii_reads_the_bytes_as_the_named_encoding() {
        // PostgreSQL 18.6: to_ascii('Karél', 'latin1') in a UTF8 database is 'KarACl'.
        let Ok(Datum::Text(s)) = ascii_of("Kar\u{e9}l", UTF8, LATIN1) else { panic!("to_ascii failed") };
        assert_eq!(s, "KarACl");
        assert!(ascii_of("a", UTF8, UTF8).is_err());
    }

    #[test]
    fn direct_cyrillic_mapping_is_not_the_unicode_round_trip() {
        // Through Unicode, KOI8R 0xA4 would become WIN866 0xD6; PostgreSQL maps it to 0xF3.
        assert_eq!(converted(&[0xa4], id("koi8r"), id("win866")).unwrap(), vec![0xf3]);
    }

    #[test]
    fn a_nul_inside_a_multibyte_character_is_reported_from_its_lead_byte() {
        // Oracle (PostgreSQL 18.6): convert('\xa100', 'EUC_KR', 'UTF8') reports 0xa1 0x00, and a
        // NUL at a character boundary is reported alone.
        let msg = |bytes: &[u8]| match converted(bytes, id("EUC_KR"), id("UTF8")) {
            Ok(_) => String::from("ok"),
            Err(e) => e.message.to_string(),
        };
        assert_eq!(msg(&[0xa1, 0x00]), "invalid byte sequence for encoding \"EUC_KR\": 0xa1 0x00");
        assert_eq!(msg(&[0x41, 0x00]), "invalid byte sequence for encoding \"EUC_KR\": 0x00");
    }

    #[test]
    fn databases_keep_the_bytes_of_their_encoding() {
        let (win1252, koi8r) = (id("win1252"), id("koi8r"));
        let bytes: Vec<u8> = (1..=255).collect();
        for encoding in [SQL_ASCII, LATIN1, win1252, koi8r, id("iso88598")] {
            let text = server_text(encoding, &bytes).unwrap();
            assert_eq!(text.chars().count(), bytes.len());
            assert_eq!(*server_bytes(encoding, &text), bytes, "{}", name_of(encoding));
        }
        assert_eq!(from_client("\u{e9}".as_bytes(), UTF8, LATIN1).unwrap(), "\u{e9}");
        assert_eq!(from_client("\u{e9}".as_bytes(), UTF8, SQL_ASCII).unwrap(), "\u{c3}\u{a9}");
        assert_eq!(from_client(&[0xe9], LATIN1, UTF8).unwrap(), "\u{e9}");
        assert_eq!(*to_client("\u{c3}\u{a9}", SQL_ASCII, UTF8).unwrap(), *"\u{e9}".as_bytes());
        assert_eq!(*to_client("\u{e9}", UTF8, LATIN1).unwrap(), [0xe9]);
        let unmapped = server_text(win1252, &[0x81]).unwrap();
        for e in [
            from_client("\u{20ac}".as_bytes(), UTF8, LATIN1).unwrap_err(),
            from_client(unmapped.as_bytes(), UTF8, win1252).unwrap_err(),
            to_client(&unmapped, win1252, UTF8).unwrap_err(),
        ] {
            assert_eq!(e.sqlstate, SqlState::UNTRANSLATABLE_CHARACTER);
        }
        assert!(check_client_encoding(LATIN1, UTF8).is_ok() && check_client_encoding(LATIN1, koi8r).is_err());
    }

    #[test]
    fn single_byte_round_trip_and_errors() {
        let latin2 = id("latin2");
        let back = converted("\u{105}".as_bytes(), UTF8, latin2).unwrap();
        assert_eq!(converted(&back, latin2, UTF8).unwrap(), "\u{105}".as_bytes());
        let err = converted(&[0x81], id("win1252"), UTF8).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::UNTRANSLATABLE_CHARACTER);
        let err = converted(b"a", id("latin1"), latin2).map(|_| ()).map_err(|e| e.sqlstate);
        assert_eq!(err, Err(SqlState::UNDEFINED_FUNCTION));
    }

    #[test]
    fn raw_bytes_round_trip_arbitrary_sequences() {
        let cases: &[&[u8]] = &[
            b"", b"caf\xc3\xa9", b"caf\xc3", b"caf\xc3\xa9\x00dcba", b"caf\xc3\x00dcba",
            b"\x00", b"\x80", b"\xfb\x82\x83\x84\x85", b"\xfd\x82\x83\x84\x85\x86",
            "\u{FDD0}".as_bytes(), "\u{FDD0}\u{FDE0}\u{FDE0}".as_bytes(),
            "\u{FDD0}\u{FDE4}\u{FDE1}".as_bytes(),
            "\u{EFFFE}\u{EFFFF}\u{FDE0}\u{FDE0}".as_bytes(),
            b"a\xef\xb7\x90\xef\xb7\xa0\xef\xb7\xa0\x00\xc3",
            b"a\xf3\xaf\xbf\xbe\xf3\xaf\xbf\xbf\xef\xb7\xa0\xef\xb7\xa0\x00\xc3",
        ];
        for &bytes in cases {
            let encoded = encode_raw_bytes(bytes);
            assert!(!encoded.contains('\0'));
            assert_eq!(decode_raw_bytes(&encoded).as_ref(), bytes, "{bytes:?}");
            assert_eq!(raw_byte_len(&encoded), bytes.len(), "{bytes:?}");
            assert_eq!(server_bytes(UTF8, &encoded).as_ref(), bytes, "{bytes:?}");
            assert_eq!(server_length(UTF8, &encoded), bytes.len(), "{bytes:?}");
        }
        // Valid UTF-8 including BMP noncharacters U+FDD0..U+FDEF stays completely untouched.
        for s in ["café", "\u{FDD0}", "\u{FDD0}\u{FDE4}\u{FDE1}", "\u{FDD0}\u{FDE0}\u{FDE0}"] {
            assert!(!has_raw_bytes(s), "{s:?}");
            assert_eq!(decode_raw_bytes(s).as_ref(), s.as_bytes(), "{s:?}");
            assert_eq!(raw_byte_len(s), s.len(), "{s:?}");
            assert_eq!(encode_raw_bytes(s.as_bytes()), s, "{s:?}");
        }
    }

    #[test]
    fn wchar_round_trip_matches_pg18_encoding_tests() {
        let check = |enc: &str, input: &[u8], expected_wchars: &[i32], expected_rt: &[u8]| {
            let eid = id(enc);
            let wchars = mb2wchar_with_len(eid, input).unwrap();
            let got_i32: Vec<i32> = wchars.iter().map(|&w| w as i32).collect();
            assert_eq!(got_i32, expected_wchars, "{enc} {input:x?}");
            let rt = wchar2mb_with_len(eid, &wchars).unwrap();
            assert_eq!(rt, expected_rt, "{enc} {input:x?}");
        };
        check("LATIN1", b"a", &[97], b"a");
        check("LATIN1", &[0xe9], &[233], &[0xe9]);
        check("EUC_JP", &[0x80], &[], &[]);
        check("EUC_JP", &[0x80, 0x02], &[32770], &[0x80, 0x02]);
        check("EUC_JP", &[0x8e, 0x02], &[36354], &[0x8e, 0x02]);
        check("EUC_JP", &[0x8f, 0x02, 0x03], &[9372163], &[0x8f, 0x02, 0x03]);
        check("EUC_CN", &[0x8e, 0x02], &[], &[]);
        check("EUC_CN", &[0x8e, 0x02, 0x03], &[9306627], &[0x8e, 0x02, 0x03]);
        check("EUC_TW", &[0x8e, 0x02, 0x03], &[], &[]);
        check("EUC_TW", &[0x8e, 0x02, 0x03, 0x04], &[-1912470780], &[0x8e, 0x02, 0x03, 0x04]);
        check("UTF8", &[0xdf], &[], &[]);
        check("UTF8", &[0xdf, 0x82], &[1986], &[0xdf, 0x82]);
        check("UTF8", &[0xef, 0x82, 0x83], &[61571], &[0xef, 0x82, 0x83]);
        check("UTF8", &[0xf7, 0x82, 0x83, 0x84], &[1843396], &[0xf7, 0x82, 0x83, 0x84]);
        check("UTF8", &[0xfb, 0x82], &[251, 130], &[0xc3, 0xbb, 0xc2, 0x82]);
        check("UTF8", &[0xfd, 0x82, 0x83], &[253, 130, 131], &[0xc3, 0xbd, 0xc2, 0x82, 0xc2, 0x83]);
        check("MULE_INTERNAL", &[0x81, 0x82], &[8454274], &[0x81, 0x82]);
        check("MULE_INTERNAL", &[0x90, 0x82, 0x83], &[9470595], &[0x90, 0x82, 0x83]);
        assert_eq!(utf8_display_prefix(b"caf\xc3"), "caf");
        assert_eq!(utf8_display_prefix(b"caf\xc3\xa9\x00dcba"), "caf\u{e9}");
        assert_eq!(utf8_display_prefix(b"abcd\xc3\x00fac"), "abcd");
        assert_eq!(utf8_display_prefix(b"\xc3\x00"), "");
        assert_eq!(mbstrlen_with_len(UTF8, b"caf\xc3\xa9\x00dcba").unwrap(), 4);
        assert_eq!(mbstrlen_with_len(UTF8, b"caf\xc3\x00dcba").unwrap(), 8);
        assert_eq!(mbstrlen_with_len(UTF8, b"caf\xc3").unwrap_err().message, "invalid byte sequence for encoding \"UTF8\": 0xc3");
        assert_eq!(max_length(UTF8), 4);
        assert_eq!(max_length(LATIN1), 1);
        assert_eq!(max_length(id("EUC_JP")), 3);
        assert_eq!(max_length(id("SJIS")), 2);
    }
}
