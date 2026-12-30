//! Precedence-climbing parser of `tsquery` input (split from `query.rs`).
use super::*;

/// Precedence-climbing parser of `tsquery` input.
pub(super) struct Parser<'a> {
    pub(super) input: &'a str,
    pub(super) at: usize,
    pub(super) nodes: usize,
}

impl Parser<'_> {
    fn peek(&self) -> Option<char> {
        self.input[self.at..].chars().next()
    }
    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.at += c.len_utf8();
        Some(c)
    }
    fn eat(&mut self, c: char) -> bool {
        let found = self.peek() == Some(c);
        if found {
            self.at += c.len_utf8();
        }
        found
    }
    pub(super) fn skip_space(&mut self) {
        while self.peek().is_some_and(crate::tsearch::is_space) {
            self.bump();
        }
    }
    fn fail(&self) -> PgError {
        syntax_error("tsquery", self.input)
    }
    fn count(&mut self) -> Result<()> {
        self.nodes += 1;
        if self.nodes > MAX_NODES {
            return Err(too_long("tsquery is too large".into()));
        }
        Ok(())
    }

    /// The binary operator at the cursor, if any, with the cursor moved past it.
    fn operator(&mut self, min: u8) -> Result<Option<Op>> {
        self.skip_space();
        let start = self.at;
        let op = match self.peek() {
            Some('&') => {
                self.bump();
                Op::And
            }
            Some('|') => {
                self.bump();
                Op::Or
            }
            Some('<') => {
                self.bump();
                let distance = if self.eat('-') {
                    1
                } else {
                    let negative = self.eat('-');
                    let mut n: i64 = 0;
                    let mut any = false;
                    while let Some(d) = self.peek().and_then(|c| c.to_digit(10)) {
                        self.bump();
                        any = true;
                        n = (n * 10 + i64::from(d)).min(i64::from(u32::MAX));
                    }
                    if !any {
                        return Err(self.fail());
                    }
                    if negative || n > i64::from(MAX_DISTANCE) {
                        return Err(distance_error());
                    }
                    n as u16
                };
                if !self.eat('>') {
                    return Err(self.fail());
                }
                Op::Phrase(distance)
            }
            _ => return Ok(None),
        };
        if op.priority() < min {
            self.at = start;
            return Ok(None);
        }
        Ok(Some(op))
    }

    /// A whole expression. Open `!`, `(` and operators wait on a stack of their own, so deeply
    /// nested input does not use up the thread's stack.
    pub(super) fn expression(&mut self) -> Result<Node> {
        enum Open {
            Not,
            Paren,
            Binary(Op, Node),
        }
        /// Pending operators of the parenthesized group being read, which PostgreSQL keeps on a
        /// stack of 32 in each group.
        fn pending(open: &[Open]) -> usize {
            open.iter().rev().take_while(|o| !matches!(o, Open::Paren)).count()
        }
        fn too_complex() -> PgError {
            PgError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, "tsquery is too complex")
        }
        let mut open: Vec<Open> = Vec::new();
        // Nesting of parentheses, which is what PostgreSQL recurses on: at the default max_stack_depth it
        // reads 8000 of them and refuses 9000. A `!` costs it no stack.
        let mut parens = 0;
        loop {
            self.skip_space();
            if parens >= 2 * MAX_NODES {
                return Err(pgarbor_common::stack::depth_error());
            }
            let mut node = match self.peek() {
                None => {
                    return Err(PgError::new(
                        SqlState::SYNTAX_ERROR,
                        format!("no operand in tsquery: \"{}\"", self.input),
                    ))
                }
                Some('!') => {
                    self.count()?;
                    self.bump();
                    if pending(&open) >= OP_STACK_DEPTH {
                        return Err(too_complex());
                    }
                    open.push(Open::Not);
                    continue;
                }
                Some('(') => {
                    self.bump();
                    open.push(Open::Paren);
                    parens += 1;
                    continue;
                }
                Some(':' | '&' | '|' | ')' | '<') => return Err(self.fail()),
                Some(_) => {
                    self.count()?;
                    Node::Val(self.value()?)
                }
            };
            // Close everything that ends here, up to the next binary operator.
            loop {
                while matches!(open.last(), Some(Open::Not)) {
                    open.pop();
                    node = Node::negate(node);
                }
                let min = match open.last() {
                    Some(Open::Binary(op, _)) => op.priority() + 1,
                    _ => 0,
                };
                if let Some(op) = self.operator(min)? {
                    self.count()?;
                    if pending(&open) >= OP_STACK_DEPTH {
                        return Err(too_complex());
                    }
                    open.push(Open::Binary(op, node));
                    break;
                }
                match open.pop() {
                    Some(Open::Binary(op, left)) => {
                        node = match op {
                            Op::Or => Node::or(left, node),
                            Op::Phrase(d) => Node::phrase(left, node, d),
                            _ => Node::and(left, node),
                        };
                    }
                    Some(Open::Paren) => {
                        self.skip_space();
                        if !self.eat(')') {
                            return Err(self.fail());
                        }
                        parens -= 1;
                    }
                    _ => return Ok(node),
                }
            }
        }
    }

    fn value(&mut self) -> Result<Operand> {
        let input = self.input;
        let no_escape = || {
            PgError::new(SqlState::SYNTAX_ERROR, format!("there is no escaped character: \"{input}\""))
        };
        let mut word = String::new();
        if self.eat('\'') {
            loop {
                match self.bump() {
                    None => return Err(self.fail()),
                    Some('\\') => word.push(self.bump().ok_or_else(no_escape)?),
                    Some('\'') if !self.eat('\'') => break,
                    Some(c) => word.push(c),
                }
            }
        } else {
            while let Some(c) = self.peek() {
                if crate::tsearch::is_space(c) || matches!(c, ':' | '!' | '&' | '|' | '(' | ')' | '<') && !word.is_empty() {
                    break;
                }
                self.bump();
                word.push(if c == '\\' { self.bump().ok_or_else(no_escape)? } else { c });
            }
        }
        if word.is_empty() {
            return Err(self.fail());
        }
        if word.len() > crate::tsearch::vector::MAX_LEXEME {
            return Err(too_long(format!("word is too long in tsquery: \"{input}\"")));
        }
        let mut operand = Operand { word, weight: 0, prefix: false };
        if self.eat(':') {
            loop {
                match self.peek() {
                    Some('a' | 'A') => operand.weight |= 8,
                    Some('b' | 'B') => operand.weight |= 4,
                    Some('c' | 'C') => operand.weight |= 2,
                    Some('d' | 'D') => operand.weight |= 1,
                    Some('*') => operand.prefix = true,
                    _ => break,
                }
                self.bump();
            }
        }
        Ok(operand)
    }
}
