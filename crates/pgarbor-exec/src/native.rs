//! Calls of `LANGUAGE c` functions that live in a registered native library
//! (`pgarbor_catalog::native`). They work on the engine's own values.

use pgarbor_catalog::model::{Function, Trigger};
pub use pgarbor_catalog::model::TriggerEvent;
use pgarbor_catalog::native::{self, Library};
use pgarbor_common::{Oid, PgError, Result};
use pgarbor_types::{Datum, TypeId};

use crate::context::ExecContext;
use crate::plfunc::CallOutput;
use crate::tabledesc::TableDesc;

/// One call: the arguments (NULL where NULL), their types and the result type the call resolved to.
pub struct NativeCall<'a, 'c> {
    pub cx: &'a mut ExecContext<'c>,
    pub args: &'a [Datum],
    pub arg_types: &'a [TypeId],
    pub result_type: TypeId,
    pub collation: Oid,
}

/// What a trigger function sees of its event. Rows have every column of the table.
pub struct NativeTrigger<'a> {
    pub event: TriggerEvent,
    /// `None` for both in a statement-level trigger.
    pub old: Option<&'a [Datum]>,
    pub new: Option<&'a [Datum]>,
}

#[derive(Clone, Copy)]
pub enum NativeFunction {
    Value(fn(&mut NativeCall<'_, '_>) -> Result<Datum>),
    /// Returns the row to go on with, one value per column of `NativeTrigger`'s rows; `None` is NULL.
    Trigger(fn(&NativeTrigger<'_>) -> Result<Option<Vec<Datum>>>),
}

/// Make the library loadable; its symbols are [`NativeFunction`]s.
pub fn register(library: &'static Library) {
    native::register(library);
}

/// The function `symbol` of `file`, with PostgreSQL's errors when there is none.
pub fn function(file: &str, symbol: &str) -> Result<NativeFunction> {
    native::function(file, symbol)?
        .downcast_ref::<NativeFunction>()
        .copied()
        .ok_or_else(|| PgError::internal(format!("\"{symbol}\" of \"{file}\" is not a function")))
}

/// Arguments for a single native `LANGUAGE c` function call.
pub(crate) struct NativeCallSpec<'a> {
    pub(crate) file: &'a str,
    pub(crate) symbol: &'a str,
    pub(crate) args: &'a [Datum],
    pub(crate) arg_types: &'a [TypeId],
    pub(crate) result_type: TypeId,
    pub(crate) want_set: bool,
    pub(crate) collation: Oid,
}

pub(crate) fn call(cx: &mut ExecContext, spec: NativeCallSpec<'_>) -> Result<CallOutput> {
    let NativeCallSpec { file, symbol, args, arg_types, result_type, want_set, collation } = spec;
    let value = match function(file, symbol)? {
        NativeFunction::Value(f) => f(&mut NativeCall { cx, args, arg_types, result_type, collation })?,
        NativeFunction::Trigger(_) => return Err(PgError::internal(format!("{symbol}: not fired by trigger manager"))),
    };
    Ok(if want_set { CallOutput::Set(vec![value]) } else { CallOutput::Scalar(value) })
}

pub(crate) fn call_trigger(
    cx: &mut ExecContext,
    f: &Function,
    trigger: &Trigger,
    td: &TableDesc,
    event: TriggerEvent,
    old: Option<&[Datum]>,
    new: Option<&[Datum]>,
) -> Result<Option<Vec<Datum>>> {
    let file = f.probin.as_deref().unwrap_or_default();
    let NativeFunction::Trigger(body) = function(file, &f.body)? else {
        return Err(PgError::internal(format!("trigger \"{}\": function returned no trigger data", trigger.name)));
    };
    cx.check_interrupts()?;
    let out = body(&NativeTrigger { event, old, new })?;
    // Like every trigger result, the row has the live columns only.
    Ok(out.map(|row| td.cols.iter().zip(row).filter(|(c, _)| !c.dropped).map(|(_, v)| v).collect()))
}
