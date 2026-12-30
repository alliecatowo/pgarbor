//! PL/pgSQL control-flow, query/INTO, and RETURN statement helpers (split from `stmt.rs`).
use pgarbor_common::{PgError, Result, Severity, SqlState};
use pgarbor_sql::ir::BoundStatement;
use pgarbor_sql::plpgsql::lex::tokenize;
use pgarbor_sql::plpgsql::{PlQuery, PlSql, PlStmt, PlTarget};
use pgarbor_types::datum::Record;
use pgarbor_types::{anon_record, oids, Datum, TypeId};

use super::stmt_emit::{
    check_returns_tuples, extra_check, raise_strict_multi, with_optional_detail, RETURNED_RECORD_MISMATCH,
};
use super::{sqlstate, LoopCtl};
use super::super::state::{Flow, Interp, VarRef};
use crate::context::ExecContext;
use crate::plfunc;
use crate::spi::SpiResult;

/// Evaluated `USING` arguments for a dynamic PL/pgSQL query.
pub(in crate::plpgsql) type PlQueryArgs = Vec<(Datum, TypeId)>;

/// Target variables, column metadata, and body for [`Interp::loop_over`].
pub struct LoopSpec<'a> {
    pub label: &'a Option<String>,
    pub targets: &'a [PlTarget],
    pub types: &'a [TypeId],
    pub names: &'a [String],
    pub body: &'a [PlStmt],
}

/// Options for storing a query result into `INTO` targets.
struct IntoSpec<'a> {
    strict: bool,
    targets: &'a [PlTarget],
    is_dml: bool,
    dynamic: bool,
    params: &'a [(String, TypeId, Datum)],
}

impl Interp {
    /// Run `body` for each row `next` gives, assigned to `targets`.
    pub fn loop_over(
        &mut self,
        cx: &mut ExecContext,
        spec: LoopSpec<'_>,
        next: &mut dyn FnMut(&mut ExecContext) -> Result<Option<Vec<Datum>>>,
    ) -> Result<Flow> {
        let LoopSpec { label, targets, types, names, body } = spec;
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

    pub(super) fn exec_foreach(&mut self, cx: &mut ExecContext, label: &Option<String>, targets: &[PlTarget], slice: u32, array: &PlSql, body: &[PlStmt]) -> Result<Flow> {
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
        if targets.len() == 1
            && let Some(VarRef::Var(i)) = self.resolve(&targets[0].name) {
                let vt = self.vars.borrow()[i].ty;
                let is_arr = pgarbor_types::registry::element_type_of(&cx.se.env, pgarbor_types::registry::base_type(&cx.se.env, vt.oid)).is_some_and(|e| e != 0);
                if slice > 0 && !is_arr {
                    return Err(PgError::new(SqlState::DATATYPE_MISMATCH, "FOREACH ... SLICE loop variable must be of an array type"));
                }
                if slice == 0 && is_arr && vt.oid != oids::TEXT {
                    return Err(PgError::new(SqlState::DATATYPE_MISMATCH, "FOREACH loop variable must not be of an array type"));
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
                        let types: Vec<TypeId> = vals.iter().map(|d| TypeId::of(super::super::state::datum_type(d))).collect();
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
    pub(in crate::plpgsql) fn query_text(&mut self, cx: &mut ExecContext, q: &PlQuery) -> Result<(String, PlQueryArgs)> {
        Ok(match q {
            PlQuery::Static(sql) => (sql.text.clone(), Vec::new()),
            PlQuery::Execute { query, using } => (self.eval_query_string(cx, query)?, self.eval_using(cx, using)?),
        })
    }

    /// Run a query with what [`Self::query_text`] gave, showing the bound statement to `observe` before it runs.
    pub(in crate::plpgsql) fn run_query(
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
                _ => vals.iter().map(|d| TypeId::of(super::super::state::datum_type(d))).collect(),
            };
            return pgarbor_types::record::output_record(&io, &types, vals);
        }
        pgarbor_types::io::output(&io, t, v)
    }

    /// Assign one result row to INTO / loop targets (PG `exec_move_row`).
    pub fn assign_row(&mut self, cx: &mut ExecContext, targets: &[PlTarget], row: Vec<Datum>, types: &[TypeId], names: &[String]) -> Result<()> {
        if targets.len() == 1 {
            let t = &targets[0];
            let r = self.resolve(&t.name).ok_or_else(|| super::super::state::not_a_variable(&t.text))?;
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
            if types.len() > 1
                && let Some(sev) = extra_check(cx, "strict_multi_assignment") {
                    raise_strict_multi(cx, sev)?;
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
            if k >= types.len()
                && let Some(sev) = strict_multi {
                    raise_strict_multi(cx, sev)?;
                }
            let v = it.next().unwrap_or(Datum::Null);
            let ty = types.get(k).copied().unwrap_or(TypeId::UNKNOWN);
            self.assign_target(cx, t, v, ty)?;
        }
        if let Some(sev) = strict_multi
            && targets.len() < types.len() {
                raise_strict_multi(cx, sev)?;
            }
        Ok(())
    }

    /// Set INTO targets to NULLs (no row).
    pub(in crate::plpgsql) fn assign_nulls(&mut self, cx: &mut ExecContext, targets: &[PlTarget], types: &[TypeId], names: &[String]) -> Result<()> {
        if targets.len() == 1
            && let Some(VarRef::Var(i)) = self.resolve(&targets[0].name) {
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
        for t in targets {
            self.assign_target(cx, t, Datum::Null, TypeId::UNKNOWN)?;
        }
        Ok(())
    }

    /// INTO handling shared by SQL statements and EXECUTE.
    fn store_into(&mut self, cx: &mut ExecContext, r: SpiResult, spec: IntoSpec<'_>) -> Result<()> {
        let IntoSpec { strict, targets, is_dml, dynamic, params } = spec;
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

    pub(super) fn exec_sql(&mut self, cx: &mut ExecContext, sql: &PlSql, into: Option<&(bool, Vec<PlTarget>)>, first_word: &str) -> Result<Flow> {
        if first_word == "call" {
            return self.exec_call_stmt(cx, sql);
        }
        // A nested DO may control transactions when this frame may.
        cx.stmt.nonatomic = first_word == "do" && !self.atomic;
        let r = self.run_sql(cx, &sql.text, sql.offset, &|stmt| {
            if let BoundStatement::Copy(c) = stmt
                && matches!(c.endpoint, pgarbor_sql::ir::CopyEndpoint::Stdin | pgarbor_sql::ir::CopyEndpoint::Stdout) {
                    return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "cannot COPY to/from client in PL/pgSQL"));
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
                self.store_into(cx, r, IntoSpec { strict: *strict, targets, is_dml, dynamic: false, params: &params })?;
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

    pub(super) fn exec_dynexecute(&mut self, cx: &mut ExecContext, query: &PlSql, into: Option<&(bool, Vec<PlTarget>)>, using: &[PlSql]) -> Result<Flow> {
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
            self.store_into(cx, r, IntoSpec { strict: *strict, targets, is_dml: false, dynamic: true, params: &params })?;
        }
        Ok(Flow::Normal)
    }

    pub(super) fn exec_return(&mut self, cx: &mut ExecContext, expr: Option<&PlSql>) -> Result<Flow> {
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

    pub(super) fn exec_return_next(&mut self, cx: &mut ExecContext, expr: Option<&PlSql>) -> Result<Flow> {
        match expr {
            None => {
                let row = self.out_row();
                self.ret_rows.push(row);
            }
            Some(e) => {
                let (v, t) = self.eval_expr(cx, e, None)?;
                let var = self.returned_variable(e)?;
                if let Some(v) = var.and_then(|i| self.var(i)).filter(|v| v.is_record() && v.rec_fields.is_none()) {
                    return Err(super::super::state::not_assigned(&v.name));
                }
                let mismatch = if var.is_some() { "wrong record type supplied in RETURN NEXT" } else { RETURNED_RECORD_MISMATCH };
                let fields = var.and_then(|i| self.var(i)).and_then(|v| v.rec_fields);
                let v = self.coerce_result(cx, v, t, fields, mismatch, true)?;
                self.ret_rows.push(v);
            }
        }
        Ok(Flow::Normal)
    }
}
