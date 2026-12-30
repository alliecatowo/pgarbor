//! `RETURN`, `RAISE`, `GET DIAGNOSTICS`, `OPEN`, and `FETCH`/`MOVE` statement parsing.
use super::*;

impl<'a> Parser<'a> {
    pub(super) fn parse_return(&mut self) -> PResult<PlStmt> {
        let line = self.line();
        let at = self.peek().map_or(self.eof_offset(), |t| t.start);
        self.pos += 1;
        let mk = |kind| Ok(PlStmt { kind, line, offset: 0 });
        let shape = self.shape;
        let set_only = |p: &Self, what: &str| {
            let message = format!("cannot use {what} in a non-SETOF function");
            if shape.set { Ok(()) } else { Err(p.error_at(SqlState::DATATYPE_MISMATCH, message, at)) }
        };
        if self.at_word("next") {
            self.pos += 1;
            set_only(self, "RETURN NEXT")?;
            if shape.out {
                self.no_parameter(SqlState::DATATYPE_MISMATCH, "RETURN NEXT cannot have a parameter in function with OUT parameters")?;
                return mk(PlStmtKind::ReturnNext { expr: None });
            }
            let e = self.read_expr(&[";"], ";")?.0;
            return mk(PlStmtKind::ReturnNext { expr: Some(e) });
        }
        if self.at_word("query") {
            self.pos += 1;
            set_only(self, "RETURN QUERY")?;
            if self.at_word("execute") {
                self.pos += 1;
                let (query, term) = self.read_expr(&["using", ";"], "USING or ;")?;
                let mut using = Vec::new();
                if term.is_word("using") {
                    loop {
                        let (e, t2) = self.read_expr(&[",", ";"], ", or ;")?;
                        using.push(e);
                        if t2.is_op(",") {
                            continue;
                        }
                        break;
                    }
                }
                return mk(PlStmtKind::ReturnQuery { query: PlQuery::Execute { query, using } });
            }
            let q = self.read_statement()?;
            return mk(PlStmtKind::ReturnQuery { query: PlQuery::Static(q) });
        }
        let refused = if shape.set {
            Some((SqlState::DATATYPE_MISMATCH, "RETURN cannot have a parameter in function returning set"))
        } else if shape.void && shape.procedure {
            Some((SqlState::SYNTAX_ERROR, "RETURN cannot have a parameter in a procedure"))
        } else if shape.void {
            Some((SqlState::DATATYPE_MISMATCH, "RETURN cannot have a parameter in function returning void"))
        } else if shape.out {
            Some((SqlState::DATATYPE_MISMATCH, "RETURN cannot have a parameter in function with OUT parameters"))
        } else {
            None
        };
        if let Some((state, message)) = refused {
            self.no_parameter(state, message).map_err(|mut e| {
                if shape.set {
                    e.error.hint = Some("Use RETURN NEXT or RETURN QUERY.".to_string());
                }
                e
            })?;
            return mk(PlStmtKind::Return { expr: None });
        }
        let e = self.read_expr(&[";"], ";")?.0;
        mk(PlStmtKind::Return { expr: Some(e) })
    }

    /// The `;` that must follow a RETURN without a value.
    fn no_parameter(&mut self, state: SqlState, message: &str) -> PResult<()> {
        if !self.at_op(";") {
            let at = self.peek().map_or(self.eof_offset(), |t| t.start);
            return Err(self.error_at(state, message, at));
        }
        self.pos += 1;
        Ok(())
    }

    pub(super) fn parse_raise(&mut self) -> PResult<PlStmt> {
        let line = self.line();
        self.pos += 1;
        let mut level = RaiseLevel::Exception;
        let mut what = RaiseWhat::Nothing;
        let mut options = Vec::new();
        if self.at_op(";") {
            self.pos += 1;
            return Ok(PlStmt { kind: PlStmtKind::Raise { level, what, options }, line, offset: 0 });
        }
        if let Some(t) = self.peek() {
            let lv = match t.text.as_str() {
                "exception" if t.kind == TokKind::Word => Some(RaiseLevel::Exception),
                "warning" if t.kind == TokKind::Word => Some(RaiseLevel::Warning),
                "notice" if t.kind == TokKind::Word => Some(RaiseLevel::Notice),
                "info" if t.kind == TokKind::Word => Some(RaiseLevel::Info),
                "log" if t.kind == TokKind::Word => Some(RaiseLevel::Log),
                "debug" if t.kind == TokKind::Word => Some(RaiseLevel::Debug),
                _ => None,
            };
            if let Some(l) = lv {
                level = l;
                self.pos += 1;
            }
        }
        let t = self.peek().cloned().ok_or_else(|| self.msg_here("unexpected end of function definition"))?;
        let mut term_is_using = false;
        if t.kind == TokKind::Str {
            self.pos += 1;
            let format = t.text.clone();
            let mut args = Vec::new();
            let mut tok = self.next().ok_or_else(|| self.syntax_here())?;
            if !(tok.is_op(",") || tok.is_op(";") || tok.is_word("using")) {
                return Err(self.syntax_at(tok.start, Some(&tok)));
            }
            while tok.is_op(",") {
                let (e, t2) = self.read_expr(&[",", ";", "using"], ", or ; or USING")?;
                args.push(e);
                tok = t2;
            }
            term_is_using = tok.is_word("using");
            // check_raise_parameters
            let mut expected = 0usize;
            let b = format.as_bytes();
            let mut i = 0;
            while i < b.len() {
                if b[i] == b'%' {
                    if b.get(i + 1) == Some(&b'%') {
                        i += 1;
                    } else {
                        expected += 1;
                    }
                }
                i += 1;
            }
            if expected < args.len() {
                return Err(self.nopos(PgError::new(SqlState::SYNTAX_ERROR, "too many parameters specified for RAISE")));
            }
            if expected > args.len() {
                return Err(self.nopos(PgError::new(SqlState::SYNTAX_ERROR, "too few parameters specified for RAISE")));
            }
            what = RaiseWhat::Format { format, args };
        } else if t.is_word("using") {
            self.pos += 1;
            term_is_using = true;
        } else {
            self.pos += 1;
            if t.is_word("sqlstate") {
                let s = self.next().ok_or_else(|| self.syntax_here())?;
                if s.kind != TokKind::Str {
                    return Err(self.syntax_at(s.start, Some(&s)));
                }
                if s.text.len() != 5 || !s.text.bytes().all(|b| b.is_ascii_digit() || b.is_ascii_uppercase()) {
                    return Err(self.msg_at_tok("invalid SQLSTATE code", &s));
                }
                what = RaiseWhat::SqlState(s.text);
            } else if t.kind == TokKind::Word && !RESERVED.contains(&t.text.as_str()) {
                match errcodes::sqlstate_of(&t.text) {
                    Some(code) => what = RaiseWhat::Condition { name: t.text.clone(), sqlstate: code.to_string() },
                    None => {
                        return Err(self.nopos(PgError::new(
                            SqlState::UNDEFINED_OBJECT,
                            format!("unrecognized exception condition \"{}\"", t.text),
                        )))
                    }
                }
            } else {
                return Err(self.syntax_at(t.start, Some(&t)));
            }
            let tok = self.next().ok_or_else(|| self.syntax_here())?;
            if tok.is_word("using") {
                term_is_using = true;
            } else if !tok.is_op(";") {
                return Err(self.syntax_at(tok.start, Some(&tok)));
            }
        }
        if term_is_using {
            loop {
                let o = self.next().ok_or_else(|| self.msg_here("unexpected end of function definition"))?;
                let opt = match o.text.as_str() {
                    "errcode" => RaiseOption::Errcode,
                    "message" => RaiseOption::Message,
                    "detail" => RaiseOption::Detail,
                    "hint" => RaiseOption::Hint,
                    "column" => RaiseOption::Column,
                    "constraint" => RaiseOption::Constraint,
                    "datatype" => RaiseOption::Datatype,
                    "table" => RaiseOption::Table,
                    "schema" => RaiseOption::Schema,
                    _ => return Err(self.msg_at_tok("unrecognized RAISE statement option", &o)),
                };
                let eq = self.next().ok_or_else(|| self.syntax_here())?;
                if !(eq.is_op("=") || eq.is_op(":=")) {
                    return Err(self.msg_at_tok("syntax error, expected \"=\"", &eq));
                }
                let (e, term) = self.read_expr(&[",", ";"], ", or ;")?;
                options.push((opt, e));
                if term.is_op(";") {
                    break;
                }
            }
        }
        Ok(PlStmt { kind: PlStmtKind::Raise { level, what, options }, line, offset: 0 })
    }

    pub(super) fn parse_getdiag(&mut self) -> PResult<PlStmt> {
        let line = self.line();
        let at = self.peek().map_or(self.eof_offset(), |t| t.start);
        self.pos += 1;
        let mut stacked = false;
        if self.at_word("current") {
            self.pos += 1;
        } else if self.at_word("stacked") {
            self.pos += 1;
            stacked = true;
        }
        self.expect_word("diagnostics")?;
        let mut items = Vec::new();
        let mut misplaced = None;
        loop {
            let (target, d) = self.read_variable()?;
            if self.is_row(d) || self.at_op("[") {
                let message = format!("\"{}\" is not a scalar variable", target.name.join("."));
                return Err(self.error_at(SqlState::SYNTAX_ERROR, message, target.offset));
            }
            self.check_assignable(d, target.offset)?;
            if !(self.at_op("=") || self.at_op(":=")) {
                return Err(self.syntax_here());
            }
            self.pos += 1;
            let it = self.next().ok_or_else(|| self.syntax_here())?;
            let item = match it.text.as_str() {
                "row_count" => DiagItem::RowCount,
                "pg_context" => DiagItem::PgContext,
                "pg_routine_oid" => DiagItem::PgRoutineOid,
                "returned_sqlstate" => DiagItem::ReturnedSqlstate,
                "message_text" => DiagItem::MessageText,
                "pg_exception_detail" => DiagItem::PgExceptionDetail,
                "pg_exception_hint" => DiagItem::PgExceptionHint,
                "pg_exception_context" => DiagItem::PgExceptionContext,
                "column_name" => DiagItem::ColumnName,
                "constraint_name" => DiagItem::ConstraintName,
                "pg_datatype_name" => DiagItem::PgDatatypeName,
                "table_name" => DiagItem::TableName,
                "schema_name" => DiagItem::SchemaName,
                _ => return Err(self.msg_at_tok("unrecognized GET DIAGNOSTICS item", &it)),
            };
            let stacked_only = !matches!(item, DiagItem::RowCount | DiagItem::PgContext | DiagItem::PgRoutineOid);
            if stacked != stacked_only && misplaced.is_none() {
                misplaced = Some(it.text.to_uppercase());
            }
            items.push((target, item));
            if self.at_op(",") {
                self.pos += 1;
                continue;
            }
            self.expect_semi()?;
            break;
        }
        if let Some(item) = misplaced {
            let area = if stacked { "STACKED" } else { "CURRENT" };
            let message = format!("diagnostics item {item} is not allowed in GET {area} DIAGNOSTICS");
            return Err(self.error_at(SqlState::SYNTAX_ERROR, message, at));
        }
        Ok(PlStmt { kind: PlStmtKind::GetDiag { stacked, items }, line, offset: 0 })
    }

    pub(super) fn parse_open(&mut self) -> PResult<PlStmt> {
        let line = self.line();
        self.pos += 1;
        let (cursor, var) = self.read_cursor()?;
        if self.ns.var(var).cursor.is_some() {
            let args = self.read_cursor_args(var, ";")?;
            return Ok(PlStmt { kind: PlStmtKind::Open { cursor, scroll: None, query: None, args }, line, offset: 0 });
        }
        let mut scroll = None;
        if self.at_word("no") {
            self.pos += 1;
            // PG also takes NO alone, which then means nothing.
            if self.at_word("scroll") {
                self.pos += 1;
                scroll = Some(false);
            }
        } else if self.at_word("scroll") {
            self.pos += 1;
            scroll = Some(true);
        }
        if self.at_word("for") {
            self.pos += 1;
            if self.at_word("execute") {
                self.pos += 1;
                let (query, term) = self.read_expr(&["using", ";"], "USING or ;")?;
                let mut using = Vec::new();
                if term.is_word("using") {
                    loop {
                        let (e, t2) = self.read_expr(&[",", ";"], ", or ;")?;
                        using.push(e);
                        if t2.is_op(",") {
                            continue;
                        }
                        break;
                    }
                }
                return Ok(PlStmt {
                    kind: PlStmtKind::Open { cursor, scroll, query: Some(PlQuery::Execute { query, using }), args: None },
                    line,
                    offset: 0,
                });
            }
            let q = self.read_statement()?;
            return Ok(PlStmt { kind: PlStmtKind::Open { cursor, scroll, query: Some(PlQuery::Static(q)), args: None }, line, offset: 0 });
        }
        Err(self.msg_here("syntax error, expected \"FOR\""))
    }

    pub(super) fn parse_fetch(&mut self, is_move: bool) -> PResult<PlStmt> {
        let line = self.line();
        let at = self.peek().map_or(self.eof_offset(), |t| t.start);
        self.pos += 1;
        // Direction (everything through FROM/IN), PG read_fetch_direction.
        let mut direction = FetchDirection::Next;
        let t = self.peek().cloned().ok_or_else(|| self.msg_here("unexpected end of function definition"))?;
        let mut check_from = true;
        let mut many = false;
        let word = if t.kind == TokKind::Word { t.text.as_str() } else { "" };
        let read_count = |p: &mut Parser| -> PResult<PlSql> { Ok(p.read_expr(&["from", "in"], "FROM or IN")?.0) };
        match word {
            "next" => {
                self.pos += 1;
            }
            "prior" => {
                self.pos += 1;
                direction = FetchDirection::Prior;
            }
            "first" => {
                self.pos += 1;
                direction = FetchDirection::First;
            }
            "last" => {
                self.pos += 1;
                direction = FetchDirection::Last;
            }
            "absolute" => {
                self.pos += 1;
                direction = FetchDirection::Absolute(read_count(self)?);
                check_from = false;
            }
            "relative" => {
                self.pos += 1;
                direction = FetchDirection::Relative(read_count(self)?);
                check_from = false;
            }
            "all" => {
                self.pos += 1;
                direction = FetchDirection::ForwardAll;
                many = true;
            }
            "forward" | "backward" => {
                self.pos += 1;
                let fwd = word == "forward";
                if self.at_word("all") {
                    self.pos += 1;
                    direction = if fwd { FetchDirection::ForwardAll } else { FetchDirection::BackwardAll };
                    many = true;
                } else if self.at_word("from") || self.at_word("in") {
                    self.pos += 1;
                    direction = if fwd { FetchDirection::Forward(None) } else { FetchDirection::Backward(None) };
                    check_from = false;
                } else {
                    let n = read_count(self)?;
                    direction = if fwd { FetchDirection::Forward(Some(n)) } else { FetchDirection::Backward(Some(n)) };
                    many = true;
                    check_from = false;
                }
            }
            "from" | "in" => {
                self.pos += 1;
                check_from = false;
            }
            // A variable is the cursor; anything else counts rows.
            _ if self.datum_at(self.pos).is_some() => check_from = false,
            _ => {
                direction = FetchDirection::Forward(Some(read_count(self)?));
                many = true;
                check_from = false;
            }
        }
        if check_from {
            if !(self.at_word("from") || self.at_word("in")) {
                return Err(self.msg_here("expected FROM or IN"));
            }
            self.pos += 1;
        }
        let (cursor, _) = self.read_cursor()?;
        let mut targets = Vec::new();
        if !is_move {
            self.expect_word("into")?;
            if self.at_word("strict") {
                return Err(self.syntax_here());
            }
            targets = self.read_into_targets()?.1;
        }
        self.expect_semi()?;
        if many && !is_move {
            return Err(self.error_at(SqlState::FEATURE_NOT_SUPPORTED, "FETCH statement cannot return multiple rows", at));
        }
        Ok(PlStmt { kind: PlStmtKind::Fetch { cursor, direction, targets, is_move }, line, offset: 0 })
    }
}
