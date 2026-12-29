//! Column, constraint, and `LIKE` clause extraction for [`super::TableLayout`].
use pgarbor_common::{PgError, Result, SqlState};
use sqlparser::tokenizer::Token;

use super::{Clause, ConstraintAttrs, Cur, LikeClause, LikeOptions, TableElement};
use crate::diag;

fn is_operator(t: Option<&Token>) -> bool {
    !matches!(t, None | Some(Token::Word(_) | Token::Number(..) | Token::SingleQuotedString(_) | Token::RParen | Token::RBracket))
}

/// `( name [= value], ... )` at `open` as `name=value` texts.
fn definition_list(c: &Cur, open: usize) -> Result<Vec<String>> {
    let after = c.after_group(open);
    let close = after.saturating_sub(1);
    // gram.y `definition` needs at least one element.
    if !matches!(c.tok(close), Some(Token::RParen)) || close == open + 1 {
        return Err(c.syntax_error(close));
    }
    let mut out = Vec::new();
    let mut k = open + 1;
    while k < close {
        let mut text = match c.tok(k) {
            Some(Token::Word(w)) if w.quote_style.is_none() => w.value.to_lowercase(),
            Some(Token::Word(w)) => w.value.clone(),
            _ => return Err(c.syntax_error(k)),
        };
        k += 1;
        if matches!(c.tok(k), Some(Token::Eq)) {
            k += 1;
            text.push('=');
            if let Some(sign @ (Token::Minus | Token::Plus)) = c.tok(k) {
                if matches!(sign, Token::Minus) {
                    text.push('-');
                }
                k += 1;
            }
            match c.tok(k) {
                Some(Token::Number(n, _)) => text.push_str(n),
                Some(Token::SingleQuotedString(s)) => text.push_str(s),
                Some(Token::Word(w)) if w.quote_style.is_none() => text.push_str(&w.value.to_lowercase()),
                Some(Token::Word(w)) => text.push_str(&w.value),
                _ => return Err(c.syntax_error(k)),
            }
            k += 1;
        }
        out.push(text);
        if k < close {
            if !matches!(c.tok(k), Some(Token::Comma)) || k + 1 == close {
                return Err(c.syntax_error(if k + 1 == close { close } else { k }));
            }
            k += 1;
        }
    }
    Ok(out)
}

/// The `WITH (...)` and `USING INDEX TABLESPACE name` that can follow the key of the PRIMARY KEY / UNIQUE
/// constraint starting at `k`.
fn constraint_with(c: &mut Cur, mut k: usize, end: usize) -> Result<(Vec<String>, Option<String>)> {
    k += if c.is(k, "PRIMARY") { 2 } else { 1 };
    while matches!(c.word(k).as_deref(), Some("NULLS" | "NOT" | "DISTINCT")) {
        k += 1;
    }
    if matches!(c.tok(k), Some(Token::LParen)) {
        k = c.after_group(k);
    }
    if c.is(k, "INCLUDE") && matches!(c.tok(k + 1), Some(Token::LParen)) {
        k = c.after_group(k + 1);
    }
    let mut options = Vec::new();
    if k < end && c.is(k, "WITH") && matches!(c.tok(k + 1), Some(Token::LParen)) {
        options = definition_list(c, k + 1)?;
        let after = c.after_group(k + 1);
        c.drop_range(k, after);
        k = after;
    }
    Ok((options, index_tablespace(c, k, end)?))
}

/// `USING INDEX TABLESPACE name` at `k`: the name. The clause is taken out of the statement.
fn index_tablespace(c: &mut Cur, k: usize, end: usize) -> Result<Option<String>> {
    if !(k + 3 < end && c.is(k, "USING") && c.is(k + 1, "INDEX") && c.is(k + 2, "TABLESPACE")) {
        return Ok(None);
    }
    let name = match c.tok(k + 3) {
        Some(Token::Word(w)) if w.quote_style.is_some() => w.value.clone(),
        Some(Token::Word(w)) => w.value.to_ascii_lowercase(),
        _ => return Err(c.syntax_error(k + 3)),
    };
    c.drop_range(k, k + 4);
    Ok(Some(name))
}

pub(super) fn starts_constraint(c: &Cur, k: usize) -> bool {
    match c.word(k).as_deref() {
        Some("CONSTRAINT" | "CHECK" | "UNIQUE" | "PRIMARY" | "FOREIGN") => true,
        Some("EXCLUDE") => c.is(k + 1, "USING") || matches!(c.tok(k + 1), Some(Token::LParen)),
        // A named or unnamed `NOT NULL column` table constraint.
        Some("NOT") => c.is(k + 1, "NULL"),
        _ => false,
    }
}

/// One attribute of a constraint (gram.y `ConstraintAttributeElem`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Attr {
    Deferrable(bool),
    InitiallyDeferred(bool),
    Enforced(bool),
    NotValid,
    NoInherit,
}

/// The attribute at `k` and the index after it.
fn attribute(c: &Cur, k: usize) -> Option<(Attr, usize)> {
    let second = c.word(k + 1);
    Some(match (c.word(k)?.as_str(), second.as_deref()) {
        ("DEFERRABLE", _) => (Attr::Deferrable(true), k + 1),
        ("NOT", Some("DEFERRABLE")) => (Attr::Deferrable(false), k + 2),
        ("INITIALLY", Some("DEFERRED")) => (Attr::InitiallyDeferred(true), k + 2),
        ("INITIALLY", Some("IMMEDIATE")) => (Attr::InitiallyDeferred(false), k + 2),
        ("ENFORCED", _) => (Attr::Enforced(true), k + 1),
        ("NOT", Some("ENFORCED")) => (Attr::Enforced(false), k + 2),
        ("NOT", Some("VALID")) => (Attr::NotValid, k + 2),
        ("NO", Some("INHERIT")) => (Attr::NoInherit, k + 2),
        _ => return None,
    })
}

/// The attributes of a table constraint in `[from, end)` (gram.y `ConstraintAttributeSpec` and
/// `processCASbits`). A CHECK or NOT NULL constraint loses them all; the attributes other constraints take
/// stay for sqlparser, once each.
fn table_constraint_attrs(c: &mut Cur, from: usize, end: usize, kind: &str) -> Result<ConstraintAttrs> {
    let mut attrs = ConstraintAttrs::default();
    let mut seen: Vec<Attr> = Vec::new();
    let checked = matches!(kind, "CHECK" | "NOT NULL");
    let mut k = from;
    while k < end {
        let Some((attr, next)) = attribute(c, k) else { return Err(c.syntax_error(k)) };
        let syntax = |c: &Cur, m: &str| Err(PgError::syntax(m, Some(c.pos(k))));
        let with = |a: Attr| a == attr || seen.contains(&a);
        if with(Attr::Deferrable(false)) && with(Attr::InitiallyDeferred(true)) {
            return syntax(c, "constraint declared INITIALLY DEFERRED must be DEFERRABLE");
        }
        let both = |f: fn(bool) -> Attr| with(f(true)) && with(f(false));
        if both(Attr::Deferrable) || both(Attr::InitiallyDeferred) || both(Attr::Enforced) {
            return syntax(c, "conflicting constraint properties");
        }
        if checked || seen.contains(&attr) || attr == Attr::NotValid {
            c.drop_range(k, next);
        }
        seen.push(attr);
        k = next;
    }
    let refused = |c: &Cur, what: &str| {
        Err(diag::with_position(
            PgError::new(SqlState::FEATURE_NOT_SUPPORTED, format!("{kind} constraints cannot be marked {what}")),
            Some(c.pos(from)),
        ))
    };
    if checked && (seen.contains(&Attr::Deferrable(true)) || seen.contains(&Attr::InitiallyDeferred(true))) {
        return refused(c, "DEFERRABLE");
    }
    if seen.contains(&Attr::NotValid) {
        if !checked && kind != "FOREIGN KEY" {
            return refused(c, "NOT VALID");
        }
        attrs.not_valid = true;
    }
    if seen.contains(&Attr::NoInherit) {
        if !checked {
            return refused(c, "NO INHERIT");
        }
        attrs.no_inherit = true;
    }
    for (attr, enforced, what) in
        [(Attr::Enforced(false), false, "NOT ENFORCED"), (Attr::Enforced(true), true, "ENFORCED")]
    {
        if seen.contains(&attr) {
            if !matches!(kind, "CHECK" | "FOREIGN KEY") {
                return refused(c, what);
            }
            attrs.enforced = Some(enforced);
        }
    }
    Ok(attrs)
}

/// Where the attributes of the table constraint whose element starts at `body` begin, and its name in
/// messages. `None` for a constraint sqlparser shall reject.
fn attributes_start(c: &Cur, body: usize, end: usize) -> Option<(usize, &'static str)> {
    let open = |k: usize| matches!(c.tok(k), Some(Token::LParen));
    // Attributes end the element: they start at the first token from which nothing else follows.
    let tail = |mut k: usize| {
        while k < end {
            let mut at = k;
            while let Some((_, next)) = attribute(c, at).filter(|(_, next)| *next <= end) {
                at = next;
            }
            if at == end {
                break;
            }
            k = if open(k) { c.after_group(k) } else { k + 1 };
        }
        k
    };
    // `USING INDEX name` instead of a column list.
    let key = |k: usize| if c.is(k, "USING") && c.is(k + 1, "INDEX") { tail(k + 3) } else { tail(k + 1) };
    Some(match c.word(body)?.as_str() {
        "CHECK" if open(body + 1) => (c.after_group(body + 1), "CHECK"),
        "NOT" => (body + 3, "NOT NULL"),
        "PRIMARY" => (key(body + 2), "PRIMARY KEY"),
        "UNIQUE" => (key(body + 1), "UNIQUE"),
        "EXCLUDE" => (tail(body + 1), "EXCLUDE"),
        "FOREIGN" => {
            let references = (body..end).find(|k| c.is(*k, "REFERENCES"))?;
            (tail(c.name(references + 1)?.1), "FOREIGN KEY")
        }
        _ => return None,
    })
}

/// Follows the attributes of column constraints (PG `transformConstraintAttrs`).
#[derive(Default)]
struct ColumnAttrs {
    /// The first word of the constraint the next attribute belongs to.
    constraint: Option<String>,
    deferrable: Option<bool>,
    initially: Option<bool>,
    enforced: Option<bool>,
}

impl ColumnAttrs {
    fn add(&mut self, c: &Cur, k: usize, attr: Attr) -> Result<()> {
        let error = |m: String| Err(PgError::syntax(m, Some(c.pos(k))));
        let on = self.constraint.as_deref();
        let (slot, value, what, all) = match attr {
            Attr::Deferrable(on) => (
                &mut self.deferrable,
                on,
                if on { "DEFERRABLE" } else { "NOT DEFERRABLE" },
                "DEFERRABLE/NOT DEFERRABLE",
            ),
            Attr::InitiallyDeferred(on) => (
                &mut self.initially,
                on,
                if on { "INITIALLY DEFERRED" } else { "INITIALLY IMMEDIATE" },
                "INITIALLY IMMEDIATE/DEFERRED",
            ),
            Attr::Enforced(on) => (
                &mut self.enforced,
                on,
                if on { "ENFORCED" } else { "NOT ENFORCED" },
                "ENFORCED/NOT ENFORCED",
            ),
            Attr::NotValid | Attr::NoInherit => return Err(c.syntax_error(k)),
        };
        let fits = match attr {
            Attr::Enforced(_) => matches!(on, Some("CHECK" | "REFERENCES")),
            _ => matches!(on, Some("PRIMARY" | "UNIQUE" | "REFERENCES")),
        };
        if !fits {
            return error(format!("misplaced {what} clause"));
        }
        if slot.is_some() {
            return error(format!("multiple {all} clauses not allowed"));
        }
        *slot = Some(value);
        if self.initially == Some(true) && self.deferrable == Some(false) {
            return error("constraint declared INITIALLY DEFERRED must be DEFERRABLE".into());
        }
        Ok(())
    }
}

pub(super) fn constraint_element(c: &mut Cur, start: usize, end: usize) -> Result<TableElement> {
    let pos = c.pos(start);
    let body = if c.is(start, "CONSTRAINT") { start + 2 } else { start };
    let (index_options, mut tablespace) =
        if c.is(body, "PRIMARY") || c.is(body, "UNIQUE") { constraint_with(c, body, end)? } else { (Vec::new(), None) };
    if c.is(body, "EXCLUDE") {
        // The clause follows the element list and its `WITH (..)`; the `WHERE (..)` comes after it.
        let mut k = body + 1;
        while k < end {
            if matches!(c.tok(k), Some(Token::LParen)) {
                k = c.after_group(k);
                continue;
            }
            tablespace = tablespace.or(index_tablespace(c, k, end)?);
            k += 1;
        }
    }
    let attrs = match attributes_start(c, body, end) {
        Some((from, kind)) => table_constraint_attrs(c, from, end, kind)?,
        None => ConstraintAttrs::default(),
    };
    let clause = Clause { pos, body_pos: c.pos(body), index_options, index_tablespace: tablespace, attrs };
    Ok(TableElement { is_column: false, pos, clauses: vec![clause], ..TableElement::default() })
}

/// The column definition in `[start, end)`; `typed` when the column has a type name (not for the
/// entries of `PARTITION OF` and `OF type`).
pub(super) fn column_element(c: &mut Cur, start: usize, end: usize, typed: bool) -> Result<TableElement> {
    let mut e = TableElement { is_column: true, pos: c.pos(start), ..TableElement::default() };
    let mut k = start + 1;
    if typed && k < end {
        e.type_pos = Some(c.pos(k));
        k = c.name(k).map_or(k + 1, |(_, after)| after);
    }
    let mut named = false;
    let mut attrs = ColumnAttrs::default();
    while k < end {
        if matches!(c.tok(k), Some(Token::LParen | Token::LBracket)) {
            k = c.after_group(k);
            continue;
        }
        if let Some((attr, next)) = attribute(c, k).filter(|_| !e.clauses.is_empty() && !named) {
            // `CHECK (..) NO INHERIT` belongs to the constraint and is read by sqlparser.
            if attr != Attr::NoInherit || !matches!(c.tok(k - 1), Some(Token::RParen)) {
                attrs.add(c, k, attr)?;
            }
            if let (Attr::Enforced(on), Some("CHECK")) = (attr, attrs.constraint.as_deref()) {
                c.drop_range(k, next);
                if let Some(last) = e.clauses.last_mut() {
                    last.attrs.enforced = Some(on);
                }
            }
            k = next;
            continue;
        }
        let word = c.word(k);
        let prev = c.word(k - 1);
        let prev = prev.as_deref();
        let begins = match word.as_deref() {
            Some("STORAGE") if typed && e.clauses.is_empty() && !named && k + 1 < end => {
                if e.storage.is_some() {
                    return Err(c.syntax_error(k));
                }
                e.storage = Some(option_word(c, k + 1)?);
                c.drop_range(k, k + 2);
                k += 2;
                continue;
            }
            Some("COMPRESSION") if typed && e.clauses.is_empty() && !named && k + 1 < end => {
                if e.compression.is_some() {
                    return Err(c.syntax_error(k));
                }
                e.compression = Some(option_word(c, k + 1)?);
                c.drop_range(k, k + 2);
                k += 2;
                continue;
            }
            Some("CONSTRAINT") => {
                e.clauses.push(Clause { pos: c.pos(k), ..Clause::default() });
                named = true;
                k += 2;
                continue;
            }
            Some("NOT") => c.is(k + 1, "NULL"),
            Some("NULL") => {
                !matches!(prev, Some("NOT" | "SET" | "DEFAULT")) && !is_operator(c.tok(k - 1))
            }
            Some("DEFAULT") => !matches!(prev, Some("BY" | "SET")),
            Some("GENERATED" | "PRIMARY" | "UNIQUE" | "CHECK" | "REFERENCES" | "COLLATE") => true,
            _ => false,
        };
        if begins {
            if !named {
                e.clauses.push(Clause { pos: c.pos(k), ..Clause::default() });
            }
            named = false;
            if word.as_deref() != Some("COLLATE") {
                attrs = ColumnAttrs { constraint: word.clone(), ..ColumnAttrs::default() };
            }
            if word.as_deref() == Some("NOT") {
                // The clause itself: `NOT NULL [NO INHERIT]`.
                k += 2;
                if c.is(k, "NO") && c.is(k + 1, "INHERIT") {
                    c.drop_range(k, k + 2);
                    k += 2;
                    if let Some(last) = e.clauses.last_mut() {
                        last.attrs.no_inherit = true;
                    }
                }
                continue;
            }
            if matches!(word.as_deref(), Some("PRIMARY" | "UNIQUE")) {
                let (options, tablespace) = constraint_with(c, k, end)?;
                if let Some(last) = e.clauses.last_mut() {
                    last.index_options = options;
                    last.index_tablespace = tablespace;
                }
            }
        }
        k += 1;
    }
    Ok(e)
}

fn option_word(c: &Cur, k: usize) -> Result<String> {
    match c.tok(k) {
        Some(Token::Word(w)) if w.quote_style.is_none() => Ok(w.value.to_lowercase()),
        Some(Token::Word(w)) => Ok(w.value.clone()),
        _ => Err(c.syntax_error(k)),
    }
}

/// `LIKE name [INCLUDING|EXCLUDING option]...` at `start`.
pub(super) fn like_clause(c: &Cur, start: usize, end: usize, columns_before: usize) -> Result<LikeClause> {
    if let Some(Token::Word(w)) = c.tok(start + 1)
        && w.quote_style.is_none() && crate::strict_check::NON_COLID_KEYWORDS.contains(&w.value.to_ascii_lowercase().as_str()) {
            return Err(c.syntax_error(start + 1));
        }
    let (source, mut k) = c.name(start + 1).ok_or_else(|| c.syntax_error(start + 1))?;
    let mut options = LikeOptions::default();
    while k < end {
        let on = match c.word(k).as_deref() {
            Some("INCLUDING") => true,
            Some("EXCLUDING") => false,
            _ => return Err(c.syntax_error(k)),
        };
        match c.word(k + 1).as_deref() {
            Some("ALL") => options = LikeOptions::all(on),
            Some(w) => match options.slot(w) {
                Some(slot) => *slot = on,
                None => return Err(c.syntax_error(k + 1)),
            },
            None => return Err(c.syntax_error(k + 1)),
        }
        k += 2;
    }
    Ok(LikeClause { source, pos: c.pos(start + 1), options, columns_before })
}
