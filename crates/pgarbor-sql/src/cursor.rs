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
    let src = Arc::new(SourceMap::new(sql).with_encoding(lexing.encoding));
    let tokens = tokenize_client(sql, &src, lexing, warnings)?;
    let mut staged = Vec::new();
    for (start, end) in split_statements(&tokens) {
        let cmd = bare_word(&tokens[start].token);
        let Some(cmd @ ("DECLARE" | "FETCH" | "MOVE" | "CLOSE")) = cmd.as_deref() else {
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

/// PG `ExplainableStmt`: after `EXPLAIN [options]` only a query, DML, DECLARE, CREATE TABLE AS / MATERIALIZED
/// VIEW, REFRESH or EXECUTE may follow. Any other word is a syntax error at that word (`EXPLAIN PREPARE
/// TRANSACTION 'x'` and `EXPLAIN COMMIT PREPARED 'x'` fail at PREPARE and COMMIT). `None` when the statement
/// is not an EXPLAIN or its body can be explained.
pub(super) fn explain_grammar_error(src: &SourceMap, tokens: &[TokenWithSpan], start: usize, end: usize) -> Option<PgError> {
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
    if explainable {
        return None;
    }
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
        if self.peek().and_then(bare_word).as_deref() != Some(word) { return false; }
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
        use Direction::*;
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
            if self.eat("INSENSITIVE") {
                insensitive = true;
                continue;
            }
            if self.eat("ASENSITIVE") { continue; }
            if self.eat("BINARY") {
                binary = true;
                continue;
            }
            let yes = !self.eat("NO");
            if !self.eat("SCROLL") { return Err(self.error()); }
            conflicting_scroll |= scroll.replace(yes).is_some_and(|old| old != yes);
        }
        let hold = self.eat("WITH");
        if (hold || self.eat("WITHOUT")) && !self.eat("HOLD") { return Err(self.error()); }
        if !self.eat("FOR") { return Err(self.error()); }
        let start = self.indices.front().copied().ok_or_else(|| self.error())?;
        if !matches!(self.peek().and_then(bare_word).as_deref(), Some("SELECT" | "VALUES" | "TABLE" | "WITH"))
            && !matches!(self.peek(), Some(Token::LParen)) {
            return Err(self.error());
        }
        let lock = self.locks();
        let query = stage_statement(self.src, self.tokens, start, self.end)?;
        let Parsed::Ast(stmt) = &query.parsed else { return Err(self.error()) };
        let Statement::Query(ast) = stmt.as_ref() else { return Err(self.error()) };
        let unsupported = if conflicting_scroll {
            Some(PgError::new(
                pgarbor_common::SqlState(*b"42P11"),
                "cannot specify both SCROLL and NO SCROLL",
            ))
        } else if has_dml(ast) {
            Some(PgError::unimplemented("SQL-01", "modifying cursor query"))
        } else if modifying_query(ast) {
            // Only `SELECT ... INTO` is left: PG rejects it while analyzing the cursor query.
            Some(PgError::syntax("SELECT ... INTO is not allowed here", into_target(ast).and_then(|e| self.src.pos_of_span(sqlparser::ast::Spanned::span(e)))))
        } else {
            match lock {
                Some(lock) if hold || insensitive || scroll == Some(true) => {
                    Some(lock_error(lock, hold, insensitive))
                }
                _ => None,
            }
        };
        // A locking cursor cannot scan backwards unless SCROLL was given, which is rejected above.
        let scroll = scroll.or(lock.map(|_| false));
        self.indices.clear();
        Ok(StagedSimple::Declare { name, query, hold, scroll, binary, unsupported })
    }

    /// Strength of the first row-locking clause at any query level.
    fn locks(&self) -> Option<&'static str> {
        let word = |i: usize| self.indices.get(i).and_then(|&at| bare_word(&self.tokens[at].token));
        (0..self.indices.len()).filter(|&i| word(i).as_deref() == Some("FOR")).find_map(|i| {
            match (word(i + 1).as_deref(), word(i + 2).as_deref(), word(i + 3).as_deref()) {
                (Some("UPDATE"), ..) => Some("UPDATE"),
                (Some("SHARE"), ..) => Some("SHARE"),
                (Some("KEY"), Some("SHARE"), _) => Some("KEY SHARE"),
                (Some("NO"), Some("KEY"), Some("UPDATE")) => Some("NO KEY UPDATE"),
                _ => None,
            }
        })
    }
}

fn modifying_query(query: &sqlparser::ast::Query) -> bool {
    modifying_body(&query.body)
        || query.with.as_ref().is_some_and(|with| {
            with.cte_tables.iter().any(|cte| modifying_query(&cte.query))
        })
}

/// The actual SELECT INTO target, including in a set-operation operand or CTE.
fn into_target(query: &sqlparser::ast::Query) -> Option<&sqlparser::ast::Expr> {
    fn in_body(body: &sqlparser::ast::SetExpr) -> Option<&sqlparser::ast::Expr> {
        use sqlparser::ast::SetExpr;
        match body {
            SetExpr::Select(s) => s.into.as_ref()?.targets.first(),
            SetExpr::Query(q) => into_target(q),
            SetExpr::SetOperation { left, right, .. } => in_body(left).or_else(|| in_body(right)),
            _ => None,
        }
    }
    query.with.as_ref().and_then(|w| w.cte_tables.iter().find_map(|c| into_target(&c.query)))
        .or_else(|| in_body(&query.body))
}

/// True when the query (or a WITH member) runs INSERT/UPDATE/DELETE/MERGE.
fn has_dml(query: &sqlparser::ast::Query) -> bool {
    has_dml_body(&query.body)
        || query.with.as_ref().is_some_and(|with| with.cte_tables.iter().any(|cte| has_dml(&cte.query)))
}

fn has_dml_body(body: &sqlparser::ast::SetExpr) -> bool {
    use sqlparser::ast::SetExpr;
    match body {
        SetExpr::Insert(_) | SetExpr::Delete(_) | SetExpr::Merge(_) | SetExpr::Update(_) => true,
        SetExpr::Select(_) | SetExpr::Values(_) | SetExpr::Table(_) => false,
        SetExpr::Query(query) => has_dml(query),
        SetExpr::SetOperation { left, right, .. } => has_dml_body(left) || has_dml_body(right),
    }
}

fn modifying_body(body: &sqlparser::ast::SetExpr) -> bool {
    use sqlparser::ast::SetExpr;
    match body {
        SetExpr::Insert(_) | SetExpr::Delete(_) | SetExpr::Merge(_) | SetExpr::Update(_) => true,
        SetExpr::Select(select) => select.into.is_some(),
        SetExpr::Query(query) => modifying_query(query),
        SetExpr::SetOperation { left, right, .. } => modifying_body(left) || modifying_body(right),
        _ => false,
    }
}

fn lock_error(lock: &str, hold: bool, insensitive: bool) -> PgError {
    use pgarbor_common::SqlState;
    if insensitive {
        return PgError::new(SqlState(*b"42P11"),
            format!("DECLARE INSENSITIVE CURSOR ... FOR {lock} is not valid"))
            .with_detail("Insensitive cursors must be READ ONLY.");
    }
    let (clause, kind) = if hold {
        ("CURSOR WITH HOLD", "Holdable")
    } else {
        ("SCROLL CURSOR", "Scrollable")
    };
    PgError::new(SqlState(*b"0A000"), format!("DECLARE {clause} ... FOR {lock} is not supported"))
        .with_detail(format!("{kind} cursors must be READ ONLY."))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_query_distinguishes_keywords_from_modifying_statements() {
        for sql in [
            "DECLARE c CURSOR FOR SELECT 1 AS update",
            "DECLARE c CURSOR FOR SELECT delete FROM t",
            "DECLARE c CURSOR FOR SELECT update(1) AS into",
            "DECLARE c CURSOR FOR WITH update AS (SELECT 1 AS delete) SELECT delete FROM update",
        ] {
            assert!(parse_simple(sql).is_ok(), "{sql}");
        }
        let err = parse_simple("DECLARE c CURSOR FOR WITH d AS (DELETE FROM t RETURNING *) SELECT * FROM d")
            .err()
            .expect("modifying cursor query");
        assert_eq!(err.sqlstate.code(), "0A000");
        // PG: SELECT ... INTO inside a cursor is 42601 at the INTO target name.
        let err = parse_simple("DECLARE c CURSOR FOR SELECT 1 INTO t").err().expect("select into in cursor");
        assert_eq!(err.sqlstate.code(), "42601");
        assert_eq!(err.message, "SELECT ... INTO is not allowed here");
        assert_eq!(err.position, Some(36));
    }

    #[test]
    fn cursor_lock_strength_keeps_postgres_diagnostic() {
        for lock in ["UPDATE", "SHARE", "NO KEY UPDATE", "KEY SHARE"] {
            let sql = format!("DECLARE c SCROLL CURSOR FOR SELECT * FROM t, u FOR {lock} OF t, u");
            let err = parse_simple(&sql).err().expect("locking cursor query");
            assert_eq!(err.sqlstate.code(), "0A000");
            assert_eq!(err.message, format!("DECLARE SCROLL CURSOR ... FOR {lock} is not supported"));
        }
    }

    #[test]
    fn cursor_batch_checks_all_grammar_before_support() {
        for sql in [
            "LOAD 'lib'; CLOSE c; SELECT 1 FROM;",
            "LOAD 'lib'; DECLARE c CURSOR FOR SELECT 1 FROM;",
            "DECLARE c BINARY CURSOR FOR SELECT 1; SELECT 1 FROM;",
            "DECLARE c SCROLL NO SCROLL CURSOR FOR SELECT 1; SELECT 1 FROM;",
            "DECLARE c SCROLL CURSOR FOR SELECT * FROM t FOR UPDATE; SELECT 1 FROM;",
        ] {
            let err = parse_simple(sql).err().expect("invalid SELECT");
            assert_eq!(err.sqlstate.code(), "42601", "{sql}");
        }
        let conflict = parse_simple("DECLARE c SCROLL NO SCROLL CURSOR FOR SELECT 1")
            .err().expect("conflicting options");
        assert_eq!(conflict.sqlstate.code(), "42P11");

        let batch = parse_simple("SELECT 1; DECLARE c CURSOR FOR SELECT 2; CLOSE c; SELECT 3")
            .expect("valid cursor batch");
        assert!(matches!(&batch[0], SimpleStatement::Ordinary(raw) if raw.index == 0));
        assert!(matches!(&batch[1], SimpleStatement::Declare { query, .. } if query.index == 1));
        assert!(matches!(&batch[3], SimpleStatement::Ordinary(raw) if raw.index == 3));
    }

    #[test]
    fn binary_keyword_is_accepted_in_any_order() {
        for sql in [
            "DECLARE c BINARY CURSOR FOR SELECT 1",
            "DECLARE c BINARY INSENSITIVE SCROLL CURSOR FOR SELECT 1",
            "DECLARE c SCROLL ASENSITIVE BINARY CURSOR WITH HOLD FOR SELECT 1",
        ] {
            let batch = parse_simple(sql).expect("BINARY is a cursor option");
            assert!(matches!(&batch[0], SimpleStatement::Declare { binary: true, .. }), "{sql}");
        }
        let plain = parse_simple("DECLARE c CURSOR FOR SELECT 1").expect("plain cursor");
        assert!(matches!(&plain[0], SimpleStatement::Declare { binary: false, .. }));
    }
}

#[cfg(test)]
mod declare_option_tests {
    use super::*;

    #[test]
    fn binary_and_locking_cursors_are_declared() {
        let batch = parse_simple("DECLARE b BINARY CURSOR FOR SELECT 1; DECLARE l CURSOR FOR SELECT * FROM t FOR UPDATE")
            .expect("parses");
        assert!(matches!(&batch[0], SimpleStatement::Declare { binary: true, scroll: None, .. }));
        assert!(matches!(&batch[1], SimpleStatement::Declare { binary: false, scroll: Some(false), .. }));
    }
}
