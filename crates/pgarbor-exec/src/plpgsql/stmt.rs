//! Statement execution (PG `exec_stmt_*`).
use std::cell::Cell;
use std::rc::Rc;

use pgarbor_catalog::model::Function;
use pgarbor_common::{PgError, Result, Severity, SqlState};
use pgarbor_sql::ir::BoundStatement;
use pgarbor_sql::plpgsql::{
    DiagItem, PlBlock, PlCondition, PlDecl, PlQuery, PlSql, PlStmt, PlStmtKind, PlTarget, PlType, RaiseLevel,
    RaiseOption, RaiseWhat,
};
use pgarbor_sql::plpgsql::lex::tokenize;
use pgarbor_types::datum::Record;
use pgarbor_types::registry::base_type;
use pgarbor_types::context::TypeEnv;
use pgarbor_types::{anon_record, oids, Datum, TypeId};

use super::state::{CursorDecl, ErrSite, Flow, Interp, VarRef};
use crate::context::ExecContext;
use crate::error::is_catalog_retry;
use crate::plfunc::{self, CallOutput};
use crate::spi::SpiResult;

fn sqlstate(code: &str) -> SqlState {
    SqlState::from_code(code).unwrap_or(SqlState::RAISE_EXCEPTION)
}

/// Does handler condition `c` catch `e`? (PG `exception_matches_conditions`: OTHERS catches everything
/// but QUERY_CANCELED and ASSERT_FAILURE; a category code (`XX000`) matches its class.)
fn condition_matches(c: &PlCondition, e: &PgError) -> bool {
    // The server's own signal to run the statement again is not an error of the block.
    if crate::error::is_catalog_retry(e) {
        return false;
    }
    let code = e.sqlstate.code();
    match c {
        PlCondition::Others => code != "57014" && code != "P0004",
        PlCondition::SqlState(s) => {
            if s == code {
                return true;
            }
            s.ends_with("000") && s[..2] == code[..2]
        }
    }
}

/// Whether `stmt` is anything but a query without data-changing `WITH` parts.
pub(super) fn modifies(stmt: &BoundStatement) -> bool {
    match stmt {
        BoundStatement::Query(q) => q.ctes.iter().any(|c| matches!(c.body, pgarbor_sql::ir::CteBody::Modify(_))),
        _ => true,
    }
}

impl Interp {
    /// Run the outermost block of a call; errors leaving the frame get this frame's CONTEXT line.
    pub fn run_block_top(&mut self, cx: &mut ExecContext, block: &PlBlock) -> Result<()> {
        self.notice_mark = cx.se.notices.borrow().len();
        let r = self.exec_block(cx, block);
        self.flush_notices(cx);
        match r {
            // EXIT with the label of the routine leaves it without a RETURN.
            Ok(Flow::Exit(_) | Flow::Continue(_)) => {
                let what = if self.ret_type.oid == oids::TRIGGER { "trigger procedure" } else { "function" };
                self.set_site(ErrSite::None);
                Err(PgError::new(sqlstate("2F005"), format!("control reached end of {what} without RETURN"))
                    .with_context_line(self.site_line()))
            }
            Ok(_) => Ok(()),
            // A re-thrown error keeps the context it was caught with.
            Err(e) if e.context.is_some() && e.context == self.rethrown_context => Err(e),
            Err(e) => Err(e.with_context_line(self.site_line())),
        }
    }

    pub fn exec_block(&mut self, cx: &mut ExecContext, block: &PlBlock) -> Result<Flow> {
        self.push_scope(block.label.clone());
        let r = self.exec_block_inner(cx, block);
        self.pop_scope();
        match r {
            Ok(Flow::Exit(Some(l))) if block.label.as_deref() == Some(l.as_str()) => Ok(Flow::Normal),
            other => other,
        }
    }

    fn exec_block_inner(&mut self, cx: &mut ExecContext, block: &PlBlock) -> Result<Flow> {
        // Declarations (defaults evaluated at every block entry).
        let saved_site = self.err_site.clone();
        self.set_site(ErrSite::Stmt { line: block.line, what: "statement block" });
        self.flush_notices(cx);
        for d in &block.decls {
            self.declare(cx, d, block.line)?;
        }
        self.flush_notices(cx);
        let Some(handlers) = &block.handlers else {
            let r = self.exec_stmts(cx, &block.body);
            if r.is_ok() {
                self.set_site(saved_site);
            }
            return r;
        };
        // EXCEPTION clause: run the body in a subtransaction.
        let token = cx.txn.subxact_begin()?;
        let saved_env = cx.se.env.clone();
        // Settings, the role among them, roll back with the subtransaction.
        cx.se.guc.push_nest()?;
        let level = cx.stmt.deferred.begin_level();
        let pid = cx.se.services.backend_pid();
        crate::large_object::begin_block(pid);
        cx.se.services.subtransaction_started();
        crate::cursors::begin_level(cx.se.services.session_key(), None);
        cx.stmt.subxact_depth += 1;
        let body = self.exec_stmts(cx, &block.body);
        cx.stmt.subxact_depth -= 1;
        crate::large_object::end_block(pid, body.is_err());
        cx.se.services.subtransaction_ended(body.is_err());
        crate::cursors::end_block(cx.se.services.session_key(), body.is_err());
        match body {
            Ok(flow) => {
                cx.txn.subxact_release(token)?;
                cx.se.guc.release_nest()?;
                cx.stmt.deferred.release_level(level);
                self.set_site(saved_site);
                Ok(flow)
            }
            Err(err) => {
                self.flush_notices(cx);
                cx.txn.subxact_rollback(token)?;
                cx.se.guc.pop_nest()?;
                cx.se.env = saved_env;
                cx.stmt.tables.borrow_mut().clear();
                cx.stmt.deferred.rollback_level(level);
                // Not an error of the block: the calling statement starts again with the catalog as it is now.
                if is_catalog_retry(&err) && cx.txn.isolation().uses_statement_snapshot() && !cx.stmt.ended_transaction {
                    return Err(err);
                }
                let Some(h) = handlers.iter().find(|h| h.conditions.iter().any(|c| condition_matches(c, &err))) else {
                    return Err(err);
                };
                // The error is handled: its context belongs to this frame's error report.
                let mut handled = err;
                if handled.context.is_none() || !handled.context.as_deref().unwrap_or("").contains(&self.sig) {
                    let line = self.site_line();
                    handled = handled.with_context_line(line);
                }
                self.set_site(saved_site);
                self.push_scope(None);
                let sqlstate_v = self.declare_var(cx, "sqlstate", TypeId::TEXT, Datum::Text(handled.sqlstate.code().to_string()))?;
                let sqlerrm_v = self.declare_var(cx, "sqlerrm", TypeId::TEXT, Datum::Text(handled.message.clone()))?;
                let _ = (sqlstate_v, sqlerrm_v);
                self.handling.push(handled);
                let r = self.exec_stmts(cx, &h.body);
                self.handling.pop();
                self.pop_scope();
                r
            }
        }
    }

    /// The error of a failed variable initialization, with its CONTEXT line (PG `exec_stmt_block`).
    fn init_failed(&mut self, block_line: u32, e: PgError) -> PgError {
        self.set_site(ErrSite::Stmt { line: block_line, what: "statement block" });
        self.set_site(ErrSite::Text(format!("line {block_line} during statement block local variable initialization")));
        e
    }

    /// One declaration (PG `exec_stmt_block` variable initialization).
    fn declare(&mut self, cx: &mut ExecContext, d: &PlDecl, block_line: u32) -> Result<()> {
        match d {
            PlDecl::Var { name, constant, ty, collate, not_null, default, .. } => {
                let tid = self.resolve_type(cx, ty)?;
                // PG evaluates the default before the variable's name is in scope, so `x int := x + 1`
                // does not see the variable itself.
                let init = match default {
                    Some(def) => Some(self.eval_expr(cx, def, None).map_err(|e| self.init_failed(block_line, e))?),
                    None => None,
                };
                let idx = self.declare_var(cx, name, tid, Datum::Null)?;
                {
                    let mut vars = self.vars.borrow_mut();
                    vars[idx].not_null = *not_null;
                    if let Some((schema, collation)) = collate {
                        vars[idx].collation = cx.se.env.collation_oid(schema.as_deref(), collation)?;
                    }
                }
                if let Some((v, t)) = init {
                    // A NOT NULL default that evaluates to NULL.
                    self.assign_var(cx, idx, v, t).map_err(|e| self.init_failed(block_line, e))?;
                } else if tid.oid != oids::RECORD {
                    // Row variables start as a row of NULLs.
                    let fields = self.vars.borrow()[idx].rec_fields.clone();
                    if fields.is_some() {
                        self.vars.borrow_mut()[idx].value = Datum::Null;
                    } else {
                        // PG assigns NULL to every variable without a default, so a domain can reject it
                        // (`does not allow null values`, a NOT NULL domain). The value is UNKNOWN, so no
                        // coercion runs first.
                        let r = plfunc::coerce_value(cx, Datum::Null, TypeId::of(oids::UNKNOWN), tid).map(|_| ());
                        if let Err(e) = r {
                            self.set_site(ErrSite::Stmt { line: block_line, what: "statement block" });
                            self.set_site(ErrSite::Text(format!("line {block_line} during statement block local variable initialization")));
                            return Err(e);
                        }
                    }
                }
                self.vars.borrow_mut()[idx].constant = *constant;
                Ok(())
            }
            PlDecl::Alias { name, target, .. } => {
                let r = if target.len() == 1 && target[0].starts_with('$') && target[0] != "$0" {
                    let n: usize = target[0][1..].parse().unwrap_or(0);
                    self.param_slots.get(n.wrapping_sub(1)).map(|i| VarRef::Var(*i))
                } else {
                    self.resolve(target)
                };
                match r {
                    Some(VarRef::Var(i)) => {
                        self.add_alias(name, i);
                        Ok(())
                    }
                    _ => Err(PgError::new(SqlState::UNDEFINED_OBJECT, format!("variable \"{}\" does not exist", target.join(".")))),
                }
            }
            PlDecl::Cursor { name, scroll, args, query, .. } => {
                let mut cargs = Vec::new();
                for (an, at) in args {
                    cargs.push((an.clone(), self.resolve_type(cx, at)?));
                }
                let idx = self.declare_var(cx, name, TypeId::of(oids::REFCURSOR), Datum::Null)?;
                self.vars.borrow_mut()[idx].cursor = Some(Rc::new(CursorDecl { scroll: *scroll, args: cargs, query: query.clone(), visible_vars: idx }));
                Ok(())
            }
        }
    }

    /// Resolve a declared type (`%TYPE`, `%ROWTYPE`, names).
    pub fn resolve_type(&mut self, cx: &mut ExecContext, ty: &PlType) -> Result<TypeId> {
        match ty {
            PlType::Named(sql) => resolve_type_name(cx, &sql.text),
            PlType::VarType { name, array, .. } => {
                let base = if let Some(VarRef::Var(i)) = self.resolve(name) {
                    self.vars.borrow()[i].ty
                } else if let Some(VarRef::Field(i, f)) = self.resolve(name) {
                    self.field_value(i, &f)?.1
                } else if name.len() >= 2 {
                    // table.column%TYPE
                    let (col, rel) = name.split_last().ok_or_else(|| PgError::internal("empty %TYPE name"))?;
                    let rel_text = rel.join(".");
                    let rel_oid = resolve_relation(cx, &rel_text)?;
                    let fields = plfunc::composite_fields(cx, rel_oid).unwrap_or_default();
                    match fields.iter().find(|(n, _)| n == col) {
                        Some((_, t)) => *t,
                        None => {
                            return Err(PgError::new(
                                SqlState::UNDEFINED_COLUMN,
                                format!("column \"{}\" of relation \"{}\" does not exist", col, rel_text),
                            ))
                        }
                    }
                } else {
                    return Err(PgError::new(SqlState::SYNTAX_ERROR, format!("variable \"{}\" does not exist", name.join("."))));
                };
                if *array {
                    let arr = pgarbor_types::registry::array_type_of(&cx.se.env, base.oid).unwrap_or(0);
                    return Ok(TypeId::of(arr));
                }
                Ok(base)
            }
            PlType::RowType { name, .. } => {
                let text = name.join(".");
                let oid = resolve_relation(cx, &text)?;
                Ok(TypeId::of(oid))
            }
        }
    }

    pub fn exec_stmts(&mut self, cx: &mut ExecContext, stmts: &[PlStmt]) -> Result<Flow> {
        pgarbor_common::stack::check()?;
        // A loop over no statements runs none that would look (exec_stmts, pl_exec.c).
        if stmts.is_empty() {
            cx.check_interrupts()?;
        }
        for s in stmts {
            let f = self.exec_stmt(cx, s)?;
            if f != Flow::Normal {
                return Ok(f);
            }
        }
        Ok(Flow::Normal)
    }

    fn exec_stmt(&mut self, cx: &mut ExecContext, s: &PlStmt) -> Result<Flow> {
        cx.check_interrupts()?;
        let saved = self.err_site.clone();
        self.flush_notices(cx);
        self.set_site(ErrSite::Stmt { line: s.line, what: s.type_name() });
        let r = self.exec_stmt_inner(cx, s);
        self.flush_notices(cx);
        let f = r?;
        self.set_site(saved);
        Ok(f)
    }

    fn exec_stmt_inner(&mut self, cx: &mut ExecContext, s: &PlStmt) -> Result<Flow> {
        match &s.kind {
            PlStmtKind::Block(b) => self.exec_block(cx, b),
            PlStmtKind::Assign { target, expr, full } => {
                self.check_constant(target)?;
                if self.copy_row_variable(cx, target, &expr.text)? {
                    return Ok(Flow::Normal);
                }
                let (v, mut t) = self.eval_expr(cx, expr, Some(full))?;
                // A lone string literal has no type yet: it is read as the type of the target.
                if t.oid == oids::TEXT && target.subscripts.is_empty() && is_string_literal(&expr.text) {
                    t = TypeId::of(oids::UNKNOWN);
                }
                self.assign_target(cx, target, v, t).map_err(|e| {
                    // An unassigned record has no field to type the assignment by: PG fails while it
                    // prepares the assignment, under that statement's context.
                    match e.sqlstate == SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE && target.name.len() > 1 {
                        true => e.with_context_line(format!("PL/pgSQL assignment \"{}\"", full.text)),
                        false => e,
                    }
                })?;
                Ok(Flow::Normal)
            }
            PlStmtKind::If { arms, else_body } => {
                for (cond, body) in arms {
                    if self.eval_cond(cx, cond)? {
                        self.flush_notices(cx);
                        return self.exec_stmts(cx, body);
                    }
                }
                self.flush_notices(cx);
                match else_body {
                    Some(b) => self.exec_stmts(cx, b),
                    None => Ok(Flow::Normal),
                }
            }
            PlStmtKind::Case { expr, arms, else_body } => self.exec_case(cx, expr.as_ref(), arms, else_body.as_deref()),
            PlStmtKind::Loop { label, body } => {
                loop {
                    match self.exec_stmts(cx, body)? {
                        Flow::Normal => {}
                        f => match self.loop_flow(f, label) {
                            LoopCtl::Break(out) => return Ok(out),
                            LoopCtl::Next => {}
                        },
                    }
                }
            }
            PlStmtKind::While { label, cond, body } => {
                loop {
                    if !self.eval_cond(cx, cond)? {
                        return Ok(Flow::Normal);
                    }
                    self.flush_notices(cx);
                    match self.exec_stmts(cx, body)? {
                        Flow::Normal => {}
                        f => match self.loop_flow(f, label) {
                            LoopCtl::Break(out) => return Ok(out),
                            LoopCtl::Next => {}
                        },
                    }
                }
            }
            PlStmtKind::ForInt { label, var, reverse, lower, upper, step, body } => {
                self.exec_fori(cx, label, var, *reverse, lower, upper, step.as_ref(), body)
            }
            PlStmtKind::ForQuery { label, targets, query, body } => {
                self.exec_for_query(cx, label, targets, query, body)
            }
            PlStmtKind::ForCursor { label, target, cursor, args, body } => {
                self.exec_for_cursor(cx, label, target, cursor, args.as_ref(), body)
            }
            PlStmtKind::Foreach { label, targets, slice, array, body } => self.exec_foreach(cx, label, targets, *slice, array, body),
            PlStmtKind::Exit { is_continue, label, cond } => {
                if let Some(c) = cond {
                    if !self.eval_cond(cx, c)? {
                        return Ok(Flow::Normal);
                    }
                }
                Ok(if *is_continue { Flow::Continue(label.clone()) } else { Flow::Exit(label.clone()) })
            }
            PlStmtKind::Return { expr } => self.exec_return(cx, expr.as_ref()),
            PlStmtKind::ReturnNext { expr } => self.exec_return_next(cx, expr.as_ref()),
            PlStmtKind::ReturnQuery { query } => {
                if !self.retset {
                    return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "cannot use RETURN QUERY in a non-SETOF function"));
                }
                let (rows, _) = self.open_query(cx, query, &|_| {})?;
                self.append_query_rows(cx, rows)?;
                Ok(Flow::Normal)
            }
            PlStmtKind::Raise { level, what, options } => self.exec_raise(cx, *level, what, options),
            PlStmtKind::Assert { cond, message } => {
                let enabled = cx.se.guc.get("plpgsql.check_asserts").map(|v| v != "off" && v != "false").unwrap_or(true);
                if !enabled {
                    return Ok(Flow::Normal);
                }
                let (v, t) = self.eval_expr(cx, cond, None)?;
                let v = if t.oid == oids::BOOL { v } else { plfunc::coerce_value(cx, v, t, TypeId::BOOL)? };
                if !matches!(v, Datum::Bool(true)) {
                    let msg = match message {
                        Some(m) => {
                            let (mv, mt) = self.eval_expr(cx, m, None)?;
                            if mv.is_null() {
                                "assertion failed".to_string()
                            } else {
                                self.to_text(cx, &mv, mt)?
                            }
                        }
                        None => "assertion failed".to_string(),
                    };
                    return Err(PgError::new(sqlstate("P0004"), msg));
                }
                Ok(Flow::Normal)
            }
            PlStmtKind::Perform { query } => {
                let text = format!("SELECT {}", query.text);
                let r = self.run_sql(cx, &text, query.offset, &|_| Ok(()))?;
                self.row_count = r.processed;
                self.set_found(r.processed > 0);
                Ok(Flow::Normal)
            }
            PlStmtKind::ExecSql { sql, into, first_word } => self.exec_sql(cx, sql, into.as_ref(), first_word),
            PlStmtKind::DynExecute { query, into, using } => self.exec_dynexecute(cx, query, into.as_ref(), using),
            PlStmtKind::GetDiag { stacked, items } => self.exec_getdiag(cx, *stacked, items),
            PlStmtKind::Open { cursor, scroll, query, args } => self.exec_open(cx, cursor, *scroll, query.as_ref(), args.as_ref()),
            PlStmtKind::Fetch { cursor, direction, targets, is_move } => self.exec_fetch(cx, cursor, direction, targets, *is_move),
            PlStmtKind::Close { cursor } => self.exec_close(cx, cursor),
            PlStmtKind::Null => Ok(Flow::Normal),
            PlStmtKind::Commit { chain } => self.exec_txn_control(cx, true, *chain),
            PlStmtKind::Rollback { chain } => self.exec_txn_control(cx, false, *chain),
        }
    }

    fn check_constant(&self, target: &PlTarget) -> Result<()> {
        if let Some(VarRef::Var(i)) = self.resolve(&target.name) {
            let vars = self.vars.borrow();
            if vars[i].constant {
                return Err(PgError::new(SqlState::from_code("22005").unwrap_or(SqlState::SYNTAX_ERROR), format!("variable \"{}\" is declared CONSTANT", vars[i].name)));
            }
        }
        Ok(())
    }

    /// What a non-normal flow means for the loop labeled `label`.
    fn loop_flow(&self, f: Flow, label: &Option<String>) -> LoopCtl {
        match f {
            Flow::Exit(None) => LoopCtl::Break(Flow::Normal),
            Flow::Exit(Some(l)) if label.as_deref() == Some(l.as_str()) => LoopCtl::Break(Flow::Normal),
            Flow::Continue(None) => LoopCtl::Next,
            Flow::Continue(Some(l)) if label.as_deref() == Some(l.as_str()) => LoopCtl::Next,
            other => LoopCtl::Break(other),
        }
    }

    fn exec_case(&mut self, cx: &mut ExecContext, expr: Option<&PlSql>, arms: &[(PlSql, Vec<PlStmt>)], else_body: Option<&[PlStmt]>) -> Result<Flow> {
        match expr {
            Some(e) => {
                let (v, t) = self.eval_expr(cx, e, None)?;
                // `WHEN a, b` compares with `=`: evaluate `$v = ANY(ARRAY[a, b])` through a temporary variable.
                self.push_scope(None);
                let tmp = self.declare_var(cx, "\u{0}case", t, v)?;
                let _ = tmp;
                let mut chosen = None;
                for (i, (when, _)) in arms.iter().enumerate() {
                    let cond = PlSql { text: format!("\"\u{0}case\" IN ({})", when.text), offset: when.offset };
                    if self.eval_cond(cx, &cond)? {
                        chosen = Some(i);
                        break;
                    }
                }
                self.pop_scope();
                self.flush_notices(cx);
                match chosen {
                    Some(i) => self.exec_stmts(cx, &arms[i].1),
                    None => match else_body {
                        Some(b) => self.exec_stmts(cx, b),
                        None => Err(PgError::new(sqlstate("20000"), "case not found")
                            .with_hint("CASE statement is missing ELSE part.")),
                    },
                }
            }
            None => {
                for (when, body) in arms {
                    if self.eval_cond(cx, when)? {
                        self.flush_notices(cx);
                        return self.exec_stmts(cx, body);
                    }
                }
                self.flush_notices(cx);
                match else_body {
                    Some(b) => self.exec_stmts(cx, b),
                    None => Err(PgError::new(sqlstate("20000"), "case not found").with_hint("CASE statement is missing ELSE part.")),
                }
            }
        }
    }

    fn exec_fori(
        &mut self,
        cx: &mut ExecContext,
        label: &Option<String>,
        var: &str,
        reverse: bool,
        lower: &PlSql,
        upper: &PlSql,
        step: Option<&PlSql>,
        body: &[PlStmt],
    ) -> Result<Flow> {
        let (lv, lt) = self.eval_expr(cx, lower, None)?;
        let lv = plfunc::coerce_value(cx, lv, lt, TypeId::INT4)?;
        let lo = match lv {
            Datum::Int4(i) => i as i64,
            _ => return Err(PgError::new(SqlState::NULL_VALUE_NOT_ALLOWED, "lower bound of FOR loop cannot be null")),
        };
        let (uv, ut) = self.eval_expr(cx, upper, None)?;
        let uv = plfunc::coerce_value(cx, uv, ut, TypeId::INT4)?;
        let hi = match uv {
            Datum::Int4(i) => i as i64,
            _ => return Err(PgError::new(SqlState::NULL_VALUE_NOT_ALLOWED, "upper bound of FOR loop cannot be null")),
        };
        let by = match step {
            Some(s) => {
                let (sv, st) = self.eval_expr(cx, s, None)?;
                match plfunc::coerce_value(cx, sv, st, TypeId::INT4)? {
                    Datum::Int4(i) if i > 0 => i as i64,
                    Datum::Int4(_) => {
                        return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "BY value of FOR loop must be greater than zero"))
                    }
                    _ => return Err(PgError::new(SqlState::NULL_VALUE_NOT_ALLOWED, "BY value of FOR loop cannot be null")),
                }
            }
            None => 1,
        };
        self.flush_notices(cx);
        self.push_scope(label.clone());
        let idx = self.declare_var(cx, var, TypeId::INT4, Datum::Null)?;
        let mut i = lo;
        let mut found = false;
        let result = loop {
            if (!reverse && i > hi) || (reverse && i < hi) {
                break Ok(Flow::Normal);
            }
            found = true;
            self.vars.borrow_mut()[idx].value = Datum::Int4(i as i32);
            match self.exec_stmts(cx, body) {
                Err(e) => break Err(e),
                Ok(Flow::Normal) => {}
                Ok(f) => match self.loop_flow(f, label) {
                    LoopCtl::Break(out) => break Ok(out),
                    LoopCtl::Next => {}
                },
            }
            if reverse {
                i -= by;
            } else {
                i += by;
            }
            if i > i32::MAX as i64 || i < i32::MIN as i64 {
                break Ok(Flow::Normal);
            }
        };
        self.pop_scope();
        let r = result?;
        self.set_found(found);
        Ok(r)
    }

    /// Run `body` for each row `next` gives, assigned to `targets`.
    #[allow(clippy::too_many_arguments)]
    pub fn loop_over(
        &mut self,
        cx: &mut ExecContext,
        label: &Option<String>,
        targets: &[PlTarget],
        types: &[TypeId],
        names: &[String],
        next: &mut dyn FnMut(&mut ExecContext) -> Result<Option<Vec<Datum>>>,
        body: &[PlStmt],
    ) -> Result<Flow> {
        let mut found = false;
        self.push_scope(label.clone());
        let mut out = Ok(Flow::Normal);
        loop {
            let next = next(cx);
            self.flush_notices(cx);
            let row = match next {
                Ok(Some(row)) => row,
                Ok(None) => break,
                Err(e) => {
                    out = Err(e);
                    break;
                }
            };
            found = true;
            if let Err(e) = self.assign_row(cx, targets, row, types, names) {
                out = Err(e);
                break;
            }
            match self.exec_stmts(cx, body) {
                Err(e) => {
                    out = Err(e);
                    break;
                }
                Ok(Flow::Normal) => {}
                Ok(f) => match self.loop_flow(f, label) {
                    LoopCtl::Break(o) => {
                        out = Ok(o);
                        break;
                    }
                    LoopCtl::Next => {}
                },
            }
        }
        self.pop_scope();
        let r = out?;
        if !found {
            self.assign_nulls(cx, targets, types, names)?;
        }
        self.set_found(found);
        Ok(r)
    }

    fn exec_foreach(&mut self, cx: &mut ExecContext, label: &Option<String>, targets: &[PlTarget], slice: u32, array: &PlSql, body: &[PlStmt]) -> Result<Flow> {
        let (v, t) = self.eval_expr(cx, array, None)?;
        let arr = match v {
            Datum::Null => return Err(PgError::new(SqlState::NULL_VALUE_NOT_ALLOWED, "FOREACH expression must not be null")),
            Datum::Array(a) => a,
            _ => {
                return Err(PgError::new(
                    SqlState::DATATYPE_MISMATCH,
                    format!("FOREACH expression must yield an array, not type {}", plfunc::type_name(cx, t)),
                ))
            }
        };
        let ndims = arr.dims.len() as u32;
        if slice > ndims {
            return Err(PgError::new(
                SqlState::ARRAY_SUBSCRIPT_ERROR,
                format!("slice dimension ({slice}) is out of the valid range 0..{ndims}"),
            ));
        }
        let elem = TypeId::of(arr.elem);
        // Target type checks (PG: slice needs an array variable, no slice needs a non-array one).
        if targets.len() == 1 {
            if let Some(VarRef::Var(i)) = self.resolve(&targets[0].name) {
                let vt = self.vars.borrow()[i].ty;
                let is_arr = pgarbor_types::registry::element_type_of(&cx.se.env, pgarbor_types::registry::base_type(&cx.se.env, vt.oid)).is_some_and(|e| e != 0);
                if slice > 0 && !is_arr {
                    return Err(PgError::new(SqlState::DATATYPE_MISMATCH, "FOREACH ... SLICE loop variable must be of an array type"));
                }
                if slice == 0 && is_arr && vt.oid != oids::TEXT {
                    return Err(PgError::new(SqlState::DATATYPE_MISMATCH, "FOREACH loop variable must not be of an array type"));
                }
            }
        }
        self.flush_notices(cx);
        let items: Vec<(Datum, TypeId)> = if slice == 0 {
            arr.items.iter().map(|d| (d.clone(), elem)).collect()
        } else {
            // Each slice spans the last `slice` dimensions.
            let inner_dims: Vec<(i32, i32)> = arr.dims[(ndims - slice) as usize..].iter().map(|(n, _)| (*n, 1)).collect();
            let per: usize = inner_dims.iter().map(|(n, _)| *n as usize).product::<usize>().max(1);
            let arr_ty = TypeId::of(pgarbor_types::registry::array_type_of(&cx.se.env, arr.elem).unwrap_or(0));
            arr.items
                .chunks(per)
                .map(|c| {
                    (
                        Datum::Array(Box::new(pgarbor_types::array::Array { elem: arr.elem, dims: inner_dims.clone(), items: c.to_vec() })),
                        arr_ty,
                    )
                })
                .collect()
        };
        let mut out = Ok(Flow::Normal);
        let mut found = false;
        for (v, vt) in items {
            found = true;
            let r = if targets.len() == 1 {
                self.assign_target(cx, &targets[0], v, vt)
            } else {
                match v {
                    Datum::Record(vals) => {
                        let types: Vec<TypeId> = vals.iter().map(|d| TypeId::of(super::state::datum_type(d))).collect();
                        let names: Vec<String> = (0..vals.len()).map(|i| format!("f{}", i + 1)).collect();
                        self.assign_row(cx, targets, vals.into_fields(), &types, &names)
                    }
                    other => self.assign_target(cx, &targets[0], other, vt),
                }
            };
            if let Err(e) = r {
                out = Err(e);
                break;
            }
            match self.exec_stmts(cx, body) {
                Err(e) => {
                    out = Err(e);
                    break;
                }
                Ok(Flow::Normal) => {}
                Ok(f) => match self.loop_flow(f, label) {
                    LoopCtl::Break(o) => {
                        out = Ok(o);
                        break;
                    }
                    LoopCtl::Next => {}
                },
            }
        }
        let r = out?;
        self.set_found(found);
        Ok(r)
    }

    /// Run the query of FOR / RETURN QUERY / OPEN.
    pub fn open_query(&mut self, cx: &mut ExecContext, q: &PlQuery, observe: &dyn Fn(&BoundStatement)) -> Result<(SpiResult, String)> {
        // The query string and the arguments are not the cursor's query.
        let opening = std::mem::take(&mut self.opening_cursor);
        let (text, args) = self.query_text(cx, q)?;
        self.opening_cursor = opening;
        Ok((self.run_query(cx, q, &text, &args, observe, opening)?, text))
    }

    /// The text of the query, and the arguments of EXECUTE.
    #[allow(clippy::type_complexity)]
    pub(super) fn query_text(&mut self, cx: &mut ExecContext, q: &PlQuery) -> Result<(String, Vec<(Datum, TypeId)>)> {
        Ok(match q {
            PlQuery::Static(sql) => (sql.text.clone(), Vec::new()),
            PlQuery::Execute { query, using } => (self.eval_query_string(cx, query)?, self.eval_using(cx, using)?),
        })
    }

    /// Run a query with what [`Self::query_text`] gave, showing the bound statement to `observe` before it runs.
    pub(super) fn run_query(
        &mut self,
        cx: &mut ExecContext,
        q: &PlQuery,
        text: &str,
        args: &[(Datum, TypeId)],
        observe: &dyn Fn(&BoundStatement),
        cursor: bool,
    ) -> Result<SpiResult> {
        match q {
            PlQuery::Static(sql) => self.run_sql(cx, &sql.text, sql.offset, &|stmt| {
                check_returns_tuples(stmt, cursor)?;
                observe(stmt);
                Ok(())
            }),
            PlQuery::Execute { .. } => self.run_dynamic(cx, text, args, &|stmt| {
                check_returns_tuples(stmt, cursor).map_err(|e| e.with_context_line(format!("SQL statement \"{text}\"")))?;
                observe(stmt);
                Ok(())
            }),
        }
    }

    /// EXECUTE's query string (NULL -> 22004).
    pub fn eval_query_string(&mut self, cx: &mut ExecContext, e: &PlSql) -> Result<String> {
        let (v, t) = self.eval_expr(cx, e, None)?;
        if v.is_null() {
            return Err(PgError::new(SqlState::NULL_VALUE_NOT_ALLOWED, "query string argument of EXECUTE is null"));
        }
        self.to_text(cx, &v, t)
    }

    pub fn eval_using(&mut self, cx: &mut ExecContext, using: &[PlSql]) -> Result<Vec<(Datum, TypeId)>> {
        let mut out = Vec::with_capacity(using.len());
        for u in using {
            let (v, t) = self.eval_expr(cx, u, None)?;
            // Unknown literals in USING are text (PG passes them as text parameters).
            let t = if t.oid == oids::UNKNOWN { TypeId::TEXT } else { t };
            out.push((v, t));
        }
        Ok(out)
    }

    /// Text output of a value.
    pub fn to_text(&self, cx: &ExecContext, v: &Datum, t: TypeId) -> Result<String> {
        let io = cx.se.io_ctx();
        let anonymous = |vals: &Record| t.oid == oids::RECORD && vals.stamp().is_none();
        if let Some(vals) = v.as_record().filter(|vals| anonymous(vals)) {
            // A registered row type names the fields' types, nested composites included.
            let types: Vec<TypeId> = match pgarbor_types::anon_record::field_types(&cx.se.env, t).map(|f| f.to_vec()) {
                Some(shape) if shape.len() == vals.len() && shape.iter().all(|t| t.oid != oids::UNKNOWN) => shape,
                _ => vals.iter().map(|d| TypeId::of(super::state::datum_type(d))).collect(),
            };
            return pgarbor_types::record::output_record(&io, &types, vals);
        }
        pgarbor_types::io::output(&io, t, v)
    }

    /// Assign one result row to INTO / loop targets (PG `exec_move_row`).
    pub fn assign_row(&mut self, cx: &mut ExecContext, targets: &[PlTarget], row: Vec<Datum>, types: &[TypeId], names: &[String]) -> Result<()> {
        if targets.len() == 1 {
            let t = &targets[0];
            let r = self.resolve(&t.name).ok_or_else(|| super::state::not_a_variable(&t.text))?;
            if let VarRef::Var(i) = &r {
                let (is_rec, fields) = {
                    let vars = self.vars.borrow();
                    (vars[*i].is_record(), vars[*i].rec_fields.clone())
                };
                if is_rec || fields.is_some() {
                    if is_rec {
                        let rec_fields: Vec<(String, TypeId)> = names.iter().cloned().zip(types.iter().copied()).collect();
                        let ty = anon_record::record_type(&cx.se.env, types.iter().copied())?;
                        let mut vars = self.vars.borrow_mut();
                        vars[*i].ty = ty;
                        vars[*i].value = Datum::record(row);
                        vars[*i].rec_fields = Some(rec_fields);
                        vars[*i].layout = None;
                        return Ok(());
                    }
                    let fields = self.current_fields(cx, *i);
                    // PG `exec_move_row_from_fields` under strict_multi_assignment: each field with no
                    // source value, and the source values past the last field, are reported.
                    if let Some(sev) = extra_check(cx, "strict_multi_assignment") {
                        for _ in row.len()..fields.len() {
                            raise_strict_multi(cx, sev)?;
                        }
                        if row.len() > fields.len() {
                            raise_strict_multi(cx, sev)?;
                        }
                    }
                    let mut vals = Vec::with_capacity(fields.len());
                    let mut it = row.into_iter();
                    for (k, (_, ft)) in fields.iter().enumerate() {
                        let v = it.next().unwrap_or(Datum::Null);
                        let st = types.get(k).copied().unwrap_or(*ft);
                        vals.push(plfunc::coerce_value(cx, v, st, *ft)?);
                    }
                    self.vars.borrow_mut()[*i].value = Datum::record(vals);
                    return Ok(());
                }
            }
            // PG `exec_move_row`: a scalar target takes the first column, which strict_multi_assignment
            // reports when the query has more than one.
            if types.len() > 1 {
                if let Some(sev) = extra_check(cx, "strict_multi_assignment") {
                    raise_strict_multi(cx, sev)?;
                }
            }
            let v = row.into_iter().next().unwrap_or(Datum::Null);
            let ty = types.first().copied().unwrap_or(TypeId::UNKNOWN);
            return self.assign_target(cx, t, v, ty);
        }
        // PG `exec_move_row`: with the extra check strict_multi_assignment, a target with no source
        // column, or a source column with no target, is reported once for each.
        let strict_multi = extra_check(cx, "strict_multi_assignment");
        let mut it = row.into_iter();
        for (k, t) in targets.iter().enumerate() {
            if k >= types.len() {
                if let Some(sev) = strict_multi {
                    raise_strict_multi(cx, sev)?;
                }
            }
            let v = it.next().unwrap_or(Datum::Null);
            let ty = types.get(k).copied().unwrap_or(TypeId::UNKNOWN);
            self.assign_target(cx, t, v, ty)?;
        }
        if let Some(sev) = strict_multi {
            if targets.len() < types.len() {
                raise_strict_multi(cx, sev)?;
            }
        }
        Ok(())
    }

    /// Set INTO targets to NULLs (no row).
    pub(super) fn assign_nulls(&mut self, cx: &mut ExecContext, targets: &[PlTarget], types: &[TypeId], names: &[String]) -> Result<()> {
        if targets.len() == 1 {
            if let Some(VarRef::Var(i)) = self.resolve(&targets[0].name) {
                let is_rec = self.vars.borrow()[i].is_record();
                if is_rec {
                    // A record takes the result's column structure even when no row came back,
                    // and every field reads as NULL.
                    let rec_fields: Vec<(String, TypeId)> = names.iter().cloned().zip(types.iter().copied()).collect();
                    let ty = anon_record::record_type(&cx.se.env, types.iter().copied())?;
                    let mut vars = self.vars.borrow_mut();
                    vars[i].ty = ty;
                    vars[i].value = Datum::record(vec![Datum::Null; rec_fields.len()]);
                    vars[i].rec_fields = Some(rec_fields);
                    vars[i].layout = None;
                    return Ok(());
                }
                // A variable of a composite type becomes a row of NULLs as well.
                if self.vars.borrow()[i].rec_fields.is_some() {
                    let width = self.current_fields(cx, i).len();
                    self.vars.borrow_mut()[i].value = Datum::record(vec![Datum::Null; width]);
                    return Ok(());
                }
            }
        }
        for t in targets {
            self.assign_target(cx, t, Datum::Null, TypeId::UNKNOWN)?;
        }
        Ok(())
    }

    /// INTO handling shared by SQL statements and EXECUTE.
    fn store_into(&mut self, cx: &mut ExecContext, r: SpiResult, strict: bool, targets: &[PlTarget], is_dml: bool, dynamic: bool, params: &[(String, TypeId, Datum)]) -> Result<()> {
        let types: Vec<TypeId> = r.columns.iter().map(|c| c.type_id).collect();
        let names: Vec<String> = r.columns.iter().map(|c| c.name.clone()).collect();
        let n = r.rows.len();
        if n == 0 {
            if strict {
                let e = PgError::new(sqlstate("P0002"), "query returned no rows");
                return Err(with_optional_detail(e, self.strict_params_detail(cx, params)?));
            }
            return self.assign_nulls(cx, targets, &types, &names);
        }
        // PG `exec_stmt_execsql`: several rows are an error for STRICT and DML; the extra check
        // too_many_rows makes them an error or a warning for any other statement. EXECUTE (PG
        // `exec_stmt_dynexecute`) takes the first row unless STRICT, so the extra check does not reach it.
        let too_many = if dynamic { None } else { extra_check(cx, "too_many_rows") };
        if n > 1 && (strict || is_dml || too_many.is_some()) {
            let sev = if strict || is_dml { Severity::Error } else { too_many.unwrap_or(Severity::Warning) };
            let mut e = PgError::new(sqlstate("P0003"), "query returned more than one row");
            // EXECUTE reports the bare error; static statements add the hint.
            if !dynamic {
                e = e.with_hint("Make sure the query returns a single row, or use LIMIT 1.");
            }
            let e = with_optional_detail(e, self.strict_params_detail(cx, params)?);
            if matches!(sev, Severity::Error) {
                return Err(e);
            }
            cx.notice(e.with_severity(Severity::Warning));
        }
        let row = r.rows.into_iter().next().unwrap_or_default();
        self.assign_row(cx, targets, row, &types, &names)
    }

    /// `print_strict_params`: the DETAIL of a failed INTO (STRICT, or DML returning too many rows), listing parameter values.
    fn strict_params_detail(&self, cx: &ExecContext, params: &[(String, TypeId, Datum)]) -> Result<Option<String>> {
        // The function's `#print_strict_params` option wins over the setting.
        let print = self.options.print_strict_params.unwrap_or_else(|| {
            let setting = cx.se.guc.get("plpgsql.print_strict_params");
            setting.is_some_and(|v| matches!(pgarbor_types::scalar::bool::parse_bool(&v), Ok(Some(true))))
        });
        if !print || params.is_empty() {
            return Ok(None);
        }
        let mut parts = Vec::with_capacity(params.len());
        for (name, ty, v) in params {
            let text = if v.is_null() {
                "NULL".to_string()
            } else {
                format!("'{}'", self.to_text(cx, v, *ty)?.replace('\'', "''"))
            };
            parts.push(format!("{name} = {text}"));
        }
        Ok(Some(format!("parameters: {}", parts.join(", "))))
    }

    fn exec_sql(&mut self, cx: &mut ExecContext, sql: &PlSql, into: Option<&(bool, Vec<PlTarget>)>, first_word: &str) -> Result<Flow> {
        if first_word == "call" {
            return self.exec_call_stmt(cx, sql);
        }
        // A nested DO may control transactions when this frame may.
        cx.stmt.nonatomic = first_word == "do" && !self.atomic;
        let r = self.run_sql(cx, &sql.text, sql.offset, &|stmt| {
            if let BoundStatement::Copy(c) = stmt {
                if matches!(c.endpoint, pgarbor_sql::ir::CopyEndpoint::Stdin | pgarbor_sql::ir::CopyEndpoint::Stdout) {
                    return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "cannot COPY to/from client in PL/pgSQL"));
                }
            }
            Ok(())
        })?;
        let is_dml = matches!(first_word, "insert" | "update" | "delete" | "merge");
        let sets_found = is_dml || matches!(first_word, "select" | "with" | "values" | "table");
        self.row_count = r.processed;
        match into {
            Some((strict, targets)) => {
                if !r.returns_rows {
                    return Err(PgError::new(SqlState::SYNTAX_ERROR, "INTO used with a command that cannot return data"));
                }
                let any = !r.rows.is_empty();
                let params = std::mem::take(&mut self.last_refs);
                self.store_into(cx, r, *strict, targets, is_dml, false, &params)?;
                self.set_found(any);
            }
            None => {
                if r.returns_rows && !r.tag.starts_with("SHOW") {
                    let is_select = r.tag.starts_with("SELECT");
                    let mut e = PgError::new(SqlState::SYNTAX_ERROR, "query has no destination for result data");
                    if is_select {
                        e = e.with_hint("If you want to discard the results of a SELECT, use PERFORM instead.");
                    }
                    return Err(e);
                }
                if sets_found {
                    self.set_found(r.processed > 0);
                }
            }
        }
        Ok(Flow::Normal)
    }

    fn exec_dynexecute(&mut self, cx: &mut ExecContext, query: &PlSql, into: Option<&(bool, Vec<PlTarget>)>, using: &[PlSql]) -> Result<Flow> {
        let text = self.eval_query_string(cx, query)?;
        let args = self.eval_using(cx, using)?;
        // Unlike a CALL or DO written in the routine, a dynamic one runs atomically (PG `exec_stmt_dynexecute`).
        cx.stmt.nonatomic = false;
        let r = self.run_dynamic(cx, &text, &args, &|stmt| {
            if let BoundStatement::Transaction(_) = stmt {
                return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "EXECUTE of transaction commands is not implemented"));
            }
            Ok(())
        })?;
        self.row_count = r.processed;
        if let Some((strict, targets)) = into {
            if !r.returns_rows {
                return Err(PgError::new(SqlState::SYNTAX_ERROR, "INTO used with a command that cannot return data"));
            }
            let params: Vec<(String, TypeId, Datum)> = if *strict {
                args.into_iter().enumerate().map(|(k, (v, t))| (format!("${}", k + 1), t, v)).collect()
            } else {
                Vec::new()
            };
            self.store_into(cx, r, *strict, targets, false, true, &params)?;
        }
        Ok(Flow::Normal)
    }

    fn exec_return(&mut self, cx: &mut ExecContext, expr: Option<&PlSql>) -> Result<Flow> {
        let Some(e) = expr else {
            self.returned = true;
            return Ok(Flow::Return);
        };
        let (v, t) = self.eval_expr(cx, e, None)?;
        let returns_row = matches!(self.ret_type.oid, oids::TRIGGER | oids::RECORD)
            || plfunc::composite_fields(cx, self.ret_type.oid).is_some();
        if returns_row && !matches!(v, Datum::Null | Datum::Record(_)) {
            return Err(PgError::new(
                SqlState::DATATYPE_MISMATCH,
                "cannot return non-composite value from function returning composite type",
            ));
        }
        self.retval_fields = if returns_row && t.oid == oids::RECORD { self.returned_variable(e)?.and_then(|i| self.var(i)).and_then(|v| v.rec_fields) } else { None };
        self.retval = Some((v, t));
        self.returned = true;
        Ok(Flow::Return)
    }

    /// The variable a RETURN or RETURN NEXT names, when its whole operand is one (PG compiles that
    /// form to a variable reference, not to an expression). A record's field is an expression.
    fn returned_variable(&self, e: &PlSql) -> Result<Option<usize>> {
        let (toks, _) = tokenize(&e.text);
        let mut parts = Vec::new();
        for (k, tok) in toks.iter().enumerate() {
            match k % 2 {
                0 if tok.is_ident() => parts.push(tok.text.clone()),
                1 if tok.is_op(".") => {}
                _ => return Ok(None),
            }
        }
        if toks.len() % 2 == 0 {
            return Ok(None);
        }
        Ok(match self.resolve(&parts) {
            Some(VarRef::Var(i)) => Some(i),
            _ => None,
        })
    }

    fn exec_return_next(&mut self, cx: &mut ExecContext, expr: Option<&PlSql>) -> Result<Flow> {
        match expr {
            None => {
                let row = self.out_row();
                self.ret_rows.push(row);
            }
            Some(e) => {
                let (v, t) = self.eval_expr(cx, e, None)?;
                let var = self.returned_variable(e)?;
                if let Some(v) = var.and_then(|i| self.var(i)).filter(|v| v.is_record() && v.rec_fields.is_none()) {
                    return Err(super::state::not_assigned(&v.name));
                }
                let mismatch = if var.is_some() { "wrong record type supplied in RETURN NEXT" } else { RETURNED_RECORD_MISMATCH };
                let fields = var.and_then(|i| self.var(i)).and_then(|v| v.rec_fields);
                let v = self.coerce_result(cx, v, t, fields, mismatch, true)?;
                self.ret_rows.push(v);
            }
        }
        Ok(Flow::Normal)
    }

    /// The OUT parameters as the result value (one OUT -> its value, several -> a record).
    fn out_row(&self) -> Datum {
        if self.out_vars.len() == 1 {
            return self.var_value(self.out_vars[0]);
        }
        Datum::Record(self.out_vars.iter().map(|&i| self.var_value(i)).collect())
    }

    /// Coerce a RETURN / RETURN NEXT value to the function's result type. A row must already have
    /// the result's column types (PG `convert_tuples_by_position`, 42804 `mismatch`); a scalar is
    /// assignment-cast. `var_fields` are the columns of the variable the value came from.
    fn coerce_result(
        &mut self,
        cx: &mut ExecContext,
        v: Datum,
        t: TypeId,
        var_fields: Option<Vec<(String, TypeId)>>,
        mismatch: &str,
        check_version: bool,
    ) -> Result<Datum> {
        let rt = self.ret_type;
        if rt.oid == oids::VOID {
            return Ok(Datum::Null);
        }
        // A domain over a composite type takes a row as its base type does, then checks it.
        let base = base_type(&cx.se.env, rt.oid);
        // PG scalar `RETURN` returns a datum of the exact declared composite type without deforming/re-stamping it,
        // so an outdated datum fails in the caller rather than under "while casting return value".
        // `RETURN NEXT` (`pl_exec.c:exec_stmt_return_next`) deconstructs the datum into the tuplestore immediately,
        // so version mismatches raise 22P07 at the `RETURN NEXT` statement.
        if !check_version && t.oid == rt.oid && rt.oid == base && plfunc::composite_fields(cx, base).is_some() {
            if let Datum::Record(r) = &v {
                if r.stamp().is_some_and(|s| s.type_oid() == base) {
                    return Ok(v);
                }
            }
        }
        let v = crate::record_check::readable(cx, t.oid, v)?;
        if let Some(fields) = plfunc::composite_fields(cx, base) {
            let row = match crate::record_check::live_values(cx, t.oid, v) {
                Datum::Null => Datum::Null,
                Datum::Record(vals) if (t.oid == rt.oid || t.oid == base) && vals.len() == fields.len() => Datum::Record(vals),
                Datum::Record(vals) => {
                    let got = super::rowmatch::RowColumns::of(cx, t, var_fields.as_deref());
                    Datum::record(super::rowmatch::convert_by_position(cx, vals.into_fields(), &got, &fields, mismatch)?)
                }
                _ => return Err(PgError::new(SqlState::DATATYPE_MISMATCH, "cannot return non-composite value from function returning composite type")),
            };
            let row = match row {
                Datum::Record(fields) => crate::record_check::new_row(cx, base, fields.into_fields()),
                other => other,
            };
            return plfunc::check_domain(cx, row, rt);
        }
        if rt.oid == oids::RECORD {
            if let (Some(desc), Datum::Record(vals)) = (&self.record_desc, &v) {
                let got = super::rowmatch::RowColumns::of(cx, t, var_fields.as_deref());
                check_record_value(cx, vals, &got, desc, mismatch)?;
            }
            // Without a column definition list nothing says what the fields are once the record
            // has left the function, so composite values in it must not keep dropped attributes.
            if self.record_desc.is_none() {
                return Ok(crate::record_check::without_dropped(cx, t, v));
            }
            return Ok(v);
        }
        plfunc::coerce_value(cx, v, t, rt)
    }

    fn append_query_rows(&mut self, cx: &mut ExecContext, r: SpiResult) -> Result<()> {
        let types: Vec<TypeId> = r.columns.iter().map(|c| c.type_id).collect();
        self.row_count = r.processed;
        self.set_found(r.processed > 0);
        let rt = self.ret_type;
        let base = base_type(&cx.se.env, rt.oid);
        // Only a composite type's own columns carry type modifiers that a query must match.
        let mut typmods = false;
        let expect: Option<Vec<(String, TypeId)>> = if self.out_vars.len() > 1 {
            Some(self.out_vars.iter().map(|&i| {
                let v = self.var(i);
                v.map(|v| (v.name, v.ty)).unwrap_or_else(|| (String::new(), TypeId::UNKNOWN))
            }).collect())
        } else {
            typmods = true;
            plfunc::composite_fields(cx, base).or_else(|| self.record_desc.clone())
        };
        let mismatch = |detail: String| {
            PgError::new(SqlState::DATATYPE_MISMATCH, "structure of query does not match function result type").with_detail(detail)
        };
        for row in r.rows {
            match &expect {
                Some(fields) => {
                    if row.len() != fields.len() {
                        return Err(mismatch(format!("Number of returned columns ({}) does not match expected column count ({}).", row.len(), fields.len())));
                    }
                    for (k, (st, (name, ft))) in types.iter().zip(fields).enumerate() {
                        let typmod_differs = typmods && ft.typmod >= 0 && st.typmod >= 0 && st.typmod != ft.typmod;
                        if typmod_differs || !returns_as(cx, *st, *ft) {
                            return Err(mismatch(column_mismatch(cx, *st, *ft, name, k + 1)?));
                        }
                    }
                    let record = crate::record_check::new_row(cx, base, row);
                    let record = plfunc::check_domain(cx, record, rt)?;
                    self.ret_rows.push(record);
                }
                None => {
                    if row.len() != 1 {
                        return Err(mismatch(format!("Number of returned columns ({}) does not match expected column count (1).", row.len())));
                    }
                    let st = types[0];
                    if rt.oid != oids::RECORD && !returns_as(cx, st, rt) {
                        // PG describes a scalar result as one unnamed column.
                        return Err(mismatch(column_mismatch(cx, st, rt, "", 1)?));
                    }
                    let mut row = row;
                    self.ret_rows.push(row.pop().unwrap_or(Datum::Null));
                }
            }
        }
        Ok(())
    }

    fn exec_raise(&mut self, cx: &mut ExecContext, level: RaiseLevel, what: &RaiseWhat, options: &[(RaiseOption, PlSql)]) -> Result<Flow> {
        if matches!(what, RaiseWhat::Nothing) && options.is_empty() {
            return match self.handling.last() {
                Some(e) => {
                    let e = e.clone();
                    self.rethrown_context = e.context.clone();
                    Err(e)
                }
                None => Err(PgError::new(
                    sqlstate("0Z002"),
                    "RAISE without parameters cannot be used outside an exception handler",
                )),
            };
        }
        let mut code: Option<String> = None;
        let mut condname: Option<String> = None;
        let mut message: Option<String> = None;
        match what {
            RaiseWhat::Nothing => {}
            RaiseWhat::Format { format, args } => {
                let mut vals = Vec::with_capacity(args.len());
                for a in args {
                    let (v, t) = self.eval_expr(cx, a, None)?;
                    vals.push(if v.is_null() { "<NULL>".to_string() } else { self.to_text(cx, &v, t)? });
                }
                let mut out = String::new();
                let mut it = vals.into_iter();
                let mut chars = format.chars().peekable();
                while let Some(c) = chars.next() {
                    if c == '%' {
                        if chars.peek() == Some(&'%') {
                            chars.next();
                            out.push('%');
                        } else {
                            out.push_str(&it.next().unwrap_or_default());
                        }
                    } else {
                        out.push(c);
                    }
                }
                message = Some(out);
            }
            RaiseWhat::Condition { name, sqlstate } => {
                code = Some(sqlstate.clone());
                condname = Some(name.clone());
            }
            RaiseWhat::SqlState(s) => {
                code = Some(s.clone());
                condname = Some(s.clone());
            }
        }
        let mut detail = None;
        let mut hint = None;
        let mut column = None;
        let mut constraint = None;
        let mut datatype = None;
        let mut table = None;
        let mut schema = None;
        let dup = |name: &str| PgError::new(SqlState::SYNTAX_ERROR, format!("RAISE option already specified: {name}"));
        for (opt, e) in options {
            let (v, t) = self.eval_expr(cx, e, None)?;
            if v.is_null() {
                return Err(PgError::new(SqlState::NULL_VALUE_NOT_ALLOWED, "RAISE statement option cannot be null"));
            }
            let s = self.to_text(cx, &v, t)?;
            match opt {
                RaiseOption::Errcode => {
                    if code.is_some() {
                        return Err(dup("ERRCODE"));
                    }
                    let c = if s.len() == 5 && s.bytes().all(|b| b.is_ascii_digit() || b.is_ascii_uppercase()) {
                        s.clone()
                    } else {
                        match pgarbor_sql::plpgsql::errcodes::CONDITIONS.iter().find(|(n, _)| *n == s) {
                            Some((_, c)) => (*c).to_string(),
                            None => {
                                return Err(PgError::new(SqlState::UNDEFINED_OBJECT, format!("unrecognized exception condition \"{s}\"")))
                            }
                        }
                    };
                    code = Some(c);
                    condname = Some(s);
                }
                RaiseOption::Message => {
                    if message.is_some() {
                        return Err(dup("MESSAGE"));
                    }
                    message = Some(s);
                }
                RaiseOption::Detail => {
                    if detail.is_some() {
                        return Err(dup("DETAIL"));
                    }
                    detail = Some(s);
                }
                RaiseOption::Hint => {
                    if hint.is_some() {
                        return Err(dup("HINT"));
                    }
                    hint = Some(s);
                }
                RaiseOption::Column => {
                    if column.is_some() {
                        return Err(dup("COLUMN"));
                    }
                    column = Some(s);
                }
                RaiseOption::Constraint => {
                    if constraint.is_some() {
                        return Err(dup("CONSTRAINT"));
                    }
                    constraint = Some(s);
                }
                RaiseOption::Datatype => {
                    if datatype.is_some() {
                        return Err(dup("DATATYPE"));
                    }
                    datatype = Some(s);
                }
                RaiseOption::Table => {
                    if table.is_some() {
                        return Err(dup("TABLE"));
                    }
                    table = Some(s);
                }
                RaiseOption::Schema => {
                    if schema.is_some() {
                        return Err(dup("SCHEMA"));
                    }
                    schema = Some(s);
                }
            }
        }
        let is_error = level == RaiseLevel::Exception;
        // `00000` packs to zero, which PG cannot tell from no SQLSTATE at all.
        let code = match code.filter(|c| c != "00000") {
            Some(c) => c,
            None if is_error => "P0001".to_string(),
            None if level == RaiseLevel::Warning => "01000".to_string(),
            None => "00000".to_string(),
        };
        let message = match message {
            Some(m) => m,
            None => condname.unwrap_or_else(|| code.clone()),
        };
        let mut e = PgError::new(sqlstate(&code), message);
        e.detail = detail;
        e.hint = hint;
        e.column = column;
        e.constraint = constraint;
        e.datatype = datatype;
        e.table = table;
        e.schema = schema;
        if is_error {
            return Err(e);
        }
        let sev = match level {
            RaiseLevel::Warning => Severity::Warning,
            RaiseLevel::Notice => Severity::Notice,
            RaiseLevel::Info => Severity::Info,
            RaiseLevel::Log => Severity::Log,
            _ => Severity::Debug,
        };
        cx.notice(e.with_severity(sev));
        Ok(Flow::Normal)
    }

    fn exec_getdiag(&mut self, cx: &mut ExecContext, stacked: bool, items: &[(PlTarget, DiagItem)]) -> Result<Flow> {
        if stacked && self.handling.is_empty() {
            return Err(PgError::new(sqlstate("0Z002"), "GET STACKED DIAGNOSTICS cannot be used outside an exception handler"));
        }
        for (target, item) in items {
            let (v, t): (Datum, TypeId) = match item {
                DiagItem::RowCount => (Datum::Int8(self.row_count as i64), TypeId::INT8),
                DiagItem::PgRoutineOid => (Datum::Oid(self.fn_oid), TypeId::OID),
                DiagItem::PgContext => (Datum::Text(self.context_stack()), TypeId::TEXT),
                _ => {
                    let e = self.handling.last().cloned().unwrap_or_else(|| PgError::new(SqlState::SUCCESSFUL_COMPLETION, ""));
                    let s = match item {
                        DiagItem::ReturnedSqlstate => e.sqlstate.code().to_string(),
                        DiagItem::MessageText => e.message.clone(),
                        DiagItem::PgExceptionDetail => e.detail.clone().unwrap_or_default(),
                        DiagItem::PgExceptionHint => e.hint.clone().unwrap_or_default(),
                        DiagItem::PgExceptionContext => e.context.clone().unwrap_or_default(),
                        DiagItem::ColumnName => e.column.clone().unwrap_or_default(),
                        DiagItem::ConstraintName => e.constraint.clone().unwrap_or_default(),
                        DiagItem::PgDatatypeName => e.datatype.clone().unwrap_or_default(),
                        DiagItem::TableName => e.table.clone().unwrap_or_default(),
                        DiagItem::SchemaName => e.schema.clone().unwrap_or_default(),
                        _ => String::new(),
                    };
                    (Datum::Text(s), TypeId::TEXT)
                }
            };
            self.assign_target(cx, target, v, t)?;
        }
        Ok(Flow::Normal)
    }

    /// CALL inside PL/pgSQL: INOUT / OUT arguments that are variables receive the results.
    fn exec_call_stmt(&mut self, cx: &mut ExecContext, sql: &PlSql) -> Result<Flow> {
        let targets = self.call_targets(cx, sql)?;
        cx.stmt.nonatomic = !self.atomic;
        let r = self.run_sql(cx, &sql.text, sql.offset, &|_| Ok(()))?;
        if r.returns_rows {
            // The output row holds the OUT / INOUT arguments in declared order.
            if let Some(row) = r.rows.into_iter().next() {
                let types: Vec<TypeId> = r.columns.iter().map(|c| c.type_id).collect();
                for ((v, target), t) in row.into_iter().zip(targets.iter()).zip(types) {
                    self.assign_ref(cx, target, v, t)?;
                }
            }
        }
        Ok(Flow::Normal)
    }

    fn exec_txn_control(&mut self, cx: &mut ExecContext, commit: bool, chain: bool) -> Result<Flow> {
        if self.atomic {
            return Err(PgError::new(sqlstate("2D000"), "invalid transaction termination"));
        }
        crate::utility::procedure_txn_control(cx, commit, chain)?;
        Ok(Flow::Normal)
    }

    /// End of the call: produce the result value (PG `plpgsql_exec_function` exit).
    pub fn finish(&mut self, cx: &mut ExecContext, f: &Function, arg_types: &[TypeId]) -> Result<CallOutput> {
        if self.retset {
            let rows = std::mem::take(&mut self.ret_rows);
            return Ok(CallOutput::Set(rows));
        }
        if self.is_procedure {
            return Ok(CallOutput::Scalar(Datum::Null));
        }
        if self.ret_type.oid == oids::VOID {
            // PL/pgSQL returns a non-NULL void value (void_out prints '').
            return Ok(CallOutput::Scalar(Datum::Text(String::new())));
        }
        if !self.out_vars.is_empty() {
            return Ok(CallOutput::Scalar(self.out_row()));
        }
        if !self.returned {
            self.set_site(ErrSite::None);
            return Err(PgError::new(sqlstate("2F005"), "control reached end of function without RETURN")
                .with_context_line(self.site_line()));
        }
        let (v, t) = self.retval.take().unwrap_or((Datum::Null, TypeId::UNKNOWN));
        let _ = (f, arg_types);
        let fields = self.retval_fields.take();
        match self.coerce_result(cx, v, t, fields, RETURNED_RECORD_MISMATCH, false) {
            Ok(v) => Ok(CallOutput::Scalar(v)),
            Err(e) => Err(e.with_context_line(format!("PL/pgSQL function {} while casting return value to function's return type", self.sig))),
        }
    }
}

/// 42804 for a returned row whose columns are not the result type's.
const RETURNED_RECORD_MISMATCH: &str = "returned record type does not match expected record type";

enum LoopCtl {
    Break(Flow),
    Next,
}

pub(crate) fn stmt_returns_rows(stmt: &BoundStatement) -> bool {
    stmt.result_columns().is_some_and(|c| !c.is_empty())
}

/// The statement of a FOR, RETURN QUERY or OPEN must return tuples: a `SELECT INTO` (which makes a table
/// and returns none) or another command with no result columns is refused before it runs.
fn check_returns_tuples(stmt: &BoundStatement, cursor: bool) -> Result<()> {
    let select_into = matches!(stmt, BoundStatement::CreateTableAs(c) if c.select_into);
    if select_into || (!matches!(stmt, BoundStatement::Query(_)) && !stmt_returns_rows(stmt)) {
        return Err(not_a_query_error(stmt, cursor));
    }
    Ok(())
}

/// A query that returns no rows, where the PL/pgSQL statement needs some: OPEN of a cursor says it cannot
/// be opened; RETURN QUERY and FOR say the command does not return tuples (PG `_SPI_cursor_open` and
/// `SPI_execute_plan`'s `must_return_tuples` check, `SELECT INTO` for a SELECT that makes a table).
fn not_a_query_error(stmt: &BoundStatement, cursor: bool) -> PgError {
    if cursor {
        return PgError::new(SqlState::SYNTAX_ERROR, "cannot open a non-SELECT query as cursor");
    }
    let tag = match stmt {
        BoundStatement::CreateTableAs(ctas) if ctas.select_into => "SELECT INTO".to_string(),
        other => other.tag(),
    };
    PgError::new(SqlState::SYNTAX_ERROR, format!("{tag} query does not return tuples"))
}

/// Resolve a SQL type name through the binder (`integer`, `varchar(10)`, `t%rowtype` handled elsewhere).
pub fn resolve_type_name(cx: &mut ExecContext, text: &str) -> Result<TypeId> {
    let lower = text.trim().to_ascii_lowercase();
    if lower == "record" {
        return Ok(TypeId::of(oids::RECORD));
    }
    if lower == "refcursor" {
        return Ok(TypeId::of(oids::REFCURSOR));
    }
    // Bind `NULL::<type>` to reuse the binder's type-name resolution.
    let sql = format!("SELECT NULL::{text}");
    let raws = super::hook::parse_cached(cx, &sql)?;
    let raw = raws.first().ok_or_else(|| PgError::internal("type name parse produced no statement"))?;
    let out = crate::spi::bind(cx, raw, &[], None).map_err(|mut e| {
        if e.position.is_some() {
            e.position = None;
        }
        e
    })?;
    match out.statement {
        BoundStatement::Query(q) => q.output.first().map(|c| c.ty).ok_or_else(|| PgError::internal("type name resolution produced no column")),
        _ => Err(PgError::internal("type name resolution produced no query")),
    }
}

/// Resolve a relation name (for `%ROWTYPE` / `table.col%TYPE`) to its row type OID.
fn resolve_relation(cx: &mut ExecContext, text: &str) -> Result<pgarbor_common::Oid> {
    let ty = resolve_type_name(cx, text).map_err(|e| {
        if e.sqlstate == SqlState::INSUFFICIENT_PRIVILEGE {
            return e;
        }
        PgError::new(SqlState::UNDEFINED_TABLE, format!("relation \"{text}\" does not exist"))
    })?;
    Ok(ty.oid)
}

/// Attach a DETAIL line when there is one.
fn with_optional_detail(e: PgError, detail: Option<String>) -> PgError {
    match detail {
        Some(d) => e.with_detail(d),
        None => e,
    }
}

/// Whether RETURN QUERY may hand a column of type `from` to a result column of type `to`: PG wants
/// the same type. A result type still polymorphic here takes what its family accepts.
fn returns_as(cx: &ExecContext, from: TypeId, to: TypeId) -> bool {
    let env = &cx.se.env;
    from.oid == to.oid
        || (from.oid == oids::UNKNOWN && to.oid == oids::TEXT)
        || (env.type_info(to.oid).is_some_and(|t| t.typtype == b'p')
            && pgarbor_types::cast::lookup::is_binary_coercible(env, from.oid, to.oid).unwrap_or(false))
}

fn column_mismatch(cx: &ExecContext, from: TypeId, to: TypeId, name: &str, position: usize) -> Result<String> {
    let type_name = |t: TypeId| pgarbor_types::names::format_type(&cx.se.env, t.oid, t.typmod);
    Ok(format!(
        "Returned type {} does not match expected type {} in column \"{name}\" (position {position}).",
        type_name(from)?,
        type_name(to)?
    ))
}

/// PG `convert_tuples_by_position`: a returned row must have the column definition list's columns,
/// type for type, type modifiers included. `got` is what is known of the row's type. Where nothing is,
/// the types are read from the values; a value that only reads as text may be of any string-like type and
/// is compared only with types that are never text.
fn check_record_value(
    cx: &ExecContext,
    vals: &[Datum],
    got: &super::rowmatch::RowColumns,
    desc: &[(String, TypeId)],
    message: &str,
) -> Result<()> {
    let mismatch = |detail: String| Err(PgError::new(SqlState::DATATYPE_MISMATCH, message).with_detail(detail));
    if vals.len() != desc.len() {
        return mismatch(format!(
            "Number of returned columns ({}) does not match expected column count ({}).",
            vals.len(),
            desc.len()
        ));
    }
    let fixed = [oids::BOOL, oids::INT2, oids::INT4, oids::INT8, oids::FLOAT4, oids::FLOAT8, oids::NUMERIC];
    for (k, (value, (name, to))) in vals.iter().zip(desc).enumerate() {
        let have = match got.column(k) {
            Some(ty) => ty,
            None if matches!(value, Datum::Null) => continue,
            None => {
                let guess = super::state::datum_type(value);
                if guess == oids::TEXT && !fixed.contains(&to.oid) {
                    continue;
                }
                TypeId::of(guess)
            }
        };
        if have.oid != to.oid || got.typmod_differs(have, *to) {
            return mismatch(super::rowmatch::column_mismatch(cx, have, *to, name, k + 1)?);
        }
    }
    Ok(())
}

/// The severity of the PL/pgSQL extra check `check` (PG `plpgsql_extra_errors` takes precedence over
/// `plpgsql_extra_warnings`): `Error`, `Warning`, or `None` when the check is off. `all` names every check.
pub(super) fn extra_check(cx: &ExecContext, check: &str) -> Option<Severity> {
    let listed = |key: &str| {
        cx.se.guc.get(key).is_some_and(|v| {
            v.split(',').map(str::trim).any(|k| k.eq_ignore_ascii_case(check) || k.eq_ignore_ascii_case("all"))
        })
    };
    if listed("plpgsql.extra_errors") {
        Some(Severity::Error)
    } else if listed("plpgsql.extra_warnings") {
        Some(Severity::Warning)
    } else {
        None
    }
}

/// PG `exec_move_row` strict_multi_assignment report: an error, or a warning that execution survives.
fn raise_strict_multi(cx: &mut ExecContext, sev: Severity) -> Result<()> {
    let which = if matches!(sev, Severity::Error) { "extra_errors" } else { "extra_warnings" };
    let e = PgError::new(SqlState::DATATYPE_MISMATCH, "number of source and target fields in assignment does not match")
        .with_detail(format!("strict_multi_assignment check of {which} is active."))
        .with_hint("Make sure the query returns the exact list of columns.");
    if matches!(sev, Severity::Error) {
        return Err(e);
    }
    cx.notice(e.with_severity(Severity::Warning));
    Ok(())
}

/// Whether `expr` is nothing but a string literal.
fn is_string_literal(expr: &str) -> bool {
    use sqlparser::ast::{Expr, Value};
    let start = expr.trim_start();
    if !start.starts_with(['\'', 'E', 'e', '$']) {
        return false;
    }
    let literal = |v: &Value| {
        matches!(v, Value::SingleQuotedString(_) | Value::EscapedStringLiteral(_) | Value::DollarQuotedString(_))
    };
    matches!(pgarbor_sql::parse_expr_text(expr), Ok(Expr::Value(v)) if literal(&v.value))
}
