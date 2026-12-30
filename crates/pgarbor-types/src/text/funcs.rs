//! String functions and character-type operators (TYPE-13). Lease TYP-14.
//!
//! PG18 reference: `utils/adt/varlena.c`, `varchar.c`, `name.c`, `char.c`, `oracle_compat.c`,
//! `formatting.c` (lower/upper/initcap), `ascii.c`.
//! Owned procs (ImplModule::Text; `grep 'module: ImplModule::Text' src/catalog_data/procs.rs`), by prosrc:
//! - comparison (in the text order of `ctx.env`): `texteq textne text_lt text_le
//!   text_gt text_ge bttextcmp text_larger text_smaller text_pattern_* bttext_pattern_cmp`,
//!   name: `nameeq namene namelt namele namegt namege btnamecmp` and cross-type `nameeqtext namelttext ...
//!   texteqname textltname ... btnametextcmp bttextnamecmp`; bpchar: `bpchareq bpcharne bpcharlt ...
//!   bpcharcmp bpchar_larger bpchar_smaller bpchar_pattern_* btbpchar_pattern_cmp` (all compare with
//!   trailing spaces REMOVED: `'ab  '::char(4) = 'ab'` is true); "char": `chareq charne charlt ... btcharcmp`
//!   (unsigned byte order); hashes `hashtext hashname hashbpchar hashchar (+extended)` (bpchar hashes the
//!   trimmed value).
//! - `textcat` (`||`), `textlen` (char_length: characters), `bpcharlen` (characters, trailing spaces
//!   excluded: `length('ab  '::char(4))` = 2), `textoctetlen`/`bpcharoctetlen` (bytes; bpchar INCLUDES padding),
//!   `bit_length` (SQL-language, oid 1811: octet_length*8), `text_substr` / `text_substr_no_len`
//!   (`substr(s, start [, count])`, 1-based, start may be <= 0: `substr('abc', 0, 2)` = `a`; negative count →
//!   22011 `negative substring length not allowed`), `textoverlay(_no_len)`, `textpos` (position, 1-based,
//!   0 if absent, empty needle → 1), `text_starts_with`, `lower`, `upper`, `initcap` (word = run of
//!   alphanumerics), `casefold`, `ltrim/rtrim/btrim` (2-arg: trim chars set) and `ltrim1/rtrim1/btrim1`
//!   (spaces), `lpad`/`rpad` (truncate to length when longer; empty fill → no padding; SQL-language
//!   2-arg versions oids 879/880 pad with spaces), `repeat` (count <= 0 → ''), `replace_text`,
//!   `split_part` (field 0 → 22023 `field position must not be zero`; negative counts from the end),
//!   `translate`, `text_reverse`, `text_left`, `text_right` (negative n = all but |n|), `ascii`
//!   (code point of first char, 0 for ''), `chr` (0 → 54000 `null character not permitted`; invalid
//!   code point → 54000 `requested character too large for encoding: N`), `unistr`, `to_ascii_*`
//!   (unsupported → keep in `lookup` returning None), `unicode_normalize_func`, `unicode_is_normalized`,
//!   `unicode_assigned`;
//! - casts/conversions: `text_name`, `name_text`, `bpchar_name`, `name_bpchar`, `text_char`, `char_text`,
//!   `char_bpchar`, `chartoi4`, `i4tochar` (outside -128..=127 → 22003 `"char" out of range`),
//!   `nameconcatoid`;
//! - SQL-language: `textanycat` (oid 2003, `text || anynonarray`) and `anytextcat` (oid 2004): convert the
//!   non-text arg with `crate::io::output` of `ctx.arg_types[i]` and concatenate.
//!
//! Oracle: `'ab'::char(4) || 'x'` = `abx` (bpchar → text cast strips padding);
//! `length('ab  '::char(4))` = 2; `'abcd'::varchar(3)` = `abc` (explicit cast truncates).
//!
//! Implementation notes (PG 18.6 behavior, verified against the reference source):
//! - Comparisons follow `varstr_cmp` under the C collation: `memcmp` on the bytes, and when the common
//!   prefix is equal the shorter string sorts first (-1/0/1). `bttextcmp` returns the first differing
//!   byte difference like glibc `memcmp`.
//! - `lower`/`upper`/`initcap` use the builtin provider's SIMPLE (one-to-one) case mapping, because the
//!   pinned C.UTF-8 locale is not `PG_UNICODE_FAST`. Multi-character full mappings (`ß` → `SS`) do not
//!   apply, so `upper('straße')` = `STRAßE`.
//! - Known gaps in this module: `casefold` (needs simple case-folding tables), `normalize` /
//!   `is_normalized` / `unicode_assigned` (need Unicode normalization and assignment tables) and
//!   `to_ascii` (locale transliteration tables) return 0A000 through `unsupported`.
use super::collate::hash_input;
use crate::catalog_data::BuiltinProc;
use crate::compare::{pg_hash_bytes, pg_hash_bytes_extended, pg_hash_uint32, pg_hash_uint32_extended};
use crate::context::FuncCtx;
use crate::datum::{type_mismatch, Datum, TypeId};
use crate::func::{FuncImpl, ScalarFn};
use crate::io;
use crate::oids;
use crate::text::collate::{nondeterministic, refuse_nondeterministic, TextOrder};
use crate::text::encoding::{
    announced_length, decode_raw_bytes, encode_raw_bytes, has_raw_bytes, invalid_character,
    mbcharcliplen_chars, mbstrlen_with_len, server_bytes, server_length, server_text,
    unicode_to_server, UTF8,
};
use crate::text::io::{bpchar_trimmed, truncate_name};
use super::size_limit::MAX_ALLOC_SIZE;
use pgarbor_common::{PgError, Result, SqlState};

/// `ERRCODE_SUBSTRING_ERROR` (class 22, `negative substring length not allowed`).
const SUBSTRING_ERROR: SqlState = SqlState(*b"22011");

/// Function registry hook (see `crate::func`).
pub(crate) fn lookup(proc: &BuiltinProc) -> Option<FuncImpl> {
    let f: ScalarFn = if proc.prosrc.is_empty() {
        // SQL-language builtins are matched by OID.
        match proc.oid {
            879 => lpad2,
            880 => rpad2,
            1811 => bit_length,
            2003 => textanycat,
            2004 => anytextcat,
            _ => return None,
        }
    } else {
        match proc.prosrc {
            // comparison
            "texteq" => texteq,
            "textne" => textne,
            "text_lt" => text_lt,
            "text_le" => text_le,
            "text_gt" => text_gt,
            "text_ge" => text_ge,
            "bttextcmp" => bttextcmp,
            "text_larger" => text_larger,
            "text_smaller" => text_smaller,
            "text_pattern_lt" => text_pattern_lt,
            "text_pattern_le" => text_pattern_le,
            "text_pattern_gt" => text_pattern_gt,
            "text_pattern_ge" => text_pattern_ge,
            "bttext_pattern_cmp" => bttext_pattern_cmp,
            "nameeq" => nameeq,
            "namene" => namene,
            "namelt" => namelt,
            "namele" => namele,
            "namegt" => namegt,
            "namege" => namege,
            "btnamecmp" => btnamecmp,
            "nameeqtext" => nameeqtext,
            "namelttext" => namelttext,
            "nameletext" => nameletext,
            "namegetext" => namegetext,
            "namegttext" => namegttext,
            "namenetext" => namenetext,
            "btnametextcmp" => btnametextcmp,
            "texteqname" => texteqname,
            "textltname" => textltname,
            "textlename" => textlename,
            "textgename" => textgename,
            "textgtname" => textgtname,
            "textnename" => textnename,
            "bttextnamecmp" => bttextnamecmp,
            "bpchareq" => bpchareq,
            "bpcharne" => bpcharne,
            "bpcharlt" => bpcharlt,
            "bpcharle" => bpcharle,
            "bpchargt" => bpchargt,
            "bpcharge" => bpcharge,
            "bpcharcmp" => bpcharcmp,
            "bpchar_larger" => bpchar_larger,
            "bpchar_smaller" => bpchar_smaller,
            "bpchar_pattern_lt" => bpchar_pattern_lt,
            "bpchar_pattern_le" => bpchar_pattern_le,
            "bpchar_pattern_ge" => bpchar_pattern_ge,
            "bpchar_pattern_gt" => bpchar_pattern_gt,
            "btbpchar_pattern_cmp" => btbpchar_pattern_cmp,
            "chareq" => chareq,
            "charne" => charne,
            "charlt" => charlt,
            "charle" => charle,
            "chargt" => chargt,
            "charge" => charge,
            "btcharcmp" => btcharcmp,
            // hashing
            "hashtext" | "hashname" => hashtext,
            "hashtextextended" | "hashnameextended" => hashtextextended,
            "hashbpchar" => hashbpchar,
            "hashbpcharextended" => hashbpcharextended,
            "hashchar" => hashchar,
            "hashcharextended" => hashcharextended,
            // conversions and casts
            "text_name" => text_name,
            "name_text" => name_text,
            "bpchar_name" => bpchar_name,
            "name_bpchar" => name_bpchar,
            "text_char" => text_char,
            "char_text" => char_text,
            "char_bpchar" => char_bpchar,
            "chartoi4" => chartoi4,
            "i4tochar" => i4tochar,
            "nameconcatoid" => nameconcatoid,
            // string functions
            "textcat" => textcat,
            "textlen" => textlen,
            "bpcharlen" => bpcharlen,
            "textoctetlen" => textoctetlen,
            "bpcharoctetlen" => bpcharoctetlen,
            "text_substr" => text_substr,
            "text_substr_no_len" => text_substr_no_len,
            "textoverlay" => textoverlay,
            "textoverlay_no_len" => textoverlay_no_len,
            "textpos" => textpos,
            "text_starts_with" => text_starts_with,
            "lower" => lower,
            "upper" => upper,
            "initcap" => initcap,
            "ltrim" => ltrim,
            "rtrim" => rtrim,
            "btrim" => btrim,
            "ltrim1" => ltrim1,
            "rtrim1" => rtrim1,
            "btrim1" => btrim1,
            "lpad" => lpad,
            "rpad" => rpad,
            "repeat" => repeat,
            "replace_text" => replace_text,
            "split_part" => split_part,
            "translate" => translate,
            "text_reverse" => text_reverse,
            "text_left" => text_left,
            "text_right" => text_right,
            "ascii" => ascii,
            "chr" => chr,
            "unistr" => unistr,
            "unicode_normalize_func" => super::unicode::normalize,
            "unicode_is_normalized" => super::unicode::is_normalized,
            "unicode_assigned" => super::unicode::assigned,
            "casefold" => super::unicode::casefold,
            _ => return None,
        }
    };
    Some(FuncImpl::Scalar(f))
}

/// 0A000 for a Text-module proc without implementation.
pub(crate) fn unsupported(proc: &BuiltinProc) -> PgError {
    PgError::unimplemented("TYP-14", format!("function {}", proc.name))
}

// ---------------------------------------------------------------------------------------------
// Argument and error helpers
// ---------------------------------------------------------------------------------------------

fn datum_arg(a: &[Datum], i: usize) -> Result<&Datum> {
    a.get(i).ok_or_else(|| PgError::internal(format!("missing function argument {i}")))
}

fn text_arg(a: &[Datum], i: usize) -> Result<&str> {
    match datum_arg(a, i)? {
        Datum::Text(s) => Ok(s.as_str()),
        other => Err(type_mismatch("Text", other)),
    }
}

fn int4_arg(a: &[Datum], i: usize) -> Result<i32> {
    match datum_arg(a, i)? {
        Datum::Int4(v) => Ok(*v),
        other => Err(type_mismatch("Int4", other)),
    }
}

fn int8_arg(a: &[Datum], i: usize) -> Result<i64> {
    match datum_arg(a, i)? {
        Datum::Int8(v) => Ok(*v),
        other => Err(type_mismatch("Int8", other)),
    }
}

fn char_arg(a: &[Datum], i: usize) -> Result<u8> {
    match datum_arg(a, i)? {
        Datum::Char(c) => Ok(*c),
        other => Err(type_mismatch("Char", other)),
    }
}

fn oid_arg(a: &[Datum], i: usize) -> Result<u32> {
    match datum_arg(a, i)? {
        Datum::Oid(v) => Ok(*v),
        other => Err(type_mismatch("Oid", other)),
    }
}

/// `integer out of range` (22003), used when a character or byte count exceeds int4.
fn int4_overflow() -> PgError {
    PgError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "integer out of range")
}

fn negative_substring() -> PgError {
    PgError::new(SUBSTRING_ERROR, "negative substring length not allowed")
}

fn requested_length_too_large() -> PgError {
    PgError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, "requested length too large")
}

fn invalid_utf8_byte(c: u8) -> PgError {
    PgError::new(
        SqlState::CHARACTER_NOT_IN_REPERTOIRE,
        format!("invalid byte sequence for encoding \"UTF8\": 0x{c:02x}"),
    )
}

fn invalid_surrogate_pair() -> PgError {
    PgError::new(SqlState::SYNTAX_ERROR, "invalid Unicode surrogate pair")
}

fn char_count_i32(s: &str) -> Result<i32> {
    i32::try_from(s.chars().count()).map_err(|_| int4_overflow())
}

fn byte_count_i32(ctx: &FuncCtx, s: &str) -> Result<i32> {
    i32::try_from(server_length(ctx.env.database_text().encoding, s)).map_err(|_| int4_overflow())
}

/// Slice starting after `skip` characters and holding at most `take` characters (the whole remainder
/// when `take` is `None`). Clips at the end of the string.
fn take_chars(s: &str, skip: usize, take: Option<usize>) -> &str {
    let start = s.char_indices().nth(skip).map(|(i, _)| i).unwrap_or(s.len());
    let rest = &s[start..];
    match take {
        None => rest,
        Some(n) => {
            let end = rest.char_indices().nth(n).map(|(i, _)| i).unwrap_or(rest.len());
            &rest[..end]
        }
    }
}

/// `varstr_cmp` under the C collation: `memcmp` on the common prefix, then the shorter string first.
pub(crate) fn str_cmp(x: &[u8], y: &[u8]) -> i32 {
    let common = crate::compare::pg_memcmp(x, y);
    if common != 0 {
        return common;
    }
    match x.len().cmp(&y.len()) {
        std::cmp::Ordering::Less => -1,
        std::cmp::Ordering::Equal => 0,
        std::cmp::Ordering::Greater => 1,
    }
}

/// How a comparison function reads its arguments.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Compare {
    /// Under the input collation.
    Text,
    /// `Text` without trailing spaces (`bcTruelen`).
    Bpchar,
    /// By bytes whatever the collation: the `*_pattern_ops` functions.
    Pattern,
    BpcharPattern,
}

/// Compare the first two text arguments.
fn cmp_args(a: &[Datum], ctx: &FuncCtx, how: Compare) -> Result<i32> {
    let (mut x, mut y) = (text_arg(a, 0)?, text_arg(a, 1)?);
    if matches!(how, Compare::Bpchar | Compare::BpcharPattern) {
        (x, y) = (bpchar_trimmed(x), bpchar_trimmed(y));
    }
    let encoding = ctx.env.database_text().encoding;
    match ctx.env.text_order() {
        TextOrder::Icu(_) | TextOrder::Indeterminate if matches!(how, Compare::Text | Compare::Bpchar) => {
            Ok(ctx.env.text_order().compare(x, y)? as i32)
        }
        TextOrder::Bytes(enc) => Ok(str_cmp(&server_bytes(enc, x), &server_bytes(enc, y))),
        _ if encoding == UTF8 && (has_raw_bytes(x) || has_raw_bytes(y)) => {
            Ok(str_cmp(&decode_raw_bytes(x), &decode_raw_bytes(y)))
        }
        _ => Ok(str_cmp(x.as_bytes(), y.as_bytes())),
    }
}

macro_rules! text_pred {
    ($name:ident, $bp:expr, $pred:expr) => {
        fn $name(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
            let c = cmp_args(a, ctx, $bp)?;
            let p: fn(i32) -> bool = $pred;
            Ok(Datum::Bool(p(c)))
        }
    };
}

macro_rules! text_cmp_int {
    ($name:ident, $bp:expr) => {
        fn $name(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
            Ok(Datum::Int4(cmp_args(a, ctx, $bp)?))
        }
    };
}

macro_rules! text_minmax {
    ($name:ident, $bp:expr, $pick_first:expr) => {
        fn $name(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
            let c = cmp_args(a, ctx, $bp)?;
            let pick: fn(i32) -> bool = $pick_first;
            Ok(if pick(c) { datum_arg(a, 0)?.clone() } else { datum_arg(a, 1)?.clone() })
        }
    };
}

macro_rules! char_pred {
    ($name:ident, $pred:expr) => {
        fn $name(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
            let c = char_arg(a, 0)? as i32 - char_arg(a, 1)? as i32;
            let p: fn(i32) -> bool = $pred;
            Ok(Datum::Bool(p(c)))
        }
    };
}

// ---------------------------------------------------------------------------------------------
// Comparison operators and btree support functions
// ---------------------------------------------------------------------------------------------

char_pred!(chareq, |c| c == 0);
char_pred!(charne, |c| c != 0);
char_pred!(charlt, |c| c < 0);
char_pred!(charle, |c| c <= 0);
char_pred!(chargt, |c| c > 0);
char_pred!(charge, |c| c >= 0);

fn btcharcmp(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Int4(char_arg(a, 0)? as i32 - char_arg(a, 1)? as i32))
}

text_pred!(texteq, Compare::Text, |c| c == 0);
text_pred!(textne, Compare::Text, |c| c != 0);
text_pred!(text_lt, Compare::Text, |c| c < 0);
text_pred!(text_le, Compare::Text, |c| c <= 0);
text_pred!(text_gt, Compare::Text, |c| c > 0);
text_pred!(text_ge, Compare::Text, |c| c >= 0);
text_cmp_int!(bttextcmp, Compare::Text);
text_minmax!(text_larger, Compare::Text, |c| c > 0);
text_minmax!(text_smaller, Compare::Text, |c| c < 0);
text_pred!(text_pattern_lt, Compare::Pattern, |c| c < 0);
text_pred!(text_pattern_le, Compare::Pattern, |c| c <= 0);
text_pred!(text_pattern_gt, Compare::Pattern, |c| c > 0);
text_pred!(text_pattern_ge, Compare::Pattern, |c| c >= 0);
text_cmp_int!(bttext_pattern_cmp, Compare::Pattern);

text_pred!(nameeq, Compare::Text, |c| c == 0);
text_pred!(namene, Compare::Text, |c| c != 0);
text_pred!(namelt, Compare::Text, |c| c < 0);
text_pred!(namele, Compare::Text, |c| c <= 0);
text_pred!(namegt, Compare::Text, |c| c > 0);
text_pred!(namege, Compare::Text, |c| c >= 0);
text_cmp_int!(btnamecmp, Compare::Text);
text_pred!(nameeqtext, Compare::Text, |c| c == 0);
text_pred!(namelttext, Compare::Text, |c| c < 0);
text_pred!(nameletext, Compare::Text, |c| c <= 0);
text_pred!(namegetext, Compare::Text, |c| c >= 0);
text_pred!(namegttext, Compare::Text, |c| c > 0);
text_pred!(namenetext, Compare::Text, |c| c != 0);
text_cmp_int!(btnametextcmp, Compare::Text);
text_pred!(texteqname, Compare::Text, |c| c == 0);
text_pred!(textltname, Compare::Text, |c| c < 0);
text_pred!(textlename, Compare::Text, |c| c <= 0);
text_pred!(textgename, Compare::Text, |c| c >= 0);
text_pred!(textgtname, Compare::Text, |c| c > 0);
text_pred!(textnename, Compare::Text, |c| c != 0);
text_cmp_int!(bttextnamecmp, Compare::Text);

text_pred!(bpchareq, Compare::Bpchar, |c| c == 0);
text_pred!(bpcharne, Compare::Bpchar, |c| c != 0);
text_pred!(bpcharlt, Compare::Bpchar, |c| c < 0);
text_pred!(bpcharle, Compare::Bpchar, |c| c <= 0);
text_pred!(bpchargt, Compare::Bpchar, |c| c > 0);
text_pred!(bpcharge, Compare::Bpchar, |c| c >= 0);
text_cmp_int!(bpcharcmp, Compare::Bpchar);
text_minmax!(bpchar_larger, Compare::Bpchar, |c| c > 0);
text_minmax!(bpchar_smaller, Compare::Bpchar, |c| c < 0);
text_pred!(bpchar_pattern_lt, Compare::BpcharPattern, |c| c < 0);
text_pred!(bpchar_pattern_le, Compare::BpcharPattern, |c| c <= 0);
text_pred!(bpchar_pattern_gt, Compare::BpcharPattern, |c| c > 0);
text_pred!(bpchar_pattern_ge, Compare::BpcharPattern, |c| c >= 0);
text_cmp_int!(btbpchar_pattern_cmp, Compare::BpcharPattern);

// ---------------------------------------------------------------------------------------------
// Hashing (PG hash_bytes / hash_uint32 ports live in crate::compare)
// ---------------------------------------------------------------------------------------------

fn hashtext(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Int4(pg_hash_bytes(&hash_input(ctx.env, text_arg(a, 0)?)?)? as i32))
}

fn hashtextextended(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let seed = int8_arg(a, 1)? as u64;
    Ok(Datum::Int8(pg_hash_bytes_extended(&hash_input(ctx.env, text_arg(a, 0)?)?, seed)? as i64))
}

fn hashbpchar(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Int4(pg_hash_bytes(&hash_input(ctx.env, bpchar_trimmed(text_arg(a, 0)?))?)? as i32))
}

fn hashbpcharextended(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let seed = int8_arg(a, 1)? as u64;
    Ok(Datum::Int8(pg_hash_bytes_extended(&hash_input(ctx.env, bpchar_trimmed(text_arg(a, 0)?))?, seed)? as i64))
}

/// `hashchar`: `hash_uint32((int32) PG_GETARG_CHAR(0))`, where `char` is signed in the C ABI.
fn hashchar(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let v = char_arg(a, 0)? as i8 as i32 as u32;
    Ok(Datum::Int4(pg_hash_uint32(v)? as i32))
}

fn hashcharextended(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let v = char_arg(a, 0)? as i8 as i32 as u32;
    let seed = int8_arg(a, 1)? as u64;
    Ok(Datum::Int8(pg_hash_uint32_extended(v, seed)? as i64))
}

#[path = "funcs_ops.rs"]
mod ops;
pub(crate) use ops::{check_value_size, simple_lower};
pub(super) use ops::{check_case_collation, simple_title, simple_upper};
#[cfg(test)]
use ops::char_to_string;
use ops::{
    bit_length, bpchar_name, bpcharlen, bpcharoctetlen, btrim, btrim1, char_bpchar, char_text,
    chartoi4, i4tochar, initcap, lower, lpad, lpad2, ltrim, ltrim1, name_bpchar, name_text,
    nameconcatoid, repeat, replace_text, rpad, rpad2, rtrim, rtrim1, text_char, text_name,
    text_starts_with, text_substr, text_substr_no_len, textcat, textlen, textoctetlen,
    textoverlay, textoverlay_no_len, textpos, upper,
};

#[path = "funcs_misc.rs"]
mod misc;
use misc::{anytextcat, ascii, chr, split_part, text_left, text_reverse, text_right, textanycat, translate, unistr};

#[cfg(test)]
#[path = "funcs_tests.rs"]
mod tests;
