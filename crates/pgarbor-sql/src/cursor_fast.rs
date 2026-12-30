//! Zero-tokenizer, zero-sqlparser fast-path cursor for trivial ASCII DML/SELECT/tx statements.
use super::*;

pub(super) struct FastCursor<'a> {
    pub(super) sql: &'a str,
    pub(super) bytes: &'a [u8],
    pub(super) pos: usize,
    pub(super) line: u64,
    pub(super) line_start: usize,
    pub(super) saw_insert: bool,
}

impl<'a> FastCursor<'a> {
    #[inline]
    pub(super) fn skip_ws(&mut self) {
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
    pub(super) fn skip_ws_and_semis(&mut self) {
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

    pub(super) fn parse_one_stmt(&mut self) -> Option<(usize, usize, Statement)> {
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
