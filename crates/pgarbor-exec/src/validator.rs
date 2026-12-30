//! Language validator functions (PG `pg_proc.c:830-1040`, `pl_handler.c:450-550`):
//! `fmgr_internal_validator`, `fmgr_c_validator`, `fmgr_sql_validator`, `plpgsql_validator`.

use pgarbor_catalog::model::Function;
use pgarbor_common::{Oid, PgError, Result, Severity, SqlState};
use pgarbor_sql::plpgsql::{compile_body, Compile, PlParseError, Routine};
use pgarbor_types::catalog_data::BuiltinProc;
use pgarbor_types::context::TypeEnv;
use pgarbor_types::{oids, Datum};

use crate::context::ExecContext;
use crate::runtime::Executor;

const INVALID_FUNCTION_DEFINITION: SqlState = SqlState(*b"42P13");

/// Dispatch a built-in language validator after `CheckFunctionValidatorAccess`.
pub(crate) fn call(ex: &mut Executor, proc: &BuiltinProc, args: &[Datum]) -> Result<Datum> {
    let Some(Datum::Oid(oid)) = args.first() else {
        return Err(PgError::internal("unexpected type for argument 1 of executor function"));
    };
    let snap = ex.cx.se.env.snapshot();
    let user = snap.function(*oid).cloned();
    let language = match &user {
        Some(f) => f.language,
        None => match pgarbor_types::catalog_data::builtin_proc(*oid) {
            Some(bp) => bp.lang,
            None => {
                return Err(PgError::new(
                    SqlState::UNDEFINED_FUNCTION,
                    format!("function with OID {oid} does not exist"),
                ));
            }
        },
    };
    let lang = snap
        .language(language)
        .ok_or_else(|| PgError::internal(format!("cache lookup failed for language {language}")))?;
    if lang.validator != proc.oid {
        return Err(PgError::new(
            SqlState::INSUFFICIENT_PRIVILEGE,
            format!(
                "language validation function {} called for language {} instead of {}",
                proc.oid, language, lang.validator
            ),
        ));
    }
    // Built-in routines are executable by PUBLIC; a user routine needs EXECUTE on it.
    if let Some(f) = &user {
        crate::perm::require_call(ex.cx, f)?;
    }
    let bodies_on = ex
        .cx
        .se
        .guc
        .get("check_function_bodies")
        .is_none_or(|v| !matches!(v.to_ascii_lowercase().as_str(), "off" | "false" | "0" | "no" | "f" | "n" | "of"));

    let Some(f) = user.as_ref() else {
        return Ok(Datum::Null);
    };

    match proc.prosrc {
        "fmgr_internal_validator" => validate_internal(f),
        "fmgr_c_validator" => validate_c(f),
        "fmgr_sql_validator" => validate_sql(ex.cx, f, bodies_on),
        "plpgsql_validator" => validate_plpgsql(ex.cx, f, bodies_on),
        other => Err(PgError::internal(format!("unknown language validator {other}"))),
    }
}

/// `fmgr_internal_validator`: runs even when `check_function_bodies = off`.
fn validate_internal(f: &Function) -> Result<Datum> {
    if !pgarbor_types::catalog_data::PROCS.iter().any(|p| !p.prosrc.is_empty() && p.prosrc == f.body) {
        return Err(PgError::new(
            SqlState::UNDEFINED_FUNCTION,
            format!("there is no built-in function named \"{}\"", f.body),
        ));
    }
    Ok(Datum::Null)
}

/// `fmgr_c_validator`: runs even when `check_function_bodies = off`.
fn validate_c(f: &Function) -> Result<Datum> {
    match &f.probin {
        Some(file) => match pgarbor_catalog::native::bundled(file) {
            Some(symbols) if !symbols.contains(&f.body.as_str()) => Err(PgError::new(
                SqlState::UNDEFINED_FUNCTION,
                format!("could not find function \"{}\" in file \"{file}\"", f.body),
            )),
            Some(_) => Ok(Datum::Null),
            None => {
                crate::native::function(file, &f.body)?;
                Ok(Datum::Null)
            }
        },
        None => Err(PgError::unimplemented("SQL-37", "C language functions")),
    }
}

/// `fmgr_sql_validator`: pseudotype checks run unconditionally; body checks only when `bodies_on`.
/// Runs under the caller's GUCs (PG 18.7 `ProcedureCreate` applies `proconfig`, not the validator).
fn validate_sql(cx: &mut ExecContext, f: &Function, bodies_on: bool) -> Result<Datum> {
    let lex = crate::spi::lexing(cx);
    let env = cx
        .se
        .env
        .clone()
        .with_check_function_bodies(bodies_on)
        .with_standard_strings(lex.standard_conforming_strings)
        .with_escape_string_warning(lex.escape_string_warning);
    let ctx = crate::spi::bind_context(cx, &env, &[], crate::spi::transform_null_equals(cx));
    for notice in pgarbor_sql::binder::routine::validate_stored_sql_function(&ctx, f, bodies_on)? {
        cx.se.notice(notice);
    }
    Ok(Datum::Null)
}

/// `plpgsql_validator`: shell/pseudotype checks run unconditionally; body compilation and trigger
/// declared-arg checks run when `bodies_on` (matching PG 18.7 `pl_handler.c`).
/// Runs under the caller's GUCs (PG 18.7 `ProcedureCreate` applies `proconfig`, not the validator).
fn validate_plpgsql(cx: &mut ExecContext, f: &Function, bodies_on: bool) -> Result<Datum> {
    let is_pseudo = |oid: Oid| -> bool {
        cx.se.env.type_info(oid).is_some_and(|t| t.is_shell() || t.typtype == b'p')
    };
    let type_name = |oid: Oid| -> String {
        pgarbor_types::names::format_type(&cx.se.env, oid, -1).unwrap_or_else(|_| oid.to_string())
    };
    if !matches!(f.ret, oids::TRIGGER | oids::EVENT_TRIGGER | oids::RECORD | oids::VOID)
        && !pgarbor_types::registry::is_polymorphic(f.ret)
        && is_pseudo(f.ret)
    {
        return Err(PgError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            format!("PL/pgSQL functions cannot return type {}", type_name(f.ret)),
        ));
    }
    for arg in &f.args {
        if !matches!(arg.type_oid, oids::RECORD | oids::RECORD_ARRAY)
            && !pgarbor_types::registry::is_polymorphic(arg.type_oid)
            && is_pseudo(arg.type_oid)
        {
            return Err(PgError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                format!("PL/pgSQL functions cannot accept type {}", type_name(arg.type_oid)),
            ));
        }
    }
    if !bodies_on {
        return Ok(Datum::Null);
    }
    if f.ret == oids::TRIGGER && !f.in_arg_types().is_empty() {
        return Err(PgError::new(
            INVALID_FUNCTION_DEFINITION,
            "trigger functions cannot have declared arguments",
        )
        .with_hint("The arguments of the trigger can be accessed through TG_NARGS and TG_ARGV instead.")
        .with_context_line(format!("compilation of PL/pgSQL function \"{}\" near line 1", f.name)));
    }
    if f.ret == oids::EVENT_TRIGGER && !f.in_arg_types().is_empty() {
        return Err(PgError::new(
            INVALID_FUNCTION_DEFINITION,
            "event trigger functions cannot have declared arguments",
        )
        .with_context_line(format!("compilation of PL/pgSQL function \"{}\" near line 1", f.name)));
    }
    crate::plpgsql::load_library(cx);
    let lex = crate::spi::lexing(cx);
    let env = cx
        .se
        .env
        .clone()
        .with_standard_strings(lex.standard_conforming_strings)
        .with_escape_string_warning(lex.escape_string_warning);
    let routine = Routine::validated(f);
    let warning = |w: PlParseError, cx: &ExecContext| {
        cx.se.notice(w.report(&f.body, &routine.name, None).with_severity(Severity::Warning));
    };
    match compile_body(&f.body, &Compile { env: &env, routine: &routine, check_syntax: true }) {
        Ok(compiled) => {
            for w in compiled.warnings {
                warning(w, cx);
            }
            Ok(Datum::Null)
        }
        Err(mut e) => {
            for w in std::mem::take(&mut e.earlier) {
                warning(w, cx);
            }
            Err(e.report(&f.body, &routine.name, None))
        }
    }
}
