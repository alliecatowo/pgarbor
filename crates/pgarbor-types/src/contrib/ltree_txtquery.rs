//! `ltxtquery` boolean label search parser, formatter, and matcher.

use super::{is_label_char, labels, syntax, Flags, Pattern, MAX_LABEL_CHARS};
use pgarbor_common::{stack, PgError, Result, SqlState};

#[derive(Clone, Debug, PartialEq)]
enum Search {
    Label(Pattern),
    Not(Box<Search>),
    /// The terms of a chain, left to right. A chain in the first place is merged into the one around it,
    /// so a flat chain of any length is one level of the tree.
    And(Vec<Search>),
    Or(Vec<Search>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Ltxtquery(Search);

struct SearchParser<'a> {
    rest: std::str::Chars<'a>,
    depth: usize,
    /// Bytes the operands read so far take in PostgreSQL's operand area.
    operand_bytes: usize,
}

impl SearchParser<'_> {
    /// Levels allowed where the stack cannot be measured (WebAssembly).
    const MAX_UNCHECKED_DEPTH: usize = 1000;

    fn peek(&self) -> Option<char> {
        self.rest.clone().next()
    }

    /// What may follow an operand: `&`, `|`, a closing parenthesis or the end.
    fn operator(&mut self) -> Result<Option<char>> {
        while self.peek() == Some(' ') {
            self.rest.next();
        }
        match self.peek() {
            Some(')') if self.depth == 0 => Err(syntax("syntax error")),
            None if self.depth > 0 => Err(syntax("syntax error")),
            c @ (None | Some('&' | '|' | ')')) => Ok(c),
            Some(_) => Err(syntax("syntax error")),
        }
    }

    fn any_of(&mut self) -> Result<Search> {
        let first = self.all_of()?;
        if self.operator()? != Some('|') {
            return Ok(first);
        }
        let mut terms = match first {
            Search::Or(terms) => terms,
            other => vec![other],
        };
        while self.operator()? == Some('|') {
            self.rest.next();
            terms.push(self.all_of()?);
        }
        Ok(Search::Or(terms))
    }

    fn all_of(&mut self) -> Result<Search> {
        let first = self.operand(0)?;
        if self.operator()? != Some('&') {
            return Ok(first);
        }
        let mut terms = match first {
            Search::And(terms) => terms,
            other => vec![other],
        };
        while self.operator()? == Some('&') {
            self.rest.next();
            terms.push(self.operand(0)?);
        }
        Ok(Search::And(terms))
    }

    fn operand(&mut self, negations: usize) -> Result<Search> {
        while self.peek().is_some_and(char::is_whitespace) {
            self.rest.next();
        }
        // Only the stack limits the nesting. A value is stored as its text, which parenthesises a long
        // OR chain once per term, and matching parses that text again.
        if cfg!(target_family = "wasm") && self.depth + negations > Self::MAX_UNCHECKED_DEPTH {
            return Err(stack::depth_error());
        }
        stack::check()?;
        match self.peek() {
            Some('!') => {
                self.rest.next();
                Ok(Search::Not(Box::new(self.operand(negations + 1)?)))
            }
            Some('(') => {
                self.rest.next();
                self.depth += 1;
                let inner = self.any_of()?;
                // `operator` accepted nothing but the closing parenthesis here.
                self.rest.next();
                self.depth -= 1;
                Ok(inner)
            }
            Some(c) if is_label_char(c) => self.label(),
            _ => Err(syntax("operand syntax error")),
        }
    }

    fn label(&mut self) -> Result<Search> {
        let mut out = Pattern { label: String::new(), flags: Flags::default() };
        while let Some(c) = self.peek() {
            if is_label_char(c) {
                if out.flags.any() {
                    return Err(syntax("modifiers syntax error"));
                }
                out.label.push(c);
            } else if !out.flags.set(c) {
                break;
            }
            self.rest.next();
        }
        if out.label.chars().count() > MAX_LABEL_CHARS {
            return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "operand is too long"));
        }
        // PostgreSQL addresses each operand with 16 bits.
        if self.operand_bytes >= usize::from(u16::MAX) {
            return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "value is too big"));
        }
        self.operand_bytes += out.label.len() + 1;
        Ok(Search::Label(out))
    }
}

impl Search {
    fn matches(&self, labels: &[&str]) -> bool {
        match self {
            Search::Label(p) => labels.iter().any(|l| p.matches(l)),
            Search::Not(s) => !s.matches(labels),
            Search::And(terms) => terms.iter().all(|t| t.matches(labels)),
            Search::Or(terms) => terms.iter().any(|t| t.matches(labels)),
        }
    }

    /// `bare`: an OR needs no parentheses here.
    fn write(&self, out: &mut String, bare: bool) {
        match self {
            Search::Label(p) => p.write(out),
            Search::Not(s) => {
                out.push('!');
                let operator = !matches!(**s, Search::Label(_));
                if operator {
                    out.push_str("( ");
                }
                s.write(out, operator);
                if operator {
                    out.push_str(" )");
                }
            }
            Search::And(terms) => {
                for (i, term) in terms.iter().enumerate() {
                    if i > 0 {
                        out.push_str(" & ");
                    }
                    term.write(out, false);
                }
            }
            // As PostgreSQL prints its left-deep tree: each `|` but a bare outermost one has parentheses.
            Search::Or(terms) => {
                let pairs = terms.len().saturating_sub(1);
                for _ in 0..pairs - usize::from(bare && pairs > 0) {
                    out.push_str("( ");
                }
                for (i, term) in terms.iter().enumerate() {
                    if i > 0 {
                        out.push_str(" | ");
                    }
                    term.write(out, false);
                    if i > 0 && !(bare && i == pairs) {
                        out.push_str(" )");
                    }
                }
            }
        }
    }
}

impl Ltxtquery {
    pub fn parse(s: &str) -> Result<Ltxtquery> {
        let mut parser = SearchParser { rest: s.chars(), depth: 0, operand_bytes: 0 };
        parser.any_of().map(Ltxtquery)
    }

    pub fn to_text(&self) -> String {
        let mut out = String::new();
        self.0.write(&mut out, true);
        out
    }

    pub(super) fn matches(&self, path: &str) -> bool {
        self.0.matches(&labels(path))
    }
}
