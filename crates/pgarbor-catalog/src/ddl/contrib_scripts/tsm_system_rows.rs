//! Objects of the `tsm_system_rows` extension (`tsm_system_rows--1.0.sql`).

use super::super::contrib::{f, Script, FnAttrs};

pub(crate) static SCRIPTS: &[Script] = &[Script {
    versions: (0, 0),
    types: &[],
    functions: &[f(
        "system_rows",
        &[("internal", "", b'i')],
        "tsm_handler",
        "tsm_system_rows_handler", FnAttrs { retset: false, internal: false, volatility: b'v', strict: true, parallel: b'u' })],
    aggregates: &[],
    operators: &[],
    casts: &[],
    opclasses: &[],
}];
