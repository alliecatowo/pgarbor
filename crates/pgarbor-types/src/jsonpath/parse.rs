//! jsonpath grammar (PG `jsonpath_gram.y`), including the checks `jsonpath_in` makes afterwards.
use super::lexer::{lex, syntax, Lexed, Tok};
use super::{Arith, Cmp, JsonPath, Method, Node, Step};
use crate::numeric::io::parse_numeric;
use pgarbor_common::{PgError, Result, SqlState};

const MAX_DEPTH: u32 = 128;
/// Most binary operators in one left-deep chain, which bounds its height (PostgreSQL accepts a
/// flat chain of 10000 and reports a stack overflow at 30000).
const MAX_OPERATORS: u32 = 16_000;

fn depth_error() -> PgError {
    PgError::new(SqlState::STATEMENT_TOO_COMPLEX, "stack depth limit exceeded").with_hint(
        "Increase the configuration parameter \"max_stack_depth\" (currently 2048kB), after ensuring the platform's stack depth limit is adequate.",
    )
}

/// Parse a `jsonpath` literal.
pub fn parse(src: &str) -> Result<JsonPath> {
    if src.trim_matches([' ', '\t', '\n', '\r', '\x0c']).is_empty() {
        return Err(PgError::new(
            SqlState::INVALID_TEXT_REPRESENTATION,
            format!("invalid input syntax for type jsonpath: \"{src}\""),
        ));
    }
    let mut p = Parser { toks: lex(src)?, pos: 0, depth: 0 };
    let strict = if p.eat_word("strict") {
        true
    } else {
        p.eat_word("lax");
        false
    };
    let expr = p.or()?;
    if p.peek() != &Tok::End {
        return Err(p.error());
    }
    check(&expr, false, false)?;
    Ok(JsonPath { strict, expr })
}

/// `@` outside a filter and `last` outside a subscript are rejected (PG `flattenJsonPathParseItem`).
fn check(node: &Node, in_filter: bool, in_subscript: bool) -> Result<()> {
    let go = |n: &Node| check(n, in_filter, in_subscript);
    if node.operands().is_some() {
        let mut rights = Vec::new();
        let mut left = node;
        while let Some((a, b)) = left.operands() {
            rights.push(b);
            left = a;
        }
        go(left)?;
        return rights.into_iter().rev().try_for_each(go);
    }
    match node {
        Node::Current if !in_filter => Err(syntax("@ is not allowed in root expressions")),
        Node::Last if !in_subscript => Err(syntax("LAST is allowed only in array subscripts")),
        Node::Not(a) | Node::IsUnknown(a) | Node::Exists(a) | Node::Plus(a) | Node::Minus(a) => go(a),
        Node::LikeRegex { expr, .. } => go(expr),
        Node::Chain(head, steps) => {
            go(head)?;
            for step in steps {
                match step {
                    Step::Filter(f) => check(f, true, in_subscript)?,
                    Step::Index(list) => {
                        for (from, to) in list {
                            check(from, in_filter, true)?;
                            if let Some(to) = to {
                                check(to, in_filter, true)?;
                            }
                        }
                    }
                    _ => {}
                }
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn left_chain_depth(mut node: &Node) -> u32 {
    let mut depth = 0;
    while let Some((left, _)) = node.operands() {
        depth += 1;
        node = left;
    }
    depth
}

fn push_operator(operators: &mut u32) -> Result<()> {
    *operators += 1;
    if *operators > MAX_OPERATORS {
        return Err(depth_error());
    }
    Ok(())
}

struct Parser {
    toks: Vec<Lexed>,
    pos: usize,
    depth: u32,
}

impl Parser {
    fn peek(&self) -> &Tok {
        self.toks.get(self.pos).map_or(&Tok::End, |t| &t.tok)
    }
    fn peek_at(&self, n: usize) -> &Tok {
        self.toks.get(self.pos + n).map_or(&Tok::End, |t| &t.tok)
    }
    fn bump(&mut self) -> Tok {
        let t = self.peek().clone();
        self.pos += 1;
        t
    }
    fn error(&self) -> PgError {
        match self.toks.get(self.pos) {
            Some(t) if t.tok != Tok::End => syntax(format!("syntax error at or near \"{}\" of jsonpath input", t.text)),
            _ => syntax("syntax error at end of jsonpath input"),
        }
    }
    fn eat(&mut self, p: &str) -> bool {
        if matches!(self.peek(), Tok::Punct(q) if *q == p) {
            self.pos += 1;
            return true;
        }
        false
    }
    fn expect(&mut self, p: &str) -> Result<()> {
        if self.eat(p) { Ok(()) } else { Err(self.error()) }
    }
    fn is_word(&self, n: usize, w: &str) -> bool {
        matches!(self.peek_at(n), Tok::Word(x) if x.eq_ignore_ascii_case(w))
    }
    fn eat_word(&mut self, w: &str) -> bool {
        if self.is_word(0, w) {
            self.pos += 1;
            return true;
        }
        false
    }
    fn expect_word(&mut self, w: &str) -> Result<()> {
        if self.eat_word(w) { Ok(()) } else { Err(self.error()) }
    }
    fn string(&mut self) -> Result<String> {
        match self.peek().clone() {
            Tok::Str(s) => {
                self.pos += 1;
                Ok(s)
            }
            _ => Err(self.error()),
        }
    }

    /// Both operands of `&&` / `||` / `!` must be predicates; arithmetic and comparisons take values.
    fn predicate(&self, n: Node) -> Result<Node> {
        if n.is_predicate() { Ok(n) } else { Err(self.error()) }
    }
    fn value(&self, n: Node) -> Result<Node> {
        if n.is_predicate() { Err(self.error()) } else { Ok(n) }
    }

    fn or(&mut self) -> Result<Node> {
        let mut left = self.and()?;
        let mut operators = left_chain_depth(&left);
        while matches!(self.peek(), Tok::Punct("||")) {
            push_operator(&mut operators)?;
            left = self.predicate(left)?;
            self.pos += 1;
            let right = self.and()?;
            left = Node::Or(Box::new(left), Box::new(self.predicate(right)?));
        }
        Ok(left)
    }

    fn and(&mut self) -> Result<Node> {
        let mut left = self.comparison()?;
        let mut operators = left_chain_depth(&left);
        while matches!(self.peek(), Tok::Punct("&&")) {
            push_operator(&mut operators)?;
            left = self.predicate(left)?;
            self.pos += 1;
            let right = self.comparison()?;
            left = Node::And(Box::new(left), Box::new(self.predicate(right)?));
        }
        Ok(left)
    }

    fn comparison(&mut self) -> Result<Node> {
        if self.eat("!") {
            // `!` applies to `(predicate)` or `exists (path)`.
            let inner = if self.is_word(0, "exists") {
                self.primary()?
            } else {
                self.expect("(")?;
                let inner = self.nested()?;
                let inner = self.predicate(inner)?;
                self.expect(")")?;
                inner
            };
            return Ok(Node::Not(Box::new(inner)));
        }
        let left = self.additive()?;
        let cmp = match self.peek() {
            Tok::Punct("==") => Some(Cmp::Eq),
            Tok::Punct("!=" | "<>") => Some(Cmp::Ne),
            Tok::Punct("<") => Some(Cmp::Lt),
            Tok::Punct("<=") => Some(Cmp::Le),
            Tok::Punct(">") => Some(Cmp::Gt),
            Tok::Punct(">=") => Some(Cmp::Ge),
            _ => None,
        };
        if let Some(op) = cmp {
            let left = self.value(left)?;
            self.pos += 1;
            let right = self.additive()?;
            return Ok(Node::Compare(op, Box::new(left), Box::new(self.value(right)?)));
        }
        if self.is_word(0, "starts") {
            let left = self.value(left)?;
            self.pos += 1;
            self.expect_word("with")?;
            let right = match self.peek().clone() {
                Tok::Str(s) => Node::String(s),
                Tok::Variable(v) => Node::Variable(v),
                _ => return Err(self.error()),
            };
            self.pos += 1;
            return Ok(Node::StartsWith(Box::new(left), Box::new(right)));
        }
        if self.is_word(0, "like_regex") {
            let left = self.value(left)?;
            self.pos += 1;
            let pattern = self.string()?;
            let flags = if self.eat_word("flag") { self.string()? } else { String::new() };
            let flags = regex_flags(&flags)?;
            crate::jsonpath::exec::compile_regex(&pattern, &flags)?;
            return Ok(Node::LikeRegex { expr: Box::new(left), pattern, flags });
        }
        Ok(left)
    }

    fn additive(&mut self) -> Result<Node> {
        let mut left = self.multiplicative()?;
        let mut operators = left_chain_depth(&left);
        loop {
            let op = match self.peek() {
                Tok::Punct("+") => Arith::Add,
                Tok::Punct("-") => Arith::Sub,
                _ => return Ok(left),
            };
            push_operator(&mut operators)?;
            left = self.value(left)?;
            self.pos += 1;
            let right = self.multiplicative()?;
            left = Node::Arith(op, Box::new(left), Box::new(self.value(right)?));
        }
    }

    fn multiplicative(&mut self) -> Result<Node> {
        let mut left = self.unary()?;
        let mut operators = left_chain_depth(&left);
        loop {
            let op = match self.peek() {
                Tok::Punct("*") => Arith::Mul,
                Tok::Punct("/") => Arith::Div,
                Tok::Punct("%") => Arith::Mod,
                _ => return Ok(left),
            };
            push_operator(&mut operators)?;
            left = self.value(left)?;
            self.pos += 1;
            let right = self.unary()?;
            left = Node::Arith(op, Box::new(left), Box::new(self.value(right)?));
        }
    }

    fn unary(&mut self) -> Result<Node> {
        let minus = match self.peek() {
            Tok::Punct("+") => false,
            Tok::Punct("-") => true,
            _ => return self.accessors(),
        };
        self.pos += 1;
        self.enter()?;
        let inner = self.unary()?;
        self.depth -= 1;
        let inner = self.value(inner)?;
        // PG folds a sign into a numeric literal.
        Ok(match inner {
            Node::Number(n) if minus => Node::Number(crate::numeric::arith::neg(&n)?),
            Node::Number(n) => Node::Number(n),
            other if minus => Node::Minus(Box::new(other)),
            other => Node::Plus(Box::new(other)),
        })
    }

    fn enter(&mut self) -> Result<()> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err(depth_error());
        }
        Ok(())
    }

    /// A parenthesized or bracketed sub-expression.
    fn nested(&mut self) -> Result<Node> {
        self.enter()?;
        let n = self.or();
        self.depth -= 1;
        n
    }

    fn primary(&mut self) -> Result<Node> {
        if self.is_word(0, "exists") && matches!(self.peek_at(1), Tok::Punct("(")) {
            self.pos += 2;
            let inner = self.nested()?;
            let inner = self.value(inner)?;
            self.expect(")")?;
            return Ok(Node::Exists(Box::new(inner)));
        }
        let node = match self.peek().clone() {
            Tok::Punct("$") => Node::Root,
            Tok::Punct("@") => Node::Current,
            Tok::Punct("(") => {
                self.pos += 1;
                let inner = self.nested()?;
                self.expect(")")?;
                if self.is_word(0, "is") {
                    let inner = self.predicate(inner)?;
                    self.pos += 1;
                    self.expect_word("unknown")?;
                    return Ok(Node::IsUnknown(Box::new(inner)));
                }
                return Ok(inner);
            }
            Tok::Str(s) => Node::String(s),
            Tok::Variable(v) => Node::Variable(v),
            Tok::Number(n) => Node::Number(parse_numeric(&n)?),
            Tok::Word(w) if w == "null" => Node::Null,
            Tok::Word(w) if w == "true" => Node::Bool(true),
            Tok::Word(w) if w == "false" => Node::Bool(false),
            Tok::Word(w) if w.eq_ignore_ascii_case("last") => Node::Last,
            _ => return Err(self.error()),
        };
        self.pos += 1;
        Ok(node)
    }

    fn accessors(&mut self) -> Result<Node> {
        let head = self.primary()?;
        let mut steps = Vec::new();
        loop {
            if self.eat("?") {
                self.expect("(")?;
                let p = self.nested()?;
                let p = self.predicate(p)?;
                self.expect(")")?;
                steps.push(Step::Filter(Box::new(p)));
            } else if self.eat("[") {
                if self.eat("*") {
                    steps.push(Step::AnyArray);
                } else {
                    let mut list = Vec::new();
                    loop {
                        let from = self.nested()?;
                        let from = self.value(from)?;
                        let to = if self.eat_word("to") {
                            let to = self.nested()?;
                            Some(self.value(to)?)
                        } else {
                            None
                        };
                        list.push((from, to));
                        if !self.eat(",") {
                            break;
                        }
                    }
                    steps.push(Step::Index(list));
                }
                self.expect("]")?;
            } else if self.eat(".") {
                steps.push(self.member()?);
            } else {
                break;
            }
        }
        if steps.is_empty() {
            return Ok(head);
        }
        // `(predicate) accessor` is allowed; a parenthesized chain continues the same chain.
        Ok(match head {
            Node::Chain(h, mut first) => {
                first.append(&mut steps);
                Node::Chain(h, first)
            }
            head => Node::Chain(Box::new(head), steps),
        })
    }

    fn member(&mut self) -> Result<Step> {
        if self.eat("*") {
            return Ok(Step::AnyKey);
        }
        if self.eat("**") {
            if !self.eat("{") {
                return Ok(Step::Any(0, u32::MAX));
            }
            let first = self.level()?;
            let last = if self.eat_word("to") { self.level()? } else { first };
            self.expect("}")?;
            return Ok(Step::Any(first, last));
        }
        match self.peek().clone() {
            Tok::Str(s) => {
                self.pos += 1;
                Ok(Step::Key(s))
            }
            Tok::Word(w) => {
                self.pos += 1;
                if !matches!(self.peek(), Tok::Punct("(")) {
                    return Ok(Step::Key(w));
                }
                let Some(method) = self.method(&w)? else { return Err(self.error()) };
                Ok(Step::Method(method))
            }
            _ => Err(self.error()),
        }
    }

    fn level(&mut self) -> Result<u32> {
        if self.eat_word("last") {
            return Ok(u32::MAX);
        }
        match self.peek().clone() {
            Tok::Number(n) => {
                let v = n.parse::<u32>().map_err(|_| self.error())?;
                self.pos += 1;
                Ok(v)
            }
            _ => Err(self.error()),
        }
    }

    fn int_arg(&mut self) -> Result<crate::numeric::Numeric> {
        let minus = !self.eat("+") && self.eat("-");
        match self.peek().clone() {
            Tok::Number(n) if n.bytes().all(|b| b.is_ascii_digit()) => {
                self.pos += 1;
                let v = parse_numeric(&n)?;
                if minus { crate::numeric::arith::neg(&v) } else { Ok(v) }
            }
            _ => Err(self.error()),
        }
    }

    fn precision(&mut self) -> Result<Option<u32>> {
        match self.peek().clone() {
            Tok::Number(n) => {
                let v = n.parse::<u32>().map_err(|_| self.error())?;
                self.pos += 1;
                Ok(Some(v))
            }
            _ => Ok(None),
        }
    }

    /// `name(...)` with the opening parenthesis still to be read.
    fn method(&mut self, name: &str) -> Result<Option<Method>> {
        let lower = name.to_ascii_lowercase();
        let open = self.pos;
        self.expect("(")?;
        let method = match lower.as_str() {
            "type" => Method::Type,
            "size" => Method::Size,
            "double" => Method::Double,
            "ceiling" => Method::Ceiling,
            "floor" => Method::Floor,
            "abs" => Method::Abs,
            "keyvalue" => Method::KeyValue,
            "bigint" => Method::BigInt,
            "boolean" => Method::Boolean,
            "integer" => Method::Integer,
            "number" => Method::Number,
            "string" => Method::StringOf,
            "date" => Method::Date,
            "decimal" => {
                let mut precision = None;
                let mut scale = None;
                if !matches!(self.peek(), Tok::Punct(")")) {
                    precision = Some(self.int_arg()?);
                    if self.eat(",") {
                        scale = Some(self.int_arg()?);
                    }
                }
                Method::Decimal(precision, scale)
            }
            "datetime" => Method::Datetime(match self.peek().clone() {
                Tok::Str(s) => {
                    self.pos += 1;
                    Some(s)
                }
                _ => None,
            }),
            "time" => Method::Time(self.precision()?),
            "time_tz" => Method::TimeTz(self.precision()?),
            "timestamp" => Method::Timestamp(self.precision()?),
            "timestamp_tz" => Method::TimestampTz(self.precision()?),
            _ => {
                self.pos = open;
                return Ok(None);
            }
        };
        self.expect(")")?;
        Ok(Some(method))
    }
}

/// Validate `like_regex` flags and put them in PG's output order.
fn regex_flags(flags: &str) -> Result<String> {
    if let Some(bad) = flags.chars().find(|c| !"ismxq".contains(*c)) {
        return Err(PgError::new(SqlState::SYNTAX_ERROR, "invalid input syntax for type jsonpath")
            .with_detail(format!("Unrecognized flag character \"{bad}\" in LIKE_REGEX predicate.")));
    }
    if flags.contains('x') && !flags.contains('q') {
        return Err(PgError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            "XQuery \"x\" flag (expanded regular expressions) is not implemented",
        ));
    }
    Ok("ismxq".chars().filter(|c| flags.contains(*c)).collect())
}
