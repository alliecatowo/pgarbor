//! `COPY` statement grammar (gram.y `CopyStmt`, `copy_opt_list`, `copy_generic_opt_list`).
//!
//! `sqlparser` 0.63 parses COPY options into a closed enum: it has no `DEFAULT`, `ON_ERROR`,
//! `REJECT_LIMIT`, `LOG_VERBOSITY`, `HEADER MATCH`, no `WHERE`, and keeps no positions. This module reads
//! the statement tokens itself and hands the nested query and the `WHERE` expression back to the ordinary
//! statement path. Option names and values are validated by the binder (`binder::copy`), as PostgreSQL
//! does in `ProcessCopyOptions`, so the grammar here accepts any option name.
use super::*;
use crate::extra_stmt::{CopyArg, CopyOptionAst, CopySourceAst, CopyStmt, CopyTargetAst};

/// Parse the chunk `tokens[start..end]` when it is a COPY statement; `None` for any other statement.
pub(super) fn parse(src: &SourceMap, tokens: &[TokenWithSpan], start: usize, end: usize) -> Result<Option<CopyStmt>> {
    if bare_word(&tokens[start].token).as_deref() != Some("COPY") {
        return Ok(None);
    }
    let sig: Vec<usize> = (start..end).filter(|&i| !matches!(tokens[i].token, Token::Whitespace(_))).collect();
    let mut p = CopyParser { src, tokens, sig, at: 1, end };
    p.statement().map(Some)
}

struct CopyParser<'a> {
    src: &'a SourceMap,
    tokens: &'a [TokenWithSpan],
    /// Token indexes of the significant tokens of the chunk.
    sig: Vec<usize>,
    /// Cursor into `sig`.
    at: usize,
    end: usize,
}

impl CopyParser<'_> {
    fn token_at(&self, k: usize) -> Option<&TokenWithSpan> {
        self.sig.get(k).map(|&i| &self.tokens[i])
    }

    fn peek(&self) -> Option<&Token> {
        self.token_at(self.at).map(|t| &t.token)
    }

    /// Upper-cased unquoted word at the cursor plus `ahead`.
    fn word(&self, ahead: usize) -> Option<String> {
        self.token_at(self.at + ahead).and_then(|t| bare_word(&t.token))
    }

    fn is(&self, ahead: usize, kw: &str) -> bool {
        self.word(ahead).as_deref() == Some(kw)
    }

    fn eat(&mut self, kw: &str) -> bool {
        let found = self.is(0, kw);
        if found {
            self.at += 1;
        }
        found
    }

    fn eat_token(&mut self, t: &Token) -> bool {
        let found = self.peek() == Some(t);
        if found {
            self.at += 1;
        }
        found
    }

    fn pos(&self) -> Option<u32> {
        self.token_at(self.at).and_then(|t| self.src.char_pos(t.span.start))
    }

    /// Syntax error at the cursor.
    fn error(&self) -> PgError {
        // The statement may be followed by `;` in the query string: PostgreSQL reports that token.
        let next = self.sig.get(self.at).copied().unwrap_or(self.end);
        match self.tokens[next..].iter().find(|t| !matches!(t.token, Token::Whitespace(_))) {
            Some(t) => syntax_error::token_problem(t, self.src),
            None => diag::syntax_error_eof(self.src.end_pos()),
        }
    }

    fn expect(&mut self, kw: &str) -> Result<()> {
        if self.eat(kw) { Ok(()) } else { Err(self.error()) }
    }

    fn expect_token(&mut self, t: &Token) -> Result<()> {
        if self.eat_token(t) { Ok(()) } else { Err(self.error()) }
    }

    /// Sig index of the `)` that closes the `(` at the cursor.
    fn close(&self) -> Option<usize> {
        let mut depth = 0usize;
        for k in self.at..self.sig.len() {
            match self.tokens[self.sig[k]].token {
                Token::LParen => depth += 1,
                Token::RParen => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return Some(k);
                    }
                }
                _ => {}
            }
        }
        None
    }

    fn statement(&mut self) -> Result<CopyStmt> {
        let mut options = Vec::new();
        let (source, is_from) = if matches!(self.peek(), Some(Token::LParen)) {
            (self.query_source()?, false)
        } else {
            // gram.y `COPY opt_binary qualified_name ...`.
            if self.is(0, "BINARY") {
                options.push(CopyOptionAst { name: "format".into(), arg: Some(CopyArg::Text("binary".into())), pos: self.pos() });
                self.at += 1;
            }
            let name = self.qualified_name()?;
            let columns = if matches!(self.peek(), Some(Token::LParen)) { self.column_list()? } else { Vec::new() };
            let is_from = if self.eat("FROM") {
                true
            } else if self.eat("TO") {
                false
            } else {
                return Err(self.error());
            };
            (CopySourceAst::Table { name, columns }, is_from)
        };
        let target = self.target()?;
        if matches!(source, CopySourceAst::Table { .. }) && (self.is(0, "DELIMITERS") || (self.is(0, "USING") && self.is(1, "DELIMITERS"))) {
            // The pre-7.3 spelling `[USING] DELIMITERS 'c'`.
            self.eat("USING");
            let pos = self.pos();
            self.at += 1;
            let value = self.string().ok_or_else(|| self.error())?;
            options.push(CopyOptionAst { name: "delimiter".into(), arg: Some(CopyArg::Text(value)), pos });
        }
        self.eat("WITH");
        if self.eat_token(&Token::LParen) {
            self.generic_options(&mut options)?;
        } else {
            self.legacy_options(&mut options)?;
        }
        let where_ = if self.is(0, "WHERE") && matches!(source, CopySourceAst::Table { .. }) {
            if !is_from {
                return Err(diag::syntax("WHERE clause not allowed with COPY TO", self.pos()));
            }
            self.at += 1;
            Some(self.where_expr()?)
        } else {
            None
        };
        if self.at < self.sig.len() {
            return Err(self.error());
        }
        Ok(CopyStmt { source, is_from, target, options, where_ })
    }

    /// `'(' PreparableStmt ')' TO`.
    fn query_source(&mut self) -> Result<CopySourceAst> {
        let Some(close) = self.close() else {
            self.at = self.sig.len();
            return Err(self.error());
        };
        if self.at + 1 == close {
            self.at = close;
            return Err(self.error());
        }
        let first = self.sig[self.at + 1];
        let preparable = matches!(self.tokens[first].token, Token::LParen)
            || matches!(
                bare_word(&self.tokens[first].token).as_deref(),
                Some("SELECT" | "VALUES" | "TABLE" | "WITH" | "INSERT" | "UPDATE" | "DELETE" | "MERGE")
            );
        if !preparable {
            self.at += 1;
            return Err(self.error());
        }
        // Parsed with the tokens that follow it, so an error at the end of the query names the `)`.
        let staged = stage_statement(self.src, self.tokens, first, self.sig[close - 1] + 1)
            .map_err(|e| self.at_close(e, close))?;
        self.at = close + 1;
        self.expect("TO")?;
        match staged.parsed {
            Parsed::Ast(statement) => Ok(CopySourceAst::Query {
                statement,
                overriding: staged.overriding,
                cte_overriding: staged.cte_overriding,
                table_layout: staged.table_layout.map(Box::new),
            }),
            Parsed::Extra(ExtraStatement::Unsupported { feature }) => Err(diag::unsupported_construct(&feature, None)),
            Parsed::Extra(_) => Err(PgError::internal("COPY query parsed as a utility statement")),
        }
    }

    /// `syntax error at end of input` inside the parentheses is an error at the closing one.
    fn at_close(&self, e: PgError, close: usize) -> PgError {
        if e.message == "syntax error at end of input" {
            return syntax_error::token_problem(&self.tokens[self.sig[close]], self.src);
        }
        e
    }

    /// `ColId`.
    fn name_part(&mut self) -> Result<sqlparser::ast::Ident> {
        let Some(t) = self.token_at(self.at) else { return Err(self.error()) };
        strict_check::colid(&[t], 0, self.src)?;
        self.ident()
    }

    /// `attr_name`, a `ColLabel`: after a dot every keyword is a name, reserved ones included.
    fn attr_name(&mut self) -> Result<sqlparser::ast::Ident> {
        if !matches!(self.peek(), Some(Token::Word(w)) if !w.value.is_empty()) {
            return Err(self.error());
        }
        self.ident()
    }

    fn ident(&mut self) -> Result<sqlparser::ast::Ident> {
        let Some(t) = self.token_at(self.at) else { return Err(self.error()) };
        let Token::Word(w) = &t.token else { return Err(self.error()) };
        let ident = sqlparser::ast::Ident { value: w.value.clone(), quote_style: w.quote_style, span: t.span };
        self.at += 1;
        Ok(ident)
    }

    /// `ColId ('.' ColLabel)*`.
    fn qualified_name(&mut self) -> Result<sqlparser::ast::ObjectName> {
        let mut parts = vec![self.name_part()?];
        while self.eat_token(&Token::Period) {
            parts.push(self.attr_name()?);
        }
        Ok(sqlparser::ast::ObjectName(parts.into_iter().map(sqlparser::ast::ObjectNamePart::Identifier).collect()))
    }

    /// `'(' ColId (',' ColId)* ')'`.
    fn column_list(&mut self) -> Result<Vec<sqlparser::ast::Ident>> {
        self.expect_token(&Token::LParen)?;
        let names = self.bare_columns()?;
        self.expect_token(&Token::RParen)?;
        Ok(names)
    }

    fn bare_columns(&mut self) -> Result<Vec<sqlparser::ast::Ident>> {
        let mut names = vec![self.name_part()?];
        while self.eat_token(&Token::Comma) {
            names.push(self.name_part()?);
        }
        Ok(names)
    }

    /// A string constant (`Sconst`), decoded.
    fn string(&mut self) -> Option<String> {
        let value = match self.peek() {
            // The tokenizer has already decoded the escapes of `E'..'` and `U&'..'`.
            Some(Token::SingleQuotedString(s) | Token::EscapedStringLiteral(s) | Token::UnicodeStringLiteral(s)) => s.clone(),
            Some(Token::DollarQuotedString(d)) => d.value.clone(),
            _ => return None,
        };
        self.at += 1;
        Some(value)
    }

    /// `opt_program copy_file_name`. STDIN and STDOUT are interchangeable in the grammar.
    fn target(&mut self) -> Result<CopyTargetAst> {
        let program = self.eat("PROGRAM");
        let pos = self.pos();
        if self.is(0, "STDIN") || self.is(0, "STDOUT") {
            if program {
                return Err(diag::syntax("STDIN/STDOUT not allowed with PROGRAM", pos));
            }
            self.at += 1;
            return Ok(CopyTargetAst::Pipe);
        }
        let name = self.string().ok_or_else(|| self.error())?;
        Ok(if program { CopyTargetAst::Program(name) } else { CopyTargetAst::File(name) })
    }

    /// `ColLabel copy_generic_opt_arg (',' ...)* ')'` after the opening parenthesis.
    fn generic_options(&mut self, out: &mut Vec<CopyOptionAst>) -> Result<()> {
        loop {
            let pos = self.pos();
            let name = match self.peek() {
                Some(Token::Word(w)) if w.quote_style.is_none() => w.value.to_ascii_lowercase(),
                Some(Token::Word(w)) if w.quote_style == Some('"') => w.value.clone(),
                _ => return Err(self.error()),
            };
            self.at += 1;
            let arg = self.generic_arg()?;
            out.push(CopyOptionAst { name, arg, pos });
            if self.eat_token(&Token::RParen) {
                return Ok(());
            }
            self.expect_token(&Token::Comma)?;
        }
    }

    fn generic_arg(&mut self) -> Result<Option<CopyArg>> {
        match self.peek() {
            Some(Token::Comma | Token::RParen) => return Ok(None),
            Some(Token::Mul) => {
                self.at += 1;
                return Ok(Some(CopyArg::Star));
            }
            Some(Token::LParen) => {
                self.at += 1;
                let mut items = Vec::new();
                loop {
                    items.push(self.word_or_string()?.ok_or_else(|| self.error())?);
                    if self.eat_token(&Token::RParen) {
                        return Ok(Some(CopyArg::List(items)));
                    }
                    self.expect_token(&Token::Comma)?;
                }
            }
            _ => {}
        }
        if self.is(0, "DEFAULT") {
            self.at += 1;
            return Ok(Some(CopyArg::Text("default".into())));
        }
        let sign = match self.peek() {
            Some(Token::Plus) => Some(""),
            Some(Token::Minus) => Some("-"),
            _ => None,
        };
        if sign.is_some() {
            self.at += 1;
        }
        if let Some(Token::Number(digits, _)) = self.peek() {
            let text = format!("{}{digits}", sign.unwrap_or(""));
            self.at += 1;
            return Ok(Some(CopyArg::Number(text)));
        }
        if sign.is_some() {
            return Err(self.error());
        }
        match self.word_or_string()? {
            Some(s) => Ok(Some(CopyArg::Text(s))),
            None => Err(self.error()),
        }
    }

    /// `opt_boolean_or_string`: TRUE, FALSE, ON, a non-reserved word or a string constant.
    fn word_or_string(&mut self) -> Result<Option<String>> {
        if let Some(s) = self.string() {
            return Ok(Some(s));
        }
        let Some(t) = self.token_at(self.at) else { return Ok(None) };
        let Token::Word(w) = &t.token else { return Ok(None) };
        let value = match w.quote_style {
            Some('"') if !w.value.is_empty() => w.value.clone(),
            None => {
                let lower = w.value.to_ascii_lowercase();
                // `NonReservedWord` also admits the type_func_name keywords, which ColId rejects.
                let allowed = matches!(lower.as_str(), "true" | "false" | "on") || !strict_check::is_reserved(&lower);
                if !allowed {
                    return Ok(None);
                }
                lower
            }
            _ => return Ok(None),
        };
        self.at += 1;
        Ok(Some(value))
    }

    /// `copy_opt_list`: the pre-9.0 option words.
    fn legacy_options(&mut self, out: &mut Vec<CopyOptionAst>) -> Result<()> {
        loop {
            let pos = self.pos();
            let Some(word) = self.word(0) else { return Ok(()) };
            let (name, arg) = match word.as_str() {
                "BINARY" => ("format", CopyArg::Text("binary".into())),
                "CSV" => ("format", CopyArg::Text("csv".into())),
                "FREEZE" => ("freeze", CopyArg::Text("true".into())),
                "HEADER" => ("header", CopyArg::Text("true".into())),
                "DELIMITER" | "NULL" | "QUOTE" | "ESCAPE" | "ENCODING" => {
                    self.at += 1;
                    if word != "ENCODING" {
                        self.eat("AS");
                    }
                    let value = self.string().ok_or_else(|| self.error())?;
                    out.push(CopyOptionAst { name: word.to_ascii_lowercase(), arg: Some(CopyArg::Text(value)), pos });
                    continue;
                }
                "FORCE" => {
                    self.at += 1;
                    let name = if self.eat("QUOTE") {
                        "force_quote"
                    } else if self.eat("NOT") {
                        self.expect("NULL")?;
                        "force_not_null"
                    } else {
                        self.expect("NULL")?;
                        "force_null"
                    };
                    let arg = if self.eat_token(&Token::Mul) {
                        CopyArg::Star
                    } else {
                        CopyArg::List(self.bare_columns()?.iter().map(crate::names::fold_ident).collect())
                    };
                    out.push(CopyOptionAst { name: name.into(), arg: Some(arg), pos });
                    continue;
                }
                _ => return Ok(()),
            };
            self.at += 1;
            out.push(CopyOptionAst { name: name.into(), arg: Some(arg), pos });
        }
    }

    /// The rest of the statement as an expression: parsed as the target list of a SELECT so that it goes
    /// through the ordinary expression rewrites.
    fn where_expr(&mut self) -> Result<Expr> {
        let Some(&first) = self.sig.get(self.at) else { return Err(self.error()) };
        // The predicate ends before a `)` it did not open, which would close the wrapper
        // below and hand the rest of the input to the SELECT. `statement` rejects that token.
        let mut depth = 0usize;
        let stop = (self.at..self.sig.len())
            .find(|&k| match self.tokens[self.sig[k]].token {
                Token::LParen => {
                    depth += 1;
                    false
                }
                Token::RParen if depth == 0 => true,
                Token::RParen => {
                    depth -= 1;
                    false
                }
                _ => false,
            })
            .unwrap_or(self.sig.len());
        if stop == self.at {
            return Err(self.error());
        }
        let last = self.sig[stop - 1];
        let start = self.tokens[first].span.start;
        let end = self.tokens[last].span.end;
        // Parenthesize the whole expression. Query-only clauses such as WHERE,
        // ORDER BY and aliases are invalid inside that expression.
        let mut toks = vec![
            TokenWithSpan::new(Token::make_keyword("SELECT"), Span::new(start, start)),
            TokenWithSpan::new(Token::LParen, Span::new(start, start)),
        ];
        toks.extend(self.tokens[first..=last].iter().cloned());
        toks.push(TokenWithSpan::new(Token::RParen, Span::new(end, end)));
        // An error at the wrapper's `)` or past it belongs to whatever follows the predicate.
        let staged = stage_statement(self.src, &toks, 0, toks.len()).map_err(|e| {
            if e.message == "syntax error at end of input" || e.position == self.src.char_pos(end) {
                self.at = stop;
                return self.error();
            }
            e
        })?;
        let mut parsed = None;
        if let Parsed::Ast(stmt) = staged.parsed
            && let Statement::Query(q) = *stmt
                && let sqlparser::ast::SetExpr::Select(s) = *q.body {
                    let mut items = s.projection;
                    if items.len() == 1 && s.from.is_empty()
                        && let Some(sqlparser::ast::SelectItem::UnnamedExpr(Expr::Nested(e))) = items.pop() {
                            parsed = Some(*e);
                        }
                }
        self.at = stop;
        parsed.ok_or_else(|| self.error())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn copy(sql: &str) -> CopyStmt {
        match parse_one(sql).unwrap_or_else(|e| panic!("{sql}: {}", e.message)).parsed {
            Parsed::Extra(ExtraStatement::Copy(c)) => *c,
            other => panic!("{sql}: {other:?}"),
        }
    }

    fn fail(sql: &str) -> (String, Option<u32>) {
        let e = super::super::parse(sql).expect_err(sql).into_inner();
        assert_eq!(e.sqlstate.code(), "42601", "{sql}");
        (e.message, e.position)
    }

    #[test]
    fn generic_and_legacy_options_reduce_to_the_same_names() {
        let c = copy("COPY t (a, \"B\") FROM STDIN WITH (FORMAT csv, HEADER match, on_error ignore, reject_limit 5, default '\\D')");
        assert!(c.is_from);
        let names: Vec<&str> = c.options.iter().map(|o| o.name.as_str()).collect();
        assert_eq!(names, ["format", "header", "on_error", "reject_limit", "default"]);
        assert_eq!(c.options[3].arg, Some(CopyArg::Number("5".into())));
        let c = copy("COPY t TO STDOUT WITH CSV HEADER QUOTE AS '*' FORCE QUOTE a, b NULL 'x'");
        let names: Vec<&str> = c.options.iter().map(|o| o.name.as_str()).collect();
        assert_eq!(names, ["format", "header", "quote", "force_quote", "null"]);
        assert_eq!(c.options[3].arg, Some(CopyArg::List(vec!["a".into(), "b".into()])));
        let c = copy("COPY BINARY t TO '/tmp/x'");
        assert_eq!(c.target, CopyTargetAst::File("/tmp/x".into()));
        assert_eq!(c.options.len(), 1);
    }

    #[test]
    fn where_and_nested_statements() {
        assert!(copy("COPY t FROM STDIN WHERE a > 1 AND b LIKE 'x%'").where_.is_some());
        assert!(copy("COPY U&\"d\\0061t\" TO STDOUT").where_.is_none());
        assert!(fail("COPY t FROM STDIN WHERE true WHERE false").0.contains("syntax error"));
        let c = copy("COPY (INSERT INTO t VALUES (1) RETURNING a) TO STDOUT (FORMAT csv)");
        assert!(matches!(c.source, CopySourceAst::Query { .. }));
        assert_eq!(fail("COPY t TO STDOUT WHERE a > 1"), ("WHERE clause not allowed with COPY TO".into(), Some(18)));
    }

    #[test]
    fn where_cannot_close_its_own_wrapper() {
        let at = |token: &str, position| (format!("syntax error at or near \"{token}\""), Some(position));
        for tail in ["WHERE (false", "LIMIT (0", "ORDER BY (1", "UNION (SELECT 1"] {
            assert_eq!(fail(&format!("COPY t FROM STDIN WHERE true) {tail};")), at(")", 29), "{tail}");
        }
        assert_eq!(fail("COPY t FROM STDIN WHERE (true));"), at(")", 31));
        assert_eq!(fail("COPY t FROM STDIN WHERE );"), at(")", 25));
        assert_eq!(fail("COPY t FROM STDIN WHERE a =;"), at(";", 28));
        assert_eq!(fail("COPY t FROM STDIN WHERE (true;"), at(";", 30));
        assert_eq!(fail("COPY t FROM STDIN WHERE a ="), ("syntax error at end of input".into(), Some(28)));
        // An earlier error in the predicate is still the one reported.
        assert_eq!(fail("COPY t FROM STDIN WHERE a = ) x (;"), at(")", 29));
        assert_eq!(fail("COPY t FROM STDIN WHERE true true) x;"), at("true", 30));
        assert!(copy("COPY t FROM STDIN WHERE (a) AND (b);").where_.is_some());
    }

    #[test]
    fn grammar_errors_point_at_the_token() {
        assert_eq!(fail("COPY (SELECT 1) FROM STDIN"), ("syntax error at or near \"FROM\"".into(), Some(17)));
        assert_eq!(fail("COPY t FROM"), ("syntax error at end of input".into(), Some(12)));
        assert_eq!(fail("COPY t FROM;"), ("syntax error at or near \";\"".into(), Some(12)));
        assert_eq!(fail("COPY t FROM PROGRAM STDIN"), ("STDIN/STDOUT not allowed with PROGRAM".into(), Some(21)));
        assert_eq!(fail("COPY t TO STDOUT (format csv"), ("syntax error at end of input".into(), Some(29)));
        assert_eq!(fail("COPY t TO STDOUT ()"), ("syntax error at or near \")\"".into(), Some(19)));
        assert_eq!(fail("COPY t TO STDOUT CSV bogus"), ("syntax error at or near \"bogus\"".into(), Some(22)));
    }

    #[test]
    fn reserved_words_are_names_only_after_a_dot() {
        for sql in ["COPY public.select TO STDOUT", "COPY public . user (a) FROM STDIN", "COPY db.where.table TO STDOUT"] {
            super::super::parse(sql).expect(sql);
            copy(sql);
        }
        assert_eq!(fail("COPY select TO STDOUT"), ("syntax error at or near \"select\"".into(), Some(6)));
        assert_eq!(fail("COPY public.t (user) TO STDOUT"), ("syntax error at or near \"user\"".into(), Some(16)));
        assert_eq!(fail("COPY public.\"\" TO STDOUT").0, "zero-length delimited identifier at or near \"\"\"\"");
    }
}
