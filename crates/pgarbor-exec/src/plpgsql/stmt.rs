//! Statement execution (PG `exec_stmt_*`).
#[path = "stmt_flow.rs"]
mod stmt_flow;
#[path = "stmt_emit.rs"]
mod stmt_emit;

pub use self::stmt_emit::resolve_type_name;
pub(crate) use self::stmt_emit::stmt_returns_rows;
pub use self::stmt_flow::LoopSpec;

use std::rc::Rc;

use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_sql::ir::BoundStatement;
use pgarbor_sql::plpgsql::{PlBlock, PlCondition, PlDecl, PlSql, PlStmt, PlStmtKind, PlTarget, PlType};
use pgarbor_types::{oids, Datum, TypeId};

use self::stmt_emit::{is_string_literal, resolve_relation};
use super::state::{CursorDecl, ErrSite, Flow, Interp, VarRef};
use crate::context::ExecContext;
use crate::error::is_catalog_retry;
use crate::plfunc;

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
                self.exec_fori(cx, ForIntSpec { label, var, reverse: *reverse, lower, upper, step: step.as_ref(), body })
            }
            PlStmtKind::ForQuery { label, targets, query, body } => {
                self.exec_for_query(cx, label, targets, query, body)
            }
            PlStmtKind::ForCursor { label, target, cursor, args, body } => {
                self.exec_for_cursor(cx, label, target, cursor, args.as_ref(), body)
            }
            PlStmtKind::Foreach { label, targets, slice, array, body } => self.exec_foreach(cx, label, targets, *slice, array, body),
            PlStmtKind::Exit { is_continue, label, cond } => {
                if let Some(c) = cond
                    && !self.eval_cond(cx, c)? {
                        return Ok(Flow::Normal);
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

    fn exec_fori(&mut self, cx: &mut ExecContext, spec: ForIntSpec<'_>) -> Result<Flow> {
        let ForIntSpec { label, var, reverse, lower, upper, step, body } = spec;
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
}

/// Specification of a `FOR i IN [REVERSE] lower..upper [BY step] LOOP`.
struct ForIntSpec<'a> {
    label: &'a Option<String>,
    var: &'a str,
    reverse: bool,
    lower: &'a PlSql,
    upper: &'a PlSql,
    step: Option<&'a PlSql>,
    body: &'a [PlStmt],
}

enum LoopCtl {
    Break(Flow),
    Next,
}
