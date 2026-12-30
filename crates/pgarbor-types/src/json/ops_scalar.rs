//! json (text) navigation and scalar operator entry points for `json::ops`.
use crate::json::parse;
use super::{
    JB_FARRAY, Jsonb, array_elem, bad_arg, compare_jsonb, concat, db_encoding, delete_path_rec,
    delete_where, exists_key, find_key, hash_walk32, hash_walk64, jb_count, jsonb_arg,
    jsonb_as_text, jsonb_contains_in, jsonb_path, resolve_index, strtoint, text_datum_or_null,
    cannot_delete_from_scalar, wrong_subscripts, ordering_to_i32,
};
use crate::array::Array;
use crate::context::FuncCtx;
use crate::datum::Datum;
use pgarbor_common::{PgError, Result, SqlState};
use std::cmp::Ordering;

fn json_arg(d: &Datum) -> Result<&str> {
    match d {
        Datum::Json(s) => Ok(s.as_str()),
        _ => Err(bad_arg()),
    }
}

fn text_arg(d: &Datum) -> Result<&str> {
    match d {
        Datum::Text(s) => Ok(s.as_str()),
        _ => Err(bad_arg()),
    }
}

fn int4_arg(d: &Datum) -> Result<i32> {
    match d {
        Datum::Int4(v) => Ok(*v),
        _ => Err(bad_arg()),
    }
}

fn array_arg(d: &Datum) -> Result<&Array> {
    match d {
        Datum::Array(a) => Ok(&**a),
        _ => Err(bad_arg()),
    }
}

/// Elements of a text[] argument; `None` marks a NULL element.
fn text_elems(arr: &Array) -> Result<Vec<Option<&str>>> {
    arr.items
        .iter()
        .map(|d| match d {
            Datum::Null => Ok(None),
            Datum::Text(s) => Ok(Some(s.as_str())),
            _ => Err(bad_arg()),
        })
        .collect()
}

/// All path elements when none is NULL (PG returns NULL for any NULL path element).
fn non_null_elems<'a>(path: &[Option<&'a str>]) -> Option<Vec<&'a str>> {
    path.iter().copied().collect()
}

// ---------------------------------------------------------------------------------------------
// json (text) navigation
// ---------------------------------------------------------------------------------------------

/// One step of a json navigation: `name` matches object members, `index` matches array elements.
#[derive(Clone, Copy)]
struct JStep<'a> {
    name: Option<&'a str>,
    index: Option<i32>,
}

fn malformed_json() -> PgError {
    PgError::new(SqlState::INVALID_TEXT_REPRESENTATION, "invalid input syntax for type json")
}

fn skip_ws(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && matches!(b[i], b' ' | b'\t' | b'\n' | b'\r') {
        i += 1;
    }
    i
}

/// `b[i]` is the opening quote; returns the index just past the closing quote.
fn string_end(b: &[u8], i: usize) -> Result<usize> {
    let mut j = i + 1;
    while j < b.len() {
        match b[j] {
            b'\\' => j += 2,
            b'"' => return Ok(j + 1),
            _ => j += 1,
        }
    }
    Err(malformed_json())
}

/// Index just past the value starting at `i` (which must not be whitespace).
fn value_end(b: &[u8], i: usize) -> Result<usize> {
    match b.get(i) {
        None => Err(malformed_json()),
        Some(b'"') => string_end(b, i),
        Some(b'{') | Some(b'[') => {
            let mut depth = 0usize;
            let mut j = i;
            while j < b.len() {
                match b[j] {
                    b'"' => {
                        j = string_end(b, j)?;
                        continue;
                    }
                    b'{' | b'[' => depth += 1,
                    b'}' | b']' => {
                        depth = depth.checked_sub(1).ok_or_else(malformed_json)?;
                        if depth == 0 {
                            return Ok(j + 1);
                        }
                    }
                    _ => {}
                }
                j += 1;
            }
            Err(malformed_json())
        }
        Some(_) => {
            let mut j = i;
            while j < b.len() && !matches!(b[j], b',' | b']' | b'}' | b':' | b' ' | b'\t' | b'\n' | b'\r') {
                j += 1;
            }
            if j == i { Err(malformed_json()) } else { Ok(j) }
        }
    }
}

/// Number of elements of the array starting at `start`.
fn count_elements(b: &[u8], start: usize) -> Result<usize> {
    let mut pos = skip_ws(b, start + 1);
    if b.get(pos) == Some(&b']') {
        return Ok(0);
    }
    let mut count = 0usize;
    loop {
        let ve = value_end(b, pos)?;
        count += 1;
        let next = skip_ws(b, ve);
        match b.get(next) {
            Some(b',') => pos = skip_ws(b, next + 1),
            Some(b']') => return Ok(count),
            _ => return Err(malformed_json()),
        }
    }
}

/// Decode a json string literal (quotes included), mirroring PG's unescaping.
fn decode_json_string(raw: &str) -> Result<String> {
    let inner = raw.get(1..raw.len().saturating_sub(1)).ok_or_else(malformed_json)?;
    let mut out = String::with_capacity(inner.len());
    let mut it = inner.chars();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match it.next().ok_or_else(malformed_json)? {
            '"' => out.push('"'),
            '\\' => out.push('\\'),
            '/' => out.push('/'),
            'b' => out.push('\u{8}'),
            'f' => out.push('\u{c}'),
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            't' => out.push('\t'),
            'u' => {
                let hi = read_hex4(&mut it)?;
                let cp = if (0xD800..0xDC00).contains(&hi) {
                    if it.next() != Some('\\') || it.next() != Some('u') {
                        return Err(malformed_json());
                    }
                    let lo = read_hex4(&mut it)?;
                    if !(0xDC00..0xE000).contains(&lo) {
                        return Err(malformed_json());
                    }
                    0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00)
                } else if (0xDC00..0xE000).contains(&hi) {
                    return Err(malformed_json());
                } else {
                    hi
                };
                if cp == 0 {
                    return Err(PgError::new(SqlState::UNTRANSLATABLE_CHARACTER, "unsupported Unicode escape sequence")
                        .with_detail("\\u0000 cannot be converted to text."));
                }
                out.push(char::from_u32(cp).ok_or_else(malformed_json)?);
            }
            _ => return Err(malformed_json()),
        }
    }
    Ok(out)
}

fn read_hex4(it: &mut std::str::Chars<'_>) -> Result<u32> {
    let mut v = 0u32;
    for _ in 0..4 {
        let d = it.next().and_then(|c| c.to_digit(16)).ok_or_else(malformed_json)?;
        v = v * 16 + d;
    }
    Ok(v)
}

/// Does the quoted key literal `raw` name `name` after unescaping?
fn key_matches(raw: &str, name: &str) -> Result<bool> {
    let inner = raw.get(1..raw.len().saturating_sub(1)).ok_or_else(malformed_json)?;
    if inner.contains('\\') {
        Ok(decode_json_string(raw)? == name)
    } else {
        Ok(inner == name)
    }
}

/// PG `get_worker` navigation. Returns the byte span of the selected value. For a path with several
/// steps, the last member/element that resolves wins, as in PG's field callbacks.
fn json_lookup(s: &str, start: usize, steps: &[JStep]) -> Result<Option<(usize, usize)>> {
    let b = s.as_bytes();
    if steps.is_empty() {
        return Ok(Some((start, value_end(b, start)?)));
    }
    let step = steps[0];
    match b.get(start) {
        Some(b'{') => {
            let Some(name) = step.name else {
                return Ok(None);
            };
            let mut best = None;
            let mut pos = skip_ws(b, start + 1);
            if b.get(pos) == Some(&b'}') {
                return Ok(None);
            }
            loop {
                if b.get(pos) != Some(&b'"') {
                    return Err(malformed_json());
                }
                let key_end = string_end(b, pos)?;
                let colon = skip_ws(b, key_end);
                if b.get(colon) != Some(&b':') {
                    return Err(malformed_json());
                }
                let vs = skip_ws(b, colon + 1);
                let ve = value_end(b, vs)?;
                let raw_key = s.get(pos..key_end).ok_or_else(malformed_json)?;
                if key_matches(raw_key, name)? {
                    if steps.len() == 1 {
                        best = Some((vs, ve));
                    } else if let Some(found) = json_lookup(s, vs, &steps[1..])? {
                        best = Some(found);
                    }
                }
                let next = skip_ws(b, ve);
                match b.get(next) {
                    Some(b',') => pos = skip_ws(b, next + 1),
                    Some(b'}') => return Ok(best),
                    _ => return Err(malformed_json()),
                }
            }
        }
        Some(b'[') => {
            let Some(idx) = step.index else {
                return Ok(None);
            };
            if idx == i32::MIN {
                return Ok(None);
            }
            let target = if idx < 0 {
                let n = count_elements(b, start)?;
                match resolve_index(idx, n) {
                    Some(t) => t,
                    None => return Ok(None),
                }
            } else {
                idx as usize
            };
            let mut pos = skip_ws(b, start + 1);
            if b.get(pos) == Some(&b']') {
                return Ok(None);
            }
            let mut k = 0usize;
            loop {
                let ve = value_end(b, pos)?;
                if k == target {
                    return if steps.len() == 1 {
                        Ok(Some((pos, ve)))
                    } else {
                        json_lookup(s, pos, &steps[1..])
                    };
                }
                k += 1;
                let next = skip_ws(b, ve);
                match b.get(next) {
                    Some(b',') => pos = skip_ws(b, next + 1),
                    Some(b']') => return Ok(None),
                    _ => return Err(malformed_json()),
                }
            }
        }
        _ => Ok(None),
    }
}

/// Run a json navigation over a whole document. `as_text` selects the `->>` / `#>>` output rules: a
/// JSON string is unescaped and a JSON null yields `None` (SQL NULL); anything else is its raw text.
fn json_get(s: &str, steps: &[JStep], as_text: bool) -> Result<Option<String>> {
    // PG parses the whole document in get_worker (with escape checking), so every syntax error
    // surfaces here regardless of which part the path selects.
    parse::parse_json_value(s)?;
    let b = s.as_bytes();
    let start = skip_ws(b, 0);
    let (vs, ve) = if steps.is_empty() {
        let end = value_end(b, start)?;
        match b.get(start) {
            Some(b'{') | Some(b'[') => (start, end),
            _ => (0, end),
        }
    } else {
        match json_lookup(s, start, steps)? {
            Some(span) => span,
            None => return Ok(None),
        }
    };
    let raw = s.get(vs..ve).ok_or_else(malformed_json)?;
    if !as_text {
        return Ok(Some(raw.to_string()));
    }
    let trimmed = raw.trim_start_matches([' ', '\t', '\n', '\r']);
    match trimmed.as_bytes().first() {
        Some(b'"') => Ok(Some(decode_json_string(trimmed)?)),
        Some(b'n') => Ok(None),
        _ => Ok(Some(raw.to_string())),
    }
}

// ---------------------------------------------------------------------------------------------
// Scalar function implementations
// ---------------------------------------------------------------------------------------------

pub(super) fn f_json_object_field(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let s = json_arg(&args[0])?;
    let steps = [JStep { name: Some(text_arg(&args[1])?), index: None }];
    Ok(match json_get(s, &steps, false)? {
        Some(t) => Datum::Json(t),
        None => Datum::Null,
    })
}

pub(super) fn f_json_object_field_text(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let s = json_arg(&args[0])?;
    let steps = [JStep { name: Some(text_arg(&args[1])?), index: None }];
    Ok(text_datum_or_null(json_get(s, &steps, true)?))
}

pub(super) fn f_json_array_element(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let s = json_arg(&args[0])?;
    let steps = [JStep { name: None, index: Some(int4_arg(&args[1])?) }];
    Ok(match json_get(s, &steps, false)? {
        Some(t) => Datum::Json(t),
        None => Datum::Null,
    })
}

pub(super) fn f_json_array_element_text(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let s = json_arg(&args[0])?;
    let steps = [JStep { name: None, index: Some(int4_arg(&args[1])?) }];
    Ok(text_datum_or_null(json_get(s, &steps, true)?))
}

fn json_path_steps<'a>(names: &[&'a str]) -> Vec<JStep<'a>> {
    names.iter().map(|&n| JStep { name: Some(n), index: strtoint(n) }).collect()
}

pub(super) fn f_json_extract_path(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let s = json_arg(&args[0])?;
    let path = text_elems(array_arg(&args[1])?)?;
    let Some(names) = non_null_elems(&path) else {
        return Ok(Datum::Null);
    };
    let steps = json_path_steps(&names);
    Ok(match json_get(s, &steps, false)? {
        Some(t) => Datum::Json(t),
        None => Datum::Null,
    })
}

pub(super) fn f_json_extract_path_text(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let s = json_arg(&args[0])?;
    let path = text_elems(array_arg(&args[1])?)?;
    let Some(names) = non_null_elems(&path) else {
        return Ok(Datum::Null);
    };
    let steps = json_path_steps(&names);
    Ok(text_datum_or_null(json_get(s, &steps, true)?))
}

pub(super) fn f_jsonb_object_field(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let enc = db_encoding(ctx);
    let j = jsonb_arg(&args[0])?;
    Ok(match find_key(enc, j, text_arg(&args[1])?) {
        Some(v) => Datum::Jsonb(v.clone()),
        None => Datum::Null,
    })
}

pub(super) fn f_jsonb_object_field_text(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let enc = db_encoding(ctx);
    let j = jsonb_arg(&args[0])?;
    match find_key(enc, j, text_arg(&args[1])?) {
        Some(v) => Ok(text_datum_or_null(jsonb_as_text(v)?)),
        None => Ok(Datum::Null),
    }
}

pub(super) fn f_jsonb_array_element(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let j = jsonb_arg(&args[0])?;
    Ok(match array_elem(j, int4_arg(&args[1])?) {
        Some(v) => Datum::Jsonb(v.clone()),
        None => Datum::Null,
    })
}

pub(super) fn f_jsonb_array_element_text(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let j = jsonb_arg(&args[0])?;
    match array_elem(j, int4_arg(&args[1])?) {
        Some(v) => Ok(text_datum_or_null(jsonb_as_text(v)?)),
        None => Ok(Datum::Null),
    }
}

/// `j[k1][k2]...` read (PG `jsonb_subscript_fetch`): the text keys form one path. A NULL key, a
/// missing member and a lookup of the wrong kind are all NULL.
pub fn jsonb_subscript(encoding: i32, j: &Jsonb, keys: &[Datum]) -> Result<Datum> {
    let mut names = Vec::with_capacity(keys.len());
    for key in keys {
        match key {
            Datum::Null => return Ok(Datum::Null),
            Datum::Text(name) => names.push(&**name),
            _ => return Err(bad_arg()),
        }
    }
    Ok(match jsonb_path(encoding, j, &names) {
        Some(v) => Datum::Jsonb(v.clone()),
        None => Datum::Null,
    })
}

pub(super) fn f_jsonb_extract_path(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let enc = db_encoding(ctx);
    let j = jsonb_arg(&args[0])?;
    let path = text_elems(array_arg(&args[1])?)?;
    let Some(names) = non_null_elems(&path) else {
        return Ok(Datum::Null);
    };
    Ok(match jsonb_path(enc, j, &names) {
        Some(v) => Datum::Jsonb(v.clone()),
        None => Datum::Null,
    })
}

pub(super) fn f_jsonb_extract_path_text(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let enc = db_encoding(ctx);
    let j = jsonb_arg(&args[0])?;
    let path = text_elems(array_arg(&args[1])?)?;
    let Some(names) = non_null_elems(&path) else {
        return Ok(Datum::Null);
    };
    match jsonb_path(enc, j, &names) {
        Some(v) => Ok(text_datum_or_null(jsonb_as_text(v)?)),
        None => Ok(Datum::Null),
    }
}

pub(super) fn f_jsonb_exists(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let enc = db_encoding(ctx);
    let j = jsonb_arg(&args[0])?;
    Ok(Datum::Bool(exists_key(enc, j, text_arg(&args[1])?)))
}

pub(super) fn f_jsonb_exists_any(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let enc = db_encoding(ctx);
    let j = jsonb_arg(&args[0])?;
    let keys = text_elems(array_arg(&args[1])?)?;
    Ok(Datum::Bool(keys.into_iter().flatten().any(|k| exists_key(enc, j, k))))
}

pub(super) fn f_jsonb_exists_all(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let enc = db_encoding(ctx);
    let j = jsonb_arg(&args[0])?;
    let keys = text_elems(array_arg(&args[1])?)?;
    Ok(Datum::Bool(keys.into_iter().flatten().all(|k| exists_key(enc, j, k))))
}

pub(super) fn f_jsonb_contains(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let enc = db_encoding(ctx);
    Ok(Datum::Bool(jsonb_contains_in(enc, jsonb_arg(&args[0])?, jsonb_arg(&args[1])?)?))
}

pub(super) fn f_jsonb_contained(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let enc = db_encoding(ctx);
    Ok(Datum::Bool(jsonb_contains_in(enc, jsonb_arg(&args[1])?, jsonb_arg(&args[0])?)?))
}

pub(super) fn f_jsonb_concat(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Jsonb(concat(ctx.env.database_text().encoding, jsonb_arg(&args[0])?, jsonb_arg(&args[1])?)))
}

/// `jsonb - text`.
pub(super) fn f_jsonb_delete_key(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let j = jsonb_arg(&args[0])?;
    let key = text_arg(&args[1])?;
    if j.is_scalar() {
        return Err(cannot_delete_from_scalar());
    }
    if jb_count(j) == 0 {
        return Ok(Datum::Jsonb(j.clone()));
    }
    Ok(Datum::Jsonb(delete_where(j, |k| k == key)))
}

/// `jsonb - int`.
pub(super) fn f_jsonb_delete_idx(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let j = jsonb_arg(&args[0])?;
    let idx = int4_arg(&args[1])?;
    if j.is_scalar() {
        return Err(cannot_delete_from_scalar());
    }
    let Jsonb::Array(items) = j else {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            "cannot delete from object using integer index",
        ));
    };
    let n = items.len();
    let Some(target) = resolve_index(idx, n).filter(|t| *t < n) else {
        return Ok(Datum::Jsonb(j.clone()));
    };
    let mut out = items.clone();
    out.remove(target);
    Ok(Datum::Jsonb(Jsonb::Array(out)))
}

/// `jsonb - text[]`.
pub(super) fn f_jsonb_delete_array(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let j = jsonb_arg(&args[0])?;
    let arr = array_arg(&args[1])?;
    if arr.ndims() > 1 {
        return Err(wrong_subscripts());
    }
    if j.is_scalar() {
        return Err(cannot_delete_from_scalar());
    }
    if jb_count(j) == 0 {
        return Ok(Datum::Jsonb(j.clone()));
    }
    let keys: Vec<&str> = text_elems(arr)?.into_iter().flatten().collect();
    if keys.is_empty() {
        return Ok(Datum::Jsonb(j.clone()));
    }
    Ok(Datum::Jsonb(delete_where(j, |k| keys.contains(&k))))
}

/// `jsonb #- text[]`.
pub(super) fn f_jsonb_delete_path(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let enc = db_encoding(ctx);
    let j = jsonb_arg(&args[0])?;
    let arr = array_arg(&args[1])?;
    if arr.ndims() > 1 {
        return Err(wrong_subscripts());
    }
    if j.is_scalar() {
        return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "cannot delete path in scalar"));
    }
    if jb_count(j) == 0 {
        return Ok(Datum::Jsonb(j.clone()));
    }
    let path = text_elems(arr)?;
    if path.is_empty() {
        return Ok(Datum::Jsonb(j.clone()));
    }
    Ok(Datum::Jsonb(delete_path_rec(enc, j, &path, 0)?))
}

pub(super) fn f_jsonb_eq(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Bool(compare_jsonb(jsonb_arg(&args[0])?, jsonb_arg(&args[1])?)? == Ordering::Equal))
}

pub(super) fn f_jsonb_ne(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Bool(compare_jsonb(jsonb_arg(&args[0])?, jsonb_arg(&args[1])?)? != Ordering::Equal))
}

pub(super) fn f_jsonb_lt(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Bool(compare_jsonb(jsonb_arg(&args[0])?, jsonb_arg(&args[1])?)? == Ordering::Less))
}

pub(super) fn f_jsonb_le(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Bool(compare_jsonb(jsonb_arg(&args[0])?, jsonb_arg(&args[1])?)? != Ordering::Greater))
}

pub(super) fn f_jsonb_gt(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Bool(compare_jsonb(jsonb_arg(&args[0])?, jsonb_arg(&args[1])?)? == Ordering::Greater))
}

pub(super) fn f_jsonb_ge(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Bool(compare_jsonb(jsonb_arg(&args[0])?, jsonb_arg(&args[1])?)? != Ordering::Less))
}

pub(super) fn f_jsonb_cmp(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let o = compare_jsonb(jsonb_arg(&args[0])?, jsonb_arg(&args[1])?)?;
    Ok(Datum::Int4(ordering_to_i32(o)))
}

pub(super) fn f_jsonb_hash(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let j = jsonb_arg(&args[0])?;
    if jb_count(j) == 0 {
        return Ok(Datum::Int4(0));
    }
    let mut h: u32 = 0;
    if j.is_scalar() {
        // A raw scalar iterates as a one-element array.
        h ^= JB_FARRAY;
    }
    hash_walk32(j, &mut h, ctx)?;
    Ok(Datum::Int4(h as i32))
}

pub(super) fn f_jsonb_hash_extended(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let j = jsonb_arg(&args[0])?;
    let seed = match &args[1] {
        Datum::Int8(v) => *v as u64,
        _ => return Err(bad_arg()),
    };
    if jb_count(j) == 0 {
        return Ok(Datum::Int8(seed as i64));
    }
    let mut h: u64 = 0;
    if j.is_scalar() {
        h ^= ((JB_FARRAY as u64) << 32) | JB_FARRAY as u64;
    }
    hash_walk64(j, seed, &mut h, ctx)?;
    Ok(Datum::Int8(h as i64))
}
