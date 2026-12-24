//! The encoding functions.

use pgarbor_common::{PgError, Result, Severity, SqlState};
use pgarbor_exec::native::NativeCall;
use pgarbor_types::system_funcs::encoding_id;
use pgarbor_types::text::encoding::{self, UTF8};
use pgarbor_types::{Datum, TypeEnv};

use crate::values::{boolean, bytes, int4, pair, text};

fn as_text(bytes: &[u8]) -> Result<Datum> {
    // PostgreSQL lets any bytes pass here; a PGArbor string holds valid text only.
    let encoding = UTF8;
    std::str::from_utf8(bytes)
        .map(|s| Datum::Text(s.to_string()))
        .map_err(|e| encoding::invalid_character(encoding, &bytes[e.valid_up_to()..]))
}

pub(crate) fn test_bytea_to_text(call: &mut NativeCall) -> Result<Datum> {
    as_text(bytes(call, 0)?)
}

pub(crate) fn test_text_to_bytea(call: &mut NativeCall) -> Result<Datum> {
    Ok(Datum::Bytea(bytes(call, 0)?.to_vec()))
}

pub(crate) fn test_valid_server_encoding(call: &mut NativeCall) -> Result<Datum> {
    Ok(Datum::Bool(encoding_id(text(call, 0)?).is_some_and(encoding::is_server_encoding)))
}

pub(crate) fn test_enc_conversion(call: &mut NativeCall) -> Result<Datum> {
    let id = |i: usize, role: &str| {
        let name = text(call, i)?;
        encoding_id(name).ok_or_else(|| {
            PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("invalid {role} encoding name \"{name}\""))
        })
    };
    let (from, to) = (id(1, "source")?, id(2, "destination")?);
    let no_error = boolean(call, 3)?;
    let (read, out, stopped) = encoding::convert_prefix(bytes(call, 0)?, from, to)?;
    if let Some(e) = stopped.filter(|_| !no_error) {
        return Err(e);
    }
    let read = i32::try_from(read).map_err(|_| PgError::internal("string too long"))?;
    Ok(pair(Datum::Int4(read), Datum::Bytea(out)))
}

/// Every multibyte encoding has a two-byte string that no conversion takes for valid; check ours do.
pub(crate) fn test_enc_setup(call: &mut NativeCall) -> Result<Datum> {
    for id in 0.. {
        let name = encoding::name_of(id);
        if name.is_empty() {
            break;
        }
        let lead = if id == UTF8 { 0xc0 } else { 0x8d };
        let invalid = [lead, b' '];
        let multibyte = encoding::announced_length(id, &[0xc3, 0x80]) > 1;
        if multibyte && encoding::valid_prefix(id, &invalid) != 0 {
            let message = format!("official invalid string for encoding \"{name}\" has a valid prefix");
            call.cx.notice(PgError::new(SqlState::WARNING, message).with_severity(Severity::Warning));
        }
    }
    // A `void` result is an empty string.
    Ok(Datum::Text(String::new()))
}

/// PG `test_mblen_func`: the length of the character at `offset`, by one of the `pg_mblen` functions.
pub(crate) fn test_mblen_func(call: &mut NativeCall) -> Result<Datum> {
    let function = text(call, 0)?;
    let data = bytes(call, 2)?;
    let offset = usize::try_from(int4(call, 3)?).ok().filter(|o| *o <= data.len());
    let Some(offset) = offset else {
        return Err(PgError::internal("offset is outside the string"));
    };
    let rest = &data[offset..];
    let database = call.cx.se.env.database_text().encoding;
    let length = match function {
        "pg_encoding_mblen" => {
            encoding::announced_length(encoding_id(text(call, 1)?).unwrap_or(database), rest)
        }
        "pg_mblen_unbounded" => encoding::announced_length(database, rest),
        "pg_mblen_cstr" | "pg_mblen_with_len" | "pg_mblen_range" => {
            let length = encoding::announced_length(database, rest);
            if length > rest.len() {
                return Err(encoding::invalid_character(database, rest));
            }
            length
        }
        _ => return Err(PgError::internal("unknown function")),
    };
    i32::try_from(length).map(Datum::Int4).map_err(|_| PgError::internal("character too long"))
}
