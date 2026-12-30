//! Type declarations, SQL expression/statement fragment readers, syntax checks,
//! variable/cursor name resolution, and assignment target parsing.
use super::*;

impl<'a> Parser<'a> {
    pub(super) fn check_type(&self, name: &str, ty: VarType) -> PResult<()> {
        compile::check_variable_type(self.env, name, ty).map_err(|e| self.nopos(e))
    }

    /// Read a data type (PG `read_datatype`).
    pub(super) fn read_type(&mut self) -> PResult<(PlType, VarType)> {
        let start_pos = self.pos;
        // name%TYPE / name%ROWTYPE, with an optional array decoration.
        if let Some(name) = self.name_at(self.pos) {
            let after = self.pos + 2 * name.len() - 1;
            let word = |w: &str| self.toks.get(after + 1).is_some_and(|t| t.is_word(w));
            if self.toks.get(after).is_some_and(|t| t.is_op("%")) && (word("type") || word("rowtype")) {
                let is_row = word("rowtype");
                self.pos = after + 2;
                let offset = self.toks[start_pos].start;
                let found = if is_row { compile::row_type(self.env, &name) } else { self.type_of_name(&name) };
                let mut found = found.map_err(|e| self.nopos(e))?;
                let array = self.read_array_decoration()?;
                if array {
                    found = compile::array_of(self.env, found).map_err(|e| self.nopos(e))?;
                }
                let ty = match (is_row, array) {
                    (false, _) => PlType::VarType { name, array, offset },
                    (true, false) => PlType::RowType { name, offset },
                    (true, true) => {
                        let quoted: Vec<String> = name.iter().map(|n| format!("\"{}\"", n.replace('"', "\"\""))).collect();
                        PlType::Named(PlSql { text: format!("{}[]", quoted.join(".")), offset })
                    }
                };
                return Ok((ty, found));
            }
        }
        let mut depth = 0i32;
        loop {
            let Some(t) = self.peek() else {
                let message = if depth != 0 { "mismatched parentheses" } else { "incomplete data type declaration" };
                return Err(self.msg_here(message));
            };
            let ends = t.is_op(";") || t.is_op("=") || t.is_op(":=") || t.is_word("collate") || t.is_word("not") || t.is_word("default");
            if ends || (depth == 0 && (t.is_op(",") || t.is_op(")"))) {
                break;
            }
            if t.is_op("(") {
                depth += 1;
            } else if t.is_op(")") {
                depth -= 1;
            }
            self.pos += 1;
        }
        if self.pos == start_pos {
            return Err(self.msg_here("missing data type declaration"));
        }
        let start = self.toks[start_pos].start;
        let text = self.src[start..self.toks[self.pos - 1].end].to_string();
        let found = compile::named_type(self.env, &text).map_err(|mut e| {
            let chars = match e.position.take() {
                Some(p) => (p as usize).saturating_sub(1),
                None if e.message.ends_with("at end of input") => text.chars().count(),
                None => 0,
            };
            let at = start + text.char_indices().nth(chars).map_or(text.len(), |(i, _)| i);
            if let Some(t) = self.toks.iter().find(|t| t.start == at && e.message.starts_with("syntax error at or near")) {
                e.message = format!("syntax error at or near \"{}\"", &self.src[t.start..t.end]);
            }
            perr(e, Some(at))
        })?;
        Ok((PlType::Named(PlSql { text, offset: start }), found))
    }

    /// `ARRAY`, `[n]`, `[]` after `%TYPE`.
    fn read_array_decoration(&mut self) -> PResult<bool> {
        let mut array = false;
        if self.at_word("array") {
            self.pos += 1;
            array = true;
        }
        while self.at_op("[") {
            array = true;
            self.pos += 1;
            if self.peek().is_some_and(|t| t.kind == TokKind::Number) {
                self.pos += 1;
            }
            if !self.at_op("]") {
                return Err(self.msg_here("syntax error, expected \"]\""));
            }
            self.pos += 1;
        }
        Ok(array)
    }

    /// `variable%TYPE`, else `table.column%TYPE`.
    fn type_of_name(&self, name: &[String]) -> pgarbor_common::Result<VarType> {
        if let Some((var, used)) = self.ns.lookup(name).filter(|_| name.len() < 3)
            && used == name.len() {
                return Ok(self.ns.var(var).ty);
            }
        match name.split_last() {
            Some((column, relation)) if !relation.is_empty() => compile::column_type(self.env, relation, column),
            _ => Err(PgError::new(
                SqlState::UNDEFINED_OBJECT,
                format!("variable \"{}\" does not exist", name.join(".")),
            )),
        }
    }

    /// Read SQL text up to one of `until` (operators or words) at paren depth 0. Returns the fragment and
    /// the terminator token (consumed). `expected` names the terminator in errors.
    pub(super) fn read_expr(&mut self, until: &[&str], expected: &str) -> PResult<(PlSql, Tok)> {
        let start = self.pos;
        let read = self.read_construct(until, expected, true)?;
        if self.check_syntax {
            self.dup_tokens.borrow_mut().extend(start..self.pos);
        }
        Ok(read)
    }

    /// The lexer's warnings (see `lex_marks`) with the other warnings, in token order: a token's lexer
    /// warnings come before the warnings that follow it, and an expression's come a second time.
    pub(super) fn in_token_order(&self, rest: Vec<PlParseError>, read: usize) -> Vec<PlParseError> {
        let mut out = Vec::with_capacity(rest.len());
        let dup = self.dup_tokens.borrow();
        for (idx, tok) in self.toks.iter().enumerate().take(read) {
            let Some(ws) = self.lex_marks.get(&idx) else { continue };
            for _ in 0..(if dup.contains(&idx) { 2 } else { 1 }) {
                out.extend(ws.iter().map(|w| PlParseError { error: w.clone(), offset: Some(tok.start), line: tok.line, earlier: Vec::new() }));
            }
        }
        out.extend(rest);
        out.sort_by_key(|w| w.offset);
        out
    }

    pub(super) fn read_construct(&mut self, until: &[&str], expected: &str, is_expr: bool) -> PResult<(PlSql, Tok)> {
        let start_pos = self.pos;
        let mut depth = 0i32;
        loop {
            let Some(t) = self.peek().cloned() else {
                if depth != 0 {
                    return Err(self.msg_here("mismatched parentheses"));
                }
                let what = if is_expr { "expression" } else { "statement" };
                return Err(perr(
                    PgError::new(SqlState::SYNTAX_ERROR, format!("missing \"{expected}\" at end of SQL {what}")),
                    Some(self.eof_offset()),
                ));
            };
            if depth == 0 && until.iter().any(|u| t.is_op(u) || t.is_word(u)) {
                break;
            }
            if t.is_op("(") || t.is_op("[") {
                depth += 1;
            } else if t.is_op(")") || t.is_op("]") {
                depth -= 1;
                if depth < 0 {
                    return Err(self.msg_at_tok("mismatched parentheses", &t));
                }
            } else if t.is_op(";") {
                if depth != 0 {
                    return Err(self.msg_at_tok("mismatched parentheses", &t));
                }
                let what = if is_expr { "expression" } else { "statement" };
                return Err(perr(
                    PgError::new(SqlState::SYNTAX_ERROR, format!("missing \"{expected}\" at end of SQL {what}")),
                    Some(t.start),
                ));
            }
            self.pos += 1;
        }
        let term = self.next().ok_or_else(|| self.syntax_here())?;
        if self.pos - 1 == start_pos {
            let msg = if is_expr { "missing expression" } else { "missing SQL statement" };
            return Err(self.msg_at_tok(msg, &term));
        }
        let start = self.toks[start_pos].start;
        let end = self.toks[self.pos - 2].end;
        let sql = PlSql { text: self.src[start..end].to_string(), offset: start };
        if is_expr {
            self.check_expression(&sql, start_pos, self.pos - 1)?;
        }
        Ok((sql, term))
    }

    /// SQL statement text up to `;` (consumed).
    pub(super) fn read_statement(&mut self) -> PResult<PlSql> {
        let sql = self.read_construct(&[";"], ";", false)?.0;
        self.check_sql("", &sql)?;
        Ok(sql)
    }

    /// The syntax of an expression, made of the tokens `from..to` (PG's grammar for `PLpgSQL_Expr`: a SELECT
    /// without the word, a set operation or INTO).
    fn check_expression(&self, sql: &PlSql, from: usize, to: usize) -> PResult<()> {
        if !self.check_syntax {
            return Ok(());
        }
        let mut depth = 0i32;
        let refused = (from..to).find(|&i| {
            let t = &self.toks[i];
            match t.text.as_str() {
                "(" | "[" if t.kind == TokKind::Op => depth += 1,
                ")" | "]" if t.kind == TokKind::Op => depth -= 1,
                "union" | "intersect" | "except" | "into" if depth == 0 && t.kind == TokKind::Word => {
                    return i == from || !(self.toks[i - 1].is_op(".") || self.toks[i - 1].is_word("as"));
                }
                _ => {}
            }
            false
        });
        let checked = self.check_sql("SELECT ", sql);
        match refused.map(|i| &self.toks[i]) {
            Some(t) if !matches!(&checked, Err(e) if e.offset.is_some_and(|o| o < t.start)) => {
                Err(self.syntax_at(t.start, Some(t)))
            }
            _ => checked,
        }
    }

    /// The syntax of `sql` after `prefix` (PG `check_sql_expr`).
    pub(super) fn check_sql(&self, prefix: &str, sql: &PlSql) -> PResult<()> {
        self.check_sql_in(prefix, sql, "")
    }

    fn check_sql_in(&self, prefix: &str, sql: &PlSql, suffix: &str) -> PResult<()> {
        if !self.check_syntax {
            return Ok(());
        }
        // PG lexes the text again to check it, with its warnings.
        let end = sql.offset + sql.text.len();
        let checked = self.toks.iter().enumerate().filter(|(_, t)| t.start >= sql.offset && t.start < end);
        self.dup_tokens.borrow_mut().extend(checked.map(|(i, _)| i));
        let Err(mut e) = crate::parser::parse(&format!("{prefix}{}{suffix}", sql.text)) else { return Ok(()) };
        // PostgreSQL has every statement; one PGArbor lacks is refused when it runs.
        if e.sqlstate == SqlState::FEATURE_NOT_SUPPORTED {
            return Ok(());
        }
        let skip = prefix.chars().count() + 1;
        let at = match e.position.take() {
            Some(p) => (p as usize).saturating_sub(skip),
            None if e.message.ends_with("at end of input") => sql.text.chars().count(),
            None => 0,
        };
        let rest = &self.src[sql.offset..];
        let offset = rest.char_indices().nth(at).map_or(rest.len(), |(i, _)| i);
        Err(perr(e, Some(sql.offset + offset)))
    }

    // ------------------------------------------------------------ names

    pub(super) fn is_name(t: &Tok) -> bool {
        t.kind == TokKind::QuotedIdent || (t.kind == TokKind::Word && !RESERVED.contains(&t.text.as_str()))
    }

    /// The name at token `at`, of up to three parts (PG `plpgsql_yylex`).
    pub(super) fn name_at(&self, at: usize) -> Option<Vec<String>> {
        let first = self.toks.get(at).filter(|t| Self::is_name(t) || t.kind == TokKind::Param)?;
        let mut names = vec![first.text.clone()];
        while names.len() < 3 && self.toks.get(at + 2 * names.len() - 1).is_some_and(|t| t.is_op(".")) {
            match self.toks.get(at + 2 * names.len()) {
                Some(t) if Self::is_name(t) => names.push(t.text.clone()),
                _ => break,
            }
        }
        Some(names)
    }

    pub(super) fn datum(&self, names: &[String]) -> Option<Datum> {
        self.ns.lookup(names).map(|(var, used)| Datum { var, field: used < names.len() })
    }

    pub(super) fn datum_at(&self, at: usize) -> Option<Datum> {
        self.datum(&self.name_at(at)?)
    }

    pub(super) fn variable(&self, d: Datum) -> &Variable {
        self.ns.var(d.var)
    }

    /// Not a field of a record, but the record.
    pub(super) fn is_row(&self, d: Datum) -> bool {
        !d.field && self.variable(d).ty.record
    }

    /// PG `current_token_is_not_variable`.
    pub(super) fn not_a_variable(&self) -> PlParseError {
        let (Some(t), Some(names)) = (self.peek(), self.name_at(self.pos)) else { return self.syntax_here() };
        if names.len() == 1 && t.kind == TokKind::Word && UNRESERVED.contains(&t.text.as_str()) {
            return self.syntax_here();
        }
        self.error_at(SqlState::SYNTAX_ERROR, format!("\"{}\" is not a known variable", names.join(".")), t.start)
    }

    pub(super) fn error_at(&self, state: SqlState, message: impl Into<String>, offset: usize) -> PlParseError {
        perr(PgError::new(state, message.into()), Some(offset))
    }

    /// The variable or record field at the current token, which `INTO`, `FOR`, ... assign to.
    pub(super) fn read_variable(&mut self) -> PResult<(PlTarget, Datum)> {
        let names = self.name_at(self.pos);
        let Some((name, d)) = names.and_then(|n| self.datum(&n).map(|d| (n, d))) else {
            return Err(self.not_a_variable());
        };
        let start = self.toks[self.pos].start;
        self.pos += 2 * name.len() - 1;
        let text = self.src[start..self.toks[self.pos - 1].end].to_string();
        Ok((PlTarget { name, subscripts: Vec::new(), text, offset: start }, d))
    }

    pub(super) fn check_assignable(&self, d: Datum, offset: usize) -> PResult<()> {
        let v = self.variable(d);
        if v.constant {
            let message = format!("variable \"{}\" is declared CONSTANT", v.name);
            return Err(self.error_at(ERROR_IN_ASSIGNMENT, message, offset));
        }
        Ok(())
    }

    /// The variables after a first scalar one that are assigned with it.
    pub(super) fn read_scalar_list(&mut self, first: PlTarget, d: Datum) -> PResult<Vec<PlTarget>> {
        self.check_assignable(d, first.offset)?;
        let mut targets = vec![first];
        while self.at_op(",") {
            self.pos += 1;
            let (target, d) = self.read_variable()?;
            self.check_assignable(d, target.offset)?;
            if self.is_row(d) {
                let message = format!("\"{}\" is not a scalar variable", target.name.join("."));
                return Err(self.error_at(SqlState::SYNTAX_ERROR, message, target.offset));
            }
            targets.push(target);
        }
        Ok(targets)
    }

    /// The simple cursor variable of OPEN, FETCH, MOVE and CLOSE.
    pub(super) fn read_cursor(&mut self) -> PResult<(String, usize)> {
        let (target, d) = self.read_variable()?;
        if d.field || self.is_row(d) || self.at_op("[") {
            let message = "cursor variable must be a simple variable";
            return Err(self.error_at(SqlState::DATATYPE_MISMATCH, message, target.offset));
        }
        let v = self.variable(d);
        if v.ty.oid != oids::REFCURSOR {
            let message = format!("variable \"{}\" must be of type cursor or refcursor", v.name);
            return Err(self.error_at(SqlState::DATATYPE_MISMATCH, message, target.offset));
        }
        Ok((target.name.join("."), d.var))
    }

    /// The arguments of a bound cursor up to `until` (consumed), without the parentheses (PG
    /// `read_cursor_args`).
    pub(super) fn read_cursor_args(&mut self, cursor: usize, until: &str) -> PResult<Option<PlSql>> {
        let v = self.ns.var(cursor);
        let (name, params) = (v.name.clone(), v.cursor.clone().unwrap_or_default());
        let at_until = |p: &Self| p.at_op(until) || p.at_word(until);
        let here = self.peek().map_or(self.eof_offset(), |t| t.start);
        if params.is_empty() {
            if self.at_op("(") {
                return Err(self.error_at(SqlState::SYNTAX_ERROR, format!("cursor \"{name}\" has no arguments"), here));
            }
            if !at_until(self) {
                return Err(self.syntax_here());
            }
            self.pos += 1;
            return Ok(None);
        }
        if !self.at_op("(") {
            return Err(self.error_at(SqlState::SYNTAX_ERROR, format!("cursor \"{name}\" has arguments"), here));
        }
        self.pos += 1;
        let first = self.pos;
        let mut given = vec![false; params.len()];
        for n in 0..params.len() {
            let mut param = n;
            let at = self.peek().map_or(self.eof_offset(), |t| t.start);
            let named = self.peek_at(1).is_some_and(|t| t.is_op(":=") || t.is_op("=>"));
            if let Some(t) = self.peek().filter(|t| named && Self::is_name(t)).cloned() {
                param = match params.iter().position(|p| *p == t.text) {
                    Some(i) => i,
                    None => {
                        let message = format!("cursor \"{name}\" has no argument named \"{}\"", t.text);
                        return Err(self.error_at(SqlState::SYNTAX_ERROR, message, t.start));
                    }
                };
                self.pos += 2;
            }
            if std::mem::replace(&mut given[param], true) {
                let message =
                    format!("value for parameter \"{}\" of cursor \"{name}\" specified more than once", params[param]);
                return Err(self.error_at(SqlState::SYNTAX_ERROR, message, at));
            }
            let (_, end) = self.read_expr(&[",", ")"], ",\" or \")")?;
            let last = n + 1 == params.len();
            if end.is_op(")") != last {
                let count = if last { "too many" } else { "not enough" };
                let message = format!("{count} arguments for cursor \"{name}\"");
                return Err(self.error_at(SqlState::SYNTAX_ERROR, message, end.start));
            }
        }
        if !at_until(self) {
            return Err(self.syntax_here());
        }
        let (start, end) = (self.toks[first].start, self.toks[self.pos - 2].end);
        self.pos += 1;
        Ok(Some(PlSql { text: self.src[start..end].to_string(), offset: start }))
    }

    /// `target [.field|[sub]]* {:= | =} expr ;` when the statement has that shape.
    pub(super) fn try_assignment(&mut self) -> PResult<Option<PlStmtKind>> {
        let save = self.pos;
        let Some(first) = self.peek().cloned() else { return Ok(None) };
        if !(Self::is_name(&first) || first.kind == TokKind::Param) {
            return Ok(None);
        }
        // Look ahead for the shape without consuming.
        let mut k = self.pos + 1;
        loop {
            match self.toks.get(k) {
                Some(t) if t.is_op(".") => {
                    if self.toks.get(k + 1).is_some_and(|n| n.is_ident()) {
                        k += 2;
                        continue;
                    }
                    return Ok(None);
                }
                Some(t) if t.is_op("[") => {
                    let mut depth = 0;
                    while let Some(t) = self.toks.get(k) {
                        if t.is_op("[") || t.is_op("(") {
                            depth += 1;
                        } else if t.is_op("]") || t.is_op(")") {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        } else if t.is_op(";") {
                            return Ok(None);
                        }
                        k += 1;
                    }
                    k += 1;
                    continue;
                }
                Some(t) if t.is_op(":=") || t.is_op("=") => break,
                _ => return Ok(None),
            }
        }
        let Some(d) = self.datum_at(save) else { return Ok(None) };
        self.check_assignable(d, first.start)?;
        let target = self.read_target()?;
        if !(self.at_op(":=") || self.at_op("=")) {
            self.pos = save;
            return Ok(None);
        }
        self.pos += 1;
        let expr = self.read_expr(&[";"], ";")?.0;
        let end = expr.offset + expr.text.len();
        let full = PlSql { text: self.src[target.offset..end].to_string(), offset: target.offset };
        Ok(Some(PlStmtKind::Assign { target, expr, full }))
    }

    /// `name[.name]*[subscripts]*`.
    fn read_target(&mut self) -> PResult<PlTarget> {
        let first = self.next().ok_or_else(|| self.syntax_here())?;
        let mut name = vec![first.text.clone()];
        let mut end = first.end;
        let mut subscripts = Vec::new();
        loop {
            if self.at_op(".") && self.peek_at(1).is_some_and(|t| t.is_ident()) && subscripts.is_empty() {
                self.pos += 1;
                let t = self.next().ok_or_else(|| self.syntax_here())?;
                end = t.end;
                name.push(t.text);
                continue;
            }
            if self.at_op("[") {
                self.pos += 1;
                // An index, or the bounds of a slice.
                let (e, term) = self.read_construct(&["]"], "]", false)?;
                self.check_sql_in("SELECT v[", &e, "]")?;
                end = term.end;
                subscripts.push(e);
                continue;
            }
            break;
        }
        Ok(PlTarget { name, subscripts, text: self.src[first.start..end].to_string(), offset: first.start })
    }

    /// `[STRICT] target [, target ...]` after INTO.
    pub(super) fn read_into_targets(&mut self) -> PResult<(bool, Vec<PlTarget>)> {
        let mut strict = false;
        if self.at_word("strict") {
            self.pos += 1;
            strict = true;
        }
        // A row or record is the only target, or none of them.
        let (first, d) = self.read_variable()?;
        if !self.is_row(d) {
            return Ok((strict, self.read_scalar_list(first, d)?));
        }
        self.check_assignable(d, first.offset)?;
        if let Some(comma) = self.peek().filter(|t| t.is_op(",")) {
            let message = "record variable cannot be part of multiple-item INTO list";
            return Err(self.error_at(SqlState::SYNTAX_ERROR, message, comma.start));
        }
        Ok((strict, vec![first]))
    }
}
