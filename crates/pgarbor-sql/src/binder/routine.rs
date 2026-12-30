//! CREATE [OR REPLACE] FUNCTION / PROCEDURE (functioncmds.c `CreateFunction`, pg_proc.c `ProcedureCreate`,
//! `fmgr_sql_validator`; executor/functions.c `check_sql_fn_retval`).
//!
//! Checks run in PostgreSQL's order, because a definition with several mistakes reports the first one:
//! attribute list (duplicates, attributes a procedure cannot have), attribute values, language, transforms,
//! parameters one by one (type, mode, name, default), result type, body, `ROWS`, the checks against an
//! existing routine, and last the language validator.
//!
//! ## SQL bodies
//! The statements of a quoted body and of a SQL-standard body are bound the same way, each with
//! [`SqlFunctionHook`] supplying the parameters (`name`, `routine.name`, `$n`). A quoted body is stored as
//! written. A SQL-standard body is stored as canonical text plus dependencies
//! ([`crate::deparse::query::deparse_routine_body`]); it is bound with
//! [`Binder::storing_definition`](super::context::Binder), so the text names the views and columns that were
//! written rather than what they expand to.
//!
//! `SET` clauses are passed on as [`ConfigChange`]s: the executor resolves them against the session settings.
use pgarbor_catalog::acl::RoleGraph;
use pgarbor_catalog::ext::LanguageEngine;
use pgarbor_catalog::model::{ArgMode, FuncArg, FuncKind, FuncVolatility, Function, Language};
use pgarbor_catalog::CatalogEnv;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::oids;
use pgarbor_types::TypeId;
use sqlparser::ast::DataType;

use super::context::Binder;
use super::ddl_function::invalid_fn_def;
use super::plhook::{PlConflict, PlVarHook};
use super::types::resolve_data_type;
use crate::diag;
use crate::extra_stmt::{
    CreateRoutine, RoutineOption, RoutineOptionKind, RoutineParam, RoutineParamMode, RoutineReturns,
    RoutineSetting, RoutineString,
};
use crate::ir::{BoundCreateFunction, BoundExpr, BoundStatement, ConfigChange};
use crate::source::SourceMap;

#[path = "routine_params.rs"]
mod params_mod;
#[path = "routine_validate.rs"]
mod validate_mod;
#[cfg(test)]
#[path = "routine_tests.rs"]
mod tests;

use params_mod::{check_polymorphic_result, check_replace, interpret_params, mode_of, result_type};
use validate_mod::{body_env, standard_body, validate, validate_in, Validator};
pub(super) use validate_mod::bind_called_statement;
pub(crate) use validate_mod::reprint_body;
pub use validate_mod::validate_stored_sql_function;

/// `pg_language` OIDs (builtin::LANGUAGES).
const LANG_INTERNAL: Oid = 12;
const LANG_C: Oid = 13;
const LANG_SQL: Oid = 14;

// ---------------------------------------------------------------- parameters in a body

/// Names visible in the body of a SQL routine: `$n`, the parameter names and `routine.parameter`. Columns
/// win over parameters (PG `sql_fn_post_column_ref`).
pub struct SqlFunctionHook {
    pub routine: String,
    /// Input parameters in order; empty names are unnamed parameters.
    pub names: Vec<String>,
    pub types: Vec<TypeId>,
    /// The bound statements will be printed as a stored definition.
    pub storing: bool,
    /// Collation of the call the body is bound for, or 0.
    pub collation: Oid,
}

impl PlVarHook for SqlFunctionHook {
    fn resolve(&self, qualifier: &[String], name: &str, _pos: Option<u32>) -> Result<Option<BoundExpr>> {
        let in_scope = match qualifier {
            [] => true,
            [q] => *q == self.routine,
            _ => false,
        };
        if !in_scope || name.is_empty() {
            return Ok(None);
        }
        let found = self.names.iter().position(|n| n == name);
        Ok(found.map(|i| BoundExpr::param(i as u32 + 1, self.types.get(i).copied().unwrap_or(TypeId::UNKNOWN))))
    }
    fn conflict(&self) -> PlConflict {
        PlConflict::UseColumn
    }
    fn composite_params(&self) -> bool {
        true
    }
    fn param_count(&self) -> Option<u32> {
        Some(self.types.len() as u32)
    }
    fn call_collation(&self) -> Oid {
        self.collation
    }
    fn storing_definition(&self) -> bool {
        self.storing
    }
    fn defer_arbiter_inference(&self) -> bool {
        true
    }
}

// ---------------------------------------------------------------- body text and positions

/// The string constant of `AS`, able to map a character of its value to a position in the statement (PG
/// `match_prosrc_to_literal`).
pub(super) struct BodySource {
    pub text: String,
    /// Position of the first character of the value; `None` when the literal's spelling cannot be mapped
    /// (escape strings).
    first: Option<u32>,
    /// `'...'`: every quote in the value is written twice.
    quoted: bool,
}

impl BodySource {
    pub(super) fn new(src: &SourceMap, body: &RoutineString) -> BodySource {
        let start = src.pos_of_span(body.span);
        let raw = src.byte_offset(body.span.start).map(|at| &src.text()[at..]).unwrap_or("");
        let (first, quoted) = match raw.chars().next() {
            Some('\'') => (start.map(|p| p + 1), true),
            Some('$') => {
                let tag = raw[1..].find('$').map_or(0, |end| raw[1..=end].chars().count() as u32);
                (start.map(|p| p + tag + 2), false)
            }
            _ => (None, false),
        };
        BodySource { text: body.value.clone(), first, quoted }
    }

    /// Statement position of character `idx` of the value.
    pub(super) fn position(&self, idx: usize) -> Option<u32> {
        let doubled = if self.quoted { self.text.chars().take(idx).filter(|c| *c == '\'').count() } else { 0 };
        Some(self.first? + (idx + doubled) as u32)
    }

    /// Move an error about the body text to the statement (PG `function_parse_error_transpose`): its position
    /// is mapped into the literal, or kept as an internal position when that is not possible. An error
    /// without a position names the routine instead.
    fn transpose(&self, mut e: PgError, context: &str) -> PgError {
        match e.position.take() {
            Some(p) => match self.position(p.saturating_sub(1) as usize) {
                Some(pos) => e.with_position(pos),
                None => {
                    e.internal_position = Some(p);
                    e.internal_query = Some(self.text.clone());
                    e
                }
            },
            None => e.with_context_line(context.to_string()),
        }
    }
}

// ---------------------------------------------------------------- attributes

/// PG `errorConflictingDefElem`.
pub(super) fn conflicting_option(pos: Option<u32>) -> PgError {
    diag::syntax("conflicting or redundant options", pos)
}

/// The attribute list, checked for duplicates and for attributes that do not apply to procedures (PG
/// `compute_function_attributes`), values not yet interpreted.
#[derive(Default)]
pub(super) struct Attributes<'a> {
    pub body: Option<(&'a RoutineString, Option<&'a RoutineString>)>,
    pub language: Option<&'a sqlparser::ast::Ident>,
    pub transforms: Option<&'a [DataType]>,
    pub window: bool,
    pub volatility: Option<FuncVolatility>,
    pub strict: Option<bool>,
    pub security_definer: Option<bool>,
    pub leakproof: Option<bool>,
    pub cost: Option<&'a str>,
    pub rows: Option<&'a str>,
    pub support: Option<&'a sqlparser::ast::ObjectName>,
    pub parallel: Option<&'a sqlparser::ast::Ident>,
    pub settings: Vec<&'a RoutineSetting>,
}

impl<'a> Attributes<'a> {
    pub(super) fn collect(options: &'a [RoutineOption], is_procedure: bool) -> Result<Attributes<'a>> {
        fn once<T>(slot: &mut Option<T>, value: T, pos: Option<u32>) -> Result<()> {
            match slot.replace(value) {
                Some(_) => Err(conflicting_option(pos)),
                None => Ok(()),
            }
        }
        let mut out = Attributes::default();
        for option in options {
            let pos = option.pos;
            let for_functions_only = matches!(
                option.kind,
                RoutineOptionKind::Window
                    | RoutineOptionKind::Volatility(_)
                    | RoutineOptionKind::Strict(_)
                    | RoutineOptionKind::Leakproof(_)
                    | RoutineOptionKind::Cost(_)
                    | RoutineOptionKind::Rows(_)
                    | RoutineOptionKind::Support(_)
                    | RoutineOptionKind::Parallel(_)
            );
            if for_functions_only && is_procedure {
                let mut e = invalid_fn_def("invalid attribute in procedure definition");
                e.position = pos;
                return Err(e);
            }
            match &option.kind {
                RoutineOptionKind::As(body, link) => once(&mut out.body, (body, link.as_ref()), pos)?,
                RoutineOptionKind::Language(id) => once(&mut out.language, id, pos)?,
                RoutineOptionKind::Transform(types) => once(&mut out.transforms, types.as_slice(), pos)?,
                RoutineOptionKind::Window if out.window => return Err(conflicting_option(pos)),
                RoutineOptionKind::Window => out.window = true,
                RoutineOptionKind::Volatility(v) => once(&mut out.volatility, *v, pos)?,
                RoutineOptionKind::Strict(v) => once(&mut out.strict, *v, pos)?,
                RoutineOptionKind::SecurityDefiner(v) => once(&mut out.security_definer, *v, pos)?,
                RoutineOptionKind::Leakproof(v) => once(&mut out.leakproof, *v, pos)?,
                RoutineOptionKind::Cost(n) => once(&mut out.cost, n.as_str(), pos)?,
                RoutineOptionKind::Rows(n) => once(&mut out.rows, n.as_str(), pos)?,
                RoutineOptionKind::Support(name) => once(&mut out.support, name, pos)?,
                RoutineOptionKind::Parallel(id) => once(&mut out.parallel, id, pos)?,
                RoutineOptionKind::Set(s) => out.settings.push(s),
            }
        }
        Ok(out)
    }

    /// The `SET` / `RESET` items in order.
    pub(super) fn config(&self) -> Result<Vec<ConfigChange>> {
        self.settings.iter().map(|s| config_change(s)).collect()
    }

    /// `COST` / `ROWS` as stored (PG `defGetNumeric` then the sign check).
    pub(super) fn estimates(&self) -> Result<(Option<f32>, Option<f32>)> {
        let positive = |text: Option<&str>, what: &str| -> Result<Option<f32>> {
            let Some(text) = text else { return Ok(None) };
            let n = text.parse::<f64>().map_err(|_| diag::syntax_error_near(text, None))? as f32;
            if n <= 0.0 {
                return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("{what} must be positive")));
            }
            Ok(Some(n))
        };
        Ok((positive(self.cost, "COST")?, positive(self.rows, "ROWS")?))
    }

    /// PG `interpret_func_parallel`.
    pub(super) fn parallel_code(&self, b: &mut Binder<'_>) -> Result<Option<u8>> {
        let Some(id) = self.parallel else { return Ok(None) };
        match b.ident(id).as_str() {
            "safe" => Ok(Some(b's')),
            "restricted" => Ok(Some(b'r')),
            "unsafe" => Ok(Some(b'u')),
            _ => Err(diag::syntax("parameter \"parallel\" must be SAFE, RESTRICTED, or UNSAFE", None)),
        }
    }

    /// PG `interpret_func_support`: the function must be `name(internal)` returning `internal`.
    pub(super) fn support_function(&self, b: &mut Binder<'_>) -> Result<Option<Oid>> {
        let Some(name) = self.support else { return Ok(None) };
        let qn = b.qual(name)?;
        let candidates = b.env.function_candidates(qn.schema.as_deref(), &qn.name)?;
        let support = candidates.iter().find(|c| c.arg_types == [oids::INTERNAL]).map(|c| c.oid).ok_or_else(|| {
            PgError::new(SqlState::UNDEFINED_FUNCTION, format!("function {}(internal) does not exist", qn.display()))
        })?;
        let ret = match pgarbor_types::catalog_data::builtin_proc(support) {
            Some(p) => p.ret,
            None => b.env.snapshot().function(support).map_or(0, |f| f.ret),
        };
        if ret != oids::INTERNAL {
            return Err(PgError::new(
                SqlState::WRONG_OBJECT_TYPE,
                format!("support function {} must return type internal", qn.display()),
            ));
        }
        if !RoleGraph::build(b.env.snapshot(), b.env.database())?.is_superuser(b.env.current_user()) {
            return Err(PgError::new(
                SqlState::INSUFFICIENT_PRIVILEGE,
                "must be superuser to specify a support function",
            ));
        }
        Ok(Some(support))
    }
}

/// Settings that cannot be changed for the duration of a function (guc.c `GUC_NO_RESET`).
const NOT_FOR_FUNCTIONS: [&str; 3] = ["transaction_isolation", "transaction_read_only", "transaction_deferrable"];

fn config_change(s: &RoutineSetting) -> Result<ConfigChange> {
    let allowed = |name: &String| -> Result<()> {
        if NOT_FOR_FUNCTIONS.iter().any(|n| name.eq_ignore_ascii_case(n)) {
            return Err(PgError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                format!("parameter \"{}\" cannot be set locally in functions", name.to_ascii_lowercase()),
            ));
        }
        Ok(())
    };
    if let RoutineSetting::Set { name, .. }
    | RoutineSetting::SetClampedInterval { name, .. }
    | RoutineSetting::FromCurrent { name } = s
    {
        allowed(name)?;
    }
    Ok(stored_change(s))
}

/// Emit the PG 18.7 `WARNING` (22023) when `SET TIME ZONE INTERVAL(p)` clamped `p > 6` to 6.
pub(super) fn emit_setting_warnings(b: &mut Binder<'_>, s: &RoutineSetting) {
    use pgarbor_common::Severity;
    use pgarbor_types::datetime::MAX_INTERVAL_PRECISION;
    if let RoutineSetting::SetClampedInterval { precision, .. } = s {
        b.notice(
            PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("INTERVAL({precision}) precision reduced to maximum allowed, {MAX_INTERVAL_PRECISION}"),
            )
            .with_severity(Severity::Warning),
        );
    }
}

/// A `SET` / `RESET` clause as the executor takes it.
pub(super) fn stored_change(s: &RoutineSetting) -> ConfigChange {
    match s {
        RoutineSetting::Set { name, values }
        | RoutineSetting::SetClampedInterval { name, values, .. } => {
            ConfigChange::Set { name: name.clone(), values: values.clone() }
        }
        RoutineSetting::FromCurrent { name } => ConfigChange::FromCurrent { name: name.clone() },
        RoutineSetting::Reset { name } => ConfigChange::Reset { name: name.clone() },
        RoutineSetting::ResetAll => ConfigChange::ResetAll,
    }
}

// ---------------------------------------------------------------- CREATE

/// Language by (folded) name, builtin or made by CREATE LANGUAGE: 42704 `language "x" does not exist`.
pub(super) fn find_language(env: &CatalogEnv, name: &str) -> Result<Language> {
    env.snapshot()
        .language_by_name(name)
        .ok_or_else(|| {
            let e = PgError::new(SqlState::UNDEFINED_OBJECT, format!("language \"{name}\" does not exist"));
            // PG hints when an extension of that name can be installed (`extension_file_exists`).
            if name == "plpgsql" {
                e.with_hint("Use CREATE EXTENSION to load the language into the database.")
            } else {
                e
            }
        })
}

/// Planner trust in a LEAKPROOF function is a superuser's decision.
pub(super) fn require_leakproof_right(b: &Binder<'_>) -> Result<()> {
    if RoleGraph::build(b.env.snapshot(), b.env.database())?.is_superuser(b.env.current_user()) {
        return Ok(());
    }
    Err(PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, "only superuser can define a leakproof function"))
}

/// Bind `CREATE [OR REPLACE] FUNCTION | PROCEDURE` (module docs).
pub fn bind_create_routine(b: &mut Binder<'_>, cr: &CreateRoutine) -> Result<BoundStatement> {
    let env: &CatalogEnv = b.env;
    // gram.y rejects this combination before anything is analyzed.
    let table_columns: &[RoutineParam] = match &cr.returns {
        Some(RoutineReturns::Table(cols)) => cols,
        _ => &[],
    };
    if !table_columns.is_empty() {
        let output = |p: &&RoutineParam| matches!(p.mode, RoutineParamMode::Out | RoutineParamMode::InOut);
        if let Some(p) = cr.params.iter().find(output) {
            return Err(diag::syntax("OUT and INOUT arguments aren't allowed in TABLE functions", p.pos));
        }
    }
    let qn = b.qual(&cr.name)?;
    let namespace = env.object_creation_namespace_for(qn.schema.as_deref(), &qn.name)?;

    let attrs = Attributes::collect(&cr.options, cr.is_procedure)?;
    let config = attrs.config()?;
    for s in &attrs.settings {
        emit_setting_warnings(b, s);
    }
    let (cost, rows) = attrs.estimates()?;
    let support = attrs.support_function(b)?.unwrap_or(0);
    let parallel = attrs.parallel_code(b)?.unwrap_or(b'u');

    let lang_name = match attrs.language {
        Some(id) => b.ident(id),
        None if cr.body.is_some() => "sql".to_string(),
        None => return Err(invalid_fn_def("no language specified")),
    };
    let lang = find_language(env, &lang_name)?;
    // PG calls the language's handler, so a language whose handler is PL/pgSQL's is checked and run
    // as PL/pgSQL. `c` needs loadable object files and other handlers have no engine.
    if lang.engine() == LanguageEngine::Unknown {
        return Err(PgError::unimplemented("SQL-37", format!("functions in language \"{lang_name}\"")));
    }
    let leakproof = attrs.leakproof.unwrap_or(false);
    if leakproof {
        require_leakproof_right(b)?;
    }
    // PG records the transform of each listed type as a dependency; `protrftypes` is read from those.
    let mut transforms = Vec::new();
    for dt in attrs.transforms.unwrap_or_default() {
        let ty = resolve_data_type(b, dt, None).map_err(|mut e| {
            e.position = None;
            e
        })?;
        let Some(transform) = env.snapshot().transform_for(ty.id.oid, lang.oid) else {
            return Err(PgError::new(
                SqlState::UNDEFINED_OBJECT,
                format!("transform for type {} language \"{lang_name}\" does not exist", b.type_name(ty.id)),
            ));
        };
        use pgarbor_catalog::model::{ObjClass, ObjectAddress};
        transforms.push(ObjectAddress::new(ObjClass::Transform, transform.oid));
    }

    let mut written: Vec<(&RoutineParam, ArgMode)> = cr.params.iter().map(|p| (p, mode_of(p.mode))).collect();
    written.extend(table_columns.iter().map(|c| (c, ArgMode::Table)));
    let (params, required) = interpret_params(b, &written, cr.is_procedure, lang.oid)?;
    let (ret, retset, new_shell_return) = result_type(b, cr, required, lang.oid)?;

    let mut function = Function {
        probin: None,
        oid: 0,
        name: qn.name.clone(),
        namespace,
        owner: env.current_user(),
        kind: if cr.is_procedure { FuncKind::Procedure } else { FuncKind::Function },
        language: lang.oid,
        args: params
            .into_iter()
            .map(|p| FuncArg { name: p.name, type_oid: p.ty, mode: p.mode, default: p.default })
            .collect(),
        ret,
        retset,
        volatility: attrs.volatility.unwrap_or(FuncVolatility::Volatile),
        strict: attrs.strict.unwrap_or(false),
        security_definer: attrs.security_definer.unwrap_or(false),
        leakproof,
        parallel,
        cost: cost.unwrap_or(if matches!(lang.oid, LANG_INTERNAL | LANG_C) { 1.0 } else { 100.0 }),
        rows: rows.unwrap_or(if retset { 1000.0 } else { 0.0 }),
        body: String::new(),
        sql_body: None,
        extensions: Vec::new(),
        config: Vec::new(),
        acl: None,
        depends_on: Vec::new(),
        support,
    };

    let mut analyzed = None;
    let source = match (&cr.body, attrs.body) {
        (None, None) => return Err(invalid_fn_def("no function body specified")),
        (Some(_), Some(_)) => return Err(invalid_fn_def("duplicate function body specified")),
        (Some(body), None) => {
            if lang.oid != LANG_SQL {
                return Err(invalid_fn_def("inline SQL function body only valid for language SQL"));
            }
            let stmts = standard_body(b, &mut function, body)?;
            analyzed = Some(stmts);
            None
        }
        (None, Some((body, link))) => {
            if lang.oid == LANG_C {
                if !pgarbor_catalog::native::any() && pgarbor_catalog::native::bundled(&body.value).is_none() {
                    return Err(PgError::unimplemented("SQL-37", "C language functions"));
                }
                // PG `interpret_AS_clause`: the file, then the symbol, else the function's name.
                function.probin = Some(body.value.clone());
                function.body = link.as_ref().map_or_else(|| qn.name.clone(), |l| l.value.clone());
                None
            } else {
                if link.is_some() {
                    return Err(invalid_fn_def(format!("only one AS item needed for language \"{lang_name}\"")));
                }
                function.body = body.value.clone();
                Some(BodySource::new(b.src, body))
            }
        }
    };
    if rows.is_some() && !retset {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            "ROWS is not applicable when function does not return a set",
        ));
    }
    // ProcedureCreate.
    let in_types = function.in_arg_types();
    check_polymorphic_result(ret, &in_types)?;
    for out in function.args.iter().filter(|a| matches!(a.mode, ArgMode::Out | ArgMode::InOut | ArgMode::Table)) {
        check_polymorphic_result(out.type_oid, &in_types)?;
    }
    // PG `check_valid_internal_signature`.
    let out_internal = function.args.iter().any(|a| matches!(a.mode, ArgMode::Out | ArgMode::Table) && a.type_oid == oids::INTERNAL);
    if (ret == oids::INTERNAL || out_internal) && !in_types.contains(&oids::INTERNAL) {
        return Err(invalid_fn_def("unsafe use of pseudo-type \"internal\"")
            .with_detail("A result of type internal requires at least one input of type internal."));
    }
    // PG `interpret_AS_clause`: an empty internal symbol means the function's own name.
    if lang.oid == LANG_INTERNAL && function.body.is_empty() {
        function.body = function.name.clone();
    }
    function.depends_on.extend(transforms);
    let existing = env
        .snapshot()
        .functions_in_namespace(namespace, &qn.name)
        .into_iter()
        .find(|f| f.in_arg_types() == in_types);
    if let Some(old) = existing {
        if !cr.or_replace {
            return Err(PgError::new(
                SqlState::DUPLICATE_FUNCTION,
                format!("function \"{}\" already exists with same argument types", qn.name),
            ));
        }
        let new_kind = if attrs.window { FuncKind::Window } else { function.kind };
        check_replace(env, old, &Function { kind: new_kind, ..function.clone() })?;
    }
    if attrs.window {
        // Only a compiled function can use the window-function API, and the only ones there are here are the
        // built-in ones under another declaration. Reported after ProcedureCreate's checks, so a WINDOW definition
        // that PG refuses for other reasons (such as a changed routine kind) keeps PG's error.
        if lang.oid != LANG_INTERNAL || !function.body.starts_with("window_") {
            return Err(PgError::unimplemented("SQL-37", "user-defined window functions (WINDOW)"));
        }
        function.kind = FuncKind::Window;
    }
    match body_env(b.env, &config, analyzed.is_some())? {
        Some(env) => validate_in(b, &env, &function, &lang, source.as_ref())?,
        None => validate(b, &function, &lang, source.as_ref(), analyzed)?,
    }
    let validator = Some(lang.validator).filter(|v| *v != 0 && Validator::of(b.env, *v) == Validator::User);
    Ok(BoundStatement::CreateFunction(Box::new(BoundCreateFunction {
        function,
        or_replace: cr.or_replace,
        config,
        validator,
        new_shell_return,
    })))
}
