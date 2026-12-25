//! The encoding functions.

use std::borrow::Cow;

use pgarbor_common::{PgError, Result, Severity, SqlState};
use pgarbor_exec::native::NativeCall;
use pgarbor_types::array::Array;
use pgarbor_types::oids;
use pgarbor_types::system_funcs::encoding_id;
use pgarbor_types::text::encoding::{self, UTF8};
use pgarbor_types::{Datum, TypeEnv};

use crate::values::{arg, boolean, bytes, int4, pair, text};

fn raw_bytes<'a>(call: &'a NativeCall, i: usize) -> Result<Cow<'a, [u8]>> {
    let database = call.cx.se.env.database_text().encoding;
    match arg(call, i)? {
        Datum::Bytea(b) => Ok(Cow::Borrowed(b.as_slice())),
        Datum::Text(s) => Ok(encoding::server_bytes(database, s)),
        _ => Err(PgError::internal("regress: expected bytea or text argument")),
    }
}

fn as_text(database: i32, raw: &[u8]) -> Result<Datum> {
    if database == UTF8 {
        return Ok(Datum::Text(encoding::encode_raw_bytes(raw)));
    }
    encoding::server_text(database, raw).map(|s| Datum::Text(s.into_owned()))
}

pub(crate) fn test_bytea_to_text(call: &mut NativeCall) -> Result<Datum> {
    let database = call.cx.se.env.database_text().encoding;
    as_text(database, bytes(call, 0)?)
}

pub(crate) fn test_text_to_bytea(call: &mut NativeCall) -> Result<Datum> {
    Ok(Datum::Bytea(raw_bytes(call, 0)?.into_owned()))
}

pub(crate) fn test_text_to_wchars(call: &mut NativeCall) -> Result<Datum> {
    let encoding_name = text(call, 0)?;
    let Some(enc) = encoding_id(encoding_name) else {
        return Err(PgError::internal(format!("unknown encoding name: {encoding_name}")));
    };
    let data = raw_bytes(call, 1)?;
    let wchars = encoding::mb2wchar_with_len(enc, &data)?;
    let items: Vec<Datum> = wchars.into_iter().map(|w| Datum::Int4(w as i32)).collect();
    Ok(Datum::array(Array::from_vec(oids::INT4, items)))
}

pub(crate) fn test_wchars_to_text(call: &mut NativeCall) -> Result<Datum> {
    let encoding_name = text(call, 0)?;
    let Some(enc) = encoding_id(encoding_name) else {
        return Err(PgError::internal(format!("unknown encoding name: {encoding_name}")));
    };
    let Datum::Array(array) = arg(call, 1)? else {
        return Err(PgError::internal("regress: test_wchars_to_text expects an int[] argument"));
    };
    let mut wchars = Vec::with_capacity(array.items.len());
    for item in &array.items {
        match item {
            Datum::Null => return Err(PgError::internal("unexpected NULL in array")),
            Datum::Int4(v) => wchars.push(*v as u32),
            _ => return Err(PgError::internal("regress: test_wchars_to_text expects int4 elements")),
        }
    }
    let mb = encoding::wchar2mb_with_len(enc, &wchars)?;
    let database = call.cx.se.env.database_text().encoding;
    as_text(database, &mb)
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
    let data = raw_bytes(call, 2)?;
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
        "pg_mblen_cstr" => {
            let length = encoding::announced_length(database, rest);
            if let Some(i) = (1..length).find(|&i| rest.get(i).copied().unwrap_or(0) == 0) {
                return Err(encoding::invalid_character(database, &rest[..i]));
            }
            length
        }
        "pg_mblen_with_len" | "pg_mblen_range" => {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn as_text_round_trips_invalid_utf8_and_nul() {
        for raw in [&b"\xc3"[..], b"\x00", b"\xc3\x00", b"caf\xc3\xa9\x00dcba", b"\xfb\x82\x83"] {
            let Datum::Text(encoded) = as_text(UTF8, raw).unwrap() else { panic!("expected text") };
            assert_eq!(encoding::server_bytes(UTF8, &encoded).as_ref(), raw);
        }
    }
}
