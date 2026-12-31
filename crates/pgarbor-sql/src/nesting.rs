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
use sqlparser::ast::{BinaryOperator, Expr, FunctionArg, FunctionArgExpr, FunctionArguments, ObjectNamePart, Query, Select, SetExpr, TableFactor, TableWithJoins, Value, VisitMut, VisitorMut};
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::keywords::Keyword;
use sqlparser::parser::Parser;
use sqlparser::tokenizer::{Token, TokenWithSpan, Word};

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
    let tokens = mark_listed_sub_selects(spell_table_queries(tokens));
    check_tokens(&tokens)?;
    Ok(Parser::new(dialect).with_recursion_limit(scaled(MAX_RECURSION)).with_tokens_with_locations(tokens))
}

/// The call that [`mark_listed_sub_selects`] wraps a sub-select in and [`limit`] takes away again. No SQL
/// identifier holds a NUL character, so no statement can name it.
const PARENTHESIZED: &str = "\0parenthesized";

/// `x IN ((SELECT 1), 2)` is a list whose first item is a sub-select, but sqlparser takes what follows `IN (`
/// for the query of `IN (query)` as soon as a query can be read there. PostgreSQL's grammar reads a query only
/// if it is all there is between the parentheses, so a parenthesized query with anything else after it (but
/// what continues a query) is wrapped in a call, which cannot start a query.
fn mark_listed_sub_selects(mut tokens: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let mut i = 0;
    while i < tokens.len() {
        if is_keyword(&tokens[i].token, Keyword::IN)
            && let Some((open, close)) = listed_sub_select(&tokens, i) {
                let span = tokens[open].span;
                let name = Token::Word(Word { value: PARENTHESIZED.to_string(), quote_style: Some('"'), keyword: Keyword::NoKeyword });
                let end = TokenWithSpan { token: Token::RParen, span: tokens[close].span };
                tokens.insert(close + 1, end);
                tokens.splice(open..open, [TokenWithSpan { token: name, span }, TokenWithSpan { token: Token::LParen, span }]);
            }
        i += 1;
    }
    tokens
}

/// The parentheses of the first item of the list after the `IN` at `at`, if it is such a sub-select.
fn listed_sub_select(tokens: &[TokenWithSpan], at: usize) -> Option<(usize, usize)> {
    let list = next_significant(tokens, at + 1).filter(|&k| tokens[k].token == Token::LParen)?;
    let open = next_significant(tokens, list + 1).filter(|&k| tokens[k].token == Token::LParen)?;
    let mut word = open;
    while tokens[word].token == Token::LParen {
        word = next_significant(tokens, word + 1)?;
    }
    if ![Keyword::SELECT, Keyword::WITH, Keyword::VALUES].iter().any(|k| is_keyword(&tokens[word].token, *k)) {
        return None;
    }
    let mut depth = 0usize;
    let close = (open..tokens.len()).find(|&k| {
        match tokens[k].token {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            _ => {}
        }
        depth == 0
    })?;
    let after = &tokens[next_significant(tokens, close + 1)?].token;
    let continues = [Keyword::UNION, Keyword::INTERSECT, Keyword::EXCEPT, Keyword::ORDER, Keyword::LIMIT, Keyword::OFFSET, Keyword::FETCH, Keyword::FOR]
        .iter()
        .any(|k| is_keyword(after, *k));
    (*after != Token::RParen && !continues).then_some((open, close))
}

/// The sub-select out of the call of [`mark_listed_sub_selects`].
fn unwrap_parenthesized(e: &mut Expr) {
    let Expr::Function(call) = e else { return };
    let marked = matches!(call.name.0.as_slice(), [ObjectNamePart::Identifier(name)] if name.value == PARENTHESIZED);
    let FunctionArguments::List(list) = &mut call.args else { return };
    if !marked || list.args.len() != 1 {
        return;
    }
    if let Some(FunctionArg::Unnamed(FunctionArgExpr::Expr(inner))) = list.args.pop() {
        *e = inner;
    }
}

/// Spells `TABLE name` as `SELECT * FROM name` where it is a query inside parentheses or the operand of
/// `UNION`, `INTERSECT` or `EXCEPT`. sqlparser 0.63 reads `TABLE name` by taking three tokens without
/// looking at what follows, so `(TABLE t) AS s` fails. PostgreSQL's grammar makes `TABLE name` a plain
/// select, so with `ORDER BY`, `LIMIT`, set operators or a closing parenthesis after the name it is the
/// same query. Anything else after the name is a syntax error there.
fn spell_table_queries(mut tokens: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let mut i = 0;
    while i < tokens.len() {
        if !is_keyword(&tokens[i].token, Keyword::TABLE) || !table_query_position(&tokens, i) {
            i += 1;
            continue;
        }
        let next_idx = i + 1;
        let Some(name) = next_significant(&tokens, next_idx) else {
            i += 1;
            continue;
        };
        let mut end = name;
        if matches!(tokens[name].token, Token::Word(_)) {
            if let Some(dot) = next_significant(&tokens, name + 1)
                && matches!(tokens[dot].token, Token::Period) {
                    match next_significant(&tokens, dot + 1) {
                        Some(part) if matches!(tokens[part].token, Token::Word(_)) => end = part,
                        _ => {
                            i += 1;
                            continue;
                        }
                    }
                }
        } else {
            i += 1;
            continue;
        }
        let ends_query = match next_significant(&tokens, end + 1) {
            None => true,
            Some(after) => match &tokens[after].token {
                Token::EOF | Token::RParen | Token::SemiColon => true,
                Token::Word(w) => {
                    w.quote_style.is_none()
                        && matches!(
                            w.keyword,
                            Keyword::UNION | Keyword::INTERSECT | Keyword::EXCEPT | Keyword::ORDER | Keyword::LIMIT | Keyword::OFFSET | Keyword::FETCH | Keyword::FOR
                        )
                }
                _ => false,
            },
        };
        if !ends_query {
            // PostgreSQL's grammar stops at whatever else follows the name, and sqlparser would skip over it.
            // A token no query takes, at that place, makes it fail there.
            if let Some(after) = next_significant(&tokens, end + 1) {
                let span = tokens[after].span;
                tokens.insert(after, TokenWithSpan { token: Token::RBracket, span });
            }
            i += 1;
            continue;
        }
        let span = tokens[i].span;
        let word = |value: &str, keyword: Keyword| {
            Token::Word(Word { value: value.to_string(), quote_style: None, keyword })
        };
        tokens[i] = TokenWithSpan { token: word("SELECT", Keyword::SELECT), span };
        let at = i + 1;
        tokens.splice(at..at, [
            TokenWithSpan { token: Token::Mul, span },
            TokenWithSpan { token: word("FROM", Keyword::FROM), span },
        ]);
        i += 3;
    }
    tokens
}

/// `name 'string'` (also `schema.name 'string'`, `"name" 'string'`, `E'string'`, `$$string$$`) is a typed
/// literal in PostgreSQL's grammar (`func_name Sconst`): the string cast to the type. sqlparser 0.63 takes
/// `type 'string'` only for its built-in type names, so `xid8 '7616'` is a syntax error there. Returns the
/// tokens with each such pair spelled `CAST('string' AS name)`, or `None` when there is no such pair. The
/// caller uses it only when the statement did not parse as written.
pub(crate) fn spell_typed_literals(tokens: &[TokenWithSpan]) -> Option<Vec<TokenWithSpan>> {
    let mut out = Vec::with_capacity(tokens.len() + 8);
    let mut changed = false;
    let mut i = 0;
    while i < tokens.len() {
        let after_period = previous_significant(tokens, i).is_some_and(|p| matches!(tokens[p].token, Token::Period));
        if let Some(end) = typed_literal_name_end(tokens, i).filter(|_| !after_period)
            && let Some(s) = next_significant(tokens, end + 1).filter(|&s| is_string_constant(&tokens[s].token)) {
                let span = tokens[i].span;
                let word = |value: &str, keyword: Keyword| {
                    Token::Word(Word { value: value.to_string(), quote_style: None, keyword })
                };
                out.push(TokenWithSpan { token: word("CAST", Keyword::CAST), span });
                out.push(TokenWithSpan { token: Token::LParen, span });
                out.push(tokens[s].clone());
                out.push(TokenWithSpan { token: word("AS", Keyword::AS), span });
                out.extend(tokens[i..=end].iter().cloned());
                out.push(TokenWithSpan { token: Token::RParen, span });
                changed = true;
                i = s + 1;
                continue;
            }
        out.push(tokens[i].clone());
        i += 1;
    }
    changed.then_some(out)
}

/// Where the type name that starts at `at` ends (the last part of `a.b.c`), when a name can start there.
fn typed_literal_name_end(tokens: &[TokenWithSpan], at: usize) -> Option<usize> {
    let is_name = |t: &Token| match t {
        Token::Word(w) => w.quote_style.is_some() || w.keyword == Keyword::NoKeyword,
        _ => false,
    };
    if !is_name(&tokens[at].token) {
        return None;
    }
    let mut end = at;
    while let Some(dot) = next_significant(tokens, end + 1).filter(|&d| matches!(tokens[d].token, Token::Period)) {
        let part = next_significant(tokens, dot + 1)?;
        if !is_name(&tokens[part].token) {
            return None;
        }
        end = part;
    }
    Some(end)
}

fn is_string_constant(token: &Token) -> bool {
    matches!(token, Token::SingleQuotedString(_) | Token::EscapedStringLiteral(_) | Token::DollarQuotedString(_))
}

/// Whether the `TABLE` at `at` starts a query: it follows `(`, `UNION`, `INTERSECT` or `EXCEPT`, or the
/// `ALL` or `DISTINCT` of one of those set operators. A `(` must not follow a function name.
fn table_query_position(tokens: &[TokenWithSpan], at: usize) -> bool {
    let Some(prev) = previous_significant(tokens, at) else {
        return false;
    };
    match &tokens[prev].token {
        Token::LParen => match previous_significant(tokens, prev) {
            None => true,
            Some(before) => match &tokens[before].token {
                Token::Comma | Token::LParen => true,
                Token::Word(w) => w.quote_style.is_none() && w.keyword != Keyword::NoKeyword && w.keyword != Keyword::ROW,
                _ => false,
            },
        },
        Token::Word(w) if w.quote_style.is_none() => match w.keyword {
            Keyword::UNION | Keyword::INTERSECT | Keyword::EXCEPT => true,
            Keyword::ALL | Keyword::DISTINCT => previous_significant(tokens, prev).is_some_and(|op| {
                matches!(&tokens[op].token, Token::Word(o) if o.quote_style.is_none()
                    && matches!(o.keyword, Keyword::UNION | Keyword::INTERSECT | Keyword::EXCEPT))
            }),
            _ => false,
        },
        _ => false,
    }
}

fn is_keyword(token: &Token, keyword: Keyword) -> bool {
    matches!(token, Token::Word(w) if w.quote_style.is_none() && w.keyword == keyword)
}

fn next_significant(tokens: &[TokenWithSpan], from: usize) -> Option<usize> {
    (from..tokens.len()).find(|&k| !matches!(tokens[k].token, Token::Whitespace(_)))
}

fn previous_significant(tokens: &[TokenWithSpan], before: usize) -> Option<usize> {
    (0..before).rev().find(|&k| !matches!(tokens[k].token, Token::Whitespace(_)))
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
        unwrap_parenthesized(e);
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

    fn parses(sql: &str) -> bool {
        let tokens = Tokenizer::new(&PostgreSqlDialect {}, sql).tokenize_with_location().expect("tokens");
        let dialect = PostgreSqlDialect {};
        match parser(&dialect, tokens) {
            Ok(mut p) => p.parse_statement().is_ok(),
            Err(_) => false,
        }
    }

    #[test]
    fn table_in_parentheses_and_set_operands_is_a_select() {
        assert!(parses("SELECT * FROM (TABLE int2_tbl) AS s (a, b)"));
        assert!(parses("SELECT * FROM ((TABLE t ORDER BY 1 LIMIT 2)) AS s"));
        assert!(parses("SELECT 1 UNION ALL TABLE t ORDER BY 1"));
        assert!(parses("SELECT * FROM (TABLE s.t UNION TABLE u) x"));
        // PostgreSQL rejects a WHERE after TABLE name: the spelling is not applied.
        assert!(!parses("SELECT * FROM (TABLE t WHERE a) x"));
    }

    #[test]
    fn typed_literal_of_a_name_sqlparser_does_not_know_is_a_cast() {
        assert!(crate::parser::parse("SELECT xid8 '7616'").is_ok());
        assert!(crate::parser::parse("SELECT 1 IS NOT DISTINCT FROM xid8 '7616'").is_ok());
        assert!(crate::parser::parse("SELECT pg_lsn E'0/10', s.t $$x$$").is_ok());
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
