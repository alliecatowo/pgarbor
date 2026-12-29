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

// ---------------------------------------------------------------------------------------------
// Conversions and casts
// ---------------------------------------------------------------------------------------------

fn text_name(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Text(truncate_name(text_arg(a, 0)?)?))
}

fn name_text(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Text(text_arg(a, 0)?.to_string()))
}

fn bpchar_name(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Text(truncate_name(bpchar_trimmed(text_arg(a, 0)?))?))
}

fn name_bpchar(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Text(text_arg(a, 0)?.to_string()))
}

/// `text_char` (PG `text_char`): a `\ooo` octal escape gives its byte, otherwise the first byte, or 0 for ''.
fn text_char(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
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
fn char_to_string(c: u8) -> String {
    match c {
        0 => String::new(),
        0x80..=0xff => format!("\\{c:03o}"),
        _ => (c as char).to_string(),
    }
}

fn char_text(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Text(char_to_string(char_arg(a, 0)?)))
}

fn char_bpchar(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    // The byte itself, not its escape: a high-bit byte is not valid UTF-8 on its own.
    let c = char_arg(a, 0)?;
    if c >= 0x80 {
        return Err(invalid_utf8_byte(c));
    }
    Ok(Datum::Text(char_to_string(c)))
}

/// `chartoi4`: `(int32) (int8) c`, so bytes >= 0x80 are negative.
fn chartoi4(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Int4(char_arg(a, 0)? as i8 as i32))
}

fn i4tochar(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let v = int4_arg(a, 0)?;
    if !(-128..=127).contains(&v) {
        return Err(PgError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "\"char\" out of range"));
    }
    Ok(Datum::Char(v as i8 as u8))
}

fn nameconcatoid(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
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

fn concat_text(encoding: i32, x: &str, y: &str) -> Result<String> {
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

fn textcat(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let x = text_arg(a, 0)?;
    let y = text_arg(a, 1)?;
    Ok(Datum::Text(concat_text(ctx.env.database_text().encoding, x, y)?))
}

fn textlen(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Int4(char_len_i32(ctx, text_arg(a, 0)?)?))
}

fn bpcharlen(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Int4(char_len_i32(ctx, bpchar_trimmed(text_arg(a, 0)?))?))
}

fn textoctetlen(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Int4(byte_count_i32(ctx, text_arg(a, 0)?)?))
}

fn bpcharoctetlen(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Int4(byte_count_i32(ctx, text_arg(a, 0)?)?))
}

/// SQL-language `bit_length(text)` (oid 1811): `octet_length(s) * 8`.
fn bit_length(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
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

fn text_substr(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let s = text_arg(a, 0)?;
    let start = int4_arg(a, 1)? as i64;
    let len = int4_arg(a, 2)? as i64;
    Ok(Datum::Text(substring_raw(ctx.env.database_text().encoding, s, start, Some(len))?))
}

fn text_substr_no_len(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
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

fn textoverlay(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let s = text_arg(a, 0)?;
    let placing = text_arg(a, 1)?;
    let sp = int4_arg(a, 2)?;
    let sl = int4_arg(a, 3)?;
    overlay_impl(ctx.env.database_text().encoding, s, placing, sp, sl)
}

fn textoverlay_no_len(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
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

fn textpos(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let (s, needle) = (text_arg(a, 0)?, text_arg(a, 1)?);
    if let Some(c) = nondeterministic(ctx.env)?.filter(|_| !needle.is_empty()) {
        let before = c.find(s, needle).map(|(start, _)| s[..start].chars().count());
        let position = before.map_or(Ok(0), |n| i32::try_from(n + 1).map_err(|_| int4_overflow()))?;
        return Ok(Datum::Int4(position));
    }
    Ok(Datum::Int4(text_position(s, needle)?))
}

fn text_starts_with(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    refuse_nondeterministic(ctx.env, "substring searches")?;
    Ok(Datum::Bool(text_arg(a, 0)?.starts_with(text_arg(a, 1)?)))
}

/// Simple (one-to-one) lowercase mapping, as PG's builtin provider uses for C.UTF-8.
pub(crate) fn simple_lower(c: char) -> char {
    c.to_lowercase().next().unwrap_or(c)
}

/// Simple uppercase mapping. A character whose full mapping is multi-character keeps itself
/// (`ß` stays `ß`), which is the simple mapping for it.
pub(super) fn simple_upper(c: char) -> char {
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
pub(super) fn simple_title(c: char) -> char {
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
pub(super) fn check_case_collation(collation: u32, function: &str) -> Result<()> {
    if collation != oids::INDETERMINATE_COLLATION {
        return Ok(());
    }
    let msg = format!("could not determine which collation to use for {function}() function");
    Err(PgError::new(SqlState::INDETERMINATE_COLLATION, msg).with_hint("Use the COLLATE clause to set the collation explicitly."))
}

fn lower(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    check_case_collation(ctx.collation, "lower")?;
    let s = text_arg(a, 0)?;
    if let TextOrder::Icu(c) = ctx.env.text_order() {
        return c.lower(s).map(Datum::Text);
    }
    Ok(Datum::Text(ctx.ctype().lower(s)))
}

fn upper(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    check_case_collation(ctx.collation, "upper")?;
    let s = text_arg(a, 0)?;
    if let TextOrder::Icu(c) = ctx.env.text_order() {
        return c.upper(s).map(Datum::Text);
    }
    Ok(Datum::Text(ctx.ctype().upper(s)))
}

fn initcap(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    check_case_collation(ctx.collation, "initcap")?;
    let s = text_arg(a, 0)?;
    if let TextOrder::Icu(c) = ctx.env.text_order() {
        return c.initcap(s).map(Datum::Text);
    }
    Ok(Datum::Text(ctx.ctype().initcap(s)))
}

fn ltrim(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let s = text_arg(a, 0)?;
    let set = text_arg(a, 1)?;
    Ok(Datum::Text(s.trim_start_matches(|c: char| set.contains(c)).to_string()))
}

fn rtrim(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let s = text_arg(a, 0)?;
    let set = text_arg(a, 1)?;
    Ok(Datum::Text(s.trim_end_matches(|c: char| set.contains(c)).to_string()))
}

fn btrim(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let s = text_arg(a, 0)?;
    let set = text_arg(a, 1)?;
    Ok(Datum::Text(s.trim_matches(|c: char| set.contains(c)).to_string()))
}

fn ltrim1(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Text(text_arg(a, 0)?.trim_start_matches(' ').to_string()))
}

fn rtrim1(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Text(text_arg(a, 0)?.trim_end_matches(' ').to_string()))
}

fn btrim1(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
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
    super::size_limit::padded_result_check(target)?;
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

fn lpad(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let s = text_arg(a, 0)?;
    let len = int4_arg(a, 1)?;
    let fill = text_arg(a, 2)?;
    Ok(Datum::Text(pad_impl(s, len, fill, true)?))
}

fn rpad(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let s = text_arg(a, 0)?;
    let len = int4_arg(a, 1)?;
    let fill = text_arg(a, 2)?;
    Ok(Datum::Text(pad_impl(s, len, fill, false)?))
}

/// SQL-language `lpad(text, int4)` (oid 879): pads with spaces.
fn lpad2(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let s = text_arg(a, 0)?;
    let len = int4_arg(a, 1)?;
    Ok(Datum::Text(pad_impl(s, len, " ", true)?))
}

/// SQL-language `rpad(text, int4)` (oid 880): pads with spaces.
fn rpad2(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let s = text_arg(a, 0)?;
    let len = int4_arg(a, 1)?;
    Ok(Datum::Text(pad_impl(s, len, " ", false)?))
}

fn repeat(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let s = text_arg(a, 0)?;
    let n = int4_arg(a, 1)?;
    if n <= 0 || s.is_empty() {
        return Ok(Datum::Text(String::new()));
    }
    let count = n as usize;
    let total = s.len().checked_mul(count).ok_or_else(requested_length_too_large)?;
    super::size_limit::text_result_check(total)?;
    Ok(Datum::Text(s.repeat(count)))
}

fn replace_text(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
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

/// PG `split_part`: field numbers are 1-based, negative counts from the end.
fn split_part(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let s = text_arg(a, 0)?;
    let sep = text_arg(a, 1)?;
    let n = int4_arg(a, 2)?;
    if n == 0 {
        return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "field position must not be zero"));
    }
    if s.is_empty() {
        return Ok(Datum::Text(String::new()));
    }
    if sep.is_empty() {
        return Ok(Datum::Text(if n == 1 || n == -1 { s.to_string() } else { String::new() }));
    }
    let fields: Vec<&str> = match nondeterministic(ctx.env)? {
        Some(c) => c.split(s, sep),
        None => s.split(sep).collect(),
    };
    let count = fields.len() as i64;
    let idx: i64 = if n > 0 { n as i64 - 1 } else { count + n as i64 };
    if idx < 0 || idx >= count {
        return Ok(Datum::Text(String::new()));
    }
    Ok(Datum::Text(fields[idx as usize].to_string()))
}

/// PG `translate`: the first occurrence of each `from` character decides; a character with no
/// counterpart in `to` is deleted.
fn translate(a: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let s = text_arg(a, 0)?;
    let from: Vec<char> = text_arg(a, 1)?.chars().collect();
    let to: Vec<char> = text_arg(a, 2)?.chars().collect();
    super::size_limit::translate_result_check(s.len())?;
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match from.iter().position(|&f| f == c) {
            Some(idx) => {
                if idx < to.len() {
                    out.push(to[idx]);
                }
            }
            None => out.push(c),
        }
    }
    Ok(Datum::Text(out))
}

fn text_reverse(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let s = text_arg(a, 0)?;
    if ctx.env.database_text().encoding == UTF8 && has_raw_bytes(s) {
        let raw = decode_raw_bytes(s);
        let mut out = vec![0u8; raw.len()];
        let mut p = 0;
        let mut dst = raw.len();
        while p < raw.len() {
            let rest = &raw[p..];
            let sz = announced_length(UTF8, rest);
            if sz > rest.len() {
                return Err(invalid_character(UTF8, rest));
            }
            dst -= sz;
            out[dst..dst + sz].copy_from_slice(&rest[..sz]);
            p += sz;
        }
        return Ok(Datum::Text(encode_raw_bytes(&out)));
    }
    Ok(Datum::Text(s.chars().rev().collect()))
}

/// `left(s, n)`: first n characters; a negative n keeps all but the last |n|.
fn text_left(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let s = text_arg(a, 0)?;
    let n = int4_arg(a, 1)? as i64;
    if ctx.env.database_text().encoding == UTF8 && has_raw_bytes(s) {
        let raw = decode_raw_bytes(s);
        let keep = if n < 0 {
            (mbstrlen_with_len(UTF8, &raw)? as i64 + n).max(0) as usize
        } else {
            n as usize
        };
        let mut pos = 0usize;
        for _ in 0..keep {
            if pos >= raw.len() || raw[pos] == 0 {
                break;
            }
            let sz = announced_length(UTF8, &raw[pos..]);
            if pos + sz > raw.len() {
                return Err(invalid_character(UTF8, &raw[pos..]));
            }
            pos += sz;
        }
        return Ok(Datum::Text(encode_raw_bytes(&raw[..pos])));
    }
    let keep: usize = if n < 0 {
        let c = s.chars().count() as i64 + n;
        if c < 0 {
            0
        } else {
            c as usize
        }
    } else {
        n as usize
    };
    Ok(Datum::Text(take_chars(s, 0, Some(keep)).to_string()))
}

/// `right(s, n)`: last n characters; a negative n drops the first |n|.
fn text_right(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let s = text_arg(a, 0)?;
    let n = int4_arg(a, 1)? as i64;
    if ctx.env.database_text().encoding == UTF8 && has_raw_bytes(s) {
        let raw = decode_raw_bytes(s);
        let skip = if n < 0 {
            (-n) as usize
        } else {
            let len = mbstrlen_with_len(UTF8, &raw)? as i64;
            (len - n).max(0) as usize
        };
        let mut pos = 0usize;
        for _ in 0..skip {
            if pos >= raw.len() || raw[pos] == 0 {
                break;
            }
            let sz = announced_length(UTF8, &raw[pos..]);
            if pos + sz > raw.len() {
                return Err(invalid_character(UTF8, &raw[pos..]));
            }
            pos += sz;
        }
        return Ok(Datum::Text(encode_raw_bytes(&raw[pos..])));
    }
    let skip: usize = if n < 0 {
        // The negation is done in 64 bits, so the smallest int4 skips every character (18.7).
        (-n) as usize
    } else {
        let len = s.chars().count() as i64;
        if n >= len {
            0
        } else {
            (len - n) as usize
        }
    };
    Ok(Datum::Text(take_chars(s, skip, None).to_string()))
}

fn ascii(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let s = text_arg(a, 0)?;
    if ctx.env.database_text().encoding != UTF8 {
        let first = s.chars().next();
        let byte = first.and_then(|c| ctx.server_bytes(c.encode_utf8(&mut [0; 4])).first().copied());
        return Ok(Datum::Int4(byte.unwrap_or(0).into()));
    }
    if has_raw_bytes(s) {
        let raw = decode_raw_bytes(s);
        let Some(&lead) = raw.first() else {
            return Ok(Datum::Int4(0));
        };
        if lead <= 127 {
            return Ok(Datum::Int4(i32::from(lead)));
        }
        let invalid_utf8 = || {
            PgError::new(
                SqlState::CHARACTER_NOT_IN_REPERTOIRE,
                "invalid byte sequence for encoding \"UTF8\"",
            )
        };
        let (mut result, tbytes) = if lead >= 0xF0 {
            (i32::from(lead & 0x07), 3)
        } else if lead >= 0xE0 {
            (i32::from(lead & 0x0F), 2)
        } else if lead > 0xC0 {
            (i32::from(lead & 0x1F), 1)
        } else {
            return Err(invalid_utf8());
        };
        if tbytes >= raw.len() {
            return Err(invalid_utf8());
        }
        for &cont in &raw[1..=tbytes] {
            if cont & 0xC0 != 0x80 {
                return Err(invalid_utf8());
            }
            result = (result << 6) + i32::from(cont & 0x3F);
        }
        return Ok(Datum::Int4(result));
    }
    let first = s.chars().next();
    Ok(Datum::Int4(first.map(|c| c as i32).unwrap_or(0)))
}

fn chr(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let n = int4_arg(a, 0)?;
    if n < 0 {
        return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "character number must be positive"));
    }
    if n == 0 {
        return Err(PgError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, "null character not permitted"));
    }
    let cv = n as u32;
    let encoding = ctx.env.database_text().encoding;
    if cv > if encoding == UTF8 { 0x10_FFFF } else { 0xFF } {
        return Err(PgError::new(
            SqlState::PROGRAM_LIMIT_EXCEEDED,
            format!("requested character too large for encoding: {cv}"),
        ));
    }
    if encoding != UTF8 {
        return Ok(Datum::Text(server_text(encoding, &[cv as u8])?.into_owned()));
    }
    if (0xD800..=0xDFFF).contains(&cv) {
        return Err(PgError::new(
            SqlState::PROGRAM_LIMIT_EXCEEDED,
            format!("requested character not valid for encoding: {cv}"),
        ));
    }
    match char::from_u32(cv) {
        Some(c) => Ok(Datum::Text(c.to_string())),
        None => Err(PgError::internal("chr: invalid code point after range check")),
    }
}

fn hex_digit(b: u8) -> Option<u32> {
    match b {
        b'0'..=b'9' => Some((b - b'0') as u32),
        b'a'..=b'f' => Some((b - b'a' + 10) as u32),
        b'A'..=b'F' => Some((b - b'A' + 10) as u32),
        _ => None,
    }
}

/// Value of a run of hex digits; `None` when any byte is not a hex digit.
fn hex_run(b: &[u8]) -> Option<u32> {
    let mut v: u32 = 0;
    for &x in b {
        v = v * 16 + hex_digit(x)?;
    }
    Some(v)
}

/// Escape at the start of `rest` (which begins with a backslash): (code point, byte width).
fn unicode_escape(rest: &[u8]) -> Option<(u32, usize)> {
    if rest.len() >= 5
        && let Some(v) = hex_run(&rest[1..5]) {
            return Some((v, 5));
        }
    if rest.len() >= 6 && rest[1] == b'u'
        && let Some(v) = hex_run(&rest[2..6]) {
            return Some((v, 6));
        }
    if rest.len() >= 8 && rest[1] == b'+'
        && let Some(v) = hex_run(&rest[2..8]) {
            return Some((v, 8));
        }
    if rest.len() >= 10 && rest[1] == b'U'
        && let Some(v) = hex_run(&rest[2..10]) {
            return Some((v, 10));
        }
    None
}

fn is_utf16_first(c: u32) -> bool {
    (0xD800..=0xDBFF).contains(&c)
}

fn is_utf16_second(c: u32) -> bool {
    (0xDC00..=0xDFFF).contains(&c)
}

fn push_code_point(encoding: i32, out: &mut String, cp: u32) -> Result<()> {
    if cp == 0 {
        // Text values never hold U+0000 (TYP-13 rule), so the NUL escape is rejected.
        return Err(invalid_utf8_byte(0));
    }
    match char::from_u32(cp) {
        Some(c) => {
            out.push(unicode_to_server(encoding, c)?);
            Ok(())
        }
        None => Err(invalid_surrogate_pair()),
    }
}

/// PG `unistr` (varlena.c): `\XXXX`, `\+XXXXXX`, `\uXXXX`, `\UXXXXXXXX` and `\\`, with UTF-16
/// surrogate pairs combined.
fn unistr_impl(encoding: i32, s: &str) -> Result<String> {
    let b = s.as_bytes();
    let mut out = String::with_capacity(b.len());
    let mut pair_first: u32 = 0;
    let mut i = 0usize;
    while i < b.len() {
        if b[i] == b'\\' {
            let rest = &b[i..];
            if rest.len() >= 2 && rest[1] == b'\\' {
                if pair_first != 0 {
                    return Err(invalid_surrogate_pair());
                }
                out.push('\\');
                i += 2;
                continue;
            }
            let Some((mut cp, width)) = unicode_escape(rest) else {
                return Err(PgError::new(SqlState::SYNTAX_ERROR, "invalid Unicode escape").with_hint(
                    "Unicode escapes must be \\XXXX, \\+XXXXXX, \\uXXXX, or \\UXXXXXXXX.",
                ));
            };
            if cp > 0x10_FFFF {
                return Err(PgError::new(
                    SqlState::INVALID_PARAMETER_VALUE,
                    format!("invalid Unicode code point: {cp:04X}"),
                ));
            }
            if pair_first != 0 {
                if !is_utf16_second(cp) {
                    return Err(invalid_surrogate_pair());
                }
                cp = 0x10000 + ((pair_first - 0xD800) << 10) + (cp - 0xDC00);
                pair_first = 0;
            } else if is_utf16_second(cp) {
                return Err(invalid_surrogate_pair());
            }
            if is_utf16_first(cp) {
                pair_first = cp;
            } else {
                push_code_point(encoding, &mut out, cp)?;
            }
            i += width;
        } else {
            if pair_first != 0 {
                return Err(invalid_surrogate_pair());
            }
            let c = s
                .get(i..)
                .and_then(|t| t.chars().next())
                .ok_or_else(|| PgError::internal("unistr: byte offset is not a character boundary"))?;
            out.push(c);
            i += c.len_utf8();
        }
    }
    if pair_first != 0 {
        return Err(invalid_surrogate_pair());
    }
    Ok(out)
}

fn unistr(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Text(unistr_impl(ctx.env.database_text().encoding, text_arg(a, 0)?)?))
}

/// `$n::text` as the SQL bodies of `textanycat`/`anytextcat` do: the output function, except that
/// boolean has its own cast (`booltext`: `true` / `false`).
fn cast_to_text(ctx: &FuncCtx, ty: TypeId, d: &Datum) -> Result<String> {
    if let Datum::Bool(b) = d {
        return Ok(if *b { "true" } else { "false" }.to_string());
    }
    io::output(&ctx.io_ctx(), ty, d)
}

/// SQL-language `textanycat` (oid 2003): `text || anynonarray`, the right side through its output
/// function.
fn textanycat(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let head = text_arg(a, 0)?;
    let tail = cast_to_text(ctx, ctx.arg_type(1), datum_arg(a, 1)?)?;
    Ok(Datum::Text(concat_text(ctx.env.database_text().encoding, head, &tail)?))
}

/// SQL-language `anytextcat` (oid 2004): `anynonarray || text`.
fn anytextcat(a: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let head = cast_to_text(ctx, ctx.arg_type(0), datum_arg(a, 0)?)?;
    let tail = text_arg(a, 1)?;
    Ok(Datum::Text(concat_text(ctx.env.database_text().encoding, &head, tail)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The strings it takes to reach this are too big for a test, so the check is called by itself.
    #[test]
    fn a_value_and_its_header_stay_under_the_allocation_limit() {
        assert!(check_value_size(1_073_741_819).is_ok());
        let refused = check_value_size(1_200_000_000).map_err(|e| e.into_inner().message);
        assert_eq!(refused, Err("invalid memory alloc request size 1200000004".to_string()));
        assert!(check_value_size(1_073_741_820).is_err());
    }
    use crate::context::{IoConfig, TestSession};
    use crate::datum::TypeId;

    fn call(oid: u32, args: &[Datum], types: &[TypeId]) -> Result<Datum> {
        let env = crate::registry::builtin_env();
        let cfg = IoConfig::default();
        let sess = TestSession::default();
        let ctx = FuncCtx {
            env,
            io: &cfg,
            session: &sess,
            arg_types: types,
            result_type: TypeId::TEXT,
            collation: 0,
        };
        crate::func::implementation(oid)?.call(args, &ctx)
    }

    fn t(s: &str) -> Datum {
        Datum::Text(s.to_string())
    }

    fn i(v: i32) -> Datum {
        Datum::Int4(v)
    }

    #[test]
    fn normalize_hangul_compose_and_decompose() {
        let tt = [TypeId::TEXT, TypeId::TEXT];
        let nfc = |s: &str| call(4350, &[t(s), t("NFC")], &tt).ok();
        assert_eq!(nfc("\u{1100}\u{1161}"), Some(t("\u{AC00}")));
        assert_eq!(nfc("\u{AC00}\u{11A8}"), Some(t("\u{AC01}")));
        assert_eq!(nfc("\u{AC00}\u{11A7}"), Some(t("\u{AC00}\u{11A7}")));
        assert_eq!(call(4350, &[t("\u{AC01}"), t("NFD")], &tt).ok(), Some(t("\u{1100}\u{1161}\u{11A8}")));
        assert_eq!(nfc(""), Some(t("")));
        assert!(call(4350, &[t("x"), t("bogus")], &tt).is_err());
    }

    #[test]
    fn substr_zero_start_and_negative_length() {
        assert_eq!(call(877, &[t("abc"), i(0), i(2)], &[]).unwrap(), t("a"));
        assert_eq!(call(877, &[t("abc"), i(1), i(-1)], &[]).unwrap_err().sqlstate, SqlState(*b"22011"));
        assert_eq!(call(883, &[t("abc"), i(2)], &[]).unwrap(), t("bc"));
    }

    #[test]
    fn split_part_rules() {
        assert_eq!(call(2088, &[t("a,b,c"), t(","), i(-1)], &[]).unwrap(), t("c"));
        assert_eq!(call(2088, &[t("a,b,c"), t(","), i(2)], &[]).unwrap(), t("b"));
        assert_eq!(
            call(2088, &[t("a,b,c"), t(","), i(0)], &[]).unwrap_err().sqlstate,
            SqlState::INVALID_PARAMETER_VALUE
        );
    }

    #[test]
    fn left_right_and_negative_counts() {
        assert_eq!(call(3060, &[t("abcd"), i(-1)], &[]).unwrap(), t("abc"));
        assert_eq!(call(3061, &[t("abcd"), i(2)], &[]).unwrap(), t("cd"));
        assert_eq!(call(3061, &[t("abcd"), i(-1)], &[]).unwrap(), t("bcd"));
        assert_eq!(call(3061, &[t("abc"), i(5)], &[]).unwrap(), t("abc"));
        // Value from PostgreSQL 18.7: the negation of INT_MIN no longer wraps, so it skips everything.
        assert_eq!(call(3061, &[t("abc"), i(i32::MIN)], &[]).unwrap(), t(""));
        assert_eq!(call(3061, &[t("abc"), i(i32::MIN + 1)], &[]).unwrap(), t(""));
    }

    #[test]
    fn byte_comparisons_return_what_glibc_memcmp_does() {
        for (a, b, expected) in [("a", "e", -4), ("aa", "ae", -1), ("aaa", "aae", -4), ("aaa", "aea", -1), ("aaaa", "aaae", -1), ("ab", "e", -4)] {
            assert_eq!(str_cmp(a.as_bytes(), b.as_bytes()), expected, "{a} {b}");
        }
    }

    #[test]
    fn pads() {
        assert_eq!(call(873, &[t("hi"), i(5), t("xy")], &[]).unwrap(), t("xyxhi"));
        assert_eq!(call(874, &[t("hi"), i(5), t("xy")], &[]).unwrap(), t("hixyx"));
        assert_eq!(call(879, &[t("hello"), i(2)], &[]).unwrap(), t("he"));
        assert_eq!(call(873, &[t("hi"), i(5), t("")], &[]).unwrap(), t("hi"));
    }

    #[test]
    fn initcap_capitalizes_with_the_uppercase_mapping() {
        assert_eq!(call(872, &[t("\u{1c5} \u{1c6} \u{1fb3}")], &[]).unwrap(), t("\u{1c4} \u{1c4} \u{1fbc}"));
    }

    #[test]
    fn case_mapping() {
        assert_eq!(
            call(872, &[t("hELLO wORLD-foo bar_baz")], &[]).unwrap(),
            t("Hello World-Foo Bar_Baz")
        );
        assert_eq!(call(871, &[t("stra\u{df}e")], &[]).unwrap(), t("STRA\u{df}E"));
        assert_eq!(call(870, &[t("ABC")], &[]).unwrap(), t("abc"));
    }

    #[test]
    fn chr_and_ascii() {
        assert_eq!(call(1621, &[i(0)], &[]).unwrap_err().sqlstate, SqlState::PROGRAM_LIMIT_EXCEEDED);
        assert_eq!(call(1621, &[i(233)], &[]).unwrap(), t("\u{e9}"));
        assert_eq!(call(1620, &[t("")], &[]).unwrap(), i(0));
    }

    #[test]
    fn bpchar_semantics() {
        assert_eq!(call(1048, &[t("ab  "), t("ab")], &[]).unwrap(), Datum::Bool(true));
        assert_eq!(call(1318, &[t("ab  ")], &[]).unwrap(), i(2));
        assert_eq!(call(1375, &[t("ab  ")], &[]).unwrap(), i(4));
    }

    #[test]
    fn char_conversions() {
        assert_eq!(
            call(78, &[i(200)], &[]).unwrap_err().sqlstate,
            SqlState::NUMERIC_VALUE_OUT_OF_RANGE
        );
        assert_eq!(call(77, &[Datum::Char(200)], &[]).unwrap(), i(-56));
        assert_eq!(call(77, &[Datum::Char(0x41)], &[]).unwrap(), i(65));
    }

    #[test]
    fn unistr_escapes() {
        assert_eq!(call(6198, &[t("\\0041\\+000042")], &[]).unwrap(), t("AB"));
        assert_eq!(call(6198, &[t("\\\\x")], &[]).unwrap(), t("\\x"));
        assert_eq!(call(6198, &[t("\\D83D\\DE00")], &[]).unwrap(), t("\u{1F600}"));
        assert_eq!(call(6198, &[t("\\zz")], &[]).unwrap_err().sqlstate, SqlState::SYNTAX_ERROR);
    }

    #[test]
    fn translate_replace_and_position() {
        assert_eq!(call(878, &[t("12345"), t("143"), t("ax")], &[]).unwrap(), t("a2x5"));
        assert_eq!(call(2087, &[t("aXbX"), t("X"), t("-")], &[]).unwrap(), t("a-b-"));
        assert_eq!(call(849, &[t("hello"), t("ll")], &[]).unwrap(), i(3));
        assert_eq!(call(849, &[t("hello"), t("")], &[]).unwrap(), i(1));
    }

    #[test]
    fn overlay_and_concat() {
        assert_eq!(call(1404, &[t("abcdef"), t("XY"), i(3), i(2)], &[]).unwrap(), t("abXYef"));
        assert_eq!(
            call(2003, &[t("x"), Datum::Int4(5)], &[TypeId::TEXT, TypeId::INT4]).unwrap(),
            t("x5")
        );
        assert_eq!(call(1811, &[t("abc")], &[]).unwrap(), i(24));
    }

    #[test]
    fn hash_fixture() {
        assert_eq!(call(400, &[t("abc")], &[]).unwrap(), i(-785388649));
    }

    #[test]
    fn raw_byte_utf8_string_functions_match_pg18() {
        let enc = encode_raw_bytes;
        let good = Datum::Text(enc(b"caf\xc3\xa9"));
        let trunc = Datum::Text(enc(b"caf\xc3"));
        let with_nul = Datum::Text(enc(b"caf\xc3\xa9\x00dcba"));
        let trunc_nul = Datum::Text(enc(b"caf\xc3\x00dcba"));
        // concat merges adjacent bytes canonically
        assert_eq!(call(1258, &[t("caf"), Datum::Text(enc(b"\xc3"))], &[]).unwrap(), trunc);
        assert_eq!(call(1258, &[Datum::Text(enc(b"\xc3")), Datum::Text(enc(b"\xa9"))], &[]).unwrap(), t("é"));
        // length (oid 1317 = textlen), octet_length (oid 1374 = textoctetlen)
        assert_eq!(call(1317, std::slice::from_ref(&good), &[]).unwrap(), i(4));
        assert_eq!(call(1317, std::slice::from_ref(&trunc), &[]).unwrap_err().message, "invalid byte sequence for encoding \"UTF8\": 0xc3");
        assert_eq!(call(1317, std::slice::from_ref(&with_nul), &[]).unwrap(), i(4));
        assert_eq!(call(1317, std::slice::from_ref(&trunc_nul), &[]).unwrap(), i(8));
        assert_eq!(call(1374, std::slice::from_ref(&trunc), &[]).unwrap(), i(4));
        assert_eq!(call(1374, std::slice::from_ref(&with_nul), &[]).unwrap(), i(10));
        assert_eq!(call(1374, std::slice::from_ref(&trunc_nul), &[]).unwrap(), i(9));
        // substr (oid 877)
        assert_eq!(call(877, &[trunc.clone(), i(1), i(3)], &[]).unwrap(), t("caf"));
        assert_eq!(call(877, &[trunc.clone(), i(1), i(4)], &[]).unwrap_err().message, "invalid byte sequence for encoding \"UTF8\": 0xc3");
        assert_eq!(call(877, &[with_nul.clone(), i(5), i(1)], &[]).unwrap(), t(""));
        assert_eq!(call(877, &[trunc_nul.clone(), i(4), i(1)], &[]).unwrap(), Datum::Text(enc(b"\xc3\x00")));
        assert_eq!(call(877, &[trunc_nul.clone(), i(5), i(1)], &[]).unwrap(), t("d"));
        // reverse (oid 3062)
        assert_eq!(call(3062, &[good], &[]).unwrap(), t("éfac"));
        assert_eq!(call(3062, &[trunc], &[]).unwrap_err().message, "invalid byte sequence for encoding \"UTF8\": 0xc3");
        assert_eq!(call(3062, std::slice::from_ref(&with_nul), &[]).unwrap(), Datum::Text(enc(b"abcd\x00\xc3\xa9fac")));
        let rev2 = call(3062, &[call(3062, std::slice::from_ref(&with_nul), &[]).unwrap()], &[]).unwrap();
        assert_eq!(rev2, with_nul);
        assert_eq!(call(3062, &[trunc_nul], &[]).unwrap(), Datum::Text(enc(b"abcd\xc3\x00fac")));
        // ascii (oid 1620)
        for bad in [
            &b"\xc3"[..], b"\xe2", b"\xe2\x82", b"\xf0", b"\xf0\x9f", b"\xf0\x9f\x98", b"\xc3\xff", b"\x80",
        ] {
            let e = call(1620, &[Datum::Text(enc(bad))], &[]).unwrap_err();
            assert_eq!(e.sqlstate, SqlState::CHARACTER_NOT_IN_REPERTOIRE);
            assert_eq!(e.message, "invalid byte sequence for encoding \"UTF8\"");
        }
        // toast slice case: incomplete char diagnosed iff inside requested substring
        let mut toast = "…".repeat(4000).into_bytes();
        toast.extend_from_slice(b"\xe2\x80");
        let toast_d = Datum::Text(enc(&toast));
        assert_eq!(call(877, &[toast_d.clone(), i(4000), i(1)], &[]).unwrap(), t("…"));
        assert_eq!(
            call(877, &[toast_d, i(4001), i(1)], &[]).unwrap_err().message,
            "invalid byte sequence for encoding \"UTF8\": 0xe2 0x80"
        );
    }
}

#[cfg(test)]
mod char_escape_tests {
    use super::char_to_string;

    #[test]
    fn high_bit_char_is_its_octal_escape_as_text() {
        // PG: '\377'::"char"::text is the four characters \377 (char_text, the rules of charout).
        assert_eq!(char_to_string(0xff), "\\377");
        assert_eq!(char_to_string(0x80), "\\200");
        assert_eq!(char_to_string(0), "");
        assert_eq!(char_to_string(b'a'), "a");
    }
}
