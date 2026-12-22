//! The names under which a session has compiled its PL/pgSQL routines.
//!
//! PG names a routine in CONTEXT lines by `fn_signature`: `format_procedure` at the moment the routine
//! is compiled. The compiled form lives in the session until the routine's `pg_proc` row changes, so a
//! later change of `search_path` (a `SET`, or the restricted path of a materialized view's query) leaves
//! the name alone. There is one compiled form per polymorphic argument types, per trigger, and one for
//! event triggers. `CREATE FUNCTION` compiles too, when `check_function_bodies` is on.
use std::cell::RefCell;
use std::collections::HashMap;

use pgarbor_catalog::model::{ArgMode, Function};
use pgarbor_catalog::search_path::SearchPath;
use pgarbor_common::{Oid, Result};
use pgarbor_types::registry::is_polymorphic;
use pgarbor_types::{oids, TypeId};

use crate::context::ExecContext;
use crate::plfunc;

/// What besides the routine itself selects a compiled form.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum CallShape {
    /// A plain call: the actual types of the polymorphic input arguments.
    Routine(Vec<Oid>),
    /// Fired by the trigger with this OID.
    Trigger(Oid),
    EventTrigger,
}

impl CallShape {
    /// A call passing `inputs`, the types of the input arguments in order.
    pub(crate) fn of_call(f: &Function, inputs: impl IntoIterator<Item = TypeId>) -> CallShape {
        let types = input_types(f).zip(inputs).filter(|(declared, _)| is_polymorphic(*declared));
        CallShape::Routine(types.map(|(_, actual)| actual.oid).collect())
    }

    /// The form `CREATE FUNCTION` compiles: polymorphic arguments stand for `integer` and the types
    /// built on it. `None` for a trigger function, whose forms all belong to a trigger.
    fn of_validation(f: &Function) -> Option<CallShape> {
        match f.ret {
            oids::TRIGGER => None,
            oids::EVENT_TRIGGER => Some(CallShape::EventTrigger),
            _ => Some(CallShape::Routine(input_types(f).filter(|t| is_polymorphic(*t)).map(integer_form).collect())),
        }
    }
}

/// Declared types of the arguments a caller passes.
fn input_types(f: &Function) -> impl Iterator<Item = Oid> + '_ {
    f.args
        .iter()
        .filter(|a| matches!(a.mode, ArgMode::In | ArgMode::InOut | ArgMode::Variadic))
        .map(|a| a.type_oid)
}

/// The type a polymorphic argument has while its routine is validated.
fn integer_form(polymorphic: Oid) -> Oid {
    match polymorphic {
        oids::ANYARRAY | oids::ANYCOMPATIBLEARRAY => oids::INT4_ARRAY,
        oids::ANYRANGE | oids::ANYCOMPATIBLERANGE => oids::INT4RANGE,
        oids::ANYMULTIRANGE | oids::ANYCOMPATIBLEMULTIRANGE => oids::INT4MULTIRANGE,
        _ => oids::INT4,
    }
}

/// The names given to one version of a routine.
#[derive(Debug)]
struct Compiled {
    version: Function,
    names: HashMap<CallShape, String>,
}

/// Session state (module docs), handed out by `EngineServices::compiled_routines`.
#[derive(Debug, Default)]
pub struct CompiledRoutines(RefCell<HashMap<Oid, Compiled>>);

impl CompiledRoutines {
    fn name(&self, f: &Function, shape: &CallShape) -> Option<String> {
        let routines = self.0.borrow();
        let known = routines.get(&f.oid).filter(|c| c.version == *f)?;
        known.names.get(shape).cloned()
    }

    /// Remember `name`, dropping what was compiled from another version of the routine.
    fn remember(&self, f: &Function, shape: CallShape, name: String) {
        let mut routines = self.0.borrow_mut();
        let known = routines.entry(f.oid).or_insert_with(|| Compiled { version: f.clone(), names: HashMap::new() });
        if known.version != *f {
            *known = Compiled { version: f.clone(), names: HashMap::new() };
        }
        known.names.insert(shape, name);
    }

    fn forget(&self, routine: Oid) {
        self.0.borrow_mut().remove(&routine);
    }
}

/// The name of `f` in CONTEXT lines, given to it now if the session has not compiled it for `shape`.
pub(crate) fn signature(cx: &ExecContext, f: &Function, shape: CallShape) -> String {
    let Some(compiled) = cx.se.services.compiled_routines() else {
        return plfunc::signature(&cx.se.env, f);
    };
    if let Some(name) = compiled.name(f, &shape) {
        return name;
    }
    let name = plfunc::signature(&cx.se.env, f);
    compiled.remember(f, shape, name.clone());
    name
}

/// `CREATE [OR REPLACE] FUNCTION` wrote `routine`: earlier compiled forms are void, and validating the
/// body compiles it under the routine's own `SET search_path` (PG `ProcedureCreate`).
pub(crate) fn routine_created(cx: &ExecContext, routine: Oid) -> Result<()> {
    let Some(compiled) = cx.se.services.compiled_routines() else { return Ok(()) };
    compiled.forget(routine);
    let Some(f) = cx.se.env.snapshot().function(routine) else { return Ok(()) };
    if f.language != plfunc::LANG_PLPGSQL || !cx.se.env.check_function_bodies() {
        return Ok(());
    }
    let Some(shape) = CallShape::of_validation(f) else { return Ok(()) };
    let own_path = f.config.iter().filter_map(|c| c.split_once('=')).find(|(name, _)| name.eq_ignore_ascii_case("search_path"));
    let name = match own_path {
        Some((_, path)) => {
            let env = cx.se.env.with_current_user(cx.se.env.current_user(), &SearchPath::parse(path)?)?;
            plfunc::signature(&env, f)
        }
        None => plfunc::signature(&cx.se.env, f),
    };
    compiled.remember(f, shape, name);
    Ok(())
}
