//! Depth of parsed statements.
//!
//! `sqlparser` counts its own recursion, but builds `a + b + c ...` in a loop: one level of tree per
//! operator with nothing counted, and no limit. Everything that parses SQL gets its parser from
//! [`parser`], which bounds the depth of what can come out by the tokens going in, and passes the tree
//! to [`limit`], after which
//! * `a OR b OR c ...` (and AND) of any length has a depth of about log2(length): the tree is
//!   regrouped without parentheses, which the binder flattens into the one list PG's grammar makes;
//! * nothing else is deeper than [`MAX_DEPTH`] (54001).
use std::ops::ControlFlow;

use pgarbor_common::stack::{depth_error, heavy_use, scaled};
use pgarbor_common::{Result, SqlState};
use sqlparser::ast::{BinaryOperator, Expr, ObjectNamePart, Query, Select, SetExpr, TableFactor, TableWithJoins, Value, VisitMut, VisitorMut};
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::keywords::Keyword;
use sqlparser::parser::Parser;
use sqlparser::tokenizer::{Token, TokenWithSpan};

/// Levels of recursion `sqlparser` may use. PG's grammar stops at 10000 open symbols
/// (`YYMAXDEPTH`), and a deparsed definition has a pair of parentheses per operator.
const MAX_RECURSION: usize = if cfg!(target_family = "wasm") { 400 } else { 10_000 };

/// Deepest tree the passes after the parser are given. PG gets furthest with a chain of casts that do
/// nothing, 11884 of them; the binder applies the limits of the other constructs.
const MAX_DEPTH: usize = if cfg!(target_family = "wasm") { 400 } else { 12_000 };

/// Longest path through the tokens of a statement (see [`check_tokens`]). The tree may be this deep
/// inside the parser, where the only recursion over it is the drop after a syntax error.
const MAX_PATH: usize = if cfg!(target_family = "wasm") { 4_000 } else { 1_000_000 };

/// Operands of one AND/OR chain that are left as parsed; more than a regrouped chain is deep.
const SHORT_CHAIN: usize = 64;

/// A parser over `tokens`. 54001 when they could nest too deeply for it.
pub(crate) fn parser<'a>(dialect: &'a PostgreSqlDialect, tokens: Vec<TokenWithSpan>) -> Result<Parser<'a>> {
    check_tokens(&tokens)?;
    Ok(Parser::new(dialect).with_recursion_limit(scaled(MAX_RECURSION)).with_tokens_with_locations(tokens))
}

/// 54001 when `tokens` cannot become a tree of an allowed depth.
pub(crate) fn check_tokens(tokens: &[TokenWithSpan]) -> Result<()> {
    let max_symbols = scaled(MAX_RECURSION);
    let mut at = Nesting::default();
    let mut previous = &Token::EOF;
    let mut most_symbols = 0;
    for t in tokens {
        let keyword = match &t.token {
            Token::Whitespace(_) => continue,
            // `case` is also a label or a field name.
            Token::Word(w) if w.quote_style.is_none() && !names_follow(previous) => w.keyword,
            _ => Keyword::NoKeyword,
        };
        previous = &t.token;
        match (&t.token, keyword) {
            (Token::LParen | Token::LBracket | Token::LBrace, _) => at.open(1),
            (_, Keyword::CASE) => at.open(CASE_SYMBOLS),
            (Token::RParen | Token::RBracket | Token::RBrace, _) => {
                at.close();
                at.operand();
            }
            (_, Keyword::END) if at.level.opened == CASE_SYMBOLS => {
                at.close();
                at.operand();
            }
            // Binary ones as well: they are open before their right operand.
            (Token::Minus | Token::Plus | Token::Tilde, _) | (_, Keyword::NOT) => {
                at.level.tokens += 1;
                at.level.prefix += 1;
                at.symbols += 1;
            }
            (Token::Comma | Token::SemiColon, _) => at.separate(),
            _ => {
                at.level.tokens += 1;
                at.operand();
            }
        }
        if at.symbols > max_symbols {
            return Err(depth_error());
        }
        most_symbols = most_symbols.max(at.symbols);
    }
    while !at.outer.is_empty() {
        at.close();
    }
    let path = at.level.path();
    // The parser recurses per symbol, and dropping a tree per operator, without a `stack::check`.
    if most_symbols > ORDINARY_SYMBOLS || path > ORDINARY_PATH {
        heavy_use();
    }
    if path > scaled(MAX_PATH) { Err(depth_error()) } else { Ok(()) }
}

/// Whether any word after `t` is a name, reserved or not.
fn names_follow(t: &Token) -> bool {
    match t {
        Token::Period => true,
        Token::Word(w) => w.quote_style.is_none() && w.keyword == Keyword::AS,
        _ => false,
    }
}

/// Up to these, parsing and dropping a statement takes well below 1MB of stack.
const ORDINARY_SYMBOLS: usize = 50;
const ORDINARY_PATH: usize = 2_000;

/// Symbols a CASE leaves on the stack of PG's grammar while the CASE in its result is read.
const CASE_SYMBOLS: usize = 5;

/// Position in the brackets and CASEs of a statement.
///
/// Every level of a tree takes a token, and what a comma, a semicolon or a pair of brackets separates
/// is not on the same path from the root to a leaf, so the longest such path bounds the depth.
#[derive(Default)]
struct Nesting {
    outer: Vec<Level>,
    level: Level,
    /// What PG's grammar would have on its stack at least: open brackets, CASEs and prefix operators.
    symbols: usize,
}

/// One open bracket or CASE, or the statement itself.
#[derive(Default)]
struct Level {
    /// Symbols that opened it.
    opened: usize,
    /// Prefix operators still without their operand.
    prefix: usize,
    /// Tokens, and the longest path in a nested level, since the last separator.
    tokens: usize,
    nested: usize,
    /// The longest path before it.
    longest: usize,
}

impl Level {
    fn path(&self) -> usize {
        self.longest.max(self.tokens + self.nested)
    }
}

impl Nesting {
    fn open(&mut self, opened: usize) {
        self.symbols += opened;
        self.level.tokens += 1;
        let level = std::mem::replace(&mut self.level, Level { opened, ..Level::default() });
        self.outer.push(level);
    }

    fn close(&mut self) {
        if let Some(parent) = self.outer.pop() {
            let level = std::mem::replace(&mut self.level, parent);
            self.symbols -= level.opened + level.prefix;
            self.level.nested = self.level.nested.max(level.path());
        }
    }

    /// The operand of the prefix operators is complete.
    fn operand(&mut self) {
        self.symbols -= std::mem::take(&mut self.level.prefix);
    }

    fn separate(&mut self) {
        self.operand();
        self.level = Level { opened: self.level.opened, longest: self.level.path(), ..Level::default() };
    }
}

/// The text of a definition about to be stored, if it can be read back; 54001 if not. Deparsing puts
/// parentheses around every operator, so the text can nest deeper than the statement it came from.
pub(crate) fn readable<T>(sql: String, parse: impl FnOnce(&str) -> Result<T>) -> Result<String> {
    // Every level takes at least a character.
    if sql.len() >= MAX_RECURSION {
        match parse(&sql) {
            Err(e) if e.sqlstate == SqlState::STATEMENT_TOO_COMPLEX => return Err(e),
            // Any other error is for whoever uses the definition to report.
            _ => {}
        }
    }
    Ok(sql)
}

/// Regroup long AND/OR chains; 54001 for a tree deeper than [`MAX_DEPTH`] (module docs).
pub(crate) fn limit<T: VisitMut>(tree: &mut T) -> Result<()> {
    match tree.visit(&mut Limiter { depth: 0, max: scaled(MAX_DEPTH) }) {
        ControlFlow::Continue(()) => Ok(()),
        ControlFlow::Break(TooDeep) => Err(depth_error()),
    }
}

struct TooDeep;

struct Limiter {
    depth: usize,
    max: usize,
}

impl Limiter {
    fn enter(&mut self) -> ControlFlow<TooDeep> {
        self.depth += 1;
        if self.depth > self.max {
            return ControlFlow::Break(TooDeep);
        }
        ControlFlow::Continue(())
    }
}

impl VisitorMut for Limiter {
    type Break = TooDeep;

    fn pre_visit_expr(&mut self, e: &mut Expr) -> ControlFlow<TooDeep> {
        regroup(e);
        self.enter()
    }

    fn post_visit_expr(&mut self, _: &mut Expr) -> ControlFlow<TooDeep> {
        self.depth -= 1;
        ControlFlow::Continue(())
    }

    fn pre_visit_query(&mut self, q: &mut Query) -> ControlFlow<TooDeep> {
        // The visitor has no call for a set operation, and `a UNION b UNION c ...` is a chain too.
        let mut operations = 0;
        let mut body = q.body.as_ref();
        while let SetExpr::SetOperation { left, .. } = body {
            operations += 1;
            body = left;
        }
        if operations > self.max {
            return ControlFlow::Break(TooDeep);
        }
        self.enter()
    }

    fn pre_visit_select(&mut self, s: &mut Select) -> ControlFlow<TooDeep> {
        let placeholder = |t: &TableWithJoins| match &t.relation {
            TableFactor::Table { name, .. } => matches!(name.0.as_slice(),
                [ObjectNamePart::Identifier(id)] if id.value == crate::parser::NO_FROM_MARKER),
            _ => false,
        };
        if s.from.first().is_some_and(placeholder) {
            s.from.clear();
        }
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _: &mut Query) -> ControlFlow<TooDeep> {
        self.depth -= 1;
        ControlFlow::Continue(())
    }
}

/// `((a OR b) OR c) OR d` as `(a OR b) OR (c OR d)`, for chains longer than [`SHORT_CHAIN`].
fn regroup(e: &mut Expr) {
    let kind = match e {
        Expr::BinaryOp { op: op @ (BinaryOperator::And | BinaryOperator::Or), .. } => op.clone(),
        _ => return,
    };
    let mut length = 1;
    let mut at = &*e;
    while let Expr::BinaryOp { left, op, .. } = at {
        if *op != kind {
            break;
        }
        length += 1;
        at = left;
    }
    if length <= SHORT_CHAIN {
        return;
    }
    let mut operands = Vec::with_capacity(length);
    let mut rest = std::mem::replace(e, Expr::Value(Value::Null.into()));
    loop {
        match rest {
            Expr::BinaryOp { left, op, right } if op == kind => {
                operands.push(*right);
                rest = *left;
            }
            first => {
                operands.push(first);
                break;
            }
        }
    }
    operands.reverse();
    while operands.len() > 1 {
        let mut pairs = Vec::with_capacity(operands.len().div_ceil(2));
        let mut it = operands.into_iter();
        while let Some(left) = it.next() {
            pairs.push(match it.next() {
                Some(right) => Expr::BinaryOp { left: Box::new(left), op: kind.clone(), right: Box::new(right) },
                None => left,
            });
        }
        operands = pairs;
    }
    if let Some(whole) = operands.pop() {
        *e = whole;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pgarbor_common::stack::deep;
    use sqlparser::tokenizer::Tokenizer;

    fn allowed(sql: &str) -> bool {
        let tokens = Tokenizer::new(&PostgreSqlDialect {}, sql).tokenize_with_location().expect("tokens");
        deep(|| check_tokens(&tokens).is_ok())
    }

    #[test]
    fn only_open_symbols_count() {
        let n = MAX_RECURSION + 1;
        assert!(allowed(&"(".repeat(MAX_RECURSION)));
        for open in ["(", "[", "not ", "- ", "case when a then ", "(not "] {
            assert!(!allowed(&open.repeat(n)), "{open}");
        }
        for closed in ["(1),", "(1)", "- 1 ", "not a, ", "case when a then b end + ", "1 as case, ", "1 as case union ", "t.case + ", "(as case)", "a is not null and "] {
            assert!(allowed(&closed.repeat(n)), "{closed}");
        }
    }

    #[test]
    fn a_path_ends_at_separators() {
        let n = MAX_PATH / 2 + 1;
        assert!(!allowed(&"+1".repeat(n)));
        assert!(!allowed(&format!("({}) + {}", "+1".repeat(n / 2), "+1".repeat(n / 2 + 1))));
        assert!(allowed(&format!("({}), {}", "+1".repeat(n / 2), "+1".repeat(n / 2 + 1))));
        assert!(allowed(&"(1, 2), ".repeat(n / 2)));
    }

    /// A caller of this crate that does not go through `stack::deep` gets an error, not an overflow.
    #[test]
    fn a_small_stack_has_lower_limits() {
        let nested = |n: usize| format!("{}1{}", "(".repeat(n), ")".repeat(n));
        assert!(crate::parser::parse_expr_text(&nested(5)).is_ok());
        for n in [60, 400, 9_000] {
            for sql in [nested(n), format!("{}1", "not ".repeat(n)), format!("1{}", "+1".repeat(n))] {
                if let Err(e) = crate::parser::parse_expr_text(&sql) {
                    assert_eq!(e.sqlstate, SqlState::STATEMENT_TOO_COMPLEX, "{n}");
                }
            }
        }
        assert!(crate::parser::parse_expr_text(&nested(9_000)).is_err());
        deep(|| assert!(crate::parser::parse_expr_text(&nested(9_000)).is_ok()));
        // Ordinary statements parse however small the stack is, and deep ones still do not.
        let tiny = std::thread::Builder::new().stack_size(192 << 10).spawn(move || {
            assert!(crate::parser::parse_expr_text("(1)").is_ok());
            assert!(crate::parser::parse_expr_text(&nested(20)).is_ok());
            assert!(crate::parser::parse(&format!("select {} from t where a and b", nested(20))).is_ok());
            assert!(crate::parser::parse_expr_text(&nested(9_000)).is_err());
            assert!(crate::parser::parse(&format!("select {}", nested(9_000))).is_err());
        });
        tiny.expect("thread").join().expect("no error");
    }

    #[test]
    fn long_chains_become_shallow() {
        let chain = vec!["a"; 100_000].join(" or ");
        let mut e = deep(|| {
            let tokens = Tokenizer::new(&PostgreSqlDialect {}, &chain).tokenize_with_location().expect("tokens");
            let mut e = parser(&PostgreSqlDialect {}, tokens).expect("parser").parse_expr().expect("parses");
            limit(&mut e).expect("allowed");
            e
        });
        let mut depth = 0;
        while let Expr::BinaryOp { left, .. } = e {
            depth += 1;
            e = *left;
        }
        assert_eq!(depth, 17);
    }
}
