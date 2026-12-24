//! Encoding conversion functions (`convert`, `convert_from`, `convert_to`,
//! `length(bytea, name)`), after the rules of `mbutils.c`.
//!
//! UTF8, SQL_ASCII and the single-byte encodings are complete, also as the encoding of a database. The
//! multibyte East Asian encodings are verified and converted to and from UTF8 by [`encoding_mb`] (EUC_JP,
//! EUC_CN, EUC_KR, EUC_TW, SJIS, BIG5, GBK, UHC, JOHAB); as the encoding of a database, or for EUC_JIS_2004,
//! SHIFT_JIS_2004 and GB18030 conversions, they are 0A000.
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

use super::encoding_data::{DIRECT, TO_UNICODE};
use super::encoding_mb;
use crate::catalog_data::BuiltinProc;
use crate::context::{FuncCtx, TypeEnv};
use crate::datum::Datum;
use crate::func::{FuncImpl, ScalarFn};
use crate::json::Jsonb;
use crate::system_funcs::ENCODINGS;
pub use crate::system_funcs::encoding_id;

const LEASE: &str = "TYP-14";
pub const SQL_ASCII: i32 = 0;
pub const UTF8: i32 = 6;
const MULE_INTERNAL: i32 = 7;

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

fn multibyte_unsupported(encoding: i32) -> PgError {
    PgError::unimplemented(LEASE, format!("non-ASCII text in encoding {}", name_of(encoding)))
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

/// Whether PGArbor can keep text in this server encoding.
pub fn is_supported_server_encoding(encoding: i32) -> bool {
    matches!(encoding, UTF8 | SQL_ASCII) || (is_server_encoding(encoding) && single_byte(encoding).is_some())
}

/// The bytes `text` has in a database with `encoding`.
pub fn server_bytes(encoding: i32, text: &str) -> Cow<'_, [u8]> {
    if encoding == UTF8 || text.is_ascii() {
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
    if encoding == UTF8 { text.len() } else { text.chars().count() }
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
    let direct = |from, to| DIRECT.iter().any(|(f, t, _)| *f == from && *t == to);
    let same = client == server || client == SQL_ASCII || server == SQL_ASCII;
    if same || client == UTF8 || server == UTF8 || direct(client, server) { Ok(()) } else { Err(no_conversion(client, server)) }
}

/// What a client sent, as the string a database in `server` keeps (PG `pg_client_to_server`).
pub fn from_client(bytes: &[u8], client: i32, server: i32) -> Result<Cow<'_, str>> {
    if client == server || client == SQL_ASCII {
        return server_text(server, bytes);
    }
    verify(bytes, client)?;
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
    if let Some(at) = nul {
        return Err(bad_from(at));
    }
    if encoding == SQL_ASCII || single_byte(encoding).is_some() || bytes.is_ascii() {
        return Ok(bytes.len());
    }
    Err(multibyte_unsupported(encoding))
}

/// Convert as far as the input is good, which is what a conversion function reports when it may not fail:
/// the bytes consumed, their conversion and the error that stopped it. `Err` when there is no conversion.
pub fn convert_prefix(bytes: &[u8], from: i32, to: i32) -> Result<(usize, Vec<u8>, Option<PgError>)> {
    transcode(&[], from, to)?;
    // The encoding whose characters the input holds.
    let source = if from == SQL_ASCII { to } else { from };
    let (mut at, mut out) = (0, Vec::new());
    while let Some(&lead) = bytes.get(at) {
        let length = match lead {
            0..=0x7f => 1,
            0xc0..=0xdf if source == UTF8 => 2,
            0xe0..=0xef if source == UTF8 => 3,
            0xf0..=0xf7 if source == UTF8 => 4,
            _ if encoding_mb::is_multibyte(source) => encoding_mb::mblen(source, &bytes[at..]),
            _ => 1,
        };
        let end = bytes.len().min(at + length.max(1));
        let one = &bytes[at..end];
        match verify(one, from).and_then(|_| transcode(one, from, to)) {
            Ok(converted) => out.extend_from_slice(&converted),
            // Only bad input stops a conversion; a table that is missing here is no result.
            Err(e) if matches!(e.sqlstate, SqlState::CHARACTER_NOT_IN_REPERTOIRE | SqlState::UNTRANSLATABLE_CHARACTER) => {
                return Ok((at, out, Some(e)))
            }
            Err(e) => return Err(e),
        }
        at = end;
    }
    Ok((at, out, None))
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
    match convert_prefix(bytes, encoding, encoding) {
        Ok((good, _, _)) => good,
        Err(_) => 0,
    }
}

/// Convert bytes already verified as `from` into `to`.
fn transcode(bytes: &[u8], from: i32, to: i32) -> Result<Vec<u8>> {
    if from == to || to == SQL_ASCII {
        return Ok(bytes.to_vec());
    }
    if from == SQL_ASCII {
        verify(bytes, to)?;
        return Ok(bytes.to_vec());
    }
    if let Some((_, _, table)) = DIRECT.iter().find(|(f, t, _)| *f == from && *t == to) {
        return bytes
            .iter()
            .map(|&b| match b.checked_sub(0x80).and_then(|i| table.get(usize::from(i))) {
                None => Ok(b),
                Some(0) => Err(untranslatable(&[b], from, to)),
                Some(&mapped) => Ok(mapped),
            })
            .collect();
    }
    let other = if from == UTF8 { to } else { from };
    if (from != UTF8 && to != UTF8) || other == MULE_INTERNAL {
        return Err(PgError::new(
            SqlState::UNDEFINED_FUNCTION,
            format!(
                "default conversion function for encoding \"{}\" to \"{}\" does not exist",
                name_of(from),
                name_of(to)
            ),
        ));
    }
    if bytes.is_ascii() {
        return Ok(bytes.to_vec());
    }
    if encoding_mb::is_multibyte(other) {
        return transcode_multibyte(bytes, from, to, other);
    }
    let table = single_byte(other).ok_or_else(|| multibyte_unsupported(other))?;
    if from == UTF8 {
        let s = std::str::from_utf8(bytes).map_err(|_| invalid_sequence(UTF8, bytes))?;
        s.chars()
            .map(|c| {
                if c.is_ascii() {
                    return Ok(c as u8);
                }
                table
                    .iter()
                    .position(|&u| u != 0 && u32::from(u) == u32::from(c))
                    .and_then(|i| u8::try_from(i + 0x80).ok())
                    .ok_or_else(|| untranslatable(c.encode_utf8(&mut [0; 4]).as_bytes(), from, to))
            })
            .collect()
    } else {
        let mut out = String::with_capacity(bytes.len());
        for &b in bytes {
            let c = match b.checked_sub(0x80).and_then(|i| table.get(usize::from(i))) {
                None => char::from(b),
                Some(&u) => char::from_u32(u32::from(u))
                    .filter(|_| u != 0)
                    .ok_or_else(|| untranslatable(&[b], from, to))?,
            };
            out.push(c);
        }
        Ok(out.into_bytes())
    }
}

/// Converts bytes verified as `from` (UTF-8 or the multibyte encoding `other`) to `to` through the table of
/// `other`. A character the table does not have is 22P05 (PG `pg_do_encoding_conversion`).
fn transcode_multibyte(bytes: &[u8], from: i32, to: i32, other: i32) -> Result<Vec<u8>> {
    if !encoding_mb::has_table(other) {
        return Err(multibyte_unsupported(other));
    }
    let mut out = Vec::with_capacity(bytes.len());
    if from == UTF8 {
        let s = std::str::from_utf8(bytes).map_err(|_| invalid_sequence(UTF8, bytes))?;
        for c in s.chars() {
            if c.is_ascii() {
                out.push(c as u8);
                continue;
            }
            let code = encoding_mb::from_unicode(other, u32::from(c));
            let code = code.ok_or_else(|| untranslatable(c.encode_utf8(&mut [0; 4]).as_bytes(), from, to))?;
            // A multibyte character starts with a byte of 0x80 or more, so no leading zero is dropped by mistake.
            out.extend(code.to_be_bytes().into_iter().skip_while(|&b| b == 0));
        }
        return Ok(out);
    }
    let mut at = 0;
    while at < bytes.len() {
        let len = if bytes[at] < 0x80 { 1 } else { encoding_mb::mblen(other, &bytes[at..]) };
        let ch = bytes.get(at..at + len).ok_or_else(|| invalid_sequence(other, &bytes[at..]))?;
        let mut buf = [0u8; 4];
        let c = if len == 1 && ch[0] < 0x80 {
            char::from(ch[0])
        } else {
            let key = ch.iter().fold(0u32, |n, &b| (n << 8) | u32::from(b));
            let code = encoding_mb::to_unicode(other, key).and_then(char::from_u32);
            code.ok_or_else(|| untranslatable(ch, from, to))?
        };
        out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
        at += len;
    }
    Ok(out)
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
}
