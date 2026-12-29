//! XPath 1.0 over [`super::parser::Doc`], with libxml2's error texts.
use super::parser::{Doc, Kind, NodeId, XML_NS};

/// Bound on the size of one expression, which also bounds the recursion over its tree.
const MAX_TERMS: usize = 2000;
const MAX_NESTING: usize = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// `invalid XPath expression` with this detail.
    Syntax(&'static str),
    /// `could not create XPath object` with this detail.
    Eval(&'static str),
}

const INVALID: Error = Error::Syntax("Invalid expression");
const TOO_DEEP: Error = Error::Syntax("Recursion limit exceeded");
const WRONG_TYPE: Error = Error::Eval("Invalid type");
const ARITY: Error = Error::Eval("Invalid number of arguments");

/// A node, or (with `ns` > 0) the `ns`-th namespace node of an element. Ordered as in the document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct NodeRef {
    pub id: NodeId,
    pub ns: usize,
}

impl NodeRef {
    pub fn node(id: NodeId) -> NodeRef {
        NodeRef { id, ns: 0 }
    }
}

#[derive(Debug, Clone)]
pub enum Value {
    Nodes(Vec<NodeRef>),
    Bool(bool),
    Num(f64),
    Str(String),
}

// ------------------------------------------------------------------ lexer

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Num(f64),
    Lit(String),
    /// `prefix:local`, `local`, `prefix:*` or `*` used as a node test or function name.
    Name(Option<String>, String),
    Var,
    Punct(&'static str),
}

fn lex(s: &str) -> Result<Vec<Token>, Error> {
    let chars: Vec<char> = s.chars().collect();
    let mut out: Vec<Token> = Vec::new();
    let mut i = 0;
    let ncname = |i: &mut usize| -> Option<String> {
        let start = *i;
        if !chars.get(*i).copied().is_some_and(super::parser::is_name_start) {
            return None;
        }
        while chars.get(*i).copied().is_some_and(super::parser::is_name_char) {
            *i += 1;
        }
        Some(chars[start..*i].iter().collect())
    };
    while i < chars.len() {
        let c = chars[i];
        if matches!(c, ' ' | '\t' | '\r' | '\n') {
            i += 1;
            continue;
        }
        if out.len() > 4 * MAX_TERMS {
            return Err(TOO_DEEP);
        }
        // XPath 1.0 3.7: after an operand, `*` and a name are operators.
        let operand = matches!(
            out.last(),
            Some(Token::Num(_) | Token::Lit(_) | Token::Name(..) | Token::Punct(")" | "]" | "." | ".."))
        );
        if c.is_ascii_digit() || (c == '.' && chars.get(i + 1).is_some_and(char::is_ascii_digit)) {
            let start = i;
            while chars.get(i).is_some_and(char::is_ascii_digit) {
                i += 1;
            }
            if chars.get(i) == Some(&'.') {
                i += 1;
                while chars.get(i).is_some_and(char::is_ascii_digit) {
                    i += 1;
                }
            }
            let text: String = chars[start..i].iter().collect();
            out.push(Token::Num(text.parse().map_err(|_| INVALID)?));
            continue;
        }
        if c == '"' || c == '\'' {
            let start = i + 1;
            let end = (start..chars.len()).find(|&k| chars[k] == c).ok_or(Error::Syntax("Unfinished literal"))?;
            out.push(Token::Lit(chars[start..end].iter().collect()));
            i = end + 1;
            continue;
        }
        if c == '$' {
            i += 1;
            ncname(&mut i).ok_or(INVALID)?;
            if chars.get(i) == Some(&':') {
                i += 1;
                ncname(&mut i).ok_or(INVALID)?;
            }
            out.push(Token::Var);
            continue;
        }
        if super::parser::is_name_start(c) {
            let name = ncname(&mut i).ok_or(INVALID)?;
            if operand {
                let op = match name.as_str() {
                    "and" => "and",
                    "or" => "or",
                    "div" => "div",
                    "mod" => "mod",
                    _ => return Err(INVALID),
                };
                out.push(Token::Punct(op));
                continue;
            }
            if chars.get(i) == Some(&':') && chars.get(i + 1) != Some(&':') {
                i += 1;
                if chars.get(i) == Some(&'*') {
                    i += 1;
                    out.push(Token::Name(Some(name), "*".to_string()));
                } else {
                    let local = ncname(&mut i).ok_or(INVALID)?;
                    out.push(Token::Name(Some(name), local));
                }
            } else {
                out.push(Token::Name(None, name));
            }
            continue;
        }
        let two: String = chars[i..chars.len().min(i + 2)].iter().collect();
        const TWO: [&str; 6] = ["//", "..", "::", "!=", "<=", ">="];
        const ONE: [&str; 14] = ["/", ".", "(", ")", "[", "]", "@", ",", "|", "+", "-", "=", "<", ">"];
        if let Some(p) = TWO.iter().find(|p| **p == two) {
            out.push(Token::Punct(p));
            i += 2;
        } else if c == '*' {
            out.push(if operand { Token::Punct("*") } else { Token::Name(None, "*".to_string()) });
            i += 1;
        } else if let Some(p) = ONE.iter().find(|p| p.starts_with(c)) {
            out.push(Token::Punct(p));
            i += 1;
        } else {
            return Err(INVALID);
        }
    }
    Ok(out)
}

// ------------------------------------------------------------------ parser

#[derive(Debug, Clone, Copy, PartialEq)]
enum Axis {
    Ancestor,
    AncestorOrSelf,
    Attribute,
    Child,
    Descendant,
    DescendantOrSelf,
    Following,
    FollowingSibling,
    Namespace,
    Parent,
    Preceding,
    PrecedingSibling,
    CurrentNode,
}

#[derive(Debug, Clone)]
enum Test {
    Name(Option<String>, String),
    Node,
    Text,
    Comment,
    Pi(Option<String>),
}

#[derive(Debug, Clone)]
struct Step {
    axis: Axis,
    test: Test,
    predicates: Vec<Expr>,
}

#[derive(Debug, Clone)]
enum Start {
    Root,
    Context,
    Expr(Box<Expr>, Vec<Expr>),
}

#[derive(Debug, Clone)]
enum Expr {
    Binary(&'static str, Box<Expr>, Box<Expr>),
    Negate(Box<Expr>),
    Literal(String),
    Number(f64),
    Variable,
    Call(Option<String>, String, Vec<Expr>),
    Path(Start, Vec<Step>),
}

struct ExprParser {
    tokens: Vec<Token>,
    pos: usize,
    terms: usize,
    nesting: usize,
}

const LEVELS: [&[&str]; 6] = [&["or"], &["and"], &["=", "!="], &["<", "<=", ">", ">="], &["+", "-"], &["*", "div", "mod"]];

impl ExprParser {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn is(&self, p: &str) -> bool {
        matches!(self.peek(), Some(Token::Punct(q)) if *q == p)
    }

    fn eat(&mut self, p: &str) -> bool {
        let hit = self.is(p);
        if hit {
            self.pos += 1;
        }
        hit
    }

    fn term(&mut self) -> Result<(), Error> {
        self.terms += 1;
        if self.terms > MAX_TERMS {
            return Err(TOO_DEEP);
        }
        Ok(())
    }

    fn expr(&mut self) -> Result<Expr, Error> {
        self.nesting += 1;
        if self.nesting > MAX_NESTING {
            return Err(TOO_DEEP);
        }
        let e = self.binary(0);
        self.nesting -= 1;
        e
    }

    fn binary(&mut self, level: usize) -> Result<Expr, Error> {
        let Some(ops) = LEVELS.get(level) else { return self.unary() };
        let mut left = self.binary(level + 1)?;
        while let Some(&op) = ops.iter().find(|op| self.is(op)) {
            self.pos += 1;
            self.term()?;
            let right = self.binary(level + 1)?;
            left = Expr::Binary(op, Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn unary(&mut self) -> Result<Expr, Error> {
        let mut minus = 0usize;
        while self.eat("-") {
            minus += 1;
        }
        let mut e = self.path()?;
        while self.eat("|") {
            self.term()?;
            let right = self.path()?;
            e = Expr::Binary("|", Box::new(e), Box::new(right));
        }
        if minus > 0 {
            e = Expr::Negate(Box::new(e));
            if minus.is_multiple_of(2) {
                e = Expr::Negate(Box::new(e));
            }
        }
        Ok(e)
    }

    fn node_type(name: &str) -> bool {
        matches!(name, "node" | "text" | "comment" | "processing-instruction")
    }

    /// Whether the next tokens start a filter expression rather than a location step.
    fn at_primary(&self) -> bool {
        match self.peek() {
            Some(Token::Num(_) | Token::Lit(_) | Token::Var | Token::Punct("(")) => true,
            Some(Token::Name(prefix, name)) => {
                matches!(self.tokens.get(self.pos + 1), Some(Token::Punct("(")))
                    && !(prefix.is_none() && Self::node_type(name))
            }
            _ => false,
        }
    }

    fn path(&mut self) -> Result<Expr, Error> {
        self.term()?;
        if self.at_primary() {
            let primary = self.primary()?;
            let predicates = self.predicates()?;
            let mut steps = Vec::new();
            if self.is("/") || self.is("//") {
                self.more_steps(&mut steps)?;
            }
            if predicates.is_empty() && steps.is_empty() {
                return Ok(primary);
            }
            return Ok(Expr::Path(Start::Expr(Box::new(primary), predicates), steps));
        }
        let mut steps = Vec::new();
        if self.eat("/") {
            if self.at_step() {
                steps.push(self.step()?);
                self.more_steps(&mut steps)?;
            }
            return Ok(Expr::Path(Start::Root, steps));
        }
        if self.is("//") {
            self.more_steps(&mut steps)?;
            return Ok(Expr::Path(Start::Root, steps));
        }
        steps.push(self.step()?);
        self.more_steps(&mut steps)?;
        Ok(Expr::Path(Start::Context, steps))
    }

    fn at_step(&self) -> bool {
        matches!(self.peek(), Some(Token::Name(..) | Token::Punct("." | ".." | "@")))
    }

    fn more_steps(&mut self, steps: &mut Vec<Step>) -> Result<(), Error> {
        loop {
            if self.eat("//") {
                steps.push(Step { axis: Axis::DescendantOrSelf, test: Test::Node, predicates: Vec::new() });
            } else if !self.eat("/") {
                return Ok(());
            }
            self.term()?;
            steps.push(self.step()?);
        }
    }

    fn step(&mut self) -> Result<Step, Error> {
        if self.eat(".") {
            return Ok(Step { axis: Axis::CurrentNode, test: Test::Node, predicates: Vec::new() });
        }
        if self.eat("..") {
            return Ok(Step { axis: Axis::Parent, test: Test::Node, predicates: Vec::new() });
        }
        let mut axis = Axis::Child;
        if self.eat("@") {
            axis = Axis::Attribute;
        } else if let Some(Token::Name(None, name)) = self.peek()
            && matches!(self.tokens.get(self.pos + 1), Some(Token::Punct("::"))) {
                axis = match name.as_str() {
                    "ancestor" => Axis::Ancestor,
                    "ancestor-or-self" => Axis::AncestorOrSelf,
                    "attribute" => Axis::Attribute,
                    "child" => Axis::Child,
                    "descendant" => Axis::Descendant,
                    "descendant-or-self" => Axis::DescendantOrSelf,
                    "following" => Axis::Following,
                    "following-sibling" => Axis::FollowingSibling,
                    "namespace" => Axis::Namespace,
                    "parent" => Axis::Parent,
                    "preceding" => Axis::Preceding,
                    "preceding-sibling" => Axis::PrecedingSibling,
                    "self" => Axis::CurrentNode,
                    _ => return Err(INVALID),
                };
                self.pos += 2;
            }
        let Some(Token::Name(prefix, name)) = self.peek().cloned() else { return Err(INVALID) };
        self.pos += 1;
        let test = if prefix.is_none() && Self::node_type(&name) && self.eat("(") {
            let test = match name.as_str() {
                "node" => Test::Node,
                "text" => Test::Text,
                "comment" => Test::Comment,
                _ => match self.peek().cloned() {
                    Some(Token::Lit(target)) => {
                        self.pos += 1;
                        Test::Pi(Some(target))
                    }
                    _ => Test::Pi(None),
                },
            };
            if !self.eat(")") {
                return Err(INVALID);
            }
            test
        } else {
            Test::Name(prefix, name)
        };
        let predicates = self.predicates()?;
        Ok(Step { axis, test, predicates })
    }

    fn predicates(&mut self) -> Result<Vec<Expr>, Error> {
        let mut out = Vec::new();
        while self.eat("[") {
            out.push(self.expr()?);
            if !self.eat("]") {
                return Err(Error::Syntax("Invalid predicate"));
            }
        }
        Ok(out)
    }

    fn primary(&mut self) -> Result<Expr, Error> {
        let token = self.peek().cloned().ok_or(INVALID)?;
        self.pos += 1;
        Ok(match token {
            Token::Num(n) => Expr::Number(n),
            Token::Lit(s) => Expr::Literal(s),
            Token::Var => Expr::Variable,
            Token::Punct("(") => {
                let e = self.expr()?;
                if !self.eat(")") {
                    return Err(INVALID);
                }
                e
            }
            Token::Name(prefix, name) => {
                self.pos += 1; // "("
                let mut args = Vec::new();
                if !self.eat(")") {
                    loop {
                        args.push(self.expr()?);
                        if !self.eat(",") {
                            break;
                        }
                    }
                    if !self.eat(")") {
                        return Err(INVALID);
                    }
                }
                Expr::Call(prefix, name, args)
            }
            Token::Punct(_) => return Err(INVALID),
        })
    }
}

/// A compiled expression.
#[derive(Debug, Clone)]
pub struct XPath(Expr);

pub fn compile(expression: &str) -> Result<XPath, Error> {
    let mut p = ExprParser { tokens: lex(expression)?, pos: 0, terms: 0, nesting: 0 };
    let e = p.expr()?;
    if p.pos != p.tokens.len() {
        return Err(INVALID);
    }
    Ok(XPath(e))
}

// ------------------------------------------------------------------ evaluation

/// Format a number as libxml2's `string()` does.
pub fn format_number(n: f64) -> String {
    if n.is_nan() {
        return "NaN".to_string();
    }
    if n.is_infinite() {
        return if n > 0.0 { "Infinity" } else { "-Infinity" }.to_string();
    }
    if n == 0.0 {
        return "0".to_string();
    }
    if n > f64::from(i32::MIN) && n < f64::from(i32::MAX) && n == n.trunc() {
        return format!("{}", n as i64);
    }
    let trim = |s: &str| -> String {
        if s.contains('.') {
            s.trim_end_matches('0').trim_end_matches('.').to_string()
        } else {
            s.to_string()
        }
    };
    let abs = n.abs();
    if !(1e-5..=1e9).contains(&abs) {
        let s = format!("{n:.14e}");
        let (mantissa, exponent) = s.split_once('e').unwrap_or((s.as_str(), "0"));
        let exponent: i32 = exponent.parse().unwrap_or(0);
        let sign = if exponent < 0 { '-' } else { '+' };
        format!("{}e{sign}{:02}", trim(mantissa), exponent.abs())
    } else {
        let integer_place = abs.log10() as i32;
        let digits = if integer_place > 0 { 15 - integer_place - 1 } else { 15 - integer_place };
        trim(&format!("{n:.*}", usize::try_from(digits).unwrap_or(0)))
    }
}

fn parse_number(s: &str) -> f64 {
    let t = s.trim_matches([' ', '\t', '\r', '\n']);
    let body = t.strip_prefix('-').unwrap_or(t);
    let valid = body.chars().any(|c| c.is_ascii_digit())
        && body.chars().all(|c| c.is_ascii_digit() || c == '.')
        && body.matches('.').count() <= 1;
    if valid {
        t.parse().unwrap_or(f64::NAN)
    } else {
        f64::NAN
    }
}

fn round(n: f64) -> f64 {
    if n.is_finite() {
        let r = (n + 0.5).floor();
        if r == 0.0 && n < 0.0 {
            -0.0
        } else {
            r
        }
    } else {
        n
    }
}

/// The namespace nodes of an element: (prefix, URI), `xml` first.
pub fn namespaces(doc: &Doc, id: NodeId) -> Vec<(String, String)> {
    let mut out = vec![("xml".to_string(), XML_NS.to_string())];
    let mut seen: Vec<Option<&str>> = Vec::new();
    let mut at = Some(id);
    while let Some(i) = at {
        for (prefix, uri) in &doc.nodes[i].ns_decls {
            if !seen.contains(&prefix.as_deref()) {
                seen.push(prefix.as_deref());
                if !uri.is_empty() {
                    out.push((prefix.clone().unwrap_or_default(), uri.clone()));
                }
            }
        }
        at = doc.nodes[i].parent;
    }
    out
}

pub fn string_value(doc: &Doc, n: NodeRef) -> String {
    if n.ns > 0 {
        return namespaces(doc, n.id).into_iter().nth(n.ns - 1).map(|(_, u)| u).unwrap_or_default();
    }
    let node = &doc.nodes[n.id];
    match node.kind {
        Kind::Root | Kind::Element => {
            let mut out = String::new();
            let mut stack: Vec<NodeId> = node.children.iter().rev().copied().collect();
            while let Some(id) = stack.pop() {
                let c = &doc.nodes[id];
                if matches!(c.kind, Kind::Text | Kind::CData | Kind::EntityRef) {
                    out.push_str(&c.value);
                }
                stack.extend(c.children.iter().rev());
            }
            out
        }
        _ => node.value.clone(),
    }
}

/// An evaluation over one document.
pub struct Evaluator<'a> {
    pub doc: &'a Doc,
    /// (prefix, URI) pairs the caller declared.
    pub namespaces: &'a [(String, String)],
}

struct Context {
    node: NodeRef,
    position: usize,
    size: usize,
}

impl Evaluator<'_> {
    pub fn evaluate(&self, path: &XPath, node: NodeRef) -> Result<Value, Error> {
        self.eval(&path.0, &Context { node, position: 1, size: 1 })
    }

    pub fn to_string(&self, v: &Value) -> String {
        match v {
            Value::Nodes(n) => n.first().map(|&n| string_value(self.doc, n)).unwrap_or_default(),
            Value::Bool(b) => b.to_string(),
            Value::Num(n) => format_number(*n),
            Value::Str(s) => s.clone(),
        }
    }

    pub fn to_bool(v: &Value) -> bool {
        match v {
            Value::Nodes(n) => !n.is_empty(),
            Value::Bool(b) => *b,
            Value::Num(n) => *n != 0.0 && !n.is_nan(),
            Value::Str(s) => !s.is_empty(),
        }
    }

    pub fn to_number(&self, v: &Value) -> f64 {
        match v {
            Value::Bool(b) => f64::from(u8::from(*b)),
            Value::Num(n) => *n,
            _ => parse_number(&self.to_string(v)),
        }
    }

    fn eval(&self, e: &Expr, ctx: &Context) -> Result<Value, Error> {
        Ok(match e {
            Expr::Literal(s) => Value::Str(s.clone()),
            Expr::Number(n) => Value::Num(*n),
            Expr::Variable => return Err(Error::Eval("Undefined variable")),
            Expr::Negate(x) => Value::Num(-self.to_number(&self.eval(x, ctx)?)),
            Expr::Binary(op, a, b) => self.binary(op, a, b, ctx)?,
            Expr::Call(prefix, name, args) => self.call(prefix.as_deref(), name, args, ctx)?,
            Expr::Path(start, steps) => {
                let mut nodes = match start {
                    Start::Root => vec![NodeRef::node(0)],
                    Start::Context => vec![ctx.node],
                    Start::Expr(primary, predicates) => match self.eval(primary, ctx)? {
                        Value::Nodes(mut nodes) => {
                            for p in predicates {
                                nodes = self.filter(nodes, p)?;
                            }
                            nodes
                        }
                        _ => return Err(WRONG_TYPE),
                    },
                };
                for step in steps {
                    let mut next = Vec::new();
                    for &n in &nodes {
                        let mut found = self.axis(step.axis, n);
                        let mut kept = Vec::with_capacity(found.len());
                        for c in found.drain(..) {
                            if self.matches(step, c)? {
                                kept.push(c);
                            }
                        }
                        for p in &step.predicates {
                            kept = self.filter(kept, p)?;
                        }
                        next.append(&mut kept);
                        if next.len() > 1_000_000 {
                            next.sort_unstable();
                            next.dedup();
                        }
                    }
                    next.sort_unstable();
                    next.dedup();
                    nodes = next;
                }
                Value::Nodes(nodes)
            }
        })
    }

    /// Apply a predicate; `nodes` are in the order positions count.
    fn filter(&self, nodes: Vec<NodeRef>, predicate: &Expr) -> Result<Vec<NodeRef>, Error> {
        let size = nodes.len();
        let mut out = Vec::new();
        for (i, node) in nodes.into_iter().enumerate() {
            let keep = match self.eval(predicate, &Context { node, position: i + 1, size })? {
                Value::Num(n) => n == (i + 1) as f64,
                v => Self::to_bool(&v),
            };
            if keep {
                out.push(node);
            }
        }
        Ok(out)
    }

    fn parent(&self, n: NodeRef) -> Option<NodeRef> {
        if n.ns > 0 {
            Some(NodeRef::node(n.id))
        } else {
            self.doc.nodes[n.id].parent.map(NodeRef::node)
        }
    }

    fn descendants(&self, id: NodeId, out: &mut Vec<NodeRef>) {
        let mut stack: Vec<NodeId> = self.doc.nodes[id].children.iter().rev().copied().collect();
        while let Some(c) = stack.pop() {
            out.push(NodeRef::node(c));
            stack.extend(self.doc.nodes[c].children.iter().rev());
        }
    }

    fn siblings(&self, n: NodeRef) -> (&[NodeId], &[NodeId]) {
        let none: (&[NodeId], &[NodeId]) = (&[], &[]);
        if n.ns > 0 || self.doc.nodes[n.id].kind == Kind::Attribute {
            return none;
        }
        let Some(parent) = self.doc.nodes[n.id].parent else { return none };
        let children = &self.doc.nodes[parent].children;
        match children.binary_search(&n.id) {
            Ok(i) => (&children[..i], &children[i + 1..]),
            Err(_) => none,
        }
    }

    /// The nodes along an axis, nearest first.
    fn axis(&self, axis: Axis, n: NodeRef) -> Vec<NodeRef> {
        let node = &self.doc.nodes[n.id];
        let element = n.ns == 0 && node.kind == Kind::Element;
        let mut out = Vec::new();
        match axis {
            Axis::CurrentNode => out.push(n),
            Axis::Child if n.ns == 0 => out.extend(node.children.iter().map(|&c| NodeRef::node(c))),
            Axis::Descendant | Axis::DescendantOrSelf => {
                if axis == Axis::DescendantOrSelf {
                    out.push(n);
                }
                if n.ns == 0 {
                    self.descendants(n.id, &mut out);
                }
            }
            Axis::Parent => out.extend(self.parent(n)),
            Axis::Ancestor | Axis::AncestorOrSelf => {
                if axis == Axis::AncestorOrSelf {
                    out.push(n);
                }
                let mut at = self.parent(n);
                while let Some(p) = at {
                    out.push(p);
                    at = self.parent(p);
                }
            }
            Axis::Attribute if element => out.extend(node.attrs.iter().map(|&c| NodeRef::node(c))),
            Axis::Namespace if element => {
                out.extend((0..namespaces(self.doc, n.id).len()).map(|i| NodeRef { id: n.id, ns: i + 1 }));
            }
            Axis::FollowingSibling => out.extend(self.siblings(n).1.iter().map(|&c| NodeRef::node(c))),
            Axis::PrecedingSibling => out.extend(self.siblings(n).0.iter().rev().map(|&c| NodeRef::node(c))),
            Axis::Following => {
                let mut at = Some(n);
                while let Some(here) = at {
                    for &s in self.siblings(here).1 {
                        out.push(NodeRef::node(s));
                        self.descendants(s, &mut out);
                    }
                    at = self.parent(here);
                }
            }
            Axis::Preceding => {
                let mut at = Some(n);
                while let Some(here) = at {
                    for &s in self.siblings(here).0.iter().rev() {
                        let mut below = vec![NodeRef::node(s)];
                        self.descendants(s, &mut below);
                        out.extend(below.into_iter().rev());
                    }
                    at = self.parent(here);
                }
            }
            _ => {}
        }
        out.retain(|c| c.ns > 0 || self.doc.nodes[c.id].kind != Kind::Doctype);
        out
    }

    fn resolve(&self, prefix: &str) -> Result<&str, Error> {
        if prefix == "xml" {
            return Ok(XML_NS);
        }
        self.namespaces
            .iter()
            .find(|(p, _)| p == prefix)
            .map(|(_, u)| u.as_str())
            .ok_or(Error::Eval("Undefined namespace prefix"))
    }

    fn matches(&self, step: &Step, n: NodeRef) -> Result<bool, Error> {
        let node = &self.doc.nodes[n.id];
        let kind = |k: Kind| n.ns == 0 && node.kind == k;
        Ok(match &step.test {
            Test::Node => true,
            Test::Text => n.ns == 0 && matches!(node.kind, Kind::Text | Kind::CData),
            Test::Comment => kind(Kind::Comment),
            Test::Pi(target) => kind(Kind::Pi) && target.as_ref().is_none_or(|t| *t == node.name),
            Test::Name(prefix, local) => {
                if step.axis == Axis::Namespace {
                    return Ok(local == "*"
                        || namespaces(self.doc, n.id).get(n.ns - 1).is_some_and(|(p, _)| p == local));
                }
                let principal = if step.axis == Axis::Attribute { Kind::Attribute } else { Kind::Element };
                if !kind(principal) {
                    return Ok(false);
                }
                match prefix {
                    Some(p) => {
                        let uri = self.resolve(p)?;
                        node.uri == uri && (local == "*" || node.name == *local)
                    }
                    None => local == "*" || (node.uri.is_empty() && node.name == *local),
                }
            }
        })
    }

    fn compare(&self, op: &str, a: &Value, b: &Value) -> bool {
        let numbers = |x: f64, y: f64| match op {
            "=" => x == y,
            "!=" => x != y,
            "<" => x < y,
            "<=" => x <= y,
            ">" => x > y,
            _ => x >= y,
        };
        let equality = matches!(op, "=" | "!=");
        let strings = |x: &str, y: &str| {
            if equality {
                (x == y) == (op == "=")
            } else {
                numbers(parse_number(x), parse_number(y))
            }
        };
        match (a, b) {
            (Value::Nodes(x), Value::Nodes(y)) => {
                let y: Vec<String> = y.iter().map(|&n| string_value(self.doc, n)).collect();
                x.iter().any(|&n| {
                    let s = string_value(self.doc, n);
                    y.iter().any(|t| strings(&s, t))
                })
            }
            (Value::Nodes(_), Value::Bool(v)) => numbers(f64::from(u8::from(Self::to_bool(a))), f64::from(u8::from(*v))),
            (Value::Bool(v), Value::Nodes(_)) => numbers(f64::from(u8::from(*v)), f64::from(u8::from(Self::to_bool(b)))),
            (Value::Nodes(x), other) => x.iter().any(|&n| {
                let s = string_value(self.doc, n);
                match other {
                    Value::Str(t) => strings(&s, t),
                    _ => numbers(parse_number(&s), self.to_number(other)),
                }
            }),
            (other, Value::Nodes(y)) => y.iter().any(|&n| {
                let s = string_value(self.doc, n);
                match other {
                    Value::Str(t) => strings(t, &s),
                    _ => numbers(self.to_number(other), parse_number(&s)),
                }
            }),
            _ if equality => {
                if matches!(a, Value::Bool(_)) || matches!(b, Value::Bool(_)) {
                    (Self::to_bool(a) == Self::to_bool(b)) == (op == "=")
                } else if matches!(a, Value::Num(_)) || matches!(b, Value::Num(_)) {
                    numbers(self.to_number(a), self.to_number(b))
                } else {
                    strings(&self.to_string(a), &self.to_string(b))
                }
            }
            _ => numbers(self.to_number(a), self.to_number(b)),
        }
    }

    fn binary(&self, op: &str, a: &Expr, b: &Expr, ctx: &Context) -> Result<Value, Error> {
        let left = self.eval(a, ctx)?;
        if op == "or" || op == "and" {
            let l = Self::to_bool(&left);
            if l == (op == "or") {
                return Ok(Value::Bool(l));
            }
            return Ok(Value::Bool(Self::to_bool(&self.eval(b, ctx)?)));
        }
        let right = self.eval(b, ctx)?;
        Ok(match op {
            "|" => match (left, right) {
                (Value::Nodes(mut x), Value::Nodes(y)) => {
                    x.extend(y);
                    x.sort_unstable();
                    x.dedup();
                    Value::Nodes(x)
                }
                _ => return Err(WRONG_TYPE),
            },
            "+" => Value::Num(self.to_number(&left) + self.to_number(&right)),
            "-" => Value::Num(self.to_number(&left) - self.to_number(&right)),
            "*" => Value::Num(self.to_number(&left) * self.to_number(&right)),
            "div" => Value::Num(self.to_number(&left) / self.to_number(&right)),
            "mod" => Value::Num(self.to_number(&left) % self.to_number(&right)),
            _ => Value::Bool(self.compare(op, &left, &right)),
        })
    }

    fn call(&self, prefix: Option<&str>, name: &str, args: &[Expr], ctx: &Context) -> Result<Value, Error> {
        if prefix.is_some() {
            return Err(Error::Eval("Unregistered function"));
        }
        let (min, max) = match name {
            "last" | "position" | "true" | "false" => (0, 0),
            "local-name" | "namespace-uri" | "name" | "string" | "string-length" | "normalize-space" | "number" => (0, 1),
            "count" | "id" | "boolean" | "not" | "lang" | "sum" | "floor" | "ceiling" | "round" => (1, 1),
            "starts-with" | "contains" | "substring-before" | "substring-after" => (2, 2),
            "substring" => (2, 3),
            "translate" => (3, 3),
            "concat" => (2, usize::MAX),
            _ => return Err(Error::Eval("Unregistered function")),
        };
        if args.len() < min || args.len() > max {
            return Err(ARITY);
        }
        let values = args.iter().map(|a| self.eval(a, ctx)).collect::<Result<Vec<_>, _>>()?;
        let context = || Value::Nodes(vec![ctx.node]);
        let s = |i: usize| values.get(i).map(|v| self.to_string(v)).unwrap_or_default();
        let subject = || values.first().cloned().unwrap_or_else(context);
        let nodes = |v: &Value| match v {
            Value::Nodes(n) => Ok(n.clone()),
            _ => Err(WRONG_TYPE),
        };
        Ok(match name {
            "last" => Value::Num(ctx.size as f64),
            "position" => Value::Num(ctx.position as f64),
            "true" => Value::Bool(true),
            "false" => Value::Bool(false),
            "count" => Value::Num(nodes(&subject())?.len() as f64),
            "sum" => Value::Num(nodes(&subject())?.iter().map(|&n| parse_number(&string_value(self.doc, n))).sum()),
            "local-name" | "namespace-uri" | "name" => {
                let first = nodes(&subject())?.first().copied();
                Value::Str(match first {
                    None => String::new(),
                    Some(n) if n.ns > 0 => match name {
                        "namespace-uri" => String::new(),
                        _ => namespaces(self.doc, n.id).into_iter().nth(n.ns - 1).map(|(p, _)| p).unwrap_or_default(),
                    },
                    Some(n) => {
                        let node = &self.doc.nodes[n.id];
                        match (name, &node.kind) {
                            ("namespace-uri", Kind::Element | Kind::Attribute) => node.uri.clone(),
                            ("local-name", Kind::Element | Kind::Attribute | Kind::Pi) => node.name.clone(),
                            ("name", Kind::Element | Kind::Attribute | Kind::Pi) => node.qname(),
                            _ => String::new(),
                        }
                    }
                })
            }
            "id" => {
                let wanted: Vec<String> = match &values[0] {
                    Value::Nodes(n) => n.iter().map(|&n| string_value(self.doc, n)).collect(),
                    v => vec![self.to_string(v)],
                };
                let wanted: Vec<&str> = wanted.iter().flat_map(|w| w.split_ascii_whitespace()).collect();
                let mut found = Vec::new();
                for (i, node) in self.doc.nodes.iter().enumerate() {
                    if node.kind == Kind::Attribute && node.uri == XML_NS && node.name == "id" && wanted.contains(&node.value.as_str()) {
                        found.extend(self.parent(NodeRef::node(i)));
                    }
                }
                Value::Nodes(found)
            }
            "string" => Value::Str(self.to_string(&subject())),
            "concat" => Value::Str((0..values.len()).map(s).collect()),
            "starts-with" => Value::Bool(s(0).starts_with(&s(1))),
            "contains" => Value::Bool(s(0).contains(&s(1))),
            "substring-before" => {
                let (a, b) = (s(0), s(1));
                Value::Str(a.find(&b).map(|i| a[..i].to_string()).unwrap_or_default())
            }
            "substring-after" => {
                let (a, b) = (s(0), s(1));
                Value::Str(a.find(&b).map(|i| a[i + b.len()..].to_string()).unwrap_or_default())
            }
            "substring" => {
                let start = round(self.to_number(&values[1]));
                let end = values.get(2).map_or(f64::INFINITY, |v| start + round(self.to_number(v)));
                Value::Str(
                    s(0).chars()
                        .enumerate()
                        .filter(|(i, _)| {
                            let p = (i + 1) as f64;
                            p >= start && p < end
                        })
                        .map(|(_, c)| c)
                        .collect(),
                )
            }
            "string-length" => Value::Num(self.to_string(&subject()).chars().count() as f64),
            "normalize-space" => Value::Str(
                self.to_string(&subject())
                    .split([' ', '\t', '\r', '\n'])
                    .filter(|w| !w.is_empty())
                    .collect::<Vec<_>>()
                    .join(" "),
            ),
            "translate" => {
                let from: Vec<char> = s(1).chars().collect();
                let to: Vec<char> = s(2).chars().collect();
                Value::Str(
                    s(0).chars()
                        .filter_map(|c| match from.iter().position(|&f| f == c) {
                            Some(i) => to.get(i).copied(),
                            None => Some(c),
                        })
                        .collect(),
                )
            }
            "boolean" => Value::Bool(Self::to_bool(&values[0])),
            "not" => Value::Bool(!Self::to_bool(&values[0])),
            "lang" => {
                let wanted = s(0).to_ascii_lowercase();
                let mut at = Some(ctx.node);
                let mut found = false;
                while let Some(n) = at {
                    let lang = self.doc.nodes[n.id].attrs.iter().map(|&a| &self.doc.nodes[a]).find(|a| a.uri == XML_NS && a.name == "lang");
                    if let Some(a) = lang {
                        let v = a.value.to_ascii_lowercase();
                        found = v == wanted || v.strip_prefix(&wanted).is_some_and(|r| r.starts_with('-'));
                        break;
                    }
                    at = self.parent(n);
                }
                Value::Bool(found)
            }
            "number" => Value::Num(self.to_number(&subject())),
            "floor" => Value::Num(self.to_number(&values[0]).floor()),
            "ceiling" => Value::Num(self.to_number(&values[0]).ceil()),
            _ => Value::Num(round(self.to_number(&values[0]))),
        })
    }
}
