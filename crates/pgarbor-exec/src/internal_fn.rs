//! `LANGUAGE internal` user functions (lease EXE-06): `prosrc` names a builtin C symbol and the call
//! runs that builtin.
//!
//! PostgreSQL hands the arguments to the C function without looking at the declared signature, so
//! a wrong declaration reads memory as the wrong type. PGArbor runs a symbol only when the declared
//! signature fits a builtin that has it (the same types, `text`/`varchar` interchanged, a domain
//! argument over the type, or a concrete type for a polymorphic one); anything else is 0A000. A builtin that
//! returns `void` leaves a zero word, so a declared result that is passed by value reads as zero.

use std::cell::RefCell;

use pgarbor_catalog::ddl::ext_spec::QName;
use pgarbor_catalog::model::{ArgMode, Function};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::catalog_data::{self, BuiltinProc, ProcKind};
use pgarbor_types::context::TypeEnv;
use pgarbor_types::contrib;
use pgarbor_types::func::{self, FuncImpl};
use pgarbor_types::registry::{base_type, element_type_of};
use pgarbor_types::text::collate::with_collation;
use pgarbor_types::{oids, Datum, TypeId};

use crate::context::ExecContext;
use crate::eval_call::with_collated_ctx;
use crate::plfunc::CallOutput;
use crate::runtime::{Executor, Runtime};
use crate::session_fns;
use crate::spi;

const ANY: Oid = 2276;
const ANYARRAY: Oid = 2277;
const ANYELEMENT: Oid = 2283;
const ANYNONARRAY: Oid = 2776;
const ANYENUM: Oid = 3500;
const ANYRANGE: Oid = 3831;
const ANYMULTIRANGE: Oid = 4537;
const ANYCOMPATIBLE: Oid = 5077;
const ANYCOMPATIBLEARRAY: Oid = 5078;
const ANYCOMPATIBLENONARRAY: Oid = 5079;

/// The concrete type each polymorphic family has been bound to by the declared arguments.
#[derive(Default)]
struct Polymorphs {
    element: Option<Oid>,
    compatible: Option<Oid>,
    range: Option<Oid>,
    multirange: Option<Oid>,
}

fn bind(slot: &mut Option<Oid>, ty: Oid) -> bool {
    *slot.get_or_insert(ty) == ty
}

impl Polymorphs {
    /// Whether the declared type `ty` can stand where the builtin has `builtin`.
    fn fits(&mut self, env: &dyn TypeEnv, ty: Oid, builtin: Oid) -> bool {
        let typtype = |t: Oid| env.type_info(t).map(|i| i.typtype);
        let element = element_type_of(env, ty);
        match builtin {
            _ if ty == builtin => true,
            oids::TEXT => ty == oids::VARCHAR || physical(env, ty) == oids::TEXT,
            oids::VARCHAR => ty == oids::TEXT,
            oids::RECORD => typtype(ty) == Some(b'c'),
            ANYELEMENT => typtype(ty) != Some(b'p') && bind(&mut self.element, ty),
            ANYNONARRAY => element.is_none() && typtype(ty) != Some(b'p') && bind(&mut self.element, ty),
            ANYENUM => typtype(ty) == Some(b'e') && bind(&mut self.element, ty),
            ANYARRAY => element.is_some_and(|e| bind(&mut self.element, e)),
            ANYCOMPATIBLE => typtype(ty) != Some(b'p') && bind(&mut self.compatible, ty),
            ANYCOMPATIBLENONARRAY => {
                element.is_none() && typtype(ty) != Some(b'p') && bind(&mut self.compatible, ty)
            }
            ANYCOMPATIBLEARRAY => element.is_some_and(|e| bind(&mut self.compatible, e)),
            // A range's subtype is not tied to an element argument here, so the two do not mix.
            ANYRANGE => typtype(ty) == Some(b'r') && self.element.is_none() && bind(&mut self.range, ty),
            ANYMULTIRANGE => typtype(ty) == Some(b'm') && self.element.is_none() && bind(&mut self.multirange, ty),
            // A user base type over a builtin's I/O has that builtin's values, so the builtin takes it.
            _ if physical(env, ty) == builtin => true,
            _ => false,
        }
    }

    /// Whether the declared result `ty` is what the builtin returns for the bound arguments.
    fn result_fits(&self, env: &dyn TypeEnv, ty: Oid, builtin: Oid) -> bool {
        match builtin {
            ANYELEMENT | ANYNONARRAY | ANYENUM => self.element == Some(ty),
            ANYARRAY => self.element.is_some() && element_type_of(env, ty) == self.element,
            ANYCOMPATIBLE | ANYCOMPATIBLENONARRAY => self.compatible == Some(ty),
            ANYCOMPATIBLEARRAY => self.compatible.is_some() && element_type_of(env, ty) == self.compatible,
            ANYRANGE => self.range == Some(ty),
            ANYMULTIRANGE => self.multirange == Some(ty),
            oids::TEXT => ty == oids::VARCHAR || physical(env, ty) == oids::TEXT,
            oids::VARCHAR => ty == oids::VARCHAR || ty == oids::TEXT,
            oids::VOID => ty == oids::VOID || zero(ty).is_some(),
            _ => ty == builtin || physical(env, ty) == builtin,
        }
    }
}

/// The value of a type passed by value whose word is zero.
fn zero(ty: Oid) -> Option<Datum> {
    Some(match ty {
        oids::BOOL => Datum::Bool(false),
        oids::INT2 => Datum::Int2(0),
        oids::INT4 => Datum::Int4(0),
        oids::INT8 => Datum::Int8(0),
        oids::OID => Datum::Oid(0),
        oids::FLOAT4 => Datum::Float4(0.0),
        oids::FLOAT8 => Datum::Float8(0.0),
        _ => return None,
    })
}

/// Whether a constructor of the range or multirange type `ret` may take `inputs`, where `builtin`
/// is the parameter list of one builtin type's constructor with the same symbol.
fn constructs(env: &dyn TypeEnv, ret: Oid, inputs: &[Oid], builtin: &[Oid]) -> bool {
    if let Some(range) = env.range_info(ret) {
        // (subtype, subtype [, text flags])
        return inputs.len() >= 2
            && inputs[..2].iter().all(|&ty| ty == range.subtype)
            && inputs[2..].iter().zip(&builtin[2..]).all(|(a, b)| a == b);
    }
    let Some(range) = env.range_of_multirange(ret) else { return false };
    inputs.iter().all(|&ty| ty == range || element_type_of(env, ty) == Some(range))
}

/// Whether `f` declares a signature under which the builtin `p` can run.
fn signature_fits(env: &dyn TypeEnv, f: &Function, p: &BuiltinProc) -> bool {
    let inputs: Vec<Oid> = f
        .args
        .iter()
        .filter(|a| matches!(a.mode, ArgMode::In | ArgMode::InOut | ArgMode::Variadic))
        .map(|a| a.type_oid)
        .collect();
    let variadic = f.args.iter().any(|a| a.mode == ArgMode::Variadic);
    // The constructors CREATE TYPE ... AS RANGE makes: the builtin symbol serves every range type.
    if p.prosrc.starts_with("range_constructor") || p.prosrc.starts_with("multirange_constructor") {
        return p.kind == ProcKind::Function
            && !f.retset
            && inputs.len() == p.arg_types.len()
            && (p.variadic != 0) == variadic
            && constructs(env, f.ret, &inputs, p.arg_types);
    }
    // `VARIADIC "any"` builtins take their arguments spread, which a declared array cannot give.
    if p.kind != ProcKind::Function
        || p.retset != f.retset
        || p.variadic == ANY
        || (p.variadic != 0) != variadic
        || inputs.len() != p.arg_types.len()
    {
        return false;
    }
    let mut poly = Polymorphs::default();
    if !inputs.iter().zip(p.arg_types).all(|(&ty, &b)| poly.fits(env, base_type(env, ty), b)) {
        return false;
    }
    // Result columns (OUT / TABLE parameters) shape the rows, so they must be the builtin's.
    let declared_out = f.args.iter().filter(|a| matches!(a.mode, ArgMode::Out | ArgMode::InOut | ArgMode::Table));
    let builtin_out = p
        .all_arg_types
        .iter()
        .zip(p.arg_modes)
        .filter(|(_, m)| matches!(m, b'o' | b'b' | b't'))
        .map(|(t, _)| *t);
    declared_out.map(|a| a.type_oid).eq(builtin_out)
        && ((inputs.as_slice() == p.arg_types && f.ret == p.ret) || poly.result_fits(env, f.ret, p.ret))
}

/// Run `f`, a `LANGUAGE c` function. Only extension installation creates these.
/// `collation` is the call's input collation, which the C function's comparisons follow.
pub(crate) fn call_extension(
    cx: &mut ExecContext,
    f: &Function,
    args: &[Datum],
    want_set: bool,
    collation: Oid,
) -> Result<CallOutput> {
    if f.body == "unaccent_dict" {
        let value = unaccent(cx, f, args)?;
        return Ok(if want_set { CallOutput::Set(vec![value]) } else { CallOutput::Scalar(value) });
    }
    if f.body.starts_with("dblink_") {
        return crate::fdw::dblink::call(cx, &f.body, args);
    }
    if let Some(out) = crate::fdw::postgres_fdw::call_helper(cx, &f.body, args)? {
        return Ok(out);
    }
    if matches!(
        f.body.as_str(),
        "pg_stat_statements_1_12" | "pg_stat_statements_info" | "pg_stat_statements_reset_1_11"
    ) {
        return call_pgss(cx, f, args, want_set, collation);
    }
    if let Some(out) = crate::tablefunc::call(cx, f, args)? {
        return Ok(out);
    }
    if let Some(out) = crate::contrib_inspect::call(cx, f, args)? {
        return Ok(out);
    }
    if crate::contrib_triggers::SYMBOLS.contains(&f.body.as_str()) {
        return Err(crate::contrib_triggers::called_directly(&f.body));
    }
    let changes: RefCell<Vec<(String, String)>> = RefCell::default();
    let output = with_collation(&cx.se.env, collation, |env| contrib::call(&contrib::Session {
        env,
        io: &cx.se.io,
        setting: &|name| cx.se.guc.get(name),
        set_setting: &|name, value| {
            changes.borrow_mut().push((name.to_string(), value.to_string()));
            Ok(())
        },
        notice: &|n| cx.se.notices.borrow_mut().push(n),
        check_interrupts: &|| cx.check_interrupts(),
    }, &f.body, args))?;
    for (name, value) in changes.into_inner() {
        spi::set_setting(cx, &name, &value, false)?;
    }
    Ok(match output {
        contrib::Output::Set(rows) => CallOutput::Set(rows),
        contrib::Output::Scalar(v) if want_set => CallOutput::Set(vec![v]),
        contrib::Output::Scalar(v) => CallOutput::Scalar(v),
    })
}

/// Dispatch `pg_stat_statements` extension functions through the registered native provider.
fn call_pgss(
    cx: &mut ExecContext,
    f: &Function,
    args: &[Datum],
    want_set: bool,
    collation: Oid,
) -> Result<CallOutput> {
    let arg_types: Vec<TypeId> = f
        .args
        .iter()
        .filter(|a| matches!(a.mode, ArgMode::In | ArgMode::InOut | ArgMode::Variadic))
        .map(|a| TypeId::of(a.type_oid))
        .collect();
    let result_type = TypeId::of(f.ret);
    let func = match crate::native::function("pg_stat_statements", &f.body)? {
        crate::native::NativeFunction::Value(func) => func,
        crate::native::NativeFunction::Trigger(_) => {
            return Err(PgError::internal(format!("{}: not a value function", f.body)));
        }
    };
    let value = func(&mut crate::native::NativeCall { cx, args, arg_types: &arg_types, result_type, collation })?;
    if f.body == "pg_stat_statements_1_12" {
        return match value {
            Datum::Array(arr) => Ok(CallOutput::Set(arr.items)),
            _ => Err(PgError::internal("pg_stat_statements_1_12 provider did not return an array of records")),
        };
    }
    Ok(if want_set { CallOutput::Set(vec![value]) } else { CallOutput::Scalar(value) })
}

/// `unaccent([dictionary,] text)`: what the dictionary makes of the whole string, or the string. The
/// form without a dictionary uses the one called `unaccent` in the function's schema.
fn unaccent(cx: &ExecContext, f: &Function, args: &[Datum]) -> Result<Datum> {
    let env = &cx.se.env;
    let (dictionary, value) = match args {
        [value] => {
            let schema = env.snapshot().namespace(f.namespace).map(|n| n.name.clone()).unwrap_or_default();
            let name = QName::new(Some(schema.clone()), "unaccent".to_string());
            let found = env.lookup_ts_dict(&name)?.ok_or_else(|| {
                let message = format!("text search dictionary \"{schema}.unaccent\" does not exist");
                PgError::new(SqlState::UNDEFINED_OBJECT, message)
            })?;
            (found.oid, value)
        }
        [Datum::Oid(dictionary), value] => (*dictionary, value),
        _ => return Err(PgError::internal("invalid arguments of unaccent")),
    };
    let text = value.as_str().ok_or_else(|| PgError::internal("unaccent argument is not text"))?;
    let found = env.ts_dictionary(dictionary)?.lexize(env.database_text().ctype, text);
    Ok(found.and_then(|lexemes| lexemes.into_iter().next()).map_or_else(|| value.clone(), |l| Datum::text(l.text)))
}

/// The builtin type whose values a user base type over builtin I/O holds.
fn physical(env: &dyn TypeEnv, ty: Oid) -> Oid {
    env.type_info(ty)
        .filter(|i| i.typtype == b'b' && ty >= 16384)
        .and_then(|i| pgarbor_types::io::builtin_with_input(i.input))
        .map_or(ty, |t| t.oid)
}

fn resolve(cx: &ExecContext, f: &Function) -> Result<func::FuncHandle> {
    let unsupported = || {
        PgError::unimplemented(
            "EXE-06",
            format!("internal function \"{}\" declared as function \"{}\"", f.body, f.name),
        )
    };
    let proc = catalog_data::procs_with_prosrc(&f.body)
        .find(|p| signature_fits(&cx.se.env, f, p))
        .ok_or_else(unsupported)?;
    let handle = func::implementation_for(proc)?;
    // The sets of the executor itself are not reachable through an alias.
    if proc.retset && session_fns::handles(proc) || matches!(handle.imp, FuncImpl::Aggregate | FuncImpl::Window) {
        return Err(unsupported());
    }
    Ok(handle)
}

/// Open a lazy SRF iterator, after applying the alias's call privilege and function context.
pub(crate) fn open_set(
    cx: &ExecContext,
    f: &Function,
    args: &[Datum],
    arg_types: &[TypeId],
    result_type: TypeId,
    collation: Oid,
) -> Result<crate::eval_srf::SrfIter> {
    let handle = resolve(cx, f)?;
    with_collated_ctx(cx, collation, arg_types, result_type, |ctx| handle.call_set(args, ctx))
}

/// Run the internal function `f`. Strictness of the declaration is applied by the caller; the
/// builtin's own strictness applies too.
pub(crate) fn call(
    cx: &mut ExecContext,
    f: &Function,
    args: &[Datum],
    arg_types: &[TypeId],
    result_type: TypeId,
    want_set: bool,
    collation: Oid,
) -> Result<CallOutput> {
    let handle = resolve(cx, f)?;
    if handle.proc.retset {
        let rows = with_collated_ctx(cx, collation, arg_types, result_type, |ctx| handle.call_set(args, ctx)?.collect())?;
        return Ok(CallOutput::Set(rows));
    }
    let value = if session_fns::handles(handle.proc) {
        session_fns::call(&mut Executor::new(&mut Runtime::default(), cx), handle.proc, args, arg_types)?
    } else {
        with_collated_ctx(cx, collation, arg_types, result_type, |ctx| handle.call(args, ctx))?
    };
    let value = match zero(f.ret) {
        Some(zero) if handle.proc.ret == oids::VOID => zero,
        _ => value,
    };
    Ok(if want_set { CallOutput::Set(vec![value]) } else { CallOutput::Scalar(value) })
}
