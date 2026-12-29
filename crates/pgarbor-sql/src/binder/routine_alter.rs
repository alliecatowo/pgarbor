//! ALTER FUNCTION / PROCEDURE / ROUTINE (functioncmds.c `AlterFunction`, alter.c) and the lookup of an
//! existing routine by name and argument types that every command on routines shares (parse_func.c
//! `LookupFuncWithArgs`).
use pgarbor_catalog::ddl::function::FunctionChanges;
use pgarbor_catalog::errors;
use pgarbor_catalog::model::{FuncKind, ObjectAddress};
use pgarbor_catalog::ownership::Written;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::catalog_data::ProcKind;
use pgarbor_types::TypeId;

use super::context::Binder;
use super::ddl_alter_other::ident_role;
use super::rights::require_owner;
use super::routine::{require_leakproof_right, Attributes};
use super::types::lookup_data_type;
use crate::extra_stmt::{AlterRoutine, AlterRoutineAction, RoutineKind, RoutineOption, RoutineParam, RoutineParamMode};
use crate::ir::{AlterAction, BoundStatement};
use crate::names::QualName;

/// The keyword of a command on `kind`, in lower case.
pub(super) fn kind_word(kind: RoutineKind) -> &'static str {
    match kind {
        RoutineKind::Function => "function",
        RoutineKind::Procedure => "procedure",
        RoutineKind::Routine => "routine",
    }
}

/// Why no single routine matched.
enum Lookup {
    Found(Oid),
    NotFound,
    Ambiguous,
}

/// Argument types of a routine as `proallargtypes` lists them (outputs included).
fn all_arg_types(b: &Binder<'_>, oid: Oid) -> Vec<Oid> {
    if let Some(f) = b.env.snapshot().function(oid) {
        return f.args.iter().map(|a| a.type_oid).collect();
    }
    match pgarbor_types::catalog_data::builtin_proc(oid) {
        Some(p) if !p.all_arg_types.is_empty() => p.all_arg_types.to_vec(),
        Some(p) => p.arg_types.to_vec(),
        None => Vec::new(),
    }
}

/// PG `LookupFuncNameInternal`: candidates of the wrong kind are skipped.
fn lookup_name(
    b: &Binder<'_>,
    kind: RoutineKind,
    name: &QualName,
    args: Option<&[Oid]>,
    with_outputs: bool,
) -> Result<Lookup> {
    let mut found = Lookup::NotFound;
    for c in b.env.function_candidates(name.schema.as_deref(), &name.name)? {
        let is_procedure = matches!(c.kind, ProcKind::Procedure);
        let kind_ok = match kind {
            RoutineKind::Function => !is_procedure,
            RoutineKind::Procedure => is_procedure,
            RoutineKind::Routine => true,
        };
        let args_ok = match args {
            None => true,
            Some(want) if with_outputs => all_arg_types(b, c.oid) == want,
            Some(want) => c.arg_types == want,
        };
        if kind_ok && args_ok {
            match found {
                Lookup::NotFound => found = Lookup::Found(c.oid),
                Lookup::Found(_) | Lookup::Ambiguous => return Ok(Lookup::Ambiguous),
            }
        }
    }
    Ok(found)
}

/// A routine named by a command: its OID.
pub(super) struct NamedRoutine {
    pub oid: Oid,
}

/// PG `LookupFuncWithArgs`. `args` is `None` when no argument list was written.
///
/// An argument list finds a routine of any kind by its input types, so that a routine of the wrong kind is
/// reported as such. For PROCEDURE and ROUTINE a list without mode words may also name every argument,
/// outputs included (the SQL standard's reading).
pub(super) fn lookup_routine(
    b: &mut Binder<'_>,
    kind: RoutineKind,
    name: &QualName,
    args: Option<&[RoutineParam]>,
) -> Result<NamedRoutine> {
    let word = kind_word(kind);
    let mut types: Vec<Oid> = Vec::new();
    // PG `LookupFuncWithArgs` finds shell types: a type's own I/O functions name it before it exists.
    for a in args.unwrap_or(&[]).iter().filter(|a| a.mode != RoutineParamMode::Out) {
        let ty = lookup_data_type(b, &a.data_type, None).map_err(|mut e| {
            e.position = None;
            e
        })?;
        types.push(ty.id.oid);
    }
    let mut found = match args {
        None => lookup_name(b, kind, name, None, false)?,
        Some(_) => lookup_name(b, RoutineKind::Routine, name, Some(&types), false)?,
    };
    let unmarked = args.is_some_and(|a| !a.is_empty() && a.iter().all(|a| a.mode == RoutineParamMode::Default));
    if kind != RoutineKind::Function && unmarked && !matches!(found, Lookup::Ambiguous) {
        found = match (found, lookup_name(b, kind, name, Some(&types), true)?) {
            (Lookup::Found(a), Lookup::Found(p)) if a != p => Lookup::Ambiguous,
            (first, Lookup::NotFound) => first,
            (_, second) => second,
        };
    }
    let shown: Vec<String> = types.iter().map(|t| b.type_name(TypeId::of(*t))).collect();
    let signature = format!("{}({})", name.display(), shown.join(", "));
    let oid = match found {
        Lookup::Found(oid) => oid,
        Lookup::Ambiguous => {
            let e = PgError::new(
                SqlState::AMBIGUOUS_FUNCTION,
                format!("{word} name \"{}\" is not unique", name.display()),
            );
            return Err(if args.is_none() {
                e.with_hint(format!("Specify the argument list to select the {word} unambiguously."))
            } else {
                e
            });
        }
        // PG has no separate wording for ROUTINE here.
        Lookup::NotFound => {
            let word = if kind == RoutineKind::Procedure { "procedure" } else { "function" };
            return Err(match args {
                None => errors::no_function_named(word, &name.display()),
                Some(_) => {
                    PgError::new(SqlState::UNDEFINED_FUNCTION, format!("{word} {signature} does not exist"))
                }
            });
        }
    };
    let is_procedure = match b.env.snapshot().function(oid) {
        Some(f) => f.kind == FuncKind::Procedure,
        None => pgarbor_types::catalog_data::builtin_proc(oid).is_some_and(|p| matches!(p.kind, ProcKind::Procedure)),
    };
    match kind {
        RoutineKind::Function if is_procedure => Err(errors::wrong_routine_kind(&signature, word)),
        RoutineKind::Procedure if !is_procedure => Err(errors::wrong_routine_kind(&signature, word)),
        _ => Ok(NamedRoutine { oid }),
    }
}

/// Bind `ALTER FUNCTION | PROCEDURE | ROUTINE`. The completion tag follows the written keyword.
pub fn bind_alter_routine(b: &mut Binder<'_>, ar: &AlterRoutine) -> Result<BoundStatement> {
    let name = b.qual(&ar.name)?;
    // PG resolves the new owner before it looks the routine up, so a missing role is reported first.
    let owner_first = match &ar.action {
        AlterRoutineAction::OwnerTo(role) => Some(ident_role(b, role)?),
        _ => None,
    };
    let func = lookup_routine(b, ar.kind, &name, ar.args.as_deref())?.oid;
    if matches!(ar.action, AlterRoutineAction::Options(_) | AlterRoutineAction::DependsOnExtension { .. }) {
        let written = Written { word: Some(kind_word(ar.kind)), name: &name.display() };
        require_owner(b, &ObjectAddress::proc(func), Some(written))?;
    }
    let action = match &ar.action {
        AlterRoutineAction::Options(options) => attributes(b, func, &name, options)?,
        AlterRoutineAction::RenameTo(new_name) => {
            AlterAction::RenameFunction { func: user_routine(b, func)?, new_name: b.ident(new_name) }
        }
        AlterRoutineAction::OwnerTo(_) => {
            let Some(new_owner) = owner_first else {
                return Err(PgError::internal("ALTER ROUTINE OWNER TO without its resolved owner"));
            };
            AlterAction::FunctionOwner { func: user_routine(b, func)?, new_owner }
        }
        AlterRoutineAction::SetSchema(schema) => {
            let schema = b.ident(schema);
            let new_schema = b.env.explicit_namespace_oid(&schema)?;
            AlterAction::SetFunctionSchema { func: user_routine(b, func)?, new_schema }
        }
        AlterRoutineAction::DependsOnExtension { extension, remove } => {
            let name = b.ident(extension);
            let extension = b.env.extension_oid(&name).ok_or_else(|| {
                PgError::new(SqlState::UNDEFINED_OBJECT, format!("extension \"{name}\" does not exist"))
            })?;
            AlterAction::FunctionExtension { func: user_routine(b, func)?, extension, remove: *remove }
        }
    };
    let tag = match ar.kind {
        RoutineKind::Function => return Ok(BoundStatement::Alter(Box::new(action))),
        RoutineKind::Procedure => "ALTER PROCEDURE",
        RoutineKind::Routine => "ALTER ROUTINE",
    };
    Ok(BoundStatement::Alter(Box::new(AlterAction::Routine { tag, inner: Box::new(action) })))
}

/// Built-in routines have no catalog row that could change.
fn user_routine(b: &Binder<'_>, oid: Oid) -> Result<Oid> {
    match b.env.snapshot().function(oid) {
        // The catalog asks for ownership after the rights of the action (PG `AlterObjectNamespace_internal`).
        Some(_) => Ok(oid),
        None => {
            require_owner(b, &ObjectAddress::proc(oid), None)?;
            Err(PgError::unimplemented("SQL-34", "ALTER of a built-in routine"))
        }
    }
}

/// `AlterFunction`: the attribute list.
fn attributes(b: &mut Binder<'_>, func: Oid, name: &QualName, options: &[RoutineOption]) -> Result<AlterAction> {
    let func = user_routine(b, func)?;
    let (kind, retset) = match b.env.snapshot().function(func) {
        Some(f) => (f.kind, f.retset),
        None => return Err(errors::cache_lookup_failed("function", func)),
    };
    if kind == FuncKind::Aggregate {
        return Err(PgError::new(
            SqlState::WRONG_OBJECT_TYPE,
            format!("\"{}\" is an aggregate function", name.display()),
        ));
    }
    let attrs = Attributes::collect(options, kind == FuncKind::Procedure)?;
    if attrs.leakproof == Some(true) {
        require_leakproof_right(b)?;
    }
    let (cost, rows) = attrs.estimates()?;
    if rows.is_some() && !retset {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            "ROWS is not applicable when function does not return a set",
        ));
    }
    let support = attrs.support_function(b)?;
    let changes = FunctionChanges {
        volatility: attrs.volatility,
        strict: attrs.strict,
        security_definer: attrs.security_definer,
        leakproof: attrs.leakproof,
        parallel: attrs.parallel_code(b)?,
        cost,
        rows,
        support,
        ..FunctionChanges::default()
    };
    let config = attrs.config()?;
    for s in &attrs.settings {
        super::routine::emit_setting_warnings(b, s);
    }
    Ok(AlterAction::FunctionAttrs { func, changes, config })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::binder::context::{BindContext, BindSession};
    use crate::ir::ConfigChange;
    use pgarbor_common::Severity;
    use pgarbor_types::context::IoConfig;

    #[test]
    fn alter_function_set_time_zone_interval_warns_and_clamps() {
        let (mut kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
        let create = crate::parse_one("CREATE FUNCTION public.f_alt_tz() RETURNS int LANGUAGE sql AS 'SELECT 1'")
            .expect("parses");
        let ctx = BindContext {
            env: &env,
            session: BindSession { database: "postgres".to_string() },
            io_config: IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        let BoundStatement::CreateFunction(cf) = crate::bind(&create, &ctx).expect("binds").statement else {
            panic!("expected CreateFunction");
        };
        let (_, env2) = pgarbor_catalog::testing::run(&mut kv, &env, |t| {
            t.create_function(&cf.function, cf.or_replace)?;
            Ok(())
        })
        .expect("creates function");
        let ctx2 = BindContext {
            env: &env2,
            session: BindSession { database: "postgres".to_string() },
            io_config: IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        let raw = crate::parse_one("ALTER FUNCTION public.f_alt_tz() SET TIME ZONE INTERVAL(40000) '01:00'")
            .expect("parses");
        let out = crate::bind(&raw, &ctx2).expect("binds");
        assert_eq!(out.notices.len(), 1);
        assert_eq!(out.notices[0].severity, Severity::Warning);
        assert_eq!(out.notices[0].sqlstate, SqlState::INVALID_PARAMETER_VALUE);
        assert_eq!(out.notices[0].message, "INTERVAL(40000) precision reduced to maximum allowed, 6");
        let BoundStatement::Alter(act) = out.statement else {
            panic!("expected Alter");
        };
        let AlterAction::FunctionAttrs { config, .. } = *act else {
            panic!("expected FunctionAttrs");
        };
        assert_eq!(
            config,
            vec![ConfigChange::Set { name: "timezone".into(), values: vec!["INTERVAL '01:00:00'".into()] }]
        );
    }
}
