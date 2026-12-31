//! Simple Query grammar for session-owned cursors (amendment 0031).
use super::*;
use std::collections::VecDeque;

#[derive(Debug)]
pub enum SimpleStatement {
    Ordinary(RawStatement),
    /// `scroll` is `None` when neither option was given: the plan then decides.
    Declare { name: String, query: RawStatement, hold: bool, scroll: Option<bool>, binary: bool },
    Read { name: String, direction: Direction, moving: bool },
    Close(Option<String>),
}

#[derive(Clone, Copy, Debug)]
pub enum Direction {
    Scan(i64),
    Absolute(i64),
    Relative(i64),
}

enum StagedSimple {
    Ordinary(Staged),
    Declare {
        name: String,
        query: Staged,
        hold: bool,
        binary: bool,
        scroll: Option<bool>,
        unsupported: Option<PgError>,
    },
    CursorCommand(SimpleStatement),
}

pub fn parse_simple(sql: &str) -> Result<Vec<SimpleStatement>> {
    parse_simple_client(sql, Lexing::default(), &mut Vec::new())
}

/// [`parse_simple`] under the session's lexing settings; lexer warnings are appended to `warnings`.
pub fn parse_simple_client(sql: &str, lexing: Lexing, warnings: &mut Vec<PgError>) -> Result<Vec<SimpleStatement>> {
    if let Some(stmts) = try_fast_parse_simple(sql, lexing) {
        return Ok(stmts);
    }
    let src = Arc::new(SourceMap::new(sql).with_encoding(lexing.encoding));
    let tokens = tokenize_client(sql, &src, lexing, warnings)?;
    let ranges = split_statements(&tokens);
    if ranges.len() == 1 {
        let (start, end) = ranges[0];
        if cursor_command(&tokens[start].token).is_none() {
            let raw = stage_statement(&src, &tokens, start, end)?.finish(&src, 0)?;
            return Ok(vec![SimpleStatement::Ordinary(raw)]);
        }
    }
    let mut staged = Vec::with_capacity(ranges.len());
    for (start, end) in ranges {
        let Some(cmd) = cursor_command(&tokens[start].token) else {
            staged.push(StagedSimple::Ordinary(stage_statement(&src, &tokens, start, end)?));
            continue;
        };
        let mut p = Header {
            src: &src,
            tokens: &tokens,
            indices: (start + 1..end).filter(|&i| !matches!(tokens[i].token, Token::Whitespace(_))).collect(),
            end,
        };
        let stmt = match cmd {
            "DECLARE" => p.declare()?,
            "CLOSE" => StagedSimple::CursorCommand(SimpleStatement::Close(
                if p.eat("ALL") { None } else { Some(p.name()?) },
            )),
            _ => {
                let direction = p.direction()?;
                if !p.eat("FROM") { p.eat("IN"); }
                StagedSimple::CursorCommand(SimpleStatement::Read {
                    name: p.name()?, direction, moving: cmd == "MOVE",
                })
            }
        };
        if !p.indices.is_empty() { return Err(p.error()); }
        staged.push(stmt);
    }

    staged.into_iter().enumerate().map(|(index, stmt)| match stmt {
        StagedSimple::Ordinary(raw) => Ok(SimpleStatement::Ordinary(raw.finish(&src, index)?)),
        StagedSimple::Declare { name, query, hold, scroll, binary, unsupported } => {
            if let Some(err) = unsupported {
                return Err(err);
            }
            Ok(SimpleStatement::Declare { name, query: query.finish(&src, index)?, hold, scroll, binary })
        }
        StagedSimple::CursorCommand(stmt) => Ok(stmt),
    }).collect()
}

#[inline]
fn is_kw(token: &Token, kw: &str) -> bool {
    matches!(token, Token::Word(w) if w.quote_style.is_none() && w.value.eq_ignore_ascii_case(kw))
}

#[inline]
fn cursor_command(token: &Token) -> Option<&'static str> {
    let Token::Word(w) = token else { return None };
    if w.quote_style.is_some() { return None; }
    match w.value.to_ascii_uppercase().as_str() {
        "DECLARE" => Some("DECLARE"),
        "FETCH" => Some("FETCH"),
        "MOVE" => Some("MOVE"),
        "CLOSE" => Some("CLOSE"),
        _ => None,
    }
}

#[inline]
fn first_significant_is_explain(tokens: &[TokenWithSpan], start: usize, end: usize) -> bool {
    tokens[start..end]
        .iter()
        .find(|t| !matches!(t.token, Token::Whitespace(_)))
        .is_some_and(|t| is_kw(&t.token, "EXPLAIN"))
}

// ---------------------------------------------------------------------------
// Zero-tokenizer, zero-sqlparser fast path for trivial ASCII single-line DML,
// point SELECTs, and bare BEGIN/COMMIT/ROLLBACK. Falls back to the full parser
// on any deviation, guaranteeing identical ASTs and PostgreSQL diagnostics.
// ---------------------------------------------------------------------------

#[path = "cursor_fast.rs"]
mod cursor_fast;
use self::cursor_fast::FastCursor;

fn try_fast_parse_simple(sql: &str, lexing: Lexing) -> Option<Vec<SimpleStatement>> {
    if !lexing.standard_conforming_strings || lexing.encoding != pgarbor_types::text::encoding::UTF8 {
        return None;
    }
    let bytes = sql.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    // Every byte accepted by FastCursor is printable ASCII (plus space/tab, and `\n` for INSERT
    // batches with exact `(line, col)` tracking), guaranteeing exact Location parity and zero
    // encoding/escape/comment edge cases.
    let mut c = FastCursor { sql, bytes, pos: 0, line: 1, line_start: 0, saw_insert: false };
    c.skip_ws_and_semis();
    if c.pos >= bytes.len() {
        return None;
    }
    let first = c.parse_one_stmt()?;
    c.skip_ws_and_semis();
    let make_raw = |src: &Arc<SourceMap>, index: usize, (byte_start, byte_end, stmt): (usize, usize, Statement)| {
        SimpleStatement::Ordinary(RawStatement {
            parsed: Parsed::Ast(Box::new(stmt)),
            text: sql[byte_start..byte_end].to_string(),
            identity_groups: Vec::new(),
            fk_set_groups: Vec::new(),
            view_trailer: None,
            index_opclass_opts: Vec::new(),
            overriding: None,
            cte_overriding: Vec::new(),
            table_layout: None,
            schema_elements: Vec::new(),
            explained_cursor: None,
            byte_start,
            byte_end,
            pos: (byte_start + 1) as u32,
            index,
            source: Arc::clone(src),
        })
    };
    if c.pos >= bytes.len() {
        if c.line > 1 && !c.saw_insert { return None; }
        let src = Arc::new(SourceMap::new(sql).with_encoding(lexing.encoding));
        return Some(vec![make_raw(&src, 0, first)]);
    }
    let mut parsed_list = vec![first];
    while c.pos < bytes.len() {
        parsed_list.push(c.parse_one_stmt()?);
        c.skip_ws();
        if c.pos < bytes.len() {
            if bytes[c.pos] != b';' { return None; }
            c.skip_ws_and_semis();
        }
    }
    if c.line > 1 && !c.saw_insert { return None; }
    let src = Arc::new(SourceMap::new(sql).with_encoding(lexing.encoding));
    Some(parsed_list.into_iter().enumerate().map(|(i, item)| make_raw(&src, i, item)).collect())
}

/// PG `ExplainableStmt`: after `EXPLAIN [options]` only a query, DML, DECLARE, CREATE TABLE AS / MATERIALIZED
/// VIEW, REFRESH or EXECUTE may follow. Any other word is a syntax error at that word (`EXPLAIN PREPARE
/// TRANSACTION 'x'` and `EXPLAIN COMMIT PREPARED 'x'` fail at PREPARE and COMMIT). `None` when the statement
/// is not an EXPLAIN or its body can be explained.
pub(super) fn explain_grammar_error(src: &SourceMap, tokens: &[TokenWithSpan], start: usize, end: usize) -> Option<PgError> {
    if !first_significant_is_explain(tokens, start, end) {
        return None;
    }
    let sig: VecDeque<usize> = (start..end).filter(|&i| !matches!(tokens[i].token, Token::Whitespace(_))).collect();
    let mut p = Header { src, tokens, indices: sig, end };
    if !p.eat("EXPLAIN") {
        return None;
    }
    if matches!(p.peek(), Some(Token::LParen)) {
        let mut depth = 0usize;
        while let Some(i) = p.indices.pop_front() {
            match tokens[i].token {
                Token::LParen => depth += 1,
                Token::RParen => depth = depth.saturating_sub(1),
                _ => {}
            }
            if depth == 0 {
                break;
            }
        }
    } else {
        while p.eat("ANALYZE") || p.eat("ANALYSE") || p.eat("VERBOSE") {}
    }
    let first = *p.indices.front()?;
    if matches!(p.peek(), Some(Token::LParen)) {
        return None;
    }
    let word = bare_word(&tokens[first].token)?;
    let explainable = matches!(
        word.as_str(),
        "SELECT" | "WITH" | "VALUES" | "TABLE" | "INSERT" | "UPDATE" | "DELETE" | "MERGE" | "DECLARE" | "CREATE" | "REFRESH" | "EXECUTE"
    );
    if explainable { return None; }
    Some(syntax_error::token_problem(&tokens[first], src))
}

/// `EXPLAIN [options] DECLARE name ... CURSOR ... FOR query`: `EXPLAIN [options] query`, marked as the query of
/// a cursor. `None` for any other statement.
pub(super) fn stage_explained(
    src: &SourceMap,
    tokens: &[TokenWithSpan],
    start: usize,
    end: usize,
) -> Result<Option<Staged>> {
    if !first_significant_is_explain(tokens, start, end) {
        return Ok(None);
    }
    let sig: VecDeque<usize> = (start..end).filter(|&i| !matches!(tokens[i].token, Token::Whitespace(_))).collect();
    let mut p = Header { src, tokens, indices: sig, end };
    if !p.eat("EXPLAIN") {
        return Ok(None);
    }
    if matches!(p.peek(), Some(Token::LParen)) {
        let mut depth = 0usize;
        while let Some(i) = p.indices.pop_front() {
            match tokens[i].token {
                Token::LParen => depth += 1,
                Token::RParen => depth = depth.saturating_sub(1),
                _ => {}
            }
            if depth == 0 {
                break;
            }
        }
    } else {
        let _ = p.eat("ANALYZE") || p.eat("ANALYSE");
        p.eat("VERBOSE");
    }
    let Some(&declare) = p.indices.front() else { return Ok(None) };
    if !p.eat("DECLARE") {
        return Ok(None);
    }
    let StagedSimple::Declare { scroll, unsupported, query, .. } = p.declare()? else {
        return Err(PgError::internal("DECLARE did not parse as DECLARE"));
    };
    let first = (declare..end)
        .find(|&i| src.byte_offset(tokens[i].span.start) == Some(query.byte_start))
        .ok_or_else(|| PgError::internal("the query of DECLARE has no position"))?;
    if let Some(err) = unsupported {
        return Err(err);
    }
    let without: Vec<TokenWithSpan> = tokens[start..declare].iter().chain(&tokens[first..]).cloned().collect();
    let mut staged = stage_tokens(src, &without, 0, without.len() - (tokens.len() - end))?;
    staged.explained_cursor = Some(crate::ir::stmt::CursorPlan { scroll: scroll == Some(true) });
    Ok(Some(staged))
}

struct Header<'a> {
    src: &'a SourceMap,
    tokens: &'a [TokenWithSpan],
    indices: VecDeque<usize>,
    end: usize,
}

impl Header<'_> {
    fn peek(&self) -> Option<&Token> {
        self.indices.front().map(|&i| &self.tokens[i].token)
    }

    fn error(&self) -> PgError {
        let i = self.indices.front().copied().unwrap_or(self.end);
        match self.tokens[i..].iter().find(|t| !matches!(t.token, Token::Whitespace(_))) {
            Some(t) => syntax_error::token_problem(t, self.src),
            None => diag::syntax_error_eof(self.src.end_pos()),
        }
    }

    fn eat(&mut self, word: &str) -> bool {
        if !self.peek().is_some_and(|t| is_kw(t, word)) { return false; }
        self.indices.pop_front();
        true
    }

    fn name(&mut self) -> Result<String> {
        let &i = self.indices.front().ok_or_else(|| self.error())?;
        strict_check::colid(&[&self.tokens[i]], 0, self.src)?;
        let name = ident_text(&self.tokens[i].token).ok_or_else(|| self.error())?;
        self.indices.pop_front();
        Ok(crate::names::truncate_ident(&name, self.src.encoding()).unwrap_or(name))
    }

    fn number(&mut self) -> Result<i64> {
        let negative = matches!(self.peek(), Some(Token::Minus));
        if matches!(self.peek(), Some(Token::Plus | Token::Minus)) {
            self.indices.pop_front();
        }
        let Some(Token::Number(n, _)) = self.peek() else { return Err(self.error()) };
        let n = n.parse::<i32>().map_err(|_| self.error())? as i64;
        self.indices.pop_front();
        Ok(if negative { -n } else { n })
    }

    fn direction(&mut self) -> Result<Direction> {
        use Direction::{Absolute, Relative, Scan};
        if self.eat("NEXT") { return Ok(Scan(1)); }
        if self.eat("PRIOR") { return Ok(Scan(-1)); }
        if self.eat("FIRST") { return Ok(Absolute(1)); }
        if self.eat("LAST") { return Ok(Absolute(-1)); }
        if self.eat("ABSOLUTE") { return self.number().map(Absolute); }
        if self.eat("RELATIVE") { return self.number().map(Relative); }
        let sign = if self.eat("BACKWARD") { -1 } else { self.eat("FORWARD"); 1 };
        let count = if self.eat("ALL") {
            i64::MAX
        } else if matches!(self.peek(), Some(Token::Number(..) | Token::Plus | Token::Minus)) {
            self.number()?
        } else { 1 };
        Ok(Scan(sign * count))
    }

    fn declare(&mut self) -> Result<StagedSimple> {
        let name = self.name()?;
        let mut scroll = None;
        let mut conflicting_scroll = false;
        let mut insensitive = false;
        let mut binary = false;
        while !self.eat("CURSOR") {
            if self.eat("INSENSITIVE") { insensitive = true; continue; }
            if self.eat("ASENSITIVE") { continue; }
            if self.eat("BINARY") { binary = true; continue; }
            let yes = !self.eat("NO");
            if !self.eat("SCROLL") { return Err(self.error()); }
            conflicting_scroll |= scroll.replace(yes).is_some_and(|old| old != yes);
        }
        let hold = self.eat("WITH");
        if (hold || self.eat("WITHOUT")) && !self.eat("HOLD") { return Err(self.error()); }
        if !self.eat("FOR") { return Err(self.error()); }
        let start = self.indices.front().copied().ok_or_else(|| self.error())?;
        if !self.peek().is_some_and(|t| {
            is_kw(t, "SELECT") || is_kw(t, "VALUES") || is_kw(t, "TABLE") || is_kw(t, "WITH")
        }) && !matches!(self.peek(), Some(Token::LParen)) {
            return Err(self.error());
        }
        let lock = self.locks();
        let query = stage_statement(self.src, self.tokens, start, self.end)?;
        let Parsed::Ast(stmt) = &query.parsed else { return Err(self.error()) };
        let Statement::Query(ast) = stmt.as_ref() else { return Err(self.error()) };
        let (nested_dml, top_dml) = has_dml(ast);
        let unsupported = if conflicting_scroll {
            Some(PgError::new(pgarbor_common::SqlState(*b"42P11"), "cannot specify both SCROLL and NO SCROLL"))
        } else if nested_dml {
            Some(PgError::new(pgarbor_common::SqlState::FEATURE_NOT_SUPPORTED, "WITH clause containing a data-modifying statement must be at the top level"))
        } else if let Some(span) = select_into_span(ast) {
            // Only `SELECT ... INTO` is left: PG rejects it while analyzing the cursor query.
            Some(PgError::syntax("SELECT ... INTO is not allowed here", span.and_then(|sp| self.src.pos_of_span(sp))))
        } else if top_dml {
            Some(PgError::new(pgarbor_common::SqlState::FEATURE_NOT_SUPPORTED, "DECLARE CURSOR must not contain data-modifying statements in WITH"))
        } else {
            lock.filter(|_| hold || insensitive || scroll == Some(true)).map(|l| lock_error(l, hold, insensitive))
        };
        // A locking cursor cannot scan backwards unless SCROLL was given, which is rejected above.
        let scroll = scroll.or(lock.map(|_| false));
        self.indices.clear();
        Ok(StagedSimple::Declare { name, query, hold, scroll, binary, unsupported })
    }

    /// Strength of the first row-locking clause at any query level.
    fn locks(&self) -> Option<&'static str> {
        let kw_eq = |i: usize, kw: &str| self.indices.get(i).is_some_and(|&at| is_kw(&self.tokens[at].token, kw));
        (0..self.indices.len()).filter(|&i| kw_eq(i, "FOR")).find_map(|i| match () {
            _ if kw_eq(i + 1, "UPDATE") => Some("UPDATE"),
            _ if kw_eq(i + 1, "SHARE") => Some("SHARE"),
            _ if kw_eq(i + 1, "KEY") && kw_eq(i + 2, "SHARE") => Some("KEY SHARE"),
            _ if kw_eq(i + 1, "NO") && kw_eq(i + 2, "KEY") && kw_eq(i + 3, "UPDATE") => Some("NO KEY UPDATE"),
            _ => None,
        })
    }
}

/// Span of the first `SELECT ... INTO` target anywhere in `query` (including CTEs, set ops, and subqueries).
fn select_into_span(query: &sqlparser::ast::Query) -> Option<Option<sqlparser::tokenizer::Span>> {
    use sqlparser::ast::{SetExpr, Spanned, Visit};
    fn in_body(body: &SetExpr) -> Option<Option<sqlparser::tokenizer::Span>> {
        match body {
            SetExpr::Select(s) => s.into.as_ref().map(|i| i.targets.first().map(Spanned::span)),
            SetExpr::SetOperation { left, right, .. } => in_body(left).or_else(|| in_body(right)),
            _ => None,
        }
    }
    struct Finder;
    impl sqlparser::ast::Visitor for Finder {
        type Break = Option<sqlparser::tokenizer::Span>;
        fn pre_visit_query(&mut self, q: &sqlparser::ast::Query) -> std::ops::ControlFlow<Self::Break> {
            match in_body(&q.body) {
                Some(sp) => std::ops::ControlFlow::Break(sp),
                None => std::ops::ControlFlow::Continue(()),
            }
        }
    }
    match query.visit(&mut Finder) { std::ops::ControlFlow::Break(sp) => Some(sp), std::ops::ControlFlow::Continue(()) => None }
}

/// Returns `(nested_dml_cte, top_level_dml_cte)` for `query` (PG 18.7).
fn has_dml(query: &sqlparser::ast::Query) -> (bool, bool) {
    use sqlparser::ast::{SetExpr, Visit};
    fn is_dml(b: &SetExpr) -> bool {
        matches!(b, SetExpr::Insert(_) | SetExpr::Delete(_) | SetExpr::Merge(_) | SetExpr::Update(_))
            || matches!(b, SetExpr::Query(q) if is_dml(&q.body))
    }
    let cte_dml = |q: &sqlparser::ast::Query| q.with.as_ref().is_some_and(|w| w.cte_tables.iter().any(|c| is_dml(&c.query.body)));
    let mut top = query;
    while top.with.is_none() { match &*top.body { SetExpr::Query(inner) => top = inner, _ => break } }
    struct Nested<'a> { top: *const sqlparser::ast::Query, cte_dml: &'a dyn Fn(&sqlparser::ast::Query) -> bool }
    impl sqlparser::ast::Visitor for Nested<'_> {
        type Break = ();
        fn pre_visit_query(&mut self, q: &sqlparser::ast::Query) -> std::ops::ControlFlow<()> {
            if !std::ptr::eq(q, self.top) && (self.cte_dml)(q) { std::ops::ControlFlow::Break(()) } else { std::ops::ControlFlow::Continue(()) }
        }
    }
    (query.visit(&mut Nested { top, cte_dml: &cte_dml }).is_break(), cte_dml(top))
}

fn lock_error(lock: &str, hold: bool, insensitive: bool) -> PgError {
    use pgarbor_common::SqlState;
    if insensitive {
        return PgError::new(SqlState(*b"42P11"),
            format!("DECLARE INSENSITIVE CURSOR ... FOR {lock} is not valid"))
            .with_detail("Insensitive cursors must be READ ONLY.");
    }
    let (clause, kind) = if hold { ("CURSOR WITH HOLD", "Holdable") } else { ("SCROLL CURSOR", "Scrollable") };
    PgError::new(SqlState(*b"0A000"), format!("DECLARE {clause} ... FOR {lock} is not supported"))
        .with_detail(format!("{kind} cursors must be READ ONLY."))
}

#[cfg(test)]
#[path = "cursor_tests.rs"]
mod tests;
