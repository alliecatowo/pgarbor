//! Routine body validation, SQL-standard body analysis, and return type checks.
use std::rc::Rc;
use std::sync::Arc;

use pgarbor_catalog::builtin::PLPGSQL_VALIDATOR;
use pgarbor_catalog::ext::LanguageEngine;
use pgarbor_catalog::model::{ArgMode, FuncKind, Function, Language};
use pgarbor_catalog::search_path::SearchPathItem;
use pgarbor_catalog::{CatalogEnv, CatalogSnapshot, SearchPath, StoredExpr};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::catalog_data::CastContext;
use pgarbor_types::context::TypeEnv;
use pgarbor_types::oids;
use pgarbor_types::registry::is_polymorphic;
use pgarbor_types::resolve::coerce::can_coerce_type;
use pgarbor_types::TypeId;

use super::super::coerce::try_coerce;
use super::super::context::{BindContext, Binder, BoundArg};
use super::super::ddl_function::{check_plpgsql_body, invalid_fn_def};
use super::super::plhook::{bind_with_hook, is_analyzed};
use super::{BodySource, SqlFunctionHook};
use crate::deparse::query::{deparse_routine_body, statement_references, xml_name_record};
use crate::extra_stmt::{RoutineBody, RoutineStmt};
use crate::ir::{BoundStatement, CoercionForm, ConfigChange, ExprKind, QueryBody, TargetEntry};
use crate::nesting;
use crate::parser::{parse_in, parse_routine_body_in, RawStatement};
use crate::source::SourceMap;

/// The environment a string body is checked in when the routine has its own `search_path` or string
/// settings: PG `ProcedureCreate` runs the validator with the SET clauses in effect, unless
/// `check_function_bodies` is off. A SQL-standard body is analyzed before that, with the session's
/// settings, and `FROM CURRENT` / `RESET` leave the session's in effect.
pub(super) fn body_env(env: &CatalogEnv, config: &[ConfigChange], standard_body: bool) -> Result<Option<CatalogEnv>> {
    if standard_body || !env.check_function_bodies() {
        return Ok(None);
    }
    let set = |wanted: &str| {
        let mut values = None;
        for change in config {
            match change {
                ConfigChange::Set { name, values: v } if name.eq_ignore_ascii_case(wanted) => values = Some(v),
                ConfigChange::FromCurrent { name } | ConfigChange::Reset { name } if name.eq_ignore_ascii_case(wanted) => {
                    values = None;
                }
                ConfigChange::ResetAll => values = None,
                _ => {}
            }
        }
        values
    };
    // A value that is no boolean is refused when the setting is applied.
    let switch = |wanted: &str| {
        let value = set(wanted)?.first()?;
        Some(!["off", "false", "no", "0"].iter().any(|off| value.eq_ignore_ascii_case(off)))
    };
    let path = set("search_path");
    let strings = switch("standard_conforming_strings");
    let warnings = switch("escape_string_warning");
    if path.is_none() && strings.is_none() && warnings.is_none() {
        return Ok(None);
    }
    let mut body = env.clone();
    if let Some(values) = path {
        let items = values
            .iter()
            .map(|v| if v == "$user" { SearchPathItem::CurrentUser } else { SearchPathItem::Name(v.clone()) })
            .collect();
        body = env.with_current_user(env.current_user(), &SearchPath { items })?;
    }
    let strings = strings.unwrap_or(env.standard_strings());
    let warnings = warnings.unwrap_or(env.escape_string_warning());
    Ok(Some(body.with_standard_strings(strings).with_escape_string_warning(warnings)))
}

/// [`validate`] under `env` instead of the statement's environment.
pub(super) fn validate_in(b: &mut Binder<'_>, env: &CatalogEnv, f: &Function, lang: &Language, source: Option<&BodySource>) -> Result<()> {
    let ctx = BindContext { env, session: b.ctx.session.clone(), io_config: b.ctx.io_config.clone(), statement_timestamp: b.ctx.statement_timestamp, declared_params: Vec::new(), transform_null_equals: b.ctx.transform_null_equals };
    let mut inner = Binder::new(&ctx, b.src);
    let checked = validate(&mut inner, f, lang, source, None);
    b.notices.append(&mut inner.notices);
    checked
}

/// Run `fmgr_sql_validator` on an existing catalog function (PG `pg_proc.c:890-980`).
pub fn validate_stored_sql_function(ctx: &BindContext<'_>, f: &Function, check_bodies: bool) -> Result<Vec<PgError>> {
    let env = ctx.env.clone().with_check_function_bodies(check_bodies);
    let inner = BindContext { env: &env, session: ctx.session.clone(), io_config: ctx.io_config.clone(), statement_timestamp: ctx.statement_timestamp, declared_params: Vec::new(), transform_null_equals: ctx.transform_null_equals };
    let src = SourceMap::new(&f.body);
    let mut b = Binder::new(&inner, &src);
    let res = if !check_bodies { validate_sql(&mut b, f, None, None) } else if let Some(stored) = &f.sql_body {
        let (_n, _c) = (b.env.enter_stored(&stored.sql, &stored.depends_on), b.env.enter_stored_casts(stored));
        crate::parser::parse_routine_body_form(TypeEnv::database_text(b.env).encoding, &stored.sql).and_then(|(form, rsrc)| {
            let written = match &form { RoutineBody::Return(s) => std::slice::from_ref(s.as_ref()), RoutineBody::Atomic(s) => s.as_slice() };
            let analyzed = written.iter().map(|w| bind_body_statement(&mut b, f, &w.to_raw(&rsrc), false)).collect::<Result<Vec<_>>>()?;
            validate_sql(&mut b, f, None, Some(analyzed))
        })
    } else { validate_sql(&mut b, f, Some(&BodySource { text: f.body.clone(), first: None, quoted: false }), None) };
    res.map(|()| b.notices).map_err(|e| if e.context.is_none() { e.with_context_line(format!("SQL function \"{}\"", f.name)) } else { e })
}

/// What `pg_language.lanvalidator` names. PostgreSQL calls that function whatever the handler is.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Validator {
    Internal,
    C,
    Sql,
    PlPgSql,
    /// A function made with CREATE FUNCTION in a language PGArbor runs.
    User,
}

impl Validator {
    pub(super) fn of(env: &CatalogEnv, validator: Oid) -> Validator {
        if validator == PLPGSQL_VALIDATOR {
            return Validator::PlPgSql;
        }
        match env.internal_symbol(validator) {
            Some("fmgr_internal_validator") => Validator::Internal,
            Some("fmgr_c_validator") => Validator::C,
            Some("fmgr_sql_validator") => Validator::Sql,
            _ => Validator::User,
        }
    }
}

/// The language validator (`fmgr_internal_validator`, `fmgr_sql_validator`, `plpgsql_validator`), chosen
/// by the language's `lanvalidator` whatever handler runs the function.
/// `analyzed` holds the statements of a SQL-standard body.
pub(super) fn validate(
    b: &mut Binder<'_>,
    f: &Function,
    lang: &Language,
    source: Option<&BodySource>,
    analyzed: Option<Vec<BoundStatement>>,
) -> Result<()> {
    // `ProcedureCreate` checks nothing for a `NO VALIDATOR` language.
    if lang.validator == 0 {
        return Ok(());
    }
    let validator = Validator::of(b.env, lang.validator);
    if validator == Validator::Internal {
        if !pgarbor_types::catalog_data::PROCS.iter().any(|p| !p.prosrc.is_empty() && p.prosrc == f.body) {
            return Err(PgError::new(
                SqlState::UNDEFINED_FUNCTION,
                format!("there is no built-in function named \"{}\"", f.body),
            ));
        }
        return Ok(());
    }
    if validator == Validator::Sql {
        return validate_sql(b, f, source, analyzed);
    }
    // The executor calls a user function, once the new routine is in the catalog.
    if validator == Validator::User {
        return Ok(());
    }
    if validator == Validator::C {
        // The executor looks the file and symbol up, once the function is in the catalog.
        if f.probin.is_some() {
            return Ok(());
        }
        return Err(PgError::unimplemented("SQL-37", "C language functions"));
    }
    if source.is_none() {
        return Ok(());
    }
    // `plpgsql_validator` refuses a shell type, a pseudo-type, even when bodies are not checked.
    let shell = |ty: Oid| pgarbor_types::TypeEnv::type_info(b.env, ty).is_some_and(|t| t.is_shell());
    let refused = if shell(f.ret) {
        Some(("return", f.ret))
    } else {
        f.args.iter().find(|a| shell(a.type_oid)).map(|a| ("accept", a.type_oid))
    };
    if let Some((verb, ty)) = refused {
        let name = b.type_name(TypeId::of(ty));
        return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, format!("PL/pgSQL functions cannot {verb} type {name}")));
    }
    if !b.env.check_function_bodies() {
        return Ok(());
    }
    if f.ret == oids::TRIGGER && !f.in_arg_types().is_empty() {
        return Err(invalid_fn_def("trigger functions cannot have declared arguments")
            .with_hint("The arguments of the trigger can be accessed through TG_NARGS and TG_ARGV instead.")
            .with_context_line(format!("compilation of PL/pgSQL function \"{}\" near line 1", f.name)));
    }
    if f.ret == oids::EVENT_TRIGGER && !f.in_arg_types().is_empty() {
        return Err(invalid_fn_def("event trigger functions cannot have declared arguments")
            .with_context_line(format!("compilation of PL/pgSQL function \"{}\" near line 1", f.name)));
    }
    if lang.engine() != LanguageEngine::PlPgSql {
        return Ok(());
    }
    check_plpgsql_body(b, f)
}

fn is_pseudo(b: &Binder<'_>, ty: Oid) -> Result<bool> {
    Ok(pgarbor_types::registry::type_info(b.env, ty)?.typtype == b'p')
}

fn validate_sql(b: &mut Binder<'_>, f: &Function, source: Option<&BodySource>, analyzed: Option<Vec<BoundStatement>>) -> Result<()> {
    if !matches!(f.ret, oids::RECORD | oids::VOID) && !is_polymorphic(f.ret) && is_pseudo(b, f.ret)? {
        return Err(invalid_fn_def(format!("SQL functions cannot return type {}", b.type_name(TypeId::of(f.ret)))));
    }
    if f.ret == oids::EVENT_TRIGGER {
        return Err(invalid_fn_def("SQL functions cannot return type event_trigger"));
    }
    // IN and OUT arguments alike; only a record may be a pseudo-type, and only as an output column (18.7
    // `fmgr_sql_validator`, CVE-2026-18447).
    for arg in &f.args {
        let output_record = matches!(arg.mode, ArgMode::Out | ArgMode::Table) && matches!(arg.type_oid, oids::RECORD | oids::RECORD_ARRAY);
        if !output_record && !is_polymorphic(arg.type_oid) && is_pseudo(b, arg.type_oid)? {
            return Err(invalid_fn_def(format!(
                "SQL functions cannot have arguments of type {}",
                b.type_name(TypeId::of(arg.type_oid))
            )));
        }
    }
    let in_types = f.in_arg_types();
    let context = format!("SQL function \"{}\"", f.name);
    let stmts = match (analyzed, source) {
        (Some(stmts), _) => stmts.into_iter().map(Some).collect(),
        (None, None) => return Ok(()),
        (None, Some(_)) if !b.env.check_function_bodies() => return Ok(()),
        (None, Some(source)) => {
            let raw = parse_in(TypeEnv::database_text(b.env).encoding, &source.text).map_err(|e| source.transpose(e, &context))?;
            // With a polymorphic argument the body can be analyzed only for actual argument types.
            if in_types.iter().any(|t| is_polymorphic(*t)) {
                return Ok(());
            }
            // `ProcedureCreate` validates after it has inserted the row, so a body can call its own function.
            let with_self = if names_itself(&source.text, &f.name) { catalog_with(b.env, f)? } else { None };
            let bound = match &with_self {
                Some(env) => {
                    let ctx = BindContext {
                        env,
                        session: b.ctx.session.clone(),
                        io_config: b.ctx.io_config.clone(),
                        statement_timestamp: b.ctx.statement_timestamp,
                        declared_params: Vec::new(),
                        transform_null_equals: b.ctx.transform_null_equals,
                    };
                    let mut own = Binder::new(&ctx, b.src);
                    let bound = bind_body(&mut own, f, &raw);
                    b.notices.append(&mut own.notices);
                    bound
                }
                None => bind_body(b, f, &raw),
            };
            bound.map_err(|e| source.transpose(e, &context))?
        }
    };
    check_body_calls(b.env, &stmts)
        .and_then(|()| check_sql_result(b, f, stmts.last().and_then(Option::as_ref)))
        .map_err(|e| e.with_context_line(context))
}

/// `None` for a utility statement, which is not analyzed before it runs.
fn bind_body(b: &mut Binder<'_>, f: &Function, raw: &[RawStatement]) -> Result<Vec<Option<BoundStatement>>> {
    raw.iter()
        .map(|r| is_analyzed(&r.parsed).then(|| bind_body_statement(b, f, r, false)).transpose())
        .collect()
}

fn names_itself(body: &str, name: &str) -> bool {
    body.to_lowercase().contains(&name.to_lowercase())
}

/// `env` with the row of the function being created. `None` if a function with its argument types is there already.
fn catalog_with(env: &CatalogEnv, f: &Function) -> Result<Option<CatalogEnv>> {
    let snapshot = env.snapshot();
    let in_types = f.in_arg_types();
    if snapshot.functions_in_namespace(f.namespace, &f.name).iter().any(|old| old.in_arg_types() == in_types) {
        return Ok(None);
    }
    let mut data = snapshot.data().clone();
    // The OID is assigned when the row is written; no object has this one.
    let oid = Oid::MAX;
    data.functions.insert(oid, Function { oid, owner: env.current_user(), ..f.clone() });
    Ok(Some(env.with_snapshot(CatalogSnapshot::build(snapshot.version(), data)?)))
}

/// Bind one statement of the body of `f`. Its notices are passed on; the parameters are those of `f`.
pub(super) fn bind_body_statement(b: &mut Binder<'_>, f: &Function, raw: &RawStatement, storing: bool) -> Result<BoundStatement> {
    bind_called_statement(b, f, raw, storing, 0)
}

/// [`bind_body_statement`] for a call with this input collation (0: none).
pub(in super::super) fn bind_called_statement(
    b: &mut Binder<'_>,
    f: &Function,
    raw: &RawStatement,
    storing: bool,
    collation: Oid,
) -> Result<BoundStatement> {
    let inputs = || f.args.iter().filter(|a| matches!(a.mode, ArgMode::In | ArgMode::InOut | ArgMode::Variadic));
    let types: Vec<TypeId> = inputs().map(|a| TypeId::of(a.type_oid)).collect();
    let hook = SqlFunctionHook {
        routine: f.name.clone(),
        names: inputs().map(|a| a.name.clone()).collect(),
        types: types.clone(),
        storing,
        collation,
    };
    let ctx = BindContext {
        env: b.env,
        session: b.ctx.session.clone(),
        io_config: b.ctx.io_config.clone(),
        statement_timestamp: b.ctx.statement_timestamp,
        declared_params: types,
        transform_null_equals: b.ctx.transform_null_equals,
    };
    let out = bind_with_hook(raw, &ctx, Rc::new(hook))?;
    b.notices.extend(out.notices);
    if out.depends_on_role {
        b.depends_on_role.set(true);
    }
    let mut statement = out.statement;
    // The stored text keeps the body as written; only the bound form that runs is coerced.
    if !storing {
        coerce_anonymous_row_result(b, f, &mut statement)?;
    }
    Ok(statement)
}

/// PG `check_sql_fn_retval` on a final `SELECT ROW(...)` whose one column is an anonymous record: the
/// row takes the declared composite type field by field, as `coerce_to_target_type` gives it, so that
/// each field keeps its own type. Without it the value would reach the result with no field types.
fn coerce_anonymous_row_result(b: &mut Binder<'_>, f: &Function, stmt: &mut BoundStatement) -> Result<()> {
    if f.ret == oids::RECORD || pgarbor_types::registry::type_info(b.env, f.ret)?.typtype != b'c' {
        return Ok(());
    }
    let BoundStatement::Query(q) = stmt else { return Ok(()) };
    let QueryBody::Select(s) = &mut q.body else { return Ok(()) };
    let mut visible = s.target_list.iter_mut().filter(|t| !t.junk);
    let (Some(entry), None) = (visible.next(), visible.next()) else { return Ok(()) };
    if entry.expr.ty.oid != oids::RECORD || !matches!(entry.expr.kind, ExprKind::Row(_)) {
        return Ok(());
    }
    let target = TypeId::of(f.ret);
    let arg = BoundArg::new(entry.expr.clone(), None);
    let Some(coerced) = try_coerce(b, &arg, target, CastContext::Assignment, CoercionForm::Implicit)? else {
        return Ok(());
    };
    entry.expr = coerced;
    if let [column] = q.output.as_mut_slice() {
        column.ty = target;
    }
    Ok(())
}

/// The stored body of `f` after a rename: bound with the old names and printed with the current ones.
pub(crate) fn reprint_body(b: &mut Binder<'_>, new: &CatalogEnv, f: &Function, body: &StoredExpr, io: &pgarbor_types::IoConfig) -> Result<String> {
    let (form, source) = crate::parser::parse_routine_body_form(TypeEnv::database_text(b.env).encoding, &body.sql)?;
    let (atomic, written) = match &form {
        RoutineBody::Return(stmt) => (false, std::slice::from_ref(stmt.as_ref())),
        RoutineBody::Atomic(stmts) => (true, stmts.as_slice()),
    };
    let mut stmts = Vec::with_capacity(written.len());
    for w in written {
        stmts.push((bind_body_statement(b, f, &w.to_raw(&source), true)?, w.is_return));
    }
    deparse_routine_body(new, io, atomic, &stmts)
}

/// PG `check_sql_fn_statements`.
fn check_body_calls(env: &CatalogEnv, stmts: &[Option<BoundStatement>]) -> Result<()> {
    for stmt in stmts.iter().flatten() {
        let BoundStatement::Call(call) = stmt else { continue };
        let has_output = env
            .snapshot()
            .function(call.procedure)
            .is_some_and(|p| p.args.iter().any(|a| matches!(a.mode, ArgMode::Out | ArgMode::InOut | ArgMode::Table)));
        if has_output {
            return Err(PgError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                "calling procedures with output arguments is not supported in SQL functions",
            ));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- SQL-standard bodies

/// Analyze a SQL-standard body and store its canonical text and dependencies in `f` (PG
/// `interpret_AS_clause`, `sql_body_in` branch).
pub(super) fn standard_body(b: &mut Binder<'_>, f: &mut Function, body: &RoutineBody) -> Result<Vec<BoundStatement>> {
    if f.in_arg_types().iter().any(|t| is_polymorphic(*t)) {
        return Err(invalid_fn_def("SQL function with unquoted function body cannot have polymorphic arguments"));
    }
    let (atomic, written) = match body {
        RoutineBody::Return(stmt) => (false, std::slice::from_ref(stmt.as_ref())),
        RoutineBody::Atomic(stmts) => (true, stmts.as_slice()),
    };
    let source = Arc::new(SourceMap::new(b.src.text()));
    let mut stmts: Vec<(BoundStatement, bool)> = Vec::with_capacity(written.len());
    for w in written {
        let raw = w.to_raw(&source);
        let bound = bind_body_statement(b, f, &raw, true)?;
        let is_query = matches!(
            bound,
            BoundStatement::Query(_)
                | BoundStatement::Insert(_)
                | BoundStatement::Update(_)
                | BoundStatement::Delete(_)
                | BoundStatement::Merge(_)
        );
        if !is_query {
            return Err(PgError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                format!("{} is not yet supported in unquoted SQL function body", bound.tag()),
            ));
        }
        stmts.push((bound, w.is_return));
    }
    let encoding = TypeEnv::database_text(b.env).encoding;
    let body = deparse_routine_body(b.env, &pgarbor_types::IoConfig::default(), atomic, &stmts)?;
    let sql = nesting::readable(body, |sql| parse_routine_body_in(encoding, sql))?;
    let mut depends_on = Vec::new();
    let mut casts = Vec::new();
    let mut xml = Vec::new();
    for (stmt, _) in &stmts {
        let (deps, used, names) = statement_references(b.env, stmt)?;
        xml.extend(names);
        for cast in used {
            if !casts.contains(&cast) {
                casts.push(cast);
            }
        }
        for dep in deps {
            if !depends_on.contains(&dep) {
                depends_on.push(dep);
            }
        }
    }
    let shapes = b.env.shapes_of(&depends_on);
    f.sql_body = Some(StoredExpr { sql, bound: None, depends_on, casts, xml_names: xml_name_record(&xml)?, shapes, generated_aliases: Vec::new(), null_const: false });
    Ok(stmts.into_iter().map(|(s, _)| s).collect())
}

impl RoutineStmt {
    /// The statement as the parser would hand it over, positioned in `source` (the whole submitted text).
    pub fn to_raw(&self, source: &Arc<SourceMap>) -> RawStatement {
        RawStatement {
            parsed: self.parsed.clone(),
            text: self.text.clone(),
            identity_groups: Vec::new(),
            fk_set_groups: Vec::new(),
            view_trailer: None,
            index_opclass_opts: Vec::new(),
            table_layout: self.table_layout.clone(),
            schema_elements: Vec::new(),
            explained_cursor: None,
            overriding: self.overriding,
            cte_overriding: self.cte_overriding.clone(),
            byte_start: self.byte_start,
            byte_end: self.byte_start + self.text.len(),
            pos: source.pos_of_byte(self.byte_start),
            index: 0,
            source: Arc::clone(source),
        }
    }
}

// ---------------------------------------------------------------- result of the last statement

/// PG `check_sql_fn_retval`: the last statement must deliver the declared result.
fn check_sql_result(b: &Binder<'_>, f: &Function, last: Option<&BoundStatement>) -> Result<()> {
    if f.ret == oids::VOID {
        return Ok(());
    }
    let mismatch = |detail: String| {
        Err(invalid_fn_def(format!(
            "return type mismatch in function declared to return {}",
            b.type_name(TypeId::of(f.ret))
        ))
        .with_detail(detail))
    };
    let columns: Option<Vec<Oid>> = match last {
        Some(BoundStatement::Query(q)) => Some(match &q.body {
            // The type before the query gives unknown literals a type of their own.
            QueryBody::Select(s) => visible_types(&s.target_list),
            _ => q.output.iter().map(|c| c.ty.oid).collect(),
        }),
        Some(BoundStatement::Insert(s)) if !s.returning.is_empty() => Some(visible_types(&s.returning)),
        Some(BoundStatement::Update(s)) if !s.returning.is_empty() => Some(visible_types(&s.returning)),
        Some(BoundStatement::Delete(s)) if !s.returning.is_empty() => Some(visible_types(&s.returning)),
        Some(BoundStatement::Merge(s)) if !s.returning.is_empty() => Some(visible_types(&s.returning)),
        _ => None,
    };
    let Some(columns) = columns else {
        return mismatch(
            "Function's final statement must be SELECT or INSERT/UPDATE/DELETE/MERGE RETURNING.".to_string(),
        );
    };
    let coercible =
        |from: Oid, to: Oid| -> Result<bool> { can_coerce_type(b.env, &[from], &[to], CastContext::Assignment) };
    let typtype = pgarbor_types::registry::type_info(b.env, f.ret)?.typtype;
    if matches!(typtype, b'b' | b'd' | b'e' | b'r' | b'm') && !is_composite_domain(b, f.ret) {
        return match columns.as_slice() {
            [actual] if coercible(*actual, f.ret)? => Ok(()),
            [actual] => mismatch(format!("Actual return type is {}.", b.type_name(TypeId::of(*actual)))),
            _ => mismatch("Final statement must return exactly one column.".to_string()),
        };
    }
    if typtype != b'c' && f.ret != oids::RECORD && !is_composite_domain(b, f.ret) {
        return Ok(());
    }
    // One column that is (or converts to) the row type is the whole result.
    if let ([actual], true) = (columns.as_slice(), f.kind != FuncKind::Procedure)
        && (*actual == f.ret || (f.ret != oids::RECORD && coercible(*actual, f.ret)?)) {
            return Ok(());
        }
    let Some(fields) = declared_fields(b, f) else { return Ok(()) };
    for (i, actual) in columns.iter().enumerate() {
        let Some(want) = fields.get(i) else {
            return mismatch("Final statement returns too many columns.".to_string());
        };
        if !is_polymorphic(*want) && !coercible(*actual, *want)? {
            return mismatch(format!(
                "Final statement returns {} instead of {} at column {}.",
                b.type_name(TypeId::of(*actual)),
                b.type_name(TypeId::of(*want)),
                i + 1
            ));
        }
    }
    if columns.len() < fields.len() {
        return mismatch("Final statement returns too few columns.".to_string());
    }
    Ok(())
}

/// Types of the output columns, an unknown literal counting as text.
fn visible_types(list: &[TargetEntry]) -> Vec<Oid> {
    list.iter()
        .filter(|t| !t.junk)
        .map(|t| match (&t.expr.kind, t.expr.ty.oid) {
            (ExprKind::Const(_), oids::UNKNOWN) => oids::TEXT,
            (_, oid) => oid,
        })
        .collect()
}

fn is_composite_domain(b: &Binder<'_>, ty: Oid) -> bool {
    let base = pgarbor_types::registry::base_type(b.env, ty);
    base != ty && pgarbor_types::registry::type_info(b.env, base).is_ok_and(|t| t.typtype == b'c')
}

/// Column types of the declared row result; `None` for a record of unknown shape.
fn declared_fields(b: &Binder<'_>, f: &Function) -> Option<Vec<Oid>> {
    use pgarbor_types::TypeEnv;
    if f.ret == oids::RECORD {
        let outs: Vec<Oid> = f
            .args
            .iter()
            .filter(|a| matches!(a.mode, ArgMode::Out | ArgMode::InOut | ArgMode::Table))
            .map(|a| a.type_oid)
            .collect();
        // A function's only output parameter of type record says no more than `RETURNS record`.
        let bare = f.kind != FuncKind::Procedure && outs == [oids::RECORD];
        return (!bare && !outs.is_empty()).then_some(outs);
    }
    let base = pgarbor_types::registry::base_type(b.env, f.ret);
    let fields = b.env.composite_fields(base)?;
    Some(fields.iter().filter(|c| !c.dropped).map(|c| c.type_id.oid).collect())
}
