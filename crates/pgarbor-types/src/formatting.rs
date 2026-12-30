//! `to_char`, `to_date`, `to_timestamp(text, text)`, `to_number` (TYPE-13, TYPE-14).
//! Lease TYP-31 (sonnet).
//!
//! PG18 reference: `src/backend/utils/adt/formatting.c` (template parser `parse_format`, keyword
//! tables `DCH_keywords` / `NUM_keywords`, `DCH_to_char`, `DCH_from_char`, `NUM_processor`).
//! Owned procs (ImplModule::Formatting): `timestamp_to_char timestamptz_to_char interval_to_char
//! numeric_to_char int4_to_char int8_to_char float4_to_char float8_to_char to_date to_timestamp
//! numeric_to_number`.
//!
//! Datetime patterns: `HH HH12 HH24 MI SS MS US FF1..FF6 SSSS AM/PM/am/pm/A.M. Y,YYY YYYY YYY YY Y IYYY
//! IYY IY I BC/AD MONTH Month month MON Mon mon MM DAY Day day DY Dy dy DDD IDDD DD D ID W WW IW CC J Q
//! RM rm TZ tz TZH TZM OF`; modifiers `FM` (fill mode: no padding), `TH`/`th` (ordinal suffix), `FX`,
//! `TM` (translation: C locale = English), quoted text `"..."`, backslash escapes. Upper/lower/capitalized
//! keyword variants change the output case and padding (Month is blank-padded to 9 chars unless FM).
//! Number patterns: `9 0 . , D G S PR MI PL SG EEEE V RN TH`, `FM`; overflow of the pattern prints `#`s.
//! Examples (PG docs/oracle): `to_char(timestamp '2002-04-20 17:31:12.66', 'HH12:MI:SS')` = `05:31:12`;
//! `to_char(125.8::real, '999D99')` = ` 125.80`; `to_char(-0.1, 'FM9.99')` = `-.1`;
//! `to_char(485, 'RN')` = `        CDLXXXV`; `to_date('05 Dec 2000', 'DD Mon YYYY')` = `2000-12-05`;
//! `to_number('12,454.8-', '99G999D9S')` = `-12454.8`. Errors follow PG wording, e.g. 22007
//! `invalid value "xx" for "MON"`, 22008 `date/time field value out of range: "..."`.
use crate::catalog_data::BuiltinProc;
use crate::datum::{Datum, type_mismatch};
use crate::func::{FuncImpl, ScalarFn};
use pgarbor_common::{PgError, Result, SqlState};

#[path = "formatting_dch_from.rs"]
mod dch_from;
#[path = "formatting_dch_parse.rs"]
mod dch_parse;
#[path = "formatting_dch_to.rs"]
mod dch_to;
#[path = "formatting_dch_ts.rs"]
mod dch_ts;
#[path = "formatting_keywords.rs"]
mod keywords;
#[path = "formatting_num_desc.rs"]
mod num_desc;
#[path = "formatting_num_funcs.rs"]
mod num_funcs;
#[path = "formatting_num_proc.rs"]
mod num_proc;
#[cfg(test)]
#[path = "formatting_tests.rs"]
mod tests;

pub(crate) use dch_ts::parse_templated;

/// Function registry hook (see `crate::func`).
pub(crate) fn lookup(proc: &BuiltinProc) -> Option<FuncImpl> {
    let f: ScalarFn = match proc.prosrc {
        "timestamp_to_char" => dch_to::timestamp_to_char,
        "timestamptz_to_char" => dch_to::timestamptz_to_char,
        "interval_to_char" => dch_to::interval_to_char,
        "numeric_to_char" => num_funcs::numeric_to_char,
        "int4_to_char" => num_funcs::int4_to_char,
        "int8_to_char" => num_funcs::int8_to_char,
        "float4_to_char" => num_funcs::float4_to_char,
        "float8_to_char" => num_funcs::float8_to_char,
        "numeric_to_number" => num_funcs::numeric_to_number,
        "to_date" => dch_ts::to_date,
        "to_timestamp" => dch_ts::to_timestamp,
        _ => return None,
    };
    Some(FuncImpl::Scalar(f))
}

/// 0A000 for a Formatting-module proc without implementation.
pub(crate) fn unsupported(proc: &BuiltinProc) -> PgError {
    PgError::unimplemented("TYP-31", format!("function {}", proc.name))
}

// ---------------------------------------------------------------------------------------------
// Constants and small helpers
// ---------------------------------------------------------------------------------------------

/// Locale symbols for the pinned `C.UTF-8` locale (`NUM_prepare_locale` defaults).
const L_NEGATIVE_SIGN: &str = "-";
const L_POSITIVE_SIGN: &str = "+";
const L_DECIMAL: &str = ".";
const L_THOUSANDS_SEP: &str = ",";
const L_CURRENCY_SYMBOL: &str = " ";

const MONTHS_FULL: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];
const MONTHS_ABBR: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];
const DAYS_FULL: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];
const DAYS_SHORT: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const ADBC_STRINGS: [&str; 4] = ["ad", "bc", "AD", "BC"];
const ADBC_STRINGS_LONG: [&str; 4] = ["a.d.", "b.c.", "A.D.", "B.C."];
const AMPM_STRINGS: [&str; 4] = ["am", "pm", "AM", "PM"];
const AMPM_STRINGS_LONG: [&str; 4] = ["a.m.", "p.m.", "A.M.", "P.M."];
const RM_MONTHS_UPPER: [&str; 12] = [
    "XII", "XI", "X", "IX", "VIII", "VII", "VI", "V", "IV", "III", "II", "I",
];
const RM_MONTHS_LOWER: [&str; 12] = [
    "xii", "xi", "x", "ix", "viii", "vii", "vi", "v", "iv", "iii", "ii", "i",
];
const RM1: [&str; 9] = ["I", "II", "III", "IV", "V", "VI", "VII", "VIII", "IX"];
const RM10: [&str; 9] = ["X", "XX", "XXX", "XL", "L", "LX", "LXX", "LXXX", "XC"];
const RM100: [&str; 9] = ["C", "CC", "CCC", "CD", "D", "DC", "DCC", "DCCC", "CM"];
const MAX_ROMAN_LEN: usize = 15;
const TOKMAXLEN: usize = 10;

// Keyword suffix bits (`DCH_S_*`).
const S_FM: u8 = 0x01;
const S_TH_UP: u8 = 0x02;
const S_TH_LO: u8 = 0x04;
const S_SP: u8 = 0x08;
const S_TM: u8 = 0x10;

fn s_th(sfx: u8) -> bool {
    sfx & (S_TH_UP | S_TH_LO) != 0
}

/// C `isspace` in the C locale.
fn c_isspace(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r')
}

/// `is_separator_char`: ASCII printable, but not letter or digit.
fn is_separator_char(c: u8) -> bool {
    c > 0x20 && c < 0x7F && !c.is_ascii_alphanumeric()
}

/// Byte length of the UTF-8 character starting at `b[i]` (clipped to the buffer). 0 past the end.
fn mblen(b: &[u8], i: usize) -> usize {
    if i >= b.len() {
        return 0;
    }
    let c = b[i];
    let l = if c < 0x80 {
        1
    } else if c >= 0xF0 {
        4
    } else if c >= 0xE0 {
        3
    } else if c >= 0xC0 {
        2
    } else {
        1
    };
    l.min(b.len() - i)
}

fn bytes_at(b: &[u8], i: usize) -> u8 {
    b.get(i).copied().unwrap_or(0)
}

fn lossy(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn syntax_err(msg: impl Into<String>) -> PgError {
    PgError::new(SqlState::SYNTAX_ERROR, msg)
}

fn fmt_err(msg: impl Into<String>) -> PgError {
    PgError::new(SqlState::INVALID_DATETIME_FORMAT, msg)
}

/// `get_th`: ST/ND/RD/TH for the decimal string `num`.
fn get_th(num: &str, upper: bool) -> Result<&'static str> {
    let b = num.as_bytes();
    let len = b.len();
    let mut last = b.last().copied().unwrap_or(0);
    if !last.is_ascii_digit() {
        return Err(PgError::new(
            SqlState::INVALID_TEXT_REPRESENTATION,
            format!("\"{num}\" is not a number"),
        ));
    }
    if len > 1 && b[len - 2] == b'1' {
        last = 0;
    }
    Ok(match (last, upper) {
        (b'1', true) => "ST",
        (b'1', false) => "st",
        (b'2', true) => "ND",
        (b'2', false) => "nd",
        (b'3', true) => "RD",
        (b'3', false) => "rd",
        (_, true) => "TH",
        (_, false) => "th",
    })
}

/// Apply the TH/th suffix (if any) to an already formatted number.
fn apply_th(sfx: u8, mut s: String) -> Result<String> {
    if s_th(sfx) {
        let t = get_th(&s, sfx & S_TH_UP != 0)?;
        s.push_str(t);
    }
    Ok(s)
}

/// Zero-padded decimal like C `%0*d` (width 0 = no padding; the sign counts toward the width).
fn zpad(v: i64, w: usize) -> String {
    format!("{v:0w$}")
}

fn asc_initcap_like(s: &str, mode: u8) -> String {
    match mode {
        0 => s.to_ascii_uppercase(),
        1 => s.to_string(),
        _ => s.to_ascii_lowercase(),
    }
}

// ---------------------------------------------------------------------------------------------
// Argument helpers
// ---------------------------------------------------------------------------------------------

fn arg(args: &[Datum], i: usize) -> Result<&Datum> {
    args.get(i)
        .ok_or_else(|| PgError::internal(format!("formatting function: missing argument {i}")))
}

fn arg_text(args: &[Datum], i: usize) -> Result<&str> {
    match arg(args, i)? {
        Datum::Text(s) => Ok(s.as_str()),
        other => Err(type_mismatch("text", other)),
    }
}
