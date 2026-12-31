//! Parameter list, result type, polymorphic signature, and CREATE OR REPLACE checks for routines.
use pgarbor_catalog::ddl::ext_spec::QName;
use pgarbor_catalog::ddl::function::output_row;
use pgarbor_catalog::model::{ArgMode, FuncArg, FuncKind, Function};
use pgarbor_catalog::{CatalogEnv, StoredExpr};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::oids;
use pgarbor_types::registry::is_array_type;
use pgarbor_types::resolve::polymorphic::undetermined_result_detail;
use pgarbor_types::TypeId;
use sqlparser::ast::DataType;

use super::super::coerce::coerce_to_specific;
use super::super::context::{Binder, BoundArg, ExprCtx};
use super::super::ddl_ext::type_as_qname;
use super::super::ddl_function::{invalid_fn_def, with_empty_scope, INVALID_FUNCTION_DEFINITION};
use super::super::expr::bind_expr;
use super::super::stored::store_expr;
use super::super::types::{lookup_data_type, pct_type_parts};
use super::{LANG_C, LANG_INTERNAL, LANG_SQL};
use crate::extra_stmt::{CreateRoutine, RoutineParam, RoutineParamMode, RoutineReturns};
use crate::ir::BoundExpr;

/// One declared parameter, or a `RETURNS TABLE` column.
pub(super) struct Param {
    /// Empty when unnamed.
    pub(super) name: String,
    pub(super) mode: ArgMode,
    pub(super) ty: Oid,
    pub(super) default: Option<StoredExpr>,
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

pub(super) fn mode_of(m: RoutineParamMode) -> ArgMode {
    match m {
        RoutineParamMode::Default | RoutineParamMode::In => ArgMode::In,
        RoutineParamMode::Out => ArgMode::Out,
        RoutineParamMode::InOut => ArgMode::InOut,
        RoutineParamMode::Variadic => ArgMode::Variadic,
    }
}

/// PG `interpret_function_parameter_list`. Returns the parameters and the result type implied by the output
/// parameters.
pub(super) fn interpret_params(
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
pub(super) fn result_type(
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
                        && is_shell_candidate(b, data_type) =>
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
fn is_shell_candidate(b: &Binder, dt: &DataType) -> bool {
    match dt {
        DataType::Custom(name, mods) => mods.is_empty() && pct_type_parts(b, name).is_none(),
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
pub(super) fn check_polymorphic_result(ret: Oid, in_types: &[Oid]) -> Result<()> {
    match undetermined_result_detail(ret, in_types) {
        None => Ok(()),
        Some(detail) => {
            Err(PgError::new(INVALID_FUNCTION_DEFINITION, "cannot determine result data type").with_detail(detail))
        }
    }
}

/// PG `ProcedureCreate` checks for `CREATE OR REPLACE` of an existing routine with the same identity.
pub(super) fn check_replace(env: &CatalogEnv, old: &Function, new: &Function) -> Result<()> {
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
