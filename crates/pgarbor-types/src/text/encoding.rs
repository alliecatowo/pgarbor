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
    if !bytes.contains(&0)
        && let Ok(s) = std::str::from_utf8(bytes)
            && !has_raw_bytes(s) {
                return s.to_string();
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
        if b[i] == RAW_ESC_BYTES[0]
            && let Some(byte) = raw_escape_at(&b[i..]) {
                out.push(byte);
                i += RAW_ESC_LEN;
                continue;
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


#[path = "encoding_codec.rs"]
mod encoding_codec;
pub use encoding_codec::{
    TextCodec, announced_length, check_client_encoding, check_result, clip_identifier,
    convert_prefix, from_client, invalid_character, is_supported_server_encoding, server_bytes,
    server_length, server_text, to_client, unicode_to_server, valid_prefix,
};
use encoding_codec::{
    convert, convert_from, convert_to, length_in_encoding, to_ascii_default, to_ascii_enc,
    to_ascii_encname,
};
