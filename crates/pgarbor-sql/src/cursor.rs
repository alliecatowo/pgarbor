//! Simple Query grammar for session-owned cursors (amendment 0031).
use super::*;

pub enum SimpleStatement {
    Ordinary(RawStatement),
    Declare { name: String, query: RawStatement, hold: bool, scroll: bool, binary: bool },
    Read { name: String, direction: Direction, moving: bool },
    Close(Option<String>),
}

#[derive(Clone, Copy)]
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
        scroll: bool,
        unsupported: Option<PgError>,
    },
    CursorCommand(SimpleStatement),
}

pub fn parse_simple(sql: &str) -> Result<Vec<SimpleStatement>> {
    parse_simple_source(Arc::new(SourceMap::new(sql)))
}

/// [`parse_simple`] under the session's string literal settings (see [`super::parse_with`]).
pub fn parse_simple_with(sql: &str, settings: &LexSettings, warnings: &mut Vec<PgError>) -> Result<Vec<SimpleStatement>> {
    with_settings(sql, settings, warnings, parse_simple_source)
}

fn parse_simple_source(src: Arc<SourceMap>) -> Result<Vec<SimpleStatement>> {
    let tokens = tokenize_batch(src.text(), &src)?;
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

struct Header<'a> {
    src: &'a SourceMap,
    tokens: &'a [TokenWithSpan],
    indices: std::collections::VecDeque<usize>,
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
        Ok(crate::names::truncate_ident(&name).unwrap_or(name))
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
        let (lock, omitted) = self.locks()?;
        let query = if omitted.is_empty() {
            stage_statement(self.src, self.tokens, start, self.end)?
        } else {
            // sqlparser only accepts UPDATE/SHARE and a single OF target.
            // Retain the original lock strength for the unsupported diagnostic.
            let tokens: Vec<_> = (start..self.end)
                .filter(|i| omitted.binary_search(i).is_err())
                .map(|i| self.tokens[i].clone())
                .collect();
            stage_statement(self.src, &tokens, 0, tokens.len())?
        };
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
            Some(PgError::syntax("SELECT ... INTO is not allowed here", self.into_target_position(start)))
        } else {
            match lock {
                Some(lock) if hold || insensitive || scroll == Some(true) => {
                    Some(lock_error(lock, hold, insensitive))
                }
                // These clauses were stripped for sqlparser, so running the query would lock wrongly.
                Some(_) if !omitted.is_empty() => Some(PgError::unimplemented("SQL-01", "locking cursor query")),
                _ => None,
            }
        };
        // A locking cursor cannot scan backwards unless SCROLL was given, which is rejected above.
        let scroll = scroll.unwrap_or(lock.is_none());
        self.indices.clear();
        Ok(StagedSimple::Declare { name, query, hold, scroll, binary, unsupported })
    }

    /// Position of the first `INTO` target name at or after `start` (skipping `TEMP`, `UNLOGGED` and
    /// `TABLE`), where PG reports `SELECT ... INTO is not allowed here`.
    fn into_target_position(&self, start: usize) -> Option<u32> {
        let mut i = start;
        while i < self.end {
            if bare_word(&self.tokens[i].token).as_deref() == Some("INTO") {
                let mut j = i + 1;
                while j < self.end
                    && (matches!(self.tokens[j].token, Token::Whitespace(_))
                        || matches!(bare_word(&self.tokens[j].token).as_deref(), Some("TEMP" | "TEMPORARY" | "UNLOGGED" | "TABLE")))
                {
                    j += 1;
                }
                return self.tokens.get(j).and_then(|t| self.src.char_pos(t.span.start));
            }
            i += 1;
        }
        None
    }

    fn locks(&self) -> Result<(Option<&'static str>, Vec<usize>)> {
        // Keep rejecting locking clauses in nested SELECTs too.
        let sig: Vec<_> = self.indices.iter().map(|&i| &self.tokens[i]).collect();
        let word = |i: usize| sig.get(i).and_then(|t| bare_word(&t.token));
        let token = |i: usize| sig.get(i).map(|t| &t.token);
        let mut first = None;
        let mut modifiers = Vec::new();
        for i in 0..self.indices.len() {
            if word(i).as_deref() != Some("FOR") {
                continue;
            }
            let lock = match word(i + 1).as_deref() {
                Some("UPDATE") => "UPDATE",
                Some("SHARE") => "SHARE",
                Some("KEY") if word(i + 2).as_deref() == Some("SHARE") => {
                    modifiers.push(self.indices[i + 1]);
                    "KEY SHARE"
                }
                Some("NO") if word(i + 2).as_deref() == Some("KEY")
                    && word(i + 3).as_deref() == Some("UPDATE") => {
                    modifiers.extend([self.indices[i + 1], self.indices[i + 2]]);
                    "NO KEY UPDATE"
                }
                _ => continue,
            };
            first.get_or_insert(lock);
            let of = i + match lock {
                "NO KEY UPDATE" => 4,
                "KEY SHARE" => 3,
                _ => 2,
            };
            if word(of).as_deref() == Some("OF") {
                let name_end = |start| {
                    let mut end = strict_check::colid(&sig, start, self.src)?;
                    while matches!(token(end), Some(Token::Period)) {
                        end = strict_check::colid(&sig, end + 1, self.src)?;
                    }
                    Ok::<usize, PgError>(end)
                };
                let keep = name_end(of + 1)?;
                let mut end = keep;
                while matches!(token(end), Some(Token::Comma)) {
                    end = name_end(end + 1)?;
                }
                modifiers.extend((keep..end).map(|i| self.indices[i]));
            }
        }
        modifiers.sort_unstable();
        Ok((first, modifiers))
    }
}

fn modifying_query(query: &sqlparser::ast::Query) -> bool {
    modifying_body(&query.body)
        || query.with.as_ref().is_some_and(|with| {
            with.cte_tables.iter().any(|cte| modifying_query(&cte.query))
        })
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
        assert!(matches!(&batch[0], SimpleStatement::Declare { binary: true, scroll: true, .. }));
        assert!(matches!(&batch[1], SimpleStatement::Declare { binary: false, scroll: false, .. }));
    }
}
