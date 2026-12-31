//! `Interp` expression evaluation, SQL execution, CALL target resolution, and dynamic SQL helpers.
use std::cell::RefCell;
use std::rc::Rc;

use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_sql::binder::plhook::PlVarHook;
use pgarbor_sql::ir::BoundStatement;
use pgarbor_sql::plpgsql::PlSql;
use pgarbor_types::{oids, Datum, TypeId};

use super::super::super::state::{ErrSite, Interp, VarRef};
use super::super::{
    annotate_notices, not_read_only, parse_cached, rebase_expr_notices, DynamicHook, ExprKind, NoParams,
};
use crate::context::ExecContext;
use crate::spi::{self, SpiResult};

impl Interp {
    /// Evaluate a select list of PL/pgSQL expressions in one query (`SELECT <list>`, PG `read_cursor_args`):
    /// one value and type per column, in order. Errors name the whole list as the expression.
    pub fn eval_select_list(&mut self, cx: &mut ExecContext, e: &PlSql) -> Result<Vec<(Datum, TypeId)>> {
        let text = format!("SELECT {}", e.text);
        let label = format!("PL/pgSQL expression \"{}\"", e.text);
        let qt = e.text.clone();
        let decorate_label = label.clone();
        let decorate = move |mut err: PgError, add: bool| -> PgError {
            if let Some(p) = err.position.take() {
                err.internal_position = Some(p.saturating_sub(7).max(1));
                err.internal_query = Some(qt.clone());
                return err;
            }
            if add {
                err.with_context_line(decorate_label.clone())
            } else {
                err
            }
        };
        let mark = cx.se.notices.borrow().len();
        let (r, simple) = self.run_bound_text(cx, &text, e.offset, &decorate, &|stmt| {
            if !matches!(stmt, BoundStatement::Query(_)) {
                return Err(PgError::new(SqlState::SYNTAX_ERROR, "query is not a SELECT"));
            }
            Ok(())
        })?;
        rebase_expr_notices(cx, mark, &text, &e.text, 0);
        if !simple {
            annotate_notices(cx, mark, &label);
        }
        match r.rows.len() {
            0 => Ok(r.columns.iter().map(|c| (Datum::Null, c.type_id)).collect()),
            1 => {
                let row = r.rows.into_iter().next().unwrap_or_default();
                Ok(row.into_iter().zip(r.columns.iter().map(|c| c.type_id)).collect())
            }
            _ => Err(PgError::new(SqlState::CARDINALITY_VIOLATION, "query returned more than one row").with_context_line(format!("query: {}", e.text))),
        }
    }

    /// Evaluate a PL/pgSQL expression (`SELECT <expr>`): one column, at most one row (NULL when none).
    pub fn eval_expr(&mut self, cx: &mut ExecContext, e: &PlSql, assign: Option<&PlSql>) -> Result<(Datum, TypeId)> {
        let kind = match assign {
            Some(full) => ExprKind::Assign { full },
            None => ExprKind::Expr,
        };
        let text = format!("SELECT {}", e.text);
        let (query_text, prefix_chars): (String, i64) = match kind {
            ExprKind::Expr => (e.text.clone(), 0),
            ExprKind::Assign { full } => {
                let pre = e.offset.saturating_sub(full.offset);
                let chars = full.text.get(..pre.min(full.text.len())).map(|s| s.chars().count()).unwrap_or(0);
                (full.text.clone(), chars as i64)
            }
        };
        let label = match kind {
            ExprKind::Expr => format!("PL/pgSQL expression \"{}\"", query_text),
            ExprKind::Assign { .. } => format!("PL/pgSQL assignment \"{}\"", query_text),
        };
        let qt = query_text.clone();
        let decorate = move |mut err: PgError, add: bool| -> PgError {
            if let Some(p) = err.position.take() {
                let ip = p as i64 - 7 + prefix_chars;
                err.internal_position = Some(ip.max(1) as u32);
                err.internal_query = Some(qt.clone());
                return err;
            }
            if add {
                err.with_context_line(label.clone())
            } else {
                err
            }
        };
        let mark = cx.se.notices.borrow().len();
        let res = self.run_bound_text(cx, &text, e.offset, &decorate, &|stmt| {
            if !matches!(stmt, BoundStatement::Query(_)) {
                return Err(PgError::new(SqlState::SYNTAX_ERROR, "query is not a SELECT"));
            }
            Ok(())
        });
        rebase_expr_notices(cx, mark, &text, &query_text, prefix_chars);
        let (r, simple) = res?;
        if !simple {
            let label2 = match kind {
                ExprKind::Expr => format!("PL/pgSQL expression \"{}\"", query_text),
                ExprKind::Assign { .. } => format!("PL/pgSQL assignment \"{}\"", query_text),
            };
            annotate_notices(cx, mark, &label2);
        }
        if r.columns.len() != 1 {
            let n = r.columns.len();
            return Err(match kind {
                ExprKind::Assign { full } => PgError::new(SqlState::SYNTAX_ERROR, format!("assignment source returned {n} column{}", if n == 1 { "" } else { "s" }))
                    .with_context_line(format!("PL/pgSQL assignment \"{}\"", full.text)),
                ExprKind::Expr => PgError::new(SqlState::SYNTAX_ERROR, format!("query returned {n} column{}", if n == 1 { "" } else { "s" }))
                    .with_context_line(format!("query: {}", query_text)),
            });
        }
        let ty = r.columns[0].type_id;
        match r.rows.len() {
            0 => Ok((Datum::Null, ty)),
            1 => {
                let mut rows = r.rows;
                let v = rows.pop().and_then(|mut row| row.pop()).unwrap_or(Datum::Null);
                Ok((v, ty))
            }
            _ => Err(PgError::new(SqlState::CARDINALITY_VIOLATION, "query returned more than one row")
                .with_context_line(format!("query: {}", query_text))),
        }
    }

    /// Evaluate a boolean condition (NULL = false).
    pub fn eval_cond(&mut self, cx: &mut ExecContext, e: &PlSql) -> Result<bool> {
        let (v, t) = self.eval_expr(cx, e, None)?;
        let v = if t.oid == oids::BOOL { v } else { crate::plfunc::coerce_value(cx, v, t, TypeId::BOOL)? };
        Ok(matches!(v, Datum::Bool(true)))
    }

    /// Run a static SQL statement of the body (variables bound); errors and notices get the
    /// `SQL statement "<text>"` line (or `internal_query` when positioned).
    pub fn run_sql(&mut self, cx: &mut ExecContext, text: &str, site: usize, check: &dyn Fn(&BoundStatement) -> Result<()>) -> Result<SpiResult> {
        let qt = text.to_string();
        let decorate = move |mut err: PgError, _add: bool| -> PgError {
            if let Some(p) = err.position.take() {
                err.internal_position = Some(p);
                err.internal_query = Some(qt.clone());
                return err;
            }
            err.with_context_line(format!("SQL statement \"{}\"", qt))
        };
        let mark = cx.se.notices.borrow().len();
        let r = self.run_bound_text(cx, text, site, &decorate, check);
        annotate_notices(cx, mark, &format!("SQL statement \"{}\"", text));
        Ok(r?.0)
    }

    /// CALL inside PL/pgSQL: bind the statement and return, in declared order, the variable that
    /// receives each OUT / INOUT argument. An argument that is not a variable is 42601 (PG
    /// `make_callstmt_target`); this is checked before the procedure runs.
    pub fn call_targets(&mut self, cx: &mut ExecContext, sql: &PlSql) -> Result<Vec<VarRef>> {
        let text = sql.text.as_str();
        let qt = text.to_string();
        let decorate = move |mut err: PgError| -> PgError {
            if let Some(p) = err.position.take() {
                err.internal_position = Some(p);
                err.internal_query = Some(qt.clone());
                return err;
            }
            err.with_context_line(format!("SQL statement \"{}\"", qt))
        };
        let raws = parse_cached(cx, text).map_err(&decorate)?;
        let [raw] = raws.as_ref() else {
            return Err(decorate(PgError::new(SqlState::SYNTAX_ERROR, "cannot insert multiple commands into a prepared statement")));
        };
        let (ptypes, _) = self.param_values();
        let (bound, hook, _) = self.bind_kept(cx, raw, text, sql.offset, &ptypes).map_err(&decorate)?;
        let BoundStatement::Call(call) = &bound.statement else {
            return Err(PgError::internal("CALL target is not a CALL statement"));
        };
        let proc_args = crate::plfunc::lookup(cx, call.procedure)?;
        // Each OUT / INOUT parameter as the errors name it: by name, else by its 1-based position.
        let labels: Vec<String> = proc_args
            .args
            .iter()
            .enumerate()
            .filter(|(_, a)| matches!(a.mode, pgarbor_catalog::model::ArgMode::Out | pgarbor_catalog::model::ArgMode::InOut))
            .map(|(i, a)| if a.name.is_empty() { (i + 1).to_string() } else { format!("\"{}\"", a.name) })
            .collect();
        let refs = hook.refs.borrow();
        let vars = self.vars.borrow();
        let mut targets = Vec::with_capacity(call.outputs.len());
        for (label, arg) in labels.iter().zip(call.outputs.iter()) {
            // `$1..$base` name the routine's own parameters; higher slots are the hook's variables.
            let var = match arg.kind {
                pgarbor_sql::ir::ExprKind::Param(p) => match p.checked_sub(hook.base + 1) {
                    Some(i) => refs.get(i as usize).map(|(r, _)| r.clone()),
                    None => p.checked_sub(1).and_then(|i| self.param_slots.get(i as usize)).map(|&i| VarRef::Var(i)),
                },
                _ => None,
            };
            let Some(v) = var else {
                return Err(PgError::new(
                    SqlState::SYNTAX_ERROR,
                    format!("procedure parameter {label} is an output parameter but corresponding argument is not writable"),
                ));
            };
            // PG `exec_check_assignable`: a CONSTANT variable, or a field of one, is not a target.
            let (VarRef::Var(idx) | VarRef::Field(idx, _)) = &v;
            if let Some(var) = vars.get(*idx).filter(|var| var.constant) {
                return Err(PgError::new(
                    SqlState::from_code("22005").unwrap_or(SqlState::SYNTAX_ERROR),
                    format!("variable \"{}\" is declared CONSTANT", var.name),
                ));
            }
            targets.push(v);
        }
        Ok(targets)
    }

    /// Run dynamic SQL (EXECUTE): no variables, `$n` = the USING values.
    pub fn run_dynamic(&mut self, cx: &mut ExecContext, text: &str, using: &[(Datum, TypeId)], check: &dyn Fn(&BoundStatement) -> Result<()>) -> Result<SpiResult> {
        let decorate = |mut err: PgError| -> PgError {
            if let Some(p) = err.position.take() {
                err.internal_position = Some(p);
                err.internal_query = Some(text.to_string());
                return err;
            }
            err.with_context_line(format!("SQL statement \"{}\"", text))
        };
        // PG runs dynamic SQL atomically: a CALL or DO in it may not end the transaction.
        cx.stmt.nonatomic = false;
        let mark = cx.se.notices.borrow().len();
        let types: Vec<TypeId> = using.iter().map(|(_, t)| *t).collect();
        let values: Vec<Datum> = using.iter().map(|(v, _)| v.clone()).collect();
        let r = self.run_in_transaction(cx, &mut |interp, cx| {
            let (opening, read_only) = (interp.opening_cursor, interp.read_only);
            let mut run = |cx: &mut ExecContext| -> Result<SpiResult> {
                interp.opening_cursor = opening;
                if let Some(command) = crate::cursor_commands::parse(cx, text).map_err(decorate)? {
                    // A query that opens a cursor must return rows: PG `_SPI_cursor_open` refuses a cursor command first.
                    if opening {
                        let tag = crate::cursor_commands::name(&command);
                        return Err(decorate(PgError::new(SqlState(*b"42P11"), format!("cannot open {tag} query as cursor"))));
                    }
                    if interp.read_only {
                        return Err(decorate(not_read_only(crate::cursor_commands::name(&command))));
                    }
                    let hook = Rc::new(DynamicHook(Rc::clone(&interp.transition_tables), types.len() as u32, RefCell::default()));
                    return crate::cursor_commands::run(cx, &command, text, hook, using).map_err(decorate);
                }
                let raws = parse_cached(cx, text).map_err(decorate)?;
                if raws.len() > 1 {
                    return Err(decorate(PgError::new(SqlState::SYNTAX_ERROR, "cannot insert multiple commands into a prepared statement")));
                }
                let Some(raw) = raws.first() else {
                    return Ok(SpiResult::default());
                };
                // A `$n` beyond the USING values is 42P02.
                let dynhook = Rc::new(DynamicHook(Rc::clone(&interp.transition_tables), types.len() as u32, RefCell::default())) as Rc<dyn PlVarHook>;
                let mut bound = spi::bind(cx, raw, &types, Some(dynhook)).map_err(decorate)?;
                // Utility DDL is analysed without parameters: `$1` in a DEFAULT or CHECK is 42P02.
                // Neither are the arguments of EXECUTE.
                if !types.is_empty()
                    && matches!(
                        bound.statement,
                        BoundStatement::CreateTable(_) | BoundStatement::AlterTable(_) | BoundStatement::CreateIndex(_) | BoundStatement::CreateView(_) | BoundStatement::Execute(_)
                    )
                {
                    bound = spi::bind(cx, raw, &[], Some(Rc::new(NoParams))).map_err(decorate)?;
                }
                // PL/pgSQL's refusal, not the statement's error: no `SQL statement` line.
                if matches!(bound.statement, BoundStatement::Execute(_)) {
                    interp.check_read_only(&bound.statement).map_err(decorate)?;
                    let Some(prepared) = crate::execute_prepared::resolve(cx, &bound.statement).map_err(decorate)? else {
                        return Err(PgError::internal("EXECUTE without a prepared statement"));
                    };
                    if opening && !crate::plpgsql::stmt::stmt_returns_rows(&prepared.statement) {
                        let message = "cannot open EXECUTE query as cursor";
                        return Err(PgError::new(SqlState(*b"42P11"), message));
                    }
                    // What it runs is what has to return rows.
                    check(&prepared.statement)?;
                    let plan = prepared.plan(cx).map_err(decorate)?;
                    interp.announce_opening(cx, plan.as_ref());
                    let r = prepared.run(cx, plan.as_ref());
                    cx.stmt.for_cursor = false;
                    return r.map_err(decorate);
                }
                check(&bound.statement)?;
                interp.check_read_only(&bound.statement).map_err(decorate)?;
                let explain = interp.opens_explain(&bound.statement);
                let labelled = |e: PgError| if explain && e.position.is_none() { e } else { decorate(e) };
                let ptypes = spi::merged_types(&types, &bound.param_types);
                let mut vals = values.clone();
                spi::pad_params(&bound.statement, &mut vals, ptypes.len());
                let plan = spi::plan(cx, &bound.statement, &ptypes).map_err(labelled)?;
                interp.announce_opening(cx, plan.as_ref());
                let r = spi::execute_bound(cx, &bound.statement, plan.as_ref(), &ptypes, &vals);
                cx.stmt.for_cursor = false;
                r.map_err(labelled)
            };
            if read_only { run(cx) } else { spi::in_own_snapshot(cx, run) }
        });
        annotate_notices(cx, mark, &format!("SQL statement \"{}\"", text));
        r
    }

    /// The CONTEXT line of this frame for the current error site.
    pub fn site_line(&self) -> String {
        match &self.err_site {
            ErrSite::Stmt { line, what } => format!("PL/pgSQL function {} line {} at {}", self.sig, line, what),
            ErrSite::Text(t) => format!("PL/pgSQL function {} {}", self.sig, t),
            ErrSite::None => format!("PL/pgSQL function {}", self.sig),
        }
    }

    /// Attribute notices raised since the last flush to the current site.
    pub fn flush_notices(&mut self, cx: &ExecContext) {
        let line = self.site_line();
        let len = cx.se.notices.borrow().len();
        if self.notice_mark < len {
            annotate_notices(cx, self.notice_mark, &line);
        }
        self.notice_mark = len;
    }
}
