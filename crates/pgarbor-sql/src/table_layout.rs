//! Layout of `CREATE TABLE` element lists and `ALTER TABLE ... ADD` definitions (PG gram.y `TableElement`,
//! `columnDef`, `ConstraintElem`, `TableLikeClause`, `PartitionSpec`).
//!
//! sqlparser has no place for `LIKE source [INCLUDING|EXCLUDING ...]` between columns, `OF type`, column
//! `STORAGE` / `COMPRESSION`, the `WITH (...)` of a PRIMARY KEY or UNIQUE constraint, or partition key
//! operator classes, and it gives no position for column clauses. [`extract`] removes those clauses from the
//! tokens and records them, with the position of every element and clause, in a [`TableLayout`] that the
//! binder reads next to the AST (`Binder::table_layout`).
use pgarbor_common::{PgError, Result, SqlState};
use sqlparser::ast::{Ident, ObjectName, ObjectNamePart};
use sqlparser::keywords::Keyword;
use sqlparser::tokenizer::{Token, TokenWithSpan, Word};

use crate::diag;
use crate::parser_hier::PARTITION_COLUMN_MARKER;
use crate::source::SourceMap;

/// `INCLUDING` / `EXCLUDING` options of a LIKE clause (PG `TableLikeOption`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LikeOptions {
    pub comments: bool,
    pub compression: bool,
    pub constraints: bool,
    pub defaults: bool,
    pub generated: bool,
    pub identity: bool,
    pub indexes: bool,
    pub statistics: bool,
    pub storage: bool,
}

impl LikeOptions {
    /// PG `expandTableLikeClause`: these are copied after the new table exists.
    pub fn copied_later(&self) -> bool {
        self.defaults || self.generated || self.constraints || self.indexes || self.statistics
    }

    fn slot(&mut self, word: &str) -> Option<&mut bool> {
        Some(match word {
            "COMMENTS" => &mut self.comments,
            "COMPRESSION" => &mut self.compression,
            "CONSTRAINTS" => &mut self.constraints,
            "DEFAULTS" => &mut self.defaults,
            "GENERATED" => &mut self.generated,
            "IDENTITY" => &mut self.identity,
            "INDEXES" => &mut self.indexes,
            "STATISTICS" => &mut self.statistics,
            "STORAGE" => &mut self.storage,
            _ => return None,
        })
    }

    fn all(on: bool) -> LikeOptions {
        LikeOptions {
            comments: on,
            compression: on,
            constraints: on,
            defaults: on,
            generated: on,
            identity: on,
            indexes: on,
            statistics: on,
            storage: on,
        }
    }
}

/// `LIKE source [INCLUDING ...]` in a column list.
#[derive(Clone, Debug, PartialEq)]
pub struct LikeClause {
    pub source: ObjectName,
    /// Position of the source name.
    pub pos: u32,
    pub options: LikeOptions,
    /// Number of column definitions written before the clause.
    pub columns_before: usize,
}

/// The attributes written after a constraint that sqlparser has no place for (gram.y
/// `ConstraintAttributeSpec`, `opt_no_inherit`). They are taken out of the statement.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ConstraintAttrs {
    pub no_inherit: bool,
    pub not_valid: bool,
    /// `ENFORCED` / `NOT ENFORCED` of a CHECK constraint.
    pub enforced: Option<bool>,
}

/// A clause of a column definition, or the constraint of a table element.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Clause {
    /// Position of its first keyword (`CONSTRAINT` when named), PG's `Constraint.location`.
    pub pos: u32,
    /// Position of the constraint keyword after `CONSTRAINT name` (`PRIMARY`, `UNIQUE`, ...). Only table
    /// constraints set it; PG reports some errors there, and not at `pos`.
    pub body_pos: u32,
    /// `WITH (name = value, ...)` of a PRIMARY KEY or UNIQUE constraint, as `name=value`.
    pub index_options: Vec<String>,
    /// `USING INDEX TABLESPACE name` of a constraint with an index.
    pub index_tablespace: Option<String>,
    pub attrs: ConstraintAttrs,
}

/// One column definition or table constraint.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TableElement {
    pub is_column: bool,
    pub pos: u32,
    /// Position of the column's type name.
    pub type_pos: Option<u32>,
    /// `STORAGE x` / `COMPRESSION x`, folded.
    pub storage: Option<String>,
    pub compression: Option<String>,
    /// Column clauses in written order (one per sqlparser column option); one entry for a constraint.
    pub clauses: Vec<Clause>,
}

/// One item of `PARTITION BY strategy (...)`.
#[derive(Clone, Debug, PartialEq)]
pub struct PartitionItem {
    pub pos: u32,
    pub opclass: Option<ObjectName>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct TableLayout {
    /// Columns and constraints in written order, LIKE clauses left out.
    pub elements: Vec<TableElement>,
    pub likes: Vec<LikeClause>,
    /// `OF type_name` with its position.
    pub of_type: Option<(ObjectName, u32)>,
    pub strategy_pos: Option<u32>,
    pub partition_items: Vec<PartitionItem>,
    /// The clauses of CREATE FOREIGN TABLE.
    pub foreign: Option<crate::foreign_table::ForeignClause>,
}

impl TableLayout {
    /// Layout of the `i`-th column definition.
    pub fn column(&self, i: usize) -> Option<&TableElement> {
        self.elements.iter().filter(|e| e.is_column).nth(i)
    }

    /// Layout of the `i`-th table constraint.
    pub fn constraint(&self, i: usize) -> Option<&TableElement> {
        self.elements.iter().filter(|e| !e.is_column).nth(i)
    }
}

/// Token cursor over the significant tokens of a statement.
struct Cur<'a> {
    toks: &'a [TokenWithSpan],
    sig: Vec<usize>,
    src: &'a SourceMap,
    remove: Vec<bool>,
}

impl Cur<'_> {
    fn tok(&self, k: usize) -> Option<&Token> {
        self.sig.get(k).map(|&i| &self.toks[i].token)
    }
    fn word(&self, k: usize) -> Option<String> {
        match self.tok(k)? {
            Token::Word(w) if w.quote_style.is_none() => Some(w.value.to_ascii_uppercase()),
            _ => None,
        }
    }
    fn is(&self, k: usize, want: &str) -> bool {
        self.word(k).as_deref() == Some(want)
    }
    fn pos(&self, k: usize) -> u32 {
        self.sig.get(k).and_then(|&i| self.src.char_pos(self.toks[i].span.start)).unwrap_or_else(|| self.src.end_pos())
    }
    fn drop_range(&mut self, from: usize, to: usize) {
        for k in from..to {
            if let Some(&i) = self.sig.get(k) {
                self.remove[i] = true;
            }
        }
    }
    /// 42601 at token `k` (or at the end of the statement).
    fn syntax_error(&self, k: usize) -> pgarbor_common::PgError {
        match self.sig.get(k) {
            Some(&i) if !matches!(self.toks[i].token, Token::EOF) => {
                let start = self.src.byte_offset(self.toks[i].span.start).unwrap_or(0);
                let end = self.src.byte_offset(self.toks[i].span.end).unwrap_or(start);
                diag::syntax_error_near(self.src.slice(start, end), Some(self.pos(k)))
            }
            _ => diag::syntax_error_eof(self.src.end_pos()),
        }
    }
    /// The `word [. word]*` name at `k` and the index after it.
    fn name(&self, mut k: usize) -> Option<(ObjectName, usize)> {
        let ident = |k: usize| match (self.tok(k), self.sig.get(k)) {
            (Some(Token::Word(w)), Some(&i)) => Some(ObjectNamePart::Identifier(Ident {
                value: w.value.clone(),
                quote_style: w.quote_style,
                span: self.toks[i].span,
            })),
            _ => None,
        };
        let mut parts = vec![ident(k)?];
        k += 1;
        while matches!(self.tok(k), Some(Token::Period)) {
            parts.push(ident(k + 1)?);
            k += 2;
        }
        Some((ObjectName(parts), k))
    }
    /// The index after the parenthesis that closes the one at `open`.
    fn after_group(&self, open: usize) -> usize {
        let mut depth = 0usize;
        for k in open..self.sig.len() {
            match self.tok(k) {
                Some(Token::LParen | Token::LBracket) => depth += 1,
                Some(Token::RParen | Token::RBracket) => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return k + 1;
                    }
                }
                _ => {}
            }
        }
        self.sig.len()
    }
    /// End of the element starting at `k`: the next `,` or closing parenthesis outside parentheses.
    fn element_end(&self, mut k: usize) -> usize {
        while k < self.sig.len() {
            match self.tok(k) {
                Some(Token::LParen | Token::LBracket) => k = self.after_group(k),
                Some(Token::Comma | Token::RParen | Token::EOF) => break,
                _ => k += 1,
            }
        }
        k
    }
}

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

fn starts_constraint(c: &Cur, k: usize) -> bool {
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

fn constraint_element(c: &mut Cur, start: usize, end: usize) -> Result<TableElement> {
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
fn column_element(c: &mut Cur, start: usize, end: usize, typed: bool) -> Result<TableElement> {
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
fn like_clause(c: &Cur, start: usize, end: usize, columns_before: usize) -> Result<LikeClause> {
    if let Some(Token::Word(w)) = c.tok(start + 1) {
        if w.quote_style.is_none() && crate::strict_check::NON_COLID_KEYWORDS.contains(&w.value.to_ascii_lowercase().as_str()) {
            return Err(c.syntax_error(start + 1));
        }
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

/// Reads `CREATE TABLE` and `ALTER TABLE` statements (module docs); other statements are returned
/// unchanged with no layout.
pub(crate) fn extract(toks: Vec<TokenWithSpan>, src: &SourceMap) -> Result<(Vec<TokenWithSpan>, Option<TableLayout>)> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let remove = vec![false; toks.len()];
    let mut c = Cur { toks: &toks, sig, src, remove };
    let mut layout = TableLayout::default();
    // Tokens to insert before a token index.
    let mut insert: Vec<(usize, Vec<Token>)> = Vec::new();
    // `[from, to)` token range to move in front of the token index `before`.
    let mut moved: Option<(usize, usize, usize)> = None;
    if c.is(0, "ALTER") && c.is(1, "TABLE") {
        alter_layout(&mut c, &mut layout)?;
    } else if c.is(0, "CREATE") {
        let mut k = 1;
        while matches!(c.word(k).as_deref(), Some("GLOBAL" | "LOCAL" | "TEMP" | "TEMPORARY" | "UNLOGGED")) {
            k += 1;
        }
        if !c.is(k, "TABLE") {
            return Ok((toks, None));
        }
        k += 1;
        if c.is(k, "IF") && c.is(k + 1, "NOT") && c.is(k + 2, "EXISTS") {
            k += 3;
        }
        let Some((_, next)) = c.name(k) else { return Ok((toks, None)) };
        create_layout(&mut c, next, &mut layout, &mut insert, &mut moved)?;
    } else {
        return Ok((toks, None));
    }
    let Cur { remove, .. } = c;
    if insert.is_empty() && moved.is_none() && !remove.contains(&true) {
        return Ok((toks, Some(layout)));
    }
    let mut out: Vec<TokenWithSpan> = Vec::with_capacity(toks.len());
    for (i, t) in toks.iter().enumerate() {
        for (_, added) in insert.iter().filter(|(at, _)| *at == i) {
            out.extend(added.iter().map(|a| TokenWithSpan::new(a.clone(), t.span)));
        }
        if let Some((from, to, before)) = moved {
            if i == before {
                out.extend(toks[from..to].iter().cloned());
                out.push(TokenWithSpan::new(Token::Whitespace(sqlparser::tokenizer::Whitespace::Space), t.span));
            }
            if (from..to).contains(&i) {
                continue;
            }
        }
        if !remove[i] {
            out.push(t.clone());
        }
    }
    Ok((out, Some(layout)))
}

fn create_layout(
    c: &mut Cur,
    mut k: usize,
    layout: &mut TableLayout,
    insert: &mut Vec<(usize, Vec<Token>)>,
    moved: &mut Option<(usize, usize, usize)>,
) -> Result<()> {
    let mut typed = true;
    if c.is(k, "OF") {
        let (name, next) = c.name(k + 1).ok_or_else(|| c.syntax_error(k + 1))?;
        layout.of_type = Some((name, c.pos(k + 1)));
        c.drop_range(k, next);
        k = next;
        typed = false;
        if !matches!(c.tok(k), Some(Token::LParen)) {
            // sqlparser needs a column list; the columns come from the type.
            if let Some(&i) = c.sig.get(k) {
                insert.push((i, vec![Token::LParen, Token::RParen]));
            }
        }
    }
    if c.is(k, "PARTITION") && c.is(k + 1, "OF") {
        typed = false;
        match c.name(k + 2) {
            Some((_, next)) => k = next,
            None => return Ok(()),
        }
    }
    if matches!(c.tok(k), Some(Token::LParen)) {
        let list_end = c.after_group(k);
        if !typed && layout.of_type.is_some() && list_end == k + 2 {
            return Err(c.syntax_error(k + 1));
        }
        element_list(c, k + 1, typed, layout, insert)?;
        k = list_end;
    }
    // PARTITION BY can follow other clauses (`FOR VALUES ...`, `INHERITS (...)`).
    while k < c.sig.len() {
        if matches!(c.tok(k), Some(Token::LParen)) {
            k = c.after_group(k);
            continue;
        }
        if c.is(k, "AS") {
            break;
        }
        if c.is(k, "PARTITION") && c.is(k + 1, "BY") {
            let start = k;
            k = partition_layout(c, k + 2, layout)?;
            // sqlparser reads `WITH (...)` only in front of `PARTITION BY`.
            if c.is(k, "WITH") && matches!(c.tok(k + 1), Some(Token::LParen)) {
                let end = c.after_group(k + 1);
                *moved = Some((c.sig[k], c.sig[end - 1] + 1, c.sig[start]));
                k = end;
            }
            continue;
        }
        k += 1;
    }
    Ok(())
}

fn element_list(
    c: &mut Cur,
    mut k: usize,
    typed: bool,
    layout: &mut TableLayout,
    insert: &mut Vec<(usize, Vec<Token>)>,
) -> Result<()> {
    let first = k;
    let mut kept = 0usize;
    let mut columns = 0usize;
    // The comma after a kept element, dropped again when only LIKE clauses follow.
    let mut open_comma: Option<usize> = None;
    while k < c.sig.len() && !matches!(c.tok(k), Some(Token::RParen | Token::EOF)) {
        let end = c.element_end(k);
        if end == k {
            // An empty element: sqlparser reports the syntax error.
            return Ok(());
        }
        let has_comma = matches!(c.tok(end), Some(Token::Comma));
        if c.is(k, "LIKE") {
            if !typed {
                return Err(c.syntax_error(k));
            }
            let like = like_clause(c, k, end, columns)?;
            layout.likes.push(like);
            c.drop_range(k, end + usize::from(has_comma));
        } else {
            kept += 1;
            let element = if starts_constraint(c, k) {
                constraint_element(c, k, end)?
            } else {
                columns += 1;
                if !typed && layout.of_type.is_some() {
                    let mut at = k + 1;
                    if c.is(at, "WITH") && c.is(at + 1, "OPTIONS") {
                        c.drop_range(at, at + 2);
                        at += 2;
                    }
                    if let Some(&i) = c.sig.get(at) {
                        insert.push((i, vec![placeholder_type()]));
                    }
                }
                column_element(c, k, end, typed)?
            };
            layout.elements.push(element);
            open_comma = has_comma.then_some(end);
        }
        // The grammar has no trailing comma; check before the cleanup below could remove it.
        if has_comma && matches!(c.tok(end + 1), Some(Token::RParen)) {
            return Err(c.syntax_error(end + 1));
        }
        k = end + usize::from(has_comma);
    }
    if !layout.likes.is_empty() && kept > 0 {
        if let Some(comma) = open_comma {
            c.drop_range(comma, comma + 1);
        }
    }
    debug_assert!(first <= k);
    Ok(())
}

fn placeholder_type() -> Token {
    Token::Word(Word { value: PARTITION_COLUMN_MARKER.to_string(), quote_style: Some('"'), keyword: Keyword::NoKeyword })
}

/// `strategy (item, ...)` at `k`; returns the index after it.
fn partition_layout(c: &mut Cur, k: usize, layout: &mut TableLayout) -> Result<usize> {
    layout.strategy_pos = Some(c.pos(k));
    if !matches!(c.tok(k + 1), Some(Token::LParen)) {
        return Ok(k + 1);
    }
    let end = c.after_group(k + 1);
    let mut i = k + 2;
    while i + 1 < end {
        let stop = c.element_end(i);
        if stop == i {
            return Ok(end);
        }
        // The key: `( expr )`, a column, or a function call; then COLLATE and the operator class.
        let mut m = if matches!(c.tok(i), Some(Token::LParen)) {
            c.after_group(i)
        } else {
            match c.name(i) {
                Some((_, next)) if matches!(c.tok(next), Some(Token::LParen)) => c.after_group(next),
                Some((_, next)) => next,
                None => stop,
            }
        };
        if c.is(m, "COLLATE") {
            m = c.name(m + 1).map_or(m + 1, |(_, next)| next);
        }
        let mut opclass = None;
        if m < stop {
            if let Some((name, next)) = c.name(m) {
                if next == stop {
                    opclass = Some(name);
                    c.drop_range(m, stop);
                }
            }
        }
        layout.partition_items.push(PartitionItem { pos: c.pos(i), opclass });
        i = stop + 1;
    }
    Ok(end)
}

/// The definitions of `ALTER TABLE ... ADD ...` actions.
fn alter_layout(c: &mut Cur, layout: &mut TableLayout) -> Result<()> {
    let mut k = 2;
    if c.is(k, "IF") && c.is(k + 1, "EXISTS") {
        k += 2;
    }
    if c.is(k, "ONLY") {
        k += 1;
    }
    let Some((_, next)) = c.name(k) else { return Ok(()) };
    k = next;
    if matches!(c.tok(k), Some(Token::Mul)) {
        k += 1;
    }
    while k < c.sig.len() && !matches!(c.tok(k), Some(Token::EOF)) {
        let end = c.element_end(k);
        if c.is(k, "ADD") {
            let mut at = k + 1;
            let column_word = c.is(at, "COLUMN");
            if !column_word && starts_constraint(c, at) {
                let e = constraint_element(c, at, end)?;
                layout.elements.push(e);
            } else {
                at += usize::from(column_word);
                if c.is(at, "IF") && c.is(at + 1, "NOT") && c.is(at + 2, "EXISTS") {
                    at += 3;
                }
                if at < end {
                    let e = column_element(c, at, end, true)?;
                    layout.elements.push(e);
                }
            }
        }
        k = end + 1;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlparser::dialect::PostgreSqlDialect;
    use sqlparser::tokenizer::Tokenizer;

    #[test]
    fn index_tablespace_clause_is_taken_out_of_the_statement() {
        let (text, layout) = run("CREATE TABLE t (a int PRIMARY KEY USING INDEX TABLESPACE One, \
                                  UNIQUE (a) WITH (fillfactor = 70) USING INDEX TABLESPACE \"Two\")");
        assert!(!text.to_ascii_uppercase().contains("TABLESPACE"), "{text}");
        let named: Vec<_> = layout.elements.iter().flat_map(|e| &e.clauses).map(|c| c.index_tablespace.as_deref()).collect();
        assert_eq!(named, [Some("one"), Some("Two")]);
    }

    fn run(sql: &str) -> (String, TableLayout) {
        let toks = Tokenizer::new(&PostgreSqlDialect {}, sql).tokenize_with_location().expect("tokenizes");
        let (out, layout) = extract(toks, &SourceMap::new(sql)).expect("extracts");
        let text: String = out.iter().map(|t| t.token.to_string()).collect();
        (text.split_whitespace().collect::<Vec<_>>().join(" "), layout.expect("a table statement"))
    }

    #[test]
    fn like_clauses_leave_the_list_and_keep_their_place() {
        let (text, l) = run("CREATE TABLE t (a int, LIKE s.src INCLUDING ALL EXCLUDING DEFAULTS, b text, LIKE x)");
        assert_eq!(text, "CREATE TABLE t (a int, b text )");
        assert_eq!(l.likes.len(), 2);
        assert_eq!((l.likes[0].columns_before, l.likes[1].columns_before), (1, 2));
        assert!(l.likes[0].options.indexes && !l.likes[0].options.defaults);
        assert_eq!(l.likes[1].options, LikeOptions::default());
        assert_eq!(l.likes[0].pos, 29);
        let (text, _) = run("CREATE TABLE t (LIKE a, LIKE b)");
        assert_eq!(text, "CREATE TABLE t ( )");
    }

    #[test]
    fn clause_positions_match_the_column_options() {
        let (_, l) = run(
            "CREATE TABLE t (a int DEFAULT NULL NOT NULL CONSTRAINT u UNIQUE WITH (fillfactor = 70) \
             REFERENCES x ON DELETE SET NULL, b int GENERATED BY DEFAULT AS IDENTITY NULL)",
        );
        let a = l.column(0).expect("a");
        assert_eq!(a.type_pos, Some(19));
        assert_eq!(a.clauses.iter().map(|x| x.pos).collect::<Vec<_>>(), [23, 36, 45, 88]);
        assert_eq!(a.clauses[2].index_options, ["fillfactor=70"]);
        assert_eq!(l.column(1).expect("b").clauses.len(), 2);
    }

    #[test]
    fn typed_tables_and_partition_keys() {
        let (text, l) = run("CREATE TABLE t OF s.ty PARTITION BY RANGE (a, lower(b) COLLATE \"C\" text_ops) WITH (x = 1)");
        assert_eq!(text, "CREATE TABLE t ()WITH (x = 1) PARTITION BY RANGE (a, lower(b) COLLATE \"C\" )");
        assert_eq!(l.of_type.as_ref().map(|(n, p)| (n.to_string(), *p)), Some(("s.ty".to_string(), 19)));
        assert_eq!(l.partition_items.len(), 2);
        assert_eq!(l.partition_items[1].opclass.as_ref().map(|n| n.to_string()).as_deref(), Some("text_ops"));
    }

    #[test]
    fn unknown_like_option_is_a_syntax_error() {
        let sql = "CREATE TABLE t (LIKE a INCLUDING NOTHING)";
        let toks = Tokenizer::new(&PostgreSqlDialect {}, sql).tokenize_with_location().expect("tokenizes");
        let e = extract(toks, &SourceMap::new(sql)).expect_err("unknown option");
        assert_eq!((e.sqlstate.code(), e.position), ("42601", Some(34)));
    }
}
