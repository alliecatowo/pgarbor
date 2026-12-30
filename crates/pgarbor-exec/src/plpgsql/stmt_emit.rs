//! PL/pgSQL return coercion, RAISE, GET DIAGNOSTICS, and type/query helpers (split from `stmt.rs`).
use pgarbor_catalog::model::Function;
use pgarbor_common::{PgError, Result, Severity, SqlState};
use pgarbor_sql::ir::BoundStatement;
use pgarbor_sql::plpgsql::{DiagItem, PlSql, PlTarget, RaiseLevel, RaiseOption, RaiseWhat};
use pgarbor_types::context::TypeEnv;
use pgarbor_types::registry::base_type;
use pgarbor_types::{oids, Datum, TypeId};

use super::sqlstate;
use super::super::state::{ErrSite, Flow, Interp};
use crate::context::ExecContext;
use crate::plfunc::{self, CallOutput};
use crate::spi::SpiResult;

impl Interp {
    /// The OUT parameters as the result value (one OUT -> its value, several -> a record).
    pub(super) fn out_row(&self) -> Datum {
        if self.out_vars.len() == 1 {
            return self.var_value(self.out_vars[0]);
        }
        Datum::Record(self.out_vars.iter().map(|&i| self.var_value(i)).collect())
    }

    /// Coerce a RETURN / RETURN NEXT value to the function's result type. A row must already have
    /// the result's column types (PG `convert_tuples_by_position`, 42804 `mismatch`); a scalar is
    /// assignment-cast. `var_fields` are the columns of the variable the value came from.
    pub(super) fn coerce_result(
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
        if !check_version && t.oid == rt.oid && rt.oid == base && plfunc::composite_fields(cx, base).is_some()
            && let Datum::Record(r) = &v
                && r.stamp().is_some_and(|s| s.type_oid() == base) {
                    return Ok(v);
                }
        let v = crate::record_check::readable(cx, t.oid, v)?;
        if let Some(fields) = plfunc::composite_fields(cx, base) {
            let row = match crate::record_check::live_values(cx, t.oid, v) {
                Datum::Null => Datum::Null,
                Datum::Record(vals) if (t.oid == rt.oid || t.oid == base) && vals.len() == fields.len() => Datum::Record(vals),
                Datum::Record(vals) => {
                    let got = super::super::rowmatch::RowColumns::of(cx, t, var_fields.as_deref());
                    Datum::record(super::super::rowmatch::convert_by_position(cx, vals.into_fields(), &got, &fields, mismatch)?)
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
                let got = super::super::rowmatch::RowColumns::of(cx, t, var_fields.as_deref());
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

    pub(super) fn append_query_rows(&mut self, cx: &mut ExecContext, r: SpiResult) -> Result<()> {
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

    pub(super) fn exec_raise(&mut self, cx: &mut ExecContext, level: RaiseLevel, what: &RaiseWhat, options: &[(RaiseOption, PlSql)]) -> Result<Flow> {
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

    pub(super) fn exec_getdiag(&mut self, cx: &mut ExecContext, stacked: bool, items: &[(PlTarget, DiagItem)]) -> Result<Flow> {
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
    pub(super) fn exec_call_stmt(&mut self, cx: &mut ExecContext, sql: &PlSql) -> Result<Flow> {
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

    pub(super) fn exec_txn_control(&mut self, cx: &mut ExecContext, commit: bool, chain: bool) -> Result<Flow> {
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
pub(super) const RETURNED_RECORD_MISMATCH: &str = "returned record type does not match expected record type";

pub(crate) fn stmt_returns_rows(stmt: &BoundStatement) -> bool {
    stmt.result_columns().is_some_and(|c| !c.is_empty())
}

/// The statement of a FOR, RETURN QUERY or OPEN must return tuples: a `SELECT INTO` (which makes a table
/// and returns none) or another command with no result columns is refused before it runs.
pub(super) fn check_returns_tuples(stmt: &BoundStatement, cursor: bool) -> Result<()> {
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
    let raws = super::super::hook::parse_cached(cx, &sql)?;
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
pub(super) fn resolve_relation(cx: &mut ExecContext, text: &str) -> Result<pgarbor_common::Oid> {
    let ty = resolve_type_name(cx, text).map_err(|e| {
        if e.sqlstate == SqlState::INSUFFICIENT_PRIVILEGE {
            return e;
        }
        PgError::new(SqlState::UNDEFINED_TABLE, format!("relation \"{text}\" does not exist"))
    })?;
    Ok(ty.oid)
}

/// Attach a DETAIL line when there is one.
pub(super) fn with_optional_detail(e: PgError, detail: Option<String>) -> PgError {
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
    got: &super::super::rowmatch::RowColumns,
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
                let guess = super::super::state::datum_type(value);
                if guess == oids::TEXT && !fixed.contains(&to.oid) {
                    continue;
                }
                TypeId::of(guess)
            }
        };
        if have.oid != to.oid || got.typmod_differs(have, *to) {
            return mismatch(super::super::rowmatch::column_mismatch(cx, have, *to, name, k + 1)?);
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
pub(super) fn raise_strict_multi(cx: &mut ExecContext, sev: Severity) -> Result<()> {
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
pub(super) fn is_string_literal(expr: &str) -> bool {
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
