//! Input and output functions of user base types that come from a native library
//! (`pgarbor_catalog::native`). A value is held as a value of the builtin type `physical`, which has
//! the same length, and only these two functions say what its text means.

use std::sync::{Mutex, PoisonError};

use pgarbor_common::{Oid, PgError, Result};

use crate::Datum;

pub struct NativeType {
    /// The symbols of the input and output functions.
    pub input: &'static str,
    pub output: &'static str,
    pub physical: Oid,
    /// `internallength` the type has to declare.
    pub len: i16,
    pub parse: fn(&str) -> Result<Datum>,
    pub print: fn(&Datum) -> Result<String>,
    /// Whether `parse` gave this error and it is not a soft one.
    pub outright: fn(&PgError) -> bool,
}

static TYPES: Mutex<Vec<&'static NativeType>> = Mutex::new(Vec::new());

fn types() -> std::sync::MutexGuard<'static, Vec<&'static NativeType>> {
    TYPES.lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn register(ty: &'static NativeType) {
    let mut all = types();
    if !all.iter().any(|t| t.input == ty.input) {
        all.push(ty);
    }
}

pub fn by_input(symbol: &str) -> Option<&'static NativeType> {
    types().iter().copied().find(|t| t.input == symbol)
}

/// The registered name that equals `symbol`, of an input or an output function.
pub fn symbol_name(symbol: &str) -> Option<&'static str> {
    types().iter().find_map(|t| [t.input, t.output].into_iter().find(|s| *s == symbol))
}

/// Whether an input error may not be skipped or returned: the input function raised it outright (C's
/// `ereport`, not `ereturn`), wherever its type was met (alone, in an array or in a row).
pub fn reports_hard(error: &PgError) -> bool {
    types().iter().any(|t| (t.outright)(error))
}
