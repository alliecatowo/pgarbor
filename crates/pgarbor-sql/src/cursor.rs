//! Simple Query grammar for session-owned cursors (amendment 0031).
use super::*;

pub enum SimpleStatement {
    Ordinary(RawStatement),
    Declare { name: String, query: RawStatement, hold: bool, scroll: bool },
    Read { name: String, direction: Direction, moving: bool },
    Close(Option<String>),
}

#[derive(Clone, Copy)]
pub enum Direction {
    Scan(i64),
    Absolute(i64),
    Relative(i64),
}

pub fn parse_simple(sql: &str) -> Result<Vec<SimpleStatement>> {
    let src = Arc::new(SourceMap::new(sql));
    let tokens = tokenize_batch(sql, &src)?;
    let mut out = Vec::new();
    let ranges = split_statements(&tokens);
    let mut offset = 0;
    for (i, &(start, end)) in ranges.iter().enumerate() {
        let cmd = bare_word(&tokens[start].token);
        let Some(cmd @ ("DECLARE" | "FETCH" | "MOVE" | "CLOSE")) = cmd.as_deref() else {
            continue;
        };
        append_ordinary(&mut out, &src, &tokens, &ranges[offset..i])?;
        let mut p = Header {
            src: &src,
            tokens: &tokens,
            indices: (start + 1..end).filter(|&i| !matches!(tokens[i].token, Token::Whitespace(_))).collect(),
            end,
        };
        let stmt = match cmd {
            "DECLARE" => p.declare(&src, out.len())?,
            "CLOSE" => SimpleStatement::Close(if p.eat("ALL") { None } else { Some(p.name()?) }),
            _ => {
                let direction = p.direction()?;
                if !p.eat("FROM") { p.eat("IN"); }
                SimpleStatement::Read { name: p.name()?, direction, moving: cmd == "MOVE" }
            }
        };
        if !p.indices.is_empty() { return Err(p.error()); }
        out.push(stmt);
        offset = i + 1;
    }
    append_ordinary(&mut out, &src, &tokens, &ranges[offset..])?;
    Ok(out)
}

fn append_ordinary(
    out: &mut Vec<SimpleStatement>,
    src: &Arc<SourceMap>,
    tokens: &[TokenWithSpan],
    ranges: &[(usize, usize)],
) -> Result<()> {
    for mut raw in parse_ranges(Arc::clone(src), tokens, ranges.iter().copied())? {
        raw.index = out.len();
        out.push(SimpleStatement::Ordinary(raw));
    }
    Ok(())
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
        if negative { self.indices.pop_front(); }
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
        } else if matches!(self.peek(), Some(Token::Number(..) | Token::Minus)) {
            self.number()?
        } else { 1 };
        Ok(Scan(sign * count))
    }

    fn declare(&mut self, src: &Arc<SourceMap>, index: usize) -> Result<SimpleStatement> {
        let name = self.name()?;
        let mut scroll = None;
        let mut insensitive = false;
        while !self.eat("CURSOR") {
            if self.eat("INSENSITIVE") {
                insensitive = true;
                continue;
            }
            if self.eat("ASENSITIVE") { continue; }
            if self.eat("BINARY") { return Err(PgError::unimplemented("SQL-01", "binary SQL cursor")); }
            let yes = !self.eat("NO");
            if !self.eat("SCROLL") { return Err(self.error()); }
            if scroll.replace(yes).is_some_and(|old| old != yes) {
                return Err(diag::syntax("cannot specify both SCROLL and NO SCROLL", None));
            }
        }
        let hold = self.eat("WITH");
        if (hold || self.eat("WITHOUT")) && !self.eat("HOLD") { return Err(self.error()); }
        if !self.eat("FOR") { return Err(self.error()); }
        let start = self.indices.front().copied().ok_or_else(|| self.error())?;
        if !matches!(self.peek().and_then(bare_word).as_deref(), Some("SELECT" | "VALUES" | "TABLE" | "WITH"))
            && !matches!(self.peek(), Some(Token::LParen)) {
            return Err(self.error());
        }
        // Recognize row-lock clauses without treating a column named share as a lock.
        let mut words = self.indices.iter().map(|&i| bare_word(&self.tokens[i].token));
        while let Some(word) = words.next() {
            match word.as_deref() {
                Some("FOR") => {
                    let mut rest = words.clone();
                    let lock = match rest.next().flatten().as_deref() {
                        Some("UPDATE") => "UPDATE",
                        Some("SHARE") => "SHARE",
                        Some("KEY") if rest.next().flatten().as_deref() == Some("SHARE") => "KEY SHARE",
                        Some("NO") if rest.next().flatten().as_deref() == Some("KEY")
                            && rest.next().flatten().as_deref() == Some("UPDATE") => "NO KEY UPDATE",
                        _ => continue,
                    };
                    return Err(lock_error(lock, hold, scroll == Some(true), insensitive));
                }
                Some("INSERT" | "DELETE" | "MERGE" | "INTO" | "UPDATE") => {
                    return Err(PgError::unimplemented("SQL-01", "modifying cursor query"));
                }
                _ => {}
            }
        }
        let mut query = parse_ranges(Arc::clone(src), self.tokens, [(start, self.end)])?
            .pop().ok_or_else(|| self.error())?;
        if !matches!(query.as_ast(), Some(Statement::Query(_))) {
            return Err(self.error());
        }
        query.index = index;
        self.indices.clear();
        Ok(SimpleStatement::Declare { name, query, hold, scroll: scroll.unwrap_or(true) })
    }
}

fn lock_error(lock: &str, hold: bool, scroll: bool, insensitive: bool) -> PgError {
    use pgarbor_common::SqlState;
    if insensitive {
        return PgError::new(SqlState(*b"42P11"),
            format!("DECLARE INSENSITIVE CURSOR ... FOR {lock} is not valid"))
            .with_detail("Insensitive cursors must be READ ONLY.");
    }
    let (clause, kind) = if hold {
        ("CURSOR WITH HOLD", "Holdable")
    } else if scroll {
        ("SCROLL CURSOR", "Scrollable")
    } else {
        return PgError::unimplemented("SQL-01", "locking cursor query");
    };
    PgError::new(SqlState(*b"0A000"), format!("DECLARE {clause} ... FOR {lock} is not supported"))
        .with_detail(format!("{kind} cursors must be READ ONLY."))
}
