//! The C functions of the bundled extensions (PostgreSQL's `contrib` modules), looked up by the
//! symbol their `pg_proc.prosrc` names. A symbol not listed here is not implemented.

pub mod citext;
pub mod hstore;

use crate::context::TypeEnv;
use crate::datum::Datum;
use pgarbor_common::{PgError, Result};

const LEASE: &str = "CAT-EXT-05";

/// What an extension function returns.
pub enum Output {
    Scalar(Datum),
    Set(Vec<Datum>),
}

/// The `TypeInfo` I/O name of an extension type's I/O symbol.
pub fn io_name(symbol: &str) -> Option<&'static str> {
    ["hstore_in", "hstore_out", "hstore_recv", "hstore_send"].into_iter().find(|n| *n == symbol)
}

/// Run the extension function `symbol`; strictness is the caller's.
pub fn call(env: &dyn TypeEnv, symbol: &str, args: &[Datum]) -> Result<Output> {
    let found = match symbol.split_once('_') {
        Some(("hstore", _)) => hstore::call(symbol, args)?,
        Some(("citext", _)) => citext::call(env, symbol, args)?,
        _ => None,
    };
    found.ok_or_else(|| PgError::unimplemented(LEASE, format!("extension function \"{symbol}\"")))
}

fn arg(args: &[Datum], i: usize) -> Result<&Datum> {
    args.get(i).ok_or_else(|| PgError::internal("extension function called with too few arguments"))
}

fn text(args: &[Datum], i: usize) -> Result<&str> {
    arg(args, i)?.as_str().ok_or_else(|| PgError::internal("extension function argument is not text"))
}
