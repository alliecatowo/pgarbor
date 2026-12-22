//! Encoding conversion functions (`convert`, `convert_from`, `convert_to`,
//! `length(bytea, name)`), after the rules of `mbutils.c`.
//!
//! The database encoding is UTF8. UTF8, SQL_ASCII and the single-byte encodings are complete. For
//! the multibyte East Asian encodings only ASCII input is handled (it is identical in all of them);
//! anything else is 0A000.

use pgarbor_common::{PgError, Result, SqlState};

use super::encoding_data::{DIRECT, TO_UNICODE};
use crate::catalog_data::BuiltinProc;
use crate::context::FuncCtx;
use crate::datum::Datum;
use crate::func::{FuncImpl, ScalarFn};
use crate::system_funcs::{ENCODINGS, encoding_id};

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
    let announced = match rest.first() {
        Some(b) if encoding == UTF8 && b & 0xe0 == 0xc0 => 2,
        Some(b) if encoding == UTF8 && b & 0xf0 == 0xe0 => 3,
        Some(b) if encoding == UTF8 && b & 0xf8 == 0xf0 => 4,
        _ => 1,
    };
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
    if let Some(at) = nul {
        return Err(bad_from(at));
    }
    if encoding == SQL_ASCII || single_byte(encoding).is_some() || bytes.is_ascii() {
        return Ok(bytes.len());
    }
    Err(multibyte_unsupported(encoding))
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

fn text_datum(bytes: Vec<u8>) -> Result<Datum> {
    String::from_utf8(bytes)
        .map(Datum::Text)
        .map_err(|e| invalid_sequence(UTF8, e.as_bytes().get(e.utf8_error().valid_up_to()..).unwrap_or_default()))
}

fn convert(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let from = encoding_arg(args, 1, "source ")?;
    let to = encoding_arg(args, 2, "destination ")?;
    Ok(Datum::Bytea(converted(bytes_arg(args, 0)?, from, to)?))
}

fn convert_from(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let from = encoding_arg(args, 1, "source ")?;
    text_datum(converted(bytes_arg(args, 0)?, from, UTF8)?)
}

fn convert_to(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let to = encoding_arg(args, 1, "destination ")?;
    Ok(Datum::Bytea(converted(text_arg(args, 0)?.as_bytes(), UTF8, to)?))
}

fn length_in_encoding(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let encoding = encoding_arg(args, 1, "")?;
    let length = verify(bytes_arg(args, 0)?, encoding)?;
    i32::try_from(length)
        .map(Datum::Int4)
        .map_err(|_| PgError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "integer out of range"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(name: &str) -> i32 {
        encoding_id(name).unwrap()
    }

    #[test]
    fn direct_cyrillic_mapping_is_not_the_unicode_round_trip() {
        // Through Unicode, KOI8R 0xA4 would become WIN866 0xD6; PostgreSQL maps it to 0xF3.
        assert_eq!(converted(&[0xa4], id("koi8r"), id("win866")).unwrap(), vec![0xf3]);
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
