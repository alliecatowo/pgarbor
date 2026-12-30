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
        format!("{}e{sign}{:02}", trim(mantissa), exponent.unsigned_abs())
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

#[path = "xpath_eval.rs"]
mod xpath_eval;
pub use self::xpath_eval::Evaluator;
