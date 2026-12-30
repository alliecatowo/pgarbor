//! format(), quoting, concat and radix conversions (TYPE-13). Lease TYP-15.
//!
//! PG18 reference: `utils/adt/varlena.c` (`text_format`, `text_concat`, `text_concat_ws`,
//! `to_hex32/64`, `to_oct32/64`, `to_bin32/64`), `quote.c`, `ruleutils.c` (`quote_identifier`),
//! keyword list: `contracts/reference/pg18/pg_keywords.csv`.
//! Owned procs (ImplModule::TextFormat): `text_format`, `text_format_nv` (format with only the format
//! string), `quote_ident`, `quote_literal`, `quote_nullable`, SQL-language `quote_literal(anyelement)`
//! (oid 1285) and `quote_nullable(anyelement)` (oid 1290) (convert with `crate::io::output` of
//! `ctx.arg_types[0]` first), `text_concat` (`concat(VARIADIC "any")`), `text_concat_ws`,
//! `to_hex32 to_hex64 to_oct32 to_oct64 to_bin32 to_bin64` (two's complement of the unsigned
//! reinterpretation: `to_hex(-1)` = `ffffffff`, lowercase).
//!
//! `concat`/`concat_ws`/`format` are `VARIADIC "any"`: they receive the individual argument Datums and
//! their types in `ctx.arg_types`; non-text values are rendered with `crate::io::output`; NULLs are
//! skipped by concat/concat_ws (concat_ws with NULL separator → NULL; it is not strict).
//! `concat('a', NULL, 1)` = `a1`; `concat_ws(',', 'a', NULL, 'b')` = `a,b`.
//!
//! `format(fmt, ...)`: specifiers `%[argpos$][flags][width]type` with types `s` (value as text, NULL →
//! empty), `I` (`quote_ident`; NULL → 22004 `null values cannot be formatted as an SQL identifier`),
//! `L` (`quote_literal`, NULL → `NULL` unquoted), `%%` literal. Flag `-` left-justifies; width may be
//! `*` / `*n$`. Positional and sequential args may mix: after `%2$s` the next plain `%s` uses arg 3.
//! Errors (22023): `too few arguments for format()`, `unrecognized format() type specifier "z"` with
//! HINT `For a single "%" use "%%".`, `unterminated format() type specifier`, and
//! `format specifies argument 0, but arguments are numbered from 1`.
//! Oracle: `format('%2$s %1$s %s', 'a', 'b')` = `b a b`.
//!
//! `quote_ident(s)`: returned unquoted only if s matches `[a-z_][a-z0-9_$]*` AND is not a keyword
//! whose category (pg_keywords.csv `catcode`) is anything but `U` (unreserved); otherwise wrapped in `"`
//! with embedded `"` doubled. `quote_ident('select')` = `"select"`, `quote_ident('Abc')` = `"Abc"`.
//! `quote_literal(s)`: `'` + s with `'` doubled + `'`; if s contains a backslash, backslashes are doubled
//! and the result is prefixed with `E` (`quote_literal(E'a''b\\c')` = `E'a''b\\\\c'`).
use crate::catalog_data::BuiltinProc;
use crate::context::{FuncCtx, IoCtx};
use crate::datum::{Datum, TypeId, type_mismatch};
use crate::func::{FuncImpl, ScalarFn};
use crate::io;
use pgarbor_common::{PgError, Result};
use std::borrow::Cow;

/// Keywords whose `catcode` is not `U` (unreserved), sorted in byte order, generated from
/// `contracts/reference/pg18/pg_keywords.csv`. A safe-looking identifier found here must be quoted.
const QUOTED_KEYWORDS: &[&str] = &[
    "all",
    "analyse",
    "analyze",
    "and",
    "any",
    "array",
    "as",
    "asc",
    "asymmetric",
    "authorization",
    "between",
    "bigint",
    "binary",
    "bit",
    "boolean",
    "both",
    "case",
    "cast",
    "char",
    "character",
    "check",
    "coalesce",
    "collate",
    "collation",
    "column",
    "concurrently",
    "constraint",
    "create",
    "cross",
    "current_catalog",
    "current_date",
    "current_role",
    "current_schema",
    "current_time",
    "current_timestamp",
    "current_user",
    "dec",
    "decimal",
    "default",
    "deferrable",
    "desc",
    "distinct",
    "do",
    "else",
    "end",
    "except",
    "exists",
    "extract",
    "false",
    "fetch",
    "float",
    "for",
    "foreign",
    "freeze",
    "from",
    "full",
    "grant",
    "greatest",
    "group",
    "grouping",
    "having",
    "ilike",
    "in",
    "initially",
    "inner",
    "inout",
    "int",
    "integer",
    "intersect",
    "interval",
    "into",
    "is",
    "isnull",
    "join",
    "json",
    "json_array",
    "json_arrayagg",
    "json_exists",
    "json_object",
    "json_objectagg",
    "json_query",
    "json_scalar",
    "json_serialize",
    "json_table",
    "json_value",
    "lateral",
    "leading",
    "least",
    "left",
    "like",
    "limit",
    "localtime",
    "localtimestamp",
    "merge_action",
    "national",
    "natural",
    "nchar",
    "none",
    "normalize",
    "not",
    "notnull",
    "null",
    "nullif",
    "numeric",
    "offset",
    "on",
    "only",
    "or",
    "order",
    "out",
    "outer",
    "overlaps",
    "overlay",
    "placing",
    "position",
    "precision",
    "primary",
    "real",
    "references",
    "returning",
    "right",
    "row",
    "select",
    "session_user",
    "setof",
    "similar",
    "smallint",
    "some",
    "substring",
    "symmetric",
    "system_user",
    "table",
    "tablesample",
    "then",
    "time",
    "timestamp",
    "to",
    "trailing",
    "treat",
    "trim",
    "true",
    "union",
    "unique",
    "user",
    "using",
    "values",
    "varchar",
    "variadic",
    "verbose",
    "when",
    "where",
    "window",
    "with",
    "xmlattributes",
    "xmlconcat",
    "xmlelement",
    "xmlexists",
    "xmlforest",
    "xmlnamespaces",
    "xmlparse",
    "xmlpi",
    "xmlroot",
    "xmlserialize",
    "xmltable",
];

const PERCENT_HINT: &str = "For a single \"%\" use \"%%\".";

/// PG `quote_identifier` with explicit `quote_all_identifiers` setting.
// CONTRACT
pub fn quote_identifier_with(ident: &str, quote_all: bool) -> Result<String> {
    // ruleutils.c: safe = [a-z_] first, then [a-z0-9_] only. Note that `$` is NOT in the safe set
    // in PG 18 (the module doc above is looser); PG's source is followed here.
    let bytes = ident.as_bytes();
    let first = bytes.first().copied();
    let mut safe = !quote_all
        && matches!(first, Some(b'a'..=b'z') | Some(b'_'))
        && bytes.iter().all(|&c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_');
    if safe && QUOTED_KEYWORDS.binary_search(&ident).is_ok() {
        safe = false;
    }
    if safe {
        return Ok(ident.to_string());
    }
    let mut out = String::with_capacity(ident.len() + 2);
    out.push('"');
    for ch in ident.chars() {
        if ch == '"' {
            out.push('"');
        }
        out.push(ch);
    }
    out.push('"');
    super::size_limit::quote_ident_check(out.len(), ident.len())?;
    Ok(out)
}

/// PG `quote_identifier` (also used by reg* output and catalog DDL rendering downstream).
// CONTRACT
pub fn quote_identifier(ident: &str) -> Result<String> {
    quote_identifier_with(ident, false)
}

/// PG `quote_literal` text form.
// CONTRACT
pub fn quote_literal(s: &str) -> Result<String> {
    let has_backslash = s.contains('\\');
    let mut out = String::with_capacity(s.len() + 3);
    if has_backslash {
        out.push('E');
    }
    out.push('\'');
    for ch in s.chars() {
        match ch {
            '\'' => out.push_str("''"),
            '\\' => out.push_str("\\\\"),
            c => out.push(c),
        }
    }
    out.push('\'');
    Ok(out)
}

/// Function registry hook (see `crate::func`).
pub(crate) fn lookup(proc: &BuiltinProc) -> Option<FuncImpl> {
    // The two SQL-language builtins have an empty prosrc, so they are matched by OID.
    let f: ScalarFn = match proc.oid {
        1285 => quote_literal_any,
        1290 => quote_nullable_any,
        _ => match proc.prosrc {
            "quote_ident" => quote_ident_fn,
            "quote_literal" => quote_literal_fn,
            "quote_nullable" => quote_nullable_fn,
            "to_hex32" => to_hex32,
            "to_hex64" => to_hex64,
            "to_oct32" => to_oct32,
            "to_oct64" => to_oct64,
            "to_bin32" => to_bin32,
            "to_bin64" => to_bin64,
            "text_concat" => concat_fn,
            "text_concat_ws" => concat_ws_fn,
            "text_format" | "text_format_nv" => format_fn,
            _ => return None,
        },
    };
    Some(FuncImpl::Scalar(f))
}

/// 0A000 for a TextFormat-module proc without implementation.
pub(crate) fn unsupported(proc: &BuiltinProc) -> PgError {
    PgError::unimplemented("TYP-15", format!("function {}", proc.name))
}

// ---------------------------------------------------------------------------------------------
// Argument helpers
// ---------------------------------------------------------------------------------------------

fn first(args: &[Datum]) -> Result<&Datum> {
    args.first().ok_or_else(|| PgError::internal("missing function argument"))
}

fn text_of(d: &Datum) -> Result<&str> {
    d.as_str().ok_or_else(|| type_mismatch("text", d))
}

fn int4_arg(args: &[Datum]) -> Result<i32> {
    match first(args)? {
        Datum::Int4(v) => Ok(*v),
        d => Err(type_mismatch("int4", d)),
    }
}

fn int8_arg(args: &[Datum]) -> Result<i64> {
    match first(args)? {
        Datum::Int8(v) => Ok(*v),
        d => Err(type_mismatch("int8", d)),
    }
}

/// Text rendering of one argument of declared/actual type `ty`. Text values are borrowed; any other
/// non-NULL value goes through its type's output function. NULL must be handled by the caller.
fn value_str<'a>(ioc: &IoCtx, ty: TypeId, d: &'a Datum) -> Result<Cow<'a, str>> {
    match d {
        // An `aclitem` value holds role OIDs that its output function turns into names.
        Datum::Text(s) if ty.oid != crate::oids::ACLITEM => Ok(Cow::Borrowed(s.as_str())),
        other => io::output(ioc, ty, other).map(Cow::Owned),
    }
}

// ---------------------------------------------------------------------------------------------
// quote_ident / quote_literal / quote_nullable
// ---------------------------------------------------------------------------------------------

fn quote_ident_fn(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let s = text_of(first(args)?)?;
    let quoted = quote_identifier_with(s, ctx.io.quote_all_identifiers)?;
    super::size_limit::quote_ident_check(quoted.len(), s.len())?;
    Ok(Datum::Text(quoted))
}

fn quote_literal_fn(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let s = text_of(first(args)?)?;
    super::size_limit::quote_literal_text_check(s.len())?;
    Ok(Datum::Text(quote_literal(s)?))
}

/// `quote_nullable(text)`: NULL → unquoted `NULL`. Not strict.
fn quote_nullable_fn(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    match args.first() {
        None | Some(Datum::Null) => Ok(Datum::Text("NULL".to_string())),
        Some(d) => {
            let s = text_of(d)?;
            super::size_limit::quote_literal_cstr_check(s.len())?;
            Ok(Datum::Text(quote_literal(s)?))
        }
    }
}

/// `quote_literal(anyelement)` (oid 1285, strict): the value is rendered as text first.
fn quote_literal_any(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let d = first(args)?;
    if d.is_null() {
        return Ok(Datum::Null);
    }
    let s = value_str(&ctx.io_ctx(), ctx.arg_type(0), d)?;
    super::size_limit::quote_literal_cstr_check(s.len())?;
    Ok(Datum::Text(quote_literal(&s)?))
}

/// `quote_nullable(anyelement)` (oid 1290, not strict): NULL → `NULL`.
fn quote_nullable_any(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let d = first(args)?;
    if d.is_null() {
        return Ok(Datum::Text("NULL".to_string()));
    }
    let s = value_str(&ctx.io_ctx(), ctx.arg_type(0), d)?;
    super::size_limit::quote_literal_cstr_check(s.len())?;
    Ok(Datum::Text(quote_literal(&s)?))
}

// ---------------------------------------------------------------------------------------------
// concat / concat_ws
// ---------------------------------------------------------------------------------------------

/// `concat(VARIADIC "any")`: NULL arguments are skipped; the result is never NULL.
fn concat_fn(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let ioc = ctx.io_ctx();
    let mut out = String::new();
    for (i, d) in args.iter().enumerate() {
        if d.is_null() {
            continue;
        }
        push_checked(&mut out, &value_str(&ioc, ctx.arg_type(i), d)?)?;
    }
    Ok(Datum::Text(out))
}

/// `concat_ws(sep text, VARIADIC "any")`: NULL separator → NULL; NULL values are skipped entirely
/// (no separator is emitted for them).
fn concat_ws_fn(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let (sep_arg, rest) = match args.split_first() {
        Some(parts) => parts,
        None => return Ok(Datum::Null),
    };
    let ioc = ctx.io_ctx();
    let sep = match sep_arg {
        Datum::Null => return Ok(Datum::Null),
        d => value_str(&ioc, ctx.arg_type(0), d)?,
    };
    let mut min_total: usize = 0;
    let mut seen: usize = 0;
    let mut guaranteed_overflow = false;
    for d in rest {
        if d.is_null() {
            continue;
        }
        let il = match d {
            Datum::Text(s) => s.len(),
            _ => 0,
        };
        if seen > 0 {
            if sep.len() >= super::size_limit::MAX_ALLOC_SIZE.saturating_sub(min_total) {
                guaranteed_overflow = true;
                break;
            }
            min_total += sep.len();
        }
        if il >= super::size_limit::MAX_ALLOC_SIZE.saturating_sub(min_total) {
            guaranteed_overflow = true;
            break;
        }
        min_total += il;
        seen += 1;
    }
    let mut out = if guaranteed_overflow { StrSink::Count(0) } else { StrSink::Buf(String::new()) };
    let mut first_value = true;
    for (k, d) in rest.iter().enumerate() {
        if d.is_null() {
            continue;
        }
        if first_value {
            first_value = false;
        } else {
            check_room(out.len(), sep.len())?;
            out.push_str(&sep);
        }
        let s = value_str(&ioc, ctx.arg_type(k + 1), d)?;
        check_room(out.len(), s.len())?;
        out.push_str(&s);
    }
    match out {
        StrSink::Buf(s) => Ok(Datum::Text(s)),
        StrSink::Count(_) => Err(PgError::internal("concat_ws overflow check disagreed with output length")),
    }
}

// ---------------------------------------------------------------------------------------------
// to_hex / to_oct / to_bin (two's complement of the unsigned reinterpretation, no leading zeros)
// ---------------------------------------------------------------------------------------------

fn to_hex32(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Text(format!("{:x}", int4_arg(args)? as u32)))
}

fn to_hex64(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Text(format!("{:x}", int8_arg(args)? as u64)))
}

fn to_oct32(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Text(format!("{:o}", int4_arg(args)? as u32)))
}

fn to_oct64(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Text(format!("{:o}", int8_arg(args)? as u64)))
}

fn to_bin32(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Text(format!("{:b}", int4_arg(args)? as u32)))
}

fn to_bin64(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Text(format!("{:b}", int8_arg(args)? as u64)))
}

#[path = "format_printf.rs"]
mod printf;
pub(crate) use printf::{check_room, push_checked, push_formatted};
use printf::{StrSink, format_fn};

#[cfg(test)]
#[path = "format_tests.rs"]
mod tests;
