use super::{
    AssertKind, CharSet, Esc, Flavor, Node, PResult, E_BADBR, E_BADRPT, E_BRACE, E_ESCAPE,
    E_PAREN, E_SUBREG, E_TOOBIG,
};
use std::sync::Arc;

const DUPMAX: u32 = 255;

pub(super) struct Parser {
    pub(super) c: Vec<char>,
    pub(super) i: usize,
    pub(super) flavor: Flavor,
    pub(super) expanded: bool,
    pub(super) nopen: usize,
    pub(super) defined: Vec<bool>,
    /// Groups the parser is inside of.
    pub(super) depth: usize,
    pub(super) byte_order: Option<i32>,
}

/// PG 18.6 stops at this many nested groups, when its regex compiler has used `max_stack_depth`.
const MAX_GROUPS: usize = 6530;

impl Parser {
    fn peek(&self) -> Option<char> {
        self.c.get(self.i).copied()
    }
    fn peek_at(&self, k: usize) -> Option<char> {
        self.c.get(self.i + k).copied()
    }
    pub(super) fn eof(&self) -> bool {
        self.i >= self.c.len()
    }

    fn skip_ws(&mut self) {
        if !self.expanded || self.flavor == Flavor::Quote {
            return;
        }
        loop {
            while let Some(ch) = self.peek() {
                if matches!(ch, ' ' | '\t' | '\n' | '\x0b' | '\x0c' | '\r') {
                    self.i += 1;
                } else {
                    break;
                }
            }
            if self.peek() == Some('#') {
                while let Some(ch) = self.peek() {
                    if ch == '\n' {
                        break;
                    }
                    self.i += 1;
                }
            } else {
                break;
            }
        }
    }

    pub(super) fn parse_alt(&mut self, in_group: bool, look: bool) -> PResult<Node> {
        if self.flavor == Flavor::Quote {
            let rest: Vec<Node> = self.c[self.i..].iter().map(|&c| Node::Char(c)).collect();
            self.i = self.c.len();
            return Ok(match rest.len() {
                0 => Node::Empty,
                1 => rest.into_iter().next().unwrap_or(Node::Empty),
                _ => Node::Cat(rest),
            });
        }
        let mut alts: Vec<Node> = Vec::new();
        loop {
            let b = self.parse_branch(in_group, look)?;
            alts.push(b);
            self.skip_ws();
            if self.flavor != Flavor::Bre && self.peek() == Some('|') {
                self.i += 1;
                continue;
            }
            break;
        }
        if alts.len() == 1 {
            Ok(alts.pop().unwrap_or(Node::Empty))
        } else {
            Ok(Node::Alt(alts))
        }
    }

    fn parse_branch(&mut self, in_group: bool, look: bool) -> PResult<Node> {
        let mut items: Vec<Node> = Vec::new();
        loop {
            self.skip_ws();
            let ch = match self.peek() {
                None => break,
                Some(c) => c,
            };
            if self.flavor == Flavor::Bre {
                if ch == '\\' && self.peek_at(1) == Some(')') {
                    if in_group {
                        break;
                    }
                    return Err(E_PAREN);
                }
            } else {
                if ch == '|' {
                    break;
                }
                if ch == ')' {
                    if in_group {
                        break;
                    }
                    if self.flavor == Flavor::Are {
                        return Err(E_PAREN);
                    }
                }
            }
            let empty = items.is_empty();
            let after_bol = matches!(items.last(), Some(Node::Assert(AssertKind::Bol)));
            if let Some(n) = self.parse_piece(in_group, look, empty, after_bol)? {
                items.push(n);
            }
        }
        Ok(match items.len() {
            0 => Node::Empty,
            1 => items.pop().unwrap_or(Node::Empty),
            _ => Node::Cat(items),
        })
    }

    fn parse_group(&mut self, cap: bool, look: bool) -> PResult<Node> {
        let no = if cap {
            self.nopen += 1;
            self.defined.push(false);
            self.nopen
        } else {
            0
        };
        self.depth += 1;
        if self.depth > MAX_GROUPS || pgarbor_common::stack::check().is_err() {
            return Err(E_TOOBIG);
        }
        let inner = self.parse_alt(true, look)?;
        self.depth -= 1;
        if self.flavor == Flavor::Bre {
            if self.peek() == Some('\\') && self.peek_at(1) == Some(')') {
                self.i += 2;
            } else {
                return Err(E_PAREN);
            }
        } else if self.peek() == Some(')') {
            self.i += 1;
        } else {
            return Err(E_PAREN);
        }
        if cap {
            self.defined[no] = true;
            Ok(Node::Group(Box::new(inner), no))
        } else {
            Ok(inner)
        }
    }

    fn check_backref(&self, k: usize, look: bool) -> PResult<Node> {
        if look || k == 0 || k > self.nopen || !self.defined[k] {
            return Err(E_SUBREG);
        }
        Ok(Node::Backref(k))
    }

    /// One atom or constraint, with its quantifier. `Ok(None)` for a comment group.
    fn parse_piece(&mut self, in_group: bool, look: bool, items_empty: bool, after_bol: bool) -> PResult<Option<Node>> {
        let _ = in_group;
        let ch = self.c[self.i];
        self.i += 1;
        let atom: Node;
        match self.flavor {
            Flavor::Are | Flavor::Ere => match ch {
                '^' => return Ok(Some(Node::Assert(AssertKind::Bol))),
                '$' => return Ok(Some(Node::Assert(AssertKind::Eol))),
                '(' => {
                    let mut cap = true;
                    let mut lk: Option<(bool, bool)> = None;
                    if self.flavor == Flavor::Are && self.peek() == Some('?') {
                        self.i += 1;
                        let c2 = self.peek().ok_or(E_BADRPT)?;
                        self.i += 1;
                        match c2 {
                            ':' => cap = false,
                            '#' => {
                                while let Some(x) = self.peek() {
                                    if x == ')' {
                                        break;
                                    }
                                    self.i += 1;
                                }
                                if self.peek().is_some() {
                                    self.i += 1;
                                }
                                return Ok(None);
                            }
                            '=' => lk = Some((true, false)),
                            '!' => lk = Some((true, true)),
                            '<' => {
                                let c3 = self.peek().ok_or(E_BADRPT)?;
                                self.i += 1;
                                match c3 {
                                    '=' => lk = Some((false, false)),
                                    '!' => lk = Some((false, true)),
                                    _ => return Err(E_BADRPT),
                                }
                            }
                            _ => return Err(E_BADRPT),
                        }
                    }
                    if let Some((ahead, neg)) = lk {
                        let inner = self.parse_alt(true, true)?;
                        if self.peek() != Some(')') {
                            return Err(E_PAREN);
                        }
                        self.i += 1;
                        return Ok(Some(Node::Look { ahead, neg, node: Box::new(inner) }));
                    }
                    atom = self.parse_group(cap && !look, look)?;
                }
                '[' => {
                    if let Some(n) = self.try_word_bracket() {
                        return Ok(Some(n));
                    }
                    atom = self.parse_bracket()?;
                }
                '.' => atom = Node::Any,
                '\\' => {
                    if self.eof() {
                        return Err(E_ESCAPE);
                    }
                    if self.flavor == Flavor::Ere {
                        let x = self.c[self.i];
                        self.i += 1;
                        atom = Node::Char(x);
                    } else {
                        match self.lexescape(false)? {
                            Esc::Ch(c) => atom = Node::Char(c),
                            Esc::Cls(cl, neg) => {
                                atom = Node::Set(Arc::new(CharSet { neg: false, ranges: Vec::new(), classes: vec![(cl, neg)], byte_order: None }))
                            }
                            Esc::Assert(k) => return Ok(Some(Node::Assert(k))),
                            Esc::Backref(k) => atom = self.check_backref(k, look)?,
                        }
                    }
                }
                '*' | '+' | '?' => return Err(E_BADRPT),
                '{' => {
                    self.skip_ws();
                    if self.peek().is_some_and(|d| d.is_ascii_digit()) {
                        return Err(E_BADRPT);
                    }
                    atom = Node::Char('{');
                }
                c => atom = Node::Char(c),
            },
            Flavor::Bre => match ch {
                '*' => {
                    if items_empty || after_bol {
                        atom = Node::Char('*');
                    } else {
                        return Err(E_BADRPT);
                    }
                }
                '^' => {
                    if items_empty {
                        return Ok(Some(Node::Assert(AssertKind::Bol)));
                    }
                    atom = Node::Char('^');
                }
                '$' => {
                    if self.eof() || (self.peek() == Some('\\') && self.peek_at(1) == Some(')')) {
                        return Ok(Some(Node::Assert(AssertKind::Eol)));
                    }
                    atom = Node::Char('$');
                }
                '[' => {
                    if let Some(n) = self.try_word_bracket() {
                        return Ok(Some(n));
                    }
                    atom = self.parse_bracket()?;
                }
                '.' => atom = Node::Any,
                '\\' => {
                    if self.eof() {
                        return Err(E_ESCAPE);
                    }
                    let d = self.c[self.i];
                    self.i += 1;
                    match d {
                        '{' => return Err(E_BADRPT),
                        '(' => atom = self.parse_group(!look, look)?,
                        '<' => return Ok(Some(Node::Assert(AssertKind::WordStart))),
                        '>' => return Ok(Some(Node::Assert(AssertKind::WordEnd))),
                        '1'..='9' => atom = self.check_backref(d as usize - '0' as usize, look)?,
                        other => atom = Node::Char(other),
                    }
                }
                c => atom = Node::Char(c),
            },
            Flavor::Quote => atom = Node::Char(ch),
        }
        Ok(Some(self.apply_quant(atom)?))
    }

    /// `[[:<:]]` and `[[:>:]]` (the opening `[` is already consumed).
    fn try_word_bracket(&mut self) -> Option<Node> {
        if self.peek() == Some('[')
            && self.peek_at(1) == Some(':')
            && matches!(self.peek_at(2), Some('<') | Some('>'))
            && self.peek_at(3) == Some(':')
            && self.peek_at(4) == Some(']')
            && self.peek_at(5) == Some(']')
        {
            let k = if self.peek_at(2) == Some('<') { AssertKind::WordStart } else { AssertKind::WordEnd };
            self.i += 6;
            return Some(Node::Assert(k));
        }
        None
    }

    fn lazy_suffix(&mut self) -> bool {
        if self.flavor == Flavor::Are && self.peek() == Some('?') {
            self.i += 1;
            true
        } else {
            false
        }
    }

    fn scan_num(&mut self) -> PResult<u32> {
        let mut n: u32 = 0;
        while let Some(d) = self.peek() {
            if let Some(v) = d.to_digit(10) {
                n = n.saturating_mul(10).saturating_add(v);
                self.i += 1;
            } else {
                break;
            }
        }
        if n > DUPMAX {
            return Err(E_BADBR);
        }
        Ok(n)
    }

    fn parse_bound(&mut self, bre: bool) -> PResult<(u32, Option<u32>, bool)> {
        self.skip_ws();
        let m = self.scan_num()?;
        let mut comma = false;
        let mut n = Some(m);
        self.skip_ws();
        if self.peek() == Some(',') {
            comma = true;
            self.i += 1;
            self.skip_ws();
            if self.peek().is_some_and(|d| d.is_ascii_digit()) {
                n = Some(self.scan_num()?);
            } else {
                n = None;
            }
            if let Some(nv) = n
                && m > nv {
                    return Err(E_BADBR);
                }
        }
        self.skip_ws();
        if bre {
            if self.peek() == Some('\\') && self.peek_at(1) == Some('}') {
                self.i += 2;
            } else if self.eof() {
                return Err(E_BRACE);
            } else {
                return Err(E_BADBR);
            }
        } else {
            match self.peek() {
                Some('}') => self.i += 1,
                None => return Err(E_BRACE),
                _ => return Err(E_BADBR),
            }
        }
        Ok((m, n, comma))
    }

    fn apply_quant(&mut self, atom: Node) -> PResult<Node> {
        self.skip_ws();
        // (min, max, lazy, comma_form)
        let q: (u32, Option<u32>, bool, bool);
        match (self.flavor, self.peek()) {
            (Flavor::Are, Some('*')) | (Flavor::Ere, Some('*')) | (Flavor::Bre, Some('*')) => {
                self.i += 1;
                let lazy = self.lazy_suffix();
                q = (0, None, lazy, false);
            }
            (Flavor::Are, Some('+')) | (Flavor::Ere, Some('+')) => {
                self.i += 1;
                let lazy = self.lazy_suffix();
                q = (1, None, lazy, false);
            }
            (Flavor::Are, Some('?')) | (Flavor::Ere, Some('?')) => {
                self.i += 1;
                let lazy = self.lazy_suffix();
                q = (0, Some(1), lazy, false);
            }
            (Flavor::Are, Some('{')) | (Flavor::Ere, Some('{')) => {
                // '{' starts a bound only when a digit follows (possibly after whitespace).
                let save = self.i;
                self.i += 1;
                self.skip_ws();
                if self.peek().is_some_and(|d| d.is_ascii_digit()) {
                    let (m, n, comma) = self.parse_bound(false)?;
                    let lazy = self.lazy_suffix();
                    q = (m, n, lazy, comma);
                } else {
                    self.i = save;
                    return Ok(atom);
                }
            }
            (Flavor::Bre, Some('\\')) if self.peek_at(1) == Some('{') => {
                self.i += 2;
                let (m, n, comma) = self.parse_bound(true)?;
                q = (m, n, false, comma);
            }
            _ => return Ok(atom),
        }
        let (m, n, lazy, comma) = q;
        if m == 0 && n == Some(0) {
            return Ok(Node::Empty);
        }
        let node = if m == 1 && n == Some(1) { atom } else { Node::Repeat(Box::new(atom), m, n, !lazy) };
        // A comma form with equal bounds fixes the count and still states a preference.
        Ok(match (comma && n == Some(m), lazy) {
            (true, true) => Node::Shortest(Box::new(node)),
            (true, false) => Node::Longest(Box::new(node)),
            _ => node,
        })
    }

}

#[path = "regex_parser_bracket.rs"]
mod regex_parser_bracket;
