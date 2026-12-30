//! Statement list, exception handlers, statement dispatch, SQL statements,
//! conditionals (`IF`, `CASE`), and loop (`LOOP`, `WHILE`, `FOR`, `FOREACH`) parsing.
use super::*;

impl<'a> Parser<'a> {
    pub(super) fn parse_stmts(&mut self) -> PResult<Vec<PlStmt>> {
        pgarbor_common::stack::check().map_err(|e| perr(e, None))?;
        let mut out = Vec::new();
        loop {
            match self.peek() {
                None => return Ok(out),
                Some(t) if t.kind == TokKind::Word && LIST_END.contains(&t.text.as_str()) => return Ok(out),
                _ => {}
            }
            out.push(self.parse_stmt()?);
        }
    }

    pub(super) fn parse_handlers(&mut self) -> PResult<Vec<PlHandler>> {
        let mut out = Vec::new();
        while self.at_word("when") {
            let line = self.line();
            self.pos += 1;
            let mut conds = Vec::new();
            loop {
                let t = self.next().ok_or_else(|| self.syntax_here())?;
                if t.is_word("sqlstate") {
                    let s = self.next().ok_or_else(|| self.syntax_here())?;
                    if s.kind != TokKind::Str {
                        return Err(self.syntax_at(s.start, Some(&s)));
                    }
                    if s.text.len() != 5 || !s.text.bytes().all(|b| b.is_ascii_digit() || b.is_ascii_uppercase()) {
                        return Err(self.msg_at_tok("invalid SQLSTATE code", &s));
                    }
                    conds.push(PlCondition::SqlState(s.text));
                } else if t.is_word("others") {
                    conds.push(PlCondition::Others);
                } else if t.is_ident() {
                    let lower = t.text.to_ascii_lowercase();
                    let mut found = false;
                    for (n, s) in errcodes::CONDITIONS {
                        if *n == lower {
                            conds.push(PlCondition::SqlState((*s).to_string()));
                            found = true;
                        }
                    }
                    if !found {
                        return Err(self.nopos(PgError::new(
                            SqlState::UNDEFINED_OBJECT,
                            format!("unrecognized exception condition \"{}\"", t.text),
                        )));
                    }
                } else {
                    return Err(self.syntax_at(t.start, Some(&t)));
                }
                if self.at_word("or") {
                    self.pos += 1;
                    continue;
                }
                break;
            }
            self.expect_word("then")?;
            let body = self.parse_stmts()?;
            out.push(PlHandler { conditions: conds, body, line });
        }
        if out.is_empty() {
            return Err(self.syntax_here());
        }
        Ok(out)
    }

    fn parse_stmt(&mut self) -> PResult<PlStmt> {
        let start = self.peek().map(|t| t.start).unwrap_or(0);
        let mut s = self.parse_stmt_inner()?;
        s.offset = start;
        self.line_read = s.line;
        Ok(s)
    }

    fn parse_stmt_inner(&mut self) -> PResult<PlStmt> {
        let t = match self.peek() {
            Some(t) => t.clone(),
            None => return Err(self.syntax_here()),
        };
        let line = t.line;
        let mk = |kind| Ok(PlStmt { kind, line, offset: 0 });
        if t.is_op("<<") {
            let label = self.opt_label()?;
            let nt = self.peek().cloned();
            let nline = nt.as_ref().map(|t| t.line).unwrap_or(line);
            return match nt {
                Some(n) if n.is_word("begin") || n.is_word("declare") => {
                    let b = self.parse_block(label)?;
                    self.expect_semi()?;
                    Ok(PlStmt { kind: PlStmtKind::Block(b), line: nline, offset: 0 })
                }
                Some(n) if n.is_word("loop") || n.is_word("while") || n.is_word("for") || n.is_word("foreach") => {
                    let mut s = self.parse_stmt_with_label(label)?;
                    s.line = nline;
                    Ok(s)
                }
                _ => Err(self.syntax_here()),
            };
        }
        if t.is_op(";") {
            return Err(self.syntax_here());
        }
        if !t.is_ident() && t.kind != TokKind::Param {
            return Err(self.syntax_here());
        }
        if let Some(stmt) = self.try_assignment()? {
            return mk(stmt);
        }
        self.check_statement_word()?;
        let recorded_first = match t.text.as_str() {
            "return" => !self.peek_at(1).is_some_and(|n| n.is_word("next") || n.is_word("query")),
            word => matches!(word, "raise" | "perform" | "call" | "do" | "assert" | "execute" | "exit" | "continue"),
        };
        if recorded_first && t.kind == TokKind::Word {
            self.line_read = line;
        }
        if t.kind == TokKind::QuotedIdent {
            return self.parse_sql_stmt();
        }
        match t.text.as_str() {
            "begin" | "declare" => {
                let b = self.parse_block(None)?;
                self.expect_semi()?;
                mk(PlStmtKind::Block(b))
            }
            "if" => self.parse_if(),
            "case" => self.parse_case(),
            "loop" | "while" | "for" | "foreach" => self.parse_stmt_with_label(None),
            "exit" | "continue" => {
                self.pos += 1;
                let is_continue = t.text == "continue";
                let mut label = None;
                let mut label_at = t.start;
                if let Some(l) = self.peek().filter(|l| Self::is_name(l)).cloned() {
                    self.pos += 1;
                    label_at = l.start;
                    label = Some(l.text);
                }
                let mut cond = None;
                if self.at_word("when") {
                    self.pos += 1;
                    cond = Some(self.read_expr(&[";"], ";")?.0);
                } else {
                    self.expect_semi()?;
                }
                match &label {
                    Some(l) => match self.ns.label(l) {
                        None => {
                            let message =
                                format!("there is no label \"{l}\" attached to any block or loop enclosing this statement");
                            return Err(self.error_at(SqlState::SYNTAX_ERROR, message, label_at));
                        }
                        Some(kind) if is_continue && kind != LabelKind::Loop => {
                            let message = format!("block label \"{l}\" cannot be used in CONTINUE");
                            return Err(self.error_at(SqlState::SYNTAX_ERROR, message, label_at));
                        }
                        Some(_) => {}
                    },
                    None if !self.ns.in_loop() => {
                        let message = if is_continue {
                            "CONTINUE cannot be used outside a loop"
                        } else {
                            "EXIT cannot be used outside a loop, unless it has a label"
                        };
                        return Err(self.error_at(SqlState::SYNTAX_ERROR, message, t.start));
                    }
                    None => {}
                }
                mk(PlStmtKind::Exit { is_continue, label, cond })
            }
            "return" => self.parse_return(),
            "raise" => self.parse_raise(),
            "assert" => {
                self.pos += 1;
                let (cond, term) = self.read_expr(&[",", ";"], ", or ;")?;
                let message = if term.is_op(",") { Some(self.read_expr(&[";"], ";")?.0) } else { None };
                mk(PlStmtKind::Assert { cond, message })
            }
            "perform" => {
                self.pos += 1;
                // PG reads the statement with PERFORM, which stands for SELECT: it may have nothing after it.
                let at = self.peek().map_or(self.eof_offset(), |t| t.start);
                let query = if self.at_op(";") {
                    self.pos += 1;
                    PlSql { text: String::new(), offset: at }
                } else {
                    self.read_construct(&[";"], ";", false)?.0
                };
                self.check_sql("SELECT ", &query)?;
                mk(PlStmtKind::Perform { query })
            }
            "execute" => {
                self.pos += 1;
                let (query, mut term) = self.read_expr(&["into", "using", ";"], "INTO or USING or ;")?;
                let mut into = None;
                let mut using = Vec::new();
                loop {
                    if term.is_word("into") {
                        if into.is_some() {
                            return Err(self.msg_at_tok("syntax error", &term));
                        }
                        let (strict, targets) = self.read_into_targets()?;
                        into = Some((strict, targets));
                        term = self.next().ok_or_else(|| self.syntax_here())?;
                        if !(term.is_word("using") || term.is_op(";")) {
                            return Err(self.syntax_at(term.start, Some(&term)));
                        }
                        continue;
                    }
                    if term.is_word("using") {
                        if !using.is_empty() {
                            return Err(self.msg_at_tok("syntax error", &term));
                        }
                        loop {
                            let (e, t2) = self.read_expr(&[",", ";", "into"], ", or ; or INTO")?;
                            using.push(e);
                            term = t2;
                            if term.is_op(",") {
                                continue;
                            }
                            break;
                        }
                        continue;
                    }
                    break;
                }
                mk(PlStmtKind::DynExecute { query, into, using })
            }
            "get" => self.parse_getdiag(),
            "open" => self.parse_open(),
            "fetch" | "move" => self.parse_fetch(t.text == "move"),
            "close" => {
                self.pos += 1;
                let (cursor, _) = self.read_cursor()?;
                self.expect_semi()?;
                mk(PlStmtKind::Close { cursor })
            }
            "null" => {
                self.pos += 1;
                self.expect_semi()?;
                mk(PlStmtKind::Null)
            }
            "commit" | "rollback" => {
                // PL/pgSQL's own statements: `ROLLBACK TO ...`, `COMMIT PREPARED ...` and `COMMIT WORK` are not.
                self.pos += 1;
                let mut chain = false;
                if self.at_word("and") {
                    self.pos += 1;
                    if self.at_word("no") {
                        self.pos += 1;
                    } else {
                        chain = true;
                    }
                    self.expect_word("chain")?;
                }
                self.expect_semi()?;
                if t.text == "commit" { mk(PlStmtKind::Commit { chain }) } else { mk(PlStmtKind::Rollback { chain }) }
            }
            "call" | "do" => {
                let sql = self.read_statement()?;
                mk(PlStmtKind::ExecSql { sql, into: None, first_word: t.text.clone() })
            }
            _ => self.parse_sql_stmt(),
        }
    }

    /// The statement at the current token is neither an assignment nor one of PL/pgSQL's own: whether it
    /// starts like a SQL statement (PG `stmt_execsql`).
    fn check_statement_word(&self) -> PResult<()> {
        const STATEMENTS: &[&str] = &[
            "assert", "call", "close", "commit", "continue", "do", "exit", "fetch", "get", "import", "insert", "merge",
            "move", "open", "perform", "raise", "return", "rollback",
        ];
        const RESERVED_STATEMENTS: &[&str] = &["begin", "case", "declare", "execute", "for", "foreach", "if", "loop", "null", "while"];
        let Some(t) = self.peek() else { return Err(self.syntax_here()) };
        let word = t.text.as_str();
        if t.kind == TokKind::Word && RESERVED.contains(&word) {
            return if RESERVED_STATEMENTS.contains(&word) { Ok(()) } else { Err(self.syntax_here()) };
        }
        let names = self.name_at(self.pos).unwrap_or_default();
        if names.len() == 1 && t.kind == TokKind::Word && UNRESERVED.contains(&word) {
            return if STATEMENTS.contains(&word) { Ok(()) } else { Err(self.syntax_here()) };
        }
        let after = self.peek_at((2 * names.len()).saturating_sub(1));
        let assigned = after.is_some_and(|a| {
            a.is_op("=") || a.is_op(":=") || a.is_op("[") || (names.len() == 1 && a.is_op("."))
        });
        if assigned && self.datum(&names).is_none() {
            return Err(self.not_a_variable());
        }
        Ok(())
    }

    /// A SQL statement up to `;`, with a PL/pgSQL INTO clause cut out (replaced by spaces).
    fn parse_sql_stmt(&mut self) -> PResult<PlStmt> {
        let first = self.peek().cloned().ok_or_else(|| self.syntax_here())?;
        let line = first.line;
        let start = first.start;
        let first_word = first.text.clone();
        let mut depth = 0i32;
        let mut prev: Option<Tok> = None;
        let mut into: Option<(bool, Vec<PlTarget>)> = None;
        let mut into_range: Option<(usize, usize)> = None;
        let mut in_routine = false;
        let mut begin_depth = 0i32;
        let mut idx = 0usize;
        loop {
            let Some(t) = self.peek().cloned() else {
                return Err(perr(
                    PgError::new(SqlState::SYNTAX_ERROR, "unexpected end of function definition at end of input"),
                    Some(self.eof_offset()),
                ));
            };
            if idx == 1 && first_word == "create" && (t.is_word("function") || t.is_word("procedure")) {
                in_routine = true;
            }
            if idx == 3 && first_word == "create" && (t.is_word("function") || t.is_word("procedure")) {
                in_routine = true;
            }
            idx += 1;
            if t.is_op("(") {
                depth += 1;
            } else if t.is_op(")") && depth > 0 {
                depth -= 1;
            }
            if in_routine && depth == 0 {
                if t.is_word("begin") || t.is_word("case") {
                    begin_depth += 1;
                } else if t.is_word("end") && begin_depth > 0 {
                    begin_depth -= 1;
                }
            }
            if t.is_op(";") && depth == 0 && begin_depth == 0 {
                break;
            }
            if t.is_word("into") {
                let skip = prev.as_ref().is_some_and(|p| p.is_word("insert") || p.is_word("merge")) || first_word == "import";
                if !skip {
                    if into.is_some() {
                        return Err(self.msg_at_tok("INTO specified more than once", &t));
                    }
                    self.pos += 1;
                    let targets = self.read_into_targets()?;
                    let end = self.peek().map(|n| n.start).unwrap_or(self.eof_offset());
                    into_range = Some((t.start, end));
                    into = Some(targets);
                    prev = Some(t);
                    continue;
                }
            }
            prev = Some(t);
            self.pos += 1;
        }
        let semi = self.next().ok_or_else(|| self.syntax_here())?;
        let mut text = String::new();
        match into_range {
            Some((a, b)) => {
                text.push_str(&self.src[start..a]);
                text.push_str(&" ".repeat(self.src[a..b].chars().count()));
                text.push_str(&self.src[b..semi.start]);
            }
            None => text.push_str(&self.src[start..semi.start]),
        }
        let sql = PlSql { text: text.trim_end().to_string(), offset: start };
        self.check_sql("", &sql)?;
        Ok(PlStmt { kind: PlStmtKind::ExecSql { sql, into, first_word }, line, offset: 0 })
    }

    fn parse_if(&mut self) -> PResult<PlStmt> {
        let line = self.line();
        self.pos += 1;
        let mut arms = Vec::new();
        let cond = self.read_expr(&["then"], "THEN")?.0;
        let body = self.parse_stmts()?;
        arms.push((cond, body));
        let mut else_body = None;
        loop {
            if self.at_word("elsif") || self.at_word("elseif") {
                self.pos += 1;
                let c = self.read_expr(&["then"], "THEN")?.0;
                let b = self.parse_stmts()?;
                arms.push((c, b));
                continue;
            }
            if self.at_word("else") {
                self.pos += 1;
                else_body = Some(self.parse_stmts()?);
            }
            break;
        }
        self.expect_word("end")?;
        self.expect_word("if")?;
        self.expect_semi()?;
        Ok(PlStmt { kind: PlStmtKind::If { arms, else_body }, line, offset: 0 })
    }

    fn parse_case(&mut self) -> PResult<PlStmt> {
        let line = self.line();
        self.pos += 1;
        let expr = if self.at_word("when") { None } else { Some(self.read_expr(&["when"], "WHEN")?.0) };
        if expr.is_some() {
            // read_expr consumed WHEN; step back so the arm loop sees it.
            self.pos -= 1;
        }
        let mut arms = Vec::new();
        while self.at_word("when") {
            self.pos += 1;
            let c = self.read_expr(&["then"], "THEN")?.0;
            let b = self.parse_stmts()?;
            arms.push((c, b));
        }
        let mut else_body = None;
        if self.at_word("else") {
            self.pos += 1;
            else_body = Some(self.parse_stmts()?);
        }
        self.expect_word("end")?;
        self.expect_word("case")?;
        self.expect_semi()?;
        Ok(PlStmt { kind: PlStmtKind::Case { expr, arms, else_body }, line, offset: 0 })
    }

    /// `END LOOP [label];`
    fn end_loop(&mut self, label: &Option<String>) -> PResult<()> {
        self.expect_word("end")?;
        self.expect_word("loop")?;
        let end = self.read_end_label();
        self.expect_semi()?;
        Self::match_end_label(label, end)
    }

    fn parse_stmt_with_label(&mut self, label: Option<String>) -> PResult<PlStmt> {
        self.ns.push(label.clone(), LabelKind::Loop);
        let r = self.parse_stmt_with_label_inner(label);
        self.ns.pop();
        r
    }

    fn parse_stmt_with_label_inner(&mut self, label: Option<String>) -> PResult<PlStmt> {
        let t = self.peek().cloned().ok_or_else(|| self.syntax_here())?;
        let line = t.line;
        self.pos += 1;
        match t.text.as_str() {
            "loop" => {
                let body = self.parse_stmts()?;
                self.end_loop(&label)?;
                Ok(PlStmt { kind: PlStmtKind::Loop { label, body }, line, offset: 0 })
            }
            "while" => {
                let cond = self.read_expr(&["loop"], "LOOP")?.0;
                let body = self.parse_stmts()?;
                self.end_loop(&label)?;
                Ok(PlStmt { kind: PlStmtKind::While { label, cond, body }, line, offset: 0 })
            }
            "for" => self.parse_for(label, line),
            "foreach" => {
                let loop_var = self.read_loop_variable()?;
                let mut slice = 0u32;
                if self.at_word("slice") {
                    self.pos += 1;
                    let n = self.next().ok_or_else(|| self.syntax_here())?;
                    if n.kind != TokKind::Number {
                        return Err(self.syntax_at(n.start, Some(&n)));
                    }
                    slice = n.text.parse().map_err(|_| self.syntax_at(n.start, Some(&n)))?;
                }
                self.expect_word("in")?;
                self.expect_word("array")?;
                let array = self.read_expr(&["loop"], "LOOP")?.0;
                let body = self.parse_stmts()?;
                self.end_loop(&label)?;
                let Some(d) = loop_var.datum else {
                    let message = "loop variable of FOREACH must be a known variable or list of variables";
                    return Err(self.error_at(SqlState::SYNTAX_ERROR, message, loop_var.offset));
                };
                self.check_assignable(d, loop_var.offset)?;
                let targets = loop_var.targets;
                Ok(PlStmt { kind: PlStmtKind::Foreach { label, targets, slice, array, body }, line, offset: 0 })
            }
            _ => Err(self.syntax_at(t.start, Some(&t))),
        }
    }

    /// PG `for_variable`: a variable, a list of scalar ones, or a new name.
    fn read_loop_variable(&mut self) -> PResult<LoopVariable> {
        let at = self.peek().map_or(self.eof_offset(), |t| t.start);
        self.line_read = self.line();
        let names = self.name_at(self.pos);
        if let Some(d) = names.as_ref().and_then(|n| self.datum(n)) {
            let (first, _) = self.read_variable()?;
            let name = first.name.join(".");
            let targets = if self.at_op(",") && !self.is_row(d) { self.read_scalar_list(first, d)? } else { vec![first] };
            return Ok(LoopVariable { name, targets, datum: Some(d), offset: at });
        }
        let keyword = self.peek().is_some_and(|t| t.kind == TokKind::Word && UNRESERVED.contains(&t.text.as_str()));
        match names.as_deref() {
            Some([name]) if !keyword && !self.peek_at(1).is_some_and(|t| t.is_op(",")) => {
                self.pos += 1;
                Ok(LoopVariable { name: name.clone(), targets: Vec::new(), datum: None, offset: at })
            }
            _ => Err(self.not_a_variable()),
        }
    }

    /// The variables a loop over rows assigns to.
    fn row_loop_targets(&self, v: LoopVariable, unknown: SqlState) -> PResult<Vec<PlTarget>> {
        let Some(d) = v.datum else {
            let message = "loop variable of loop over rows must be a record variable or list of scalar variables";
            return Err(self.error_at(unknown, message, v.offset));
        };
        self.check_assignable(d, v.offset)?;
        Ok(v.targets)
    }

    fn parse_for(&mut self, label: Option<String>, line: u32) -> PResult<PlStmt> {
        let loop_var = self.read_loop_variable()?;
        self.expect_word("in")?;
        // FOR ... IN EXECUTE
        if self.at_word("execute") {
            self.pos += 1;
            let (query, term) = self.read_expr(&["loop", "using"], "LOOP or USING")?;
            let mut using = Vec::new();
            if term.is_word("using") {
                loop {
                    let (e, t2) = self.read_expr(&[",", "loop"], ", or LOOP")?;
                    using.push(e);
                    if t2.is_op(",") {
                        continue;
                    }
                    break;
                }
            }
            let targets = self.row_loop_targets(loop_var, SqlState::DATATYPE_MISMATCH)?;
            let body = self.parse_stmts()?;
            self.end_loop(&label)?;
            return Ok(PlStmt { kind: PlStmtKind::ForQuery { label, targets, query: PlQuery::Execute { query, using }, body }, line, offset: 0 });
        }
        // FOR r IN cursor_name [(args)] LOOP
        if let Some(d) = self.datum_at(self.pos).filter(|d| !d.field && self.variable(*d).ty.oid == oids::REFCURSOR) {
            let at = self.toks[self.pos].start;
            let (cursor, _) = self.read_variable()?;
            if loop_var.targets.len() > 1 {
                let message = "cursor FOR loop must have only one target variable";
                return Err(self.error_at(SqlState::SYNTAX_ERROR, message, loop_var.offset));
            }
            if self.variable(d).cursor.is_none() {
                let message = "cursor FOR loop must use a bound cursor variable";
                return Err(self.error_at(SqlState::SYNTAX_ERROR, message, at));
            }
            let args = self.read_cursor_args(d.var, "loop")?;
            let target = loop_var.name;
            self.ns.add(&target, VarType { oid: oids::RECORD, record: true });
            let body = self.parse_stmts()?;
            self.end_loop(&label)?;
            let cursor = cursor.name.join(".");
            return Ok(PlStmt { kind: PlStmtKind::ForCursor { label, target, cursor, args, body }, line, offset: 0 });
        }
        let first_at = self.peek().map_or(self.eof_offset(), |t| t.start);
        let mut reverse = false;
        if self.at_word("reverse") {
            self.pos += 1;
            reverse = true;
        }
        // Integer loop when `..` appears at depth 0 before LOOP.
        let mut k = self.pos;
        let mut depth = 0;
        let mut dotdot = None;
        while let Some(t) = self.toks.get(k) {
            if t.is_op("(") || t.is_op("[") {
                depth += 1;
            } else if t.is_op(")") || t.is_op("]") {
                depth -= 1;
            } else if depth == 0 && (t.is_word("loop") || t.is_op(";")) {
                break;
            } else if depth == 0 && t.is_op("..") {
                dotdot = Some(k);
                break;
            }
            k += 1;
        }
        if dotdot.is_some() {
            let (lower, _) = self.read_expr(&[".."], "..")?;
            let (upper, term) = self.read_expr(&["loop", "by"], "LOOP")?;
            let step = if term.is_word("by") { Some(self.read_expr(&["loop"], "LOOP")?.0) } else { None };
            if loop_var.targets.len() > 1 {
                let message = "integer FOR loop must have only one target variable";
                return Err(self.error_at(SqlState::SYNTAX_ERROR, message, loop_var.offset));
            }
            let var = loop_var.name;
            self.ns.add(&var, VarType { oid: oids::INT4, record: false });
            let body = self.parse_stmts()?;
            self.end_loop(&label)?;
            return Ok(PlStmt { kind: PlStmtKind::ForInt { label, var, reverse, lower, upper, step, body }, line, offset: 0 });
        }
        // PG reads the text before it knows that it is no expression.
        let start_pos = self.pos;
        let (query, _) = self.read_construct(&["loop"], "LOOP", false).map_err(|mut e| {
            if e.error.message.ends_with("at end of SQL statement") {
                e.error.message = "missing \"LOOP\" at end of SQL expression".to_string();
            } else if self.pos == start_pos + 1 && e.error.message.starts_with("missing SQL statement") {
                e.error.message = e.error.message.replacen("SQL statement", "expression", 1);
            }
            e
        })?;
        if reverse {
            let message = "cannot specify REVERSE in query FOR loop";
            return Err(self.error_at(SqlState::SYNTAX_ERROR, message, first_at));
        }
        self.check_sql("", &query)?;
        let targets = self.row_loop_targets(loop_var, SqlState::SYNTAX_ERROR)?;
        let body = self.parse_stmts()?;
        self.end_loop(&label)?;
        Ok(PlStmt { kind: PlStmtKind::ForQuery { label, targets, query: PlQuery::Static(query), body }, line, offset: 0 })
    }
}
