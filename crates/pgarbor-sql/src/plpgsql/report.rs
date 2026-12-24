//! Where an error in a routine's body is reported.
use pgarbor_common::PgError;

use super::PlParseError;

impl PlParseError {
    /// The error for the user. `query` is the statement that contains the body, if this is that statement: a
    /// cursor position is then moved into it (PG `function_parse_error_transpose`). Else it stays one in the body.
    pub fn report(self, body: &str, routine: &str, query: Option<&str>) -> PgError {
        let mut e = self.error;
        e.position = None;
        if let Some(offset) = self.offset {
            let cursor = body.get(..offset).unwrap_or(body).chars().count() + 1;
            if let Some(p) = query.and_then(|q| transpose_position(body, q, cursor)) {
                return e.with_position(p as u32);
            }
            e.internal_position = Some(cursor as u32);
            e.internal_query = Some(body.to_string());
            if query.is_some() {
                return e;
            }
        }
        e.with_context_line(format!("compilation of PL/pgSQL function \"{routine}\" near line {}", self.line))
    }
}

/// PG `match_prosrc_to_query`: the 1-based character position in `query` of character `cursor` of
/// `prosrc`, when `prosrc` occurs exactly once in `query` as a dollar-quoted or single-quoted literal.
fn transpose_position(prosrc: &str, query: &str, cursor: usize) -> Option<usize> {
    let q = query.as_bytes();
    let p = prosrc.as_bytes();
    let mut matchpos: Option<usize> = None;
    if q.len() < p.len() {
        return None;
    }
    for cur in 0..(q.len() - p.len()) {
        if q[cur] == b'$' && q.get(cur + 1..cur + 1 + p.len()) == Some(p) && q.get(cur + 1 + p.len()) == Some(&b'$') {
            if matchpos.is_some() {
                return None;
            }
            let chars_before = query.get(..cur + 1).map(|s| s.chars().count())?;
            matchpos = Some(chars_before + cursor);
        } else if q[cur] == b'\'' {
            if let Some(newcp) = match_literal(prosrc, &query[cur + 1..], cursor) {
                if matchpos.is_some() {
                    return None;
                }
                let chars_before = query.get(..cur + 1).map(|s| s.chars().count())?;
                matchpos = Some(chars_before + newcp);
            }
        }
    }
    matchpos.filter(|m| *m > 0)
}

/// PG `match_prosrc_to_literal`.
fn match_literal(prosrc: &str, literal: &str, cursor: usize) -> Option<usize> {
    let lit = literal.as_bytes();
    let mut li = 0usize;
    let mut newcp = cursor as i64;
    let mut cursorpos = cursor as i64;
    for ch in prosrc.chars() {
        cursorpos -= 1;
        if lit.get(li) == Some(&b'\\') {
            li += 1;
            if cursorpos > 0 {
                newcp += 1;
            }
        } else if lit.get(li) == Some(&b'\'') {
            if lit.get(li + 1) != Some(&b'\'') {
                return None;
            }
            li += 1;
            if cursorpos > 0 {
                newcp += 1;
            }
        }
        let mut buf = [0u8; 4];
        let enc = ch.encode_utf8(&mut buf).as_bytes();
        if lit.get(li..li + enc.len()) != Some(enc) {
            return None;
        }
        li += enc.len();
    }
    if lit.get(li) == Some(&b'\'') && lit.get(li + 1) != Some(&b'\'') {
        return Some(newcp.max(0) as usize);
    }
    None
}
