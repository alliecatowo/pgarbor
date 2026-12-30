//! Encoding tables/functions and `information_schema` helper functions for `system_funcs`.
use super::{int4_at, int4_or_null, oid_at, text_at};
use crate::context::FuncCtx;
use crate::datum::Datum;
use crate::names;
use crate::oids;
use crate::text::encoding::name_of;
use pgarbor_common::{Oid, PgError, Result, SqlState};

// Encoding tables generated from PG 18.6 `common/encnames.c`, `common/wchar.c` and `include/mb/pg_wchar.h`.
/// `pg_enc2name_tbl` (id = enum index in pg_wchar.h): (canonical name, maxmblen).
pub(crate) const ENCODINGS: [(&str, i32); 42] = [
    ("SQL_ASCII", 1),
    ("EUC_JP", 3),
    ("EUC_CN", 3),
    ("EUC_KR", 3),
    ("EUC_TW", 4),
    ("EUC_JIS_2004", 3),
    ("UTF8", 4),
    ("MULE_INTERNAL", 4),
    ("LATIN1", 1),
    ("LATIN2", 1),
    ("LATIN3", 1),
    ("LATIN4", 1),
    ("LATIN5", 1),
    ("LATIN6", 1),
    ("LATIN7", 1),
    ("LATIN8", 1),
    ("LATIN9", 1),
    ("LATIN10", 1),
    ("WIN1256", 1),
    ("WIN1258", 1),
    ("WIN866", 1),
    ("WIN874", 1),
    ("KOI8R", 1),
    ("WIN1251", 1),
    ("WIN1252", 1),
    ("ISO_8859_5", 1),
    ("ISO_8859_6", 1),
    ("ISO_8859_7", 1),
    ("ISO_8859_8", 1),
    ("WIN1250", 1),
    ("WIN1253", 1),
    ("WIN1254", 1),
    ("WIN1255", 1),
    ("WIN1257", 1),
    ("KOI8U", 1),
    ("SJIS", 2),
    ("BIG5", 2),
    ("GBK", 2),
    ("UHC", 2),
    ("GB18030", 4),
    ("JOHAB", 3),
    ("SHIFT_JIS_2004", 2),
];

/// `pg_encname_tbl`: alias names (already lower-cased, alphanumerics only) to encoding ids.
const ENCODING_ALIASES: [(&str, i32); 81] = [
    ("abc", 19),
    ("alt", 20),
    ("big5", 36),
    ("euccn", 2),
    ("eucjis2004", 5),
    ("eucjp", 1),
    ("euckr", 3),
    ("euctw", 4),
    ("gb18030", 39),
    ("gbk", 37),
    ("iso88591", 8),
    ("iso885910", 13),
    ("iso885913", 14),
    ("iso885914", 15),
    ("iso885915", 16),
    ("iso885916", 17),
    ("iso88592", 9),
    ("iso88593", 10),
    ("iso88594", 11),
    ("iso88595", 25),
    ("iso88596", 26),
    ("iso88597", 27),
    ("iso88598", 28),
    ("iso88599", 12),
    ("johab", 40),
    ("koi8", 22),
    ("koi8r", 22),
    ("koi8u", 34),
    ("latin1", 8),
    ("latin10", 17),
    ("latin2", 9),
    ("latin3", 10),
    ("latin4", 11),
    ("latin5", 12),
    ("latin6", 13),
    ("latin7", 14),
    ("latin8", 15),
    ("latin9", 16),
    ("mskanji", 35),
    ("muleinternal", 7),
    ("shiftjis", 35),
    ("shiftjis2004", 41),
    ("sjis", 35),
    ("sqlascii", 0),
    ("tcvn", 19),
    ("tcvn5712", 19),
    ("uhc", 38),
    ("unicode", 6),
    ("utf8", 6),
    ("vscii", 19),
    ("win", 23),
    ("win1250", 29),
    ("win1251", 23),
    ("win1252", 24),
    ("win1253", 30),
    ("win1254", 31),
    ("win1255", 32),
    ("win1256", 18),
    ("win1257", 33),
    ("win1258", 19),
    ("win866", 20),
    ("win874", 21),
    ("win932", 35),
    ("win936", 37),
    ("win949", 38),
    ("win950", 36),
    ("windows1250", 29),
    ("windows1251", 23),
    ("windows1252", 24),
    ("windows1253", 30),
    ("windows1254", 31),
    ("windows1255", 32),
    ("windows1256", 18),
    ("windows1257", 33),
    ("windows1258", 19),
    ("windows866", 20),
    ("windows874", 21),
    ("windows932", 35),
    ("windows936", 37),
    ("windows949", 38),
    ("windows950", 36),
];

// ---------------------------------------------------------------------------------------------
// Encodings (PG `mbutils.c`, `encnames.c`, `wchar.c`)
// ---------------------------------------------------------------------------------------------

pub(super) fn client_encoding_sql(_args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Text(name_of(ctx.io.client_encoding).to_string()))
}

pub(super) fn database_encoding_sql(_args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Text(name_of(ctx.env.database_text().encoding).to_string()))
}

/// `PG_encoding_to_char(int4)`: the canonical name, or "" for an invalid id.
pub(super) fn encoding_to_char_sql(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let id = int4_at(args, 0)?;
    let name = usize::try_from(id).ok().and_then(|i| ENCODINGS.get(i)).map_or("", |e| e.0);
    Ok(Datum::Text(name.to_string()))
}

/// `pg_encoding_max_length_sql(int4)`: maxmblen for a valid id, NULL otherwise.
pub(super) fn encoding_max_length_sql(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let id = int4_at(args, 0)?;
    let len = usize::try_from(id).ok().and_then(|i| ENCODINGS.get(i)).map(|e| e.1);
    Ok(int4_or_null(len))
}

/// `PG_char_to_encoding(name)`: id for a known (normalized) encoding name, -1 otherwise.
/// Normalization follows PG `clean_encoding_name`: ASCII alphanumerics only, lower-cased.
pub(super) fn char_to_encoding_sql(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let name = text_at(args, 0)?;
    Ok(Datum::Int4(encoding_id(name).unwrap_or(-1)))
}

/// Encoding id for a name or alias, normalized as PG `clean_encoding_name` does (ASCII
/// alphanumerics only, lower-cased).
pub fn encoding_id(name: &str) -> Option<i32> {
    if name.is_empty() || name.len() >= 64 {
        return None;
    }
    let key: String = name.chars().filter(|c| c.is_ascii_alphanumeric()).map(|c| c.to_ascii_lowercase()).collect();
    ENCODING_ALIASES.iter().find(|(alias, _)| *alias == key).map(|(_, id)| *id)
}

// ---------------------------------------------------------------------------------------------
// information_schema helpers (`information_schema.sql`). Pure functions of (typid, typmod).
// Callers pass the true (domain-resolved) type already.
// ---------------------------------------------------------------------------------------------

/// `_pg_char_max_length(typid, typmod)`.
fn char_max_length_of(typid: Oid, typmod: i32) -> Option<i32> {
    if typmod == -1 {
        return None;
    }
    match typid {
        oids::BPCHAR | oids::VARCHAR => Some(typmod - 4),
        1560 | 1562 => Some(typmod), // bit, varbit
        _ => None,
    }
}

pub(super) fn char_max_length_sql(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let (typid, typmod) = (oid_at(args, 0)?, int4_at(args, 1)?);
    Ok(int4_or_null(char_max_length_of(typid, typmod)))
}

pub(super) fn char_octet_length_sql(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let (typid, typmod) = (oid_at(args, 0)?, int4_at(args, 1)?);
    if !matches!(typid, 25 | oids::BPCHAR | oids::VARCHAR) {
        return Ok(Datum::Null);
    }
    if typmod == -1 {
        return Ok(Datum::Int4(1 << 30));
    }
    match char_max_length_of(typid, typmod) {
        None => Ok(Datum::Null),
        Some(max_chars) => match max_chars.checked_mul(database_max_length(ctx)) {
            Some(v) => Ok(Datum::Int4(v)),
            None => Err(PgError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "integer out of range")),
        },
    }
}

/// `pg_encoding_max_length(database encoding)`.
fn database_max_length(ctx: &FuncCtx) -> i32 {
    let encoding = usize::try_from(ctx.env.database_text().encoding).ok();
    encoding.and_then(|e| ENCODINGS.get(e)).map_or(1, |e| e.1)
}

pub(super) fn numeric_precision_sql(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let (typid, typmod) = (oid_at(args, 0)?, int4_at(args, 1)?);
    let v = match typid {
        21 => Some(16),
        23 => Some(32),
        20 => Some(64),
        1700 => {
            if typmod == -1 {
                None
            } else {
                Some(((typmod - 4) >> 16) & 0xFFFF)
            }
        }
        700 => Some(24),
        701 => Some(53),
        _ => None,
    };
    Ok(int4_or_null(v))
}

pub(super) fn numeric_precision_radix_sql(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let typid = oid_at(args, 0)?;
    let v = match typid {
        21 | 23 | 20 | 700 | 701 => Some(2),
        1700 => Some(10),
        _ => None,
    };
    Ok(int4_or_null(v))
}

pub(super) fn numeric_scale_sql(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let (typid, typmod) = (oid_at(args, 0)?, int4_at(args, 1)?);
    let v = match typid {
        21 | 23 | 20 => Some(0),
        1700 => {
            if typmod == -1 {
                None
            } else {
                Some((typmod - 4) & 0xFFFF)
            }
        }
        _ => None,
    };
    Ok(int4_or_null(v))
}

pub(super) fn datetime_precision_sql(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let (typid, typmod) = (oid_at(args, 0)?, int4_at(args, 1)?);
    let v = match typid {
        1082 => Some(0), // date
        1083 | 1114 | 1184 | 1266 => {
            // time, timestamp, timestamptz, timetz
            Some(if typmod < 0 { 6 } else { typmod })
        }
        1186 => {
            // interval
            if typmod < 0 || (typmod & 0xFFFF) == 0xFFFF {
                Some(6)
            } else {
                Some(typmod & 0xFFFF)
            }
        }
        _ => None,
    };
    Ok(int4_or_null(v))
}

/// `_pg_interval_type(typid, mod)`: the upper-cased field part of `format_type`, e.g. `YEAR`
/// for `interval year`. Matches `interval[()0-9]* (.*)` on the format_type text; NULL otherwise.
pub(super) fn interval_type_sql(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let (typid, typmod) = (oid_at(args, 0)?, int4_at(args, 1)?);
    if typid != 1186 {
        return Ok(Datum::Null);
    }
    let text = names::format_type(ctx.env, typid, typmod)?;
    let Some(rest) = text.strip_prefix("interval") else {
        return Ok(Datum::Null);
    };
    let rest = rest.trim_start_matches(|c: char| c == '(' || c == ')' || c.is_ascii_digit());
    match rest.strip_prefix(' ') {
        Some(fields) => Ok(Datum::Text(fields.to_uppercase())),
        None => Ok(Datum::Null),
    }
}
