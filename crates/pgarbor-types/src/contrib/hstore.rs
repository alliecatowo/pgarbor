//! `hstore`: a set of (key, value) pairs with nullable values. A value is held as its output text,
//! which is canonical: keys unique and ordered by length, then bytes. Equal stores are therefore
//! equal strings.

use super::{arg, text, Output};
use crate::array::Array;
use crate::datum::Datum;
use crate::{json, oids};
use pgarbor_common::{PgError, Result, SqlState};
use std::collections::BTreeMap;

/// Pairs in `hstore` key order.
#[derive(Default)]
pub struct Hstore(BTreeMap<(usize, String), Option<String>>);

impl Hstore {
    /// Add a pair unless the key is present (the first of duplicate keys wins).
    fn add(&mut self, key: String, value: Option<String>) {
        self.0.entry((key.len(), key)).or_insert(value);
    }

    fn get(&self, key: &str) -> Option<&Option<String>> {
        self.0.get(&(key.len(), key.to_string()))
    }

    fn pairs(&self) -> impl Iterator<Item = (&str, Option<&str>)> {
        self.0.iter().map(|((_, k), v)| (k.as_str(), v.as_deref()))
    }

    pub fn to_text(&self) -> String {
        fn quoted(out: &mut String, s: &str) {
            out.push('"');
            for c in s.chars() {
                if matches!(c, '"' | '\\') {
                    out.push('\\');
                }
                out.push(c);
            }
            out.push('"');
        }
        let mut out = String::new();
        for (k, v) in self.pairs() {
            if !out.is_empty() {
                out.push_str(", ");
            }
            quoted(&mut out, k);
            out.push_str("=>");
            match v {
                Some(v) => quoted(&mut out, v),
                None => out.push_str("NULL"),
            }
        }
        out
    }

    fn datum(&self) -> Datum {
        Datum::Text(self.to_text())
    }

    /// The input syntax `key => value, ...`; words are bare or double-quoted, `\` escapes.
    pub fn parse(s: &str) -> Result<Hstore> {
        let mut p = Parser { s, at: 0 };
        let mut out = Hstore::default();
        loop {
            p.skip_space();
            if p.peek().is_none() {
                return Ok(out);
            }
            let (key, _) = p.word(false)?;
            p.skip_space();
            p.expect('=')?;
            p.expect('>')?;
            p.skip_space();
            let (value, quoted) = p.word(true)?;
            let value = (quoted || !value.eq_ignore_ascii_case("null")).then_some(value);
            out.add(key, value);
            p.skip_space();
            if p.peek().is_none() {
                return Ok(out);
            }
            p.expect(',')?;
        }
    }
}

struct Parser<'a> {
    s: &'a str,
    at: usize,
}

impl Parser<'_> {
    fn peek(&self) -> Option<char> {
        self.s[self.at..].chars().next()
    }

    fn take(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.at += c.len_utf8();
        Some(c)
    }

    fn skip_space(&mut self) {
        while self.peek().is_some_and(is_space) {
            self.take();
        }
    }

    fn end() -> PgError {
        PgError::new(SqlState::SYNTAX_ERROR, "syntax error in hstore: unexpected end of string")
    }

    fn unexpected(c: char, at: usize) -> PgError {
        PgError::new(SqlState::SYNTAX_ERROR, format!("syntax error in hstore, near \"{c}\" at position {at}"))
    }

    fn expect(&mut self, want: char) -> Result<()> {
        let at = self.at;
        match self.take() {
            Some(c) if c == want => Ok(()),
            Some(c) => Err(Self::unexpected(c, at)),
            None => Err(Self::end()),
        }
    }

    /// One key or value, and whether it was quoted. A bare key ends at `=`, a bare value at `,`.
    fn word(&mut self, is_value: bool) -> Result<(String, bool)> {
        let mut out = String::new();
        let start = self.at;
        match self.take() {
            None => return Err(Self::end()),
            Some('"') => loop {
                match self.take() {
                    None => return Err(Self::end()),
                    Some('"') => return Ok((out, true)),
                    Some('\\') => out.push(self.take().ok_or_else(Self::end)?),
                    Some(c) => out.push(c),
                }
            },
            Some('\\') => out.push(self.take().ok_or_else(Self::end)?),
            Some('=') if !is_value => return Err(Self::unexpected('=', start)),
            Some(c) => out.push(c),
        }
        while let Some(c) = self.peek() {
            if is_space(c) || (c == '=' && !is_value) || (c == ',' && is_value) {
                break;
            }
            self.take();
            if c == '\\' {
                out.push(self.take().ok_or_else(Self::end)?);
            } else {
                out.push(c);
            }
        }
        Ok((out, false))
    }
}

fn is_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0b' | '\x0c')
}

fn store(args: &[Datum], i: usize) -> Result<Hstore> {
    Hstore::parse(text(args, i)?)
}

fn array(args: &[Datum], i: usize) -> Result<&Array> {
    match arg(args, i)? {
        Datum::Array(a) => Ok(a),
        _ => Err(PgError::internal("hstore function argument is not an array")),
    }
}

/// The non-null elements of a `text[]` argument.
fn keys(args: &[Datum], i: usize) -> Result<Vec<&str>> {
    Ok(array(args, i)?.items.iter().filter_map(Datum::as_str).collect())
}

fn subscript(message: &str) -> PgError {
    PgError::new(SqlState::ARRAY_SUBSCRIPT_ERROR, message)
}

fn null_key() -> PgError {
    PgError::new(SqlState::NULL_VALUE_NOT_ALLOWED, "null value not allowed for hstore key")
}

fn optional(v: Option<&str>) -> Datum {
    v.map_or(Datum::Null, Datum::text)
}

fn text_array(items: Vec<Datum>) -> Datum {
    Datum::Array(Box::new(Array::from_vec(oids::TEXT, items)))
}

/// Pairs of a two-column `n x 2` array, or of a flat key, value, key, value, ... array.
fn from_array(a: &Array) -> Result<Hstore> {
    match a.dims.as_slice() {
        [] => return Ok(Hstore::default()),
        [(n, _)] if n % 2 != 0 => return Err(subscript("array must have even number of elements")),
        [_] => {}
        [_, (2, _)] => {}
        [_, _] => return Err(subscript("array must have two columns")),
        _ => return Err(subscript("wrong number of array subscripts")),
    }
    let mut out = Hstore::default();
    for pair in a.items.chunks_exact(2) {
        let key = pair[0].as_str().ok_or_else(null_key)?;
        out.add(key.to_string(), pair[1].as_str().map(str::to_string));
    }
    Ok(out)
}

fn from_arrays(args: &[Datum]) -> Result<Datum> {
    if arg(args, 0)?.is_null() {
        return Ok(Datum::Null);
    }
    let k = array(args, 0)?;
    if k.dims.len() > 1 {
        return Err(subscript("wrong number of array subscripts"));
    }
    let v = match arg(args, 1)? {
        Datum::Null => None,
        _ => Some(array(args, 1)?),
    };
    if let Some(v) = v {
        if v.dims.len() > 1 {
            return Err(subscript("wrong number of array subscripts"));
        }
        if v.dims != k.dims {
            return Err(subscript("arrays must have same bounds"));
        }
    }
    let mut out = Hstore::default();
    for (i, key) in k.items.iter().enumerate() {
        let key = key.as_str().ok_or_else(null_key)?;
        let value = v.and_then(|v| v.items.get(i)).and_then(Datum::as_str);
        out.add(key.to_string(), value.map(str::to_string));
    }
    Ok(out.datum())
}

/// The JSON text of `h`. `loose` writes `t`/`f` as booleans and number-like values as numbers.
fn to_json(h: &Hstore, loose: bool) -> String {
    let members: Vec<String> = h
        .pairs()
        .map(|(k, v)| {
            let v = match v {
                None => "null".to_string(),
                Some("t") if loose => "true".to_string(),
                Some("f") if loose => "false".to_string(),
                Some(n) if loose && json::build::is_valid_json_number(n) => n.to_string(),
                Some(s) => json::parse::escape_json(s),
            };
            format!("{}: {v}", json::parse::escape_json(k))
        })
        .collect();
    format!("{{{}}}", members.join(", "))
}

pub(super) fn call(symbol: &str, args: &[Datum]) -> Result<Option<Output>> {
    let scalar = |d| Ok(Some(Output::Scalar(d)));
    match symbol {
        "hstore_from_text" => {
            let Some(key) = arg(args, 0)?.as_str() else { return scalar(Datum::Null) };
            let mut h = Hstore::default();
            h.add(key.to_string(), arg(args, 1)?.as_str().map(str::to_string));
            return scalar(h.datum());
        }
        "hstore_from_arrays" => return scalar(from_arrays(args)?),
        "hstore_from_array" => return scalar(from_array(array(args, 0)?)?.datum()),
        "hstore_version_diag" | "hstore_from_record" | "hstore_populate_record" | "hstore_hash" | "hstore_hash_extended"
        | "hstore_recv" | "hstore_send" => return Ok(None),
        _ => {}
    }
    let mut h = store(args, 0)?;
    let has = |h: &Hstore, k: &str| h.get(k).is_some();
    let defined = |h: &Hstore, k: &str| matches!(h.get(k), Some(Some(_)));
    let contains = |a: &Hstore, b: &Hstore| b.pairs().all(|(k, v)| a.get(k).is_some_and(|x| x.as_deref() == v));
    let out = match symbol {
        "hstore_in" | "hstore_out" => h.datum(),
        "hstore_fetchval" => optional(h.get(text(args, 1)?).and_then(Option::as_deref)),
        "hstore_slice_to_array" => {
            let wanted = array(args, 1)?;
            let items = wanted.items.iter().map(|k| optional(k.as_str().and_then(|k| h.get(k)?.as_deref()))).collect();
            Datum::Array(Box::new(Array { elem: oids::TEXT, dims: wanted.dims.clone(), items }))
        }
        "hstore_slice_to_hstore" => {
            let mut out = Hstore::default();
            for k in keys(args, 1)? {
                if let Some(v) = h.get(k) {
                    out.add(k.to_string(), v.clone());
                }
            }
            out.datum()
        }
        "hstore_exists" => Datum::Bool(has(&h, text(args, 1)?)),
        "hstore_exists_any" => Datum::Bool(keys(args, 1)?.iter().any(|k| has(&h, k))),
        "hstore_exists_all" => Datum::Bool(keys(args, 1)?.iter().all(|k| has(&h, k))),
        "hstore_defined" => Datum::Bool(defined(&h, text(args, 1)?)),
        "hstore_delete" => {
            let k = text(args, 1)?;
            h.0.remove(&(k.len(), k.to_string()));
            h.datum()
        }
        "hstore_delete_array" => {
            for k in keys(args, 1)? {
                h.0.remove(&(k.len(), k.to_string()));
            }
            h.datum()
        }
        "hstore_delete_hstore" => {
            let other = store(args, 1)?;
            h.0.retain(|(_, k), v| other.get(k) != Some(v));
            h.datum()
        }
        "hstore_concat" => {
            h.0.extend(store(args, 1)?.0);
            h.datum()
        }
        "hstore_contains" => Datum::Bool(contains(&h, &store(args, 1)?)),
        "hstore_contained" => Datum::Bool(contains(&store(args, 1)?, &h)),
        "hstore_eq" => Datum::Bool(h.0 == store(args, 1)?.0),
        "hstore_ne" => Datum::Bool(h.0 != store(args, 1)?.0),
        "hstore_akeys" => text_array(h.pairs().map(|(k, _)| Datum::text(k)).collect()),
        "hstore_avals" => text_array(h.pairs().map(|(_, v)| optional(v)).collect()),
        "hstore_skeys" => return Ok(Some(Output::Set(h.pairs().map(|(k, _)| Datum::text(k)).collect()))),
        "hstore_svals" => return Ok(Some(Output::Set(h.pairs().map(|(_, v)| optional(v)).collect()))),
        "hstore_each" => {
            let rows = h.pairs().map(|(k, v)| Datum::Record(vec![Datum::text(k), optional(v)])).collect();
            return Ok(Some(Output::Set(rows)));
        }
        "hstore_to_array" => text_array(h.pairs().flat_map(|(k, v)| [Datum::text(k), optional(v)]).collect()),
        "hstore_to_matrix" => {
            let items: Vec<Datum> = h.pairs().flat_map(|(k, v)| [Datum::text(k), optional(v)]).collect();
            let dims = if items.is_empty() { Vec::new() } else { vec![(items.len() as i32 / 2, 1), (2, 1)] };
            Datum::Array(Box::new(Array { elem: oids::TEXT, dims, items }))
        }
        "hstore_to_json" => Datum::Json(to_json(&h, false)),
        "hstore_to_json_loose" => Datum::Json(to_json(&h, true)),
        "hstore_to_jsonb" => Datum::Jsonb(json::parse::parse_jsonb(&to_json(&h, false))?),
        "hstore_to_jsonb_loose" => Datum::Jsonb(json::parse::parse_jsonb(&to_json(&h, true))?),
        _ => return Ok(None),
    };
    scalar(out)
}

#[cfg(test)]
mod tests {
    use super::Hstore;

    #[test]
    fn text_is_canonical() {
        let h = Hstore::parse(r#"bb=>1, a=>2, a=>3, c=>nUlL, e=>"NULL", "D d"=>"q\"\\","#).unwrap();
        assert_eq!(h.to_text(), r#""a"=>"2", "c"=>NULL, "e"=>"NULL", "bb"=>"1", "D d"=>"q\"\\""#);
    }

    #[test]
    fn syntax_errors() {
        for (input, message) in [
            ("a", "syntax error in hstore: unexpected end of string"),
            ("a=>1 b=>2", "syntax error in hstore, near \"b\" at position 5"),
            ("=>1", "syntax error in hstore, near \"=\" at position 0"),
            ("a=>1,,", "syntax error in hstore: unexpected end of string"),
        ] {
            assert_eq!(Hstore::parse(input).err().unwrap().message, message, "{input}");
        }
    }
}
