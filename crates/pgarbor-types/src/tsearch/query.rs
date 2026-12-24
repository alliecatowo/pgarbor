//! `tsquery`: a tree of weighted, optionally prefixed operands joined by `!`, `<N>`, `&` and `|`.
use super::{syntax_error, too_long, Wire};
use pgarbor_common::{PgError, Result, SqlState};
use std::cmp::Ordering;
use std::hash::Hash;

/// Largest phrase distance.
pub const MAX_DISTANCE: i32 = 1 << 14;
/// Node limit. Trees are walked recursively, so their size must stay far below the thread stack.
pub const MAX_NODES: usize = 4096;

/// Operators a parenthesized group may hold pending at once (PostgreSQL's `STACKDEPTH`).
const OP_STACK_DEPTH: usize = 32;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Operand {
    pub word: String,
    /// Allowed position weights as bits (`A` = 8 ... `D` = 1); 0 means any.
    pub weight: u8,
    pub prefix: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Node {
    Val(Operand),
    Not(Box<Node>),
    And(Box<Node>, Box<Node>),
    Or(Box<Node>, Box<Node>),
    Phrase(Box<Node>, Box<Node>, u16),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TsQuery {
    pub root: Option<Node>,
}

/// One step of [`Node::try_fold`]: a node, with its children already folded.
pub enum Fold<'a, T> {
    Val(&'a Operand),
    Not(T),
    Join(Op, T, T),
}

/// Binary and unary operators in ascending binding strength.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    Or,
    And,
    Phrase(u16),
    Not,
}

impl Op {
    fn priority(self) -> u8 {
        match self {
            Op::Or => 1,
            Op::And => 2,
            Op::Phrase(_) => 3,
            Op::Not => 4,
        }
    }
}

impl Node {
    pub fn and(a: Node, b: Node) -> Node {
        Node::And(Box::new(a), Box::new(b))
    }
    pub fn or(a: Node, b: Node) -> Node {
        Node::Or(Box::new(a), Box::new(b))
    }
    pub fn phrase(a: Node, b: Node, distance: u16) -> Node {
        Node::Phrase(Box::new(a), Box::new(b), distance)
    }
    pub fn negate(a: Node) -> Node {
        Node::Not(Box::new(a))
    }

    fn distances_in_range(&self) -> bool {
        match self {
            Node::Val(_) => true,
            Node::Not(a) => a.distances_in_range(),
            Node::And(a, b) | Node::Or(a, b) => a.distances_in_range() && b.distances_in_range(),
            Node::Phrase(a, b, d) => {
                i32::from(*d) <= MAX_DISTANCE && a.distances_in_range() && b.distances_in_range()
            }
        }
    }

    pub fn count(&self) -> usize {
        match self {
            Node::Val(_) => 1,
            Node::Not(a) => 1 + a.count(),
            Node::And(a, b) | Node::Or(a, b) | Node::Phrase(a, b, _) => 1 + a.count() + b.count(),
        }
    }

    /// Combine the tree bottom up, left to right. A chain of operators makes a tree thousands of
    /// levels deep, so this keeps its own stack instead of recursing.
    pub fn try_fold<'a, T, E>(
        &'a self,
        mut f: impl FnMut(Fold<'a, T>) -> std::result::Result<T, E>,
    ) -> std::result::Result<T, E> {
        enum Frame<'a, T> {
            Not,
            Right(Op, &'a Node),
            Join(Op, T),
        }
        let mut stack = Vec::new();
        let mut node = self;
        loop {
            let mut value = loop {
                let (op, a, b) = match node {
                    Node::Val(v) => break f(Fold::Val(v))?,
                    Node::Not(a) => {
                        stack.push(Frame::Not);
                        node = a;
                        continue;
                    }
                    Node::And(a, b) => (Op::And, a, b),
                    Node::Or(a, b) => (Op::Or, a, b),
                    Node::Phrase(a, b, d) => (Op::Phrase(*d), a, b),
                };
                stack.push(Frame::Right(op, b));
                node = a;
            };
            loop {
                match stack.pop() {
                    None => return Ok(value),
                    Some(Frame::Not) => value = f(Fold::Not(value))?,
                    Some(Frame::Join(op, left)) => value = f(Fold::Join(op, left, value))?,
                    Some(Frame::Right(op, right)) => {
                        stack.push(Frame::Join(op, value));
                        node = right;
                        break;
                    }
                }
            }
        }
    }

    /// Operands in left to right order.
    pub fn operands<'a>(&'a self, out: &mut Vec<&'a Operand>) {
        match self {
            Node::Val(v) => out.push(v),
            Node::Not(a) => a.operands(out),
            Node::And(a, b) | Node::Or(a, b) | Node::Phrase(a, b, _) => {
                a.operands(out);
                b.operands(out);
            }
        }
    }

    fn write(&self, out: &mut String, parent: u8, right_of_phrase: bool) {
        let (op, a, b) = match self {
            Node::Val(v) => {
                super::push_quoted(out, &v.word);
                if v.weight != 0 || v.prefix {
                    out.push(':');
                    if v.prefix {
                        out.push('*');
                    }
                    for (bit, letter) in [(8, 'A'), (4, 'B'), (2, 'C'), (1, 'D')] {
                        if v.weight & bit != 0 {
                            out.push(letter);
                        }
                    }
                }
                return;
            }
            Node::Not(a) => {
                let parens = Op::Not.priority() < parent;
                if parens {
                    out.push_str("( ");
                }
                out.push('!');
                a.write(out, Op::Not.priority(), false);
                if parens {
                    out.push_str(" )");
                }
                return;
            }
            Node::And(a, b) => (Op::And, a, b),
            Node::Or(a, b) => (Op::Or, a, b),
            Node::Phrase(a, b, d) => (Op::Phrase(*d), a, b),
        };
        let phrase = matches!(op, Op::Phrase(_));
        let parens = op.priority() < parent || (phrase && right_of_phrase);
        if parens {
            out.push_str("( ");
        }
        a.write(out, op.priority(), false);
        match op {
            Op::Or => out.push_str(" | "),
            Op::And => out.push_str(" & "),
            Op::Phrase(1) => out.push_str(" <-> "),
            Op::Phrase(d) => out.push_str(&format!(" <{d}> ")),
            Op::Not => {}
        }
        b.write(out, op.priority(), phrase);
        if parens {
            out.push_str(" )");
        }
    }

    /// Prefix form used by the binary format: an operator precedes its right then left operand.
    fn send(&self, out: &mut Vec<u8>) {
        let (code, a, b, distance) = match self {
            Node::Val(v) => {
                out.extend_from_slice(&[1, v.weight, u8::from(v.prefix)]);
                out.extend_from_slice(v.word.as_bytes());
                out.push(0);
                return;
            }
            Node::Not(a) => {
                out.extend_from_slice(&[2, 1]);
                return a.send(out);
            }
            Node::And(a, b) => (2, a, b, None),
            Node::Or(a, b) => (3, a, b, None),
            Node::Phrase(a, b, d) => (4, a, b, Some(*d)),
        };
        out.extend_from_slice(&[2, code]);
        if let Some(d) = distance {
            out.extend_from_slice(&d.to_be_bytes());
        }
        b.send(out);
        a.send(out);
    }

    /// Read one item of the binary form, in the order of PostgreSQL's `tsqueryrecv`: its checks raise
    /// internal errors (XX000) with its own messages, a short value is a protocol violation (08P01).
    fn recv_item(r: &mut Wire<'_>, last: bool) -> Result<Item> {
        match r.u8().ok_or_else(insufficient_data)? {
            1 => {
                let weight = r.u8().ok_or_else(insufficient_data)?;
                let prefix = r.u8().ok_or_else(insufficient_data)? != 0;
                if !r.buf.contains(&0) {
                    return Err(PgError::new(SqlState::PROTOCOL_VIOLATION, "invalid string in message"));
                }
                let word = r.cstring().ok_or_else(malformed_binary)?;
                if weight > 0xF {
                    return Err(PgError::internal("invalid tsquery: invalid weight bitmap"));
                }
                if word.is_empty() {
                    return Err(PgError::internal("invalid tsquery: empty operand"));
                }
                if word.len() > super::vector::MAX_LEXEME {
                    return Err(PgError::internal("invalid tsquery: operand too long"));
                }
                Ok(Item::Val(Operand { word, weight, prefix }))
            }
            2 => {
                let code = r.u8().ok_or_else(insufficient_data)?;
                if !matches!(code, 1..=4) {
                    return Err(PgError::internal(format!(
                        "invalid tsquery: unrecognized operator type {}",
                        code as i8
                    )));
                }
                if last {
                    return Err(PgError::internal("invalid pointer to right operand"));
                }
                let distance = if code == 4 { r.u16().ok_or_else(insufficient_data)? } else { 0 };
                if i32::from(distance) > MAX_DISTANCE {
                    return Err(PgError::internal(format!("invalid tsquery: invalid phrase distance {distance}")));
                }
                Ok(Item::Op { code, distance })
            }
            other => Err(PgError::internal(format!("unrecognized tsquery node type: {}", other as i8))),
        }
    }

    /// The tree of items in prefix order, an operator's right operand before its left (PG `findoprnd`).
    fn from_items(items: &mut std::vec::IntoIter<Item>) -> Result<Node> {
        match items.next() {
            None => Err(PgError::internal("malformed tsquery: operand not found")),
            Some(Item::Val(operand)) => Ok(Node::Val(operand)),
            Some(Item::Op { code: 1, .. }) => Ok(Node::negate(Node::from_items(items)?)),
            Some(Item::Op { code, distance }) => {
                let b = Node::from_items(items)?;
                let a = Node::from_items(items)?;
                Ok(match code {
                    2 => Node::and(a, b),
                    3 => Node::or(a, b),
                    _ => Node::phrase(a, b, distance),
                })
            }
        }
    }
}

/// An item of the binary form.
enum Item {
    Val(Operand),
    Op { code: u8, distance: u16 },
}

/// Legacy CRC-32 of an operand, which PostgreSQL's `tsquery` ordering compares first.
pub(super) fn operand_crc(word: &str) -> i32 {
    let mut crc = 0xFFFF_FFFFu32;
    for byte in word.bytes() {
        let mut t = u32::from((crc >> 24) as u8 ^ byte);
        for _ in 0..8 {
            t = if t & 1 != 0 { (t >> 1) ^ 0xEDB8_8320 } else { t >> 1 };
        }
        crc = t ^ (crc << 8);
    }
    (crc ^ 0xFFFF_FFFF) as i32
}

/// PostgreSQL's order of two query trees. Larger values sort first at each step.
pub fn node_cmp(a: &Node, b: &Node) -> Ordering {
    fn code(n: &Node) -> u8 {
        match n {
            Node::Val(_) => 0,
            Node::Not(_) => 1,
            Node::And(..) => 2,
            Node::Or(..) => 3,
            Node::Phrase(..) => 4,
        }
    }
    let is_op = |n: &Node| !matches!(n, Node::Val(_));
    is_op(b).cmp(&is_op(a)).then_with(|| match (a, b) {
        (Node::Val(x), Node::Val(y)) => operand_crc(&y.word)
            .cmp(&operand_crc(&x.word))
            .then_with(|| x.word.cmp(&y.word)),
        (Node::Not(x), Node::Not(y)) => node_cmp(x, y),
        (Node::And(x1, x2), Node::And(y1, y2)) | (Node::Or(x1, x2), Node::Or(y1, y2)) => {
            node_cmp(x2, y2).then_with(|| node_cmp(x1, y1))
        }
        (Node::Phrase(x1, x2, dx), Node::Phrase(y1, y2, dy)) => {
            node_cmp(x2, y2).then_with(|| node_cmp(x1, y1)).then_with(|| dy.cmp(dx))
        }
        _ => code(b).cmp(&code(a)),
    })
}

/// [`node_cmp`] as a prefix-free byte string: descending parts are stored complemented.
fn node_key(node: &Node, out: &mut Vec<u8>) {
    match node {
        Node::Val(v) => {
            out.push(1);
            let crc = (operand_crc(&v.word) as u32) ^ 0x8000_0000;
            out.extend_from_slice(&(!crc).to_be_bytes());
            crate::keycodec::put_bytes(out, v.word.as_bytes());
        }
        Node::Not(x) => {
            out.extend_from_slice(&[0, 3]);
            node_key(x, out);
        }
        Node::And(x, y) | Node::Or(x, y) => {
            out.extend_from_slice(&[0, if matches!(node, Node::And(..)) { 2 } else { 1 }]);
            node_key(y, out);
            node_key(x, out);
        }
        Node::Phrase(x, y, distance) => {
            out.extend_from_slice(&[0, 0]);
            node_key(y, out);
            node_key(x, out);
            let start = out.len();
            out.extend_from_slice(&distance.to_be_bytes());
            out.iter_mut().skip(start).for_each(|b| *b = !*b);
        }
    }
}

/// Join two queries with an operator; an empty side yields the other one.
pub fn combine(a: &TsQuery, b: &TsQuery, op: Op) -> Result<TsQuery> {
    let root = match (&a.root, &b.root) {
        (Some(a), Some(b)) => Some(match op {
            Op::Or => Node::or(a.clone(), b.clone()),
            Op::Phrase(d) => Node::phrase(a.clone(), b.clone(), d),
            _ => Node::and(a.clone(), b.clone()),
        }),
        (a, b) => a.clone().or_else(|| b.clone()),
    };
    TsQuery::checked(root)
}

impl TsQuery {
    pub fn checked(root: Option<Node>) -> Result<TsQuery> {
        if root.as_ref().is_some_and(|n| n.count() > MAX_NODES) {
            return Err(too_long("tsquery is too large".into()));
        }
        let query = TsQuery { root };
        for operand in query.operands() {
            super::check_no_nul(&operand.word)?;
        }
        Ok(query)
    }

    /// Reject a value that [`TsQuery::recv`] could not read back. The fields are public, so a
    /// value need not have come from [`TsQuery::checked`].
    pub(crate) fn check_storable(&self) -> Result<()> {
        if self.numnode() > MAX_NODES {
            return Err(too_long("tsquery is too large".into()));
        }
        if self.root.as_ref().is_some_and(|n| !n.distances_in_range()) {
            return Err(distance_error());
        }
        for operand in self.operands() {
            super::check_no_nul(&operand.word)?;
            if operand.word.len() > super::vector::MAX_LEXEME {
                return Err(too_long("word is too long in tsquery".into()));
            }
            if operand.weight > 15 {
                return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "invalid tsquery weight"));
            }
        }
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.root.is_none()
    }

    pub fn numnode(&self) -> usize {
        self.root.as_ref().map_or(0, Node::count)
    }

    pub fn operands(&self) -> Vec<&Operand> {
        let mut out = Vec::new();
        if let Some(root) = &self.root {
            root.operands(&mut out);
        }
        out
    }

    pub fn output(&self) -> String {
        let mut out = String::new();
        if let Some(root) = &self.root {
            root.write(&mut out, 0, false);
        }
        out
    }

    /// Parse `tsquery` input. An empty result is valid; the caller reports PostgreSQL's notice.
    pub fn parse(input: &str) -> Result<TsQuery> {
        let mut parser = Parser { input, at: 0, nodes: 0 };
        if input.chars().all(super::is_space) {
            return Ok(TsQuery::default());
        }
        let root = parser.expression()?;
        parser.skip_space();
        if parser.at < input.len() {
            return Err(syntax_error("tsquery", input));
        }
        TsQuery::checked(Some(root))
    }

    pub fn send(&self) -> Vec<u8> {
        let mut out = (self.numnode() as i32).to_be_bytes().to_vec();
        if let Some(root) = &self.root {
            root.send(&mut out);
        }
        out
    }

    /// Binary input. A zero item count is the empty value (accepted since PostgreSQL 18.7).
    pub fn recv(buf: &[u8]) -> Result<TsQuery> {
        let mut r = Wire { buf };
        let n = r.i32().ok_or_else(insufficient_data)?;
        let n = usize::try_from(n).map_err(|_| PgError::internal("invalid size of tsquery"))?;
        if n > MAX_NODES {
            return Err(PgError::internal("invalid size of tsquery"));
        }
        let mut items = Vec::new();
        for i in 0..n {
            items.push(Node::recv_item(&mut r, i + 1 == n)?);
        }
        let mut items = items.into_iter();
        let root = if n == 0 { None } else { Some(Node::from_items(&mut items)?) };
        if items.next().is_some() {
            return Err(PgError::internal("malformed tsquery: extra nodes"));
        }
        let query = TsQuery { root };
        if r.buf.is_empty() {
            Ok(query)
        } else {
            Err(malformed_binary())
        }
    }

    /// Size of PostgreSQL's in-memory value.
    fn pg_size(&self) -> usize {
        8 + 12 * self.numnode() + self.operands().iter().map(|o| o.word.len() + 1).sum::<usize>()
    }

    pub fn pg_cmp(&self, other: &TsQuery) -> Ordering {
        self.numnode()
            .cmp(&other.numnode())
            .then_with(|| self.pg_size().cmp(&other.pg_size()))
            .then_with(|| match (&self.root, &other.root) {
                (Some(a), Some(b)) => node_cmp(a, b),
                _ => Ordering::Equal,
            })
    }

    /// Append bytes whose order and equality are those of [`TsQuery::pg_cmp`].
    pub(crate) fn key_body(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&(self.numnode() as u64).to_be_bytes());
        out.extend_from_slice(&(self.pg_size() as u64).to_be_bytes());
        if let Some(root) = &self.root {
            node_key(root, out);
        }
    }

    /// `@>`: every lexeme of `other` appears in `self`.
    pub fn contains(&self, other: &TsQuery) -> bool {
        let mine: Vec<&str> = self.operands().iter().map(|o| o.word.as_str()).collect();
        other.operands().iter().all(|o| mine.contains(&o.word.as_str()))
    }

    /// The part of the query an index can use; `T` when nothing is indexable.
    pub fn querytree(&self) -> String {
        fn clean(root: &Node) -> Option<Node> {
            let cleaned = root.try_fold(|step| {
                Ok::<_, std::convert::Infallible>(match step {
                    Fold::Val(v) => Some(Node::Val(v.clone())),
                    Fold::Not(_) => None,
                    Fold::Join(Op::Or, a, b) => a.zip(b).map(|(a, b)| Node::or(a, b)),
                    Fold::Join(op, Some(a), Some(b)) => Some(match op {
                        Op::Phrase(d) => Node::phrase(a, b, d),
                        _ => Node::and(a, b),
                    }),
                    Fold::Join(_, a, b) => a.or(b),
                })
            });
            match cleaned {
                Ok(node) => node,
                Err(never) => match never {},
            }
        }
        match &self.root {
            None => String::new(),
            Some(root) => match clean(root) {
                None => "T".into(),
                root => TsQuery { root }.output(),
            },
        }
    }
}

/// The error for a binary value that is cut short or has an unknown shape.
fn malformed_binary() -> PgError {
    crate::io::invalid_binary("")
}

/// The binary value ends inside an item (PG `pq_getmsgint`).
fn insufficient_data() -> PgError {
    PgError::new(SqlState::PROTOCOL_VIOLATION, "insufficient data left in message")
}

pub(crate) fn distance_error() -> PgError {
    PgError::new(
        SqlState::INVALID_PARAMETER_VALUE,
        format!("distance in phrase operator must be an integer value between zero and {MAX_DISTANCE} inclusive"),
    )
}

/// Precedence-climbing parser of `tsquery` input.
struct Parser<'a> {
    input: &'a str,
    at: usize,
    nodes: usize,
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
    fn skip_space(&mut self) {
        while self.peek().is_some_and(super::is_space) {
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
    fn expression(&mut self) -> Result<Node> {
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
                if super::is_space(c) || matches!(c, ':' | '!' | '&' | '|' | '(' | ')' | '<') && !word.is_empty() {
                    break;
                }
                self.bump();
                word.push(if c == '\\' { self.bump().ok_or_else(no_escape)? } else { c });
            }
        }
        if word.is_empty() {
            return Err(self.fail());
        }
        if word.len() > super::vector::MAX_LEXEME {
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

#[cfg(test)]
mod recv_tests {
    use super::TsQuery;
    use pgarbor_common::SqlState;

    /// One operand item of the binary form: type 1, weight, prefix flag, NUL-terminated word.
    fn val(word: &[u8]) -> Vec<u8> {
        let mut out = vec![1, 0, 0];
        out.extend_from_slice(word);
        out.push(0);
        out
    }

    /// Item count followed by the items.
    fn query(count: i32, items: &[u8]) -> Vec<u8> {
        let mut out = count.to_be_bytes().to_vec();
        out.extend_from_slice(items);
        out
    }

    #[test]
    fn zero_items_is_the_empty_value() {
        // Value from PostgreSQL 18.7: an item count of zero is accepted, not "operand not found".
        let q = TsQuery::recv(&query(0, &[])).unwrap();
        assert!(q.is_empty());
    }

    #[test]
    fn empty_lexeme_is_refused_with_the_18_7_message() {
        let err = TsQuery::recv(&query(1, &val(b""))).unwrap_err();
        assert_eq!(err.message, "invalid tsquery: empty operand");
        assert_eq!(err.sqlstate, SqlState::INTERNAL_ERROR);
    }

    #[test]
    fn phrase_distance_limit_follows_18_7() {
        // 'b' <distance> 'a': the right operand is written first, as in the binary form.
        let phrase = |distance: u16| {
            let mut items = vec![2, 4];
            items.extend_from_slice(&distance.to_be_bytes());
            items.extend(val(b"b"));
            items.extend(val(b"a"));
            query(3, &items)
        };
        assert!(TsQuery::recv(&phrase(16384)).is_ok());
        let err = TsQuery::recv(&phrase(16385)).unwrap_err();
        assert_eq!(err.message, "invalid tsquery: invalid phrase distance 16385");
        assert_eq!(err.sqlstate, SqlState::INTERNAL_ERROR);
    }

    #[test]
    fn a_broken_tree_raises_the_errors_of_tsqueryrecv() {
        // PostgreSQL 18.7: binary COPY of these bytes into a tsquery column.
        let (and, or): ([u8; 2], [u8; 2]) = ([2, 2], [2, 3]);
        let [a, b, c] = [val(b"a"), val(b"b"), val(b"c")];
        for (size, items, message) in [
            (1, and.to_vec(), "invalid pointer to right operand"),
            (4, [&and[..], &a, &b, &c].concat(), "malformed tsquery: extra nodes"),
            (2, [&a[..], &b].concat(), "malformed tsquery: extra nodes"),
            (3, [&or[..], &and, &a].concat(), "malformed tsquery: operand not found"),
        ] {
            let err = TsQuery::recv(&query(size, &items)).unwrap_err();
            assert_eq!((err.sqlstate, err.message.as_str()), (SqlState::INTERNAL_ERROR, message));
        }
        let err = TsQuery::recv(&query(2, &a)).unwrap_err();
        assert_eq!((err.sqlstate, err.message.as_str()), (SqlState::PROTOCOL_VIOLATION, "insufficient data left in message"));
    }
}

#[cfg(test)]
mod parse_limit_tests {
    use super::TsQuery;
    use pgarbor_common::SqlState;

    #[test]
    fn pending_negations_stop_at_the_operator_stack_limit() {
        // Values from PostgreSQL 18.7: the 33rd pending `!` is "tsquery is too complex" (54000).
        let nots = |n: usize| format!("{}a", "!".repeat(n));
        assert!(TsQuery::parse(&nots(32)).is_ok());
        let err = TsQuery::parse(&nots(33)).unwrap_err();
        assert_eq!(err.message, "tsquery is too complex");
        assert_eq!(err.sqlstate, SqlState::PROGRAM_LIMIT_EXCEEDED);
    }

    #[test]
    fn nested_groups_report_the_stack_depth_limit() {
        // Each group starts a fresh operator stack, so only the depth of nesting is refused.
        // PostgreSQL 18.7 reads 8000 groups and refuses 9000; negations of groups cost it no stack.
        let groups = |open: &str, n: usize| TsQuery::parse(&format!("{}a{}", open.repeat(n), ")".repeat(n)));
        assert!(groups("(", 8000).is_ok());
        assert!(groups("!(", 1023).is_ok());
        let err = groups("(", 9000).unwrap_err();
        assert_eq!(err.message, "stack depth limit exceeded");
        assert_eq!(err.sqlstate, SqlState::STATEMENT_TOO_COMPLEX);
    }
}
