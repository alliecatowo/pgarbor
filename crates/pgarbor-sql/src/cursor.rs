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

struct FastCursor<'a> {
    sql: &'a str,
    bytes: &'a [u8],
    pos: usize,
    line: u64,
    line_start: usize,
    saw_insert: bool,
}

impl<'a> FastCursor<'a> {
    #[inline]
    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b' ' | b'\t' => self.pos += 1,
                b'\n' => {
                    self.pos += 1;
                    self.line += 1;
                    self.line_start = self.pos;
                }
                _ => break,
            }
        }
    }

    #[inline]
    fn skip_ws_and_semis(&mut self) {
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b' ' | b'\t' | b';' => self.pos += 1,
                b'\n' => {
                    self.pos += 1;
                    self.line += 1;
                    self.line_start = self.pos;
                }
                _ => break,
            }
        }
    }

    #[inline]
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    #[inline]
    fn span(&self, start: usize, end: usize) -> Span {
        let base = self.line_start;
        Span::new(
            sqlparser::tokenizer::Location::new(self.line, (start - base + 1) as u64),
            sqlparser::tokenizer::Location::new(self.line, (end - base + 1) as u64),
        )
    }

    #[inline]
    fn eat_byte(&mut self, b: u8) -> Option<Span> {
        self.skip_ws();
        if self.peek() == Some(b) {
            let start = self.pos;
            self.pos += 1;
            Some(self.span(start, self.pos))
        } else {
            None
        }
    }

    #[inline]
    fn eat_kw_here(&mut self, kw: &str) -> Option<(usize, usize)> {
        let kb = kw.as_bytes();
        let end = self.pos + kb.len();
        if end > self.bytes.len() {
            return None;
        }
        if !self.bytes[self.pos..end].eq_ignore_ascii_case(kb) {
            return None;
        }
        if end < self.bytes.len()
            && (self.bytes[end].is_ascii_alphanumeric() || self.bytes[end] == b'_' || self.bytes[end] == b'$')
        {
            return None;
        }
        let start = self.pos;
        self.pos = end;
        Some((start, end))
    }

    #[inline]
    fn eat_kw(&mut self, kw: &str) -> Option<(usize, usize)> {
        self.skip_ws();
        self.eat_kw_here(kw)
    }

    #[inline]
    fn kw_attached(&self, start: usize, end: usize, keyword: sqlparser::keywords::Keyword) -> sqlparser::ast::helpers::attached_token::AttachedToken {
        let tok = Token::Word(sqlparser::tokenizer::Word {
            value: self.sql[start..end].to_string(),
            quote_style: None,
            keyword,
        });
        sqlparser::ast::helpers::attached_token::AttachedToken::from(
            TokenWithSpan::new(tok, self.span(start, end)),
        )
    }

    #[inline]
    fn ch_attached(&self, ch_span: Span, tok: Token) -> sqlparser::ast::helpers::attached_token::AttachedToken {
        sqlparser::ast::helpers::attached_token::AttachedToken::from(TokenWithSpan::new(tok, ch_span))
    }

    #[inline]
    fn parse_ident(&mut self) -> Option<sqlparser::ast::Ident> {
        self.parse_ident_inner(false)
    }

    #[inline]
    fn parse_ident_inner(&mut self, allow_dot_after: bool) -> Option<sqlparser::ast::Ident> {
        self.skip_ws();
        let start = self.pos;
        let first = *self.bytes.get(start)?;
        if !(first.is_ascii_alphabetic() || first == b'_') {
            return None;
        }
        let mut i = start + 1;
        while i < self.bytes.len() && (self.bytes[i].is_ascii_alphanumeric() || self.bytes[i] == b'_') {
            i += 1;
        }
        // Reject `$` (dollar-quoted or PG ident continuation), `'` (typed literal prefix),
        // `.` (unless caller handles a single schema qualifier), or > 63 bytes.
        let len = i - start;
        if len == 0 || len > 63 {
            return None;
        }
        if let Some(&next) = self.bytes.get(i)
            && (next == b'$' || next == b'\'' || (next == b'.' && !allow_dot_after)) {
                return None;
            }
        let mut lower = [0u8; 63];
        for (dst, &src_b) in lower.iter_mut().zip(&self.bytes[start..i]) {
            *dst = src_b.to_ascii_lowercase();
        }
        let lower_str = std::str::from_utf8(&lower[..len]).ok()?;
        if len > 17
            || (strict_check::NON_COLID_KEYWORDS.binary_search(&lower_str).is_err()
                && !matches!(
                    lower_str,
                    "set" | "values" | "row" | "rows" | "update" | "insert" | "delete"
                        | "begin" | "commit" | "rollback" | "merge" | "interval"
                        | "only" | "returning" | "overriding" | "conflict" | "system"
                        | "local" | "global" | "next" | "prior" | "first" | "last"
                        | "default" | "current" | "top" | "prewhere" | "qualify" | "window"
                ))
        {
            self.pos = i;
            Some(sqlparser::ast::Ident {
                value: self.sql[start..i].to_string(),
                quote_style: None,
                span: self.span(start, i),
            })
        } else {
            None
        }
    }

    #[inline]
    fn parse_table_name(&mut self) -> Option<sqlparser::ast::ObjectName> {
        let first = self.parse_ident_inner(true)?;
        if self.eat_byte(b'.').is_some() {
            let second = self.parse_ident_inner(false)?;
            Some(sqlparser::ast::ObjectName::from(vec![first, second]))
        } else {
            Some(sqlparser::ast::ObjectName::from(vec![first]))
        }
    }

    #[inline]
    fn parse_insert_value(&mut self) -> Option<sqlparser::ast::Expr> {
        self.skip_ws();
        let start = self.pos;
        let first = *self.bytes.get(start)?;
        match first {
            b'\'' => {
                let mut i = start + 1;
                let mut has_escape = false;
                while i < self.bytes.len() {
                    let b = self.bytes[i];
                    if b == b'\'' {
                        if self.bytes.get(i + 1) == Some(&b'\'') {
                            has_escape = true;
                            i += 2;
                            continue;
                        }
                        let val = if !has_escape {
                            self.sql[start + 1..i].to_string()
                        } else {
                            let mut s = String::with_capacity(i - start - 1);
                            let mut j = start + 1;
                            while j < i {
                                if self.bytes[j] == b'\'' {
                                    s.push('\'');
                                    j += 2;
                                } else {
                                    let seg_start = j;
                                    while j < i && self.bytes[j] != b'\'' {
                                        j += 1;
                                    }
                                    s.push_str(&self.sql[seg_start..j]);
                                }
                            }
                            s
                        };
                        let end = i + 1;
                        self.pos = end;
                        return Some(sqlparser::ast::Expr::Value(sqlparser::ast::ValueWithSpan {
                            value: sqlparser::ast::Value::SingleQuotedString(val),
                            span: self.span(start, end),
                        }));
                    }
                    if !(0x20..0x7f).contains(&b) || b == b'\\' {
                        return None;
                    }
                    i += 1;
                }
                None
            }
            b'0'..=b'9' | b'-' | b'+' => {
                let sign = match first {
                    b'-' => Some(sqlparser::ast::UnaryOperator::Minus),
                    b'+' => Some(sqlparser::ast::UnaryOperator::Plus),
                    _ => None,
                };
                let digits_start = if sign.is_some() {
                    self.pos += 1;
                    self.skip_ws();
                    self.pos
                } else {
                    start
                };
                let d0 = *self.bytes.get(digits_start)?;
                if !d0.is_ascii_digit() {
                    return None;
                }
                let mut i = digits_start;
                let mut acc: u64 = 0;
                while i < self.bytes.len() && self.bytes[i].is_ascii_digit() {
                    if i - digits_start >= 19 {
                        return None;
                    }
                    acc = acc * 10 + u64::from(self.bytes[i] - b'0');
                    i += 1;
                }
                let len = i - digits_start;
                // Reject leading zeros (except "0"), floats, exponents, hex, trailing ident chars.
                if len > 1 && d0 == b'0' {
                    return None;
                }
                if i < self.bytes.len()
                    && (self.bytes[i].is_ascii_alphabetic() || matches!(self.bytes[i], b'.' | b'_' | b'$'))
                {
                    return None;
                }
                let limit = if matches!(sign, Some(sqlparser::ast::UnaryOperator::Minus)) {
                    (i64::MAX as u64) + 1
                } else {
                    i64::MAX as u64
                };
                if acc > limit {
                    return None;
                }
                let val = self.sql[digits_start..i].to_string();
                let val_expr = sqlparser::ast::Expr::Value(sqlparser::ast::ValueWithSpan {
                    value: sqlparser::ast::Value::Number(val, false),
                    span: self.span(digits_start, i),
                });
                self.pos = i;
                Some(match sign {
                    Some(op) => sqlparser::ast::Expr::UnaryOp { op, expr: Box::new(val_expr) },
                    None => val_expr,
                })
            }
            b'N' | b'n' => {
                let (s, e) = self.eat_kw_here("NULL")?;
                Some(sqlparser::ast::Expr::Value(sqlparser::ast::ValueWithSpan {
                    value: sqlparser::ast::Value::Null,
                    span: self.span(s, e),
                }))
            }
            b'T' | b't' => {
                let (s, e) = self.eat_kw_here("TRUE")?;
                Some(sqlparser::ast::Expr::Value(sqlparser::ast::ValueWithSpan {
                    value: sqlparser::ast::Value::Boolean(true),
                    span: self.span(s, e),
                }))
            }
            b'F' | b'f' => {
                let (s, e) = self.eat_kw_here("FALSE")?;
                Some(sqlparser::ast::Expr::Value(sqlparser::ast::ValueWithSpan {
                    value: sqlparser::ast::Value::Boolean(false),
                    span: self.span(s, e),
                }))
            }
            b'D' | b'd' => {
                let (s, e) = self.eat_kw_here("DEFAULT")?;
                Some(sqlparser::ast::Expr::Identifier(sqlparser::ast::Ident {
                    value: self.sql[s..e].to_string(),
                    quote_style: None,
                    span: self.span(s, e),
                }))
            }
            _ => None,
        }
    }

    #[inline]
    fn parse_literal(&mut self) -> Option<sqlparser::ast::Expr> {
        self.skip_ws();
        let start = self.pos;
        let first = *self.bytes.get(start)?;
        if first == b'\'' {
            let mut i = start + 1;
            while i < self.bytes.len() {
                let b = self.bytes[i];
                if b == b'\'' {
                    // Reject doubled quotes (`''`) and keep trivial literals only.
                    if self.bytes.get(i + 1) == Some(&b'\'') {
                        return None;
                    }
                    let val = self.sql[start + 1..i].to_string();
                    let end = i + 1;
                    self.pos = end;
                    return Some(sqlparser::ast::Expr::Value(sqlparser::ast::ValueWithSpan {
                        value: sqlparser::ast::Value::SingleQuotedString(val),
                        span: self.span(start, end),
                    }));
                }
                if !(0x20..0x7f).contains(&b) || b == b'\\' {
                    return None;
                }
                i += 1;
            }
            None
        } else if first.is_ascii_digit() {
            let mut i = start + 1;
            while i < self.bytes.len() && self.bytes[i].is_ascii_digit() {
                i += 1;
            }
            // Reject leading zeros (except "0"), floats, hex, trailing letters/operators.
            let len = i - start;
            if len > 18 || (len > 1 && first == b'0') {
                return None;
            }
            if i < self.bytes.len()
                && (self.bytes[i].is_ascii_alphabetic() || matches!(self.bytes[i], b'.' | b'_' | b'$'))
            {
                return None;
            }
            let val = self.sql[start..i].to_string();
            self.pos = i;
            Some(sqlparser::ast::Expr::Value(sqlparser::ast::ValueWithSpan {
                value: sqlparser::ast::Value::Number(val, false),
                span: self.span(start, i),
            }))
        } else {
            None
        }
    }

    #[inline]
    fn at_stmt_end(&mut self) -> bool {
        self.skip_ws();
        self.pos >= self.bytes.len() || self.bytes[self.pos] == b';'
    }

    #[inline]
    fn plain_table_factor(&self, table: sqlparser::ast::Ident) -> sqlparser::ast::TableWithJoins {
        sqlparser::ast::TableWithJoins {
            relation: sqlparser::ast::TableFactor::Table {
                name: sqlparser::ast::ObjectName::from(vec![table]),
                alias: None,
                args: None,
                with_hints: Vec::new(),
                version: None,
                with_ordinality: false,
                partitions: Vec::new(),
                json_path: None,
                sample: None,
                index_hints: Vec::new(),
            },
            joins: Vec::new(),
        }
    }

    fn parse_one_stmt(&mut self) -> Option<(usize, usize, Statement)> {
        self.skip_ws();
        let stmt_start = self.pos;
        let b = self.bytes.get(stmt_start)?.to_ascii_uppercase();
        let stmt = match b {
            b'I' => self.parse_insert()?,
            b'U' => self.parse_update()?,
            b'S' => self.parse_select()?,
            b'B' => {
                self.eat_kw("BEGIN")?;
                Statement::StartTransaction {
                    modes: Vec::new(),
                    begin: true,
                    transaction: None,
                    modifier: None,
                    statements: Vec::new(),
                    exception: None,
                    has_end_keyword: false,
                }
            }
            b'C' => {
                self.eat_kw("COMMIT")?;
                Statement::Commit { chain: false, end: false, modifier: None }
            }
            b'R' => {
                self.eat_kw("ROLLBACK")?;
                Statement::Rollback { chain: false, savepoint: None }
            }
            _ => return None,
        };
        let stmt_end = self.pos;
        if !self.at_stmt_end() {
            return None;
        }
        Some((stmt_start, stmt_end, stmt))
    }

    fn parse_insert(&mut self) -> Option<Statement> {
        let (is, ie) = self.eat_kw("INSERT")?;
        let insert_token = self.kw_attached(is, ie, sqlparser::keywords::Keyword::INSERT);
        self.eat_kw("INTO")?;
        let table = self.parse_table_name()?;
        let mut columns = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b'(') {
            self.pos += 1;
            loop {
                columns.push(sqlparser::ast::ObjectName::from(vec![self.parse_ident()?]));
                self.skip_ws();
                match self.peek()? {
                    b',' => {
                        self.pos += 1;
                        continue;
                    }
                    b')' => {
                        self.pos += 1;
                        break;
                    }
                    _ => return None,
                }
            }
        }
        self.eat_kw("VALUES")?;
        let rem = self.bytes.len().saturating_sub(self.pos);
        let rows_cap = if rem > 2048 { (rem / 16).min(65_536) } else { 0 };
        let mut rows = Vec::with_capacity(rows_cap);
        let mut row_cap = columns.len();
        loop {
            let lparen = self.eat_byte(b'(')?;
            let mut row = Vec::with_capacity(row_cap);
            let rparen = loop {
                row.push(self.parse_insert_value()?);
                self.skip_ws();
                let next_pos = self.pos;
                match self.peek()? {
                    b',' => {
                        self.pos = next_pos + 1;
                        continue;
                    }
                    b')' => {
                        self.pos = next_pos + 1;
                        break self.span(next_pos, self.pos);
                    }
                    _ => return None,
                }
            };
            if row_cap == 0 {
                row_cap = row.len();
            }
            rows.push(sqlparser::ast::Parens {
                opening_token: self.ch_attached(lparen, Token::LParen),
                content: row,
                closing_token: self.ch_attached(rparen, Token::RParen),
            });
            let after_row = (self.pos, self.line, self.line_start);
            self.skip_ws();
            if self.peek() == Some(b',') {
                self.pos += 1;
                continue;
            }
            (self.pos, self.line, self.line_start) = after_row;
            break;
        }
        self.saw_insert = true;
        let values = sqlparser::ast::Values {
            explicit_row: false,
            value_keyword: false,
            rows,
        };
        let query = sqlparser::ast::Query {
            with: None,
            body: Box::new(sqlparser::ast::SetExpr::Values(values)),
            order_by: None,
            limit_clause: None,
            fetch: None,
            locks: Vec::new(),
            for_clause: None,
            settings: None,
            format_clause: None,
            pipe_operators: Vec::new(),
        };
        Some(Statement::Insert(sqlparser::ast::Insert {
            insert_token,
            optimizer_hints: Vec::new(),
            or: None,
            ignore: false,
            into: true,
            table: sqlparser::ast::TableObject::TableName(table),
            table_alias: None,
            columns,
            overwrite: false,
            source: Some(Box::new(query)),
            assignments: Vec::new(),
            partitioned: None,
            after_columns: Vec::new(),
            has_table_keyword: false,
            on: None,
            returning: None,
            output: None,
            replace_into: false,
            priority: None,
            insert_alias: None,
            settings: None,
            format_clause: None,
            multi_table_insert_type: None,
            multi_table_into_clauses: Vec::new(),
            multi_table_when_clauses: Vec::new(),
            multi_table_else_clause: None,
        }))
    }

    fn parse_update(&mut self) -> Option<Statement> {
        let (us, ue) = self.eat_kw("UPDATE")?;
        let update_token = self.kw_attached(us, ue, sqlparser::keywords::Keyword::UPDATE);
        let table = self.parse_ident()?;
        self.eat_kw("SET")?;
        let mut assignments = Vec::new();
        loop {
            let col = self.parse_ident()?;
            self.eat_byte(b'=')?;
            let val = self.parse_literal()?;
            assignments.push(sqlparser::ast::Assignment {
                target: sqlparser::ast::AssignmentTarget::ColumnName(sqlparser::ast::ObjectName::from(vec![col])),
                value: val,
            });
            if self.eat_byte(b',').is_some() {
                continue;
            }
            break;
        }
        self.eat_kw("WHERE")?;
        let where_col = self.parse_ident()?;
        self.eat_byte(b'=')?;
        let where_val = self.parse_literal()?;
        Some(Statement::Update(sqlparser::ast::Update {
            update_token,
            optimizer_hints: Vec::new(),
            table: self.plain_table_factor(table),
            assignments,
            from: None,
            selection: Some(sqlparser::ast::Expr::BinaryOp {
                left: Box::new(sqlparser::ast::Expr::Identifier(where_col)),
                op: sqlparser::ast::BinaryOperator::Eq,
                right: Box::new(where_val),
            }),
            returning: None,
            output: None,
            or: None,
            order_by: Vec::new(),
            limit: None,
        }))
    }

    fn parse_select(&mut self) -> Option<Statement> {
        let (ss, se) = self.eat_kw("SELECT")?;
        let select_token = self.kw_attached(ss, se, sqlparser::keywords::Keyword::SELECT);
        let mut projection = Vec::new();
        loop {
            let col = self.parse_ident()?;
            projection.push(sqlparser::ast::SelectItem::UnnamedExpr(sqlparser::ast::Expr::Identifier(col)));
            if self.eat_byte(b',').is_some() {
                continue;
            }
            break;
        }
        self.eat_kw("FROM")?;
        let table = self.parse_ident()?;
        self.eat_kw("WHERE")?;
        let where_col = self.parse_ident()?;
        self.eat_byte(b'=')?;
        let where_val = self.parse_literal()?;
        let select = sqlparser::ast::Select {
            select_token,
            optimizer_hints: Vec::new(),
            distinct: None,
            select_modifiers: None,
            top: None,
            top_before_distinct: false,
            projection,
            exclude: None,
            into: None,
            from: vec![self.plain_table_factor(table)],
            lateral_views: Vec::new(),
            prewhere: None,
            selection: Some(sqlparser::ast::Expr::BinaryOp {
                left: Box::new(sqlparser::ast::Expr::Identifier(where_col)),
                op: sqlparser::ast::BinaryOperator::Eq,
                right: Box::new(where_val),
            }),
            connect_by: Vec::new(),
            group_by: sqlparser::ast::GroupByExpr::Expressions(Vec::new(), Vec::new()),
            cluster_by: Vec::new(),
            distribute_by: Vec::new(),
            sort_by: Vec::new(),
            having: None,
            named_window: Vec::new(),
            qualify: None,
            window_before_qualify: false,
            value_table_mode: None,
            flavor: sqlparser::ast::SelectFlavor::Standard,
        };
        Some(Statement::Query(Box::new(sqlparser::ast::Query {
            with: None,
            body: Box::new(sqlparser::ast::SetExpr::Select(Box::new(select))),
            order_by: None,
            limit_clause: None,
            fetch: None,
            locks: Vec::new(),
            for_clause: None,
            settings: None,
            format_clause: None,
            pipe_operators: Vec::new(),
        })))
    }
}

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
        let err = parse_simple("DECLARE c CURSOR FOR WITH d AS (DELETE FROM t RETURNING *) SELECT * FROM d").err().expect("modifying cursor query");
        assert_eq!((err.sqlstate, err.message.as_str()), (pgarbor_common::SqlState::FEATURE_NOT_SUPPORTED, "DECLARE CURSOR must not contain data-modifying statements in WITH"));
        // PG 18.7: nested DML CTEs anywhere below top level are rejected as non-top-level.
        for sql in [
            "DECLARE c CURSOR FOR (WITH d AS (DELETE FROM t RETURNING 1) SELECT * FROM d)",
            "DECLARE c CURSOR FOR ((WITH d AS (INSERT INTO t VALUES (1) RETURNING 1) SELECT * FROM d))",
            "DECLARE c CURSOR FOR WITH d AS (UPDATE t SET a = 1 RETURNING 1) (SELECT * FROM d) UNION SELECT 2",
        ] {
            let e = parse_simple(sql).err().expect(sql);
            assert_eq!((e.sqlstate, e.message.as_str()), (pgarbor_common::SqlState::FEATURE_NOT_SUPPORTED, "DECLARE CURSOR must not contain data-modifying statements in WITH"), "{sql}");
        }
        for sql in [
            "DECLARE c CURSOR FOR SELECT * FROM (WITH d AS (DELETE FROM t RETURNING 1) SELECT * FROM d) s",
            "DECLARE c CURSOR FOR SELECT * FROM t JOIN (WITH d AS (INSERT INTO t VALUES (1) RETURNING 1) SELECT * FROM d) s ON true",
            "DECLARE c CURSOR FOR (SELECT 1) UNION ALL (WITH d AS (DELETE FROM t RETURNING 1) SELECT * FROM d)",
            "DECLARE c CURSOR FOR WITH s AS (SELECT 1) SELECT * FROM s WHERE EXISTS (WITH d AS (DELETE FROM t RETURNING 1) SELECT 1 FROM d)",
            "DECLARE c CURSOR FOR SELECT (WITH d AS (UPDATE t SET a = 1 RETURNING 1) SELECT * FROM d)",
            "DECLARE c CURSOR FOR WITH s AS (WITH d AS (DELETE FROM t RETURNING 1) SELECT * FROM d) SELECT * FROM s",
        ] {
            let e = parse_simple(sql).err().expect(sql);
            assert_eq!((e.sqlstate, e.message.as_str()), (pgarbor_common::SqlState::FEATURE_NOT_SUPPORTED, "WITH clause containing a data-modifying statement must be at the top level"), "{sql}");
        }
        assert!(parse_simple("DECLARE c CURSOR FOR SELECT * FROM (WITH s AS (SELECT 1 AS delete) SELECT delete FROM s) sub").is_ok());
        // PG: SELECT ... INTO inside a cursor is 42601 at the INTO target name.
        let err = parse_simple("DECLARE c CURSOR FOR SELECT 1 INTO t").err().expect("select into in cursor");
        assert_eq!((err.sqlstate.code(), err.message.as_str(), err.position), ("42601", "SELECT ... INTO is not allowed here", Some(36)));
    }

    #[test]
    fn cursor_dml_cte_and_select_into_precedence() {
        for (sql, code, msg) in [
            ("DECLARE c CURSOR FOR WITH d AS (DELETE FROM t RETURNING 1) SELECT 1 INTO t2", "42601", "SELECT ... INTO is not allowed here"),
            ("DECLARE c CURSOR FOR SELECT 1 INTO t2 FROM (WITH d AS (DELETE FROM t RETURNING 1) SELECT 1 FROM d) s", "0A000", "WITH clause containing a data-modifying statement must be at the top level"),
            ("DECLARE c CURSOR FOR WITH s AS (WITH d AS (DELETE FROM t RETURNING 1) SELECT 1 FROM d) SELECT 1 INTO t2 FROM s", "0A000", "WITH clause containing a data-modifying statement must be at the top level"),
            ("DECLARE c CURSOR FOR SELECT * FROM (WITH d AS (DELETE FROM t RETURNING 1) SELECT 1 INTO t2) s", "0A000", "WITH clause containing a data-modifying statement must be at the top level"),
            ("DECLARE c CURSOR FOR WITH d AS (DELETE FROM t RETURNING 1) (SELECT 1 INTO t2) UNION SELECT 2", "42601", "SELECT ... INTO is not allowed here"),
            ("DECLARE c CURSOR FOR SELECT * FROM (SELECT 1 INTO t2) s", "42601", "SELECT ... INTO is not allowed here"),
        ] {
            let e = parse_simple(sql).err().expect(sql);
            assert_eq!((e.sqlstate.code(), e.message.as_str()), (code, msg), "{sql}");
        }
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

    #[test]
    fn fast_simple_parse_matches_full_parser_exactly() {
        // Guarantee NON_COLID_KEYWORDS is strictly sorted lowercase for binary_search.
        assert!(
            strict_check::NON_COLID_KEYWORDS.windows(2).all(|w| w[0] < w[1]),
            "NON_COLID_KEYWORDS must be sorted"
        );
        let slow_parse = |sql: &str| -> Vec<RawStatement> {
            let mut warnings = Vec::new();
            let lexing = Lexing::default();
            let src = Arc::new(SourceMap::new(sql).with_encoding(lexing.encoding));
            let tokens = tokenize_client(sql, &src, lexing, &mut warnings).expect("slow tokenize");
            let ranges = split_statements(&tokens);
            let mut staged = Vec::with_capacity(ranges.len());
            for (s, e) in ranges {
                staged.push(stage_statement(&src, &tokens, s, e).expect("slow stage"));
            }
            staged
                .into_iter()
                .enumerate()
                .map(|(i, st)| st.finish(&src, i).expect("slow finish"))
                .collect()
        };
        for sql in [
            "INSERT INTO bench_bulk VALUES (0, 'payload-00000000')",
            "insert into bench_ser (v) values (42);",
            "INSERT INTO t (a, b) VALUES (123, 'hello world');",
            "UPDATE bench_kv SET v = 'u-5-1234' WHERE id = 5234",
            "update bench_kv set a = 1, b = 'ok', data = 'x', name = 'n', value = 7 where id = 0;",
            "SELECT v FROM bench_kv WHERE id = 5234",
            "select a, b, id, v, items, key, text from tbl_1 where id = 99;",
            "BEGIN; INSERT INTO bench_bulk VALUES (1, 'x'); COMMIT; ROLLBACK;",
            "  ;  BEGIN ; INSERT INTO t VALUES (1, 'a') ; COMMIT ;  ",
            // Multi-row INSERT, schema-qualified, newlines, escapes, signed ints, NULL/TRUE/FALSE/DEFAULT.
            "INSERT INTO t VALUES (1, 'a'), (2, 'b')",
            "INSERT INTO public.t (a, b, c, d, e, f) VALUES (1, 'it''s', -42, +7, NULL, TRUE), (2, '''''', 0, -0, false, DEFAULT)",
            "insert into pg_catalog.t (x, y) values (9223372036854775807, -9223372036854775808), (+9223372036854775807, +0)",
            "INSERT INTO t VALUES (1, 'a''b''c'), (2, ''), (3, ''''), (4, 'a'''), (5, '''a')",
            "INSERT INTO t VALUES (1, null), (2, True), (3, fAlSe), (4, default), (5, Default)",
            "\n\n  INSERT INTO public.t\n    (id, v)\n  VALUES\n    (1, 'line1'),\n    (-2, 'it''s'),\n    (3, NULL),\n    (4, TRUE),\n    (5, FALSE),\n    (6, DEFAULT) ;\n",
            "BEGIN;\nINSERT INTO public.t (id, v) VALUES\n  (1, 'a'),\n  (2, 'b''c'),\n  (- 3, +\n4);\nCOMMIT;",
            "INSERT INTO public . t (a, b) VALUES (1, 'x'), (2, 'y');",
            "INSERT INTO t(a,b)VALUES(1,'a'),(2,'b')",
            "\tINSERT\tINTO\tpublic.t\n\t(\ta,\tb\t)\nVALUES\n\t(1,\t'a''b'),\n\t(-9223372036854775808,\tdefault);",
            "INSERT INTO t VALUES (1, 'a');\nSELECT v FROM t WHERE id = 1",
        ] {
            let fast = try_fast_parse_simple(sql, Lexing::default())
                .expect(sql)
                .into_iter()
                .map(|s| match s {
                    SimpleStatement::Ordinary(r) => r,
                    other => panic!("unexpected {other:?}"),
                })
                .collect::<Vec<_>>();
            let slow = slow_parse(sql);
            assert_eq!(fast.len(), slow.len(), "len mismatch for {sql}");
            for (f, s) in fast.iter().zip(slow.iter()) {
                assert_eq!(f, s, "RawStatement mismatch for {sql}");
                assert_eq!(format!("{f:?}"), format!("{s:?}"), "Debug/span mismatch for {sql}");
            }
        }
        // Must fall back cleanly on any non-trivial syntax, keyword ident, escape, or non-SCS.
        for sql in [
            "",
            "; ;",
            "SELECT * FROM t WHERE id = 1",
            "SELECT v FROM t WHERE id = -1",
            "SELECT v FROM t WHERE id = 01",
            "SELECT v FROM t WHERE id = 1.0",
            "SELECT v FROM t WHERE id = 1234567890123456789",
            "SELECT v FROM t WHERE v = E'abc'",
            "SELECT v FROM t WHERE v = 'a''b'",
            "SELECT v FROM t WHERE v = 'a\\b'",
            "SELECT v FROM t WHERE v = 'café'",
            "SELECT v FROM t WHERE id = 1\n",
            "SELECT user FROM t WHERE id = 1",
            "SELECT v FROM public.t WHERE id = 1",
            "UPDATE t SET v = 'a'",
            "UPDATE t SET v = 'a' WHERE id = 1 RETURNING v",
            "SELECT v FROM t WHERE id = 1; DROP TABLE t",
            "BEGIN WORK",
            "COMMIT AND CHAIN",
            "ROLLBACK TO p",
            // Multi-row INSERT edge cases that must fall back cleanly to sqlparser.
            "INSERT INTO t VALUES (1, 9223372036854775808)",
            "INSERT INTO t VALUES (1, -9223372036854775809)",
            "INSERT INTO t VALUES (1, +9223372036854775808)",
            "INSERT INTO t VALUES (1, 01)",
            "INSERT INTO t VALUES (1, -01)",
            "INSERT INTO t VALUES (1, 1.5)",
            "INSERT INTO t VALUES (1, 1e5)",
            "INSERT INTO t VALUES (1, 123::int)",
            "INSERT INTO t VALUES (1, 1 + 2)",
            "INSERT INTO t VALUES (1, --1)",
            "INSERT INTO t VALUES (1, -NULL)",
            "INSERT INTO t VALUES (1, NULL::text)",
            "INSERT INTO t VALUES (1, E'a\\nb')",
            "INSERT INTO t VALUES (1, $$abc$$)",
            "INSERT INTO t VALUES (1, 'café')",
            "INSERT INTO t VALUES (1, 'a\\b')",
            "INSERT INTO t VALUES (1, 'a\nb')",
            "INSERT INTO t VALUES (1, 'a',)",
            "INSERT INTO t VALUES (1, 'a'),",
            "INSERT INTO t (a,) VALUES (1)",
            "INSERT INTO t () VALUES ()",
            "INSERT INTO t VALUES ()",
            "INSERT INTO t VALUES (1, 'a') RETURNING id",
            "INSERT INTO t VALUES (1, 'a') ON CONFLICT DO NOTHING",
            "INSERT INTO t (a, b) OVERRIDING SYSTEM VALUE VALUES (1, 'a')",
            "INSERT INTO t VALUES (1, /* comment */ 'a')",
            "INSERT INTO t VALUES (1, 'a') -- comment",
            "INSERT INTO a.b.c VALUES (1)",
            "INSERT INTO user.t VALUES (1)",
            "INSERT INTO public.user VALUES (1)",
            "INSERT INTO t VALUES (1, 'unterminated",
            "INSERT INTO t VALUES (1, 'a') \r\n",
            "INSERT INTO t VALUES (1, 'a') 'b'",
            "INSERT INTO t VALUES (1, 'a' || 'b')",
        ] {
            assert!(try_fast_parse_simple(sql, Lexing::default()).is_none(), "should fallback: {sql}");
        }
        let non_scs = Lexing { standard_conforming_strings: false, ..Lexing::default() };
        assert!(try_fast_parse_simple("SELECT v FROM t WHERE id = 1", non_scs).is_none());
    }
}
