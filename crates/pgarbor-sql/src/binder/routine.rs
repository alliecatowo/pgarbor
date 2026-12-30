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
use std::rc::Rc;
use std::sync::Arc;

use pgarbor_catalog::ddl::function::output_row;
use pgarbor_catalog::acl::RoleGraph;
use pgarbor_catalog::builtin::PLPGSQL_VALIDATOR;
use pgarbor_catalog::ddl::ext_spec::QName;
use pgarbor_catalog::ext::LanguageEngine;
use pgarbor_catalog::model::{ArgMode, FuncArg, FuncKind, FuncVolatility, Function, Language};
use pgarbor_catalog::search_path::SearchPathItem;
use pgarbor_catalog::{CatalogEnv, CatalogSnapshot, SearchPath, StoredExpr};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::catalog_data::CastContext;
use pgarbor_types::context::TypeEnv;
use pgarbor_types::oids;
use pgarbor_types::registry::{is_array_type, is_polymorphic};
use pgarbor_types::resolve::coerce::can_coerce_type;
use pgarbor_types::resolve::polymorphic::undetermined_result_detail;
use pgarbor_types::TypeId;
use sqlparser::ast::DataType;

use super::coerce::{coerce_to_specific, try_coerce};
use super::context::{BindContext, Binder, BoundArg, ExprCtx};
use super::ddl_ext::type_as_qname;
use super::ddl_function::{check_plpgsql_body, invalid_fn_def, with_empty_scope, INVALID_FUNCTION_DEFINITION};
use super::expr::bind_expr;
use super::plhook::{bind_with_hook, is_analyzed, PlConflict, PlVarHook};
use super::stored::store_expr;
use super::types::{lookup_data_type, pct_type_parts, resolve_data_type};
use crate::deparse::query::{deparse_routine_body, statement_references, xml_name_record};
use crate::diag;
use crate::extra_stmt::{
    CreateRoutine, RoutineBody, RoutineOption, RoutineOptionKind, RoutineParam, RoutineParamMode, RoutineReturns,
    RoutineSetting, RoutineStmt, RoutineString,
};
use crate::ir::{BoundCreateFunction, BoundExpr, BoundStatement, CoercionForm, ConfigChange, ExprKind, QueryBody, TargetEntry};
use crate::nesting;
use crate::parser::{parse_in, parse_routine_body_in, RawStatement};
use crate::source::SourceMap;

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

// ---------------------------------------------------------------- parameters and result

/// One declared parameter, or a `RETURNS TABLE` column.
struct Param {
    /// Empty when unnamed.
    name: String,
    mode: ArgMode,
    ty: Oid,
    default: Option<StoredExpr>,
}

impl Param {
    /// IN, INOUT and VARIADIC parameters (the `proargtypes` members).
    fn is_input(&self) -> bool {
        matches!(self.mode, ArgMode::In | ArgMode::InOut | ArgMode::Variadic)
    }
}

/// `definition error at pos`.
fn def_error(msg: impl Into<String>, pos: Option<u32>) -> PgError {
    let mut e = invalid_fn_def(msg);
    e.position = pos;
    e
}

/// PG refuses a shell type in the signature of a SQL function (42P13), whether or not bodies are checked;
/// every other language gets a notice.
fn check_shell(b: &mut Binder<'_>, ty: Oid, dt: &DataType, lang: Oid, side: ShellSide, pos: Option<u32>) -> Result<()> {
    if !pgarbor_types::TypeEnv::type_info(b.env, ty).is_some_and(|t| t.is_shell()) {
        return Ok(());
    }
    let (verb, noun) = match side {
        ShellSide::Argument => ("accept", "argument"),
        ShellSide::Return => ("return", "return"),
    };
    let name = type_name_text(dt);
    if lang == LANG_SQL {
        return Err(def_error(format!("SQL function cannot {verb} shell type {name}"), pos));
    }
    let mut notice = PgError::notice(format!("{noun} type {name} is only a shell"));
    notice.sqlstate = SqlState::WRONG_OBJECT_TYPE;
    notice.position = pos;
    b.notice(notice);
    Ok(())
}

#[derive(Clone, Copy)]
enum ShellSide {
    Argument,
    Return,
}

/// The type of a parameter. PG prints an unknown parameter type unquoted, unlike a result type, and points at
/// it.
fn param_type(b: &mut Binder<'_>, dt: &DataType, pos: Option<u32>) -> Result<Oid> {
    // PG looks parameter types up with `LookupTypeName`, which accepts a shell type.
    lookup_data_type(b, dt, None).map(|r| r.id.oid).map_err(|mut e| {
        if e.sqlstate == SqlState::UNDEFINED_OBJECT && e.message.starts_with("type \"") {
            e.message = format!("type {} does not exist", type_name_text(dt));
        }
        // The relation and column of a `%TYPE` reference are looked up without a source position.
        let percent_type = matches!(e.sqlstate, SqlState::UNDEFINED_TABLE | SqlState::UNDEFINED_COLUMN);
        e.position = if percent_type { None } else { pos };
        e
    })
}

/// PG `TypeNameToString` for a name that is not a known type.
pub(super) fn type_name_text(dt: &DataType) -> String {
    match dt {
        DataType::Custom(name, _) => name
            .0
            .iter()
            .filter_map(|p| p.as_ident())
            .map(|id| if id.quote_style.is_some() { id.value.clone() } else { id.value.to_ascii_lowercase() })
            .collect::<Vec<_>>()
            .join("."),
        other => other.to_string(),
    }
}

fn mode_of(m: RoutineParamMode) -> ArgMode {
    match m {
        RoutineParamMode::Default | RoutineParamMode::In => ArgMode::In,
        RoutineParamMode::Out => ArgMode::Out,
        RoutineParamMode::InOut => ArgMode::InOut,
        RoutineParamMode::Variadic => ArgMode::Variadic,
    }
}

/// PG `interpret_function_parameter_list`. Returns the parameters and the result type implied by the output
/// parameters.
fn interpret_params(
    b: &mut Binder<'_>,
    written: &[(&RoutineParam, ArgMode)],
    is_procedure: bool,
    lang: Oid,
) -> Result<(Vec<Param>, Option<Oid>)> {
    let env = b.env;
    let mut out: Vec<Param> = Vec::with_capacity(written.len());
    let mut required = None;
    let (mut n_out, mut have_variadic, mut have_defaults) = (0usize, false, false);
    for &(p, mode) in written {
        let ty = param_type(b, &p.data_type, p.type_pos)?;
        check_shell(b, ty, &p.data_type, lang, ShellSide::Argument, p.type_pos)?;
        if p.setof {
            let what = if is_procedure { "procedures" } else { "functions" };
            return Err(def_error(format!("{what} cannot accept set arguments"), p.pos));
        }
        let name = p.name.as_ref().map(|id| b.ident(id)).unwrap_or_default();
        let mut param = Param { name, mode, ty, default: None };
        if param.is_input() && have_variadic {
            return Err(def_error("VARIADIC parameter must be the last input parameter", p.pos));
        }
        if !matches!(mode, ArgMode::In | ArgMode::Variadic) {
            if is_procedure {
                if have_variadic {
                    return Err(def_error("VARIADIC parameter must be the last parameter", p.pos));
                }
                // Procedures with output parameters always return a record.
                required = Some(oids::RECORD);
            } else if n_out == 0 {
                required = Some(ty);
            }
            n_out += 1;
        }
        if mode == ArgMode::Variadic {
            have_variadic = true;
            let any_array = matches!(ty, oids::ANY | oids::ANYARRAY | oids::ANYCOMPATIBLEARRAY);
            if !any_array && !is_array_type(env, ty) {
                return Err(def_error("VARIADIC parameter must be an array", p.pos));
            }
        }
        // Pure input and pure output parameters may share a name.
        let pure_in = |m: ArgMode| matches!(m, ArgMode::In | ArgMode::Variadic);
        let pure_out = |m: ArgMode| matches!(m, ArgMode::Out | ArgMode::Table);
        let clash = out.iter().any(|q| {
            q.name == param.name && !(pure_in(q.mode) && pure_out(mode)) && !(pure_out(q.mode) && pure_in(mode))
        });
        if !param.name.is_empty() && clash {
            return Err(def_error(format!("parameter name \"{}\" used more than once", param.name), p.pos));
        }
        if let Some(e) = &p.default {
            if !param.is_input() {
                return Err(def_error("only input parameters can have default values", p.pos));
            }
            let pos = b.pos(e);
            param.default = Some(with_empty_scope(b, |b| {
                // A name is looked up, and not found, where a column default refuses it (PG `transformColumnRef`).
                let bound = bind_expr(b, e, ExprCtx { columns_ok: true, ..ExprCtx::column_default() })?;
                let bound = default_for_parameter(b, bound, ty, pos)?;
                store_expr(b, &bound, None, &|_| None)
            })?);
            have_defaults = true;
        } else if have_defaults && param.is_input() {
            return Err(def_error("input parameters after one with a default value must also have defaults", p.pos));
        } else if have_defaults && is_procedure {
            return Err(def_error("procedure OUT parameters cannot appear after one with a default value", p.pos));
        }
        out.push(param);
    }
    if n_out > 1 {
        required = Some(oids::RECORD);
    }
    Ok((out, required))
}

/// The default of a parameter of type `ty`: assigned to that type, or for a polymorphic one kept as
/// written when the pseudo-type accepts it (PG `coerce_type`).
fn default_for_parameter(b: &mut Binder<'_>, bound: BoundExpr, ty: Oid, pos: Option<u32>) -> Result<BoundExpr> {
    if pgarbor_types::registry::is_polymorphic(ty)
        && (bound.ty.oid == oids::UNKNOWN
            || pgarbor_types::resolve::polymorphic::check_generic_type_consistency(b.env, &[bound.ty.oid], &[ty])?)
    {
        return Ok(bound);
    }
    coerce_to_specific(b, &BoundArg::new(bound, pos), TypeId::of(ty), "DEFAULT")
}

/// `(result type, returns a set, shell type to create first)`. The last is set when the result type is
/// undefined: the executor creates the shell and stores its OID in place of the 0 returned here.
fn result_type(
    b: &mut Binder<'_>,
    cr: &CreateRoutine,
    required: Option<Oid>,
    lang: Oid,
) -> Result<(Oid, bool, Option<QName>)> {
    match (&cr.returns, required) {
        (Some(RoutineReturns::Type { data_type, setof }), _) => {
            // PG `compute_return_type`.
            let ret = match lookup_data_type(b, data_type, None) {
                Ok(r) => r.id.oid,
                Err(e)
                    if required.is_none()
                        && matches!(lang, LANG_INTERNAL | LANG_C)
                        && is_undefined_type(&e)
                        && is_shell_candidate(data_type) =>
                {
                    return shell_return_type(b, data_type, *setof);
                }
                Err(mut e) => {
                    e.position = None;
                    return Err(e);
                }
            };
            check_shell(b, ret, data_type, lang, ShellSide::Return, None)?;
            match required {
                Some(req) if req != ret => Err(invalid_fn_def(format!(
                    "function result type must be {} because of OUT parameters",
                    b.type_name(TypeId::of(req))
                ))),
                _ => Ok((ret, *setof, None)),
            }
        }
        // One column gives its type, several a record; both were computed from the parameter list.
        (Some(RoutineReturns::Table(_)), Some(ty)) => Ok((ty, true, None)),
        (None, Some(ty)) => Ok((ty, false, None)),
        (None, None) if cr.is_procedure => Ok((oids::VOID, false, None)),
        (_, None) => Err(invalid_fn_def("function result type must be specified")),
    }
}

/// `type "x" does not exist` from a type lookup (not a missing schema).
fn is_undefined_type(e: &PgError) -> bool {
    e.sqlstate == SqlState::UNDEFINED_OBJECT && e.message.starts_with("type \"")
}

/// PG 18.7 `compute_return_type` makes a shell type only for a plain name: no `%TYPE`, no `[]`, no
/// type modifier. Any other undefined name keeps its `type "..." does not exist` error.
fn is_shell_candidate(dt: &DataType) -> bool {
    match dt {
        DataType::Custom(name, mods) => mods.is_empty() && pct_type_parts(name).is_none(),
        _ => false,
    }
}

/// PG `compute_return_type` for an undefined name in a C or internal function: a NOTICE and a shell type
/// to be created by the executor. Only a plain name gets here (see [`is_shell_candidate`]).
fn shell_return_type(b: &mut Binder<'_>, dt: &DataType, setof: bool) -> Result<(Oid, bool, Option<QName>)> {
    let Some(qn) = type_as_qname(b, dt) else {
        return Err(PgError::new(SqlState::UNDEFINED_OBJECT, format!("type \"{}\" does not exist", type_name_text(dt))));
    };
    let mut notice = PgError::notice(format!("type \"{}\" is not yet defined", type_name_text(dt)));
    notice.sqlstate = SqlState::UNDEFINED_OBJECT;
    notice.detail = Some("Creating a shell type definition.".to_string());
    b.notice(notice);
    Ok((0, setof, Some(qn)))
}

/// PG `check_valid_polymorphic_signature` (ProcedureCreate): a polymorphic result type needs an input
/// of a family that can deduce it. 42P13 `cannot determine result data type` with the PG DETAIL text.
fn check_polymorphic_result(ret: Oid, in_types: &[Oid]) -> Result<()> {
    match undetermined_result_detail(ret, in_types) {
        None => Ok(()),
        Some(detail) => {
            Err(PgError::new(INVALID_FUNCTION_DEFINITION, "cannot determine result data type").with_detail(detail))
        }
    }
}

/// PG `ProcedureCreate` checks for `CREATE OR REPLACE` of an existing routine with the same identity.
fn check_replace(env: &CatalogEnv, old: &Function, new: &Function) -> Result<()> {
    let name = &new.name;
    if old.kind != new.kind {
        let detail = match old.kind {
            FuncKind::Aggregate => format!("\"{name}\" is an aggregate function."),
            FuncKind::Procedure => format!("\"{name}\" is a procedure."),
            FuncKind::Window => format!("\"{name}\" is a window function."),
            FuncKind::Function => format!("\"{name}\" is a function."),
        };
        return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, "cannot change routine kind").with_detail(detail));
    }
    let drop_word = if new.kind == FuncKind::Procedure { "PROCEDURE" } else { "FUNCTION" };
    let hint = format!("Use DROP {drop_word} {} first.", pgarbor_catalog::ddl::function::format_signature(env, new.namespace, name, &new.in_arg_types(), false)?);
    let fail = |msg: String| Err(invalid_fn_def(msg).with_hint(hint.clone()));
    if old.ret != new.ret || old.retset != new.retset {
        return fail(if new.kind == FuncKind::Procedure {
            "cannot change whether a procedure has output parameters".to_string()
        } else {
            "cannot change return type of existing function".to_string()
        });
    }
    if new.ret == oids::RECORD && output_row(&old.args) != output_row(&new.args) {
        let e = invalid_fn_def("cannot change return type of existing function")
            .with_detail("Row type defined by OUT parameters is different.");
        return Err(e.with_hint(hint));
    }
    let is_input = |a: &&FuncArg| matches!(a.mode, ArgMode::In | ArgMode::InOut | ArgMode::Variadic);
    for (o, n) in old.args.iter().filter(is_input).zip(new.args.iter().filter(is_input)) {
        if !o.name.is_empty() && o.name != n.name {
            return fail(format!("cannot change name of input parameter \"{}\"", o.name));
        }
    }
    if old.n_defaults() > new.n_defaults() {
        return fail("cannot remove parameter defaults from existing function".to_string());
    }
    Ok(())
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

/// The environment a string body is checked in when the routine has its own `search_path` or string
/// settings: PG `ProcedureCreate` runs the validator with the SET clauses in effect, unless
/// `check_function_bodies` is off. A SQL-standard body is analyzed before that, with the session's
/// settings, and `FROM CURRENT` / `RESET` leave the session's in effect.
fn body_env(env: &CatalogEnv, config: &[ConfigChange], standard_body: bool) -> Result<Option<CatalogEnv>> {
    if standard_body || !env.check_function_bodies() {
        return Ok(None);
    }
    let set = |wanted: &str| {
        let mut values = None;
        for change in config {
            match change {
                ConfigChange::Set { name, values: v } if name.eq_ignore_ascii_case(wanted) => values = Some(v),
                ConfigChange::FromCurrent { name } | ConfigChange::Reset { name } if name.eq_ignore_ascii_case(wanted) => {
                    values = None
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
fn validate_in(b: &mut Binder<'_>, env: &CatalogEnv, f: &Function, lang: &Language, source: Option<&BodySource>) -> Result<()> {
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
            let written = match &form { RoutineBody::Return(s) => std::slice::from_ref(s), RoutineBody::Atomic(s) => s.as_slice() };
            let analyzed = written.iter().map(|w| bind_body_statement(&mut b, f, &w.to_raw(&rsrc), false)).collect::<Result<Vec<_>>>()?;
            validate_sql(&mut b, f, None, Some(analyzed))
        })
    } else { validate_sql(&mut b, f, Some(&BodySource { text: f.body.clone(), first: None, quoted: false }), None) };
    res.map(|()| b.notices).map_err(|e| if e.context.is_none() { e.with_context_line(format!("SQL function \"{}\"", f.name)) } else { e })
}

/// What `pg_language.lanvalidator` names. PostgreSQL calls that function whatever the handler is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Validator {
    Internal,
    C,
    Sql,
    PlPgSql,
    /// A function made with CREATE FUNCTION in a language PGArbor runs.
    User,
}

impl Validator {
    fn of(env: &CatalogEnv, validator: Oid) -> Validator {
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
fn validate(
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
pub(super) fn bind_called_statement(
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
        RoutineBody::Return(stmt) => (false, std::slice::from_ref(stmt)),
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
fn standard_body(b: &mut Binder<'_>, f: &mut Function, body: &RoutineBody) -> Result<Vec<BoundStatement>> {
    if f.in_arg_types().iter().any(|t| is_polymorphic(*t)) {
        return Err(invalid_fn_def("SQL function with unquoted function body cannot have polymorphic arguments"));
    }
    let (atomic, written) = match body {
        RoutineBody::Return(stmt) => (false, std::slice::from_ref(stmt)),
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
            table_layout: None,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::binder::context::BindSession;
    use pgarbor_common::Severity;
    use pgarbor_types::context::IoConfig;

    fn bind_sql(sql: &str) -> crate::binder::BindOutput {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
        let ctx = BindContext {
            env: &env,
            session: BindSession { database: "postgres".to_string() },
            io_config: IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        let raw = crate::parse_one(sql).expect("parses");
        crate::bind(&raw, &ctx).expect("binds")
    }

    #[test]
    fn create_function_set_time_zone_interval_warns_and_clamps() {
        let out = bind_sql(
            "CREATE FUNCTION public.f_tz_test() RETURNS int LANGUAGE sql SET TIME ZONE INTERVAL(40000) '01:00' AS 'SELECT 1'",
        );
        let BoundStatement::CreateFunction(cf) = out.statement else {
            panic!("expected CreateFunction");
        };
        assert_eq!(
            cf.config,
            vec![ConfigChange::Set { name: "timezone".into(), values: vec!["INTERVAL '01:00:00'".into()] }]
        );
        assert_eq!(out.notices.len(), 1);
        assert_eq!(out.notices[0].severity, Severity::Warning);
        assert_eq!(out.notices[0].sqlstate, SqlState::INVALID_PARAMETER_VALUE);
        assert_eq!(out.notices[0].message, "INTERVAL(40000) precision reduced to maximum allowed, 6");

        let ok = bind_sql(
            "CREATE FUNCTION public.f_tz_ok() RETURNS int LANGUAGE sql SET TIME ZONE INTERVAL(6) '01:00' AS 'SELECT 1'",
        );
        assert!(ok.notices.is_empty());

        let commented = bind_sql(
            "CREATE FUNCTION public.f_tz_c() RETURNS int LANGUAGE sql SET /*c*/ TIME ZONE INTERVAL ( 9 ) '01:00' AS 'SELECT 1'",
        );
        assert_eq!(commented.notices.len(), 1);
        assert_eq!(commented.notices[0].severity, Severity::Warning);
        assert_eq!(commented.notices[0].sqlstate, SqlState::INVALID_PARAMETER_VALUE);
        assert_eq!(commented.notices[0].message, "INTERVAL(9) precision reduced to maximum allowed, 6");

        let body_text = bind_sql(
            "CREATE FUNCTION public.f_tz_body() RETURNS text LANGUAGE sql SET TIME ZONE 'UTC' AS $$SELECT 'SET TIME ZONE INTERVAL(40000) ''01:00'''$$",
        );
        assert!(body_text.notices.is_empty());
    }
}
